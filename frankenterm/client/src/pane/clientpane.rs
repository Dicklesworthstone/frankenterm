use crate::client::{
    admit_interactive_rpc_now, validate_conditional_input_receipt, with_rpc_deadline,
    ClientOutboundAdmissionError, ConditionalPaneInputSource, RpcConsumerKind, RpcGenerationScope,
};
use crate::domain::{lock_or_recover, ClientInner};
use crate::pane::mousestate::MouseState;
use crate::pane::renderable::{
    hydrate_lines, hydrate_render_application_lines, RenderableInner, RenderablePaneBinding,
    RenderableState,
};
use anyhow::{bail, Context};
use async_trait::async_trait;
use codec::*;
use config::configuration;
use config::keyassignment::ScrollbackEraseMode;
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use mux::domain::DomainId;
use mux::pane::{
    CachePolicy, CloseReason, ForEachPaneLogicalLine, LogicalLine, Pane, PaneId, PaneLayoutRead,
    PaneSelectionAnchor, PaneSelectionAnchorError, PaneSelectionAnchorSnapshot,
    PaneSelectionAnchorStatus, Pattern, SearchResult, WithPaneLines,
};
use mux::renderable::{
    same_line_layout_geometry, PaneTieredScrollbackStatus, RenderableDimensions,
    StableCursorPosition,
};
use mux::tab::TabId;
use mux::{MuxSessionIncarnation, PaneRegistrationHandle, PaneRegistrationSlot};
use parking_lot::{Condvar, MappedMutexGuard, Mutex, MutexGuard};
use rangeset::RangeSet;
use ratelim::RateLimiter;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::convert::TryFrom;
use std::future::Future;
use std::num::NonZeroU64;
use std::ops::Range;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};
use termwiz::input::KeyEvent;
use termwiz::surface::SequenceNo;
use url::Url;
use wezterm_dynamic::Value;
use wezterm_term::color::ColorPalette;
use wezterm_term::{
    Alert, Clipboard, KeyCode, KeyModifiers, Line, MouseEvent, Progress, SemanticZone,
    StableRowIndex, TerminalConfiguration, TerminalSize,
};

const MAX_RENDER_APPLICATION_IMAGE_BYTES: usize = 64 * 1024 * 1024;
// One complete accepted snapshot plus one complete replacement population can
// overlap while bounded targeted refreshes reconcile silent source evictions.
const MAX_CLIENT_USER_VARS: usize = 2 * MAX_PANE_USER_VARS;
const MAX_CLIENT_USER_VAR_TEXT_BYTES: usize = 2 * MAX_PANE_USER_VAR_TEXT_BYTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionReadError {
    Busy,
    SourceChanged,
    InvalidRange,
    TooLarge,
}

type SelectionPoints = [Option<wezterm_term::screen::SelectionAnchorCoordinate>; 3];
type RemoteSelectionSnapshot = (
    SequenceNo,
    SequenceNo,
    RenderableDimensions,
    Option<SelectionPoints>,
);

// Process-wide allocation also distinguishes simultaneously attached domains.
// Exhaustion refuses capture; an ID is never reused in a live connection.
static NEXT_SELECTION_OPERATION: AtomicU64 = AtomicU64::new(1);

struct SelectionRpcResult<T> {
    result: Arc<Mutex<Option<anyhow::Result<T>>>>,
    task: Mutex<Option<promise::spawn::MainThreadSpawnedTask<()>>>,
}

impl<T> SelectionRpcResult<T> {
    fn take(&self) -> Option<anyhow::Result<T>> {
        let result = self.result.try_lock()?.take();
        if result.is_some() {
            // Only the bounded retry wake remains after result publication.
            // Let it run even when consuming this result drops its owner.
            if let Some(task) = self.task.lock().take() {
                task.detach();
            }
        }
        result
    }
}

async fn selection_rpc_with_timeout<T>(
    request: impl Future<Output = anyhow::Result<T>>,
    timeout: Duration,
) -> anyhow::Result<T> {
    let request = Box::pin(request);
    let deadline = Box::pin(promise::spawn::sleep(timeout));
    match futures::future::select(request, deadline).await {
        futures::future::Either::Left((result, _)) => result,
        futures::future::Either::Right(((), _)) => bail!("selection RPC deadline elapsed"),
    }
}

fn start_selection_rpc<T: 'static>(
    request: impl Future<Output = anyhow::Result<T>> + 'static,
    registration: PaneRegistrationHandle,
) -> anyhow::Result<SelectionRpcResult<T>> {
    let reservation = match promise::spawn::try_reserve_main_thread(
        promise::spawn::MainThreadServiceClass::Input,
        4 * 1024,
    ) {
        promise::spawn::MainThreadReservationOutcome::Reserved(reservation) => reservation,
        rejected => bail!("selection RPC admission failed: {rejected:?}"),
    };
    let result = Arc::new(Mutex::new(None));
    let destination = Arc::downgrade(&result);
    let pending = admit_interactive_rpc_now(async move {
        let reply = selection_rpc_with_timeout(request, Duration::from_secs(5)).await;
        if let Some(destination) = destination.upgrade() {
            *destination.lock() = Some(reply);
            registration.try_with_current(|pane| pane.notify_lines_ready());
            // A reply can reach the GUI before its retry backoff elapses.
            // Retain this admitted task for the due wake; a timestamp alone
            // would strand a remap when output stops after that reply.
            drop(destination);
            promise::spawn::sleep(Duration::from_millis(50)).await;
            registration.try_with_current(|pane| pane.notify_lines_ready());
        }
        Ok::<(), anyhow::Error>(())
    })?;
    let task = pending.map(|pending| {
        reservation.spawn_local(async move {
            let _ = pending.await;
        })
    });
    // Dropping an abandoned result cancels its RPC and releases its Input
    // admission. Server leases and release-before-capture retirement cover
    // requests whose remote effect already happened before cancellation.
    Ok(SelectionRpcResult {
        result,
        task: Mutex::new(task),
    })
}

struct RemoteSelectionAnchorInner {
    rpc: RpcGenerationScope,
    registration: PaneRegistrationHandle,
    remote_pane_id: PaneId,
    operation_id: u64,
    invalid: AtomicBool,
    resolve: Mutex<RemoteSelectionResolve>,
    heartbeat: Mutex<Option<promise::spawn::MainThreadSpawnedTask<()>>>,
}

#[derive(Default)]
struct RemoteSelectionResolve {
    pending: Option<SelectionRpcResult<ResolveSelectionAnchorResponseV1>>,
    requested_layout: Option<SequenceNo>,
    requested_checkpoint: Option<u64>,
    snapshot: Option<(
        SequenceNo,
        SequenceNo,
        RenderableDimensions,
        SelectionPoints,
    )>,
    last_request: Option<Instant>,
}

impl RemoteSelectionResolve {
    fn snapshot_for(
        &self,
        layout: SequenceNo,
        sequence: SequenceNo,
        dimensions: RenderableDimensions,
    ) -> Option<RemoteSelectionSnapshot> {
        self.snapshot
            .filter(|(floor, source, geometry, _)| {
                self.requested_layout == Some(layout)
                    && *floor <= *source
                    && *source <= sequence
                    && same_line_layout_geometry(geometry, &dimensions)
            })
            .map(|(_, sequence, dimensions, points)| (layout, sequence, dimensions, Some(points)))
    }
}

impl Drop for RemoteSelectionAnchorInner {
    fn drop(&mut self) {
        // A replaced drag must release its sleeping task's admission now,
        // rather than accumulating one detached timer per mouse movement.
        drop(self.heartbeat.get_mut().take());
        // Release stays on the captured connection, including after reconnect.
        // The server's bounded lease is the fallback if admission is unavailable.
        let request = self.rpc.release_selection_anchor(ReleaseSelectionAnchorV1 {
            pane_id: self.remote_pane_id,
            operation_id: self.operation_id,
        });
        if let Err(error) = dispatch_interactive_rpc(
            selection_rpc_with_timeout(request, Duration::from_secs(5)),
            "release_selection_anchor",
        ) {
            log::debug!("selection anchor release admission failed: {error:#}");
        }
    }
}

#[derive(Clone)]
pub struct RemoteSelectionAnchor(Arc<RemoteSelectionAnchorInner>);

impl std::fmt::Debug for RemoteSelectionAnchor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteSelectionAnchor")
            .field("pane_id", &self.0.remote_pane_id)
            .field("operation_id", &self.0.operation_id)
            .finish_non_exhaustive()
    }
}

impl PartialEq for RemoteSelectionAnchor {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for RemoteSelectionAnchor {}

pub struct RemoteSelectionCapture {
    token: RemoteSelectionAnchor,
    layout: SequenceNo,
    request: CaptureSelectionAnchorV1,
    pending: Option<SelectionRpcResult<CaptureSelectionAnchorResponseV1>>,
    captured: bool,
    started: Instant,
}

/// An outer read owns the downstream request and its exact cache witness.
/// Dropping it cancels unfinished RPC work; no renderer placeholder is a reply.
struct ForwardedLayoutRead {
    request: GetLinesAtLayout,
    registration: PaneRegistrationHandle,
    rpc: RpcGenerationScope,
    layout: SequenceNo,
    rows: Range<StableRowIndex>,
    witness: Option<super::SelectionReadWitness>,
    pending: Option<SelectionRpcResult<Vec<(StableRowIndex, Line)>>>,
    completed: bool,
}

/// An unfenced outer read answered by the remote pane (ft-vllc3). Dropping
/// it cancels the unfinished RPC; a cache placeholder is never its reply.
struct ForwardedLineRead {
    ranges: Vec<Range<StableRowIndex>>,
    remote_pane_id: PaneId,
    registration: PaneRegistrationHandle,
    rpc: RpcGenerationScope,
    pending: Option<SelectionRpcResult<Vec<(StableRowIndex, Line)>>>,
}

/// The rows an unfenced read of `range` takes from a pane holding stable
/// rows `oldest..newest`, by the rule of a local pane's line read: a range
/// reaching past the newest row reads the newest rows. A remote mux that
/// predates that rule clamps such a range to nothing, so the proxy sends it
/// the resolved rows.
fn resolve_forwarded_rows(
    range: &Range<StableRowIndex>,
    oldest: StableRowIndex,
    newest: StableRowIndex,
) -> Range<StableRowIndex> {
    let count = range.end.saturating_sub(range.start).max(0);
    let len = count.min(newest.saturating_sub(oldest).max(0));
    let first = if count > 0 && range.end > newest {
        newest.saturating_sub(len).max(oldest)
    } else {
        range.start.max(oldest)
    };
    first..first.saturating_add(len)
}

fn forwarded_selection_error(error: SelectionReadError) -> PaneSelectionAnchorError {
    match error {
        SelectionReadError::Busy => PaneSelectionAnchorError::Busy,
        SelectionReadError::SourceChanged
        | SelectionReadError::InvalidRange
        | SelectionReadError::TooLarge => PaneSelectionAnchorError::SourceChanged,
    }
}

impl std::fmt::Debug for RemoteSelectionCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteSelectionCapture")
            .field("token", &self.token)
            .field("layout", &self.layout)
            .finish_non_exhaustive()
    }
}

pub enum RemoteSelectionCaptureStatus {
    Ready(RemoteSelectionAnchor),
    Busy,
    Invalidated,
    Unremappable,
}

fn start_selection_heartbeat(token: &RemoteSelectionAnchor) -> anyhow::Result<()> {
    let weak = Arc::downgrade(&token.0);
    let reservation = match promise::spawn::try_reserve_main_thread(
        promise::spawn::MainThreadServiceClass::Render,
        4 * 1024,
    ) {
        promise::spawn::MainThreadReservationOutcome::Reserved(reservation) => reservation,
        rejected => anyhow::bail!("selection heartbeat admission failed: {rejected:?}"),
    };
    let task = reservation.spawn_local(async move {
        loop {
            // The sleeping task holds no token. Clearing the GUI selection
            // releases it immediately, even when the terminal is idle.
            promise::spawn::sleep(Duration::from_secs(60)).await;
            let Some(token) = weak.upgrade() else {
                return;
            };
            if token.invalid.load(Ordering::Acquire)
                || token.registration.try_with_current(|_| ()).is_none()
            {
                return;
            }
            let request = token
                .rpc
                .resolve_selection_anchor(ResolveSelectionAnchorV1 {
                    pane_id: token.remote_pane_id,
                    operation_id: token.operation_id,
                });
            // The token owns this task. Retaining it across await would
            // keep a superseded selection alive until transport timeout.
            drop(token);
            let response = selection_rpc_with_timeout(request, Duration::from_secs(5)).await;
            let Some(token) = weak.upgrade() else {
                return;
            };
            let response = match response {
                Ok(response) => response,
                Err(error) if token.rpc.agreed_codec_version().is_some() => {
                    // Resolve is read-only. A transient queue/transport error
                    // is not evidence that a still-live anchor became stale.
                    log::debug!("selection renewal will retry: {error:#}");
                    continue;
                }
                Err(_) => {
                    token.invalid.store(true, Ordering::Release);
                    token
                        .registration
                        .try_with_current(|pane| pane.notify_lines_ready());
                    return;
                }
            };
            let valid = response.pane_id == token.remote_pane_id
                && response.operation_id == token.operation_id
                && matches!(
                    response.outcome,
                    SelectionAnchorResolveOutcomeV1::Snapshot { .. }
                        | SelectionAnchorResolveOutcomeV1::Busy
                );
            if !valid {
                token.invalid.store(true, Ordering::Release);
                token
                    .registration
                    .try_with_current(|pane| pane.notify_lines_ready());
                return;
            }
            token
                .registration
                .try_with_current(|pane| pane.notify_lines_ready());
        }
    });
    *token.0.heartbeat.lock() = Some(task);
    Ok(())
}

#[derive(Default)]
struct ResizeDeliveryState {
    attempt: u64,
    failed: bool,
    failure_notified: bool,
    // Each attempt owns its observation gate. A cancelled or superseded
    // delivery releases only its own gate without acquiring the render lock.
    pending_observation: Arc<AtomicBool>,
    // No RPC was created for this request. Only its exact bootstrap generation
    // may admit it after readiness; one newer desired size replaces the old one.
    before_ready: Option<(RpcGenerationScope, TerminalSize, u64)>,
    // The request was rejected by the main-thread scheduler before transport admission.
    // Retain its latest target geometry for retry by the domain-level resize coordinator.
    unadmitted_retry: Option<TerminalSize>,
}

impl ResizeDeliveryState {
    fn begin(&mut self) -> anyhow::Result<u64> {
        self.attempt = self
            .attempt
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("remote resize attempt identity exhausted"))?;
        self.pending_observation.store(false, Ordering::Release);
        self.pending_observation = Arc::new(AtomicBool::new(true));
        self.failed = false;
        self.before_ready = None;
        self.unadmitted_retry = None;
        Ok(self.attempt)
    }

    fn settle(&mut self, attempt: u64, success: bool) -> bool {
        if self.attempt != attempt {
            return false;
        }
        self.failed = !success;
        if success {
            self.failure_notified = false;
            false
        } else {
            self.pending_observation.store(false, Ordering::Release);
            !std::mem::replace(&mut self.failure_notified, true)
        }
    }
}

/// The log line for a resize that was not confirmed, with the server's or
/// transport's error when there was a reply.
fn resize_failure_message(error: Option<&anyhow::Error>) -> String {
    match error {
        Some(error) => format!(
            "remote resize failed or has an unknown outcome; no automatic replay: {error:#}"
        ),
        None => "remote resize failed or has an unknown outcome; no automatic replay: \
                 no reply (the request was cancelled, or its connection or pane retired)"
            .to_string(),
    }
}

/// Own the terminal result even if the scheduled waiter is dropped. No failed
/// resize is replayed: a reply failure may follow a partially applied effect.
struct ResizeDelivery {
    state: Arc<Mutex<ResizeDeliveryState>>,
    attempt: u64,
    registration: Option<PaneRegistrationHandle>,
    settled: bool,
}

impl ResizeDelivery {
    fn settle(&mut self, success: bool) {
        self.finish(success, None);
    }

    /// Settle from the server's reply; a failure logs the reply's error.
    fn settle_reply<T>(&mut self, reply: &anyhow::Result<T>) {
        self.finish(reply.is_ok(), reply.as_ref().err());
    }

    fn finish(&mut self, success: bool, error: Option<&anyhow::Error>) {
        self.settled = true;
        let notify = self.state.lock().settle(self.attempt, success);
        metrics::counter!(
            "mux.client.resize.delivery.total",
            "outcome" => if success { "completed" } else { "failed_or_unknown" }
        )
        .increment(1);
        if !success {
            log::error!("{}", resize_failure_message(error));
        }
        if notify {
            if let Some(registration) = &self.registration {
                let _ = registration.try_with_current(|current| {
                    current.dispatch_alert(Alert::ToastNotification {
                        title: Some("Remote pane resize not confirmed".to_string()),
                        body: "The remote pane may still have its previous size. Resize the window again to retry.".to_string(),
                        focus: false,
                    });
                });
            }
        }
    }

    fn disarm(&mut self) {
        self.settled = true;
    }
}

impl Drop for ResizeDelivery {
    fn drop(&mut self) {
        if !self.settled {
            self.settle(false);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum DispatchResizeOutcome {
    Admitted,
    ImmediateCompletion,
    RetryableFull,
}

// Diagnostic timing starts at the actual first effect poll, including the
// retry driver. A missing terminal record is incomplete evidence, never zero
// latency. UnitResponse confirms enqueueing, not reflow or presentation.
async fn profile_resize_rpc<F>(
    request: F,
    local_pane_id: PaneId,
    remote_pane_id: PaneId,
    attempt: u64,
    size: TerminalSize,
    phase: &'static str,
) -> anyhow::Result<UnitResponse>
where
    F: Future<Output = anyhow::Result<UnitResponse>>,
{
    let started =
        log::log_enabled!(target: "mux::resize_profile", log::Level::Debug).then(Instant::now);
    if started.is_some() {
        log::debug!(target: "mux::resize_profile",
            "resize_client_begin local_pane_id={} remote_pane_id={} attempt={} target={}x{} pixels={}x{} dpi={} phase={}",
            local_pane_id, remote_pane_id, attempt, size.cols, size.rows,
            size.pixel_width, size.pixel_height, size.dpi, phase);
    }
    let result = request.await;
    if let Some(started) = started {
        log::debug!(target: "mux::resize_profile",
            "resize_client_reply local_pane_id={} remote_pane_id={} attempt={} target={}x{} phase={} elapsed_us={} outcome={} completion_scope=enqueue_ack_not_reflow",
            local_pane_id, remote_pane_id, attempt, size.cols, size.rows, phase,
            started.elapsed().as_micros(),
            if result.is_ok() { "queued_ack" } else { "failed_or_unknown" });
    }
    result
}

fn dispatch_resize_rpc<F>(
    request: F,
    mut delivery: ResizeDelivery,
) -> anyhow::Result<DispatchResizeOutcome>
where
    F: Future<Output = anyhow::Result<UnitResponse>> + 'static,
{
    let reservation = match promise::spawn::try_reserve_main_thread(
        promise::spawn::MainThreadServiceClass::Input,
        4 * 1024,
    ) {
        promise::spawn::MainThreadReservationOutcome::Reserved(reservation) => reservation,
        promise::spawn::MainThreadReservationOutcome::RetryableFull(_) => {
            metrics::counter!(
                "mux.client.resize.admission.rejected",
                "outcome" => "retryable_full"
            )
            .increment(1);
            delivery.disarm();
            return Ok(DispatchResizeOutcome::RetryableFull);
        }
        rejected => anyhow::bail!("remote resize completion admission rejected: {rejected:?}"),
    };
    let Some(request) = admit_interactive_rpc_now(request)? else {
        delivery.settle(true);
        return Ok(DispatchResizeOutcome::ImmediateCompletion);
    };
    reservation
        .spawn_local(async move {
            let result = request.await;
            delivery.settle_reply(&result);
        })
        .detach();
    Ok(DispatchResizeOutcome::Admitted)
}

/// Admit latency-critical input into the exact mux transport generation during
/// the input callback itself.  Awaiting the reply remains asynchronous, so a
/// slow or disconnected peer can never park the GUI thread.
fn dispatch_interactive_rpc<F, T>(request: F, operation: &'static str) -> anyhow::Result<()>
where
    F: Future<Output = anyhow::Result<T>> + 'static,
    T: 'static,
{
    let reservation = match promise::spawn::try_reserve_main_thread(
        promise::spawn::MainThreadServiceClass::Input,
        4 * 1024,
    ) {
        promise::spawn::MainThreadReservationOutcome::Reserved(reservation) => reservation,
        rejected => anyhow::bail!(
            "main-thread scheduler rejected interactive mux RPC {operation} before transport admission: {rejected:?}"
        ),
    };
    let Some(request) = admit_interactive_rpc_now(request)? else {
        return Ok(());
    };
    reservation
        .spawn_local(async move {
            if let Err(error) = request.await {
                metrics::counter!(
                    "mux.client.interactive_rpc.detached_error.total",
                    "operation" => operation,
                )
                .increment(1);
                log::debug!("detached interactive mux RPC {operation} failed: {error:#}");
            }
        })
        .detach();
    Ok(())
}

/// An admitted non-replayable effect retains its completion owner even when
/// the waiter is cancelled. Notifications contain no paste or mouse payload.
pub(super) struct ConditionalInputDelivery {
    registration: PaneRegistrationHandle,
    notify: bool,
    settled: bool,
}

impl ConditionalInputDelivery {
    pub(super) fn new(registration: PaneRegistrationHandle, notify: bool) -> Self {
        Self {
            registration,
            notify,
            settled: false,
        }
    }

    pub(super) fn settle(&mut self, accepted: bool) {
        self.settled = true;
        metrics::counter!(
            "mux.client.conditional_input.delivery.total",
            "outcome" => if accepted { "accepted" } else { "failed_or_unknown" },
        )
        .increment(1);
        if !accepted && self.notify {
            let _ = self.registration.try_with_current(|pane| {
                pane.dispatch_alert(Alert::ToastNotification {
                    title: Some("Remote input was not confirmed".to_string()),
                    body: "The original remote pane did not confirm this input. It may already have taken effect; it was not replayed. Check the pane before trying again.".to_string(),
                    focus: false,
                });
            });
        }
    }
}

impl Drop for ConditionalInputDelivery {
    fn drop(&mut self) {
        if !self.settled {
            self.settle(false);
        }
    }
}

fn dispatch_conditional_paste(
    rpc: &RpcGenerationScope,
    request: SendPaneInputConditionalV1,
    registration: PaneRegistrationHandle,
) -> anyhow::Result<()> {
    let reservation = match promise::spawn::try_reserve_main_thread(
        promise::spawn::MainThreadServiceClass::Input,
        4 * 1024,
    ) {
        promise::spawn::MainThreadReservationOutcome::Reserved(reservation) => reservation,
        rejected => bail!("main-thread scheduler rejected conditional paste before transport admission: {rejected:?}"),
    };
    let expected = SendPaneInputConditionalV1Response {
        pane_id: request.pane_id,
        session_incarnation: request.session_incarnation,
        pane_registration: request.pane_registration,
        input_serial: request.input_serial,
        outcome: PaneInputConditionalOutcomeV1::Accepted,
    };
    let request = rpc.send_pane_input_conditional_v1(request);
    let checked = async move { validate_conditional_input_receipt(expected, request.await?) };
    let Some(pending) = admit_interactive_rpc_now(checked)? else {
        return Ok(());
    };
    let mut delivery = ConditionalInputDelivery::new(registration, true);
    reservation
        .spawn_local(async move {
            let result = with_rpc_deadline(
                Duration::from_secs(30),
                "conditional paste receipt",
                pending,
            )
            .await;
            if let Err(error) = &result {
                // The receipt and transport errors carry no paste text.
                log::error!("remote paste was not confirmed and was not replayed: {error:#}");
            }
            delivery.settle(result.is_ok());
        })
        .detach();
    Ok(())
}

pub(crate) const MAX_COALESCED_RESIZE_INTENTS: usize = 64;
pub(crate) const MAX_CONCURRENT_RESIZE_REPLIES: usize = 8;

pub(crate) struct QueuedResizeIntent {
    pane_id: PaneId,
    remote_tab_id: TabId,
    remote_pane_id: PaneId,
    registration: PaneRegistrationHandle,
    delivery_state: Arc<Mutex<ResizeDeliveryState>>,
    rpc_scope: RpcGenerationScope,
    attempt: u64,
    size: TerminalSize,
}

enum RetriedAdmissionOutcome {
    Admitted(Pin<Box<dyn Future<Output = anyhow::Result<UnitResponse>> + 'static>>),
    ImmediateCompletion,
    GenerationRetired,
    Superseded,
}

pub(crate) struct ClientResizeCoordinator {
    pending: Mutex<HashMap<PaneId, QueuedResizeIntent>>,
    notify_tx: async_channel::Sender<()>,
    notify_rx: async_channel::Receiver<()>,
    driver_started: AtomicBool,
}

impl ClientResizeCoordinator {
    pub(crate) fn new() -> Arc<Self> {
        let (notify_tx, notify_rx) = async_channel::bounded(1);
        Arc::new(Self {
            pending: Mutex::new(HashMap::new()),
            notify_tx,
            notify_rx,
            driver_started: AtomicBool::new(false),
        })
    }

    pub(crate) fn is_started(&self) -> bool {
        self.driver_started.load(Ordering::Acquire)
    }

    pub(crate) fn enqueue(&self, intent: QueuedResizeIntent) -> anyhow::Result<()> {
        let mut pending = self.pending.lock();
        if self.notify_tx.is_closed() {
            bail!("cannot enqueue resize intent: domain is detached and retry driver is closed");
        }
        let pane_id = intent.pane_id;
        if pending.len() >= MAX_COALESCED_RESIZE_INTENTS && !pending.contains_key(&pane_id) {
            metrics::counter!("mux.client.resize.retry_queue", "outcome" => "full").increment(1);
            bail!(
                "remote resize retry queue reached fixed capacity of {}",
                MAX_COALESCED_RESIZE_INTENTS
            );
        }
        pending.insert(pane_id, intent);
        match self.notify_tx.try_send(()) {
            Ok(()) | Err(async_channel::TrySendError::Full(())) => {}
            Err(async_channel::TrySendError::Closed(())) => {
                pending.remove(&pane_id);
                bail!("cannot enqueue resize intent: retry driver channel is closed");
            }
        }
        metrics::counter!("mux.client.resize.retry_queue", "outcome" => "enqueued").increment(1);
        Ok(())
    }

    fn pop_next_pending(&self) -> Option<QueuedResizeIntent> {
        let mut pending = self.pending.lock();
        let key = pending.keys().next().copied()?;
        pending.remove(&key)
    }

    pub(crate) fn detach(&self, detached: &AtomicBool) {
        detached.store(true, Ordering::Release);
        let pending = {
            let mut pending = self.pending.lock();
            self.notify_tx.close();
            self.notify_rx.close();
            std::mem::take(&mut *pending)
        };
        // Cancel every accepted but unsent intent. Notify outside the queue
        // lock because pane alerts may re-enter domain lifecycle callbacks.
        for (_, intent) in pending {
            {
                let mut state = intent.delivery_state.lock();
                if state.attempt == intent.attempt {
                    state.unadmitted_retry = None;
                }
            }
            ResizeDelivery {
                state: intent.delivery_state,
                attempt: intent.attempt,
                registration: Some(intent.registration),
                settled: false,
            }
            .settle(false);
        }
    }

    pub(crate) fn start(self: &Arc<Self>, inner: Weak<ClientInner>) -> anyhow::Result<()> {
        if self.driver_started.load(Ordering::Acquire) {
            return Ok(());
        }
        let outcome = promise::spawn::try_reserve_main_thread(
            promise::spawn::MainThreadServiceClass::Input,
            64 * 1024,
        );
        let reservation = match outcome {
            promise::spawn::MainThreadReservationOutcome::Reserved(reservation) => reservation,
            rejected => {
                bail!("failed to pre-admit client resize retry driver: {rejected:?}");
            }
        };
        self.driver_started.store(true, Ordering::Release);
        let coordinator = Arc::clone(self);
        reservation
            .spawn_local(async move {
                coordinator.run(inner).await;
            })
            .detach();
        Ok(())
    }

    async fn run(&self, inner_weak: Weak<ClientInner>) {
        let mut in_flight = FuturesUnordered::new();
        loop {
            // Process pending intents under upgraded ClientInner, then drop inner before awaiting
            {
                let Some(inner) = inner_weak.upgrade() else {
                    break;
                };
                if inner.is_detached() {
                    break;
                }

                while in_flight.len() < MAX_CONCURRENT_RESIZE_REPLIES {
                    let Some(intent) = self.pop_next_pending() else {
                        break;
                    };

                    if inner.is_detached() {
                        break;
                    }

                    // Crucially exact registration lease must span admit_interactive_rpc_now (first effect poll):
                    let admission_result: Option<anyhow::Result<RetriedAdmissionOutcome>> =
                        intent.registration.try_with_current(|_current| {
                            let current_rpc = inner.client.rpc_scope();
                            if !intent.rpc_scope.same_generation(&current_rpc)
                                || !current_rpc.is_available()
                            {
                                metrics::counter!(
                                    "mux.client.resize.retry",
                                    "outcome" => "generation_retired"
                                )
                                .increment(1);
                                return Ok(RetriedAdmissionOutcome::GenerationRetired);
                            }

                            let state = intent.delivery_state.lock();
                            if state.attempt != intent.attempt {
                                metrics::counter!(
                                    "mux.client.resize.retry",
                                    "outcome" => "superseded"
                                )
                                .increment(1);
                                return Ok(RetriedAdmissionOutcome::Superseded);
                            }
                            drop(state);

                            let request = current_rpc.resize(Resize {
                                containing_tab_id: intent.remote_tab_id,
                                pane_id: intent.remote_pane_id,
                                size: intent.size,
                            });
                            let request = profile_resize_rpc(
                                request,
                                intent.pane_id,
                                intent.remote_pane_id,
                                intent.attempt,
                                intent.size,
                                "retry",
                            );

                            match admit_interactive_rpc_now(request) {
                                Ok(Some(fut)) => Ok(RetriedAdmissionOutcome::Admitted(fut)),
                                Ok(None) => Ok(RetriedAdmissionOutcome::ImmediateCompletion),
                                Err(err) => Err(err),
                            }
                        });

                    let mut delivery = ResizeDelivery {
                        state: Arc::clone(&intent.delivery_state),
                        attempt: intent.attempt,
                        registration: Some(intent.registration),
                        settled: false,
                    };
                    match admission_result {
                        Some(Ok(RetriedAdmissionOutcome::Admitted(admitted))) => {
                            {
                                let mut state = intent.delivery_state.lock();
                                if state.attempt == intent.attempt {
                                    state.unadmitted_retry = None;
                                }
                            }
                            in_flight.push(async move {
                                let result = admitted.await;
                                delivery.settle_reply(&result);
                            });
                        }
                        Some(Ok(RetriedAdmissionOutcome::ImmediateCompletion)) => {
                            let mut state = intent.delivery_state.lock();
                            if state.attempt == intent.attempt {
                                state.unadmitted_retry = None;
                            }
                            drop(state);
                            delivery.settle(true);
                        }
                        Some(Ok(RetriedAdmissionOutcome::GenerationRetired)) => {
                            let mut state = intent.delivery_state.lock();
                            if state.attempt == intent.attempt {
                                state.unadmitted_retry = None;
                            }
                            drop(state);
                            delivery.settle(false);
                        }
                        Some(Ok(RetriedAdmissionOutcome::Superseded)) => {
                            // Newer attempt already active; do not touch state.
                            delivery.disarm();
                        }
                        None => {
                            metrics::counter!(
                                "mux.client.resize.retry",
                                "outcome" => "pane_retired"
                            )
                            .increment(1);
                            let mut state = intent.delivery_state.lock();
                            if state.attempt == intent.attempt {
                                state.unadmitted_retry = None;
                            }
                            drop(state);
                            delivery.settle(false);
                        }
                        Some(Err(err)) => {
                            log::warn!("failed to admit retried resize RPC: {err:#}");
                            let mut state = intent.delivery_state.lock();
                            if state.attempt == intent.attempt {
                                state.unadmitted_retry = None;
                            }
                            drop(state);
                            delivery.settle(false);
                        }
                    }
                }
            }

            // Await work: dormant driver does not retain ClientInner
            if in_flight.is_empty() {
                match self.notify_rx.recv().await {
                    Ok(()) => {}
                    Err(_) => break,
                }
            } else {
                let recv_fut = std::pin::pin!(self.notify_rx.recv());
                let next_fut = std::pin::pin!(in_flight.next());
                match futures::future::select(recv_fut, next_fut).await {
                    futures::future::Either::Left((recv_res, _)) => {
                        if recv_res.is_err() {
                            break;
                        }
                    }
                    futures::future::Either::Right((_, _)) => {}
                }
            }
        }

        // On detach/exit: do NOT drain all replies (drop/cancel waiters)
        drop(in_flight);
    }
}

const RELIABLE_INPUT_QUEUE_CAPACITY: usize = 4_096;
const RELIABLE_INPUT_QUEUE_BYTE_CAPACITY: usize = 1024 * 1024;
const RELIABLE_KEY_INPUT_ESTIMATED_BYTES: usize = 256;
const RELIABLE_PANE_WRITE_ENTRY_OVERHEAD_BYTES: usize = 256;
const RELIABLE_INPUT_TRANSPORT_RETRY_DELAY: Duration = Duration::from_millis(5);
const RELIABLE_INPUT_MAX_RETRY_DELAY: Duration = Duration::from_millis(100);
const RELIABLE_PANE_WRITE_NOTIFICATION_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReliableInputCodecDisposition {
    AwaitingAuthority,
    Legacy,
    Reliable,
    ReliableTraced,
}

fn reliable_input_codec_disposition(
    agreed_codec_version: Option<usize>,
) -> ReliableInputCodecDisposition {
    match agreed_codec_version {
        None => ReliableInputCodecDisposition::AwaitingAuthority,
        Some(version) if version < RELIABLE_KEY_EVENT_V1_MIN_CODEC_VERSION => {
            ReliableInputCodecDisposition::Legacy
        }
        Some(version) if version < RELIABLE_KEY_EVENT_TRACED_V1_MIN_CODEC_VERSION => {
            ReliableInputCodecDisposition::Reliable
        }
        Some(_) => ReliableInputCodecDisposition::ReliableTraced,
    }
}

fn reliable_input_retry_delay(base: Duration, consecutive_retries: u32) -> Duration {
    let multiplier = 1u32.checked_shl(consecutive_retries).unwrap_or(u32::MAX);
    // Never shorten an authoritative peer delay. The local ceiling only
    // bounds our exponential amplification of a smaller transport/scheduler
    // prompt.
    let ceiling = RELIABLE_INPUT_MAX_RETRY_DELAY.max(base);
    base.saturating_mul(multiplier).min(ceiling)
}

/// Reliable-input lanes aborted with their queued input dropped.
static RELIABLE_INPUT_LANE_ABORTS: AtomicU64 = AtomicU64::new(0);

/// Report an aborted reliable-input lane. Every typed key can start a new
/// lane after an abort, so the warning is logged on the first abort and on
/// each power of two after it. Input contents are never logged.
fn note_reliable_input_lane_aborted(outcome: &'static str, dropped: usize) {
    let aborts = RELIABLE_INPUT_LANE_ABORTS
        .fetch_add(1, Ordering::Relaxed)
        .saturating_add(1);
    if aborts.is_power_of_two() {
        log::warn!(
            "reliable input lane aborted ({outcome}); dropped {dropped} queued input \
             event(s) ({aborts} aborted lanes so far)"
        );
    }
}

async fn yield_reliable_input_worker_once() {
    let mut yielded = false;
    futures::future::poll_fn(move |context| {
        if std::mem::replace(&mut yielded, true) {
            Poll::Ready(())
        } else {
            context.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await;
}

#[derive(Clone)]
struct QueuedReliableInput {
    registration: PaneRegistrationHandle,
    pane_authority: Arc<Mutex<Option<ReliablePaneInputAuthority>>>,
    payload: QueuedReliableInputPayload,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ReliablePaneInputAuthority {
    session_incarnation: MuxSessionIncarnation,
    pane_registration: ReliablePaneRegistrationIdentityV1,
}

#[derive(Default)]
struct ConditionalPaneInputState {
    // Retain the last exact source while unavailable so a later same-number
    // registration is recognized as a replacement, not rebound in place.
    source: Option<ConditionalPaneInputSource>,
    ready: bool,
}

/// Exact authority that fences one queued non-idempotent input attempt.
///
/// Reliable peers expose a durable server-session incarnation.  Codec-46
/// peers do not, so their non-idempotent legacy input PDUs are instead bound to
/// one physical client transport generation.  Keeping those authorities in a
/// closed enum prevents a synthetic connection identifier from being confused
/// with a server-issued session identity after an upgrade.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReliableInputAttemptAuthority {
    ServerSession(MuxSessionIncarnation),
    LegacyTransport(NonZeroU64),
}

#[derive(Clone)]
enum QueuedReliableInputPayload {
    Key {
        request: ReliableKeyEventV1,
        trace_context: Option<SampledTraceContextV1>,
        initial_rpc_scope: Option<RpcGenerationScope>,
        attempted_authority: Option<ReliableInputAttemptAuthority>,
        effect_may_have_reached: bool,
    },
    PaneWrite {
        request: ReliablePaneWriteV1,
        reserved_serial_end: InputSerial,
        initial_rpc_scope: Option<RpcGenerationScope>,
        attempted_authority: Option<ReliableInputAttemptAuthority>,
        effect_may_have_reached: bool,
        delivery: Arc<ReliablePaneWriteDelivery>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReliablePaneWriteFailure {
    UnsupportedCodec,
    QueueFull,
    SchedulerRejected,
    PaneRetired,
    DomainDetached,
    ServerRestartAfterAmbiguousAttempt,
    Indeterminate,
    DefinitelyNotApplied,
    ProtocolError,
}

impl ReliablePaneWriteFailure {
    fn label(self) -> &'static str {
        match self {
            Self::UnsupportedCodec => "unsupported_codec",
            Self::QueueFull => "queue_full",
            Self::SchedulerRejected => "scheduler_rejected",
            Self::PaneRetired => "pane_retired",
            Self::DomainDetached => "domain_detached",
            Self::ServerRestartAfterAmbiguousAttempt => "server_restart_after_ambiguous_attempt",
            Self::Indeterminate => "indeterminate",
            Self::DefinitelyNotApplied => "definitely_not_applied",
            Self::ProtocolError => "protocol_error",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::UnsupportedCodec => {
                "The connected mux server must be upgraded before it can accept reliable pane input."
            }
            Self::QueueFull => "The bounded pane-input queue is full; input was not accepted.",
            Self::SchedulerRejected => {
                "The input scheduler rejected pane input before queue ownership transfer."
            }
            Self::PaneRetired => "The target pane retired before accepted input was delivered.",
            Self::DomainDetached => {
                "The remote domain detached before accepted input was delivered."
            }
            Self::ServerRestartAfterAmbiguousAttempt => {
                "The mux server restarted after an ambiguous write; replay was quarantined to prevent duplicate input."
            }
            Self::Indeterminate => {
                "The mux could not determine the exact applied input prefix; replay was quarantined."
            }
            Self::DefinitelyNotApplied => {
                "The remote pane writer rejected accepted input without applying bytes."
            }
            Self::ProtocolError => {
                "The reliable pane-input protocol returned an invalid terminal result."
            }
        }
    }

    fn io_kind(self) -> std::io::ErrorKind {
        match self {
            Self::QueueFull | Self::SchedulerRejected => std::io::ErrorKind::WouldBlock,
            Self::UnsupportedCodec => std::io::ErrorKind::Unsupported,
            Self::PaneRetired | Self::DomainDetached => std::io::ErrorKind::NotConnected,
            Self::ServerRestartAfterAmbiguousAttempt
            | Self::Indeterminate
            | Self::DefinitelyNotApplied
            | Self::ProtocolError => std::io::ErrorKind::Other,
        }
    }
}

#[derive(Default)]
struct ReliablePaneWriteDeliveryState {
    pending_chunks: usize,
    sticky_failure: Option<ReliablePaneWriteFailure>,
    last_notification: Option<Instant>,
}

struct ReliablePaneWriteDelivery {
    state: Mutex<ReliablePaneWriteDeliveryState>,
    changed: Condvar,
}

impl ReliablePaneWriteDelivery {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ReliablePaneWriteDeliveryState::default()),
            changed: Condvar::new(),
        })
    }

    fn try_accept_chunk(&self) -> Result<(), ReliablePaneWriteFailure> {
        let mut state = self.state.lock();
        if let Some(failure) = state.sticky_failure {
            return Err(failure);
        }
        // Admission is already bounded to RELIABLE_INPUT_QUEUE_CAPACITY live
        // entries, so this counter cannot approach usize exhaustion.
        state.pending_chunks += 1;
        Ok(())
    }

    fn finish_chunk(&self, failure: Option<ReliablePaneWriteFailure>) {
        let mut state = self.state.lock();
        if state.pending_chunks == 0 {
            log::error!("reliable pane-write delivery settled a chunk without accepted ownership");
            state
                .sticky_failure
                .get_or_insert(ReliablePaneWriteFailure::ProtocolError);
        } else {
            state.pending_chunks -= 1;
        }
        if let Some(failure) = failure {
            state.sticky_failure.get_or_insert(failure);
        }
        self.changed.notify_all();
    }

    fn sticky_failure(&self) -> Option<ReliablePaneWriteFailure> {
        self.state.lock().sticky_failure
    }

    #[cfg(test)]
    fn pending_chunks(&self) -> usize {
        self.state.lock().pending_chunks
    }

    /// Atomically distinguish clean settlement, pending ownership, and a
    /// sticky terminal result. Reading failure and pending state separately
    /// could otherwise return a false successful flush when the worker settles
    /// a failed chunk between the two observations.
    fn flush_pending(&self) -> Result<bool, ReliablePaneWriteFailure> {
        let state = self.state.lock();
        if let Some(failure) = state.sticky_failure {
            Err(failure)
        } else {
            Ok(state.pending_chunks != 0)
        }
    }

    fn wait_until_settled(&self) -> Option<ReliablePaneWriteFailure> {
        let mut state = self.state.lock();
        while state.pending_chunks != 0 && state.sticky_failure.is_none() {
            self.changed.wait(&mut state);
        }
        state.sticky_failure
    }

    fn should_notify(&self) -> bool {
        let now = Instant::now();
        let mut state = self.state.lock();
        if state.last_notification.is_some_and(|last| {
            now.saturating_duration_since(last) < RELIABLE_PANE_WRITE_NOTIFICATION_INTERVAL
        }) {
            return false;
        }
        state.last_notification = Some(now);
        true
    }
}

impl QueuedReliableInput {
    fn input_serial(&self) -> InputSerial {
        match &self.payload {
            QueuedReliableInputPayload::Key { request, .. } => request.input_serial,
            QueuedReliableInputPayload::PaneWrite { request, .. } => request.input_serial,
        }
    }

    #[allow(dead_code)]
    fn pane_id(&self) -> PaneId {
        match &self.payload {
            QueuedReliableInputPayload::Key { request, .. } => request.pane_id,
            QueuedReliableInputPayload::PaneWrite { request, .. } => request.pane_id,
        }
    }

    fn estimated_bytes(&self) -> usize {
        match &self.payload {
            QueuedReliableInputPayload::Key { .. } => RELIABLE_KEY_INPUT_ESTIMATED_BYTES,
            QueuedReliableInputPayload::PaneWrite { request, .. } => {
                RELIABLE_PANE_WRITE_ENTRY_OVERHEAD_BYTES.saturating_add(request.data.len())
            }
        }
    }

    fn is_pane_write(&self) -> bool {
        matches!(&self.payload, QueuedReliableInputPayload::PaneWrite { .. })
    }

    fn same_identity(&self, other: &Self) -> bool {
        if !self.registration.same_registration(&other.registration)
            || !Arc::ptr_eq(&self.pane_authority, &other.pane_authority)
        {
            return false;
        }
        match (&self.payload, &other.payload) {
            (
                QueuedReliableInputPayload::Key { request: left, .. },
                QueuedReliableInputPayload::Key { request: right, .. },
            ) => left == right,
            (
                QueuedReliableInputPayload::PaneWrite {
                    request: left,
                    reserved_serial_end: left_end,
                    delivery: left_delivery,
                    ..
                },
                QueuedReliableInputPayload::PaneWrite {
                    request: right,
                    reserved_serial_end: right_end,
                    delivery: right_delivery,
                    ..
                },
            ) => {
                left == right && left_end == right_end && Arc::ptr_eq(left_delivery, right_delivery)
            }
            _ => false,
        }
    }

    fn write_delivery(&self) -> Option<&Arc<ReliablePaneWriteDelivery>> {
        match &self.payload {
            QueuedReliableInputPayload::PaneWrite { delivery, .. } => Some(delivery),
            QueuedReliableInputPayload::Key { .. } => None,
        }
    }

    fn key_request(&self) -> Option<&ReliableKeyEventV1> {
        match &self.payload {
            QueuedReliableInputPayload::Key { request, .. } => Some(request),
            QueuedReliableInputPayload::PaneWrite { .. } => None,
        }
    }

    #[cfg(test)]
    fn key_trace_context(&self) -> Option<SampledTraceContextV1> {
        match &self.payload {
            QueuedReliableInputPayload::Key { trace_context, .. } => *trace_context,
            QueuedReliableInputPayload::PaneWrite { .. } => None,
        }
    }

    fn finish_write(&self, failure: Option<ReliablePaneWriteFailure>) {
        let Some(delivery) = self.write_delivery() else {
            return;
        };
        delivery.finish_chunk(failure);
        if let Some(failure) = failure {
            notify_pane_write_failure(&self.registration, delivery, failure);
        }
    }
}

fn notify_pane_write_failure(
    registration: &PaneRegistrationHandle,
    delivery: &ReliablePaneWriteDelivery,
    failure: ReliablePaneWriteFailure,
) {
    metrics::counter!(
        "mux.client.reliable_pane_write_failure",
        "outcome" => failure.label()
    )
    .increment(1);
    log::error!(
        "reliable pane input failed for pane {}: {}",
        registration.pane_id(),
        failure.message()
    );
    if !delivery.should_notify() {
        return;
    }
    let _ = registration.try_with_current(|current| {
        current.dispatch_alert(Alert::ToastNotification {
            title: Some("FrankenTerm input delivery failed".to_string()),
            body: failure.message().to_string(),
            focus: true,
        });
    });
}

struct ReliableInputQueueState {
    pending: VecDeque<QueuedReliableInput>,
    pending_bytes: usize,
    worker_running: bool,
    domain_detached: bool,
}

pub(crate) struct ReliableInputQueue {
    state: Mutex<ReliableInputQueueState>,
    #[cfg(test)]
    after_claim_generation_barrier: Mutex<Option<ReliableInputClaimGenerationBarrier>>,
    #[cfg(test)]
    after_pane_write_scope_capture_generation_barrier:
        Mutex<Option<ReliableInputClaimGenerationBarrier>>,
    #[cfg(test)]
    after_interactive_scope_capture_generation_barrier:
        Mutex<Option<ReliableInputClaimGenerationBarrier>>,
}

#[cfg(test)]
struct ReliableInputClaimGenerationBarrier {
    peer: crate::client::TestRpcPeer,
    successor_codec_version: usize,
}

enum ReliableInputAttempt {
    Complete(&'static str),
    Progress(&'static str),
    Retry(Duration, &'static str),
    DropOne(&'static str),
    AbortLane(&'static str),
    BindPaneAuthority(ReliablePaneInputAuthority),
    PaneAuthorityRetired(&'static str),
}

enum ReliableInputWireAttempt {
    Unsampled(ReliableKeyEventV1),
    Traced(ReliableKeyEventTracedV1),
}

enum LegacyKeyWireAttempt {
    KeyDown(SendKeyDown),
    KeyUp(SendKeyUp),
}

#[derive(Debug)]
enum ReliableKeyClaimError {
    FifoAuthorityChanged,
    ConnectionIdentityUnavailable,
    ServerRestartAfterAmbiguousAttempt,
    ReliableEffectMayHaveReached,
}

#[derive(Debug)]
enum ReliablePaneWriteClaimError {
    FifoAuthorityChanged,
    ConnectionIdentityUnavailable,
    ServerRestartAfterAmbiguousAttempt,
    ReliableEffectMayHaveReached,
}

fn pane_write_failure_for_outcome(outcome: &'static str) -> ReliablePaneWriteFailure {
    match outcome {
        "unsupported_codec" => ReliablePaneWriteFailure::UnsupportedCodec,
        "client_dropped" | "domain_detached" => ReliablePaneWriteFailure::DomainDetached,
        "server_restart_after_ambiguous_attempt" => {
            ReliablePaneWriteFailure::ServerRestartAfterAmbiguousAttempt
        }
        "outcome_indeterminate" => ReliablePaneWriteFailure::Indeterminate,
        "definitely_not_applied" => ReliablePaneWriteFailure::DefinitelyNotApplied,
        "pane_unavailable" | "pane_registration_mismatch" => ReliablePaneWriteFailure::PaneRetired,
        _ => ReliablePaneWriteFailure::ProtocolError,
    }
}

impl ReliableInputQueue {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ReliableInputQueueState {
                pending: VecDeque::with_capacity(RELIABLE_INPUT_QUEUE_CAPACITY),
                pending_bytes: 0,
                worker_running: false,
                domain_detached: false,
            }),
            #[cfg(test)]
            after_claim_generation_barrier: Mutex::new(None),
            #[cfg(test)]
            after_pane_write_scope_capture_generation_barrier: Mutex::new(None),
            #[cfg(test)]
            after_interactive_scope_capture_generation_barrier: Mutex::new(None),
        })
    }

    #[cfg(test)]
    fn arm_after_claim_generation_barrier(
        &self,
        peer: crate::client::TestRpcPeer,
        successor_codec_version: usize,
    ) {
        let mut barrier = self.after_claim_generation_barrier.lock();
        assert!(
            barrier.is_none(),
            "test generation barrier is already armed"
        );
        *barrier = Some(ReliableInputClaimGenerationBarrier {
            peer,
            successor_codec_version,
        });
    }

    #[cfg(test)]
    fn arm_after_pane_write_scope_capture_generation_barrier(
        &self,
        peer: crate::client::TestRpcPeer,
        successor_codec_version: usize,
    ) {
        let mut barrier = self
            .after_pane_write_scope_capture_generation_barrier
            .lock();
        assert!(
            barrier.is_none(),
            "test pane-write scope-capture generation barrier is already armed"
        );
        *barrier = Some(ReliableInputClaimGenerationBarrier {
            peer,
            successor_codec_version,
        });
    }

    #[cfg(test)]
    fn arm_after_interactive_scope_capture_generation_barrier(
        &self,
        peer: crate::client::TestRpcPeer,
        successor_codec_version: usize,
    ) {
        let mut barrier = self
            .after_interactive_scope_capture_generation_barrier
            .lock();
        assert!(
            barrier.is_none(),
            "test interactive scope-capture generation barrier is already armed"
        );
        *barrier = Some(ReliableInputClaimGenerationBarrier {
            peer,
            successor_codec_version,
        });
    }

    #[cfg(test)]
    fn trigger_after_interactive_scope_capture_generation_barrier(
        &self,
        client: &crate::client::Client,
    ) {
        if let Some(barrier) = self
            .after_interactive_scope_capture_generation_barrier
            .lock()
            .take()
        {
            barrier
                .peer
                .replace_ready_generation(client, barrier.successor_codec_version)
                .expect("test barrier must replace the RPC generation after scope capture");
        }
    }

    #[cfg(test)]
    fn enqueue(
        self: &Arc<Self>,
        client: &Arc<ClientInner>,
        registration: PaneRegistrationHandle,
        pane_authority: Arc<Mutex<Option<ReliablePaneInputAuthority>>>,
        request: ReliableKeyEventV1,
    ) -> anyhow::Result<()> {
        self.enqueue_with_trace_context(client, registration, pane_authority, request, None, None)
            .map(|_| ())
    }

    fn enqueue_with_trace_context(
        self: &Arc<Self>,
        client: &Arc<ClientInner>,
        registration: PaneRegistrationHandle,
        pane_authority: Arc<Mutex<Option<ReliablePaneInputAuthority>>>,
        mut request: ReliableKeyEventV1,
        trace_context: Option<SampledTraceContextV1>,
        initial_rpc_scope: Option<RpcGenerationScope>,
    ) -> anyhow::Result<InputSerial> {
        if let Some(trace_context) = trace_context {
            // The queued request intentionally has no pane authority until its
            // no-effect PDU96 probe completes. Validate the content-free
            // context here; the PDU98 validator enforces exact authority once
            // the first effect-eligible wire attempt is constructed.
            validate_sampled_keypress_trace_context(&trace_context)
                .context("validating sampled reliable key input before queue admission")?;
        }
        let (input_serial, worker_reservation) = {
            let mut state = self.state.lock();
            if state.domain_detached || client.is_detached() {
                bail!("cannot enqueue reliable input for a detached client domain");
            }
            if state.pending.len() >= RELIABLE_INPUT_QUEUE_CAPACITY {
                drop(state);
                metrics::counter!("mux.client.reliable_input_queue", "outcome" => "full")
                    .increment(1);
                bail!(
                    "reliable input queue reached its fixed {}-event capacity",
                    RELIABLE_INPUT_QUEUE_CAPACITY
                );
            }
            if state
                .pending_bytes
                .checked_add(RELIABLE_KEY_INPUT_ESTIMATED_BYTES)
                .is_none_or(|bytes| bytes > RELIABLE_INPUT_QUEUE_BYTE_CAPACITY)
            {
                drop(state);
                metrics::counter!("mux.client.reliable_input_queue", "outcome" => "byte_full")
                    .increment(1);
                bail!(
                    "reliable input queue reached its fixed {}-byte capacity",
                    RELIABLE_INPUT_QUEUE_BYTE_CAPACITY
                );
            }
            if request.input_serial.is_empty() {
                request.input_serial = InputSerial::try_now()
                    .ok_or_else(|| anyhow::anyhow!("process-local input serial space exhausted"))?;
            }
            request
                .validate()
                .context("validating reliable key input before queue admission")?;
            let input_serial = request.input_serial;
            let worker_reservation = if state.worker_running {
                None
            } else {
                let reservation = match promise::spawn::try_reserve_main_thread(
                    promise::spawn::MainThreadServiceClass::Input,
                    64 * 1024,
                ) {
                    promise::spawn::MainThreadReservationOutcome::Reserved(reservation) => {
                        reservation
                    }
                    rejected => {
                        drop(state);
                        metrics::counter!(
                            "mux.client.reliable_input_queue",
                            "outcome" => "scheduler_rejected"
                        )
                        .increment(1);
                        bail!(
                            "main-thread scheduler rejected reliable-input worker before queue mutation: {rejected:?}"
                        );
                    }
                };
                state.worker_running = true;
                Some(reservation)
            };
            state.pending_bytes += RELIABLE_KEY_INPUT_ESTIMATED_BYTES;
            state.pending.push_back(QueuedReliableInput {
                registration,
                pane_authority,
                payload: QueuedReliableInputPayload::Key {
                    request,
                    trace_context,
                    initial_rpc_scope,
                    attempted_authority: None,
                    effect_may_have_reached: false,
                },
            });
            (input_serial, worker_reservation)
        };
        metrics::counter!("mux.client.reliable_input_queue", "outcome" => "enqueued").increment(1);
        if let Some(reservation) = worker_reservation {
            Self::start_worker_now(Arc::clone(self), Arc::downgrade(client), reservation);
        }
        Ok(input_serial)
    }

    fn enqueue_pane_write(
        self: &Arc<Self>,
        client: &Arc<ClientInner>,
        registration: PaneRegistrationHandle,
        remote_pane_id: PaneId,
        pane_authority: Arc<Mutex<Option<ReliablePaneInputAuthority>>>,
        delivery: Arc<ReliablePaneWriteDelivery>,
        data: &[u8],
    ) -> std::io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        let rpc = client.client.rpc_scope();
        // Peers older than reliable pane writes (codec 46, and 61..=63, e.g. a
        // 0.15.1 mux) take the legacy PDU9 WriteToPane path rather than having
        // their input refused (release-wave B-M5). Only a dialect older than
        // every supported one is refused.
        let codec_version = rpc.agreed_codec_version();
        if codec_version.is_some_and(|version| version < LEGACY46_CODEC_VERSION) {
            notify_pane_write_failure(
                &registration,
                &delivery,
                ReliablePaneWriteFailure::UnsupportedCodec,
            );
            return Err(std::io::Error::new(
                ReliablePaneWriteFailure::UnsupportedCodec.io_kind(),
                ReliablePaneWriteFailure::UnsupportedCodec.message(),
            ));
        }
        let (accepted, worker_reservation) = {
            let mut state = self.state.lock();
            if state.domain_detached || client.is_detached() {
                drop(state);
                notify_pane_write_failure(
                    &registration,
                    &delivery,
                    ReliablePaneWriteFailure::DomainDetached,
                );
                return Err(std::io::Error::new(
                    ReliablePaneWriteFailure::DomainDetached.io_kind(),
                    ReliablePaneWriteFailure::DomainDetached.message(),
                ));
            }
            let remaining_bytes =
                RELIABLE_INPUT_QUEUE_BYTE_CAPACITY.saturating_sub(state.pending_bytes);
            let payload_budget =
                remaining_bytes.saturating_sub(RELIABLE_PANE_WRITE_ENTRY_OVERHEAD_BYTES);
            if state.pending.len() >= RELIABLE_INPUT_QUEUE_CAPACITY || payload_budget == 0 {
                drop(state);
                notify_pane_write_failure(
                    &registration,
                    &delivery,
                    ReliablePaneWriteFailure::QueueFull,
                );
                return Err(std::io::Error::new(
                    ReliablePaneWriteFailure::QueueFull.io_kind(),
                    ReliablePaneWriteFailure::QueueFull.message(),
                ));
            }
            let accepted = data
                .len()
                .min(MAX_RELIABLE_PANE_WRITE_DATA_BYTES)
                .min(payload_budget);
            let Some((input_serial, reserved_serial_end)) = InputSerial::try_reserve(accepted)
            else {
                return Err(std::io::Error::other(
                    "process-local pane-write serial space exhausted",
                ));
            };
            let request = ReliablePaneWriteV1 {
                pane_id: remote_pane_id,
                pane_registration: None,
                input_serial,
                data: data[..accepted].to_vec(),
            };
            request.validate().map_err(std::io::Error::other)?;
            let worker_reservation = if state.worker_running {
                None
            } else {
                let reservation = match promise::spawn::try_reserve_main_thread(
                    promise::spawn::MainThreadServiceClass::Input,
                    64 * 1024,
                ) {
                    promise::spawn::MainThreadReservationOutcome::Reserved(reservation) => {
                        reservation
                    }
                    rejected => {
                        drop(state);
                        notify_pane_write_failure(
                            &registration,
                            &delivery,
                            ReliablePaneWriteFailure::SchedulerRejected,
                        );
                        return Err(std::io::Error::new(
                            ReliablePaneWriteFailure::SchedulerRejected.io_kind(),
                            format!(
                                "{} ({rejected:?})",
                                ReliablePaneWriteFailure::SchedulerRejected.message()
                            ),
                        ));
                    }
                };
                state.worker_running = true;
                Some(reservation)
            };
            if let Err(failure) = delivery.try_accept_chunk() {
                if worker_reservation.is_some() {
                    state.worker_running = false;
                }
                return Err(std::io::Error::new(failure.io_kind(), failure.message()));
            }
            let entry = QueuedReliableInput {
                registration,
                pane_authority,
                payload: QueuedReliableInputPayload::PaneWrite {
                    request,
                    reserved_serial_end,
                    initial_rpc_scope: Some(rpc),
                    attempted_authority: None,
                    effect_may_have_reached: false,
                    delivery,
                },
            };
            state.pending_bytes = state.pending_bytes.saturating_add(entry.estimated_bytes());
            state.pending.push_back(entry);
            (accepted, worker_reservation)
        };
        metrics::counter!("mux.client.reliable_input_queue", "outcome" => "pane_write_enqueued")
            .increment(1);
        if let Some(reservation) = worker_reservation {
            Self::start_worker_now(Arc::clone(self), Arc::downgrade(client), reservation);
        }
        Ok(accepted)
    }

    fn start_worker_now(
        queue: Arc<Self>,
        client: Weak<ClientInner>,
        reservation: promise::spawn::MainThreadSpawnReservation,
    ) {
        let mut worker: Pin<Box<dyn Future<Output = ()>>> = Box::pin(Self::run(queue, client));
        let waker = futures::task::noop_waker();
        let mut context = TaskContext::from_waker(&waker);
        if worker.as_mut().poll(&mut context).is_pending() {
            reservation.spawn_local(worker).detach();
        }
    }

    async fn run(queue: Arc<Self>, client: Weak<ClientInner>) {
        let mut consecutive_retries = 0u32;
        loop {
            let Some(client) = client.upgrade() else {
                queue.retire("client_dropped");
                return;
            };
            if client.is_detached() {
                return;
            }
            let entry = {
                let mut state = queue.state.lock();
                let entry = state.pending.front().cloned();
                if entry.is_none() {
                    // Linearize the drained transition with enqueue. An
                    // enqueue that follows this unlock observes false and
                    // starts the successor worker; an enqueue before it is
                    // visible here and cannot be stranded.
                    state.worker_running = false;
                }
                entry
            };
            let Some(entry) = entry else {
                metrics::counter!(
                    "mux.client.reliable_input_worker",
                    "outcome" => "drained"
                )
                .increment(1);
                return;
            };
            if entry.registration.try_with_current(|_| ()).is_none() {
                if !queue.fail_front(
                    &entry,
                    "pane_registration_retired",
                    ReliablePaneWriteFailure::PaneRetired,
                ) {
                    return;
                }
                consecutive_retries = 0;
                yield_reliable_input_worker_once().await;
                continue;
            }
            if entry.is_pane_write() {
                // `start_worker_now` polls one step synchronously inside the
                // GUI callback. Yield before byte-PDU construction so that
                // codec sizing, compression planning, and transport
                // reservation never run on that callback.
                yield_reliable_input_worker_once().await;
            }
            let attempt = Self::attempt(&queue, &client, &entry).await;
            if client.is_detached() {
                return;
            }
            match attempt {
                ReliableInputAttempt::Complete(outcome) => {
                    if !queue.complete_front(&entry, outcome) {
                        return;
                    }
                    consecutive_retries = 0;
                    yield_reliable_input_worker_once().await;
                }
                ReliableInputAttempt::Progress(outcome) => {
                    metrics::counter!(
                        "mux.client.reliable_input_attempt",
                        "outcome" => outcome
                    )
                    .increment(1);
                    consecutive_retries = 0;
                    yield_reliable_input_worker_once().await;
                }
                ReliableInputAttempt::DropOne(outcome) => {
                    let failure = pane_write_failure_for_outcome(outcome);
                    let settled = if entry.is_pane_write() {
                        queue.fail_pane_write_stream(&entry, outcome, failure)
                    } else {
                        queue.fail_front(&entry, outcome, failure)
                    };
                    if !settled {
                        return;
                    }
                    consecutive_retries = 0;
                    yield_reliable_input_worker_once().await;
                }
                ReliableInputAttempt::Retry(delay, outcome) => {
                    metrics::counter!(
                        "mux.client.reliable_input_attempt",
                        "outcome" => outcome
                    )
                    .increment(1);
                    promise::spawn::sleep(reliable_input_retry_delay(delay, consecutive_retries))
                        .await;
                    consecutive_retries = consecutive_retries.saturating_add(1);
                }
                ReliableInputAttempt::AbortLane(outcome) => {
                    metrics::counter!(
                        "mux.client.reliable_input_attempt",
                        "outcome" => outcome
                    )
                    .increment(1);
                    let dropped = queue.retire(outcome);
                    note_reliable_input_lane_aborted(outcome, dropped);
                    return;
                }
                ReliableInputAttempt::BindPaneAuthority(pane_authority) => {
                    if !queue.bind_front_pane_authority(&entry, pane_authority) {
                        queue.retire("pane_authority_conflict");
                        return;
                    }
                    consecutive_retries = 0;
                    yield_reliable_input_worker_once().await;
                }
                ReliableInputAttempt::PaneAuthorityRetired(outcome) => {
                    if !queue.retire_front_pane_authority(&entry, outcome) {
                        queue.retire("pane_authority_retirement_conflict");
                        return;
                    }
                    consecutive_retries = 0;
                    yield_reliable_input_worker_once().await;
                }
            }
        }
    }

    async fn attempt(
        queue: &Self,
        client: &Arc<ClientInner>,
        entry: &QueuedReliableInput,
    ) -> ReliableInputAttempt {
        match &entry.payload {
            QueuedReliableInputPayload::Key { .. } => Self::attempt_key(queue, client, entry).await,
            QueuedReliableInputPayload::PaneWrite { .. } => {
                Self::attempt_pane_write(queue, client, entry).await
            }
        }
    }

    async fn attempt_key(
        queue: &Self,
        client: &Arc<ClientInner>,
        entry: &QueuedReliableInput,
    ) -> ReliableInputAttempt {
        let expected_request = entry
            .key_request()
            .expect("key attempt requires a key queue entry");
        let rpc = match queue.take_front_key_rpc_scope(entry) {
            Ok(Some(rpc)) => rpc,
            Ok(None) => client.client.rpc_scope(),
            Err(()) => return ReliableInputAttempt::AbortLane("fifo_authority_changed"),
        };
        let disposition = reliable_input_codec_disposition(rpc.agreed_codec_version());
        match disposition {
            ReliableInputCodecDisposition::AwaitingAuthority => {
                return ReliableInputAttempt::Retry(
                    RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                    "transport_not_ready",
                );
            }
            ReliableInputCodecDisposition::Legacy => {
                return Self::attempt_legacy_key(queue, &rpc, entry).await;
            }
            ReliableInputCodecDisposition::Reliable
            | ReliableInputCodecDisposition::ReliableTraced => {}
        }

        let Some(connection_identity) = rpc.render_connection_identity() else {
            return ReliableInputAttempt::Retry(
                RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                "connection_identity_unavailable",
            );
        };

        let (wire_attempt, consumed_trace_context) = match queue.claim_front_wire_attempt(
            entry,
            disposition,
            connection_identity.session_incarnation,
        ) {
            Ok(attempt) => attempt,
            Err(ReliableKeyClaimError::FifoAuthorityChanged) => {
                return ReliableInputAttempt::AbortLane("fifo_authority_changed");
            }
            Err(ReliableKeyClaimError::ConnectionIdentityUnavailable) => {
                return ReliableInputAttempt::Retry(
                    RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                    "connection_identity_unavailable",
                );
            }
            Err(ReliableKeyClaimError::ServerRestartAfterAmbiguousAttempt) => {
                return ReliableInputAttempt::DropOne("server_restart_after_ambiguous_attempt");
            }
            Err(ReliableKeyClaimError::ReliableEffectMayHaveReached) => {
                return ReliableInputAttempt::Retry(
                    RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                    "codec_downgrade_after_ambiguous_attempt",
                );
            }
        };
        #[cfg(test)]
        if let Some(barrier) = queue.after_claim_generation_barrier.lock().take() {
            barrier
                .peer
                .replace_ready_generation(&client.client, barrier.successor_codec_version)
                .expect("test barrier must replace the RPC generation after the wire claim");
        }
        let request = match &wire_attempt {
            ReliableInputWireAttempt::Unsampled(request) => request,
            ReliableInputWireAttempt::Traced(request) => &request.request,
        };
        let request_had_pane_authority = request.pane_registration.is_some();
        let response = match wire_attempt {
            ReliableInputWireAttempt::Unsampled(request) => {
                rpc.reliable_key_event_v1(request).await
            }
            ReliableInputWireAttempt::Traced(request) => {
                rpc.reliable_key_event_traced_v1(request).await
            }
        };
        let response = match response {
            Ok(response) => response,
            Err(error) if error.root_cause().is::<crate::client::RpcTransportError>() => {
                let transport = error
                    .root_cause()
                    .downcast_ref::<crate::client::RpcTransportError>()
                    .expect("root-cause type was checked above");
                if transport.delivery_certainty()
                    == crate::client::RpcDeliveryCertainty::DefinitelyNotSent
                {
                    if !queue.restore_front_trace_context(entry, consumed_trace_context) {
                        return ReliableInputAttempt::AbortLane("trace_context_restore_conflict");
                    }
                } else if request_had_pane_authority && !queue.set_front_key_ambiguity(entry, true)
                {
                    return ReliableInputAttempt::AbortLane("fifo_authority_changed");
                }
                return ReliableInputAttempt::Retry(
                    RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                    "transport_retired",
                );
            }
            Err(error) if error.root_cause().is::<ClientOutboundAdmissionError>() => {
                if !queue.restore_front_trace_context(entry, consumed_trace_context) {
                    return ReliableInputAttempt::AbortLane("trace_context_restore_conflict");
                }
                return ReliableInputAttempt::Retry(
                    RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                    "outbound_admission_full",
                );
            }
            Err(error)
                if crate::client::is_definitely_not_sent_reliable_trace_dialect_rejection(
                    &error,
                ) =>
            {
                if !queue.restore_front_trace_context(entry, consumed_trace_context) {
                    return ReliableInputAttempt::AbortLane("trace_context_restore_conflict");
                }
                return ReliableInputAttempt::Retry(
                    Duration::ZERO,
                    "trace_dialect_generation_changed",
                );
            }
            Err(error) => {
                log::warn!("reliable key protocol attempt failed terminally: {error:#}");
                return ReliableInputAttempt::AbortLane("protocol_error");
            }
        };
        if response.pane_id != expected_request.pane_id
            || response.input_serial != expected_request.input_serial
        {
            log::warn!(
                "reliable key response identity mismatch: expected pane={} serial={}, got pane={} serial={}",
                expected_request.pane_id,
                expected_request.input_serial.get(),
                response.pane_id,
                response.input_serial.get(),
            );
            return ReliableInputAttempt::AbortLane("response_identity_mismatch");
        }
        match response.outcome {
            ReliableKeyEventOutcomeV1::Applied => ReliableInputAttempt::Complete("applied"),
            ReliableKeyEventOutcomeV1::DuplicateApplied => {
                ReliableInputAttempt::Complete("duplicate_applied")
            }
            ReliableKeyEventOutcomeV1::Retry(retry) => {
                let (retry_after_ns, outcome, effect_may_have_reached) = match retry {
                    ReliableKeyEventRetryV1::SchedulerFull(pressure) => {
                        (pressure.retry_after_ns, "scheduler_full", false)
                    }
                    ReliableKeyEventRetryV1::SchedulerRetired(pressure) => {
                        (pressure.retry_after_ns, "scheduler_retired", false)
                    }
                    ReliableKeyEventRetryV1::SchedulerUnavailable { retry_after_ns } => {
                        (retry_after_ns, "scheduler_unavailable", false)
                    }
                    ReliableKeyEventRetryV1::DuplicatePending { retry_after_ns } => {
                        (retry_after_ns, "duplicate_pending", true)
                    }
                    ReliableKeyEventRetryV1::ClientRegistrationTransition { retry_after_ns } => {
                        (retry_after_ns, "client_registration_transition", false)
                    }
                    ReliableKeyEventRetryV1::PaneAuthorityRequired { pane_registration } => {
                        if !queue.set_front_key_ambiguity(entry, false) {
                            return ReliableInputAttempt::AbortLane("fifo_authority_changed");
                        }
                        return if !request_had_pane_authority {
                            ReliableInputAttempt::BindPaneAuthority(ReliablePaneInputAuthority {
                                session_incarnation: connection_identity.session_incarnation,
                                pane_registration,
                            })
                        } else {
                            log::warn!(
                                "server requested pane authority after the reliable key request already carried one"
                            );
                            ReliableInputAttempt::AbortLane("repeated_pane_authority_probe")
                        };
                    }
                };
                if !queue.set_front_key_ambiguity(entry, effect_may_have_reached) {
                    return ReliableInputAttempt::AbortLane("fifo_authority_changed");
                }
                ReliableInputAttempt::Retry(Duration::from_nanos(retry_after_ns), outcome)
            }
            ReliableKeyEventOutcomeV1::Rejected(rejection) => match rejection {
                ReliableKeyEventRejectionV1::PaneUnavailable => {
                    ReliableInputAttempt::PaneAuthorityRetired("pane_unavailable")
                }
                ReliableKeyEventRejectionV1::PaneRegistrationMismatch => {
                    ReliableInputAttempt::PaneAuthorityRetired("pane_registration_mismatch")
                }
                ReliableKeyEventRejectionV1::ClientLedgerUnavailable => {
                    ReliableInputAttempt::AbortLane("client_ledger_unavailable")
                }
                ReliableKeyEventRejectionV1::IdentityAuthorityExhausted => {
                    ReliableInputAttempt::AbortLane("identity_authority_exhausted")
                }
                ReliableKeyEventRejectionV1::StaleSerial => {
                    ReliableInputAttempt::AbortLane("stale_serial")
                }
                ReliableKeyEventRejectionV1::IdentityConflict => {
                    ReliableInputAttempt::AbortLane("identity_conflict")
                }
                ReliableKeyEventRejectionV1::OutcomeUnknown => {
                    // This serial cannot be replayed safely, but the server's
                    // terminal ledger still permits the next serial. Dropping
                    // only this event lets an already-queued key-up release a
                    // possibly-applied key-down and preserves unrelated panes.
                    ReliableInputAttempt::DropOne("outcome_unknown")
                }
                ReliableKeyEventRejectionV1::InvalidSchedulerConfiguration => {
                    ReliableInputAttempt::AbortLane("invalid_scheduler_configuration")
                }
            },
        }
    }

    async fn attempt_legacy_key(
        queue: &Self,
        rpc: &RpcGenerationScope,
        entry: &QueuedReliableInput,
    ) -> ReliableInputAttempt {
        let Some(connection_generation) = rpc.connection_generation() else {
            return ReliableInputAttempt::Retry(
                RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                "transport_generation_unavailable",
            );
        };
        let (wire_attempt, consumed_trace_context) =
            match queue.claim_front_legacy_key_attempt(entry, connection_generation) {
                Ok(attempt) => attempt,
                Err(ReliableKeyClaimError::FifoAuthorityChanged) => {
                    return ReliableInputAttempt::AbortLane("fifo_authority_changed");
                }
                Err(ReliableKeyClaimError::ConnectionIdentityUnavailable) => {
                    return ReliableInputAttempt::Retry(
                        RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                        "connection_identity_unavailable",
                    );
                }
                Err(ReliableKeyClaimError::ServerRestartAfterAmbiguousAttempt) => {
                    return ReliableInputAttempt::DropOne("server_restart_after_ambiguous_attempt");
                }
                Err(ReliableKeyClaimError::ReliableEffectMayHaveReached) => {
                    // A same-server reliable retry remains deduplicable once a
                    // capable generation returns. The legacy dialect has no
                    // serial ledger, so it must not consume ambiguous input.
                    return ReliableInputAttempt::Retry(
                        RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                        "codec_downgrade_after_ambiguous_attempt",
                    );
                }
            };
        let response = match wire_attempt {
            LegacyKeyWireAttempt::KeyDown(request) => rpc.key_down(request).await,
            LegacyKeyWireAttempt::KeyUp(request) => rpc.key_up(request).await,
        };
        match response {
            Ok(_) => ReliableInputAttempt::Complete("legacy_applied"),
            Err(error) if error.root_cause().is::<crate::client::RpcTransportError>() => {
                let transport = error
                    .root_cause()
                    .downcast_ref::<crate::client::RpcTransportError>()
                    .expect("root-cause type was checked above");
                if transport.delivery_certainty()
                    == crate::client::RpcDeliveryCertainty::DefinitelyNotSent
                {
                    if !queue.restore_front_trace_context(entry, consumed_trace_context) {
                        return ReliableInputAttempt::AbortLane("trace_context_restore_conflict");
                    }
                    ReliableInputAttempt::Retry(
                        RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                        "transport_retired",
                    )
                } else {
                    // Legacy key PDUs have no replay ledger. Once physical
                    // delivery is uncertain, at-most-once requires settling
                    // this event without a retry.
                    ReliableInputAttempt::DropOne("outcome_indeterminate")
                }
            }
            Err(error) if error.root_cause().is::<ClientOutboundAdmissionError>() => {
                if !queue.restore_front_trace_context(entry, consumed_trace_context) {
                    return ReliableInputAttempt::AbortLane("trace_context_restore_conflict");
                }
                ReliableInputAttempt::Retry(
                    RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                    "outbound_admission_full",
                )
            }
            Err(error) => {
                log::warn!("legacy key attempt failed terminally: {error:#}");
                ReliableInputAttempt::DropOne("protocol_error")
            }
        }
    }

    async fn attempt_pane_write(
        queue: &Self,
        client: &Arc<ClientInner>,
        entry: &QueuedReliableInput,
    ) -> ReliableInputAttempt {
        let rpc = match queue.take_front_pane_write_rpc_scope(entry) {
            Ok(Some(rpc)) => rpc,
            Ok(None) => client.client.rpc_scope(),
            Err(()) => return ReliableInputAttempt::AbortLane("fifo_authority_changed"),
        };
        #[cfg(test)]
        if let Some(barrier) = queue
            .after_pane_write_scope_capture_generation_barrier
            .lock()
            .take()
        {
            barrier
                .peer
                .replace_ready_generation(&client.client, barrier.successor_codec_version)
                .expect("test barrier must replace the RPC generation after scope capture");
        }
        match rpc.agreed_codec_version() {
            None => {
                return ReliableInputAttempt::Retry(
                    RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                    "transport_not_ready",
                );
            }
            Some(version) if version < RELIABLE_PANE_WRITE_V1_MIN_CODEC_VERSION => {
                return Self::attempt_legacy_pane_write(queue, &rpc, entry).await;
            }
            Some(_) => {}
        }
        let Some(connection_identity) = rpc.render_connection_identity() else {
            return ReliableInputAttempt::Retry(
                RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                "connection_identity_unavailable",
            );
        };
        let request = match queue
            .claim_front_pane_write_attempt(entry, connection_identity.session_incarnation)
        {
            Ok(request) => request,
            Err(ReliablePaneWriteClaimError::FifoAuthorityChanged) => {
                return ReliableInputAttempt::AbortLane("fifo_authority_changed");
            }
            Err(ReliablePaneWriteClaimError::ConnectionIdentityUnavailable) => {
                return ReliableInputAttempt::Retry(
                    RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                    "connection_identity_unavailable",
                );
            }
            Err(ReliablePaneWriteClaimError::ServerRestartAfterAmbiguousAttempt) => {
                return ReliableInputAttempt::DropOne("server_restart_after_ambiguous_attempt");
            }
            Err(ReliablePaneWriteClaimError::ReliableEffectMayHaveReached) => {
                return ReliableInputAttempt::DropOne("outcome_indeterminate");
            }
        };
        let request_had_pane_authority = request.pane_registration.is_some();
        let expected_pane_id = request.pane_id;
        let expected_input_serial = request.input_serial;
        let expected_data_len = request.data.len();
        let response = rpc.reliable_pane_write_v1(request).await;
        let response = match response {
            Ok(response) => response,
            Err(error) if error.root_cause().is::<crate::client::RpcTransportError>() => {
                let transport = error
                    .root_cause()
                    .downcast_ref::<crate::client::RpcTransportError>()
                    .expect("root-cause type was checked above");
                if request_had_pane_authority
                    && transport.delivery_certainty()
                        == crate::client::RpcDeliveryCertainty::OutcomeUnknown
                    && !queue.set_front_pane_write_ambiguity(entry, true)
                {
                    return ReliableInputAttempt::AbortLane("fifo_authority_changed");
                }
                return ReliableInputAttempt::Retry(
                    RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                    "transport_retired",
                );
            }
            Err(error) if error.root_cause().is::<ClientOutboundAdmissionError>() => {
                return ReliableInputAttempt::Retry(
                    RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                    "outbound_admission_full",
                );
            }
            Err(error)
                if crate::client::is_definitely_not_sent_reliable_pane_write_dialect_rejection(
                    &error,
                ) =>
            {
                return if rpc.same_generation(&client.client.rpc_scope()) {
                    // The queue already owns these bytes, but exact dialect
                    // validation proves that none crossed the wire. Retain
                    // them for an automatic capable-generation upgrade.
                    ReliableInputAttempt::Retry(
                        RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                        "unsupported_codec",
                    )
                } else {
                    ReliableInputAttempt::Retry(
                        Duration::ZERO,
                        "pane_write_dialect_generation_changed",
                    )
                };
            }
            Err(error) => {
                log::warn!("reliable pane-write protocol attempt failed terminally: {error:#}");
                return ReliableInputAttempt::DropOne("protocol_error");
            }
        };
        if response.pane_id != expected_pane_id || response.input_serial != expected_input_serial {
            log::warn!(
                "reliable pane-write response identity mismatch: expected pane={} serial={}, got pane={} serial={}",
                expected_pane_id,
                expected_input_serial.get(),
                response.pane_id,
                response.input_serial.get(),
            );
            return ReliableInputAttempt::DropOne("response_identity_mismatch");
        }

        match response.outcome {
            ReliablePaneWriteOutcomeV1::AppliedPrefix { bytes }
            | ReliablePaneWriteOutcomeV1::DuplicateAppliedPrefix { bytes } => {
                let Ok(bytes) = usize::try_from(bytes) else {
                    return ReliableInputAttempt::DropOne("outcome_indeterminate");
                };
                if bytes == 0 || bytes > expected_data_len {
                    log::warn!(
                        "reliable pane-write response claimed prefix {bytes} for exact {}-byte request",
                        expected_data_len
                    );
                    return ReliableInputAttempt::DropOne("outcome_indeterminate");
                }
                match queue.apply_front_pane_write_prefix(entry, bytes) {
                    Ok(true) => ReliableInputAttempt::Complete("applied_prefix"),
                    Ok(false) => ReliableInputAttempt::Progress("partial_prefix_applied"),
                    Err(()) => ReliableInputAttempt::DropOne("outcome_indeterminate"),
                }
            }
            ReliablePaneWriteOutcomeV1::Retry(retry) => {
                let (retry_after_ns, outcome, effect_may_have_reached) = match retry {
                    ReliablePaneWriteRetryV1::Input(ReliableKeyEventRetryV1::SchedulerFull(
                        pressure,
                    )) => (pressure.retry_after_ns, "scheduler_full", false),
                    ReliablePaneWriteRetryV1::Input(ReliableKeyEventRetryV1::SchedulerRetired(
                        pressure,
                    )) => (pressure.retry_after_ns, "scheduler_retired", false),
                    ReliablePaneWriteRetryV1::Input(
                        ReliableKeyEventRetryV1::SchedulerUnavailable { retry_after_ns },
                    ) => (retry_after_ns, "scheduler_unavailable", false),
                    ReliablePaneWriteRetryV1::Input(
                        ReliableKeyEventRetryV1::DuplicatePending { retry_after_ns },
                    ) => (retry_after_ns, "duplicate_pending", true),
                    ReliablePaneWriteRetryV1::Input(
                        ReliableKeyEventRetryV1::ClientRegistrationTransition { retry_after_ns },
                    ) => (retry_after_ns, "client_registration_transition", false),
                    ReliablePaneWriteRetryV1::Input(
                        ReliableKeyEventRetryV1::PaneAuthorityRequired { pane_registration },
                    ) => {
                        return if !request_had_pane_authority {
                            ReliableInputAttempt::BindPaneAuthority(ReliablePaneInputAuthority {
                                session_incarnation: connection_identity.session_incarnation,
                                pane_registration,
                            })
                        } else {
                            ReliableInputAttempt::DropOne("repeated_pane_authority_probe")
                        };
                    }
                    ReliablePaneWriteRetryV1::DefinitelyNotApplied { retry_after_ns } => {
                        (retry_after_ns, "write_zero", false)
                    }
                };
                if !queue.set_front_pane_write_ambiguity(entry, effect_may_have_reached) {
                    return ReliableInputAttempt::AbortLane("fifo_authority_changed");
                }
                ReliableInputAttempt::Retry(Duration::from_nanos(retry_after_ns), outcome)
            }
            ReliablePaneWriteOutcomeV1::Rejected(rejection) => match rejection {
                ReliablePaneWriteRejectionV1::Input(
                    ReliableKeyEventRejectionV1::PaneUnavailable,
                ) => ReliableInputAttempt::PaneAuthorityRetired("pane_unavailable"),
                ReliablePaneWriteRejectionV1::Input(
                    ReliableKeyEventRejectionV1::PaneRegistrationMismatch,
                ) => ReliableInputAttempt::PaneAuthorityRetired("pane_registration_mismatch"),
                ReliablePaneWriteRejectionV1::Input(
                    ReliableKeyEventRejectionV1::OutcomeUnknown,
                ) => ReliableInputAttempt::DropOne("outcome_indeterminate"),
                ReliablePaneWriteRejectionV1::DefinitelyNotApplied => {
                    ReliableInputAttempt::DropOne("definitely_not_applied")
                }
                ReliablePaneWriteRejectionV1::Input(
                    ReliableKeyEventRejectionV1::ClientLedgerUnavailable,
                ) => ReliableInputAttempt::AbortLane("client_ledger_unavailable"),
                ReliablePaneWriteRejectionV1::Input(
                    ReliableKeyEventRejectionV1::IdentityAuthorityExhausted,
                ) => ReliableInputAttempt::AbortLane("identity_authority_exhausted"),
                ReliablePaneWriteRejectionV1::Input(ReliableKeyEventRejectionV1::StaleSerial) => {
                    ReliableInputAttempt::AbortLane("stale_serial")
                }
                ReliablePaneWriteRejectionV1::Input(
                    ReliableKeyEventRejectionV1::IdentityConflict,
                ) => ReliableInputAttempt::AbortLane("identity_conflict"),
                ReliablePaneWriteRejectionV1::Input(
                    ReliableKeyEventRejectionV1::InvalidSchedulerConfiguration,
                ) => ReliableInputAttempt::AbortLane("invalid_scheduler_configuration"),
            },
            ReliablePaneWriteOutcomeV1::Indeterminate => {
                ReliableInputAttempt::DropOne("outcome_indeterminate")
            }
        }
    }

    async fn attempt_legacy_pane_write(
        queue: &Self,
        rpc: &RpcGenerationScope,
        entry: &QueuedReliableInput,
    ) -> ReliableInputAttempt {
        let Some(connection_generation) = rpc.connection_generation() else {
            return ReliableInputAttempt::Retry(
                RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                "transport_generation_unavailable",
            );
        };
        let request =
            match queue.claim_front_legacy_pane_write_attempt(entry, connection_generation) {
                Ok(request) => request,
                Err(ReliablePaneWriteClaimError::FifoAuthorityChanged) => {
                    return ReliableInputAttempt::AbortLane("fifo_authority_changed");
                }
                Err(ReliablePaneWriteClaimError::ConnectionIdentityUnavailable) => {
                    return ReliableInputAttempt::Retry(
                        RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                        "connection_identity_unavailable",
                    );
                }
                Err(ReliablePaneWriteClaimError::ServerRestartAfterAmbiguousAttempt) => {
                    return ReliableInputAttempt::DropOne("server_restart_after_ambiguous_attempt");
                }
                Err(ReliablePaneWriteClaimError::ReliableEffectMayHaveReached) => {
                    return ReliableInputAttempt::DropOne("outcome_indeterminate");
                }
            };

        match rpc.write_to_pane(request).await {
            Ok(_) => ReliableInputAttempt::Complete("legacy_applied"),
            Err(error) if error.root_cause().is::<crate::client::RpcTransportError>() => {
                let transport = error
                    .root_cause()
                    .downcast_ref::<crate::client::RpcTransportError>()
                    .expect("root-cause type was checked above");
                if transport.delivery_certainty()
                    == crate::client::RpcDeliveryCertainty::DefinitelyNotSent
                {
                    ReliableInputAttempt::Retry(
                        RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                        "transport_retired",
                    )
                } else {
                    // Codec 46 has no server-side input ledger. Once the
                    // physical transport may have carried PDU9, replaying it
                    // could duplicate terminal bytes.
                    ReliableInputAttempt::DropOne("outcome_indeterminate")
                }
            }
            Err(error) if error.root_cause().is::<ClientOutboundAdmissionError>() => {
                ReliableInputAttempt::Retry(
                    RELIABLE_INPUT_TRANSPORT_RETRY_DELAY,
                    "outbound_admission_full",
                )
            }
            Err(error) => {
                log::warn!("legacy pane-write attempt failed terminally: {error:#}");
                ReliableInputAttempt::DropOne("outcome_indeterminate")
            }
        }
    }

    fn claim_front_pane_write_attempt(
        &self,
        expected: &QueuedReliableInput,
        current_session: MuxSessionIncarnation,
    ) -> Result<ReliablePaneWriteV1, ReliablePaneWriteClaimError> {
        if current_session.as_bytes() == [0; 16] {
            return Err(ReliablePaneWriteClaimError::ConnectionIdentityUnavailable);
        }
        let current_authority = ReliableInputAttemptAuthority::ServerSession(current_session);
        let mut pane_authority = expected.pane_authority.lock();
        let mut state = self.state.lock();
        let Some(front) = state.pending.front_mut() else {
            return Err(ReliablePaneWriteClaimError::FifoAuthorityChanged);
        };
        if !front.same_identity(expected) {
            return Err(ReliablePaneWriteClaimError::FifoAuthorityChanged);
        }
        let QueuedReliableInputPayload::PaneWrite {
            request,
            attempted_authority,
            effect_may_have_reached,
            ..
        } = &mut front.payload
        else {
            return Err(ReliablePaneWriteClaimError::FifoAuthorityChanged);
        };
        if pane_authority
            .as_ref()
            .is_some_and(|authority| authority.session_incarnation != current_session)
        {
            *pane_authority = None;
        }
        if attempted_authority.is_some_and(|attempted| attempted != current_authority) {
            if *effect_may_have_reached {
                return Err(ReliablePaneWriteClaimError::ServerRestartAfterAmbiguousAttempt);
            }
            *pane_authority = None;
        }
        *attempted_authority = Some(current_authority);
        let mut wire_request = request.clone();
        wire_request.pane_registration = pane_authority
            .as_ref()
            .map(|authority| authority.pane_registration);
        Ok(wire_request)
    }

    fn claim_front_legacy_pane_write_attempt(
        &self,
        expected: &QueuedReliableInput,
        connection_generation: NonZeroU64,
    ) -> Result<WriteToPane, ReliablePaneWriteClaimError> {
        let current_authority =
            ReliableInputAttemptAuthority::LegacyTransport(connection_generation);
        let mut pane_authority = expected.pane_authority.lock();
        let mut state = self.state.lock();
        let Some(front) = state.pending.front_mut() else {
            return Err(ReliablePaneWriteClaimError::FifoAuthorityChanged);
        };
        if !front.same_identity(expected) {
            return Err(ReliablePaneWriteClaimError::FifoAuthorityChanged);
        }
        let QueuedReliableInputPayload::PaneWrite {
            request,
            attempted_authority,
            effect_may_have_reached,
            ..
        } = &mut front.payload
        else {
            return Err(ReliablePaneWriteClaimError::FifoAuthorityChanged);
        };
        if *effect_may_have_reached {
            return if attempted_authority.is_some_and(|attempted| attempted != current_authority) {
                Err(ReliablePaneWriteClaimError::ServerRestartAfterAmbiguousAttempt)
            } else {
                Err(ReliablePaneWriteClaimError::ReliableEffectMayHaveReached)
            };
        }
        // Codec 46 has no durable pane-registration or input-effect ledger.
        // Fence its single non-idempotent attempt to the exact physical
        // transport and never carry a modern server-session authority into it.
        *pane_authority = None;
        *attempted_authority = Some(current_authority);
        Ok(WriteToPane {
            pane_id: request.pane_id,
            data: request.data.clone(),
        })
    }

    fn set_front_pane_write_ambiguity(
        &self,
        expected: &QueuedReliableInput,
        effect_may_have_reached: bool,
    ) -> bool {
        let mut state = self.state.lock();
        let Some(front) = state.pending.front_mut() else {
            return false;
        };
        if !front.same_identity(expected) {
            return false;
        }
        let QueuedReliableInputPayload::PaneWrite {
            effect_may_have_reached: front_ambiguity,
            ..
        } = &mut front.payload
        else {
            return false;
        };
        *front_ambiguity = effect_may_have_reached;
        true
    }

    fn take_front_key_rpc_scope(
        &self,
        expected: &QueuedReliableInput,
    ) -> Result<Option<RpcGenerationScope>, ()> {
        let mut state = self.state.lock();
        let Some(front) = state.pending.front_mut() else {
            return Err(());
        };
        if !front.same_identity(expected) {
            return Err(());
        }
        let QueuedReliableInputPayload::Key {
            initial_rpc_scope, ..
        } = &mut front.payload
        else {
            return Err(());
        };
        Ok(initial_rpc_scope.take())
    }

    fn take_front_pane_write_rpc_scope(
        &self,
        expected: &QueuedReliableInput,
    ) -> Result<Option<RpcGenerationScope>, ()> {
        let mut state = self.state.lock();
        let Some(front) = state.pending.front_mut() else {
            return Err(());
        };
        if !front.same_identity(expected) {
            return Err(());
        }
        let QueuedReliableInputPayload::PaneWrite {
            initial_rpc_scope, ..
        } = &mut front.payload
        else {
            return Err(());
        };
        Ok(initial_rpc_scope.take())
    }

    fn set_front_key_ambiguity(
        &self,
        expected: &QueuedReliableInput,
        effect_may_have_reached: bool,
    ) -> bool {
        let mut state = self.state.lock();
        let Some(front) = state.pending.front_mut() else {
            return false;
        };
        if !front.same_identity(expected) {
            return false;
        }
        let QueuedReliableInputPayload::Key {
            effect_may_have_reached: front_ambiguity,
            ..
        } = &mut front.payload
        else {
            return false;
        };
        *front_ambiguity = effect_may_have_reached;
        true
    }

    fn claim_front_legacy_key_attempt(
        &self,
        expected: &QueuedReliableInput,
        connection_generation: NonZeroU64,
    ) -> Result<(LegacyKeyWireAttempt, Option<SampledTraceContextV1>), ReliableKeyClaimError> {
        let current_authority =
            ReliableInputAttemptAuthority::LegacyTransport(connection_generation);
        let mut pane_authority = expected.pane_authority.lock();
        let mut state = self.state.lock();
        let Some(front) = state.pending.front_mut() else {
            return Err(ReliableKeyClaimError::FifoAuthorityChanged);
        };
        if !front.same_identity(expected) {
            return Err(ReliableKeyClaimError::FifoAuthorityChanged);
        }
        let QueuedReliableInputPayload::Key {
            request,
            trace_context,
            attempted_authority,
            effect_may_have_reached,
            ..
        } = &mut front.payload
        else {
            return Err(ReliableKeyClaimError::FifoAuthorityChanged);
        };
        if *effect_may_have_reached {
            return if attempted_authority.is_some_and(|attempted| attempted != current_authority) {
                Err(ReliableKeyClaimError::ServerRestartAfterAmbiguousAttempt)
            } else {
                Err(ReliableKeyClaimError::ReliableEffectMayHaveReached)
            };
        }
        // Codec-46 has neither a pane-registration ledger nor a durable
        // server-session identity. Never carry modern authority into its
        // non-idempotent key path, and bind this one attempt to the exact
        // physical transport generation instead.
        *pane_authority = None;
        *attempted_authority = Some(current_authority);
        let consumed_trace_context = trace_context.take();
        let wire_attempt = match request.kind {
            ReliableKeyEventKindV1::KeyDown => LegacyKeyWireAttempt::KeyDown(SendKeyDown {
                pane_id: request.pane_id,
                event: request.event.clone(),
                input_serial: request.input_serial,
            }),
            ReliableKeyEventKindV1::KeyUp => LegacyKeyWireAttempt::KeyUp(SendKeyUp {
                pane_id: request.pane_id,
                event: request.event.clone(),
            }),
        };
        Ok((wire_attempt, consumed_trace_context))
    }

    /// Retire one proven applied prefix in place. `Ok(false)` means a suffix
    /// remains at the FIFO front under its next pre-reserved serial; `Ok(true)`
    /// means the caller may remove the fully settled entry.
    fn apply_front_pane_write_prefix(
        &self,
        expected: &QueuedReliableInput,
        applied_bytes: usize,
    ) -> Result<bool, ()> {
        let mut state = self.state.lock();
        let Some(front) = state.pending.front_mut() else {
            return Err(());
        };
        if !front.same_identity(expected) {
            return Err(());
        }
        let QueuedReliableInputPayload::PaneWrite {
            request,
            reserved_serial_end,
            effect_may_have_reached,
            ..
        } = &mut front.payload
        else {
            return Err(());
        };
        if applied_bytes == 0 || applied_bytes > request.data.len() {
            return Err(());
        }
        if applied_bytes == request.data.len() {
            return Ok(true);
        }
        let next_serial = request
            .input_serial
            .get()
            .checked_add(u64::try_from(applied_bytes).map_err(|_| ())?)
            .ok_or(())?;
        let remaining_bytes = request.data.len().checked_sub(applied_bytes).ok_or(())?;
        let suffix_end = next_serial
            .checked_add(
                u64::try_from(remaining_bytes)
                    .map_err(|_| ())?
                    .checked_sub(1)
                    .ok_or(())?,
            )
            .ok_or(())?;
        if suffix_end != reserved_serial_end.get() {
            return Err(());
        }
        request.data = request.data.split_off(applied_bytes);
        request.input_serial = InputSerial::from_millis_since_epoch(next_serial);
        request.pane_registration = None;
        // Preserve the server incarnation that acknowledged the prefix.  A
        // same-server suffix may reuse its pane authority; if the server is
        // replaced before the suffix attempt, `claim_front_pane_write_attempt`
        // sees the incarnation change and safely re-probes instead of sending
        // a stale registration or quarantining a proven-unapplied suffix.
        *effect_may_have_reached = false;
        state.pending_bytes = state.pending_bytes.checked_sub(applied_bytes).ok_or(())?;
        Ok(false)
    }

    fn claim_front_wire_attempt(
        &self,
        expected: &QueuedReliableInput,
        disposition: ReliableInputCodecDisposition,
        current_session: MuxSessionIncarnation,
    ) -> Result<(ReliableInputWireAttempt, Option<SampledTraceContextV1>), ReliableKeyClaimError>
    {
        if current_session.as_bytes() == [0; 16] {
            return Err(ReliableKeyClaimError::ConnectionIdentityUnavailable);
        }
        let current_authority = ReliableInputAttemptAuthority::ServerSession(current_session);
        let mut pane_authority = expected.pane_authority.lock();
        let mut state = self.state.lock();
        let Some(front) = state.pending.front_mut() else {
            return Err(ReliableKeyClaimError::FifoAuthorityChanged);
        };
        if !front.same_identity(expected) {
            return Err(ReliableKeyClaimError::FifoAuthorityChanged);
        }
        let QueuedReliableInputPayload::Key {
            request,
            trace_context,
            attempted_authority,
            effect_may_have_reached,
            ..
        } = &mut front.payload
        else {
            return Err(ReliableKeyClaimError::FifoAuthorityChanged);
        };
        if attempted_authority.is_some_and(|attempted| attempted != current_authority)
            && *effect_may_have_reached
        {
            return Err(ReliableKeyClaimError::ServerRestartAfterAmbiguousAttempt);
        }
        if pane_authority
            .as_ref()
            .is_some_and(|authority| authority.session_incarnation != current_session)
            || attempted_authority.is_some_and(|attempted| attempted != current_authority)
        {
            *pane_authority = None;
        }
        *attempted_authority = Some(current_authority);
        let pane_registration = pane_authority
            .as_ref()
            .map(|authority| authority.pane_registration);
        let mut request = request.clone();
        request.pane_registration = pane_registration;
        // A missing pane-registration identity is a no-effect authority probe,
        // not the first effect-eligible wire attempt. Keep the sampled context
        // queued until the exact authority is bound. Once an authority-bound
        // attempt can reach the pane callback, consume the context exactly
        // once even if this peer is too old for PDU98: a later reconnect must
        // never add K4/K5 to an ambiguous v61 retry.
        let trace_context = if request.pane_registration.is_some() {
            trace_context.take()
        } else {
            None
        };
        let attempt = match (disposition, trace_context) {
            (ReliableInputCodecDisposition::ReliableTraced, Some(trace_context)) => {
                ReliableInputWireAttempt::Traced(ReliableKeyEventTracedV1 {
                    request,
                    trace_context,
                })
            }
            _ => ReliableInputWireAttempt::Unsampled(request),
        };
        Ok((attempt, trace_context))
    }

    fn restore_front_trace_context(
        &self,
        expected: &QueuedReliableInput,
        trace_context: Option<SampledTraceContextV1>,
    ) -> bool {
        let Some(trace_context) = trace_context else {
            return true;
        };
        let mut state = self.state.lock();
        let Some(front) = state.pending.front_mut() else {
            return false;
        };
        if !front.same_identity(expected) {
            return false;
        }
        let QueuedReliableInputPayload::Key {
            trace_context: front_trace_context,
            ..
        } = &mut front.payload
        else {
            return false;
        };
        if front_trace_context.is_some() {
            return false;
        }
        *front_trace_context = Some(trace_context);
        true
    }

    fn complete_front(&self, expected: &QueuedReliableInput, outcome: &'static str) -> bool {
        self.remove_front(expected, outcome, None)
    }

    fn fail_front(
        &self,
        expected: &QueuedReliableInput,
        outcome: &'static str,
        failure: ReliablePaneWriteFailure,
    ) -> bool {
        self.remove_front(expected, outcome, Some(failure))
    }

    /// A terminal byte-stream failure makes every later chunk already owned
    /// by that same `PaneWriter` unsafe to deliver: applying them after a
    /// rejected or indeterminate predecessor would violate stream order. Drop
    /// those chunks together while leaving reliable keys (notably key-up) and
    /// unrelated pane writers in their original FIFO order.
    fn fail_pane_write_stream(
        &self,
        expected: &QueuedReliableInput,
        outcome: &'static str,
        failure: ReliablePaneWriteFailure,
    ) -> bool {
        let mut state = self.state.lock();
        let expected_delivery = expected.write_delivery().filter(|_| {
            state
                .pending
                .front()
                .is_some_and(|front| front.same_identity(expected))
        });
        let Some(expected_delivery) = expected_delivery else {
            // The worker stops on a `false` return. Like `remove_front`, it
            // must give up `worker_running`, or every later enqueue sees a
            // running worker and none is started.
            let domain_detached = state.domain_detached;
            state.worker_running = false;
            drop(state);
            if !domain_detached {
                log::error!(
                    "reliable input FIFO authority changed while failing pane-write serial {}",
                    expected.input_serial().get()
                );
            }
            return false;
        };
        let mut retained = VecDeque::with_capacity(state.pending.len());
        let mut removed = Vec::new();
        while let Some(queued) = state.pending.pop_front() {
            if queued
                .write_delivery()
                .is_some_and(|delivery| Arc::ptr_eq(delivery, expected_delivery))
            {
                removed.push(queued);
            } else {
                retained.push_back(queued);
            }
        }
        state.pending = retained;
        state.pending_bytes = state
            .pending
            .iter()
            .map(QueuedReliableInput::estimated_bytes)
            .sum();
        drop(state);
        for queued in removed {
            queued.finish_write(Some(failure));
        }
        metrics::counter!("mux.client.reliable_input_attempt", "outcome" => outcome).increment(1);
        true
    }

    fn remove_front(
        &self,
        expected: &QueuedReliableInput,
        outcome: &'static str,
        failure: Option<ReliablePaneWriteFailure>,
    ) -> bool {
        let mut state = self.state.lock();
        let matches = state
            .pending
            .front()
            .is_some_and(|front| front.same_identity(expected));
        if !matches {
            let domain_detached = state.domain_detached;
            state.worker_running = false;
            drop(state);
            if domain_detached {
                return false;
            }
            log::error!(
                "reliable input FIFO authority changed while completing serial {}",
                expected.input_serial().get()
            );
            return false;
        }
        let removed = state
            .pending
            .pop_front()
            .expect("matched reliable-input front must remain present");
        state.pending_bytes = state
            .pending_bytes
            .saturating_sub(removed.estimated_bytes());
        drop(state);
        removed.finish_write(failure);
        metrics::counter!("mux.client.reliable_input_attempt", "outcome" => outcome).increment(1);
        true
    }

    fn bind_front_pane_authority(
        &self,
        expected: &QueuedReliableInput,
        pane_authority_binding: ReliablePaneInputAuthority,
    ) -> bool {
        let mut pane_authority = expected.pane_authority.lock();
        if pane_authority.is_some_and(|current| current != pane_authority_binding) {
            return false;
        }
        let state = self.state.lock();
        let matches = state
            .pending
            .front()
            .is_some_and(|front| front.same_identity(expected));
        if !matches {
            return false;
        }
        *pane_authority = Some(pane_authority_binding);
        true
    }

    fn retire_front_pane_authority(
        &self,
        expected: &QueuedReliableInput,
        outcome: &'static str,
    ) -> bool {
        let mut pane_authority = expected.pane_authority.lock();
        let mut state = self.state.lock();
        let matches = state
            .pending
            .front()
            .is_some_and(|front| front.same_identity(expected));
        if !matches {
            return false;
        }
        let mut retained = VecDeque::with_capacity(state.pending.len());
        let mut removed = Vec::new();
        while let Some(queued) = state.pending.pop_front() {
            if queued
                .registration
                .same_registration(&expected.registration)
                && Arc::ptr_eq(&queued.pane_authority, &expected.pane_authority)
            {
                removed.push(queued);
            } else {
                retained.push_back(queued);
            }
        }
        state.pending = retained;
        state.pending_bytes = state
            .pending
            .iter()
            .map(QueuedReliableInput::estimated_bytes)
            .sum();
        *pane_authority = None;
        drop(state);
        drop(pane_authority);
        for queued in removed {
            queued.finish_write(Some(ReliablePaneWriteFailure::PaneRetired));
        }
        metrics::counter!("mux.client.reliable_input_attempt", "outcome" => outcome).increment(1);
        true
    }

    /// Drop every queued input and stop the worker, returning how many queued
    /// inputs were dropped.
    pub(crate) fn retire(&self, outcome: &'static str) -> usize {
        let mut state = self.state.lock();
        let pending = std::mem::take(&mut state.pending);
        state.pending_bytes = 0;
        state.worker_running = false;
        drop(state);
        let dropped = pending.len();
        let failure = pane_write_failure_for_outcome(outcome);
        for queued in pending {
            queued.finish_write(Some(failure));
        }
        metrics::counter!("mux.client.reliable_input_worker", "outcome" => outcome).increment(1);
        dropped
    }

    pub(crate) fn detach_domain(&self, detached: &std::sync::atomic::AtomicBool) {
        use std::sync::atomic::Ordering;

        let mut state = self.state.lock();
        if detached.swap(true, Ordering::AcqRel) {
            return;
        }
        state.domain_detached = true;
        let pending = std::mem::take(&mut state.pending);
        state.pending_bytes = 0;
        state.worker_running = false;
        drop(state);
        for queued in pending {
            queued.finish_write(Some(ReliablePaneWriteFailure::DomainDetached));
        }
        metrics::counter!(
            "mux.client.reliable_input_worker",
            "outcome" => "domain_detached"
        )
        .increment(1);
    }
}

/// The most panes a codec 46 attachment may hold for this client to ask
/// about each of them. The operator's Linux hosts hold 2 to 10 panes each;
/// a swarm host with hundreds stays on first-paint polling.
pub(crate) const LEGACY46_PUSH_TRACKING_MAX_PANES: usize = 32;

/// Whether this client must ask a server at this codec version about a pane
/// before the server pushes that pane's changes, for an attachment holding
/// `attached_panes` panes.
///
/// A server pushes a pane's title, working directory and output only to a
/// session that has already asked about that pane. The paint path asks, but
/// only for panes it draws, so a tab that has never been shown would keep the
/// title it was created or attached with (ft-pzu8b): on 2026-11-13 five agent
/// tabs on codec 46 hosts showed the spinner title they had at a GUI relaunch
/// eight hours earlier while their output kept changing (ft-zxm86).
/// Current-codec servers get one request per pane. A codec 46 server has no
/// push coordinator or admission budgets, so asking subscribes this client to
/// each pane's output unbudgeted. That is the steady state a long-running GUI
/// reaches once every tab has been shown, so it is asked only while the
/// attachment is small (`LEGACY46_PUSH_TRACKING_MAX_PANES`).
pub(crate) fn needs_push_tracking_request(
    agreed_codec_version: Option<usize>,
    attached_panes: usize,
) -> bool {
    match agreed_codec_version {
        None => false,
        Some(LEGACY46_CODEC_VERSION) => attached_panes <= LEGACY46_PUSH_TRACKING_MAX_PANES,
        Some(_) => true,
    }
}

/// Send a pane's configured palette on `rpc` if it is still pending, taking
/// the pending mark so that only one sender sends it. A failed send marks it
/// pending again, for the next time the connection is ready.
///
/// The server answers OSC 4, 10 and 11 colour queries from this palette, and
/// keeps its own default until one arrives. A GUI launch or a reconnect often
/// applies its config before the connection is ready, and a pane attached
/// then registers before it too; neither can send (on 2026-11-13 a relaunch
/// could not send 51 panes' palettes, and nothing sent them later).
fn take_pending_palette_delivery(
    pending: &Arc<AtomicBool>,
    configured_palette: &Mutex<ColorPalette>,
    remote_pane_id: PaneId,
    rpc: &RpcGenerationScope,
) -> Option<impl Future<Output = anyhow::Result<()>> + Send + 'static> {
    if !pending.swap(false, Ordering::AcqRel) {
        return None;
    }
    let request = rpc.set_configured_palette_for_pane(SetPalette {
        pane_id: remote_pane_id,
        palette: Arc::new(configured_palette.lock().clone()),
    });
    let pending = Arc::clone(pending);
    Some(async move {
        let delivered = request.await.map(|_| ());
        if delivered.is_err() {
            pending.store(true, Ordering::Release);
        }
        delivered
    })
}

fn should_process_unilateral_render_delta(
    current_seqno: SequenceNo,
    incoming_seqno: SequenceNo,
    input_dispatch_serial: Option<InputSerial>,
) -> bool {
    incoming_seqno >= current_seqno || input_dispatch_serial.is_some()
}

#[allow(
    dead_code,
    reason = "the render-application endpoint is activated by ft-interactive-systems-performance-4tenz.5.5.10"
)]
#[derive(Clone, Copy, Debug)]
struct ClientRenderApplicationLimits {
    dirty_ranges: usize,
    lines: usize,
    cells: usize,
    hyperlink_spans: usize,
    image_references: usize,
    image_bytes: usize,
    semantic_zones: usize,
    semantic_text_bytes: usize,
    alert_text_bytes: usize,
    title_bytes: usize,
    working_dir_bytes: usize,
    scrollback_rows: usize,
    viewport_cells: usize,
    supports_images: bool,
    supports_semantic_zones: bool,
    supports_palette: bool,
    supports_alerts: bool,
}

impl Default for ClientRenderApplicationLimits {
    fn default() -> Self {
        Self {
            dirty_ranges: MAX_RENDER_APPLICATION_DIRTY_RANGES,
            lines: MAX_RENDER_APPLICATION_LINES,
            cells: MAX_RENDER_APPLICATION_CELLS,
            hyperlink_spans: MAX_RENDER_APPLICATION_HYPERLINK_SPANS,
            image_references: MAX_RENDER_APPLICATION_IMAGE_REFERENCES,
            image_bytes: MAX_RENDER_APPLICATION_IMAGE_BYTES,
            semantic_zones: MAX_RENDER_APPLICATION_SEMANTIC_ZONES,
            semantic_text_bytes: MAX_RENDER_APPLICATION_SEMANTIC_TEXT_BYTES,
            alert_text_bytes: MAX_RENDER_APPLICATION_ALERT_TEXT_BYTES,
            title_bytes: MAX_RENDER_APPLICATION_TITLE_BYTES,
            working_dir_bytes: MAX_RENDER_APPLICATION_WORKING_DIR_BYTES,
            scrollback_rows: MAX_RENDER_APPLICATION_SCROLLBACK_ROWS,
            viewport_cells: MAX_RENDER_APPLICATION_CELLS,
            supports_images: true,
            supports_semantic_zones: true,
            supports_palette: true,
            supports_alerts: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RenderApplicationLogicalIdentity {
    connection_identity: RenderConnectionIdentity,
    connection_generation: u64,
    coordinator_instance: u64,
    scheduler_sequence: u64,
    ledger_instance: u64,
    render_generation: u64,
    ledger_obligation: u64,
    pane_id: PaneId,
    base_state: Option<RenderStateIdentity>,
    resulting_state: RenderStateIdentity,
    kind: RenderApplicationKind,
}

impl RenderApplicationLogicalIdentity {
    fn new(
        connection_identity: RenderConnectionIdentity,
        identity: RenderApplicationIdentity,
    ) -> Self {
        Self {
            connection_identity,
            connection_generation: identity.token.connection_generation,
            coordinator_instance: identity.token.coordinator_instance,
            scheduler_sequence: identity.token.scheduler_sequence,
            ledger_instance: identity.token.ledger_instance,
            render_generation: identity.token.render_generation,
            ledger_obligation: identity.token.ledger_obligation,
            pane_id: identity.pane_id,
            base_state: identity.base_state,
            resulting_state: identity.resulting_state,
            kind: identity.kind,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ClientRenderApplicationCounters {
    pub applications_started: u64,
    pub acknowledgements: u64,
    pub duplicate_acknowledgements: u64,
    pub duplicate_in_progress: u64,
    pub nacks: u64,
    pub cancelled_attempts: u64,
}

#[allow(
    dead_code,
    reason = "the render-application endpoint is activated by ft-interactive-systems-performance-4tenz.5.5.10"
)]
#[derive(Default)]
struct ClientRenderApplicationState {
    active_connection_identity: Option<RenderConnectionIdentity>,
    active_connection_generation: Option<u64>,
    // Provenance of the cached surface, independent of delivery ACK state.
    surface_connection_identity: Option<RenderConnectionIdentity>,
    surface_connection_generation: Option<u64>,
    applied_connection_identity: Option<RenderConnectionIdentity>,
    applied_connection_generation: Option<u64>,
    applied_state: Option<RenderStateIdentity>,
    last_applied: Option<RenderApplicationLogicalIdentity>,
    applying: Option<RenderApplicationLogicalIdentity>,
    counters: ClientRenderApplicationCounters,
}

#[allow(
    dead_code,
    reason = "the render-application endpoint is activated by ft-interactive-systems-performance-4tenz.5.5.10"
)]
enum ClientRenderApplicationBegin {
    Apply,
    DuplicateApplied,
    DuplicateInProgress,
    Nack {
        reason: RenderApplicationNackReason,
        observed_state: RenderApplicationObservedState,
    },
}

#[allow(
    dead_code,
    reason = "the render-application endpoint is activated by ft-interactive-systems-performance-4tenz.5.5.10"
)]
impl ClientRenderApplicationState {
    fn prepare_authoritative_bootstrap(
        &mut self,
        connection_identity: RenderConnectionIdentity,
        connection_generation: u64,
    ) -> bool {
        if self.active_connection_identity == Some(connection_identity)
            && self.active_connection_generation == Some(connection_generation)
        {
            return false;
        }

        self.active_connection_identity = Some(connection_identity);
        self.active_connection_generation = Some(connection_generation);
        self.surface_connection_identity = None;
        self.surface_connection_generation = None;
        self.applied_connection_identity = None;
        self.applied_connection_generation = None;
        self.applied_state = None;
        self.last_applied = None;
        if self.applying.take().is_some() {
            self.counters.cancelled_attempts = self.counters.cancelled_attempts.saturating_add(1);
        }
        true
    }

    fn observation(&self) -> RenderApplicationObservedState {
        self.applied_state.map_or(
            RenderApplicationObservedState::Uninitialized,
            RenderApplicationObservedState::Applied,
        )
    }

    fn begin(
        &mut self,
        expected_connection_identity: Option<RenderConnectionIdentity>,
        expected_connection_generation: Option<u64>,
        expected_pane_id: PaneId,
        connection_identity: RenderConnectionIdentity,
        identity: RenderApplicationIdentity,
    ) -> ClientRenderApplicationBegin {
        if expected_connection_identity != Some(connection_identity)
            || expected_connection_generation != Some(identity.token.connection_generation)
        {
            return ClientRenderApplicationBegin::Nack {
                reason: RenderApplicationNackReason::GenerationMismatch,
                observed_state: self.observation(),
            };
        }
        if identity.pane_id != expected_pane_id {
            return ClientRenderApplicationBegin::Nack {
                reason: RenderApplicationNackReason::MalformedOrIncomplete {
                    component: RenderApplicationComponent::Surface,
                },
                observed_state: RenderApplicationObservedState::NotApplicable,
            };
        }
        if self.active_connection_identity != Some(connection_identity)
            || self.active_connection_generation != Some(identity.token.connection_generation)
        {
            return ClientRenderApplicationBegin::Nack {
                reason: RenderApplicationNackReason::GenerationMismatch,
                observed_state: RenderApplicationObservedState::NotApplicable,
            };
        }

        let logical_identity = RenderApplicationLogicalIdentity::new(connection_identity, identity);
        if self.last_applied == Some(logical_identity)
            && self.applied_state == Some(identity.resulting_state)
        {
            self.counters.duplicate_acknowledgements =
                self.counters.duplicate_acknowledgements.saturating_add(1);
            return ClientRenderApplicationBegin::DuplicateApplied;
        }
        if let Some(applying) = self.applying {
            if applying == logical_identity {
                self.counters.duplicate_in_progress =
                    self.counters.duplicate_in_progress.saturating_add(1);
                return ClientRenderApplicationBegin::DuplicateInProgress;
            }
            return ClientRenderApplicationBegin::Nack {
                reason: RenderApplicationNackReason::ApplicationFailure {
                    stage: RenderApplicationStage::Commit,
                },
                observed_state: RenderApplicationObservedState::NotApplicable,
            };
        }

        if self.applied_state.is_some()
            && (self.applied_connection_identity != Some(connection_identity)
                || self.applied_connection_generation != Some(identity.token.connection_generation))
            && identity.kind == RenderApplicationKind::Delta
        {
            return ClientRenderApplicationBegin::Nack {
                reason: RenderApplicationNackReason::GenerationMismatch,
                observed_state: self.observation(),
            };
        }

        match identity.kind {
            RenderApplicationKind::Delta => {
                let Some(base_state) = identity.base_state else {
                    return ClientRenderApplicationBegin::Nack {
                        reason: RenderApplicationNackReason::MalformedOrIncomplete {
                            component: RenderApplicationComponent::Surface,
                        },
                        observed_state: RenderApplicationObservedState::NotApplicable,
                    };
                };
                match self.applied_state {
                    None => {
                        return ClientRenderApplicationBegin::Nack {
                            reason: RenderApplicationNackReason::BaseMismatch,
                            observed_state: RenderApplicationObservedState::Uninitialized,
                        };
                    }
                    Some(current) if current.render_generation != base_state.render_generation => {
                        return ClientRenderApplicationBegin::Nack {
                            reason: RenderApplicationNackReason::GenerationMismatch,
                            observed_state: RenderApplicationObservedState::Applied(current),
                        };
                    }
                    Some(current) if current.state_sequence < base_state.state_sequence => {
                        return ClientRenderApplicationBegin::Nack {
                            reason: RenderApplicationNackReason::DetectedGap,
                            observed_state: RenderApplicationObservedState::Applied(current),
                        };
                    }
                    Some(current) if current.state_sequence > base_state.state_sequence => {
                        return ClientRenderApplicationBegin::Nack {
                            reason: RenderApplicationNackReason::BaseMismatch,
                            observed_state: RenderApplicationObservedState::Applied(current),
                        };
                    }
                    Some(_) => {}
                }
            }
            RenderApplicationKind::Snapshot => {
                if self.applied_connection_identity == Some(connection_identity)
                    && self.applied_connection_generation
                        == Some(identity.token.connection_generation)
                {
                    if let Some(current) = self.applied_state {
                        if current.render_generation == identity.resulting_state.render_generation
                            && current.state_sequence >= identity.resulting_state.state_sequence
                        {
                            return ClientRenderApplicationBegin::Nack {
                                reason: RenderApplicationNackReason::BaseMismatch,
                                observed_state: RenderApplicationObservedState::Applied(current),
                            };
                        }
                    }
                }
            }
        }

        self.applying = Some(logical_identity);
        self.counters.applications_started = self.counters.applications_started.saturating_add(1);
        ClientRenderApplicationBegin::Apply
    }
}

#[allow(
    dead_code,
    reason = "the render-application endpoint is activated by ft-interactive-systems-performance-4tenz.5.5.10"
)]
struct ClientRenderApplicationGuard<'a> {
    state: &'a Mutex<ClientRenderApplicationState>,
    identity: RenderApplicationLogicalIdentity,
    armed: bool,
}

#[allow(
    dead_code,
    reason = "the render-application endpoint is activated by ft-interactive-systems-performance-4tenz.5.5.10"
)]
impl<'a> ClientRenderApplicationGuard<'a> {
    fn new(
        state: &'a Mutex<ClientRenderApplicationState>,
        connection_identity: RenderConnectionIdentity,
        identity: RenderApplicationIdentity,
    ) -> Self {
        Self {
            state,
            identity: RenderApplicationLogicalIdentity::new(connection_identity, identity),
            armed: true,
        }
    }

    fn acknowledge(mut self) {
        let mut state = self.state.lock();
        if state.applying == Some(self.identity)
            && state.active_connection_identity == Some(self.identity.connection_identity)
            && state.active_connection_generation == Some(self.identity.connection_generation)
        {
            state.applied_connection_generation = Some(self.identity.connection_generation);
            state.applied_connection_identity = Some(self.identity.connection_identity);
            state.applied_state = Some(self.identity.resulting_state);
            state.last_applied = Some(self.identity);
            state.applying = None;
            state.counters.acknowledgements = state.counters.acknowledgements.saturating_add(1);
        }
        self.armed = false;
    }

    fn nack(mut self) {
        let mut state = self.state.lock();
        if state.applying == Some(self.identity) {
            state.applying = None;
            state.counters.nacks = state.counters.nacks.saturating_add(1);
        }
        self.armed = false;
    }
}

impl Drop for ClientRenderApplicationGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = self.state.lock();
        if state.applying == Some(self.identity) {
            state.applying = None;
            state.counters.cancelled_attempts = state.counters.cancelled_attempts.saturating_add(1);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use = "the live delivery integration must send settlements and explicitly coalesce in-progress duplicates"]
#[allow(
    dead_code,
    reason = "the render-application endpoint is activated by ft-interactive-systems-performance-4tenz.5.5.10"
)]
pub(crate) enum ClientRenderApplicationDisposition {
    Settlement(RenderApplicationResult),
    DuplicateInProgress,
    ProtocolViolation(RenderApplicationContractError),
}

#[derive(Default)]
struct ClientSemanticState {
    zones: Vec<SemanticZone>,
    zone_texts: Vec<String>,
    last_exit_code: Option<i32>,
}

struct PreparedClientHistoricalAlerts {
    output: mux::PaneAlertOutput,
    receipts: mux::AdmittedHistoricalAlerts,
    dispatch: mux::FundedPaneAlertDispatch,
    alerts: Vec<Alert>,
}

impl PreparedClientHistoricalAlerts {
    fn prepare<'a>(
        registration: &mux::PaneRegistrationHandle,
        alerts: impl Iterator<Item = &'a Alert>,
    ) -> Result<Option<Self>, mux::pane::PaneActionAdmissionRefusal> {
        use mux::pane::PaneActionAdmissionRefusal as Refusal;
        let mut demands = Vec::new();
        let mut retained = Vec::new();
        let mut bytes = 4096_usize;
        for alert in alerts {
            let Some(demand) = mux::HistoricalAlertDemand::for_alert(alert) else {
                continue;
            };
            if demands.len() == 256 {
                return Err(Refusal::SizeOverflow);
            }
            demands.try_reserve(1).map_err(|_| Refusal::Allocation)?;
            retained.try_reserve(1).map_err(|_| Refusal::Allocation)?;
            bytes = bytes
                .checked_add(match demand {
                    mux::HistoricalAlertDemand::Bell => 0,
                    mux::HistoricalAlertDemand::UserVar { text_bytes } => text_bytes,
                })
                .ok_or(Refusal::SizeOverflow)?;
            demands.push(demand);
            retained.push(alert.clone());
        }
        if demands.is_empty() {
            return Ok(None);
        }
        let output = registration
            .reserve_alert_output()
            .ok_or(Refusal::Retired)?;
        let receipts = output.reserve_historical(&demands)?;
        bytes = bytes
            .checked_add(receipts.retained_bytes())
            .and_then(|n| {
                n.checked_add(
                    retained
                        .capacity()
                        .checked_mul(std::mem::size_of::<Alert>())?,
                )
            })
            .ok_or(Refusal::SizeOverflow)?;
        receipts.check_dispatch_fit(bytes)?;
        let dispatch = mux::FundedPaneAlertDispatch::reserve(bytes)?;
        Ok(Some(Self {
            output,
            receipts,
            dispatch,
            alerts: retained,
        }))
    }

    /// Link FIFO while the RPC commit still owns mutation ordering. The
    /// returned gate is fulfilled only after commit_sync returns successfully;
    /// dropping it aborts delivery. The RPC reader never awaits GUI completion.
    fn publish(self, queue: &mux::PaneAlertDispatchQueue) -> promise::Promise<()> {
        let mut gate = promise::Promise::new();
        let committed = gate.get_future().expect("new historical commit gate");
        let Self {
            output,
            mut receipts,
            dispatch,
            alerts,
        } = self;
        dispatch.publish_stateful(
            queue,
            std::future::ready(()),
            move |mut ordering| async move {
                if committed.await.is_err() {
                    return;
                }
                for alert in &alerts {
                    if !output.dispatch_alert(alert.clone()) {
                        return;
                    }
                }
                // A Lua callback may issue another metadata RPC. The source
                // snapshot waits only for state publication, not that callback.
                ordering.begin_history().await;
                for alert in alerts {
                    if !output.deliver_historical(&mut receipts, &alert) {
                        return;
                    }
                    receipts.finish_delivered().await;
                }
                receipts.finish().await;
                drop(output);
            },
        );
        gate
    }
}

pub struct ClientPane {
    client: Arc<ClientInner>,
    local_pane_id: PaneId,
    pub remote_pane_id: PaneId,
    /// The remote tab holding this pane. A server-side move changes it; only
    /// the topology snapshot that reports the move updates it.
    remote_tab_id: AtomicUsize,
    pub renderable: Arc<Mutex<RenderableState>>,
    configured_palette: Arc<Mutex<ColorPalette>>,
    /// The server has not been sent `configured_palette`: the pane registered,
    /// or its config was applied, before the connection was ready, or the
    /// send failed. `ClientDomain::flush_pending_palettes` sends it once the
    /// connection is ready.
    palette_delivery_pending: Arc<AtomicBool>,
    palette: Mutex<ColorPalette>,
    application_palette: Mutex<bool>,
    writer: Mutex<PaneWriter>,
    mouse: Arc<Mutex<MouseState>>,
    clipboard: Mutex<Option<Arc<dyn Clipboard>>>,
    mouse_grabbed: Mutex<bool>,
    alt_screen_active: Mutex<bool>,
    ignore_next_kill: Mutex<bool>,
    user_vars: Mutex<HashMap<String, String>>,
    historical_alert_dispatch: mux::PaneAlertDispatchQueue,
    config: Mutex<Option<Arc<dyn TerminalConfiguration>>>,
    unseen_output: Mutex<bool>,
    progress: Mutex<Progress>,
    semantic_state: Mutex<ClientSemanticState>,
    #[allow(
        dead_code,
        reason = "the render-application endpoint is activated by ft-interactive-systems-performance-4tenz.5.5.10"
    )]
    render_application_state: Mutex<ClientRenderApplicationState>,
    #[allow(
        dead_code,
        reason = "the render-application endpoint is activated by ft-interactive-systems-performance-4tenz.5.5.10"
    )]
    render_application_limits: ClientRenderApplicationLimits,
    reliable_input_pane_authority: Arc<Mutex<Option<ReliablePaneInputAuthority>>>,
    conditional_input: Mutex<ConditionalPaneInputState>,
    mux_registration: Arc<PaneRegistrationSlot>,
    resize_delivery: Arc<Mutex<ResizeDeliveryState>>,
}

#[allow(
    dead_code,
    reason = "the render-application endpoint is activated by ft-interactive-systems-performance-4tenz.5.5.10"
)]
fn render_application_nack(
    connection_identity: RenderConnectionIdentity,
    identity: RenderApplicationIdentity,
    reason: RenderApplicationNackReason,
    observed_state: RenderApplicationObservedState,
) -> RenderApplicationResult {
    RenderApplicationResult {
        identity,
        outcome: RenderApplicationOutcome::Nack(RenderApplicationNack {
            reason,
            observed_state,
        }),
        connection_identity,
    }
}

#[allow(
    dead_code,
    reason = "the render-application endpoint is activated by ft-interactive-systems-performance-4tenz.5.5.10"
)]
fn render_application_ack(
    connection_identity: RenderConnectionIdentity,
    identity: RenderApplicationIdentity,
) -> RenderApplicationResult {
    RenderApplicationResult {
        identity,
        outcome: RenderApplicationOutcome::Applied {
            applied_state: identity.resulting_state,
        },
        connection_identity,
    }
}

#[allow(
    dead_code,
    reason = "the render-application endpoint is activated by ft-interactive-systems-performance-4tenz.5.5.10"
)]
fn bounded_resource_rejection(
    resource: RenderApplicationResource,
    requested: usize,
    limit: usize,
) -> RenderApplicationNackReason {
    RenderApplicationNackReason::BoundedResourceRejected {
        resource,
        requested: u64::try_from(requested).unwrap_or(u64::MAX),
        limit: u64::try_from(limit).unwrap_or(u64::MAX),
    }
}

#[allow(
    dead_code,
    reason = "the render-application endpoint is activated by ft-interactive-systems-performance-4tenz.5.5.10"
)]
fn validate_render_application_resources(
    update: &RenderApplicationUpdate,
    limits: ClientRenderApplicationLimits,
) -> Result<(), RenderApplicationNackReason> {
    if let Err(error) = update.validate() {
        return Err(match error {
            RenderApplicationContractError::ResourceLimitExceeded {
                resource,
                requested,
                limit,
            } => RenderApplicationNackReason::BoundedResourceRejected {
                resource,
                requested,
                limit,
            },
            RenderApplicationContractError::MalformedSurfaceComponent { component } => {
                RenderApplicationNackReason::MalformedOrIncomplete { component }
            }
            RenderApplicationContractError::TooManyAlerts => bounded_resource_rejection(
                RenderApplicationResource::Alerts,
                update.alerts.len(),
                MAX_RENDER_APPLICATION_ALERTS,
            ),
            RenderApplicationContractError::DuplicateStateAlert => {
                RenderApplicationNackReason::MalformedOrIncomplete {
                    component: RenderApplicationComponent::Alerts,
                }
            }
            _ => RenderApplicationNackReason::MalformedOrIncomplete {
                component: RenderApplicationComponent::Surface,
            },
        });
    }

    if update.surface.dirty_lines.len() > limits.dirty_ranges {
        return Err(bounded_resource_rejection(
            RenderApplicationResource::Lines,
            update.surface.dirty_lines.len(),
            limits.dirty_ranges,
        ));
    }
    let mut prior_end = None;
    for range in &update.surface.dirty_lines {
        if range.is_empty() || prior_end.is_some_and(|end| end > range.start) {
            return Err(RenderApplicationNackReason::MalformedOrIncomplete {
                component: RenderApplicationComponent::Lines,
            });
        }
        prior_end = Some(range.end);
    }
    if update.surface.title.len() > limits.title_bytes {
        return Err(bounded_resource_rejection(
            RenderApplicationResource::Title,
            update.surface.title.len(),
            limits.title_bytes,
        ));
    }
    if let Some(working_dir) = &update.surface.working_dir {
        let requested = working_dir.as_str().len();
        if requested > limits.working_dir_bytes {
            return Err(bounded_resource_rejection(
                RenderApplicationResource::WorkingDirectory,
                requested,
                limits.working_dir_bytes,
            ));
        }
    }
    if update.surface.dimensions.scrollback_rows > limits.scrollback_rows {
        return Err(bounded_resource_rejection(
            RenderApplicationResource::Lines,
            update.surface.dimensions.scrollback_rows,
            limits.scrollback_rows,
        ));
    }
    let viewport_cells = update
        .surface
        .dimensions
        .cols
        .saturating_mul(update.surface.dimensions.viewport_rows);
    if viewport_cells > limits.viewport_cells {
        return Err(bounded_resource_rejection(
            RenderApplicationResource::Dimensions,
            viewport_cells,
            limits.viewport_cells,
        ));
    }

    let line_counts = update
        .surface
        .bonus_lines
        .validate_structure()
        .map_err(|error| {
            let component = match error {
                SerializedLinesStructureError::HyperlinkLineOutOfRange
                | SerializedLinesStructureError::HyperlinkCellRangeOutOfRange => {
                    RenderApplicationComponent::Hyperlinks
                }
                SerializedLinesStructureError::ImageLineMissing
                | SerializedLinesStructureError::ImageCellOutOfRange
                | SerializedLinesStructureError::ImageTextureCoordinatesInvalid => {
                    RenderApplicationComponent::Images
                }
                SerializedLinesStructureError::DuplicateStableRow
                | SerializedLinesStructureError::CellCountOverflow => {
                    RenderApplicationComponent::Lines
                }
            };
            RenderApplicationNackReason::MalformedOrIncomplete { component }
        })?;
    for (resource, requested, limit) in [
        (
            RenderApplicationResource::Lines,
            line_counts.lines,
            limits.lines,
        ),
        (
            RenderApplicationResource::Cells,
            line_counts.cells,
            limits.cells,
        ),
        (
            RenderApplicationResource::Hyperlinks,
            line_counts.hyperlink_spans,
            limits.hyperlink_spans,
        ),
        (
            RenderApplicationResource::Images,
            line_counts.images,
            limits.image_references,
        ),
    ] {
        if requested > limit {
            return Err(bounded_resource_rejection(resource, requested, limit));
        }
    }
    if line_counts.images > 0 && !limits.supports_images {
        return Err(RenderApplicationNackReason::UnsupportedResource {
            resource: RenderApplicationResource::Images,
        });
    }

    if let RenderComponentUpdate::Replace(semantic) = &update.semantic_zones {
        if !limits.supports_semantic_zones {
            return Err(RenderApplicationNackReason::UnsupportedResource {
                resource: RenderApplicationResource::SemanticZones,
            });
        }
        if semantic.zones.len() != semantic.zone_texts.len() {
            return Err(RenderApplicationNackReason::MalformedOrIncomplete {
                component: RenderApplicationComponent::SemanticZones,
            });
        }
        if semantic.zones.len() > limits.semantic_zones {
            return Err(bounded_resource_rejection(
                RenderApplicationResource::SemanticZones,
                semantic.zones.len(),
                limits.semantic_zones,
            ));
        }
        let semantic_text_bytes = semantic.zone_texts.iter().try_fold(0usize, |total, text| {
            total.checked_add(text.len()).ok_or_else(|| {
                bounded_resource_rejection(
                    RenderApplicationResource::SemanticZones,
                    usize::MAX,
                    limits.semantic_text_bytes,
                )
            })
        })?;
        if semantic_text_bytes > limits.semantic_text_bytes {
            return Err(bounded_resource_rejection(
                RenderApplicationResource::SemanticZones,
                semantic_text_bytes,
                limits.semantic_text_bytes,
            ));
        }
        if semantic.zones.iter().any(|zone| {
            zone.start_y > zone.end_y || (zone.start_y == zone.end_y && zone.start_x > zone.end_x)
        }) {
            return Err(RenderApplicationNackReason::MalformedOrIncomplete {
                component: RenderApplicationComponent::SemanticZones,
            });
        }
    }
    if matches!(&update.palette, RenderComponentUpdate::Replace(_)) && !limits.supports_palette {
        return Err(RenderApplicationNackReason::UnsupportedResource {
            resource: RenderApplicationResource::Palette,
        });
    }
    if !update.alerts.is_empty() && !limits.supports_alerts {
        return Err(RenderApplicationNackReason::UnsupportedResource {
            resource: RenderApplicationResource::Alerts,
        });
    }
    let alert_text_bytes = update.alert_text_bytes().unwrap_or(usize::MAX);
    if alert_text_bytes > limits.alert_text_bytes {
        return Err(bounded_resource_rejection(
            RenderApplicationResource::Alerts,
            alert_text_bytes,
            limits.alert_text_bytes,
        ));
    }

    Ok(())
}

/// Validate a whole historical batch before any pane state changes. Keeping
/// only borrowed replacements also bounds scratch space by the admitted alert
/// population, without cloning the complete retained variable map.
fn validate_user_var_updates<'a>(
    current: &HashMap<String, String>,
    updates: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> anyhow::Result<()> {
    let mut updates = updates.into_iter().peekable();
    if updates.peek().is_none() {
        return Ok(());
    }
    let mut count = current.len();
    if count > MAX_CLIENT_USER_VARS {
        bail!("client user-variable map exceeds {MAX_CLIENT_USER_VARS} entries");
    }
    let mut bytes = current.iter().try_fold(0usize, |bytes, (name, value)| {
        bytes
            .checked_add(name.len())
            .and_then(|bytes| bytes.checked_add(value.len()))
            .filter(|bytes| *bytes <= MAX_CLIENT_USER_VAR_TEXT_BYTES)
            .context("client user-variable text limit exceeded")
    })?;
    let mut replacements: HashMap<&str, usize> = HashMap::new();
    for (name, value) in updates {
        let previous = replacements
            .get(name)
            .copied()
            .or_else(|| current.get(name).map(String::len));
        if let Some(previous) = previous {
            bytes = bytes
                .checked_sub(previous)
                .context("client user-variable text accounting underflow")?;
        } else {
            count += 1;
            if count > MAX_CLIENT_USER_VARS {
                bail!("client user-variable map exceeds {MAX_CLIENT_USER_VARS} entries");
            }
            bytes = bytes
                .checked_add(name.len())
                .context("client user-variable text accounting overflow")?;
        }
        bytes = bytes
            .checked_add(value.len())
            .filter(|bytes| *bytes <= MAX_CLIENT_USER_VAR_TEXT_BYTES)
            .context("client user-variable text limit exceeded")?;
        replacements.insert(name, value.len());
    }
    Ok(())
}

impl ClientPane {
    pub(crate) fn has_user_var(&self, name: &str) -> bool {
        self.user_vars.lock().contains_key(name)
    }

    pub(crate) fn apply_user_vars_snapshot(
        &self,
        registration: &PaneRegistrationHandle,
        rpc: &RpcGenerationScope,
        user_vars: HashMap<String, String>,
    ) -> anyhow::Result<bool> {
        rpc.commit_sync(RpcConsumerKind::PaneUnilateral, || {
            registration
                .try_with_current(|current| {
                    if !current.is_same_pane_ref(self) {
                        return false;
                    }
                    let mut current_vars = self.user_vars.lock();
                    if *current_vars == user_vars {
                        return false;
                    }
                    // Absence is authoritative as well: reconnect and resync
                    // must forget variables evicted or removed at the source.
                    *current_vars = user_vars;
                    true
                })
                .unwrap_or(false)
        })
        .map_err(anyhow::Error::new)
    }

    fn owns_forwarded_read(&self, read: &ForwardedLayoutRead) -> bool {
        self.owns_forwarded_source(read.request.pane_id, &read.rpc, &read.registration)
    }

    /// The remote pane, connection generation and registration a forwarded
    /// read started under are all still this pane's.
    fn owns_forwarded_source(
        &self,
        remote_pane_id: PaneId,
        rpc: &RpcGenerationScope,
        registration: &PaneRegistrationHandle,
    ) -> bool {
        remote_pane_id == self.remote_pane_id
            && rpc.same_generation(&self.client.client.rpc_scope())
            && self.mux_registration.load().is_some_and(|current| {
                current.wire_identity() == registration.wire_identity()
                    && current.try_with_current(|_| ()).is_some()
            })
    }

    fn owns_remote_selection(&self, token: &RemoteSelectionAnchor) -> bool {
        !token.0.invalid.load(Ordering::Acquire)
            && token.0.remote_pane_id == self.remote_pane_id
            && token.0.rpc.agreed_codec_version().is_some()
            && token.0.rpc.same_generation(&self.client.client.rpc_scope())
            && self.mux_registration.load().is_some_and(|registration| {
                registration.wire_identity() == token.0.registration.wire_identity()
                    && registration.try_with_current(|_| ()).is_some()
            })
    }

    /// Register actual server-owned coordinates without blocking an input or
    /// paint callback. Retrying Busy keeps the same deduplicated operation ID.
    pub fn capture_remote_selection(
        &self,
        layout: SequenceNo,
        selected_sequence: SequenceNo,
        dimensions: RenderableDimensions,
        points: SelectionPoints,
        pending: &mut Option<RemoteSelectionCapture>,
    ) -> RemoteSelectionCaptureStatus {
        let wire_points = points.map(|point| {
            point.map(|point| SelectionAnchorPointV1 {
                column: point.column,
                row: point.row,
            })
        });
        let rpc = self.client.client.rpc_scope();
        match rpc.agreed_codec_version() {
            Some(version) if version >= SELECTION_ANCHOR_MIN_CODEC_VERSION => {}
            Some(_) => return RemoteSelectionCaptureStatus::Unremappable,
            None => return RemoteSelectionCaptureStatus::Busy,
        }
        if let Some(capture) = pending.as_ref() {
            if capture.layout != layout
                || capture.request.layout.seqno != selected_sequence
                || !same_line_layout_geometry(&capture.request.layout.dimensions, &dimensions)
                || capture.request.points != wire_points
                || !self.owns_remote_selection(&capture.token)
            {
                return RemoteSelectionCaptureStatus::Invalidated;
            }
        } else {
            let Some((current_layout, sequence, current_dimensions, alternate)) =
                self.selection_source_snapshot()
            else {
                return RemoteSelectionCaptureStatus::Busy;
            };
            if current_layout != layout
                || sequence < selected_sequence
                || current_dimensions != dimensions
            {
                return RemoteSelectionCaptureStatus::Invalidated;
            }
            if alternate {
                // Alternate-screen text remains selectable even though its
                // application-owned coordinates cannot survive normal reflow.
                return RemoteSelectionCaptureStatus::Unremappable;
            }
            let Some(registration) = self.mux_registration.load() else {
                return RemoteSelectionCaptureStatus::Invalidated;
            };
            let Ok(operation_id) = NEXT_SELECTION_OPERATION.try_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |current| current.checked_add(1),
            ) else {
                return RemoteSelectionCaptureStatus::Unremappable;
            };
            let token = RemoteSelectionAnchor(Arc::new(RemoteSelectionAnchorInner {
                rpc,
                registration,
                remote_pane_id: self.remote_pane_id,
                operation_id,
                invalid: AtomicBool::new(false),
                resolve: Mutex::new(RemoteSelectionResolve::default()),
                heartbeat: Mutex::new(None),
            }));
            *pending = Some(RemoteSelectionCapture {
                request: CaptureSelectionAnchorV1 {
                    pane_id: self.remote_pane_id,
                    operation_id,
                    layout: LineReadLayout {
                        seqno: selected_sequence,
                        dimensions,
                    },
                    points: wire_points,
                },
                layout,
                token,
                pending: None,
                captured: false,
                started: Instant::now(),
            });
        }
        let capture = pending.as_mut().expect("capture initialized above");
        self.poll_remote_selection_capture(capture)
    }

    /// An admitted capture keeps its original coordinate authority. A resize
    /// before reply delivery must resolve the resulting token, not reinterpret
    /// or discard that request using the replacement viewport coordinates.
    pub fn poll_remote_selection_capture(
        &self,
        capture: &mut RemoteSelectionCapture,
    ) -> RemoteSelectionCaptureStatus {
        if !self.owns_remote_selection(&capture.token) {
            return RemoteSelectionCaptureStatus::Invalidated;
        }
        if capture.captured {
            return RemoteSelectionCaptureStatus::Ready(capture.token.clone());
        }
        if let Some(request) = &capture.pending {
            let Some(result) = request.take() else {
                return if capture.started.elapsed() >= Duration::from_secs(5) {
                    RemoteSelectionCaptureStatus::Unremappable
                } else {
                    RemoteSelectionCaptureStatus::Busy
                };
            };
            capture.pending = None;
            let response = match result {
                Ok(response) => response,
                Err(error) if self.owns_remote_selection(&capture.token) => {
                    log::debug!("selection capture will retry: {error:#}");
                    return if capture.started.elapsed() >= Duration::from_secs(5) {
                        RemoteSelectionCaptureStatus::Unremappable
                    } else {
                        RemoteSelectionCaptureStatus::Busy
                    };
                }
                Err(_) => return RemoteSelectionCaptureStatus::Invalidated,
            };
            if response.pane_id != capture.request.pane_id
                || response.operation_id != capture.request.operation_id
            {
                return RemoteSelectionCaptureStatus::Invalidated;
            }
            match response.outcome {
                SelectionAnchorCaptureOutcomeV1::Captured => {
                    if !self.owns_remote_selection(&capture.token) {
                        return RemoteSelectionCaptureStatus::Invalidated;
                    }
                    if let Err(error) = start_selection_heartbeat(&capture.token) {
                        log::debug!("selection remains unanchored: {error:#}");
                        return RemoteSelectionCaptureStatus::Unremappable;
                    }
                    capture.captured = true;
                    return RemoteSelectionCaptureStatus::Ready(capture.token.clone());
                }
                SelectionAnchorCaptureOutcomeV1::Busy => {}
                SelectionAnchorCaptureOutcomeV1::SourceChanged => {
                    return RemoteSelectionCaptureStatus::Invalidated;
                }
                SelectionAnchorCaptureOutcomeV1::Unsupported
                | SelectionAnchorCaptureOutcomeV1::Capacity => {
                    return RemoteSelectionCaptureStatus::Unremappable;
                }
            }
        }
        // Bound admission and Busy retries, not delivery of an already
        // completed capture. A stalled GUI must still consume the server's
        // token; resolve will independently validate its current lease.
        if capture.started.elapsed() >= Duration::from_secs(5) {
            return RemoteSelectionCaptureStatus::Unremappable;
        }
        // This clone survives a cancelled GUI consumer until the capture reply
        // settles. Its eventual drop releases a token even if that reply is lost
        // to the consumer; server leases cover connection/admission failure.
        let token = capture.token.clone();
        let request = capture.request.clone();
        match start_selection_rpc(
            async move {
                let result = token.0.rpc.capture_selection_anchor(request).await;
                drop(token);
                result
            },
            capture.token.0.registration.clone(),
        ) {
            Ok(request) => capture.pending = Some(request),
            Err(error) => {
                log::debug!("selection capture admission failed: {error:#}");
                capture
                    .token
                    .0
                    .registration
                    .try_with_current(|pane| pane.notify_lines_ready());
            }
        }
        RemoteSelectionCaptureStatus::Busy
    }

    /// Resolve under server authority, then bind those points to the exact
    /// local cache generation. A speculative resize geometry alone is never a
    /// publication witness. Newer output needs the bounded mutation journal's
    /// proof that it did not touch the resolved selected range.
    pub fn remote_selection_anchor_snapshot(
        &self,
        token: &RemoteSelectionAnchor,
    ) -> Result<Option<RemoteSelectionSnapshot>, SelectionReadError> {
        if !self.owns_remote_selection(token) {
            return Err(SelectionReadError::SourceChanged);
        }
        let (layout, sequence, dimensions, alternate) = self
            .selection_source_snapshot()
            .ok_or(SelectionReadError::Busy)?;
        if alternate {
            return Err(SelectionReadError::SourceChanged);
        }
        let mut resolve = token.0.resolve.try_lock().ok_or(SelectionReadError::Busy)?;
        if let Some(pending) = &resolve.pending {
            if let Some(result) = pending.take() {
                resolve.pending = None;
                let response = match result {
                    Ok(response) => response,
                    Err(error) if self.owns_remote_selection(token) => {
                        // An unavailable observation is not source mutation.
                        // Keep the anchor, but authorize no cached coordinates
                        // until a new server response passes every cache fence.
                        log::debug!("selection resolve will retry: {error:#}");
                        return Err(SelectionReadError::Busy);
                    }
                    Err(_) => return Err(SelectionReadError::SourceChanged),
                };
                if response.pane_id != token.0.remote_pane_id
                    || response.operation_id != token.0.operation_id
                {
                    return Err(SelectionReadError::SourceChanged);
                }
                match response.outcome {
                    SelectionAnchorResolveOutcomeV1::Snapshot {
                        layout_floor,
                        sequence,
                        dimensions,
                        points,
                    } => {
                        resolve.snapshot = Some((
                            layout_floor,
                            sequence,
                            dimensions,
                            points.map(|point| {
                                point.map(|point| wezterm_term::screen::SelectionAnchorCoordinate {
                                    column: point.column,
                                    row: point.row,
                                })
                            }),
                        ));
                    }
                    SelectionAnchorResolveOutcomeV1::Busy => {
                        resolve.last_request = None;
                    }
                    SelectionAnchorResolveOutcomeV1::SourceChanged
                    | SelectionAnchorResolveOutcomeV1::Unsupported => {
                        log::debug!(
                            "selection remap refused by owner pane={} operation={} outcome={:?}",
                            token.0.remote_pane_id,
                            token.0.operation_id,
                            response.outcome
                        );
                        token.0.invalid.store(true, Ordering::Release);
                        return Err(SelectionReadError::SourceChanged);
                    }
                }
            }
        }
        let snapshot = match (
            resolve.snapshot_for(layout, sequence, dimensions),
            resolve.requested_checkpoint,
        ) {
            (Some((layout, source, dimensions, Some(points))), Some(checkpoint)) => {
                let cache = self.renderable.try_lock().ok_or(SelectionReadError::Busy)?;
                match cache
                    .validate_remote_selection_remap(layout, source, dimensions, points, checkpoint)
                {
                    Ok((sequence, dimensions)) => {
                        Some((layout, sequence, dimensions, Some(points)))
                    }
                    Err(SelectionReadError::Busy) => None,
                    Err(error) => {
                        log::debug!(
                            "selection remap refused by cache pane={} operation={} reason={:?}",
                            token.0.remote_pane_id,
                            token.0.operation_id,
                            error
                        );
                        return Err(error);
                    }
                }
            }
            _ => None,
        };
        let retry_due = resolve
            .last_request
            .is_none_or(|started| started.elapsed() >= Duration::from_millis(50));
        let needs_request = resolve.requested_layout != Some(layout)
            || (snapshot.is_none() && retry_due)
            || resolve
                .last_request
                .is_none_or(|started| started.elapsed() >= Duration::from_secs(60));
        if resolve.pending.is_none() && needs_request {
            let checkpoint = self
                .renderable
                .try_lock()
                .ok_or(SelectionReadError::Busy)?
                .remote_selection_mutation_checkpoint()?;
            let request = token
                .0
                .rpc
                .resolve_selection_anchor(ResolveSelectionAnchorV1 {
                    pane_id: token.0.remote_pane_id,
                    operation_id: token.0.operation_id,
                });
            match start_selection_rpc(request, token.0.registration.clone()) {
                Ok(pending) => {
                    resolve.pending = Some(pending);
                    resolve.requested_layout = Some(layout);
                    resolve.requested_checkpoint = Some(checkpoint);
                    resolve.last_request = Some(Instant::now());
                    // An old response cannot become a new layout's witness just
                    // because the replacement request has been admitted.
                    resolve.snapshot = None;
                }
                Err(error) => {
                    log::debug!("selection resolve admission failed: {error:#}");
                    token
                        .0
                        .registration
                        .try_with_current(|pane| pane.notify_lines_ready());
                }
            }
        }
        Ok(snapshot)
    }

    /// Observe an ongoing copy without losing mutations of evicted chunks.
    pub fn selection_copy_snapshot(
        &self,
        layout: SequenceNo,
        selected_sequence: SequenceNo,
        rows: Range<StableRowIndex>,
        witness: &mut Option<super::SelectionReadWitness>,
    ) -> Result<(SequenceNo, RenderableDimensions), SelectionReadError> {
        self.renderable
            .try_lock()
            .ok_or(SelectionReadError::Busy)?
            .selection_copy_snapshot(layout, selected_sequence, rows, witness)
    }

    /// Atomically observe cached selection coordinates without blocking the GUI.
    pub fn selection_source_snapshot(
        &self,
    ) -> Option<(SequenceNo, SequenceNo, RenderableDimensions, bool)> {
        let rpc = self.client.client.rpc_scope();
        let version = rpc.agreed_codec_version()?;
        // A successor transport can be ready before its first accepted surface
        // has arrived. Old cached seqno/dimensions
        // are not a source witness for that new endpoint incarnation.
        let application = if version == LEGACY46_CODEC_VERSION {
            None
        } else {
            let application = self.render_application_state.try_lock()?;
            let generation = rpc.connection_generation()?.get();
            let identity = rpc.render_connection_identity()?;
            if application.surface_connection_generation != Some(generation)
                || application.surface_connection_identity != Some(identity)
            {
                return None;
            }
            Some(application)
        };
        let snapshot = self.renderable.try_lock()?.selection_source_snapshot();
        let current = rpc.same_generation(&self.client.client.rpc_scope());
        drop(application);
        current.then_some(snapshot).flatten()
    }

    /// Read a bounded authoritative selection chunk without renderer overlays.
    /// Missing cache rows start the existing asynchronous fetch and return Busy.
    pub fn selection_lines(
        &self,
        layout: SequenceNo,
        sequence: SequenceNo,
        selected_sequence: SequenceNo,
        rows: Range<StableRowIndex>,
    ) -> Result<Vec<Line>, SelectionReadError> {
        self.renderable
            .try_lock()
            .ok_or(SelectionReadError::Busy)?
            .selection_lines(layout, sequence, selected_sequence, rows)
    }

    /// Admit highlighting only over fresh selected rows in the visible cache.
    pub fn selection_paint_rows_ready(
        &self,
        layout: SequenceNo,
        selected_sequence: SequenceNo,
        rows: Range<StableRowIndex>,
    ) -> bool {
        self.renderable.try_lock().is_some_and(|renderable| {
            renderable.selection_paint_rows_ready(layout, selected_sequence, rows)
        })
    }

    pub fn selection_changed_since(
        &self,
        layout: SequenceNo,
        sequence: SequenceNo,
        rows: Range<StableRowIndex>,
    ) -> Result<RangeSet<StableRowIndex>, SelectionReadError> {
        self.renderable
            .try_lock()
            .ok_or(SelectionReadError::Busy)?
            .selection_changed_since(layout, sequence, rows)
    }

    pub(crate) fn new(
        client: &Arc<ClientInner>,
        local_pane_id: PaneId,
        remote_tab_id: TabId,
        remote_pane_id: PaneId,
        size: TerminalSize,
        title: &str,
        alt_screen_active: bool,
    ) -> anyhow::Result<Self> {
        // A pane is not published unless its render-fetch retry wake already
        // owns independent capacity. Render saturation cannot admit this later.
        client.fetch_retry_coordinator.ensure_started()?;
        let (fetch_retry_wake, fetch_retry_rx) = async_channel::bounded(1);
        let mux_registration = Arc::new(PaneRegistrationSlot::default());
        let reliable_input_pane_authority = Arc::new(Mutex::new(None));
        let reliable_pane_write_delivery = ReliablePaneWriteDelivery::new();
        let writer = PaneWriter {
            client: Arc::clone(client),
            remote_pane_id,
            mux_registration: Arc::clone(&mux_registration),
            pane_authority: Arc::clone(&reliable_input_pane_authority),
            delivery: reliable_pane_write_delivery,
        };

        let mouse = Arc::new(Mutex::new(MouseState::new(
            remote_pane_id,
            client.client.clone(),
        )));

        let fetch_limiter =
            RateLimiter::new(|config| config.ratelimit_mux_line_prefetches_per_second);

        let renderable = Arc::new_cyclic(|weak_renderable| {
            Mutex::new(RenderableState {
                inner: RefCell::new(RenderableInner::new(
                    RenderablePaneBinding::new(
                        client,
                        remote_pane_id,
                        local_pane_id,
                        Arc::clone(&mux_registration),
                    ),
                    RenderableDimensions {
                        cols: size.cols as _,
                        viewport_rows: size.rows as _,
                        scrollback_rows: size.rows as _,
                        physical_top: 0,
                        scrollback_top: 0,
                        dpi: size.dpi,
                        pixel_width: size.pixel_width,
                        pixel_height: size.pixel_height,
                        reverse_video: false,
                    },
                    title,
                    alt_screen_active,
                    fetch_limiter,
                    weak_renderable.clone(),
                    fetch_retry_wake,
                )),
            })
        });
        let weak_renderable = Arc::downgrade(&renderable);
        client
            .fetch_retry_coordinator
            .register(local_pane_id, (weak_renderable, fetch_retry_rx))?;

        let config = configuration();
        let palette: ColorPalette = config.resolved_palette.clone().into();

        Ok(Self {
            client: Arc::clone(client),
            mouse,
            remote_pane_id,
            local_pane_id,
            remote_tab_id: AtomicUsize::new(remote_tab_id),
            application_palette: Mutex::new(false),
            renderable,
            writer: Mutex::new(writer),
            configured_palette: Arc::new(Mutex::new(palette.clone())),
            palette_delivery_pending: Arc::new(AtomicBool::new(false)),
            palette: Mutex::new(palette),
            clipboard: Mutex::new(None),
            mouse_grabbed: Mutex::new(false),
            alt_screen_active: Mutex::new(alt_screen_active),
            ignore_next_kill: Mutex::new(false),
            unseen_output: Mutex::new(false),
            user_vars: Mutex::new(HashMap::new()),
            historical_alert_dispatch: mux::PaneAlertDispatchQueue::default(),
            config: Mutex::new(None),
            progress: Mutex::new(Progress::default()),
            semantic_state: Mutex::new(ClientSemanticState::default()),
            render_application_state: Mutex::new(ClientRenderApplicationState::default()),
            render_application_limits: ClientRenderApplicationLimits::default(),
            reliable_input_pane_authority,
            conditional_input: Mutex::new(ConditionalPaneInputState::default()),
            mux_registration,
            resize_delivery: Arc::new(Mutex::new(ResizeDeliveryState::default())),
        })
    }

    pub(crate) fn prepare_render_application_bootstrap(
        &self,
        rpc: &RpcGenerationScope,
    ) -> anyhow::Result<bool> {
        if rpc.agreed_codec_version() == Some(LEGACY46_CODEC_VERSION) {
            // Codec 46 predates the authoritative render-application stream
            // and cannot supply its session identity. Its existing PDU24/25
            // pull renderer remains available; do not fabricate modern
            // authority merely to pass this bootstrap cut.
            return Ok(false);
        }
        let connection_generation = rpc
            .connection_generation()
            .ok_or_else(|| anyhow::anyhow!("render bootstrap has no exact RPC generation"))?
            .get();
        let connection_identity = rpc.render_connection_identity().ok_or_else(|| {
            anyhow::anyhow!("render bootstrap has no committed connection identity")
        })?;
        connection_identity.validate().map_err(anyhow::Error::new)?;
        Ok(self
            .render_application_state
            .lock()
            .prepare_authoritative_bootstrap(connection_identity, connection_generation))
    }

    /// Enqueue one sampled key-down on the same reliable lane as ordinary
    /// PDU96 input. The context is eligible only for the first effect-capable
    /// wire attempt; no-effect authority probes and later retries use PDU96.
    pub fn key_down_with_trace_context(
        &self,
        key: KeyCode,
        mods: KeyModifiers,
        trace_context: SampledTraceContextV1,
    ) -> anyhow::Result<()> {
        self.dispatch_key_down(key, mods, Some(trace_context))
    }

    /// Sampled counterpart to [`Pane::key_up`] with the same first-effect-
    /// capable-attempt rule as [`Self::key_down_with_trace_context`].
    pub fn key_up_with_trace_context(
        &self,
        key: KeyCode,
        mods: KeyModifiers,
        trace_context: SampledTraceContextV1,
    ) -> anyhow::Result<()> {
        self.dispatch_key_up(key, mods, Some(trace_context))
    }

    fn dispatch_key_down(
        &self,
        key: KeyCode,
        mods: KeyModifiers,
        trace_context: Option<SampledTraceContextV1>,
    ) -> anyhow::Result<()> {
        let rpc = self.client.client.rpc_scope();
        let disposition = reliable_input_codec_disposition(rpc.agreed_codec_version());
        #[cfg(test)]
        self.client
            .reliable_input_queue
            .trigger_after_interactive_scope_capture_generation_barrier(&self.client.client);
        let input_serial = if disposition == ReliableInputCodecDisposition::Legacy {
            InputSerial::try_now()
                .ok_or_else(|| anyhow::anyhow!("process-local input serial space exhausted"))?
        } else {
            // The shared reliable queue assigns this identity while holding its
            // admission lock, linearizing key events with pane-byte range
            // reservations from other threads.
            InputSerial::empty()
        };
        let reliable_request = ReliableKeyEventV1 {
            pane_id: self.remote_pane_id,
            pane_registration: None,
            event: KeyEvent {
                key,
                modifiers: mods,
            },
            input_serial,
            kind: ReliableKeyEventKindV1::KeyDown,
        };
        if let Some(trace_context) = trace_context {
            validate_sampled_keypress_trace_context(&trace_context)
                .context("validating sampled reliable key down")?;
        }
        if disposition == ReliableInputCodecDisposition::Legacy {
            let request = rpc.key_down(SendKeyDown {
                pane_id: reliable_request.pane_id,
                event: reliable_request.event,
                input_serial,
            });
            let renderable = self.renderable.lock();
            let mut inner = renderable.inner.borrow_mut();
            dispatch_interactive_rpc(request, "key_down")?;
            inner.input_serial = input_serial;
            inner.predict_from_key_event(key, mods);
            inner.update_last_send();
            return Ok(());
        }
        let registration = self.mux_registration.load().ok_or_else(|| {
            anyhow::anyhow!("client pane is not bound to a live mux registration")
        })?;
        // Keep the same pane authority across bounded admission and prediction
        // publication. The shared reliable FIFO synchronously polls its first
        // RPC attempt in this callback, and a response handler needs this lock
        // before it can record the dispatch fence, so neither can overtake the
        // new prediction.
        let renderable = self.renderable.lock();
        let mut inner = renderable.inner.borrow_mut();
        let input_serial = self
            .client
            .reliable_input_queue
            .enqueue_with_trace_context(
                &self.client,
                registration,
                Arc::clone(&self.reliable_input_pane_authority),
                reliable_request,
                trace_context,
                Some(rpc),
            )?;
        inner.input_serial = input_serial;
        inner.predict_from_key_event(key, mods);
        inner.update_last_send();
        Ok(())
    }

    fn dispatch_key_up(
        &self,
        key: KeyCode,
        mods: KeyModifiers,
        trace_context: Option<SampledTraceContextV1>,
    ) -> anyhow::Result<()> {
        let rpc = self.client.client.rpc_scope();
        let disposition = reliable_input_codec_disposition(rpc.agreed_codec_version());
        #[cfg(test)]
        self.client
            .reliable_input_queue
            .trigger_after_interactive_scope_capture_generation_barrier(&self.client.client);
        let input_serial = if disposition == ReliableInputCodecDisposition::Legacy {
            InputSerial::try_now()
                .ok_or_else(|| anyhow::anyhow!("process-local input serial space exhausted"))?
        } else {
            InputSerial::empty()
        };
        let reliable_request = ReliableKeyEventV1 {
            pane_id: self.remote_pane_id,
            pane_registration: None,
            event: KeyEvent {
                key,
                modifiers: mods,
            },
            input_serial,
            kind: ReliableKeyEventKindV1::KeyUp,
        };
        if let Some(trace_context) = trace_context {
            validate_sampled_keypress_trace_context(&trace_context)
                .context("validating sampled reliable key up")?;
        }
        if disposition == ReliableInputCodecDisposition::Legacy {
            return dispatch_interactive_rpc(
                rpc.key_up(SendKeyUp {
                    pane_id: reliable_request.pane_id,
                    event: reliable_request.event,
                }),
                "key_up",
            );
        }
        let registration = self.mux_registration.load().ok_or_else(|| {
            anyhow::anyhow!("client pane is not bound to a live mux registration")
        })?;
        self.client
            .reliable_input_queue
            .enqueue_with_trace_context(
                &self.client,
                registration,
                Arc::clone(&self.reliable_input_pane_authority),
                reliable_request,
                trace_context,
                Some(rpc),
            )?;
        Ok(())
    }

    #[allow(
        dead_code,
        reason = "the render-application endpoint is activated by ft-interactive-systems-performance-4tenz.5.5.10"
    )]
    fn record_render_application_nack(&self) {
        let mut state = self.render_application_state.lock();
        state.counters.nacks = state.counters.nacks.saturating_add(1);
    }

    #[allow(
        dead_code,
        reason = "the render-application endpoint is activated by ft-interactive-systems-performance-4tenz.5.5.10"
    )]
    pub(crate) fn render_application_counters(&self) -> ClientRenderApplicationCounters {
        self.render_application_state.lock().counters
    }

    pub(crate) async fn apply_render_application(
        &self,
        registration: &mux::PaneRegistrationHandle,
        rpc: &RpcGenerationScope,
        mut update: RenderApplicationUpdate,
    ) -> ClientRenderApplicationDisposition {
        let connection_identity = update.connection_identity;
        let identity = update.identity;
        if let Err(error) = connection_identity
            .validate()
            .and_then(|()| identity.validate())
        {
            return ClientRenderApplicationDisposition::ProtocolViolation(error);
        }
        if let Err(reason) =
            validate_render_application_resources(&update, self.render_application_limits)
        {
            self.record_render_application_nack();
            return ClientRenderApplicationDisposition::Settlement(render_application_nack(
                connection_identity,
                identity,
                reason,
                RenderApplicationObservedState::NotApplicable,
            ));
        }
        let Some(application_deadline) = Instant::now().checked_add(Duration::from_millis(
            u64::from(update.retry_budget.remaining_millis),
        )) else {
            self.record_render_application_nack();
            return ClientRenderApplicationDisposition::Settlement(render_application_nack(
                connection_identity,
                identity,
                RenderApplicationNackReason::ApplicationFailure {
                    stage: RenderApplicationStage::Validate,
                },
                RenderApplicationObservedState::NotApplicable,
            ));
        };

        let expected_connection_generation =
            rpc.connection_generation().map(std::num::NonZeroU64::get);
        let expected_connection_identity = rpc.render_connection_identity();
        let begin = self.render_application_state.lock().begin(
            expected_connection_identity,
            expected_connection_generation,
            self.remote_pane_id,
            connection_identity,
            identity,
        );
        match begin {
            ClientRenderApplicationBegin::DuplicateApplied => {
                return ClientRenderApplicationDisposition::Settlement(render_application_ack(
                    connection_identity,
                    identity,
                ));
            }
            ClientRenderApplicationBegin::DuplicateInProgress => {
                return ClientRenderApplicationDisposition::DuplicateInProgress;
            }
            ClientRenderApplicationBegin::Nack {
                reason,
                observed_state,
            } => {
                self.record_render_application_nack();
                return ClientRenderApplicationDisposition::Settlement(render_application_nack(
                    connection_identity,
                    identity,
                    reason,
                    observed_state,
                ));
            }
            ClientRenderApplicationBegin::Apply => {}
        }

        let guard = ClientRenderApplicationGuard::new(
            &self.render_application_state,
            connection_identity,
            identity,
        );
        let bonus_lines = std::mem::take(&mut update.surface.bonus_lines);
        let bonus_lines = match hydrate_render_application_lines(
            rpc,
            update.surface.pane_id,
            bonus_lines,
            self.render_application_limits.image_bytes,
            application_deadline,
        )
        .await
        {
            Ok(lines) => lines,
            Err(reason) => {
                guard.nack();
                return ClientRenderApplicationDisposition::Settlement(render_application_nack(
                    connection_identity,
                    identity,
                    reason,
                    RenderApplicationObservedState::NotApplicable,
                ));
            }
        };

        let mouse_grabbed = update.surface.mouse_grabbed;
        let alt_screen_active = update.surface.alt_screen_active;
        let kind = identity.kind;
        let surface = update.surface;
        let semantic_zones = update.semantic_zones;
        let palette = update.palette;
        let alerts = update.alerts;
        if Instant::now() >= application_deadline {
            guard.nack();
            return ClientRenderApplicationDisposition::Settlement(render_application_nack(
                connection_identity,
                identity,
                RenderApplicationNackReason::ApplicationFailure {
                    stage: RenderApplicationStage::Commit,
                },
                RenderApplicationObservedState::NotApplicable,
            ));
        }
        let mut historical = match PreparedClientHistoricalAlerts::prepare(
            registration,
            alerts.iter().map(|notification| &notification.alert),
        ) {
            Ok(historical) => historical,
            Err(reason) => {
                if !matches!(reason, mux::pane::PaneActionAdmissionRefusal::Capacity) {
                    // A permanent refusal cannot become an unbounded retry of
                    // the identical render batch on this connection generation.
                    rpc.abort_exact_generation("historical render admission refused");
                }
                guard.nack();
                return ClientRenderApplicationDisposition::Settlement(render_application_nack(
                    connection_identity,
                    identity,
                    RenderApplicationNackReason::ApplicationFailure {
                        stage: RenderApplicationStage::Commit,
                    },
                    RenderApplicationObservedState::NotApplicable,
                ));
            }
        };
        let mut historical_commit = None;
        let mut user_var_limit_error = None;
        let application = rpc.commit_sync(RpcConsumerKind::PaneUnilateral, || {
            let mut geometry_changed = false;
            let result = registration.try_with_current_output(|current| {
                if !current.is_same_pane_ref(self) {
                    return None;
                }
                let mut user_vars = self.user_vars.lock();
                if let Err(error) = validate_user_var_updates(
                    &user_vars,
                    alerts
                        .iter()
                        .filter_map(|notification| match &notification.alert {
                            Alert::SetUserVar { name, value } => {
                                Some((name.as_str(), value.as_str()))
                            }
                            _ => None,
                        }),
                ) {
                    user_var_limit_error = Some(error);
                    return Some(false);
                }
                let applied = {
                    let mut application = self.render_application_state.lock();
                    let renderable = self.renderable.lock();
                    let mut inner = renderable.inner.borrow_mut();
                    let before = inner.dimensions;
                    let applied =
                        inner.apply_render_application_to_surface(surface, bonus_lines, kind);
                    if applied {
                        application.surface_connection_generation =
                            Some(identity.token.connection_generation);
                        application.surface_connection_identity = Some(connection_identity);
                    }
                    geometry_changed =
                        applied && !same_line_layout_geometry(&before, &inner.dimensions);
                    applied
                };
                if !applied {
                    return Some(false);
                }
                // Publish before releasing the map lock. A downstream mux
                // captures its snapshot and FIFO cut under this same lock.
                for NotifyAlert { alert, .. } in &alerts {
                    if let Alert::SetUserVar { name, value } = alert {
                        user_vars.insert(name.clone(), value.clone());
                    }
                }
                if let Some(historical) = historical.take() {
                    historical_commit = Some(historical.publish(&self.historical_alert_dispatch));
                }
                drop(user_vars);
                *self.mouse_grabbed.lock() = mouse_grabbed;
                *self.alt_screen_active.lock() = alt_screen_active;

                if kind == RenderApplicationKind::Snapshot {
                    // Snapshot alert absence is authoritative for latest-value
                    // state. Deltas leave these values untouched unless they
                    // carry the corresponding coalesced alert below.
                    *self.unseen_output.lock() = false;
                    *self.progress.lock() = Progress::None;
                }
                if let RenderComponentUpdate::Replace(semantic) = semantic_zones {
                    *self.semantic_state.lock() = ClientSemanticState {
                        zones: semantic.zones,
                        zone_texts: semantic.zone_texts,
                        last_exit_code: semantic.last_exit_code,
                    };
                }
                if let RenderComponentUpdate::Replace(palette) = palette {
                    let palette = Arc::unwrap_or_clone(palette.palette);
                    *self.application_palette.lock() = palette != *self.configured_palette.lock();
                    *self.palette.lock() = palette;
                    current.dispatch_alert(Alert::PaletteChanged);
                }
                for NotifyAlert { alert, .. } in alerts {
                    match &alert {
                        Alert::SetUserVar { .. } => {}
                        Alert::OutputSinceFocusLost => {
                            *self.unseen_output.lock() = true;
                        }
                        Alert::Progress(progress) => {
                            *self.progress.lock() = progress.clone();
                        }
                        _ => {}
                    }
                    if mux::HistoricalAlertDemand::for_alert(&alert).is_none() {
                        current.dispatch_alert(alert);
                    }
                }
                Some(true)
            });
            if geometry_changed {
                // Release the narrow output lease and renderable lock before
                // reconciling topology. The RPC fence remains held and a fresh
                // exact-registration lease excludes replacement panes.
                registration.try_with_current(|current| current.notify_resize_completed());
            }
            result
        });

        if let Some(error) = user_var_limit_error {
            log::error!(
                "remote pane {} user-variable retention rejected before render mutation: {error:#}",
                self.remote_pane_id
            );
            rpc.abort_exact_generation("client user-variable retention limit exceeded");
        }
        let failure_stage = match application {
            Ok(Some(Some(true))) => {
                if let Some(mut gate) = historical_commit.take() {
                    gate.result(Ok(()));
                }
                guard.acknowledge();
                return ClientRenderApplicationDisposition::Settlement(render_application_ack(
                    connection_identity,
                    identity,
                ));
            }
            Ok(Some(Some(false))) => RenderApplicationStage::ApplySurface,
            Ok(Some(None)) | Ok(None) | Err(_) => RenderApplicationStage::Commit,
        };
        guard.nack();
        ClientRenderApplicationDisposition::Settlement(render_application_nack(
            connection_identity,
            identity,
            RenderApplicationNackReason::ApplicationFailure {
                stage: failure_stage,
            },
            RenderApplicationObservedState::NotApplicable,
        ))
    }

    pub(crate) async fn process_unilateral(
        &self,
        registration: &mux::PaneRegistrationHandle,
        rpc: &RpcGenerationScope,
        pdu: Pdu,
    ) -> anyhow::Result<()> {
        let registration_matches_self = registration
            .try_with_current(|current| current.is_same_pane_ref(self))
            .unwrap_or(false);
        if !registration_matches_self {
            log::trace!(
                "discarding unilateral PDU for mismatched or stale client pane registration {}",
                self.local_pane_id
            );
            return Ok(());
        }

        match pdu {
            Pdu::RenderApplicationUpdate(update) => {
                match self
                    .apply_render_application(registration, rpc, update)
                    .await
                {
                    ClientRenderApplicationDisposition::Settlement(result) => {
                        rpc.render_application_result(result).await?;
                    }
                    ClientRenderApplicationDisposition::DuplicateInProgress => {
                        log::trace!(
                            "duplicate render application already in progress for client pane {}",
                            self.local_pane_id
                        );
                    }
                    ClientRenderApplicationDisposition::ProtocolViolation(error) => {
                        rpc.abort_exact_generation(
                            "render application update violated wire contract",
                        );
                        return Err(anyhow::Error::new(error));
                    }
                }
            }
            Pdu::GetPaneRenderChangesResponse(mut delta) => {
                if delta.pane_id != self.remote_pane_id {
                    bail!(
                        "unilateral render response pane mismatch: expected {}, got {}",
                        self.remote_pane_id,
                        delta.pane_id
                    );
                }
                let mouse_grabbed = delta.mouse_grabbed;
                let alt_screen_active = delta.alt_screen_active;
                let connection_generation = rpc.connection_generation().map(|value| value.get());
                let connection_identity = rpc.render_connection_identity();
                let first_surface = {
                    let application = self.render_application_state.lock();
                    application.surface_connection_generation != connection_generation
                        || application.surface_connection_identity != connection_identity
                };
                let current_seqno = registration.try_with_current(|_| {
                    let renderable = self.renderable.lock();
                    renderable.get_current_seqno()
                });
                let Some(current_seqno) = current_seqno else {
                    return Ok(());
                };
                if !first_surface
                    && !should_process_unilateral_render_delta(
                        current_seqno,
                        delta.seqno,
                        delta.input_serial,
                    )
                {
                    return Ok(());
                }
                let stale_dispatch_ack = !first_surface && current_seqno > delta.seqno;

                let serialized_bonus_lines = std::mem::take(&mut delta.bonus_lines);
                let (bonus_lines, incomplete_image_rows) = if stale_dispatch_ack {
                    // The surface content is stale and will be rejected below. Do
                    // not spend decompression or image-hydration work on it; the
                    // dispatch serial and sequence fence are the only admissible
                    // information in this reordered response.
                    (Vec::new(), Default::default())
                } else {
                    hydrate_lines(rpc, delta.pane_id, serialized_bonus_lines)
                        .await?
                        .into_parts()
                };

                let applied = rpc
                    .commit_sync(RpcConsumerKind::PaneUnilateral, || {
                        let mut geometry_changed = false;
                        let applied = registration
                            .try_with_current_output(|_| {
                                let applied = {
                                    let mut application = self.render_application_state.lock();
                                    let renderable = self.renderable.lock();
                                    let mut inner = renderable.inner.borrow_mut();
                                    let before = inner.dimensions;
                                    let first_surface = application.surface_connection_generation
                                        != connection_generation
                                        || application.surface_connection_identity
                                            != connection_identity;
                                    let applied = inner.apply_connection_surface(
                                        delta,
                                        bonus_lines,
                                        first_surface,
                                    );
                                    if applied {
                                        application.surface_connection_generation =
                                            connection_generation;
                                        application.surface_connection_identity =
                                            connection_identity;
                                    }
                                    geometry_changed = applied
                                        && !same_line_layout_geometry(&before, &inner.dimensions);
                                    if applied {
                                        inner.mark_image_hydration_incomplete_rows(
                                            &incomplete_image_rows,
                                        );
                                    }
                                    applied
                                };
                                if applied {
                                    *self.mouse_grabbed.lock() = mouse_grabbed;
                                    *self.alt_screen_active.lock() = alt_screen_active;
                                }
                                applied
                            })
                            .unwrap_or(false);
                        if geometry_changed {
                            registration
                                .try_with_current(|current| current.notify_resize_completed());
                        }
                        applied
                    })
                    .map_err(anyhow::Error::new)?;
                if !applied {
                    if stale_dispatch_ack {
                        log::trace!(
                            "recorded reordered input dispatch fence without applying stale surface content for client pane {}",
                            self.local_pane_id
                        );
                    } else {
                        log::trace!(
                            "discarding render delta for stale client pane registration {}",
                            self.local_pane_id
                        );
                    }
                }
            }
            Pdu::SetClipboard(SetClipboard {
                clipboard,
                selection,
                ..
            }) => {
                let result = rpc
                    .commit_sync(RpcConsumerKind::PaneUnilateral, || {
                        registration.try_with_current(|current| {
                            if !current.is_same_pane_ref(self) {
                                return Ok(());
                            }
                            let clipboard_handler = { self.clipboard.lock().clone() };
                            match clipboard_handler {
                                Some(clip) => {
                                    log::debug!(
                                        "Pdu::SetClipboard pane={} remote={} {:?} {:?}",
                                        self.local_pane_id,
                                        self.remote_pane_id,
                                        selection,
                                        clipboard
                                    );
                                    clip.set_contents(selection, clipboard)
                                }
                                None => {
                                    log::error!(
                                        "ClientPane: Ignoring SetClipboard request {:?}",
                                        clipboard
                                    );
                                    Ok(())
                                }
                            }
                        })
                    })
                    .map_err(anyhow::Error::new)?;
                if let Some(result) = result {
                    result?;
                }
            }
            Pdu::SetPalette(SetPalette { palette, .. }) => {
                rpc.commit_sync(RpcConsumerKind::PaneUnilateral, || {
                    let _ = registration.try_with_current(|current| {
                        let palette = Arc::unwrap_or_clone(palette);
                        *self.application_palette.lock() =
                            palette != *self.configured_palette.lock();
                        *self.palette.lock() = palette;
                        self.renderable.lock().inner.borrow_mut().make_all_stale();
                        current.dispatch_alert(Alert::PaletteChanged);
                    });
                })
                .map_err(anyhow::Error::new)?;
            }
            Pdu::NotifyAlert(NotifyAlert { alert, .. }) => {
                let mut historical = match PreparedClientHistoricalAlerts::prepare(
                    registration,
                    std::iter::once(&alert),
                ) {
                    Ok(historical) => historical,
                    Err(reason) => {
                        // Legacy alerts have no replay/NACK authority. A failed
                        // pre-mutation admission must retire this exact stream,
                        // never silently acknowledge and lose its history.
                        rpc.abort_exact_generation("historical alert admission refused");
                        bail!("historical alert admission refused before mutation: {reason:?}");
                    }
                };
                let mut historical_commit = None;
                let mut user_var_limit_error = None;
                rpc.commit_sync(RpcConsumerKind::PaneUnilateral, || {
                    let _ = registration.try_with_current(|current| {
                        let mut user_vars = self.user_vars.lock();
                        match &alert {
                            Alert::SetUserVar { name, value } => {
                                if let Err(error) = validate_user_var_updates(
                                    &user_vars,
                                    [(name.as_str(), value.as_str())],
                                ) {
                                    user_var_limit_error = Some(error);
                                    return;
                                }
                                user_vars.insert(name.clone(), value.clone());
                            }
                            Alert::OutputSinceFocusLost => {
                                *self.unseen_output.lock() = true;
                            }
                            Alert::Progress(progress) => {
                                *self.progress.lock() = progress.clone();
                            }
                            _ => {}
                        }
                        if let Some(historical) = historical.take() {
                            historical_commit =
                                Some(historical.publish(&self.historical_alert_dispatch));
                            drop(user_vars);
                        } else {
                            drop(user_vars);
                            current.dispatch_alert(alert);
                        }
                    });
                })
                .map_err(anyhow::Error::new)?;
                if let Some(error) = user_var_limit_error {
                    log::error!("remote pane {} user-variable retention rejected before mutation: {error:#}", self.remote_pane_id);
                    rpc.abort_exact_generation("client user-variable retention limit exceeded");
                    return Err(error);
                }
                if let Some(mut gate) = historical_commit {
                    gate.result(Ok(()));
                }
            }
            Pdu::PaneRemoved(PaneRemoved { pane_id }) => {
                log::trace!("remote pane {} has been removed", pane_id);
                rpc.commit_sync(RpcConsumerKind::PaneUnilateral, || {
                    let _ = registration.try_with_current(|current| {
                        self.renderable.lock().inner.borrow_mut().dead = true;
                        current.prune_dead_windows();
                        self.client.expire_stale_mappings(&current);
                    });
                })
                .map_err(anyhow::Error::new)?;
            }
            Pdu::PaneFocused(PaneFocused { pane_id }) => {
                // We get here whenever the pane focus is changed on the
                // server. That might be due to the user here in the GUI
                // doing things, or it may be due to a "remote"
                // `wezterm cli activate-pane-direction` or similar call
                // from some other actor.
                // The latter case is the important one: it is desirable
                // for the focus change to be reflected locally after it
                // has been changed on the server, so we work to apply
                // it here.
                log::trace!("advised of remote pane focus: {pane_id}");
                if !lock_or_recover(&self.client.focus_advisories, "focus_advisories")
                    .is_remote_change(pane_id, Instant::now())
                {
                    return Ok(());
                }
                // Record the remote focus as already advised so activating its
                // tab locally does not send it straight back.
                lock_or_recover(
                    &self.client.focused_remote_pane_id,
                    "focused_remote_pane_id",
                )
                .replace(pane_id);

                rpc.commit_sync(RpcConsumerKind::PaneUnilateral, || {
                    let _ = registration.try_with_current(|current| {
                        if let Err(err) = current.focus_pane_and_containing_tab() {
                            log::error!(
                                "Error reconciling remote PaneFocused notification: {err:#}"
                            );
                        }
                    });
                })
                .map_err(anyhow::Error::new)?;
            }
            _ => bail!("unhandled unilateral pdu: {:?}", pdu),
        };
        Ok(())
    }

    pub fn remote_pane_id(&self) -> PaneId {
        self.remote_pane_id
    }

    /// The remote tab that currently holds this pane.
    pub fn remote_tab_id(&self) -> TabId {
        self.remote_tab_id.load(Ordering::Acquire)
    }

    /// Record that the server moved this pane into `remote_tab_id`.
    pub(crate) fn set_remote_tab_id(&self, remote_tab_id: TabId) {
        self.remote_tab_id.store(remote_tab_id, Ordering::Release);
    }

    /// Send one sampled paste without placing its content in trace metadata.
    /// The conditional-input dialect has no trace envelope. Consume the
    /// context with an explicit local omission disposition; do not weaken the
    /// pane identity fence to propagate it through numeric-only PDU99.
    pub fn send_paste_with_trace_context(
        &self,
        text: &str,
        trace_context: SampledTraceContextV1,
    ) -> anyhow::Result<()> {
        self.dispatch_paste(text, Some(trace_context))
    }

    fn dispatch_paste(
        &self,
        text: &str,
        trace_context: Option<SampledTraceContextV1>,
    ) -> anyhow::Result<()> {
        if let Some(trace_context) = trace_context {
            validate_sampled_paste_trace_context(&trace_context)
                .context("validating sampled paste before input-serial allocation")?;
            if text.len() > MAX_SEND_PASTE_TRACED_V1_DECOMPRESSED_BYTES {
                bail!(
                    "sampled paste payload exceeds the fixed {}-byte decoded ceiling",
                    MAX_SEND_PASTE_TRACED_V1_DECOMPRESSED_BYTES
                );
            }
        }
        let client = Arc::clone(&self.client);
        let rpc = client.client.rpc_scope();
        let agreed_codec_version = rpc.agreed_codec_version();
        #[cfg(test)]
        client
            .reliable_input_queue
            .trigger_after_interactive_scope_capture_generation_barrier(&client.client);
        // A peer older than codec 74 has no pane identity to bind input to,
        // so its paste names the pane by number, as its keystrokes do.
        let conditional = if agreed_codec_version
            .is_some_and(|version| version < CONDITIONAL_PANE_INPUT_V1_MIN_CODEC_VERSION)
        {
            None
        } else {
            if text.len() > MAX_CONDITIONAL_PANE_INPUT_PASTE_BYTES {
                bail!("paste exceeds the fixed {MAX_CONDITIONAL_PANE_INPUT_PASTE_BYTES}-byte conditional-input limit");
            }
            Some(self.capture_conditional_input_source(&rpc)?)
        };
        let input_serial = InputSerial::try_now()
            .ok_or_else(|| anyhow::anyhow!("process-local input serial space exhausted"))?;
        let renderable = self.renderable.lock();
        let mut inner = renderable.inner.borrow_mut();
        if let Some((source, registration)) = conditional {
            let request = SendPaneInputConditionalV1 {
                pane_id: self.remote_pane_id,
                session_incarnation: source.session_incarnation,
                pane_registration: source.pane_registration,
                input_serial,
                effect: PaneInputEffectV1::Paste(text.to_owned()),
            };
            request.validate()?;
            registration
                .try_with_current(|_| {
                    dispatch_conditional_paste(&rpc, request, registration.clone())
                })
                .ok_or_else(|| {
                    anyhow::anyhow!("paste pane registration retired before dispatch")
                })??;
            if trace_context.is_some() {
                metrics::counter!(
                    "mux.client.sampled_paste.disposition.total",
                    "outcome" => "conditional_context_omitted",
                )
                .increment(1);
            }
        } else {
            let request = SendPaste {
                pane_id: self.remote_pane_id,
                data: text.to_owned(),
                input_serial,
            };
            match trace_context {
                Some(trace_context)
                    if agreed_codec_version.is_some_and(|version| {
                        version >= SEND_PASTE_TRACED_V1_MIN_CODEC_VERSION
                    }) =>
                {
                    dispatch_interactive_rpc(
                        rpc.send_paste_traced_v1(SendPasteTracedV1 {
                            request,
                            trace_context,
                        }),
                        "send_paste_traced_v1",
                    )?;
                }
                _ => dispatch_interactive_rpc(rpc.send_paste(request), "send_paste")?,
            }
        }
        inner.input_serial = input_serial;
        inner.predict_from_paste(text);
        inner.update_last_send();
        Ok(())
    }

    pub(crate) fn belongs_to_client(&self, client: &ClientInner) -> bool {
        std::ptr::eq(self.client.as_ref(), client)
    }

    /// Withdraw admission before replacing a displayed topology. Keep its
    /// last identity so an unavailable join cannot hide later numeric reuse.
    pub(crate) fn withdraw_conditional_input_source(&self) -> Option<ConditionalPaneInputSource> {
        let mut state = self.conditional_input.lock();
        state.ready = false;
        state.source
    }

    pub(crate) fn publish_conditional_input_source(
        &self,
        source: Option<ConditionalPaneInputSource>,
    ) {
        let mut state = self.conditional_input.lock();
        state.ready = false;
        if let Some(source) = source {
            // A successor belongs in a new local mirror, never in the old
            // pane's queued actions or cached display.
            if state.source.is_none_or(|previous| previous == source) {
                state.source = Some(source);
                state.ready = true;
            }
        }
    }

    fn capture_conditional_input_source(
        &self,
        rpc: &RpcGenerationScope,
    ) -> anyhow::Result<(ConditionalPaneInputSource, PaneRegistrationHandle)> {
        if !rpc
            .agreed_codec_version()
            .is_some_and(|version| version >= CONDITIONAL_PANE_INPUT_V1_MIN_CODEC_VERSION)
        {
            bail!("the mux connection has no agreed codec; paste and mouse input were not sent");
        }
        let state = self.conditional_input.lock();
        let source = state.source.filter(|_| state.ready).ok_or_else(|| {
            anyhow::anyhow!("remote pane identity is unavailable for this displayed topology; refresh the mux connection before sending paste or mouse input")
        })?;
        if rpc
            .render_connection_identity()
            .is_none_or(|identity| identity.session_incarnation != source.session_incarnation)
        {
            bail!("remote pane identity belongs to a retired mux session; input was not sent");
        }
        let registration = self
            .mux_registration
            .load()
            .ok_or_else(|| anyhow::anyhow!("cannot send input for an unregistered remote pane"))?;
        Ok((source, registration))
    }

    /// Whether the server has yet to be sent this pane's configured palette.
    pub(crate) fn palette_delivery_is_pending(&self) -> bool {
        self.palette_delivery_pending.load(Ordering::Acquire)
    }

    /// Send the configured palette on `rpc` if it is still pending.
    pub(crate) fn take_pending_palette_delivery(
        &self,
        rpc: &RpcGenerationScope,
    ) -> Option<impl Future<Output = anyhow::Result<()>> + Send + 'static> {
        take_pending_palette_delivery(
            &self.palette_delivery_pending,
            &self.configured_palette,
            self.remote_pane_id,
            rpc,
        )
    }

    pub(crate) fn flush_resize_after_ready(&self) -> anyhow::Result<()> {
        let ready = self.client.client.rpc_scope();
        if !ready.is_available() {
            return Ok(());
        }
        // Retain the pending marker until admission consumes its attempt. An
        // explicit resize back to the current geometry must still revoke it
        // if it races this handoff to readiness.
        let pending = self.resize_delivery.lock().before_ready.clone();
        let Some((bootstrap, size, attempt)) = pending else {
            return Ok(());
        };
        if !bootstrap.same_generation(&ready) {
            let mut state = self.resize_delivery.lock();
            if state.attempt == attempt {
                state.before_ready = None;
            }
            return Ok(());
        }
        let Some(registration) = self.mux_registration.load() else {
            let mut state = self.resize_delivery.lock();
            if state.attempt == attempt {
                state.before_ready = None;
            }
            return Ok(());
        };
        registration
            .try_with_current(|_| self.resize_with_readiness(size, Some((attempt, &ready))))
            .unwrap_or(Ok(()))
    }

    fn resize_with_readiness(
        &self,
        size: TerminalSize,
        expected: Option<(u64, &RpcGenerationScope)>,
    ) -> anyhow::Result<()> {
        // Installing an observed remote tree runs the mux's ordinary resize
        // callbacks. That observation is not a new user resize command: a
        // delayed listing may predate an already admitted font/window resize.
        // Echoing it would undo the newer geometry on the server. Keep both
        // the optimistic render geometry and any pending delivery identity;
        // authoritative render applications reconcile the displayed state.
        if !self.client.should_forward_local_metadata() {
            return Ok(());
        }
        let rpc = self.client.client.rpc_scope();
        if expected.is_some_and(|(_, ready)| !ready.same_generation(&rpc)) {
            return Ok(());
        }
        let unchanged = {
            let render = self.renderable.lock();
            let inner = render.inner.borrow();
            inner.dimensions.cols == size.cols
                && inner.dimensions.viewport_rows == size.rows
                && inner.dimensions.pixel_width == size.pixel_width
                && inner.dimensions.pixel_height == size.pixel_height
                && inner.dimensions.dpi == size.dpi
        };
        let attempt = {
            let mut state = self.resize_delivery.lock();
            if expected.is_some_and(|(attempt, _)| state.attempt != attempt) {
                return Ok(());
            }
            if let Some(unadmitted) = &state.unadmitted_retry {
                if *unadmitted == size {
                    // Repeated same desired target retains queued request.
                    return Ok(());
                }
            }
            if unchanged && !state.failed {
                // An explicit return to the current geometry supersedes an
                // older request still waiting for bootstrap readiness or
                // unadmitted retry. Keep the identity of an admitted resize: its
                // outstanding reply must still be able to report failure for this
                // geometry.
                if state.before_ready.is_some() || state.unadmitted_retry.is_some() {
                    state.begin()?;
                }
                return Ok(());
            }
            state.begin()?
        };
        if !rpc.is_available() {
            let bootstrap = self.client.client.bootstrap_rpc_scope();
            if bootstrap.is_available() {
                let mut state = self.resize_delivery.lock();
                if state.attempt == attempt {
                    state.before_ready = Some((bootstrap, size, attempt));
                }
                drop(state);
                // Readiness may have committed between the initial read and
                // storing the request. Close that race without a timer/task.
                return self.flush_resize_after_ready();
            }
        }
        let delivery = ResizeDelivery {
            state: Arc::clone(&self.resize_delivery),
            attempt,
            registration: self.mux_registration.load(),
            settled: false,
        };
        let request = rpc.resize(Resize {
            containing_tab_id: self.remote_tab_id(),
            pane_id: self.remote_pane_id,
            size,
        });
        let request = profile_resize_rpc(
            request,
            self.local_pane_id,
            self.remote_pane_id,
            attempt,
            size,
            "initial",
        );
        match dispatch_resize_rpc(request, delivery)? {
            DispatchResizeOutcome::Admitted | DispatchResizeOutcome::ImmediateCompletion => {
                let state = self.resize_delivery.lock();
                if state.attempt == attempt && !state.failed {
                    let render = self.renderable.lock();
                    let mut inner = render.inner.borrow_mut();
                    inner.begin_optimistic_resize(size, Arc::clone(&state.pending_observation));
                    inner.update_last_send();
                }
            }
            DispatchResizeOutcome::RetryableFull => {
                log::debug!(target: "mux::resize_profile",
                    "resize_client_deferred local_pane_id={} remote_pane_id={} attempt={} target={}x{} reason=scheduler_capacity",
                    self.local_pane_id, self.remote_pane_id, attempt, size.cols, size.rows);
                let mut delivery = ResizeDelivery {
                    state: Arc::clone(&self.resize_delivery),
                    attempt,
                    registration: self.mux_registration.load(),
                    settled: false,
                };
                let Some(registration) = delivery.registration.clone() else {
                    bail!(
                        "cannot enqueue unadmitted resize for pane {} without active registration",
                        self.local_pane_id
                    );
                };
                let intent = QueuedResizeIntent {
                    pane_id: self.local_pane_id,
                    remote_tab_id: self.remote_tab_id(),
                    remote_pane_id: self.remote_pane_id,
                    registration,
                    delivery_state: Arc::clone(&self.resize_delivery),
                    rpc_scope: rpc,
                    attempt,
                    size,
                };
                {
                    let mut state = self.resize_delivery.lock();
                    if state.attempt == attempt {
                        state.unadmitted_retry = Some(size);
                    }
                }
                if let Err(err) = self.client.enqueue_unadmitted_resize(intent) {
                    let mut state = self.resize_delivery.lock();
                    if state.attempt == attempt {
                        state.unadmitted_retry = None;
                    }
                    return Err(err);
                }
                // The coordinator now owns settlement. Admission failures above
                // retain the guard so they report the same failure as an RPC.
                delivery.disarm();
                let state = self.resize_delivery.lock();
                if state.attempt == attempt && !state.failed {
                    let render = self.renderable.lock();
                    let mut inner = render.inner.borrow_mut();
                    inner.begin_optimistic_resize(size, Arc::clone(&state.pending_observation));
                    inner.update_last_send();
                }
            }
        }
        Ok(())
    }

    /// Arrange to suppress the next Pane::kill call.
    /// This is a bit of a hack that we use when closing a window;
    /// our Domain::local_window_is_closing impl calls this for each
    /// ClientPane in the window so that closing a window effectively
    /// "detaches" the window so that reconnecting later will resume
    /// from where they left off.
    /// It isn't perfect.
    pub fn ignore_next_kill(&self) {
        *self.ignore_next_kill.lock() = true;
    }

    pub fn sync_remote_listing_state(&self, alt_screen_active: bool) {
        *self.alt_screen_active.lock() = alt_screen_active;
    }
}

#[async_trait(?Send)]
impl Pane for ClientPane {
    fn capture_selection_anchor_capability(
        &self,
        sequence: SequenceNo,
        dimensions: RenderableDimensions,
        points: SelectionPoints,
        state: &mut Option<PaneSelectionAnchor>,
    ) -> Result<PaneSelectionAnchorStatus, PaneSelectionAnchorError> {
        let status = if let Some(state) = state {
            let capture = state
                .downcast_mut::<RemoteSelectionCapture>()
                .ok_or(PaneSelectionAnchorError::SourceChanged)?;
            if capture.request.layout.seqno != sequence
                || !same_line_layout_geometry(&capture.request.layout.dimensions, &dimensions)
                || capture.request.points
                    != points.map(|point| {
                        point.map(|point| SelectionAnchorPointV1 {
                            column: point.column,
                            row: point.row,
                        })
                    })
            {
                return Err(PaneSelectionAnchorError::SourceChanged);
            }
            // A delayed capture reply belongs to its original coordinates,
            // even when this proxy resized while the request was in flight.
            self.poll_remote_selection_capture(capture)
        } else {
            let (layout, current, current_dimensions, _) = self
                .selection_source_snapshot()
                .ok_or(PaneSelectionAnchorError::Busy)?;
            if sequence > current || !same_line_layout_geometry(&dimensions, &current_dimensions) {
                return Err(PaneSelectionAnchorError::SourceChanged);
            }
            let mut capture = None;
            let status = self.capture_remote_selection(
                layout,
                sequence,
                current_dimensions,
                points,
                &mut capture,
            );
            if let Some(capture) = capture {
                *state = Some(Box::new(capture));
            }
            status
        };
        match status {
            RemoteSelectionCaptureStatus::Ready(_) => Ok(PaneSelectionAnchorStatus::Captured),
            RemoteSelectionCaptureStatus::Busy => Ok(PaneSelectionAnchorStatus::Pending),
            RemoteSelectionCaptureStatus::Invalidated => {
                Err(PaneSelectionAnchorError::SourceChanged)
            }
            RemoteSelectionCaptureStatus::Unremappable => {
                Err(PaneSelectionAnchorError::Unsupported)
            }
        }
    }

    fn selection_anchor_capability_snapshot(
        &self,
        state: &PaneSelectionAnchor,
    ) -> Result<Option<PaneSelectionAnchorSnapshot>, PaneSelectionAnchorError> {
        let capture = state
            .downcast_ref::<RemoteSelectionCapture>()
            .ok_or(PaneSelectionAnchorError::SourceChanged)?;
        if !capture.captured {
            return Ok(None);
        }
        self.remote_selection_anchor_snapshot(&capture.token)
            .map(|snapshot| {
                snapshot.map(|(_local_generation, sequence, dimensions, points)| {
                    // The local cache generation is not a terminal sequence.
                    // This conservatively admits only the proven snapshot's
                    // sequence, in the downstream terminal's wire namespace.
                    (sequence, sequence, dimensions, points)
                })
            })
            .map_err(forwarded_selection_error)
    }

    fn read_lines_at_layout_capability(
        &self,
        sequence: SequenceNo,
        dimensions: RenderableDimensions,
        ranges: &[Range<StableRowIndex>],
        state: &mut Option<PaneLayoutRead>,
    ) -> Result<Option<Vec<(StableRowIndex, Line)>>, PaneSelectionAnchorError> {
        if state.is_none() {
            let rpc = self.client.client.rpc_scope();
            match rpc.agreed_codec_version() {
                Some(version) if version >= GET_LINES_AT_LAYOUT_MIN_CODEC_VERSION => {}
                Some(_) => return Err(PaneSelectionAnchorError::Unsupported),
                None => return Err(PaneSelectionAnchorError::Busy),
            }
            let mut count = 0usize;
            let mut previous_end = None;
            for range in ranges {
                let rows = range
                    .end
                    .checked_sub(range.start)
                    .and_then(|rows| usize::try_from(rows).ok())
                    .filter(|rows| *rows > 0)
                    .ok_or(PaneSelectionAnchorError::SourceChanged)?;
                if previous_end.is_some_and(|end| end > range.start) {
                    return Err(PaneSelectionAnchorError::SourceChanged);
                }
                previous_end = Some(range.end);
                count = count
                    .checked_add(rows)
                    .filter(|count| *count <= wezterm_term::screen::ScreenLineRead::MAX_ROWS)
                    .ok_or(PaneSelectionAnchorError::SourceChanged)?;
            }
            let rows = ranges
                .first()
                .ok_or(PaneSelectionAnchorError::SourceChanged)?
                .start
                ..ranges
                    .last()
                    .ok_or(PaneSelectionAnchorError::SourceChanged)?
                    .end;
            let cache = self
                .renderable
                .try_lock()
                .ok_or(PaneSelectionAnchorError::Busy)?;
            let (layout, current, current_dimensions, _) = cache
                .selection_source_snapshot()
                .ok_or(PaneSelectionAnchorError::Busy)?;
            if sequence > current || !same_line_layout_geometry(&dimensions, &current_dimensions) {
                return Err(PaneSelectionAnchorError::SourceChanged);
            }
            let mut witness = None;
            cache
                .selection_copy_snapshot(layout, sequence, rows.clone(), &mut witness)
                .map_err(forwarded_selection_error)?;
            drop(cache);
            let registration = self
                .mux_registration
                .load()
                .ok_or(PaneSelectionAnchorError::SourceChanged)?;
            let request = GetLinesAtLayout {
                pane_id: self.remote_pane_id,
                layout: LineReadLayout {
                    seqno: sequence,
                    dimensions,
                },
                lines: ranges.to_vec(),
            };
            let sent = request.clone();
            let rpc_request = rpc.clone();
            let pending = start_selection_rpc(
                async move {
                    let response = rpc_request.get_lines_at_layout(sent.clone()).await?;
                    anyhow::ensure!(
                        response.pane_id == sent.pane_id && response.layout == sent.layout,
                        "forwarded line reply identity changed"
                    );
                    let (lines, incomplete) =
                        hydrate_lines(&rpc_request, sent.pane_id, response.lines)
                            .await?
                            .into_parts();
                    anyhow::ensure!(
                        incomplete.is_empty() && lines.len() == count,
                        "forwarded line reply is incomplete"
                    );
                    let mut expected = sent.lines.iter().flat_map(|range| range.clone());
                    let mut bytes = wezterm_term::screen::ScreenLineRead::MAX_PAYLOAD_BYTES;
                    let mut work = 65_536;
                    let mut bounded = Vec::with_capacity(lines.len());
                    for (row, line) in lines {
                        anyhow::ensure!(
                            expected.next() == Some(row)
                                && line.current_seqno() != 0
                                && line.current_seqno() <= sent.layout.seqno,
                            "forwarded line reply row authority changed"
                        );
                        let line = line
                            .try_clone_for_snapshot(&mut bytes, &mut work)
                            .ok_or_else(|| {
                                anyhow::anyhow!("forwarded line reply payload budget")
                            })?;
                        bounded.push((row, line));
                    }
                    Ok(bounded)
                },
                registration.clone(),
            )
            .map_err(|_| PaneSelectionAnchorError::Busy)?;
            *state = Some(Box::new(ForwardedLayoutRead {
                request,
                registration,
                rpc,
                layout,
                rows,
                witness,
                pending: Some(pending),
                completed: false,
            }));
            return Ok(None);
        }
        let read = state
            .as_mut()
            .unwrap()
            .downcast_mut::<ForwardedLayoutRead>()
            .ok_or(PaneSelectionAnchorError::SourceChanged)?;
        if read.request.layout
            != (LineReadLayout {
                seqno: sequence,
                dimensions,
            })
            || read.request.lines != ranges
            || !self.owns_forwarded_read(read)
            || read.completed
        {
            return Err(PaneSelectionAnchorError::SourceChanged);
        }
        let Some(result) = read.pending.as_ref().and_then(SelectionRpcResult::take) else {
            return Ok(None);
        };
        read.pending = None;
        let lines = result.map_err(|error| {
            log::debug!("forwarded layout read refused: {error:#}");
            PaneSelectionAnchorError::SourceChanged
        })?;
        read.completed = true;
        Ok(Some(lines))
    }

    fn publish_lines_at_layout_capability(
        &self,
        state: &PaneLayoutRead,
        publish: &mut dyn FnMut(),
    ) -> Result<bool, PaneSelectionAnchorError> {
        let read = state
            .downcast_ref::<ForwardedLayoutRead>()
            .ok_or(PaneSelectionAnchorError::SourceChanged)?;
        if !read.completed || !self.owns_forwarded_read(read) {
            return Err(PaneSelectionAnchorError::SourceChanged);
        }
        read.rpc
            .commit_sync(RpcConsumerKind::FetchedLines, || {
                let cache = self
                    .renderable
                    .try_lock()
                    .ok_or(PaneSelectionAnchorError::Busy)?;
                cache
                    .publish_forwarded_read(
                        read.layout,
                        read.request.layout.seqno,
                        read.request.layout.dimensions,
                        &read.rows,
                        read.witness.as_ref(),
                        publish,
                    )
                    .map_err(forwarded_selection_error)
            })
            .map_err(|_| PaneSelectionAnchorError::SourceChanged)?
    }

    fn read_lines_forwarded_capability(
        &self,
        ranges: &[Range<StableRowIndex>],
        state: &mut Option<PaneLayoutRead>,
    ) -> Result<Option<Vec<(StableRowIndex, Line)>>, PaneSelectionAnchorError> {
        if state.is_none() {
            let rpc = self.client.client.rpc_scope();
            if rpc.agreed_codec_version().is_none() {
                return Err(PaneSelectionAnchorError::Busy);
            }
            let dimensions = self
                .renderable
                .try_lock()
                .ok_or(PaneSelectionAnchorError::Busy)?
                .get_dimensions();
            let oldest = dimensions.scrollback_top;
            let newest = isize::try_from(dimensions.scrollback_rows)
                .ok()
                .and_then(|rows| oldest.checked_add(rows))
                .ok_or(PaneSelectionAnchorError::SourceChanged)?;
            let rows: Vec<_> = ranges
                .iter()
                .map(|range| resolve_forwarded_rows(range, oldest, newest))
                .filter(|rows| !rows.is_empty())
                .collect();
            let count = rows
                .iter()
                .try_fold(0usize, |count, rows| {
                    count.checked_add(usize::try_from(rows.end - rows.start).ok()?)
                })
                .filter(|count| *count <= wezterm_term::screen::ScreenLineRead::MAX_ROWS)
                .ok_or(PaneSelectionAnchorError::SourceChanged)?;
            if rows.is_empty() {
                return Ok(Some(Vec::new()));
            }
            // A remote whose newest row is older than the mirrored one reads
            // a range past its newest row as its newest rows, by the rule
            // above. A tail's answer can then start before the rows asked.
            let tail = match rows.as_slice() {
                [only] if only.end == newest => Some(only.clone()),
                _ => None,
            };
            let registration = self
                .mux_registration
                .load()
                .ok_or(PaneSelectionAnchorError::SourceChanged)?;
            let remote_pane_id = self.remote_pane_id;
            let rpc_request = rpc.clone();
            let pending = start_selection_rpc(
                async move {
                    let response = rpc_request
                        .get_lines(GetLines {
                            pane_id: remote_pane_id,
                            lines: rows.clone(),
                        })
                        .await?;
                    anyhow::ensure!(
                        response.pane_id == remote_pane_id,
                        "forwarded line reply identity changed"
                    );
                    let (lines, incomplete) =
                        hydrate_lines(&rpc_request, remote_pane_id, response.lines)
                            .await?
                            .into_parts();
                    // An unfenced read can find fewer rows than the mirrored
                    // dimensions promised, never rows it did not ask for,
                    // except that a tail may get the remote's newest rows:
                    // consecutive, no more than asked, and below its end.
                    anyhow::ensure!(
                        incomplete.is_empty() && lines.len() <= count,
                        "forwarded line reply is incomplete"
                    );
                    let remote_newest_rows = tail.is_some_and(|tail| {
                        lines.last().is_some_and(|(row, _)| *row < tail.end)
                            && lines
                                .windows(2)
                                .all(|pair| pair[0].0.checked_add(1) == Some(pair[1].0))
                    });
                    let mut bytes = wezterm_term::screen::ScreenLineRead::MAX_PAYLOAD_BYTES;
                    let mut work = 65_536;
                    let mut bounded = Vec::with_capacity(lines.len());
                    for (row, line) in lines {
                        anyhow::ensure!(
                            remote_newest_rows || rows.iter().any(|rows| rows.contains(&row)),
                            "forwarded line reply names row {row}, which was not asked for"
                        );
                        let line = line
                            .try_clone_for_snapshot(&mut bytes, &mut work)
                            .ok_or_else(|| {
                                anyhow::anyhow!("forwarded line reply payload budget")
                            })?;
                        bounded.push((row, line));
                    }
                    Ok(bounded)
                },
                registration.clone(),
            )
            .map_err(|_| PaneSelectionAnchorError::Busy)?;
            *state = Some(Box::new(ForwardedLineRead {
                ranges: ranges.to_vec(),
                remote_pane_id,
                registration,
                rpc,
                pending: Some(pending),
            }));
            return Ok(None);
        }
        let read = state
            .as_mut()
            .and_then(|state| state.downcast_mut::<ForwardedLineRead>())
            .ok_or(PaneSelectionAnchorError::SourceChanged)?;
        if read.ranges != ranges
            || !self.owns_forwarded_source(read.remote_pane_id, &read.rpc, &read.registration)
        {
            return Err(PaneSelectionAnchorError::SourceChanged);
        }
        let pending = read
            .pending
            .as_ref()
            .ok_or(PaneSelectionAnchorError::SourceChanged)?;
        let Some(result) = pending.take() else {
            return Ok(None);
        };
        read.pending = None;
        result.map(Some).map_err(|error| {
            log::debug!("forwarded line read refused: {error:#}");
            PaneSelectionAnchorError::SourceChanged
        })
    }

    fn pane_id(&self) -> PaneId {
        self.local_pane_id
    }

    fn mux_registration_slot(&self) -> &Arc<PaneRegistrationSlot> {
        &self.mux_registration
    }

    fn mux_registration_did_bind(&self, registration: mux::PaneRegistrationHandle) {
        let registration_matches_self = registration
            .try_with_current(|current| current.is_same_pane_ref(self))
            .unwrap_or(false);
        if !registration_matches_self {
            log::trace!(
                "skipping client pane bind work for mismatched or stale registration {}",
                self.local_pane_id
            );
            return;
        }

        self.renderable
            .lock()
            .inner
            .borrow_mut()
            .registration_did_bind();

        // Advise the server only after the pane has acquired exact mux
        // registration authority. Re-check the pane-owned slot when the
        // detached task runs so work beginning after retirement/rebind is
        // discarded.
        let mux_registration = Arc::clone(&self.mux_registration);
        let client = Arc::clone(&self.client);
        let remote_pane_id = self.remote_pane_id;
        let configured_palette = Arc::clone(&self.configured_palette);
        let palette_pending = Arc::clone(&self.palette_delivery_pending);
        let rpc = client.client.rpc_scope();
        match promise::spawn::try_reserve_main_thread(
            promise::spawn::MainThreadServiceClass::Topology,
            4 * 1024,
        ) {
            promise::spawn::MainThreadReservationOutcome::Reserved(reservation) => {
                reservation
                    .spawn(async move {
                        let registration_is_current = mux_registration
                            .load()
                            .is_some_and(|current| current.same_registration(&registration))
                            && registration.try_with_current(|_| ()).is_some();
                        if !registration_is_current {
                            return Ok(());
                        }

                        // Mark the palette pending, then take it on the
                        // connection as it is now. Whichever of this task and
                        // `ClientDomain::flush_pending_palettes` runs second
                        // finds the connection ready, so the palette is sent
                        // once, even when this task runs after readiness.
                        palette_pending.store(true, Ordering::Release);
                        let current = client.client.rpc_scope();
                        let palette = if current.is_available() {
                            take_pending_palette_delivery(
                                &palette_pending,
                                &configured_palette,
                                remote_pane_id,
                                &current,
                            )
                        } else {
                            None
                        };
                        let palette = async move {
                            match palette {
                                Some(delivery) => delivery.await,
                                None => Ok(()),
                            }
                        };
                        // Count here, not at bind: an attach registers all of
                        // its panes before it records any of their mappings.
                        let attached_panes = client.attached_pane_count();
                        if !needs_push_tracking_request(rpc.agreed_codec_version(), attached_panes)
                        {
                            // A large codec 46 attachment, or a pane created
                            // while the connection was still bootstrapping:
                            // that scope carries no codec, and
                            // `ClientDomain::start_pane_push_tracking` asks
                            // about the pane once the connection is ready.
                            return palette.await;
                        }
                        // A pane created on a ready connection (a new tab or
                        // split). Its reply is not needed, and its failure
                        // must not fail the palette.
                        let tracking = rpc.get_pane_render_changes(GetPaneRenderChanges {
                            pane_id: remote_pane_id,
                        });
                        let (palette, _tracking) = futures::join!(palette, tracking);
                        palette
                    })
                    .detach();
            }
            rejected => {
                // The aborted generation's successor sends it once ready.
                self.palette_delivery_pending.store(true, Ordering::Release);
                let abort = client.client.abort_rpc_transport_generation(
                    &rpc,
                    "pane-bind palette scheduler admission failed",
                );
                log::error!(
                    "main-thread scheduler rejected pane-bind palette convergence; aborted exact RPC generation ({abort:?}): {rejected:?}"
                );
            }
        }
    }

    fn get_metadata(&self) -> Value {
        let renderable = self.renderable.lock();
        let inner = renderable.inner.borrow();

        let mut map: BTreeMap<Value, Value> = BTreeMap::new();
        map.insert(
            Value::String("is_tardy".to_string()),
            Value::Bool(inner.is_tardy()),
        );
        map.insert(
            Value::String("since_last_response_ms".to_string()),
            Value::U64(
                u64::try_from(inner.last_recv_time.elapsed().as_millis()).unwrap_or(u64::MAX),
            ),
        );

        Value::Object(map.into())
    }

    fn get_cursor_position(&self) -> StableCursorPosition {
        self.renderable.lock().get_cursor_position()
    }

    fn get_dimensions(&self) -> RenderableDimensions {
        self.renderable.lock().get_dimensions()
    }

    fn get_tiered_scrollback_status(&self) -> Option<PaneTieredScrollbackStatus> {
        self.renderable.lock().get_tiered_scrollback_status()
    }

    fn with_lines_mut(&self, lines: Range<StableRowIndex>, with_lines: &mut dyn WithPaneLines) {
        mux::pane::impl_with_lines_via_get_lines(self, lines, with_lines);
    }

    fn with_lines_mut_and_apply_hyperlinks(
        &self,
        lines: Range<StableRowIndex>,
        rules: &[termwiz::hyperlink::Rule],
        with_lines: &mut dyn WithPaneLines,
    ) {
        // Rule selection and extraction share one authoritative cache snapshot.
        // The callback cannot run under the renderable lock because pane
        // consumers may re-enter pane APIs. Afterward, write back only appdata
        // from projections whose content still exactly matches the cache; this
        // preserves remote shape hashes without admitting prediction/overlay
        // metadata or a stale completion.
        let renderable = self.renderable.lock();
        let (first, mut owned_lines) = renderable.get_lines_with_hyperlinks(lines, rules);
        drop(renderable);
        let mut line_refs = owned_lines.iter_mut().collect::<Vec<_>>();
        with_lines.with_lines_mut(first, &mut line_refs);
        drop(line_refs);
        self.renderable
            .lock()
            .write_back_unchanged_line_appdata(first, &owned_lines);
    }

    fn for_each_logical_line_in_stable_range_mut(
        &self,
        lines: Range<StableRowIndex>,
        for_line: &mut dyn ForEachPaneLogicalLine,
    ) {
        mux::pane::impl_for_each_logical_line_via_get_logical_lines(self, lines, for_line);
    }

    fn get_lines(&self, lines: Range<StableRowIndex>) -> (StableRowIndex, Vec<Line>) {
        self.renderable.lock().get_lines(lines)
    }

    fn get_logical_lines(&self, lines: Range<StableRowIndex>) -> Vec<LogicalLine> {
        mux::pane::impl_get_logical_lines_via_get_lines(self, lines)
    }

    fn get_current_seqno(&self) -> SequenceNo {
        self.renderable.lock().get_current_seqno()
    }

    fn get_render_cache_generation(&self) -> u64 {
        self.renderable.lock().get_render_cache_generation()
    }

    fn get_changed_since(
        &self,
        lines: Range<StableRowIndex>,
        seqno: SequenceNo,
    ) -> RangeSet<StableRowIndex> {
        self.renderable.lock().get_changed_since(lines, seqno)
    }

    fn get_changed_since_with_source_fence(
        &self,
        lines: Range<StableRowIndex>,
        last_observed_source_end: SequenceNo,
    ) -> (SequenceNo, RangeSet<StableRowIndex>) {
        self.renderable
            .lock()
            .get_changed_since_with_source_fence(lines, last_observed_source_end)
    }

    fn set_clipboard(&self, clipboard: &Arc<dyn Clipboard>) {
        self.clipboard.lock().replace(Arc::clone(clipboard));
    }

    fn get_title(&self) -> String {
        let renderable = self.renderable.lock();
        let inner = renderable.inner.borrow();
        inner.title.clone()
    }

    fn get_progress(&self) -> Progress {
        self.progress.lock().clone()
    }

    fn send_paste(&self, text: &str) -> anyhow::Result<()> {
        self.dispatch_paste(text, None)
    }

    fn reader(&self) -> anyhow::Result<Option<Box<dyn std::io::Read + Send>>> {
        Ok(None)
    }

    fn writer(&self) -> MappedMutexGuard<'_, dyn std::io::Write> {
        MutexGuard::map(self.writer.lock(), |writer| {
            let w: &mut dyn std::io::Write = writer;
            w
        })
    }

    /// Hands the bytes to this pane's reliable input FIFO, which owns them
    /// from then on: it settles them in order or records a failure that the
    /// next write reports. Unlike the default, it does not flush: on the mux
    /// main thread, which runs the FIFO, a flush can only answer that the bytes
    /// are still pending, and on another thread it waits for the remote mux.
    fn send_user_input(&self, bytes: &[u8]) -> anyhow::Result<()> {
        std::io::Write::write_all(&mut *self.writer.lock(), bytes)?;
        Ok(())
    }

    fn set_zoomed(&self, zoomed: bool) {
        let render = self.renderable.lock();
        let mut inner = render.inner.borrow_mut();
        let client = Arc::clone(&self.client);
        let remote_pane_id = self.remote_pane_id;
        let remote_tab_id = self.remote_tab_id();
        // Invalidate any cached rows on a resize
        inner.make_all_stale();
        let request = client.client.set_zoomed(SetPaneZoomed {
            containing_tab_id: remote_tab_id,
            pane_id: remote_pane_id,
            zoomed,
        });
        if let Err(error) = dispatch_interactive_rpc(request, "set pane zoom") {
            log::error!("failed to schedule pane zoom convergence: {error:#}");
        }
        inner.update_last_send();
    }

    fn resize(&self, size: TerminalSize) -> anyhow::Result<()> {
        self.resize_with_readiness(size, None)
    }

    async fn search(
        &self,
        pattern: Pattern,
        range: Range<StableRowIndex>,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<SearchResult>> {
        let rpc = self.client.client.rpc_scope();
        match rpc
            .search_scrollback(SearchScrollbackRequest {
                pane_id: self.remote_pane_id,
                pattern,
                range,
                limit,
            })
            .await
        {
            Ok(SearchScrollbackResponse { results }) => rpc
                .commit_sync(RpcConsumerKind::Search, || results)
                .map_err(anyhow::Error::new),
            Err(e) => Err(e),
        }
    }

    fn key_down(&self, key: KeyCode, mods: KeyModifiers) -> anyhow::Result<()> {
        self.dispatch_key_down(key, mods, None)
    }

    fn key_up(&self, key: KeyCode, mods: KeyModifiers) -> anyhow::Result<()> {
        self.dispatch_key_up(key, mods, None)
    }

    fn kill(&self) {
        let mut ignore = self.ignore_next_kill.lock();
        if *ignore {
            *ignore = false;
            return;
        }
        let client = Arc::clone(&self.client);
        let remote_pane_id = self.remote_pane_id;

        // We only want to ask the server to kill the pane if the user
        // explicitly requested it to die.
        // Domain detaching can implicitly call Pane::kill on the panes
        // in the domain, so we need to check here whether the domain is
        // in the detached state; if so then we must skip sending the
        // kill to the server. Likewise a pane already marked dead is being
        // pruned, not killed by the user: either the server already reported
        // it gone, or liveness was lost, and a wrong liveness inference must
        // never terminate a live remote process (release-wave B-M3).
        if !client.is_detached() && !self.is_dead() {
            let request = client.client.kill_pane(KillPane {
                pane_id: remote_pane_id,
            });
            if let Err(error) = dispatch_interactive_rpc(request, "kill pane") {
                log::error!("failed to schedule explicit remote pane kill: {error:#}");
            }
        }
    }

    fn mouse_event(&self, event: MouseEvent) -> anyhow::Result<()> {
        let rpc = self.client.client.rpc_scope();
        let motion = event.kind == wezterm_term::MouseEventKind::Move;
        if motion && rpc.agreed_codec_version().is_none() {
            // Nothing can be sent before the connection is ready, and a GUI
            // launch moves the pointer over its windows meanwhile. The next
            // motion supersedes this one (MouseState coalesces motion the same
            // way), so drop it rather than report lost input. A click or wheel
            // event still fails below.
            return Ok(());
        }
        let (source, registration) = if rpc
            .agreed_codec_version()
            .is_some_and(|version| version < CONDITIONAL_PANE_INPUT_V1_MIN_CODEC_VERSION)
        {
            let registration = self.mux_registration.load().ok_or_else(|| {
                anyhow::anyhow!("cannot enqueue mouse input for an unregistered remote pane")
            })?;
            (None, registration)
        } else {
            let (source, registration) = self.capture_conditional_input_source(&rpc)?;
            (Some(source), registration)
        };
        MouseState::enqueue(&self.mouse, event, registration, rpc, source)?;
        self.renderable.lock().inner.borrow_mut().update_last_send();
        Ok(())
    }

    fn is_dead(&self) -> bool {
        self.renderable.lock().inner.borrow().dead
    }

    fn palette(&self) -> ColorPalette {
        self.palette.lock().clone()
    }

    fn domain_id(&self) -> DomainId {
        self.client.local_domain_id
    }

    fn is_mouse_grabbed(&self) -> bool {
        *self.mouse_grabbed.lock()
    }

    fn is_alt_screen_active(&self) -> bool {
        *self.alt_screen_active.lock()
    }

    fn get_current_working_dir(&self, _policy: CachePolicy) -> Option<Url> {
        self.renderable.lock().inner.borrow().working_dir.clone()
    }

    fn focus_changed(&self, focused: bool) {
        if focused {
            self.advise_focus();
            *self.unseen_output.lock() = false;
        }
    }

    fn erase_scrollback(&self, erase_mode: ScrollbackEraseMode) {
        let client = Arc::clone(&self.client);
        let remote_pane_id = self.remote_pane_id;
        let request = client.client.erase_scrollback(EraseScrollbackRequest {
            pane_id: remote_pane_id,
            erase_mode,
        });
        if let Err(error) = dispatch_interactive_rpc(request, "erase scrollback") {
            log::error!("failed to schedule remote scrollback erase: {error:#}");
        }
    }

    fn advise_focus(&self) {
        {
            let mut focused_pane = lock_or_recover(
                &self.client.focused_remote_pane_id,
                "focused_remote_pane_id",
            );
            if *focused_pane == Some(self.remote_pane_id) {
                return;
            }
            focused_pane.replace(self.remote_pane_id);
            // Pending until it is sent. Before the connection is ready (a GUI
            // launch focuses its windows while they attach),
            // `ClientDomain::flush_pending_focus` sends it once ready.
            self.client
                .focus_delivery_pending
                .store(true, Ordering::Release);
        }
        let rpc = self.client.client.rpc_scope();
        if !rpc.is_available() {
            return;
        }
        if let Some(request) = self.client.take_pending_focus_delivery(&rpc) {
            if let Err(error) = dispatch_interactive_rpc(request, "set focused pane") {
                self.client
                    .focus_delivery_pending
                    .store(true, Ordering::Release);
                log::warn!(
                    "focused pane not sent; it is sent when the connection is next ready: \
                     {error:#}"
                );
            }
        }
    }

    fn has_unseen_output(&self) -> bool {
        *self.unseen_output.lock()
    }

    fn can_close_without_prompting(&self, reason: CloseReason) -> bool {
        match reason {
            CloseReason::Window => true,
            CloseReason::Tab => false,
            CloseReason::Pane => false,
        }
    }

    fn copy_user_vars(&self) -> HashMap<String, String> {
        self.user_vars.lock().clone()
    }

    fn capture_user_vars_snapshot(
        &self,
        max_entries: usize,
        max_text_bytes: usize,
    ) -> anyhow::Result<mux::pane::PaneUserVarsSnapshot> {
        let user_vars = self
            .user_vars
            .try_lock()
            .ok_or(mux::pane::PaneUserVarsSnapshotBusy)?;
        let fits = user_vars.len() <= max_entries
            && user_vars
                .iter()
                .try_fold(0usize, |bytes, (name, value)| {
                    bytes
                        .checked_add(name.len())
                        .and_then(|bytes| bytes.checked_add(value.len()))
                        .filter(|bytes| *bytes <= max_text_bytes)
                })
                .is_some();
        if !fits {
            // A live change can overlap evicted keys until the upstream
            // targeted refresh arrives. Downstream clients retry that bounded
            // transition instead of treating it as an oversized source map.
            return Err(mux::pane::PaneUserVarsSnapshotBusy.into());
        }
        mux::pane::PaneUserVarsSnapshot::capture(
            &user_vars,
            max_entries,
            max_text_bytes,
            &self.historical_alert_dispatch,
        )
    }

    fn get_semantic_zones(&self) -> anyhow::Result<Vec<SemanticZone>> {
        Ok(self.semantic_state.lock().zones.clone())
    }

    fn get_text_from_semantic_zone(&self, zone: SemanticZone) -> anyhow::Result<String> {
        let semantic = self.semantic_state.lock();
        if let Some(index) = semantic
            .zones
            .iter()
            .position(|candidate| *candidate == zone)
        {
            return Ok(semantic.zone_texts[index].clone());
        }
        drop(semantic);
        Ok(mux::pane::text_from_semantic_zone(self, zone))
    }

    fn get_semantic_exit_code(&self) -> anyhow::Result<Option<i32>> {
        Ok(self.semantic_state.lock().last_exit_code)
    }

    fn set_config(&self, config: Arc<dyn TerminalConfiguration>) {
        let palette = config.color_palette();
        // If the application running in the pane hasn't changed the
        // palette through escape sequences, speculatively adopt the
        // new palette so that it updates with the lowest latency.
        if !*self.application_palette.lock() {
            *self.palette.lock() = palette.clone();
        }
        *self.configured_palette.lock() = palette;

        // and now send the color palette to the server. Before the connection
        // is ready (a GUI launch or a reconnect applies its config while
        // attaching) it stays pending, and `ClientDomain::flush_pending_palettes`
        // sends it once the connection is ready.
        self.palette_delivery_pending.store(true, Ordering::Release);
        let rpc = self.client.client.rpc_scope();
        if rpc.is_available() {
            if let Some(request) = take_pending_palette_delivery(
                &self.palette_delivery_pending,
                &self.configured_palette,
                self.remote_pane_id,
                &rpc,
            ) {
                if let Err(error) = dispatch_interactive_rpc(request, "set configured pane palette")
                {
                    self.palette_delivery_pending.store(true, Ordering::Release);
                    log::warn!(
                        "configured palette not sent; it is sent when the connection is next \
                         ready: {error:#}"
                    );
                }
            }
        }
        self.config.lock().replace(config);
        // Implicit hyperlink rules are selected by each GUI window when it
        // borrows lines for rendering. Do not walk the complete remote line
        // cache here: one pane can be projected through windows with different
        // rule sets, and the next projection performs the exact lazy epoch
        // transition under the renderable lock.
    }

    fn get_config(&self) -> Option<Arc<dyn TerminalConfiguration>> {
        self.config.lock().clone()
    }
}

struct PaneWriter {
    client: Arc<ClientInner>,
    remote_pane_id: PaneId,
    mux_registration: Arc<PaneRegistrationSlot>,
    pane_authority: Arc<Mutex<Option<ReliablePaneInputAuthority>>>,
    delivery: Arc<ReliablePaneWriteDelivery>,
}

impl std::io::Write for PaneWriter {
    fn write(&mut self, data: &[u8]) -> Result<usize, std::io::Error> {
        if data.is_empty() {
            return Ok(0);
        }
        if let Some(failure) = self.delivery.sticky_failure() {
            return Err(std::io::Error::new(failure.io_kind(), failure.message()));
        }
        let registration = self.mux_registration.load().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "client pane has no live mux registration",
            )
        })?;
        // `Ok(n)` is an ownership acknowledgement, not a remote-delivery ACK:
        // the shared bounded FIFO now owns exactly the first `n` bytes and will
        // either settle their exact applied prefixes or publish a sticky,
        // user-visible terminal failure. Codec-46 uses one transport-fenced
        // legacy PDU9 attempt; capable peers use their durable replay ledger.
        // PDU construction begins only after the GUI callback yields.
        self.client.reliable_input_queue.enqueue_pane_write(
            &self.client,
            registration,
            self.remote_pane_id,
            Arc::clone(&self.pane_authority),
            Arc::clone(&self.delivery),
            data,
        )
    }

    fn flush(&mut self) -> Result<(), std::io::Error> {
        let pending = self
            .delivery
            .flush_pending()
            .map_err(|failure| std::io::Error::new(failure.io_kind(), failure.message()))?;
        if !pending {
            return Ok(());
        }
        let on_mux_main_thread = self
            .mux_registration
            .load()
            .and_then(|registration| {
                registration.try_with_current(|current| current.owner_is_main_thread())
            })
            .unwrap_or(true);
        if on_mux_main_thread {
            // The FIFO worker itself is serviced by this scheduler. Blocking
            // here would recreate the GUI deadlock that this path replaces.
            // Pending ownership remains observable on every flush until the
            // worker settles it.
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "reliable pane input is still pending on the mux main-thread scheduler",
            ));
        }
        if let Some(failure) = self.delivery.wait_until_settled() {
            return Err(std::io::Error::new(failure.io_kind(), failure.message()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{Client, TestRpcPeer, TEST_RENDER_CONNECTION_IDENTITY};
    use crate::domain::{ClientDomain, ClientDomainConfig};
    use crate::MuxTestScope;
    use config::UnixDomain;
    use mux::renderable::{RenderableDimensions, StableCursorPosition};
    use mux::{Mux, MuxNotification};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex as StdMutex;
    use termwiz::cell::{CellAttributes, SemanticType};

    const SUCCESSOR_RENDER_CONNECTION_IDENTITY: RenderConnectionIdentity =
        RenderConnectionIdentity::new(
            TopologyStreamId::from_bytes([0x79; 16]),
            TEST_RENDER_CONNECTION_IDENTITY.session_incarnation,
        );
    const ROUTE_FAILOVER_RENDER_CONNECTION_IDENTITY: RenderConnectionIdentity =
        RenderConnectionIdentity::new(
            TopologyStreamId::from_bytes([0x7a; 16]),
            TEST_RENDER_CONNECTION_IDENTITY.session_incarnation,
        );
    const SERVER_RESTART_RENDER_CONNECTION_IDENTITY: RenderConnectionIdentity =
        RenderConnectionIdentity::new(
            TopologyStreamId::from_bytes([0x7a; 16]),
            MuxSessionIncarnation::from_bytes([0x9c; 16]),
        );

    #[test]
    fn remote_anchor_snapshot_cannot_authorize_speculative_resize_or_old_generation() {
        let dimensions = RenderableDimensions {
            cols: 40,
            viewport_rows: 24,
            scrollback_rows: 24,
            physical_top: 0,
            scrollback_top: 0,
            dpi: 96,
            pixel_width: 400,
            pixel_height: 480,
            reverse_video: false,
        };
        let points = [
            Some(wezterm_term::screen::SelectionAnchorCoordinate {
                column: Some(2),
                row: 0,
            }),
            Some(wezterm_term::screen::SelectionAnchorCoordinate {
                column: Some(2),
                row: 0,
            }),
            Some(wezterm_term::screen::SelectionAnchorCoordinate {
                column: Some(5),
                row: 1,
            }),
        ];
        let mut resolve = RemoteSelectionResolve {
            requested_layout: Some(7),
            snapshot: Some((20, 22, dimensions, points)),
            ..RemoteSelectionResolve::default()
        };
        assert_eq!(
            resolve.snapshot_for(7, 22, dimensions),
            Some((7, 22, dimensions, Some(points)))
        );
        assert!(
            resolve.snapshot_for(7, 19, dimensions).is_none(),
            "new pixel geometry with the old server sequence is not a remap"
        );
        assert!(
            resolve.snapshot_for(8, 22, dimensions).is_none(),
            "a reply from the prior local layout cannot publish after another resize"
        );
        let mut different = dimensions;
        different.cols = 41;
        assert!(resolve.snapshot_for(7, 22, different).is_none());
        resolve.snapshot = Some((23, 22, dimensions, points));
        assert!(
            resolve.snapshot_for(7, 22, dimensions).is_none(),
            "a server layout floor cannot be newer than its own source"
        );
    }

    fn pane_authority_binding(
        session_incarnation: MuxSessionIncarnation,
        pane_registration: ReliablePaneRegistrationIdentityV1,
    ) -> ReliablePaneInputAuthority {
        ReliablePaneInputAuthority {
            session_incarnation,
            pane_registration,
        }
    }

    fn test_pane_authority(
        pane_registration: ReliablePaneRegistrationIdentityV1,
    ) -> Arc<Mutex<Option<ReliablePaneInputAuthority>>> {
        Arc::new(Mutex::new(Some(pane_authority_binding(
            TEST_RENDER_CONNECTION_IDENTITY.session_incarnation,
            pane_registration,
        ))))
    }

    fn cached_pane_registration(
        pane_authority: &Arc<Mutex<Option<ReliablePaneInputAuthority>>>,
    ) -> Option<ReliablePaneRegistrationIdentityV1> {
        pane_authority
            .lock()
            .as_ref()
            .map(|authority| authority.pane_registration)
    }

    fn sampled_reliable_key_context() -> SampledTraceContextV1 {
        SampledTraceContextV1 {
            schema_version: SAMPLED_TRACE_CONTEXT_SCHEMA_VERSION,
            trace_id: InteractionTraceId {
                run_id: InteractionTraceRunId {
                    epoch_nonce_hi: 0x1112_1314_1516_1718,
                    epoch_nonce_lo: 0x2122_2324_2526_2728,
                },
                sequence: 29,
            },
            path: InteractionTracePath::Keypress,
            origin_recorder_epoch_id: RecorderEpochId {
                nonce_hi: 0x3132_3334_3536_3738,
                nonce_lo: 0x4142_4344_4546_4748,
            },
            sampler_algorithm: RecorderSamplerAlgorithm::SplitMix64V1,
        }
    }

    fn sampled_paste_context() -> SampledTraceContextV1 {
        SampledTraceContextV1 {
            path: InteractionTracePath::Paste,
            ..sampled_reliable_key_context()
        }
    }

    #[test]
    fn reordered_input_dispatch_ack_survives_unilateral_stale_filter() {
        let serial = InputSerial::now();

        assert!(!should_process_unilateral_render_delta(11, 10, None));
        assert!(should_process_unilateral_render_delta(11, 10, Some(serial)));
        assert!(should_process_unilateral_render_delta(11, 11, None));
        assert!(should_process_unilateral_render_delta(11, 12, None));
    }

    #[test]
    fn reliable_input_retry_backoff_is_bounded_and_keeps_the_first_retry_prompt() {
        let base = Duration::from_millis(1);
        assert_eq!(reliable_input_retry_delay(base, 0), base);
        assert_eq!(
            reliable_input_retry_delay(base, 1),
            Duration::from_millis(2)
        );
        assert_eq!(
            reliable_input_retry_delay(base, 6),
            Duration::from_millis(64)
        );
        assert_eq!(
            reliable_input_retry_delay(base, u32::MAX),
            RELIABLE_INPUT_MAX_RETRY_DELAY
        );
        let authoritative = Duration::from_secs(1);
        assert_eq!(
            reliable_input_retry_delay(authoritative, u32::MAX),
            authoritative,
            "local exponential backoff must not shorten the peer's retry authority"
        );
    }

    #[test]
    fn reliable_input_codec_boundary_never_downgrades_a_queued_retry() {
        assert_eq!(
            reliable_input_codec_disposition(None),
            ReliableInputCodecDisposition::AwaitingAuthority
        );
        assert_eq!(
            reliable_input_codec_disposition(Some(
                RELIABLE_KEY_EVENT_V1_MIN_CODEC_VERSION.saturating_sub(1)
            )),
            ReliableInputCodecDisposition::Legacy
        );
        assert_eq!(
            reliable_input_codec_disposition(Some(RELIABLE_KEY_EVENT_V1_MIN_CODEC_VERSION)),
            ReliableInputCodecDisposition::Reliable
        );
        assert_eq!(
            reliable_input_codec_disposition(Some(RELIABLE_KEY_EVENT_V1_MIN_CODEC_VERSION + 1)),
            ReliableInputCodecDisposition::Reliable
        );
        assert_eq!(
            reliable_input_codec_disposition(Some(RELIABLE_KEY_EVENT_TRACED_V1_MIN_CODEC_VERSION)),
            ReliableInputCodecDisposition::ReliableTraced
        );
    }

    #[test]
    fn reliable_input_trace_context_waits_for_authority_then_is_consumed_once() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane: Arc<dyn Pane> = test_client_pane(&inner, 46, 32);
        mux.add_pane(&pane)
            .expect("register traced input test pane");
        let registration = mux
            .capture_pane_registration(&pane)
            .expect("capture exact traced input pane registration");
        {
            let mut state = inner.reliable_input_queue.state.lock();
            state.worker_running = true;
        }
        let pane_registration = ReliablePaneRegistrationIdentityV1::from_bytes([0x71; 16]);
        let pane_authority = Arc::new(Mutex::new(None));
        let request = ReliableKeyEventV1 {
            pane_id: 32,
            pane_registration: None,
            event: KeyEvent {
                key: KeyCode::Char('t'),
                modifiers: KeyModifiers::CTRL,
            },
            input_serial: InputSerial::from_millis_since_epoch(41),
            kind: ReliableKeyEventKindV1::KeyDown,
        };
        let context = sampled_reliable_key_context();
        inner
            .reliable_input_queue
            .enqueue_with_trace_context(
                &inner,
                registration,
                pane_authority,
                request.clone(),
                Some(context),
                None,
            )
            .expect("valid sampled reliable key must enter the existing FIFO");
        let expected = inner
            .reliable_input_queue
            .state
            .lock()
            .pending
            .front()
            .expect("queued input exists")
            .clone();

        let (probe, consumed) = inner
            .reliable_input_queue
            .claim_front_wire_attempt(
                &expected,
                ReliableInputCodecDisposition::ReliableTraced,
                TEST_RENDER_CONNECTION_IDENTITY.session_incarnation,
            )
            .expect("no-effect authority probe must remain operationally reliable");
        assert!(consumed.is_none());
        let ReliableInputWireAttempt::Unsampled(probe) = probe else {
            panic!("authority probe must use byte-identical PDU96");
        };
        assert!(probe.pane_registration.is_none());
        assert_eq!(
            inner
                .reliable_input_queue
                .state
                .lock()
                .pending
                .front()
                .and_then(QueuedReliableInput::key_trace_context),
            Some(context),
            "authority probe must retain context for the first effect-eligible attempt"
        );
        assert!(inner.reliable_input_queue.bind_front_pane_authority(
            &expected,
            pane_authority_binding(
                TEST_RENDER_CONNECTION_IDENTITY.session_incarnation,
                pane_registration,
            ),
        ));

        let (first, consumed) = inner
            .reliable_input_queue
            .claim_front_wire_attempt(
                &expected,
                ReliableInputCodecDisposition::ReliableTraced,
                TEST_RENDER_CONNECTION_IDENTITY.session_incarnation,
            )
            .expect("first authority-bound attempt must claim its trace context");
        assert_eq!(consumed, Some(context));
        let ReliableInputWireAttempt::Traced(first) = first else {
            panic!("v62 first effect-eligible attempt must use the traced wrapper");
        };
        assert_eq!(first.request.pane_registration, Some(pane_registration));
        assert_eq!(first.trace_context, context);

        let (retry, consumed) = inner
            .reliable_input_queue
            .claim_front_wire_attempt(
                &expected,
                ReliableInputCodecDisposition::ReliableTraced,
                TEST_RENDER_CONNECTION_IDENTITY.session_incarnation,
            )
            .expect("same operational request remains retryable");
        assert!(consumed.is_none());
        assert!(matches!(retry, ReliableInputWireAttempt::Unsampled(_)));
        assert_eq!(
            inner
                .reliable_input_queue
                .state
                .lock()
                .pending
                .front()
                .expect("retry remains queued")
                .key_request()
                .expect("retry remains a key input"),
            &request
        );
    }

    #[test]
    fn v61_effect_eligible_attempt_consumes_context_before_a_v62_retry() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane: Arc<dyn Pane> = test_client_pane(&inner, 47, 33);
        mux.add_pane(&pane)
            .expect("register trace restoration pane");
        let registration = mux
            .capture_pane_registration(&pane)
            .expect("capture trace restoration registration");
        inner.reliable_input_queue.state.lock().worker_running = true;
        let request = ReliableKeyEventV1 {
            pane_id: 33,
            pane_registration: None,
            event: KeyEvent {
                key: KeyCode::Char('r'),
                modifiers: KeyModifiers::NONE,
            },
            input_serial: InputSerial::from_millis_since_epoch(42),
            kind: ReliableKeyEventKindV1::KeyUp,
        };
        let context = sampled_reliable_key_context();
        let pane_registration = ReliablePaneRegistrationIdentityV1::from_bytes([0x72; 16]);
        inner
            .reliable_input_queue
            .enqueue_with_trace_context(
                &inner,
                registration,
                test_pane_authority(pane_registration),
                request,
                Some(context),
                None,
            )
            .expect("sampled input should queue");
        let expected = inner.reliable_input_queue.state.lock().pending[0].clone();

        let (v61_attempt, consumed) = inner
            .reliable_input_queue
            .claim_front_wire_attempt(
                &expected,
                ReliableInputCodecDisposition::Reliable,
                TEST_RENDER_CONNECTION_IDENTITY.session_incarnation,
            )
            .expect("v61 attempt should retain reliable operational semantics");
        assert!(matches!(
            v61_attempt,
            ReliableInputWireAttempt::Unsampled(_)
        ));
        assert_eq!(consumed, Some(context));

        let (v62_attempt, consumed_again) = inner
            .reliable_input_queue
            .claim_front_wire_attempt(
                &expected,
                ReliableInputCodecDisposition::ReliableTraced,
                TEST_RENDER_CONNECTION_IDENTITY.session_incarnation,
            )
            .expect("an ambiguous v61 attempt remains retryable after an upgrade");
        assert!(matches!(
            v62_attempt,
            ReliableInputWireAttempt::Unsampled(_)
        ));
        assert!(consumed_again.is_none());
    }

    #[test]
    fn definitely_not_sent_effect_eligible_attempt_may_restore_trace_context() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane: Arc<dyn Pane> = test_client_pane(&inner, 48, 34);
        mux.add_pane(&pane)
            .expect("register trace restoration pane");
        let registration = mux
            .capture_pane_registration(&pane)
            .expect("capture trace restoration registration");
        inner.reliable_input_queue.state.lock().worker_running = true;
        let pane_registration = ReliablePaneRegistrationIdentityV1::from_bytes([0x73; 16]);
        let request = ReliableKeyEventV1 {
            pane_id: 34,
            pane_registration: None,
            event: KeyEvent {
                key: KeyCode::Char('s'),
                modifiers: KeyModifiers::SHIFT,
            },
            input_serial: InputSerial::from_millis_since_epoch(43),
            kind: ReliableKeyEventKindV1::KeyDown,
        };
        let context = sampled_reliable_key_context();
        inner
            .reliable_input_queue
            .enqueue_with_trace_context(
                &inner,
                registration,
                test_pane_authority(pane_registration),
                request,
                Some(context),
                None,
            )
            .expect("sampled input should queue");
        let expected = inner.reliable_input_queue.state.lock().pending[0].clone();

        let (v61_attempt, consumed) = inner
            .reliable_input_queue
            .claim_front_wire_attempt(
                &expected,
                ReliableInputCodecDisposition::Reliable,
                TEST_RENDER_CONNECTION_IDENTITY.session_incarnation,
            )
            .expect("v61 attempt should retain reliable operational semantics");
        assert!(matches!(
            v61_attempt,
            ReliableInputWireAttempt::Unsampled(_)
        ));
        assert_eq!(consumed, Some(context));
        assert!(inner
            .reliable_input_queue
            .restore_front_trace_context(&expected, consumed));

        let (v62_attempt, consumed_again) = inner
            .reliable_input_queue
            .claim_front_wire_attempt(
                &expected,
                ReliableInputCodecDisposition::ReliableTraced,
                TEST_RENDER_CONNECTION_IDENTITY.session_incarnation,
            )
            .expect("definitely-not-sent restoration preserves first effect-eligible context");
        assert!(matches!(v62_attempt, ReliableInputWireAttempt::Traced(_)));
        assert_eq!(consumed_again, Some(context));
    }

    #[test]
    fn ambiguous_reliable_key_cannot_cross_server_incarnation() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane: Arc<dyn Pane> = test_client_pane(&inner, 156, 142);
        mux.add_pane(&pane)
            .expect("register reliable-key incarnation-fence pane");
        let registration = mux
            .capture_pane_registration(&pane)
            .expect("capture reliable-key incarnation-fence registration");
        inner.reliable_input_queue.state.lock().worker_running = true;
        let pane_registration = ReliablePaneRegistrationIdentityV1::from_bytes([0x54; 16]);
        let pane_authority = test_pane_authority(pane_registration);
        inner
            .reliable_input_queue
            .enqueue(
                &inner,
                registration,
                Arc::clone(&pane_authority),
                ReliableKeyEventV1 {
                    pane_id: 142,
                    pane_registration: None,
                    event: KeyEvent {
                        key: KeyCode::Char('i'),
                        modifiers: KeyModifiers::CTRL,
                    },
                    input_serial: InputSerial::from_millis_since_epoch(46),
                    kind: ReliableKeyEventKindV1::KeyDown,
                },
            )
            .expect("incarnation-fenced reliable key queues");
        let entry = inner.reliable_input_queue.state.lock().pending[0].clone();
        let (original, _) = inner
            .reliable_input_queue
            .claim_front_wire_attempt(
                &entry,
                ReliableInputCodecDisposition::Reliable,
                TEST_RENDER_CONNECTION_IDENTITY.session_incarnation,
            )
            .expect("initial exact server session claims the key");
        let ReliableInputWireAttempt::Unsampled(original) = original else {
            panic!("base reliable-key control must use PDU96");
        };
        assert_eq!(original.pane_registration, Some(pane_registration));
        assert!(inner
            .reliable_input_queue
            .set_front_key_ambiguity(&entry, true));
        assert!(matches!(
            inner.reliable_input_queue.claim_front_wire_attempt(
                &entry,
                ReliableInputCodecDisposition::Reliable,
                SERVER_RESTART_RENDER_CONNECTION_IDENTITY.session_incarnation,
            ),
            Err(ReliableKeyClaimError::ServerRestartAfterAmbiguousAttempt)
        ));

        assert!(inner
            .reliable_input_queue
            .set_front_key_ambiguity(&entry, false));
        let (safe_successor_probe, _) = inner
            .reliable_input_queue
            .claim_front_wire_attempt(
                &entry,
                ReliableInputCodecDisposition::Reliable,
                SERVER_RESTART_RENDER_CONNECTION_IDENTITY.session_incarnation,
            )
            .expect("definitely-not-sent key may safely re-probe a successor server");
        let ReliableInputWireAttempt::Unsampled(safe_successor_probe) = safe_successor_probe else {
            panic!("successor authority probe must use PDU96");
        };
        assert_eq!(safe_successor_probe.pane_registration, None);
        assert_eq!(cached_pane_registration(&pane_authority), None);
    }

    #[test]
    fn a_restart_grace_counts_the_panes_held_from_its_own_domain() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let held = test_client_inner(61);
        let other = test_client_inner(62);
        assert_eq!(crate::client::domain_pane_count(61), 0);
        for (local_pane_id, remote_pane_id) in [(611, 1), (612, 2), (613, 3)] {
            let pane: Arc<dyn Pane> = test_client_pane(&held, local_pane_id, remote_pane_id);
            mux.add_pane(&pane)
                .expect("register a pane of the held domain");
        }
        let pane: Arc<dyn Pane> = test_client_pane(&other, 621, 1);
        mux.add_pane(&pane)
            .expect("register a pane of another domain");
        assert_eq!(crate::client::domain_pane_count(61), 3);
        assert_eq!(crate::client::domain_pane_count(62), 1);
        assert_eq!(crate::client::domain_pane_count(63), 0);
    }

    fn test_client_inner(local_domain_id: DomainId) -> Arc<ClientInner> {
        let unix = UnixDomain {
            name: "client-pane-test".to_string(),
            ..UnixDomain::default()
        };
        Arc::new(ClientInner::new(
            local_domain_id,
            Client::new_test_client(Some(local_domain_id), ClientDomainConfig::Unix(unix)),
            None,
            None,
            false,
        ))
    }

    #[test]
    fn selection_source_snapshot_is_nonblocking_while_renderable_is_locked() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(731);
        let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 733, 743);
        apply_selection_test_snapshot(&mux, &pane, &inner);
        let before = pane.selection_source_snapshot().unwrap();
        {
            let _guard = pane.renderable.lock();
            assert!(pane.selection_source_snapshot().is_none());
            assert!(matches!(
                pane.selection_lines(before.0, before.1, before.1, 0..1),
                Err(SelectionReadError::Busy)
            ));
            assert!(matches!(
                pane.selection_changed_since(before.0, before.1, 0..1),
                Err(SelectionReadError::Busy)
            ));
        }
        assert_eq!(pane.selection_source_snapshot(), Some(before));
    }

    #[test]
    fn remote_anchor_capture_keeps_alternate_screen_selectable_and_busy_retryable() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(751);
        let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 753, 757);
        pane.sync_remote_listing_state(true);
        apply_selection_test_snapshot(&mux, &pane, &inner);
        let (layout, sequence, dimensions, alternate) = pane.selection_source_snapshot().unwrap();
        assert!(alternate);
        let mut pending = None;
        {
            let _locked = pane.renderable.lock();
            assert!(matches!(
                pane.capture_remote_selection(
                    layout,
                    sequence,
                    dimensions,
                    [None; 3],
                    &mut pending
                ),
                RemoteSelectionCaptureStatus::Busy
            ));
        }
        assert!(matches!(
            pane.capture_remote_selection(layout, sequence, dimensions, [None; 3], &mut pending),
            RemoteSelectionCaptureStatus::Unremappable
        ));
        assert!(
            pending.is_none(),
            "unremappable text needs no remote anchor allocation"
        );
    }

    fn test_client_inner_with_rpc_peer(
        local_domain_id: DomainId,
    ) -> (Arc<ClientInner>, TestRpcPeer) {
        let unix = UnixDomain {
            name: "client-pane-rpc-test".to_string(),
            ..UnixDomain::default()
        };
        let (client, peer) = Client::new_test_client_with_rpc_peer(
            Some(local_domain_id),
            ClientDomainConfig::Unix(unix),
        );
        (
            Arc::new(ClientInner::new(local_domain_id, client, None, None, false)),
            peer,
        )
    }

    fn test_client_pane(
        inner: &Arc<ClientInner>,
        local_pane_id: PaneId,
        remote_pane_id: PaneId,
    ) -> Arc<ClientPane> {
        let pane = Arc::new(
            ClientPane::new(
                inner,
                local_pane_id,
                23,
                remote_pane_id,
                TerminalSize {
                    cols: 80,
                    rows: 24,
                    pixel_width: 800,
                    pixel_height: 480,
                    dpi: 96,
                },
                "shell",
                false,
            )
            .unwrap(),
        );
        pane.prepare_render_application_bootstrap(&inner.client.rpc_scope())
            .expect("test pane should prepare its committed render connection");
        pane
    }

    fn apply_selection_test_snapshot(mux: &Mux, pane: &Arc<ClientPane>, inner: &ClientInner) {
        let published: Arc<dyn Pane> = pane.clone();
        let registration = mux.capture_pane_registration(&published).unwrap();
        let rpc = inner.client.rpc_scope();
        pane.prepare_render_application_bootstrap(&rpc).unwrap();
        let mut update = test_render_application_update(
            rpc.connection_generation().unwrap().get(),
            pane.remote_pane_id,
            109,
            1,
            RenderApplicationKind::Snapshot,
            None,
            1,
        );
        update.connection_identity = rpc.render_connection_identity().unwrap();
        update.surface.alt_screen_active = pane.is_alt_screen_active();
        let result = settlement(promise::spawn::block_on(pane.apply_render_application(
            &registration,
            &rpc,
            update.clone(),
        )));
        result.validate_for(&update).unwrap();
        assert!(matches!(
            result.outcome,
            RenderApplicationOutcome::Applied { .. }
        ));
    }

    #[test]
    fn selection_source_accepts_pdu25_without_render_application_acknowledgement() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(901);
        let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 903, 909);
        let published: Arc<dyn Pane> = pane.clone();
        let registration = mux.capture_pane_registration(&published).unwrap();
        let rpc = inner.client.rpc_scope();
        assert!(pane.selection_source_snapshot().is_none());
        let update = test_render_application_update(
            rpc.connection_generation().unwrap().get(),
            pane.remote_pane_id,
            109,
            1,
            RenderApplicationKind::Snapshot,
            None,
            10,
        );
        promise::spawn::block_on(pane.process_unilateral(
            &registration,
            &rpc,
            Pdu::GetPaneRenderChangesResponse(update.surface),
        ))
        .unwrap();
        let source = pane.selection_source_snapshot().unwrap();
        let lines = pane
            .selection_lines(source.0, source.1, source.1, 0..1)
            .unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].as_str(), "ready");
        assert_eq!(
            pane.render_application_counters(),
            ClientRenderApplicationCounters::default()
        );
        assert!(pane.render_application_state.lock().applied_state.is_none());
    }

    #[test]
    fn pdu25_successor_retires_cached_rows_even_with_identical_source_coordinates() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(911);
        let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 913, 919);
        let published: Arc<dyn Pane> = pane.clone();
        let registration = mux.capture_pane_registration(&published).unwrap();
        let old_rpc = inner.client.rpc_scope();
        let mut surface = test_render_application_update(
            old_rpc.connection_generation().unwrap().get(),
            pane.remote_pane_id,
            109,
            1,
            RenderApplicationKind::Snapshot,
            None,
            10,
        )
        .surface;
        promise::spawn::block_on(pane.process_unilateral(
            &registration,
            &old_rpc,
            Pdu::GetPaneRenderChangesResponse(surface.clone()),
        ))
        .unwrap();
        let original = pane.selection_source_snapshot().unwrap();
        assert!(pane
            .selection_lines(original.0, original.1, original.1, 1..2)
            .is_ok());
        peer.replace_ready_generation(&inner.client, CODEC_VERSION)
            .unwrap();
        assert!(pane.selection_source_snapshot().is_none());
        let rpc = inner.client.rpc_scope();
        pane.prepare_render_application_bootstrap(&rpc).unwrap();
        assert!(pane.selection_source_snapshot().is_none());
        // PDU25 advertises dirty rows without requiring them all in bonus_lines.
        surface.dirty_lines = std::iter::once(0..2).collect();
        surface.bonus_lines = SerializedLines::from(vec![(
            0,
            Line::from_text("successor", &CellAttributes::default(), surface.seqno, None),
        )]);
        promise::spawn::block_on(pane.process_unilateral(
            &registration,
            &rpc,
            Pdu::GetPaneRenderChangesResponse(surface.clone()),
        ))
        .unwrap();
        let current = pane.selection_source_snapshot().unwrap();
        assert_eq!((current.1, current.2), (original.1, original.2));
        assert_ne!(current.0, original.0);
        let lines = pane
            .selection_lines(current.0, current.1, current.1, 0..1)
            .unwrap();
        assert_eq!(lines[0].as_str(), "successor");
        assert!(
            matches!(
                pane.selection_lines(current.0, current.1, current.1, 1..2),
                Err(SelectionReadError::Busy)
            ),
            "a missing successor row must not reuse old cached text"
        );
        assert_eq!(
            pane.render_application_counters(),
            ClientRenderApplicationCounters::default()
        );

        // A fresh server may also restart its terminal sequence below the cache.
        peer.replace_ready_generation(&inner.client, CODEC_VERSION)
            .unwrap();
        let rpc = inner.client.rpc_scope();
        pane.prepare_render_application_bootstrap(&rpc).unwrap();
        surface.seqno = 1;
        surface.bonus_lines = SerializedLines::from(vec![(
            0,
            Line::from_text("restart", &CellAttributes::default(), 1, None),
        )]);
        promise::spawn::block_on(pane.process_unilateral(
            &registration,
            &rpc,
            Pdu::GetPaneRenderChangesResponse(surface),
        ))
        .unwrap();
        let restarted = pane.selection_source_snapshot().unwrap();
        assert_eq!(restarted.1, 1);
        assert_ne!(restarted.0, current.0);
        assert_eq!(
            pane.render_application_counters(),
            ClientRenderApplicationCounters::default()
        );
    }

    #[test]
    fn selection_source_rejects_successor_transport_until_its_snapshot_is_applied() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(891);
        let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 893, 899);
        assert!(pane.selection_source_snapshot().is_none());
        apply_selection_test_snapshot(&mux, &pane, &inner);
        let original = pane.selection_source_snapshot().unwrap();
        {
            let _locked = pane.render_application_state.lock();
            assert!(pane.selection_source_snapshot().is_none());
        }
        peer.replace_ready_generation(&inner.client, CODEC_VERSION)
            .unwrap();
        let cached = pane.renderable.lock().selection_source_snapshot().unwrap();
        assert_eq!(
            cached, original,
            "old cache must survive to exercise the alias"
        );
        assert!(pane.selection_source_snapshot().is_none());
        let mut pending = None;
        assert!(matches!(
            pane.capture_remote_selection(
                original.0,
                original.1,
                original.2,
                [None; 3],
                &mut pending
            ),
            RemoteSelectionCaptureStatus::Busy
        ));
        assert!(
            pending.is_none(),
            "old rows must not allocate a successor-owned token"
        );
        pane.prepare_render_application_bootstrap(&inner.client.rpc_scope())
            .unwrap();
        assert!(pane.selection_source_snapshot().is_none());
        apply_selection_test_snapshot(&mux, &pane, &inner);
        let current = pane.selection_source_snapshot().unwrap();
        assert_eq!((current.1, current.2), (original.1, original.2));
        assert_ne!(
            current.0, original.0,
            "the actual successor snapshot retires old layout authority"
        );
    }

    #[test]
    fn forwarded_selection_capture_keeps_original_request_across_resize_and_reconnect() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(861);
        let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 863, 869);
        apply_selection_test_snapshot(&mux, &pane, &inner);
        // Proxy layout generations and server content sequences are unrelated
        // namespaces. An idle server can retain sequence zero across many
        // local layout retirements; this must not prevent anchor capture.
        pane.renderable
            .lock()
            .inner
            .borrow_mut()
            .retire_selection_layout();
        let (layout, sequence, dimensions, _) = pane.selection_source_snapshot().unwrap();
        assert!(layout > sequence, "exercise divergent counter namespaces");
        let points = [Some(wezterm_term::screen::SelectionAnchorCoordinate {
            column: Some(2),
            row: 0,
        }); 3];
        let mut state = None;
        assert!(matches!(
            pane.capture_selection_anchor_capability(sequence, dimensions, points, &mut state),
            Ok(PaneSelectionAnchorStatus::Pending)
        ));
        {
            let cache = pane.renderable.lock();
            let mut cache = cache.inner.borrow_mut();
            cache.retire_selection_layout();
            cache.dimensions.cols = 40;
        }
        let sent = promise::spawn::block_on(
            peer.respond_next_selection_capture(SelectionAnchorCaptureOutcomeV1::Captured),
        )
        .unwrap();
        assert_eq!(
            sent.layout,
            LineReadLayout {
                seqno: sequence,
                dimensions
            }
        );
        let mut ready = false;
        for _ in 0..64 {
            match pane
                .capture_selection_anchor_capability(sequence, dimensions, points, &mut state)
                .unwrap()
            {
                PaneSelectionAnchorStatus::Captured => {
                    ready = true;
                    break;
                }
                PaneSelectionAnchorStatus::Pending => {
                    assert!(executor.try_tick().unwrap());
                }
            }
        }
        assert!(ready, "forwarded delayed capture must settle");
        peer.replace_ready_generation(&inner.client, CODEC_VERSION)
            .unwrap();
        assert!(matches!(
            pane.selection_anchor_capability_snapshot(state.as_ref().unwrap()),
            Err(PaneSelectionAnchorError::SourceChanged)
        ));
    }

    #[test]
    fn forwarded_layout_read_returns_uncached_unicode_and_rejects_retired_authority() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(871);
        let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 873, 879);
        apply_selection_test_snapshot(&mux, &pane, &inner);
        // Only metadata is resident: successful forwarding must not require a
        // renderer fetch or substitute the blank result of ordinary get_lines.
        pane.renderable.lock().inner.borrow_mut().seqno = 7;
        let (_, sequence, dimensions, _) = pane.selection_source_snapshot().unwrap();
        let mut state = None;
        assert!(pane
            .read_lines_at_layout_capability(
                sequence,
                dimensions,
                std::slice::from_ref(&(0..1)),
                &mut state,
            )
            .unwrap()
            .is_none());
        promise::spawn::block_on(peer.respond_next_lines(vec![(
            0,
            Line::from_text(
                "界 e\u{301} exact",
                &termwiz::cell::CellAttributes::default(),
                7,
                None,
            ),
        )]))
        .unwrap();
        let mut payload = None;
        for _ in 0..64 {
            payload = pane
                .read_lines_at_layout_capability(
                    sequence,
                    dimensions,
                    std::slice::from_ref(&(0..1)),
                    &mut state,
                )
                .unwrap();
            if payload.is_some() {
                break;
            }
            assert!(executor.try_tick().unwrap());
        }
        let payload = payload.expect("bounded reply delivery");
        assert_eq!(payload.len(), 1);
        assert_eq!(payload[0].0, 0);
        assert_eq!(payload[0].1.as_str(), "界 e\u{301} exact");
        let mut emitted = 0;
        assert!(pane
            .publish_lines_at_layout_capability(state.as_ref().unwrap(), &mut || emitted += 1)
            .unwrap());
        assert_eq!(emitted, 1);
        peer.replace_ready_generation(&inner.client, CODEC_VERSION)
            .unwrap();
        assert!(matches!(
            pane.publish_lines_at_layout_capability(state.as_ref().unwrap(), &mut || emitted += 1),
            Err(PaneSelectionAnchorError::SourceChanged)
        ));
        assert_eq!(
            emitted, 1,
            "retired connection must not publish retained bytes"
        );
    }

    #[test]
    fn forwarded_layout_read_rejects_missing_rows_and_newer_content() {
        for reply in [
            Vec::new(),
            vec![(
                0,
                Line::from_text(
                    "changed after selection",
                    &termwiz::cell::CellAttributes::default(),
                    8,
                    None,
                ),
            )],
        ] {
            let scope = MuxTestScope::enter();
            let executor = promise::spawn::SimpleExecutor::new();
            let mux = Arc::new(Mux::new(None));
            scope.set_mux(&mux);
            let (inner, peer) = test_client_inner_with_rpc_peer(881);
            let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 883, 889);
            apply_selection_test_snapshot(&mux, &pane, &inner);
            pane.renderable.lock().inner.borrow_mut().seqno = 7;
            let (_, sequence, dimensions, _) = pane.selection_source_snapshot().unwrap();
            let mut state = None;
            assert!(pane
                .read_lines_at_layout_capability(
                    sequence,
                    dimensions,
                    std::slice::from_ref(&(0..1)),
                    &mut state,
                )
                .unwrap()
                .is_none());
            promise::spawn::block_on(peer.respond_next_lines(reply)).unwrap();
            let mut refused = false;
            for _ in 0..64 {
                match pane.read_lines_at_layout_capability(
                    sequence,
                    dimensions,
                    std::slice::from_ref(&(0..1)),
                    &mut state,
                ) {
                    Err(PaneSelectionAnchorError::SourceChanged) => {
                        refused = true;
                        break;
                    }
                    Ok(None) => {
                        assert!(executor.try_tick().unwrap());
                    }
                    other => panic!("invalid line reply was not refused: {:?}", other),
                }
            }
            assert!(refused);
            let mut emitted = false;
            assert!(matches!(
                pane.publish_lines_at_layout_capability(state.as_ref().unwrap(), &mut || emitted =
                    true),
                Err(PaneSelectionAnchorError::SourceChanged)
            ));
            assert!(!emitted);
        }
    }

    /// The rule of `Screen::capture_line_read_with_budget`, on a pane holding
    /// stable rows 10..110.
    #[test]
    fn forwarded_rows_resolve_like_a_local_line_read() {
        for (asked, rows) in [
            (isize::MAX - 5..isize::MAX, 105..110),
            (100..120, 90..110),
            (20..30, 20..30),
            (0..5, 10..15),
            (isize::MAX - 500..isize::MAX, 10..110),
            (40..40, 40..40),
            // Inverted: reads nothing.
            (Range { start: 50, end: 40 }, 50..50),
        ] {
            assert_eq!(resolve_forwarded_rows(&asked, 10, 110), rows, "{:?}", asked);
        }
        assert!(resolve_forwarded_rows(&(isize::MAX - 5..isize::MAX), 7, 7).is_empty());
    }

    /// ft-vllc3: a server answering a line read of a client pane read the
    /// render cache, whose never-fetched rows are blank placeholders, so a
    /// robot tail of every remote pane "succeeded" empty. The forwarded read
    /// asks the remote, and resolves "the newest rows" itself: a remote mux
    /// that predates that rule reads such a range as nothing.
    #[test]
    fn forwarded_line_read_asks_the_remote_for_the_newest_rows() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(921);
        let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 923, 929);
        {
            let cache = pane.renderable.lock();
            let mut cache = cache.inner.borrow_mut();
            cache.dimensions.scrollback_top = 0;
            cache.dimensions.scrollback_rows = 100;
        }
        let newest = std::slice::from_ref(&(isize::MAX - 2..isize::MAX));
        let mut state = None;
        assert!(pane
            .read_lines_forwarded_capability(newest, &mut state)
            .unwrap()
            .is_none());
        let line =
            |text: &str| Line::from_text(text, &termwiz::cell::CellAttributes::default(), 3, None);
        let asked = promise::spawn::block_on(peer.respond_next_lines(vec![
            (98, line("ninety-eight")),
            (99, line("界 ninety-nine")),
        ]))
        .unwrap();
        assert_eq!(asked, vec![98..100], "the remote is asked for actual rows");
        let mut payload = None;
        for _ in 0..64 {
            payload = pane
                .read_lines_forwarded_capability(newest, &mut state)
                .unwrap();
            if payload.is_some() {
                break;
            }
            assert!(executor.try_tick().unwrap());
        }
        let rows: Vec<_> = payload
            .expect("bounded reply delivery")
            .iter()
            .map(|(row, line)| (*row, line.as_str().into_owned()))
            .collect();
        assert_eq!(
            rows,
            vec![
                (98, "ninety-eight".to_string()),
                (99, "界 ninety-nine".to_string())
            ]
        );
        assert!(
            matches!(
                pane.read_lines_forwarded_capability(newest, &mut state),
                Err(PaneSelectionAnchorError::SourceChanged)
            ),
            "a settled read answers once"
        );
    }

    /// A remote whose newest row is older than the mirrored one (a codec-46
    /// mux on 2026-11-12) answers a tail with its own newest rows, before
    /// the rows asked. That answer is the tail; anything else is refused.
    #[test]
    fn forwarded_tail_takes_the_remote_newest_rows_from_before_the_asked_ones() {
        let line =
            |text: &str| Line::from_text(text, &termwiz::cell::CellAttributes::default(), 3, None);
        for (reply, expected) in [
            // The remote's newest rows are 94 and 95, the mirror's 98 and 99.
            (
                vec![(94, line("ninety-four")), (95, line("ninety-five"))],
                Some(vec![
                    (94, "ninety-four".to_string()),
                    (95, "ninety-five".to_string()),
                ]),
            ),
            // Not consecutive: not a newest-rows answer.
            (vec![(94, line("a")), (96, line("b"))], None),
            // Reaching the asked end: not older than the mirror.
            (vec![(99, line("a")), (100, line("b"))], None),
        ] {
            let scope = MuxTestScope::enter();
            let executor = promise::spawn::SimpleExecutor::new();
            let mux = Arc::new(Mux::new(None));
            scope.set_mux(&mux);
            let (inner, peer) = test_client_inner_with_rpc_peer(941);
            let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 943, 949);
            {
                let cache = pane.renderable.lock();
                let mut cache = cache.inner.borrow_mut();
                cache.dimensions.scrollback_top = 0;
                cache.dimensions.scrollback_rows = 100;
            }
            let newest = std::slice::from_ref(&(isize::MAX - 2..isize::MAX));
            let mut state = None;
            assert!(pane
                .read_lines_forwarded_capability(newest, &mut state)
                .unwrap()
                .is_none());
            let asked = promise::spawn::block_on(peer.respond_next_lines(reply)).unwrap();
            assert_eq!(asked, vec![98..100]);
            let mut outcome = None;
            for _ in 0..64 {
                match pane.read_lines_forwarded_capability(newest, &mut state) {
                    Ok(None) => assert!(executor.try_tick().unwrap()),
                    Ok(Some(rows)) => {
                        outcome = Some(Some(
                            rows.iter()
                                .map(|(row, line)| (*row, line.as_str().into_owned()))
                                .collect::<Vec<_>>(),
                        ));
                        break;
                    }
                    Err(PaneSelectionAnchorError::SourceChanged) => {
                        outcome = Some(None);
                        break;
                    }
                    Err(other) => panic!("unexpected outcome: {:?}", other),
                }
            }
            assert_eq!(outcome.expect("the read settles"), expected);
        }
    }

    #[test]
    fn forwarded_line_read_refuses_unasked_rows_and_a_replaced_connection() {
        for replace_connection in [false, true] {
            let scope = MuxTestScope::enter();
            let executor = promise::spawn::SimpleExecutor::new();
            let mux = Arc::new(Mux::new(None));
            scope.set_mux(&mux);
            let (inner, peer) = test_client_inner_with_rpc_peer(931);
            let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 933, 939);
            {
                let cache = pane.renderable.lock();
                let mut cache = cache.inner.borrow_mut();
                cache.dimensions.scrollback_top = 0;
                cache.dimensions.scrollback_rows = 100;
            }
            let rows = std::slice::from_ref(&(20..22));
            let mut state = None;
            assert!(pane
                .read_lines_forwarded_capability(rows, &mut state)
                .unwrap()
                .is_none());
            let line = |text: &str| {
                Line::from_text(text, &termwiz::cell::CellAttributes::default(), 3, None)
            };
            // Either the remote names a row it was not asked for, or it
            // answers exactly but the connection is replaced before the
            // reply is taken: the reply then belongs to a retired remote.
            let reply = if replace_connection {
                vec![(20, line("twenty")), (21, line("twenty-one"))]
            } else {
                vec![(5, line("not asked for"))]
            };
            let asked = promise::spawn::block_on(peer.respond_next_lines(reply)).unwrap();
            assert_eq!(asked, vec![20..22]);
            if replace_connection {
                peer.replace_ready_generation(&inner.client, CODEC_VERSION)
                    .unwrap();
            }
            let mut refused = false;
            for _ in 0..64 {
                match pane.read_lines_forwarded_capability(rows, &mut state) {
                    Err(PaneSelectionAnchorError::SourceChanged) => {
                        refused = true;
                        break;
                    }
                    Ok(None) => {
                        assert!(executor.try_tick().unwrap());
                    }
                    other => panic!("the read was not refused: {:?}", other),
                }
            }
            assert!(refused, "replace_connection={}", replace_connection);
        }
    }

    #[test]
    fn remote_selection_abandoned_capture_releases_client_task_and_token() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(771);
        let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 773, 779);
        apply_selection_test_snapshot(&mux, &pane, &inner);
        // Applying the bootstrap snapshot queues its geometry/output
        // notification. Settle that unrelated work before measuring capture
        // ownership, so cancellation cannot also drain a baseline task.
        pump_mouse_test(&executor);
        assert!(
            peer.is_empty(),
            "snapshot setup must not leave pending RPCs"
        );
        let baseline = executor.admission_snapshot().active_tasks;
        let (layout, sequence, dimensions, _) = pane.selection_source_snapshot().unwrap();
        let points = [Some(wezterm_term::screen::SelectionAnchorCoordinate {
            column: Some(2),
            row: 0,
        }); 3];
        let mut pending = None;
        assert!(matches!(
            pane.capture_remote_selection(layout, sequence, dimensions, points, &mut pending),
            RemoteSelectionCaptureStatus::Busy
        ));
        assert!(!peer.is_empty(), "capture must reach the connected peer");
        let token = Arc::downgrade(&pending.as_ref().unwrap().token.0);
        assert_eq!(executor.admission_snapshot().active_tasks, baseline + 1);
        // The peer deliberately does not respond. Cancelling the GUI owner
        // must reclaim the capture without waiting for disconnect or a lease.
        drop(pending);
        pump_mouse_test(&executor);
        assert!(
            token.upgrade().is_none(),
            "abandoned capture retained its token"
        );
        // Retire only the fixture's queued capture/release requests. No reply
        // is needed to cancel capture; this settles the bounded release task.
        for _ in 0..2 {
            if peer.is_empty() {
                break;
            }
            promise::spawn::block_on(peer.discard_next_queued_rpc()).unwrap();
        }
        pump_mouse_test(&executor);
        assert!(peer.is_empty());
        assert_eq!(executor.admission_snapshot().active_tasks, baseline);
    }

    #[test]
    fn remote_selection_rpc_deadline_drops_a_nonresponding_request() {
        let retained = Arc::new(());
        let weak = Arc::downgrade(&retained);
        let request = async move {
            let _retained = retained;
            futures::future::pending::<anyhow::Result<()>>().await
        };
        let error = promise::spawn::block_on(selection_rpc_with_timeout(request, Duration::ZERO))
            .unwrap_err();
        assert!(error.to_string().contains("selection RPC deadline elapsed"));
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn remote_selection_capture_reply_survives_resize_before_delivery() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(761);
        let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 763, 769);
        apply_selection_test_snapshot(&mux, &pane, &inner);
        let (layout, sequence, dimensions, _) = pane.selection_source_snapshot().unwrap();
        let points = [Some(wezterm_term::screen::SelectionAnchorCoordinate {
            column: Some(2),
            row: 0,
        }); 3];
        let mut pending = None;
        assert!(matches!(
            pane.capture_remote_selection(layout, sequence, dimensions, points, &mut pending),
            RemoteSelectionCaptureStatus::Busy
        ));
        assert!(
            !peer.is_empty(),
            "capture must enqueue before the peer waits; completion={:?}",
            pending
                .as_ref()
                .and_then(|capture| capture.pending.as_ref())
                .map(|request| request.result.lock())
        );
        // Change the same client cache authority that real resize admission
        // retires, before the controlled peer delivers its capture response.
        {
            let cache = pane.renderable.lock();
            let mut cache = cache.inner.borrow_mut();
            cache.retire_selection_layout();
            cache.dimensions.cols = 40;
        }
        let request = promise::spawn::block_on(
            peer.respond_next_selection_capture(SelectionAnchorCaptureOutcomeV1::Captured),
        )
        .unwrap();
        assert_eq!(request.layout.seqno, sequence);
        assert_eq!(request.layout.dimensions, dimensions);
        for _ in 0..64 {
            if pending
                .as_ref()
                .unwrap()
                .pending
                .as_ref()
                .unwrap()
                .result
                .lock()
                .is_some()
            {
                break;
            }
            assert!(executor.try_tick().unwrap(), "capture reply lost its wake");
        }
        assert!(pending
            .as_ref()
            .unwrap()
            .pending
            .as_ref()
            .unwrap()
            .result
            .lock()
            .is_some());
        // Simulate a GUI stall after transport completion without sleeping.
        pending.as_mut().unwrap().started = Instant::now() - Duration::from_secs(6);
        let mut token = None;
        for _ in 0..64 {
            match pane.poll_remote_selection_capture(pending.as_mut().unwrap()) {
                RemoteSelectionCaptureStatus::Ready(ready) => {
                    token = Some(ready);
                    break;
                }
                RemoteSelectionCaptureStatus::Busy => {
                    assert!(executor.try_tick().unwrap(), "capture reply lost its wake");
                }
                _ => panic!("a captured token was discarded only because resize preceded delivery"),
            }
        }
        let token = token.expect("bounded executor drain must deliver capture");
        assert_ne!(pane.selection_source_snapshot().unwrap().0, layout);
        // Exercise the completed-RPC error branch independently from source
        // invalidation. No response coordinates may be promoted on failure.
        token.0.resolve.lock().pending = Some(SelectionRpcResult {
            result: Arc::new(Mutex::new(Some(Err(anyhow::anyhow!(
                "temporary selection observation failure"
            ))))),
            task: Mutex::new(None),
        });
        assert!(matches!(
            pane.remote_selection_anchor_snapshot(&token),
            Err(SelectionReadError::Busy)
        ));
        assert!(pane.owns_remote_selection(&token));
        assert!(token.0.resolve.lock().snapshot.is_none());
        token.0.invalid.store(true, Ordering::Release);
        assert!(matches!(
            pane.remote_selection_anchor_snapshot(&token),
            Err(SelectionReadError::SourceChanged)
        ));
        let weak = Arc::downgrade(&token.0);
        drop(pending);
        drop(token);
        assert!(
            weak.upgrade().is_none(),
            "sleeping renewal must not retain a replaced selection"
        );
    }

    #[test]
    fn rejected_resize_notifies_exact_pane_once_without_holding_render_lock() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane = test_client_pane(&inner, 40, 29);
        let pane_for_mux: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&pane_for_mux).unwrap();
        let notices = Arc::new(StdMutex::new(Vec::new()));
        let observed = Arc::clone(&notices);
        let weak_pane = Arc::downgrade(&pane);
        mux.subscribe(move |notification| {
            if let MuxNotification::Alert {
                pane_id,
                alert: Alert::ToastNotification { title, .. },
            } = notification
            {
                if title.as_deref() == Some("Remote pane resize not confirmed") {
                    let current = weak_pane.upgrade().unwrap();
                    assert!(current.renderable.try_lock().is_some());
                    observed.lock().unwrap().push(pane_id);
                }
            }
            true
        })
        .unwrap();
        let size = TerminalSize {
            cols: 90,
            rows: 24,
            pixel_width: 900,
            pixel_height: 480,
            dpi: 96,
        };
        pane.resize(size).expect_err("closed transport must reject");
        pane.resize(size)
            .expect_err("same-size retry must still reach admission");
        assert_eq!(*notices.lock().unwrap(), vec![40]);
        assert_eq!(pane.renderable.lock().inner.borrow().dimensions.cols, 80);
    }

    #[test]
    fn rejected_resize_preserves_geometry_and_identical_explicit_retry() {
        let _scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let (client, peer) = Client::new_test_client_with_rpc_peer_and_limits(
            Some(17),
            ClientDomainConfig::Unix(UnixDomain::default()),
            1,
            usize::MAX,
        );
        let inner = Arc::new(ClientInner::new(17, client, None, None, false));
        let pane = test_client_pane(&inner, 40, 29);
        let held = admit_interactive_rpc_now(inner.client.ping())
            .unwrap()
            .expect("incumbent request must retain the only real outbound slot");
        let size = TerminalSize {
            cols: 90,
            rows: 24,
            pixel_width: 900,
            pixel_height: 480,
            dpi: 96,
        };
        let error = pane
            .resize(size)
            .expect_err("real outbound budget must reject resize");
        assert!(error
            .downcast_ref::<ClientOutboundAdmissionError>()
            .is_some());
        assert_eq!(pane.renderable.lock().inner.borrow().dimensions.cols, 80);
        assert!(pane.resize_delivery.lock().failed);
        drop(held);
        promise::spawn::block_on(peer.discard_next_queued_rpc()).unwrap();
        assert!(
            peer.is_empty(),
            "rejected resize must not enqueue or replay"
        );
        pane.resize(size)
            .expect("explicit identical-size retry must admit");
        assert_eq!(pane.renderable.lock().inner.borrow().dimensions.cols, 90);
        let request = promise::spawn::block_on(peer.respond_next_unit()).unwrap();
        assert!(matches!(request, Pdu::Resize(Resize { size: observed, .. }) if observed == size));
        executor.try_tick().unwrap();
        assert!(!pane.resize_delivery.lock().failed);
        assert!(peer.is_empty());
    }

    #[test]
    fn resize_before_ready_coalesces_and_admits_latest_geometry_once() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane = test_client_pane(&inner, 40, 29);
        let registered: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&registered).unwrap();
        peer.activate_reconnect_generation(&inner.client).unwrap();
        let mut size = TerminalSize {
            cols: 58,
            rows: 20,
            pixel_width: 812,
            pixel_height: 620,
            dpi: 144,
        };
        pane.resize(size).unwrap();
        size.cols = 86;
        size.pixel_width = 1204;
        pane.resize(size).unwrap();
        pane.flush_resize_after_ready().unwrap();
        assert!(peer.is_empty(), "no resize may enter an unready transport");
        assert_eq!(pane.renderable.lock().inner.borrow().dimensions.cols, 80);
        assert!(!pane.resize_delivery.lock().failed);

        peer.complete_current_bootstrap(&inner.client).unwrap();
        ClientDomain::flush_bootstrap_resizes(&mux, &inner);
        assert_eq!(pane.renderable.lock().inner.borrow().dimensions.cols, 86);
        let request = promise::spawn::block_on(peer.respond_next_unit()).unwrap();
        assert!(matches!(request, Pdu::Resize(Resize { size: observed, .. }) if observed == size));
        executor.try_tick().unwrap();
        pane.flush_resize_after_ready().unwrap();
        // The pane registered before the reconnect and its registration task
        // runs only now, so it sends the palette on the ready connection.
        let requests = answer_registration_requests(&executor, &peer);
        assert!(
            !requests
                .iter()
                .any(|request| matches!(request, Pdu::Resize(_))),
            "readiness must admit the retained size only once: {:?}",
            requests
        );
        assert_eq!(palettes_for(&requests, 29), 1, "{:?}", requests);
        assert!(peer.is_empty());
        assert!(!pane.resize_delivery.lock().failed);
    }

    #[test]
    fn resize_before_ready_discards_retired_generation_and_superseded_size() {
        let scope = MuxTestScope::enter();
        let _executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane = test_client_pane(&inner, 40, 29);
        let registered: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&registered).unwrap();
        let size = TerminalSize {
            cols: 58,
            rows: 20,
            pixel_width: 812,
            pixel_height: 620,
            dpi: 144,
        };
        peer.activate_reconnect_generation(&inner.client).unwrap();
        pane.resize(size).unwrap();
        peer.replace_ready_generation(&inner.client, CODEC_VERSION)
            .unwrap();
        pane.flush_resize_after_ready().unwrap();
        assert!(
            peer.is_empty(),
            "old desired geometry must not cross generations"
        );
        assert!(pane.resize_delivery.lock().before_ready.is_none());

        peer.activate_reconnect_generation(&inner.client).unwrap();
        pane.resize(size).unwrap();
        pane.resize(TerminalSize {
            cols: 80,
            rows: 24,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        })
        .unwrap();
        peer.complete_current_bootstrap(&inner.client).unwrap();
        pane.flush_resize_after_ready().unwrap();
        assert!(
            peer.is_empty(),
            "returning to current size supersedes pending resize"
        );

        peer.activate_reconnect_generation(&inner.client).unwrap();
        pane.resize(size).unwrap();
        peer.complete_current_bootstrap(&inner.client).unwrap();
        // Pause the readiness handoff after sampling its pending identity.
        // A concurrent return to the displayed geometry must invalidate it.
        let (_, sampled_size, sampled_attempt) =
            pane.resize_delivery.lock().before_ready.clone().unwrap();
        let ready = inner.client.rpc_scope();
        pane.resize(TerminalSize {
            cols: 80,
            rows: 24,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        })
        .unwrap();
        pane.resize_with_readiness(sampled_size, Some((sampled_attempt, &ready)))
            .unwrap();
        assert!(
            peer.is_empty(),
            "superseded readiness handoff sent a resize"
        );
    }

    #[test]
    fn resize_before_ready_does_not_target_replacement_pane() {
        let scope = MuxTestScope::enter();
        let _executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let old = test_client_pane(&inner, 40, 29);
        let registered: Arc<dyn Pane> = old.clone();
        mux.add_pane(&registered).unwrap();
        peer.activate_reconnect_generation(&inner.client).unwrap();
        old.resize(TerminalSize {
            cols: 58,
            rows: 20,
            pixel_width: 812,
            pixel_height: 620,
            dpi: 144,
        })
        .unwrap();
        old.ignore_next_kill();
        mux.remove_pane(40);
        // The replacement helper initializes a committed render stream. Publish
        // readiness first, but leave the retired pane's resize unflushed until
        // the replacement owns its local pane id.
        peer.complete_current_bootstrap(&inner.client).unwrap();
        let replacement = test_client_pane(&inner, 40, 30);
        let registered: Arc<dyn Pane> = replacement.clone();
        mux.add_pane(&registered).unwrap();
        old.flush_resize_after_ready().unwrap();
        ClientDomain::flush_bootstrap_resizes(&mux, &inner);
        assert!(
            peer.is_empty(),
            "retired pane must not send a deferred resize"
        );
        assert_eq!(
            replacement.renderable.lock().inner.borrow().dimensions.cols,
            80
        );
    }

    #[test]
    fn byte_budget_rejected_resize_retries_after_real_lease_release() {
        let _scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let size = TerminalSize {
            cols: 90,
            rows: 24,
            pixel_width: 900,
            pixel_height: 480,
            dpi: 96,
        };
        let resize = Pdu::Resize(Resize {
            containing_tab_id: 23,
            pane_id: 29,
            size,
        });
        let peak = |pdu: Pdu| {
            pdu.plan_outbound(
                PduProducer::Client,
                PduWireRole::Request,
                None,
                CompressionMode::Auto,
            )
            .unwrap()
            .codec_peak_bytes()
        };
        let bytes = peak(resize).max(peak(Pdu::Ping(Ping {})));
        let (client, peer) = Client::new_test_client_with_rpc_peer_and_limits(
            Some(17),
            ClientDomainConfig::Unix(UnixDomain::default()),
            8,
            bytes,
        );
        let inner = Arc::new(ClientInner::new(17, client, None, None, false));
        let pane = test_client_pane(&inner, 40, 29);
        let held = admit_interactive_rpc_now(inner.client.ping())
            .unwrap()
            .expect("incumbent ping retains codec bytes");
        let error = pane.resize(size).expect_err("codec bytes must be bounded");
        assert_eq!(
            error
                .downcast_ref::<ClientOutboundAdmissionError>()
                .unwrap()
                .limit,
            crate::client::ClientOutboundBudgetLimit::TotalCodecBytes
        );
        assert_eq!(pane.renderable.lock().inner.borrow().dimensions.cols, 80);
        drop(held);
        promise::spawn::block_on(peer.discard_next_queued_rpc()).unwrap();
        assert!(peer.is_empty());
        pane.resize(size)
            .expect("released byte lease admits exact retry");
        let request = promise::spawn::block_on(peer.respond_next_unit()).unwrap();
        assert!(matches!(request, Pdu::Resize(Resize { size: observed, .. }) if observed == size));
        executor.try_tick().unwrap();
        assert!(!pane.resize_delivery.lock().failed);
    }

    #[test]
    fn retired_resize_completion_cannot_notify_replacement_pane() {
        fn drain_until(
            executor: &promise::spawn::SimpleExecutor,
            settled: impl Fn() -> bool,
        ) -> usize {
            // Real pane registration/retirement also schedules callbacks. A
            // single tick is not a completion fence for the resize waiter.
            for ticks in 0..64 {
                if settled() {
                    return ticks;
                }
                assert!(
                    executor.try_tick().unwrap(),
                    "executor became idle before the expected resize completion"
                );
            }
            assert!(settled(), "resize completion exceeded the bounded drain");
            64
        }

        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let old = test_client_pane(&inner, 40, 29);
        let registered: Arc<dyn Pane> = old.clone();
        mux.add_pane(&registered).unwrap();
        let notices = Arc::new(StdMutex::new(Vec::new()));
        let observed = Arc::clone(&notices);
        mux.subscribe(move |notification| {
            if let MuxNotification::Alert {
                pane_id,
                alert: Alert::ToastNotification { title, .. },
            } = notification
            {
                if title.as_deref() == Some("Remote pane resize not confirmed") {
                    observed.lock().unwrap().push(pane_id);
                }
            }
            true
        })
        .unwrap();
        let size = TerminalSize {
            cols: 90,
            rows: 24,
            pixel_width: 900,
            pixel_height: 480,
            dpi: 96,
        };
        old.resize(size).unwrap();
        // Retire the local view without requesting a remote process kill.
        *old.ignore_next_kill.lock() = true;
        mux.remove_pane(40);
        let replacement = test_client_pane(&inner, 40, 30);
        let registered: Arc<dyn Pane> = replacement.clone();
        mux.add_pane(&registered).unwrap();
        promise::spawn::block_on(peer.fail_next_resize_with_unknown_outcome(&inner.client))
            .unwrap();
        let old_ticks = drain_until(&executor, || old.resize_delivery.lock().failed);
        eprintln!(
            "retired resize settled after {} queued callbacks",
            old_ticks
        );
        assert!(old.resize_delivery.lock().failed);
        assert!(!replacement.resize_delivery.lock().failed);
        assert!(notices.lock().unwrap().is_empty());
        replacement.resize(size).unwrap();
        promise::spawn::block_on(peer.fail_next_resize_with_unknown_outcome(&inner.client))
            .unwrap();
        let replacement_ticks = drain_until(&executor, || {
            replacement.resize_delivery.lock().failed && !notices.lock().unwrap().is_empty()
        });
        eprintln!(
            "replacement resize notification settled after {} queued callbacks",
            replacement_ticks
        );
        assert_eq!(*notices.lock().unwrap(), vec![40]);
    }

    #[test]
    fn unknown_resize_outcome_is_retained_without_automatic_replay() {
        let _scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane = test_client_pane(&inner, 40, 29);
        let size = TerminalSize {
            cols: 90,
            rows: 24,
            pixel_width: 900,
            pixel_height: 480,
            dpi: 96,
        };
        pane.resize(size).unwrap();
        let admitted_attempt = pane.resize_delivery.lock().attempt;
        let pending_observation = Arc::clone(&pane.resize_delivery.lock().pending_observation);
        assert!(pending_observation.load(Ordering::Acquire));
        pane.resize(size).unwrap();
        assert_eq!(
            pane.resize_delivery.lock().attempt,
            admitted_attempt,
            "an unchanged size must retain the outstanding resize outcome"
        );
        let paste = admit_interactive_rpc_now(inner.client.send_paste(SendPaste {
            pane_id: 29,
            data: "ordered input".to_string(),
            input_serial: InputSerial::from_millis_since_epoch(1),
        }))
        .unwrap()
        .expect("input after resize must remain admitted in callback order");
        promise::spawn::block_on(peer.fail_next_resize_with_unknown_outcome(&inner.client))
            .unwrap();
        let input = promise::spawn::block_on(peer.respond_next_unit()).unwrap();
        assert!(matches!(input, Pdu::SendPaste(SendPaste { data, .. }) if data == "ordered input"));
        promise::spawn::block_on(paste).unwrap();
        executor.try_tick().unwrap();
        assert!(
            pane.resize_delivery.lock().failed,
            "late failure must not disappear in detached logging"
        );
        assert!(!pending_observation.load(Ordering::Acquire));
        pane.renderable.lock().get_lines(0..1);
        assert_eq!(pane.renderable.lock().inner.borrow().dimensions.cols, 80);
        pane.flush_resize_after_ready().unwrap();
        assert!(
            peer.is_empty(),
            "unknown effects must never be automatically replayed"
        );
        pane.resize(size)
            .expect("explicit resize remains possible after surfaced failure");
        promise::spawn::block_on(peer.respond_next_unit()).unwrap();
        executor.try_tick().unwrap();
        assert!(!pane.resize_delivery.lock().failed);
    }

    fn register_resize_test_pane(
        mux: &Arc<Mux>,
        executor: &promise::spawn::SimpleExecutor,
        inner: &Arc<ClientInner>,
        peer: &TestRpcPeer,
        local_id: PaneId,
        remote_id: PaneId,
    ) -> Arc<ClientPane> {
        let pane = test_client_pane(inner, local_id, remote_id);
        let registered: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&registered).unwrap();
        // Binding admits a palette RPC and, on a current-codec connection, the
        // pane's bootstrap poll. Complete them before deliberately exhausting
        // scheduler capacity, or binding correctly retires the transport and
        // the test never reaches resize admission at all.
        let requests = answer_registration_requests(executor, peer);
        assert!(
            requests.iter().any(|request| matches!(
                request,
                Pdu::SetPalette(SetPalette { pane_id, .. }) if *pane_id == remote_id
            )),
            "pane binding must admit its palette RPC: {:?}",
            requests
        );
        pane
    }

    fn answer_registration_requests(
        executor: &promise::spawn::SimpleExecutor,
        peer: &TestRpcPeer,
    ) -> Vec<Pdu> {
        peer.answer_pane_registration(|| {
            for _ in 0..16 {
                if !executor.try_tick().unwrap() {
                    break;
                }
            }
        })
    }

    fn liveness_polls_for(requests: &[Pdu], remote_id: PaneId) -> usize {
        requests
            .iter()
            .filter(|request| {
                matches!(
                    request,
                    Pdu::GetPaneRenderChanges(GetPaneRenderChanges { pane_id }) if *pane_id == remote_id
                )
            })
            .count()
    }

    #[test]
    fn current_codec_pane_asks_about_itself_when_it_registers_without_being_painted() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        peer.replace_ready_generation(&inner.client, codec::CODEC_VERSION)
            .unwrap();
        let pane = test_client_pane(&inner, 40, 29);
        let registered: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&registered).unwrap();

        // Nothing has painted this pane. The server pushes its title and
        // output only once this session has asked about it.
        let requests = answer_registration_requests(&executor, &peer);
        assert_eq!(
            liveness_polls_for(&requests, 29),
            1,
            "a registered pane must ask once without waiting for a paint: {requests:?}"
        );
    }

    #[test]
    fn small_codec46_attachment_pane_asks_about_itself_when_it_registers() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        peer.replace_ready_generation(&inner.client, LEGACY46_CODEC_VERSION)
            .unwrap();
        let pane = test_client_pane(&inner, 40, 29);
        let registered: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&registered).unwrap();
        inner.record_remote_to_local_pane_mapping(29, 40);

        // ft-zxm86: a new tab on a host of a few codec 46 panes keeps its
        // title live without being shown.
        let requests = answer_registration_requests(&executor, &peer);
        assert_eq!(
            liveness_polls_for(&requests, 29),
            1,
            "a pane of a small codec 46 attachment must be asked about at registration: \
             {requests:?}"
        );
    }

    #[test]
    fn large_codec46_attachment_pane_keeps_polling_from_its_first_paint() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        peer.replace_ready_generation(&inner.client, LEGACY46_CODEC_VERSION)
            .unwrap();
        let pane = test_client_pane(&inner, 40, 29);

        // A changed-rows query before registration cannot poll. It must not
        // use up the bootstrap poll either.
        let _ = pane.get_changed_since(0..1, 0);
        assert!(peer.is_empty());

        let registered: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&registered).unwrap();
        // An attach registers its panes first and maps them after, so at
        // bind this pane sees none of its 40 siblings.
        inner.record_remote_to_local_pane_mapping(29, 40);
        for sibling in 0..40 {
            inner.record_remote_to_local_pane_mapping(1_000 + sibling, 2_000 + sibling);
        }
        let requests = answer_registration_requests(&executor, &peer);
        assert_eq!(
            liveness_polls_for(&requests, 29),
            0,
            "a pane of a large codec 46 attachment must not be asked about at registration: \
             {requests:?}"
        );

        let _ = pane.get_changed_since(0..1, 0);
        let requests = answer_registration_requests(&executor, &peer);
        assert_eq!(
            liveness_polls_for(&requests, 29),
            1,
            "the first paint after registration must issue the bootstrap poll: {requests:?}"
        );
    }

    #[test]
    fn current_servers_and_small_codec_46_attachments_get_a_push_tracking_request() {
        assert!(needs_push_tracking_request(
            Some(codec::CODEC_VERSION),
            1_000
        ));
        // ft-zxm86: the operator's codec 46 hosts hold 2 to 10 panes.
        assert!(needs_push_tracking_request(
            Some(LEGACY46_CODEC_VERSION),
            10
        ));
        assert!(needs_push_tracking_request(
            Some(LEGACY46_CODEC_VERSION),
            LEGACY46_PUSH_TRACKING_MAX_PANES
        ));
        // A swarm host stays on first-paint polling, as every codec 46 host
        // did before.
        assert!(!needs_push_tracking_request(
            Some(LEGACY46_CODEC_VERSION),
            LEGACY46_PUSH_TRACKING_MAX_PANES + 1
        ));
        // No agreed codec: the connection is not ready, or is gone.
        assert!(!needs_push_tracking_request(None, 1));
    }

    fn palettes_for(requests: &[Pdu], remote_id: PaneId) -> usize {
        requests
            .iter()
            .filter(|request| {
                matches!(request, Pdu::SetPalette(SetPalette { pane_id, .. }) if *pane_id == remote_id)
            })
            .count()
    }

    #[test]
    fn a_pane_registered_before_readiness_gets_its_palette_once_ready() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane = test_client_pane(&inner, 40, 29);
        // A GUI launch or a reconnect registers its panes while the
        // connection bootstraps.
        peer.activate_reconnect_generation(&inner.client).unwrap();
        let registered: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&registered).unwrap();
        let requests = answer_registration_requests(&executor, &peer);
        assert!(
            requests.is_empty(),
            "nothing may enter an unready transport: {:?}",
            requests
        );
        assert!(pane.palette_delivery_is_pending());

        peer.complete_current_bootstrap(&inner.client).unwrap();
        ClientDomain::flush_pending_palettes(&mux, &inner, inner.client.rpc_scope());
        let requests = answer_registration_requests(&executor, &peer);
        assert_eq!(
            palettes_for(&requests, 29),
            1,
            "readiness must send the pending palette: {requests:?}"
        );
        assert!(!pane.palette_delivery_is_pending());

        ClientDomain::flush_pending_palettes(&mux, &inner, inner.client.rpc_scope());
        let requests = answer_registration_requests(&executor, &peer);
        assert!(
            requests.is_empty(),
            "a delivered palette is not sent again: {:?}",
            requests
        );
    }

    #[test]
    fn a_config_applied_before_readiness_sends_its_palette_once_ready() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane = test_client_pane(&inner, 40, 29);
        let registered: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&registered).unwrap();
        let requests = answer_registration_requests(&executor, &peer);
        assert_eq!(palettes_for(&requests, 29), 1, "{requests:?}");
        assert!(!pane.palette_delivery_is_pending());

        peer.activate_reconnect_generation(&inner.client).unwrap();
        pane.set_config(Arc::new(config::TermConfig::new()));
        let requests = answer_registration_requests(&executor, &peer);
        assert!(
            requests.is_empty(),
            "nothing may enter an unready transport: {:?}",
            requests
        );
        assert!(pane.palette_delivery_is_pending());

        peer.complete_current_bootstrap(&inner.client).unwrap();
        ClientDomain::flush_pending_palettes(&mux, &inner, inner.client.rpc_scope());
        let requests = answer_registration_requests(&executor, &peer);
        assert_eq!(
            palettes_for(&requests, 29),
            1,
            "readiness must send the palette the config set: {requests:?}"
        );
        assert!(!pane.palette_delivery_is_pending());

        // On a ready connection the config sends its palette at once.
        pane.set_config(Arc::new(config::TermConfig::new()));
        let requests = answer_registration_requests(&executor, &peer);
        assert_eq!(palettes_for(&requests, 29), 1, "{requests:?}");
        assert!(!pane.palette_delivery_is_pending());
    }

    #[test]
    fn a_focus_given_before_readiness_is_sent_once_ready() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let pump = || {
            for _ in 0..16 {
                if !executor.try_tick().unwrap() {
                    break;
                }
            }
        };
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane = test_client_pane(&inner, 40, 29);
        let other = test_client_pane(&inner, 41, 30);

        // A GUI launch focuses its windows while they attach.
        peer.activate_reconnect_generation(&inner.client).unwrap();
        pane.focus_changed(true);
        pump();
        assert!(peer.is_empty(), "nothing may enter an unready transport");
        assert!(inner.focus_delivery_pending.load(Ordering::Acquire));

        peer.complete_current_bootstrap(&inner.client).unwrap();
        ClientDomain::flush_pending_focus(&inner, inner.client.rpc_scope());
        pump();
        assert!(
            !peer.is_empty(),
            "readiness must send the focus given before it"
        );
        let request = promise::spawn::block_on(peer.respond_next_unit()).unwrap();
        assert!(
            matches!(request, Pdu::SetFocusedPane(SetFocusedPane { pane_id: 29 })),
            "{:?}",
            request
        );
        pump();
        assert!(!inner.focus_delivery_pending.load(Ordering::Acquire));

        ClientDomain::flush_pending_focus(&inner, inner.client.rpc_scope());
        pump();
        assert!(peer.is_empty(), "a delivered focus is not sent again");

        // On a ready connection a focus change is sent at once.
        other.focus_changed(true);
        pump();
        assert!(
            !peer.is_empty(),
            "a focus change on a ready connection is sent at once"
        );
        let request = promise::spawn::block_on(peer.respond_next_unit()).unwrap();
        assert!(
            matches!(request, Pdu::SetFocusedPane(SetFocusedPane { pane_id: 30 })),
            "{:?}",
            request
        );
        pump();
        assert!(!inner.focus_delivery_pending.load(Ordering::Acquire));
        assert!(peer.is_empty());
    }

    fn test_conditional_input_source(byte: u8) -> ConditionalPaneInputSource {
        ConditionalPaneInputSource {
            session_incarnation: TEST_RENDER_CONNECTION_IDENTITY.session_incarnation,
            pane_registration: ReliablePaneRegistrationIdentityV1::from_bytes([byte; 16]),
        }
    }

    fn register_conditional_input_test_pane(
        mux: &Arc<Mux>,
        executor: &promise::spawn::SimpleExecutor,
        inner: &Arc<ClientInner>,
        peer: &TestRpcPeer,
        local_id: PaneId,
        remote_id: PaneId,
    ) -> Arc<ClientPane> {
        let pane = register_resize_test_pane(mux, executor, inner, peer, local_id, remote_id);
        pane.publish_conditional_input_source(Some(test_conditional_input_source(0x69)));
        pane
    }

    fn mouse_test_event(kind: wezterm_term::MouseEventKind) -> MouseEvent {
        MouseEvent {
            kind,
            button: wezterm_term::MouseButton::Left,
            x: 2,
            y: 3,
            x_pixel_offset: 0,
            y_pixel_offset: 0,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn pump_mouse_test(executor: &promise::spawn::SimpleExecutor) {
        for _ in 0..16 {
            if !executor.try_tick().unwrap() {
                break;
            }
        }
    }

    #[test]
    fn mouse_accepted_release_drains_when_scheduler_is_full() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::try_with_limits(
            promise::spawn::MainThreadAdmissionLimits::new(2, 1024 * 1024, 0, 0).unwrap(),
        )
        .unwrap();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane = register_conditional_input_test_pane(&mux, &executor, &inner, &peer, 40, 29);
        let press = mouse_test_event(wezterm_term::MouseEventKind::Press);
        let release = mouse_test_event(wezterm_term::MouseEventKind::Release);
        pane.mouse_event(press).unwrap();
        pump_mouse_test(&executor);
        assert!(!peer.is_empty());
        let occupying = match promise::spawn::try_reserve_main_thread(
            promise::spawn::MainThreadServiceClass::Input,
            16,
        ) {
            promise::spawn::MainThreadReservationOutcome::Reserved(reservation) => reservation,
            other => panic!("occupy remaining scheduler slot: {:?}", other),
        };
        assert!(matches!(
            promise::spawn::try_reserve_main_thread(
                promise::spawn::MainThreadServiceClass::Input,
                16,
            ),
            promise::spawn::MainThreadReservationOutcome::RetryableFull(_)
        ));
        pane.mouse_event(release).unwrap();
        let sent = promise::spawn::block_on(
            peer.respond_next_conditional_input(PaneInputConditionalOutcomeV1::Accepted),
        )
        .unwrap();
        assert_eq!(sent.effect, PaneInputEffectV1::Mouse(press));
        pump_mouse_test(&executor);
        assert!(
            !peer.is_empty(),
            "accepted release must advance without another click or scheduler slot"
        );
        let sent = promise::spawn::block_on(
            peer.respond_next_conditional_input(PaneInputConditionalOutcomeV1::Accepted),
        )
        .unwrap();
        assert_eq!(sent.effect, PaneInputEffectV1::Mouse(release));
        pump_mouse_test(&executor);
        assert!(peer.is_empty());
        drop(occupying);
    }

    #[test]
    fn mouse_scheduler_refusal_has_no_hidden_queued_effect() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::try_with_limits(
            promise::spawn::MainThreadAdmissionLimits::new(1, 1024 * 1024, 0, 0).unwrap(),
        )
        .unwrap();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane = register_conditional_input_test_pane(&mux, &executor, &inner, &peer, 40, 29);
        let occupying = match promise::spawn::try_reserve_main_thread(
            promise::spawn::MainThreadServiceClass::Input,
            16,
        ) {
            promise::spawn::MainThreadReservationOutcome::Reserved(reservation) => reservation,
            other => panic!("occupy scheduler slot: {:?}", other),
        };
        assert!(pane
            .mouse_event(mouse_test_event(wezterm_term::MouseEventKind::Press))
            .is_err());
        drop(occupying);
        pump_mouse_test(&executor);
        assert!(
            peer.is_empty(),
            "rejected event must never become a delayed effect"
        );
        let fresh = mouse_test_event(wezterm_term::MouseEventKind::Release);
        pane.mouse_event(fresh).unwrap();
        pump_mouse_test(&executor);
        assert!(!peer.is_empty());
        let sent = promise::spawn::block_on(
            peer.respond_next_conditional_input(PaneInputConditionalOutcomeV1::Accepted),
        )
        .unwrap();
        assert_eq!(sent.effect, PaneInputEffectV1::Mouse(fresh));
        pump_mouse_test(&executor);
    }

    #[test]
    fn pointer_motion_before_readiness_is_dropped_and_a_click_still_fails() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane = register_conditional_input_test_pane(&mux, &executor, &inner, &peer, 40, 29);
        let motion = MouseEvent {
            button: wezterm_term::MouseButton::None,
            ..mouse_test_event(wezterm_term::MouseEventKind::Move)
        };

        // On a ready connection motion is sent.
        pane.mouse_event(motion).unwrap();
        pump_mouse_test(&executor);
        assert!(!peer.is_empty(), "motion on a ready connection is sent");
        let sent = promise::spawn::block_on(
            peer.respond_next_conditional_input(PaneInputConditionalOutcomeV1::Accepted),
        )
        .unwrap();
        assert_eq!(sent.effect, PaneInputEffectV1::Mouse(motion));
        pump_mouse_test(&executor);
        assert!(peer.is_empty());

        // A GUI launch moves the pointer while the connection bootstraps.
        peer.activate_reconnect_generation(&inner.client).unwrap();
        pane.mouse_event(MouseEvent { x: 5, ..motion }).unwrap();
        let error = pane
            .mouse_event(mouse_test_event(wezterm_term::MouseEventKind::Press))
            .unwrap_err();
        assert!(
            format!("{:#}", error).contains("no agreed codec"),
            "a click before readiness is lost input and must still fail: {:#}",
            error
        );
        pump_mouse_test(&executor);
        assert!(peer.is_empty(), "nothing may enter an unready transport");
    }

    #[test]
    fn mouse_queue_is_bounded_and_retires_unsent_old_generation() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane = register_conditional_input_test_pane(&mux, &executor, &inner, &peer, 40, 29);
        let press = mouse_test_event(wezterm_term::MouseEventKind::Press);
        for _ in 0..256 {
            pane.mouse_event(press).unwrap();
        }
        assert!(pane.mouse_event(press).is_err());
        assert!(peer.is_empty());
        peer.replace_ready_generation(&inner.client, codec::CODEC_VERSION)
            .unwrap();
        for _ in 0..1024 {
            if !executor.try_tick().unwrap() {
                break;
            }
        }
        assert!(
            peer.is_empty(),
            "old-generation events must not cross reconnect"
        );
        pane.mouse_event(press).unwrap();
        pump_mouse_test(&executor);
        assert!(!peer.is_empty());
        let sent = promise::spawn::block_on(
            peer.respond_next_conditional_input(PaneInputConditionalOutcomeV1::Accepted),
        )
        .unwrap();
        assert_eq!(sent.effect, PaneInputEffectV1::Mouse(press));
        pump_mouse_test(&executor);
    }

    #[test]
    fn mouse_queued_event_rejects_retired_registration_and_same_id_replacement() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let old = register_conditional_input_test_pane(&mux, &executor, &inner, &peer, 40, 29);
        let press = mouse_test_event(wezterm_term::MouseEventKind::Press);
        old.mouse_event(press).unwrap();
        assert!(
            peer.is_empty(),
            "accepted input is still awaiting its worker"
        );

        // Retire only the local registration, without killing the remote pane.
        *old.ignore_next_kill.lock() = true;
        mux.remove_pane(40);
        let replacement =
            register_conditional_input_test_pane(&mux, &executor, &inner, &peer, 40, 30);
        // The registration helper drains the executor and checks that the only
        // RPC was the replacement's palette: neither old nor replacement mouse
        // target may receive the accepted event from the retired registration.
        assert!(peer.is_empty());
        assert!(old.mouse_event(press).is_err());
        pump_mouse_test(&executor);
        assert!(
            peer.is_empty(),
            "stale producer must not admit a new effect"
        );

        let release = mouse_test_event(wezterm_term::MouseEventKind::Release);
        replacement.mouse_event(release).unwrap();
        pump_mouse_test(&executor);
        assert!(!peer.is_empty());
        let sent = promise::spawn::block_on(
            peer.respond_next_conditional_input(PaneInputConditionalOutcomeV1::Accepted),
        )
        .unwrap();
        assert_eq!(sent.pane_id, 30);
        assert_eq!(sent.effect, PaneInputEffectV1::Mouse(release));
        pump_mouse_test(&executor);
        assert!(peer.is_empty());
    }

    #[test]
    fn queued_mouse_keeps_admitted_source_after_topology_authority_is_withdrawn() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane = register_conditional_input_test_pane(&mux, &executor, &inner, &peer, 40, 29);
        let press = mouse_test_event(wezterm_term::MouseEventKind::Press);
        pane.mouse_event(press).unwrap();
        let source = pane.withdraw_conditional_input_source().unwrap();
        pane.publish_conditional_input_source(Some(test_conditional_input_source(0x70)));
        pump_mouse_test(&executor);
        let sent = promise::spawn::block_on(
            peer.respond_next_conditional_input(PaneInputConditionalOutcomeV1::IdentityMismatch),
        )
        .unwrap();
        assert_eq!(sent.session_incarnation, source.session_incarnation);
        assert_eq!(sent.pane_registration, source.pane_registration);
        assert_eq!(sent.effect, PaneInputEffectV1::Mouse(press));
        pump_mouse_test(&executor);
        assert!(
            peer.is_empty(),
            "a rejected source must not be probed and replayed"
        );
        pane.mouse_event(press)
            .expect_err("a later event cannot adopt the replacement source");
    }

    #[test]
    fn current_mouse_wheel_queue_splits_coalescing_at_the_wire_effect_limit() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane = register_conditional_input_test_pane(&mux, &executor, &inner, &peer, 40, 29);
        let wheel = MouseEvent {
            button: wezterm_term::MouseButton::WheelDown(512),
            ..mouse_test_event(wezterm_term::MouseEventKind::Press)
        };
        for _ in 0..3 {
            pane.mouse_event(wheel).unwrap();
        }
        pump_mouse_test(&executor);
        let first = promise::spawn::block_on(
            peer.respond_next_conditional_input(PaneInputConditionalOutcomeV1::Accepted),
        )
        .unwrap();
        let PaneInputEffectV1::Mouse(first_event) = first.effect else {
            panic!("wheel queue must emit mouse input");
        };
        assert_eq!(
            first_event.button,
            wezterm_term::MouseButton::WheelDown(1024)
        );
        pump_mouse_test(&executor);
        let second = promise::spawn::block_on(
            peer.respond_next_conditional_input(PaneInputConditionalOutcomeV1::Accepted),
        )
        .unwrap();
        let PaneInputEffectV1::Mouse(second_event) = second.effect else {
            panic!("wheel queue must emit mouse input");
        };
        assert_eq!(
            second_event.button,
            wezterm_term::MouseButton::WheelDown(512)
        );
        assert!(first.input_serial < second.input_serial);
        pump_mouse_test(&executor);
        assert!(peer.is_empty());
    }

    #[test]
    fn explicit_legacy_mouse_keeps_its_existing_numeric_wire_lane() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        peer.replace_ready_generation(&inner.client, LEGACY46_CODEC_VERSION)
            .unwrap();
        let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 40, 29);
        let press = mouse_test_event(wezterm_term::MouseEventKind::Press);
        pane.mouse_event(press).unwrap();
        pump_mouse_test(&executor);
        let sent = promise::spawn::block_on(peer.respond_next_unit()).unwrap();
        assert!(matches!(sent, Pdu::SendMouseEvent(request) if request.event == press));
        pump_mouse_test(&executor);
        assert!(peer.is_empty());
    }

    #[test]
    fn mouse_worker_cancellation_releases_lane_and_discards_unsent_suffix() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane = register_conditional_input_test_pane(&mux, &executor, &inner, &peer, 40, 29);
        pane.mouse_event(mouse_test_event(wezterm_term::MouseEventKind::Press))
            .unwrap();
        drop(executor);
        assert!(peer.is_empty());
        let executor = promise::spawn::SimpleExecutor::new();
        let fresh = mouse_test_event(wezterm_term::MouseEventKind::Release);
        pane.mouse_event(fresh).unwrap();
        pump_mouse_test(&executor);
        assert!(!peer.is_empty());
        let sent = promise::spawn::block_on(
            peer.respond_next_conditional_input(PaneInputConditionalOutcomeV1::Accepted),
        )
        .unwrap();
        assert_eq!(sent.effect, PaneInputEffectV1::Mouse(fresh));
        pump_mouse_test(&executor);
        assert!(
            peer.is_empty(),
            "cancelled press must not survive the worker generation"
        );
    }

    #[test]
    fn resize_scheduler_retryable_full_coalesces_and_retries_by_pre_admitted_driver() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::try_with_limits(
            promise::spawn::MainThreadAdmissionLimits::new(2, 128 * 1024, 0, 0).unwrap(),
        )
        .unwrap();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        inner.start_resize_retry_driver().unwrap();

        let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 40, 29);

        let occupying_reservation = match promise::spawn::try_reserve_main_thread(
            promise::spawn::MainThreadServiceClass::Input,
            16,
        ) {
            promise::spawn::MainThreadReservationOutcome::Reserved(res) => res,
            outcome => panic!("expected occupying reservation, got {:?}", outcome),
        };

        let mut size = TerminalSize {
            cols: 60,
            rows: 20,
            pixel_width: 800,
            pixel_height: 600,
            dpi: 96,
        };
        pane.resize(size).unwrap();
        assert!(pane.resize_delivery.lock().unadmitted_retry.is_some());
        assert_eq!(pane.renderable.lock().inner.borrow().dimensions.cols, 60);

        size.cols = 75;
        pane.resize(size).unwrap();
        assert_eq!(
            pane.resize_delivery
                .lock()
                .unadmitted_retry
                .as_ref()
                .unwrap()
                .cols,
            75
        );
        assert_eq!(pane.renderable.lock().inner.borrow().dimensions.cols, 75);

        executor.try_tick().unwrap();

        assert!(
            !peer.is_empty(),
            "retry driver must admit the pending resize"
        );
        let request = promise::spawn::block_on(peer.respond_next_unit()).unwrap();
        assert!(matches!(request, Pdu::Resize(Resize { size: observed, .. }) if observed == size));

        executor.try_tick().unwrap();
        assert!(!pane.resize_delivery.lock().failed);
        assert!(pane.resize_delivery.lock().unadmitted_retry.is_none());
        assert!(peer.is_empty());

        drop(occupying_reservation);
    }

    #[test]
    fn resize_scheduler_retryable_full_revokes_on_generation_retirement() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::try_with_limits(
            promise::spawn::MainThreadAdmissionLimits::new(2, 128 * 1024, 0, 0).unwrap(),
        )
        .unwrap();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        inner.start_resize_retry_driver().unwrap();

        let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 40, 29);

        let occupying = match promise::spawn::try_reserve_main_thread(
            promise::spawn::MainThreadServiceClass::Input,
            16,
        ) {
            promise::spawn::MainThreadReservationOutcome::Reserved(res) => res,
            outcome => panic!("expected occupying reservation, got {:?}", outcome),
        };

        let size = TerminalSize {
            cols: 70,
            rows: 22,
            pixel_width: 800,
            pixel_height: 600,
            dpi: 96,
        };
        pane.resize(size).unwrap();
        assert!(pane.resize_delivery.lock().unadmitted_retry.is_some());

        peer.replace_ready_generation(&inner.client, CODEC_VERSION)
            .unwrap();

        executor.try_tick().unwrap();

        assert!(peer.is_empty(), "retired generation must not send RPC");
        assert!(pane.resize_delivery.lock().unadmitted_retry.is_none());
        assert!(
            pane.resize_delivery.lock().failed,
            "retired generation must settle as failed, not success"
        );
        drop(occupying);
    }

    #[test]
    fn resize_scheduler_retryable_full_revokes_on_domain_detach() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::try_with_limits(
            promise::spawn::MainThreadAdmissionLimits::new(2, 128 * 1024, 0, 0).unwrap(),
        )
        .unwrap();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        inner.start_resize_retry_driver().unwrap();

        let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 40, 29);

        let occupying = match promise::spawn::try_reserve_main_thread(
            promise::spawn::MainThreadServiceClass::Input,
            16,
        ) {
            promise::spawn::MainThreadReservationOutcome::Reserved(res) => res,
            outcome => panic!("expected occupying reservation, got {:?}", outcome),
        };

        let size = TerminalSize {
            cols: 72,
            rows: 24,
            pixel_width: 800,
            pixel_height: 600,
            dpi: 96,
        };
        pane.resize(size).unwrap();
        assert!(pane.resize_delivery.lock().unadmitted_retry.is_some());

        inner.mark_detached();

        executor.try_tick().unwrap();

        assert!(peer.is_empty(), "detached domain must not send RPC");
        assert!(pane.resize_delivery.lock().unadmitted_retry.is_none());
        assert!(
            pane.resize_delivery.lock().failed,
            "detaching must settle accepted unsent resize ownership"
        );
        drop(occupying);
    }

    #[test]
    fn resize_scheduler_retryable_full_superseded_by_explicit_unchanged_resize() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::try_with_limits(
            promise::spawn::MainThreadAdmissionLimits::new(2, 128 * 1024, 0, 0).unwrap(),
        )
        .unwrap();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        inner.start_resize_retry_driver().unwrap();

        let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 40, 29);

        let occupying = match promise::spawn::try_reserve_main_thread(
            promise::spawn::MainThreadServiceClass::Input,
            16,
        ) {
            promise::spawn::MainThreadReservationOutcome::Reserved(res) => res,
            outcome => panic!("expected occupying reservation, got {:?}", outcome),
        };

        let initial_size = TerminalSize {
            cols: 80,
            rows: 24,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let new_size = TerminalSize {
            cols: 90,
            rows: 30,
            pixel_width: 900,
            pixel_height: 600,
            dpi: 96,
        };
        pane.resize(new_size).unwrap();
        assert!(pane.resize_delivery.lock().unadmitted_retry.is_some());
        assert_eq!(pane.renderable.lock().inner.borrow().dimensions.cols, 90);

        // Repeated resize with the SAME desired geometry must retain pending intent
        pane.resize(new_size).unwrap();
        assert!(
            pane.resize_delivery.lock().unadmitted_retry.is_some(),
            "same desired geometry must retain pending intent"
        );
        assert_eq!(pane.renderable.lock().inner.borrow().dimensions.cols, 90);

        // Drop occupying reservation so subsequent resize goes through normal dispatch
        drop(occupying);

        // Returning to original geometry supersedes unadmitted retry and goes through normal dispatch
        pane.resize(initial_size).unwrap();
        assert!(
            pane.resize_delivery.lock().unadmitted_retry.is_none(),
            "superseded unsent retry cleared on changed desired geometry"
        );

        // Tick executor: the driver encounters the superseded attempt for new_size and drops it;
        // only the newly dispatched RPC for initial_size arrives at peer.
        executor.try_tick().unwrap();

        assert!(!peer.is_empty(), "new desired geometry must be admitted");
        let request = promise::spawn::block_on(peer.respond_next_unit()).unwrap();
        assert!(
            matches!(request, Pdu::Resize(Resize { size: observed, .. }) if observed == initial_size),
            "peer must receive RPC for initial_size, not superseded new_size"
        );
        executor.try_tick().unwrap();

        assert!(peer.is_empty(), "superseded retry must not send extra RPC");
        assert_eq!(
            pane.renderable.lock().inner.borrow().dimensions.cols,
            initial_size.cols
        );
    }

    #[test]
    fn resize_scheduler_retryable_full_queue_capacity_rejects_excess() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let coordinator = &inner.resize_coordinator;

        let rpc_scope = inner.client.rpc_scope();
        let size = TerminalSize::default();

        let mut panes = Vec::with_capacity(MAX_COALESCED_RESIZE_INTENTS);
        for i in 0..MAX_COALESCED_RESIZE_INTENTS {
            let pane =
                register_resize_test_pane(&mux, &executor, &inner, &peer, 1000 + i, 2000 + i);
            let registration = pane.mux_registration.load().expect("bound registration");
            let intent = QueuedResizeIntent {
                pane_id: pane.pane_id(),
                remote_tab_id: 1,
                remote_pane_id: pane.pane_id(),
                registration,
                delivery_state: Arc::clone(&pane.resize_delivery),
                rpc_scope: rpc_scope.clone(),
                attempt: 1,
                size,
            };
            coordinator.enqueue(intent).unwrap();
            panes.push(pane);
        }

        // Updating an existing pane must succeed by coalescing
        let pane0_registration = panes[0]
            .mux_registration
            .load()
            .expect("bound registration");
        let updated_intent = QueuedResizeIntent {
            pane_id: panes[0].pane_id(),
            remote_tab_id: 1,
            remote_pane_id: panes[0].pane_id(),
            registration: pane0_registration,
            delivery_state: Arc::clone(&panes[0].resize_delivery),
            rpc_scope: rpc_scope.clone(),
            attempt: 2,
            size,
        };
        coordinator.enqueue(updated_intent).unwrap();

        // Adding an excess pane beyond capacity must be rejected
        let excess_pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 9999, 9999);
        let excess_registration = excess_pane
            .mux_registration
            .load()
            .expect("bound registration");
        let excess_intent = QueuedResizeIntent {
            pane_id: excess_pane.pane_id(),
            remote_tab_id: 1,
            remote_pane_id: excess_pane.pane_id(),
            registration: excess_registration,
            delivery_state: Arc::clone(&excess_pane.resize_delivery),
            rpc_scope: rpc_scope.clone(),
            attempt: 1,
            size,
        };
        let err = coordinator.enqueue(excess_intent).unwrap_err();
        assert!(err.to_string().contains("reached fixed capacity"));
    }

    #[test]
    fn resize_scheduler_retryable_full_cancels_in_flight_replies_and_releases_permit_on_detach() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::try_with_limits(
            promise::spawn::MainThreadAdmissionLimits::new(2, 128 * 1024, 0, 0).unwrap(),
        )
        .unwrap();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        inner.start_resize_retry_driver().unwrap();

        assert_eq!(executor.admission_snapshot().active_tasks, 1);

        let mut panes = Vec::new();
        for i in 0..MAX_CONCURRENT_RESIZE_REPLIES {
            panes.push(register_resize_test_pane(
                &mux,
                &executor,
                &inner,
                &peer,
                300 + i,
                400 + i,
            ));
        }

        let occupying = match promise::spawn::try_reserve_main_thread(
            promise::spawn::MainThreadServiceClass::Input,
            16,
        ) {
            promise::spawn::MainThreadReservationOutcome::Reserved(res) => res,
            outcome => panic!("expected occupying reservation, got {:?}", outcome),
        };

        let target_size = TerminalSize {
            cols: 120,
            rows: 35,
            pixel_width: 1200,
            pixel_height: 700,
            dpi: 96,
        };

        for pane in &panes {
            pane.resize(target_size).unwrap();
            assert!(pane.resize_delivery.lock().unadmitted_retry.is_some());
        }

        drop(occupying);

        executor.try_tick().unwrap();

        for pane in &panes {
            assert!(pane.resize_delivery.lock().unadmitted_retry.is_none());
            assert!(!pane.resize_delivery.lock().failed);
        }

        assert_eq!(executor.admission_snapshot().active_tasks, 1);

        inner.mark_detached();

        for _ in 0..32 {
            if !executor.try_tick().unwrap() {
                break;
            }
        }

        assert_eq!(executor.admission_snapshot().active_tasks, 0);

        for pane in &panes {
            assert!(
                pane.resize_delivery.lock().failed,
                "in-flight reply must settle as failed on detach"
            );
        }
    }

    #[test]
    fn resize_completion_owner_cancellation_retains_failure_without_replay() {
        let _scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane = test_client_pane(&inner, 40, 29);
        pane.resize(TerminalSize {
            cols: 90,
            rows: 24,
            pixel_width: 900,
            pixel_height: 480,
            dpi: 96,
        })
        .unwrap();
        assert!(!pane.resize_delivery.lock().failed);
        drop(executor);
        assert!(pane.resize_delivery.lock().failed);
        promise::spawn::block_on(peer.discard_next_queued_rpc()).unwrap();
        assert!(
            peer.is_empty(),
            "cancelled completion must not replay resize"
        );
    }

    #[test]
    fn resize_waiter_cancellation_retains_failure_and_old_completion_cannot_clear_newer() {
        let state = Arc::new(Mutex::new(ResizeDeliveryState::default()));
        let first = state.lock().begin().unwrap();
        let first_observation = Arc::clone(&state.lock().pending_observation);
        let first_delivery = ResizeDelivery {
            state: Arc::clone(&state),
            attempt: first,
            registration: None,
            settled: false,
        };
        drop(first_delivery);
        assert!(state.lock().failed);
        assert!(!first_observation.load(Ordering::Acquire));
        let second = state.lock().begin().unwrap();
        let second_observation = Arc::clone(&state.lock().pending_observation);
        assert!(!Arc::ptr_eq(&first_observation, &second_observation));
        assert!(!state.lock().settle(first, false));
        assert!(second_observation.load(Ordering::Acquire));
        assert!(!state.lock().settle(second, false));
        assert!(!second_observation.load(Ordering::Acquire));
        assert!(!state.lock().settle(first, true));
        assert!(
            state.lock().failed,
            "old success cannot clear newer failure"
        );
    }

    /// A refused resize used to log only "remote resize failed or has an
    /// unknown outcome", so the operator's bursts of them could not be told
    /// apart. A reply's error now settles the attempt and names its cause.
    #[test]
    fn a_refused_resize_reply_settles_failed_and_names_its_cause() {
        let state = Arc::new(Mutex::new(ResizeDeliveryState::default()));
        let attempt = state.lock().begin().unwrap();
        let mut delivery = ResizeDelivery {
            state: Arc::clone(&state),
            attempt,
            registration: None,
            settled: false,
        };
        let reply: anyhow::Result<UnitResponse> =
            Err(anyhow::anyhow!("no such tab 23").context("mux rejected Resize for pane 7"));
        delivery.settle_reply(&reply);
        assert!(delivery.settled);
        assert!(state.lock().failed);
        assert_eq!(
            resize_failure_message(reply.as_ref().err()),
            "remote resize failed or has an unknown outcome; no automatic replay: \
             mux rejected Resize for pane 7: no such tab 23"
        );
        assert!(resize_failure_message(None)
            .ends_with("no reply (the request was cancelled, or its connection or pane retired)"));

        let next = state.lock().begin().unwrap();
        let mut delivery = ResizeDelivery {
            state: Arc::clone(&state),
            attempt: next,
            registration: None,
            settled: false,
        };
        delivery.settle_reply(&Ok::<_, anyhow::Error>(UnitResponse {}));
        assert!(!state.lock().failed, "a confirmed reply clears the failure");
    }

    #[test]
    fn rejected_interactive_inputs_do_not_publish_local_prediction_authority() {
        let inner = test_client_inner(17);
        let pane = test_client_pane(&inner, 40, 29);
        let before = pane.renderable.lock().inner.borrow().input_serial;

        pane.key_down(KeyCode::Char('x'), KeyModifiers::NONE)
            .expect_err("closed test transport must reject input during exact admission");

        let after = pane.renderable.lock().inner.borrow().input_serial;
        assert_eq!(
            after, before,
            "rejected input must not advance prediction authority"
        );

        pane.send_paste("paste")
            .expect_err("closed test transport must reject paste during exact admission");

        let after_paste = pane.renderable.lock().inner.borrow().input_serial;
        assert_eq!(
            after_paste, before,
            "rejected paste must not advance prediction authority"
        );
    }

    #[test]
    fn legacy_key_dispatch_generation_swap_cannot_redirect_onto_reliable_successor() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        peer.replace_ready_generation(&inner.client, LEGACY46_CODEC_VERSION)
            .expect("install exact legacy key generation");
        let pane = test_client_pane(&inner, 153, 139);
        let pane_for_mux: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&pane_for_mux)
            .expect("register exact-generation key-dispatch pane");
        inner.reliable_input_queue.state.lock().worker_running = true;

        for kind in [
            ReliableKeyEventKindV1::KeyDown,
            ReliableKeyEventKindV1::KeyUp,
        ] {
            inner
                .reliable_input_queue
                .arm_after_interactive_scope_capture_generation_barrier(
                    peer.clone(),
                    CODEC_VERSION_MIN_SUPPORTED,
                );
            let result = match kind {
                ReliableKeyEventKindV1::KeyDown => {
                    pane.key_down(KeyCode::Char('g'), KeyModifiers::CTRL)
                }
                ReliableKeyEventKindV1::KeyUp => {
                    pane.key_up(KeyCode::Char('g'), KeyModifiers::CTRL)
                }
            };
            result.expect_err(
                "retired exact legacy scope must fail admission instead of redirecting onto the supported current dialect",
            );
            assert!(
                peer.is_empty(),
                "legacy PDU must not enter the reliable successor generation"
            );
            assert!(inner.reliable_input_queue.state.lock().pending.is_empty());

            match kind {
                ReliableKeyEventKindV1::KeyDown => pane
                    .key_down(KeyCode::Char('g'), KeyModifiers::CTRL)
                    .expect("retry on the exact current generation queues reliably"),
                ReliableKeyEventKindV1::KeyUp => pane
                    .key_up(KeyCode::Char('g'), KeyModifiers::CTRL)
                    .expect("retry on the exact current generation queues reliably"),
            }
            let queued = inner.reliable_input_queue.state.lock().pending[0].clone();
            let QueuedReliableInputPayload::Key {
                request,
                initial_rpc_scope,
                effect_may_have_reached,
                ..
            } = &queued.payload
            else {
                panic!("current-dialect retry must enter the reliable key lane");
            };
            assert_eq!(request.kind, kind);
            assert_eq!(
                initial_rpc_scope
                    .as_ref()
                    .and_then(RpcGenerationScope::agreed_codec_version),
                Some(CODEC_VERSION_MIN_SUPPORTED)
            );
            assert!(!effect_may_have_reached);
            assert!(inner
                .reliable_input_queue
                .complete_front(&queued, "test_complete"));

            peer.replace_ready_generation(&inner.client, LEGACY46_CODEC_VERSION)
                .expect("restore exact legacy key generation for the next control");
        }
    }

    #[test]
    fn reliable_key_downgrade_before_first_send_preserves_safe_legacy_fallback() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        // The oldest current dialect carries traced reliable keys; Legacy46 is
        // the only older peer left to downgrade to.
        peer.replace_ready_generation(&inner.client, CODEC_VERSION_MIN_SUPPORTED)
            .expect("install the oldest current traced reliable-key generation");
        let pane = test_client_pane(&inner, 154, 140);
        let pane_for_mux: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&pane_for_mux)
            .expect("register reliable-to-legacy key pane");
        inner.reliable_input_queue.state.lock().worker_running = true;

        for kind in [
            ReliableKeyEventKindV1::KeyDown,
            ReliableKeyEventKindV1::KeyUp,
        ] {
            match kind {
                ReliableKeyEventKindV1::KeyDown => pane
                    .key_down_with_trace_context(
                        KeyCode::Char('d'),
                        KeyModifiers::ALT,
                        sampled_reliable_key_context(),
                    )
                    .expect("traced key-down enters the exact reliable lane"),
                ReliableKeyEventKindV1::KeyUp => pane
                    .key_up_with_trace_context(
                        KeyCode::Char('d'),
                        KeyModifiers::ALT,
                        sampled_reliable_key_context(),
                    )
                    .expect("traced key-up enters the exact reliable lane"),
            }
            let entry = inner.reliable_input_queue.state.lock().pending[0].clone();
            inner
                .reliable_input_queue
                .arm_after_claim_generation_barrier(peer.clone(), LEGACY46_CODEC_VERSION);
            let raced = promise::spawn::block_on(ReliableInputQueue::attempt(
                &inner.reliable_input_queue,
                &inner,
                &entry,
            ));
            assert!(matches!(
                raced,
                ReliableInputAttempt::Retry(delay, "transport_retired")
                    if delay == RELIABLE_INPUT_TRANSPORT_RETRY_DELAY
            ));
            assert!(peer.is_empty());
            let legacy_generation = inner
                .client
                .rpc_scope()
                .connection_generation()
                .expect("legacy test transport has an exact generation");
            let (legacy, consumed_context) = inner
                .reliable_input_queue
                .claim_front_legacy_key_attempt(&entry, legacy_generation)
                .expect("definitely-not-sent reliable attempt permits one legacy effect");
            assert_eq!(consumed_context, Some(sampled_reliable_key_context()));
            assert!(matches!(
                (kind, legacy),
                (
                    ReliableKeyEventKindV1::KeyDown,
                    LegacyKeyWireAttempt::KeyDown(_)
                ) | (
                    ReliableKeyEventKindV1::KeyUp,
                    LegacyKeyWireAttempt::KeyUp(_)
                )
            ));
            assert!(inner
                .reliable_input_queue
                .complete_front(&entry, "test_complete"));

            peer.replace_ready_generation(&inner.client, CODEC_VERSION_MIN_SUPPORTED)
                .expect("restore reliable generation for the next downgrade control");
        }
    }

    #[test]
    fn definitely_not_sent_retry_preserves_prior_reliable_key_ambiguity() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        peer.replace_ready_generation(&inner.client, CODEC_VERSION_MIN_SUPPORTED)
            .expect("install the oldest current traced reliable-key generation");
        let pane = test_client_pane(&inner, 157, 143);
        let pane_for_mux: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&pane_for_mux)
            .expect("register cumulative-ambiguity key pane");
        inner.reliable_input_queue.state.lock().worker_running = true;

        pane.key_down_with_trace_context(
            KeyCode::Char('a'),
            KeyModifiers::ALT,
            sampled_reliable_key_context(),
        )
        .expect("traced key enters the exact reliable lane");
        let entry = inner.reliable_input_queue.state.lock().pending[0].clone();
        let pane_registration = ReliablePaneRegistrationIdentityV1::from_bytes([0x55; 16]);
        assert!(inner.reliable_input_queue.bind_front_pane_authority(
            &entry,
            pane_authority_binding(
                TEST_RENDER_CONNECTION_IDENTITY.session_incarnation,
                pane_registration,
            ),
        ));
        let (prior_effect_attempt, _) = inner
            .reliable_input_queue
            .claim_front_wire_attempt(
                &entry,
                ReliableInputCodecDisposition::ReliableTraced,
                TEST_RENDER_CONNECTION_IDENTITY.session_incarnation,
            )
            .expect("first authority-bound attempt reaches uncertain transport");
        let ReliableInputWireAttempt::Traced(prior_effect_attempt) = prior_effect_attempt else {
            panic!("first effect-eligible attempt must carry its sampled context");
        };
        assert_eq!(
            prior_effect_attempt.request.pane_registration,
            Some(pane_registration)
        );
        assert!(inner
            .reliable_input_queue
            .set_front_key_ambiguity(&entry, true));

        inner
            .reliable_input_queue
            .arm_after_claim_generation_barrier(peer.clone(), LEGACY46_CODEC_VERSION);
        let raced = promise::spawn::block_on(ReliableInputQueue::attempt(
            &inner.reliable_input_queue,
            &inner,
            &entry,
        ));
        assert!(matches!(
            raced,
            ReliableInputAttempt::Retry(delay, "transport_retired")
                if delay == RELIABLE_INPUT_TRANSPORT_RETRY_DELAY
        ));
        assert!(peer.is_empty());
        let legacy_generation = inner
            .client
            .rpc_scope()
            .connection_generation()
            .expect("legacy test transport has an exact generation");
        assert!(matches!(
            inner
                .reliable_input_queue
                .claim_front_legacy_key_attempt(&entry, legacy_generation),
            Err(ReliableKeyClaimError::ServerRestartAfterAmbiguousAttempt)
        ));

        // Once an effect-capable attempt originates on the same legacy
        // transport, neither a same-generation retry nor a successor may
        // replay it: the former remains ambiguous and the latter has lost the
        // only physical-connection fence available to codec 46.
        assert!(inner
            .reliable_input_queue
            .set_front_key_ambiguity(&entry, false));
        {
            let mut state = inner.reliable_input_queue.state.lock();
            let QueuedReliableInputPayload::Key {
                attempted_authority,
                ..
            } = &mut state.pending[0].payload
            else {
                panic!("test entry must remain a queued key");
            };
            *attempted_authority = None;
        }
        inner
            .reliable_input_queue
            .claim_front_legacy_key_attempt(&entry, legacy_generation)
            .expect("first legacy attempt is admitted on its exact transport");
        assert!(inner
            .reliable_input_queue
            .set_front_key_ambiguity(&entry, true));
        assert!(matches!(
            inner
                .reliable_input_queue
                .claim_front_legacy_key_attempt(&entry, legacy_generation),
            Err(ReliableKeyClaimError::ReliableEffectMayHaveReached)
        ));
        let successor_generation = NonZeroU64::new(
            legacy_generation
                .get()
                .checked_add(1)
                .expect("test transport generation can advance"),
        )
        .expect("advanced test transport generation is nonzero");
        assert!(matches!(
            inner
                .reliable_input_queue
                .claim_front_legacy_key_attempt(&entry, successor_generation),
            Err(ReliableKeyClaimError::ServerRestartAfterAmbiguousAttempt)
        ));
    }

    #[test]
    fn sampled_paste_uses_exact_pdu123_once_and_preserves_operational_bytes() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane = register_conditional_input_test_pane(&mux, &executor, &inner, &peer, 40, 29);
        let source = test_conditional_input_source(0x69);
        let payload = "private paste bytes\nwith ordering";

        pane.send_paste_with_trace_context(payload, sampled_paste_context())
            .expect("sampled paste should enter the exact current transport");
        let request = promise::spawn::block_on(
            peer.respond_next_conditional_input(PaneInputConditionalOutcomeV1::Accepted),
        )
        .expect("test peer should receive conditional paste");
        assert_eq!(request.pane_id, 29);
        assert_eq!(
            request.effect,
            PaneInputEffectV1::Paste(payload.to_string())
        );
        assert_eq!(request.session_incarnation, source.session_incarnation);
        assert_eq!(request.pane_registration, source.pane_registration);
        assert!(!request.input_serial.is_empty());
        assert_eq!(
            pane.renderable.lock().inner.borrow().input_serial,
            request.input_serial
        );
        pump_mouse_test(&executor);
        assert!(
            peer.is_empty(),
            "trace omission must not create a numeric-only second effect"
        );
    }

    #[test]
    fn paste_generation_swaps_never_redirect_the_frozen_request() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane = register_conditional_input_test_pane(&mux, &executor, &inner, &peer, 155, 141);
        let payload = "generation-bound paste";
        let before = pane.renderable.lock().inner.borrow().input_serial;
        inner
            .reliable_input_queue
            .arm_after_interactive_scope_capture_generation_barrier(
                peer.clone(),
                LEGACY46_CODEC_VERSION,
            );
        pane.send_paste_with_trace_context(payload, sampled_paste_context())
            .expect_err("a captured current request must not redirect onto a legacy successor");
        assert!(peer.is_empty());
        assert_eq!(pane.renderable.lock().inner.borrow().input_serial, before);

        pane.send_paste_with_trace_context(payload, sampled_paste_context())
            .expect("an explicit new legacy action keeps its old dialect");
        let Pdu::SendPaste(request) = promise::spawn::block_on(peer.respond_next_unit()).unwrap()
        else {
            panic!("explicit legacy paste must use PDU13");
        };
        assert_eq!(request.data, payload);
        pump_mouse_test(&executor);
        let before = pane.renderable.lock().inner.borrow().input_serial;
        inner
            .reliable_input_queue
            .arm_after_interactive_scope_capture_generation_barrier(
                peer.clone(),
                CODEC_VERSION_MIN_SUPPORTED,
            );
        pane.send_paste(payload)
            .expect_err("a captured legacy request must not redirect onto a current successor");
        assert!(peer.is_empty());
        assert_eq!(pane.renderable.lock().inner.borrow().input_serial, before);

        pane.send_paste(payload)
            .expect("new current action uses its original pane witness");
        let request = promise::spawn::block_on(
            peer.respond_next_conditional_input(PaneInputConditionalOutcomeV1::Accepted),
        )
        .unwrap();
        assert_eq!(
            request.pane_registration,
            test_conditional_input_source(0x69).pane_registration
        );
        pump_mouse_test(&executor);
        assert!(peer.is_empty());
    }

    #[test]
    fn current_paste_and_mouse_refuse_missing_identity_before_admission() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 40, 29);
        let before = pane.renderable.lock().inner.borrow().input_serial;
        let mouse = mouse_test_event(wezterm_term::MouseEventKind::Press);
        pane.send_paste("no topology witness")
            .expect_err("viewing alone grants no input authority");
        pane.mouse_event(mouse)
            .expect_err("no late identity probe for queued mouse");
        assert!(peer.is_empty());
        assert_eq!(pane.renderable.lock().inner.borrow().input_serial, before);

        pane.publish_conditional_input_source(Some(test_conditional_input_source(0x69)));
        peer.replace_ready_generation(&inner.client, CODEC_VERSION)
            .unwrap();
        let oversized = "x".repeat(MAX_CONDITIONAL_PANE_INPUT_PASTE_BYTES + 1);
        pane.send_paste(&oversized)
            .expect_err("paste bound is checked before admission");
        pane.mouse_event(MouseEvent { y: -1, ..mouse })
            .expect_err("mouse coordinates are checked before queue admission");
        assert!(peer.is_empty());
        assert_eq!(pane.renderable.lock().inner.borrow().input_serial, before);
    }

    /// Every current dialect (75 and up) carries conditional pane input, so
    /// the one peer that still takes paste and mouse by pane number is a
    /// Legacy46 mux (ft-wratz). It also predates the traced paste.
    #[test]
    fn legacy46_peers_take_paste_and_mouse_by_pane_number() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 40, 29);
        let press = mouse_test_event(wezterm_term::MouseEventKind::Press);
        peer.replace_ready_generation(&inner.client, LEGACY46_CODEC_VERSION)
            .unwrap();
        pane.send_paste("by pane number").unwrap();
        let Pdu::SendPaste(request) = promise::spawn::block_on(peer.respond_next_unit()).unwrap()
        else {
            panic!("Legacy46 paste must use PDU13");
        };
        assert_eq!(request.pane_id, 29);
        assert_eq!(request.data, "by pane number");
        assert_eq!(
            pane.renderable.lock().inner.borrow().input_serial,
            request.input_serial
        );
        pump_mouse_test(&executor);

        pane.send_paste_with_trace_context("sampled", sampled_paste_context())
            .unwrap();
        let sent = promise::spawn::block_on(peer.respond_next_unit()).unwrap();
        pump_mouse_test(&executor);
        assert!(
            matches!(&sent, Pdu::SendPaste(request) if request.data == "sampled"),
            "Legacy46 predates the traced paste: {:?}",
            sent
        );

        pane.mouse_event(press).unwrap();
        pump_mouse_test(&executor);
        let sent = promise::spawn::block_on(peer.respond_next_unit()).unwrap();
        assert!(
            matches!(&sent, Pdu::SendMouseEvent(request) if request.pane_id == 29 && request.event == press),
            "Legacy46 mouse must use the pane number: {:?}",
            sent
        );
        pump_mouse_test(&executor);
        assert!(peer.is_empty());
    }

    #[test]
    fn conditional_paste_unknown_or_cancelled_receipt_is_never_replayed() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane = register_conditional_input_test_pane(&mux, &executor, &inner, &peer, 40, 29);
        pane.send_paste("one ambiguous action").unwrap();
        promise::spawn::block_on(
            peer.respond_next_conditional_input(PaneInputConditionalOutcomeV1::Indeterminate),
        )
        .unwrap();
        pump_mouse_test(&executor);
        assert!(
            peer.is_empty(),
            "unknown callback outcome does not authorize replay"
        );

        pane.send_paste("one cancelled waiter").unwrap();
        drop(executor);
        promise::spawn::block_on(peer.discard_next_queued_rpc()).unwrap();
        assert!(
            peer.is_empty(),
            "cancelling an admitted waiter does not replay the paste"
        );
        let _executor = promise::spawn::SimpleExecutor::new();
    }

    #[test]
    fn conditional_input_source_withdrawal_never_adopts_a_later_replacement() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane = register_conditional_input_test_pane(&mux, &executor, &inner, &peer, 40, 29);
        let original = test_conditional_input_source(0x69);
        assert_eq!(pane.withdraw_conditional_input_source(), Some(original));
        pane.publish_conditional_input_source(None);
        pane.send_paste("unavailable join")
            .expect_err("unavailable authority disables input");
        pane.publish_conditional_input_source(Some(test_conditional_input_source(0x70)));
        pane.send_paste("replacement")
            .expect_err("the old mirror cannot adopt its successor");
        assert_eq!(pane.withdraw_conditional_input_source(), Some(original));
        assert!(peer.is_empty());
        pane.publish_conditional_input_source(Some(original));
        pane.send_paste("same original")
            .expect("an exact same-source refresh may restore readiness");
        promise::spawn::block_on(
            peer.respond_next_conditional_input(PaneInputConditionalOutcomeV1::Accepted),
        )
        .unwrap();
        pump_mouse_test(&executor);
    }

    #[test]
    fn reliable_input_queue_has_a_hard_bound_and_retains_fifo_identity() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane = test_client_pane(&inner, 43, 29);
        let pane_for_mux: Arc<dyn Pane> = pane;
        mux.add_pane(&pane_for_mux)
            .expect("reliable-input queue test pane should register");
        let registration = mux
            .capture_pane_registration(&pane_for_mux)
            .expect("reliable-input queue test needs exact pane authority");
        {
            let mut state = inner.reliable_input_queue.state.lock();
            // Keep this unit test entirely off the transport worker while it
            // exercises bounded admission through the production method.
            state.worker_running = true;
        }
        let pane_authority = Arc::new(Mutex::new(None));

        for offset in 0..RELIABLE_INPUT_QUEUE_CAPACITY {
            inner
                .reliable_input_queue
                .enqueue(
                    &inner,
                    registration.clone(),
                    Arc::clone(&pane_authority),
                    ReliableKeyEventV1 {
                        pane_id: 29,
                        pane_registration: None,
                        event: KeyEvent {
                            key: KeyCode::Char('q'),
                            modifiers: KeyModifiers::NONE,
                        },
                        input_serial: InputSerial::from_millis_since_epoch(
                            u64::try_from(offset).unwrap() + 1,
                        ),
                        kind: if offset % 2 == 0 {
                            ReliableKeyEventKindV1::KeyDown
                        } else {
                            ReliableKeyEventKindV1::KeyUp
                        },
                    },
                )
                .expect("every slot through the exact fixed capacity must admit");
        }
        let rejected = inner.reliable_input_queue.enqueue(
            &inner,
            registration,
            Arc::clone(&pane_authority),
            ReliableKeyEventV1 {
                pane_id: 29,
                pane_registration: None,
                event: KeyEvent {
                    key: KeyCode::Char('q'),
                    modifiers: KeyModifiers::NONE,
                },
                input_serial: InputSerial::from_millis_since_epoch(
                    u64::try_from(RELIABLE_INPUT_QUEUE_CAPACITY).unwrap() + 1,
                ),
                kind: ReliableKeyEventKindV1::KeyDown,
            },
        );
        assert!(rejected.is_err(), "capacity plus one must fail closed");

        let first = {
            let state = inner.reliable_input_queue.state.lock();
            assert_eq!(state.pending.len(), RELIABLE_INPUT_QUEUE_CAPACITY);
            assert_eq!(
                state
                    .pending
                    .front()
                    .unwrap()
                    .key_request()
                    .unwrap()
                    .input_serial
                    .get(),
                1
            );
            assert_eq!(
                state
                    .pending
                    .back()
                    .unwrap()
                    .key_request()
                    .unwrap()
                    .input_serial
                    .get(),
                u64::try_from(RELIABLE_INPUT_QUEUE_CAPACITY).unwrap()
            );
            assert_eq!(
                state.pending.front().unwrap().key_request().unwrap().kind,
                ReliableKeyEventKindV1::KeyDown
            );
            assert_eq!(
                state.pending.get(1).unwrap().key_request().unwrap().kind,
                ReliableKeyEventKindV1::KeyUp
            );
            state.pending.front().unwrap().clone()
        };
        let remote_authority = ReliablePaneRegistrationIdentityV1::from_bytes([0x61; 16]);
        assert!(inner.reliable_input_queue.bind_front_pane_authority(
            &first,
            pane_authority_binding(
                TEST_RENDER_CONNECTION_IDENTITY.session_incarnation,
                remote_authority,
            ),
        ));
        assert_eq!(
            cached_pane_registration(&pane_authority),
            Some(remote_authority)
        );
        let mut state = inner.reliable_input_queue.state.lock();
        assert!(
            state.pending.iter().all(|queued| queued
                .key_request()
                .unwrap()
                .pane_registration
                .is_none()),
            "authority binding must stay O(1) instead of rewriting the queued burst"
        );
        state.pending.clear();
        state.pending_bytes = 0;
        state.worker_running = false;
    }

    #[test]
    fn pane_write_admission_bounds_each_chunk_and_charges_in_flight_ownership() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane: Arc<dyn Pane> = test_client_pane(&inner, 143, 129);
        mux.add_pane(&pane)
            .expect("register bounded pane-write pane");
        let registration = mux
            .capture_pane_registration(&pane)
            .expect("capture bounded pane-write registration");
        inner.reliable_input_queue.state.lock().worker_running = true;
        let pane_authority = Arc::new(Mutex::new(None));
        let delivery = ReliablePaneWriteDelivery::new();
        let oversized = vec![0x5a; MAX_RELIABLE_PANE_WRITE_DATA_BYTES * 2];

        let accepted = inner
            .reliable_input_queue
            .enqueue_pane_write(
                &inner,
                registration.clone(),
                129,
                Arc::clone(&pane_authority),
                Arc::clone(&delivery),
                &oversized,
            )
            .expect("one bounded prefix must transfer queue ownership");
        assert_eq!(accepted, MAX_RELIABLE_PANE_WRITE_DATA_BYTES);
        let first = inner.reliable_input_queue.state.lock().pending[0].clone();
        let before_claim = inner.reliable_input_queue.state.lock().pending_bytes;
        inner
            .reliable_input_queue
            .claim_front_pane_write_attempt(
                &first,
                TEST_RENDER_CONNECTION_IDENTITY.session_incarnation,
            )
            .expect("in-flight request claim must retain queue ownership");
        {
            let state = inner.reliable_input_queue.state.lock();
            assert_eq!(state.pending.len(), 1);
            assert_eq!(state.pending_bytes, before_claim);
            assert_eq!(
                state.pending_bytes,
                RELIABLE_PANE_WRITE_ENTRY_OVERHEAD_BYTES + accepted
            );
        }

        while inner
            .reliable_input_queue
            .enqueue_pane_write(
                &inner,
                registration.clone(),
                129,
                Arc::clone(&pane_authority),
                Arc::clone(&delivery),
                &oversized,
            )
            .is_ok()
        {}
        let state = inner.reliable_input_queue.state.lock();
        assert!(state.pending.len() < RELIABLE_INPUT_QUEUE_CAPACITY);
        assert!(state.pending_bytes <= RELIABLE_INPUT_QUEUE_BYTE_CAPACITY);
        assert_eq!(
            state.pending_bytes,
            state
                .pending
                .iter()
                .map(QueuedReliableInput::estimated_bytes)
                .sum::<usize>()
        );
        assert_eq!(delivery.pending_chunks(), state.pending.len());
        drop(state);
        inner.reliable_input_queue.retire("domain_detached");
    }

    #[test]
    fn applied_partial_suffix_stays_ahead_of_later_key_and_write_entries() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane: Arc<dyn Pane> = test_client_pane(&inner, 144, 130);
        mux.add_pane(&pane).expect("register partial-write pane");
        let registration = mux
            .capture_pane_registration(&pane)
            .expect("capture partial-write registration");
        inner.reliable_input_queue.state.lock().worker_running = true;
        let pane_registration = ReliablePaneRegistrationIdentityV1::from_bytes([0x44; 16]);
        let pane_authority = test_pane_authority(pane_registration);
        let first_delivery = ReliablePaneWriteDelivery::new();
        let later_delivery = ReliablePaneWriteDelivery::new();

        inner
            .reliable_input_queue
            .enqueue_pane_write(
                &inner,
                registration.clone(),
                130,
                Arc::clone(&pane_authority),
                Arc::clone(&first_delivery),
                b"abcdef",
            )
            .expect("first pane write queues");
        inner
            .reliable_input_queue
            .enqueue(
                &inner,
                registration.clone(),
                Arc::clone(&pane_authority),
                ReliableKeyEventV1 {
                    pane_id: 130,
                    pane_registration: None,
                    event: KeyEvent {
                        key: KeyCode::Char('k'),
                        modifiers: KeyModifiers::NONE,
                    },
                    input_serial: InputSerial::empty(),
                    kind: ReliableKeyEventKindV1::KeyDown,
                },
            )
            .expect("later key queues behind the pane write");
        inner
            .reliable_input_queue
            .enqueue_pane_write(
                &inner,
                registration,
                130,
                Arc::clone(&pane_authority),
                later_delivery,
                b"later",
            )
            .expect("later pane write queues behind the key");

        let (first, first_serial, reserved_end, key_serial, bytes_before) = {
            let state = inner.reliable_input_queue.state.lock();
            let first = state.pending[0].clone();
            let QueuedReliableInputPayload::PaneWrite {
                request,
                reserved_serial_end,
                ..
            } = &first.payload
            else {
                panic!("FIFO front must be the first pane write");
            };
            (
                first.clone(),
                request.input_serial,
                *reserved_serial_end,
                state.pending[1]
                    .key_request()
                    .expect("later key remains queued behind the pane write")
                    .input_serial,
                state.pending_bytes,
            )
        };
        let first_wire = inner
            .reliable_input_queue
            .claim_front_pane_write_attempt(
                &first,
                TEST_RENDER_CONNECTION_IDENTITY.session_incarnation,
            )
            .expect("first write attempt records its exact server incarnation");
        assert_eq!(first_wire.pane_registration, Some(pane_registration));
        assert!(!inner
            .reliable_input_queue
            .apply_front_pane_write_prefix(&first, 2)
            .expect("two-byte applied prefix is authoritative"));

        let state = inner.reliable_input_queue.state.lock();
        assert_eq!(state.pending.len(), 3);
        let QueuedReliableInputPayload::PaneWrite {
            request: suffix, ..
        } = &state.pending[0].payload
        else {
            panic!("partial suffix must remain the FIFO front");
        };
        assert_eq!(suffix.data, b"cdef");
        assert_eq!(suffix.input_serial.get(), first_serial.get() + 2);
        assert!(suffix.input_serial <= reserved_end);
        assert!(suffix.input_serial < key_serial);
        assert_eq!(
            state.pending[1]
                .key_request()
                .map(|request| request.input_serial),
            Some(key_serial)
        );
        assert!(matches!(
            &state.pending[2].payload,
            QueuedReliableInputPayload::PaneWrite { .. }
        ));
        assert_eq!(state.pending_bytes, bytes_before - 2);
        assert_eq!(first_delivery.pending_chunks(), 1);
        drop(state);
        let suffix_entry = inner.reliable_input_queue.state.lock().pending[0].clone();
        let suffix_after_restart = inner
            .reliable_input_queue
            .claim_front_pane_write_attempt(
                &suffix_entry,
                SERVER_RESTART_RENDER_CONNECTION_IDENTITY.session_incarnation,
            )
            .expect("an acknowledged suffix may safely re-probe a replacement server");
        assert_eq!(suffix_after_restart.data, b"cdef");
        assert_eq!(
            suffix_after_restart.input_serial.get(),
            first_serial.get() + 2
        );
        assert_eq!(suffix_after_restart.pane_registration, None);
        assert_eq!(*pane_authority.lock(), None);
        inner.reliable_input_queue.retire("domain_detached");
    }

    #[test]
    fn pane_write_response_prefix_larger_than_exact_request_quarantines_without_slicing() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane: Arc<dyn Pane> = test_client_pane(&inner, 145, 131);
        mux.add_pane(&pane).expect("register invalid-prefix pane");
        let registration = mux
            .capture_pane_registration(&pane)
            .expect("capture invalid-prefix registration");
        inner.reliable_input_queue.state.lock().worker_running = true;
        let pane_registration = ReliablePaneRegistrationIdentityV1::from_bytes([0x45; 16]);
        let pane_authority = test_pane_authority(pane_registration);
        let delivery = ReliablePaneWriteDelivery::new();
        inner
            .reliable_input_queue
            .enqueue_pane_write(
                &inner,
                registration,
                131,
                pane_authority,
                Arc::clone(&delivery),
                b"abc",
            )
            .expect("exact three-byte request queues");
        let entry = inner.reliable_input_queue.state.lock().pending[0].clone();

        let (attempt, wire) = promise::spawn::block_on(futures::future::join(
            ReliableInputQueue::attempt(&inner.reliable_input_queue, &inner, &entry),
            peer.respond_next_reliable_pane_write(ReliablePaneWriteOutcomeV1::AppliedPrefix {
                bytes: 4,
            }),
        ));
        let wire = wire.expect("test peer receives exact pane-write request");
        assert_eq!(wire.request.data, b"abc");
        assert_eq!(wire.request.pane_registration, Some(pane_registration));
        assert!(matches!(
            attempt,
            ReliableInputAttempt::DropOne("outcome_indeterminate")
        ));
        {
            let state = inner.reliable_input_queue.state.lock();
            let QueuedReliableInputPayload::PaneWrite { request, .. } = &state.pending[0].payload
            else {
                panic!("invalid prefix must leave the exact request quarantinable");
            };
            assert_eq!(request.data, b"abc");
        }
        assert!(inner.reliable_input_queue.fail_front(
            &entry,
            "outcome_indeterminate",
            ReliablePaneWriteFailure::Indeterminate,
        ));
        assert_eq!(delivery.pending_chunks(), 0);
        assert_eq!(
            delivery.sticky_failure(),
            Some(ReliablePaneWriteFailure::Indeterminate)
        );
    }

    #[test]
    fn nonterminal_pane_write_retries_preserve_exact_identity_and_data() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane: Arc<dyn Pane> = test_client_pane(&inner, 146, 132);
        mux.add_pane(&pane).expect("register retry-identity pane");
        let registration = mux
            .capture_pane_registration(&pane)
            .expect("capture retry-identity registration");
        inner.reliable_input_queue.state.lock().worker_running = true;
        let pane_registration = ReliablePaneRegistrationIdentityV1::from_bytes([0x46; 16]);
        let pane_authority = test_pane_authority(pane_registration);
        let delivery = ReliablePaneWriteDelivery::new();
        inner
            .reliable_input_queue
            .enqueue_pane_write(
                &inner,
                registration,
                132,
                pane_authority,
                delivery,
                b"same-request",
            )
            .expect("retry request queues");
        let entry = inner.reliable_input_queue.state.lock().pending[0].clone();

        let (first_attempt, first_wire) = promise::spawn::block_on(futures::future::join(
            ReliableInputQueue::attempt(&inner.reliable_input_queue, &inner, &entry),
            peer.respond_next_reliable_pane_write(ReliablePaneWriteOutcomeV1::Retry(
                ReliablePaneWriteRetryV1::DefinitelyNotApplied { retry_after_ns: 1 },
            )),
        ));
        assert!(matches!(
            first_attempt,
            ReliableInputAttempt::Retry(_, "write_zero")
        ));
        let first_wire = first_wire
            .expect("first retry request reaches peer")
            .request;

        let (second_attempt, second_wire) = promise::spawn::block_on(futures::future::join(
            ReliableInputQueue::attempt(&inner.reliable_input_queue, &inner, &entry),
            peer.respond_next_reliable_pane_write(ReliablePaneWriteOutcomeV1::Retry(
                ReliablePaneWriteRetryV1::Input(ReliableKeyEventRetryV1::DuplicatePending {
                    retry_after_ns: 1,
                }),
            )),
        ));
        assert!(matches!(
            second_attempt,
            ReliableInputAttempt::Retry(_, "duplicate_pending")
        ));
        let second_wire = second_wire
            .expect("duplicate-pending retry reaches peer")
            .request;
        assert_eq!(second_wire, first_wire);
        let state = inner.reliable_input_queue.state.lock();
        let QueuedReliableInputPayload::PaneWrite {
            request,
            effect_may_have_reached,
            ..
        } = &state.pending[0].payload
        else {
            panic!("nonterminal retry must retain the pane-write entry");
        };
        assert_eq!(request.data, b"same-request");
        assert_eq!(request.input_serial, first_wire.input_serial);
        assert!(*effect_may_have_reached);
    }

    #[test]
    fn ambiguous_pane_write_cannot_cross_server_incarnation() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane: Arc<dyn Pane> = test_client_pane(&inner, 147, 133);
        mux.add_pane(&pane)
            .expect("register incarnation-fence pane");
        let registration = mux
            .capture_pane_registration(&pane)
            .expect("capture incarnation-fence registration");
        inner.reliable_input_queue.state.lock().worker_running = true;
        let pane_registration = ReliablePaneRegistrationIdentityV1::from_bytes([0x47; 16]);
        let pane_authority = test_pane_authority(pane_registration);
        inner
            .reliable_input_queue
            .enqueue_pane_write(
                &inner,
                registration,
                133,
                Arc::clone(&pane_authority),
                ReliablePaneWriteDelivery::new(),
                b"incarnation",
            )
            .expect("incarnation-fenced request queues");
        let entry = inner.reliable_input_queue.state.lock().pending[0].clone();
        let original = inner
            .reliable_input_queue
            .claim_front_pane_write_attempt(
                &entry,
                TEST_RENDER_CONNECTION_IDENTITY.session_incarnation,
            )
            .expect("initial session claims the request");
        assert!(inner
            .reliable_input_queue
            .set_front_pane_write_ambiguity(&entry, true));
        let same_server_route = inner
            .reliable_input_queue
            .claim_front_pane_write_attempt(
                &entry,
                ROUTE_FAILOVER_RENDER_CONNECTION_IDENTITY.session_incarnation,
            )
            .expect("route failover within one server incarnation may retry exact identity");
        assert_eq!(same_server_route, original);
        assert!(matches!(
            inner.reliable_input_queue.claim_front_pane_write_attempt(
                &entry,
                SERVER_RESTART_RENDER_CONNECTION_IDENTITY.session_incarnation,
            ),
            Err(ReliablePaneWriteClaimError::ServerRestartAfterAmbiguousAttempt)
        ));

        assert!(inner
            .reliable_input_queue
            .set_front_pane_write_ambiguity(&entry, false));
        let proven_safe = inner
            .reliable_input_queue
            .claim_front_pane_write_attempt(
                &entry,
                SERVER_RESTART_RENDER_CONNECTION_IDENTITY.session_incarnation,
            )
            .expect("proven-not-sent retry may re-probe a restarted server");
        assert_eq!(proven_safe.pane_registration, None);
        assert_eq!(*pane_authority.lock(), None);
        assert_eq!(proven_safe.data, original.data);
        assert_eq!(proven_safe.input_serial, original.input_serial);
    }

    #[test]
    fn legacy_pane_write_returns_before_reply_and_fences_ambiguous_replay() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        peer.replace_ready_generation(&inner.client, LEGACY46_CODEC_VERSION)
            .expect("install the exact codec-46 transport generation");
        let pane = test_client_pane(&inner, 158, 144);
        let pane_for_mux: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&pane_for_mux)
            .expect("register legacy pane-write transport fence pane");
        inner.reliable_input_queue.state.lock().worker_running = true;

        assert_eq!(
            std::io::Write::write(&mut *pane.writer.lock(), b"legacy")
                .expect("legacy write must transfer bounded FIFO ownership without waiting"),
            6
        );
        assert!(
            peer.is_empty(),
            "the caller must return before the main-thread worker constructs PDU9"
        );
        let entry = inner.reliable_input_queue.state.lock().pending[0].clone();
        let (attempt, wire) = promise::spawn::block_on(futures::future::join(
            ReliableInputQueue::attempt(&inner.reliable_input_queue, &inner, &entry),
            peer.respond_next_unit(),
        ));
        assert!(matches!(
            attempt,
            ReliableInputAttempt::Complete("legacy_applied")
        ));
        assert_eq!(
            wire.expect("codec-46 peer receives the exact legacy write"),
            Pdu::WriteToPane(WriteToPane {
                pane_id: 144,
                data: b"legacy".to_vec(),
            })
        );
        assert!(inner
            .reliable_input_queue
            .complete_front(&entry, "legacy_applied"));
        assert_eq!(
            std::io::Write::write(&mut *pane.writer.lock(), b"ambiguous")
                .expect("second codec-46 write transfers FIFO ownership"),
            9
        );
        let entry = inner.reliable_input_queue.state.lock().pending[0].clone();
        let generation = inner
            .client
            .rpc_scope()
            .connection_generation()
            .expect("codec-46 transport has an exact nonzero generation");
        let request = inner
            .reliable_input_queue
            .claim_front_legacy_pane_write_attempt(&entry, generation)
            .expect("one exact legacy transport may claim the write");
        assert_eq!(request.pane_id, 144);
        assert_eq!(request.data, b"ambiguous");
        assert!(inner
            .reliable_input_queue
            .set_front_pane_write_ambiguity(&entry, true));
        assert!(matches!(
            inner
                .reliable_input_queue
                .claim_front_legacy_pane_write_attempt(&entry, generation),
            Err(ReliablePaneWriteClaimError::ReliableEffectMayHaveReached)
        ));
        let successor_generation = NonZeroU64::new(
            generation
                .get()
                .checked_add(1)
                .expect("test transport generation can advance"),
        )
        .expect("advanced test transport generation remains nonzero");
        assert!(matches!(
            inner
                .reliable_input_queue
                .claim_front_legacy_pane_write_attempt(&entry, successor_generation),
            Err(ReliablePaneWriteClaimError::ServerRestartAfterAmbiguousAttempt)
        ));
        inner.reliable_input_queue.retire("test_complete");
    }

    #[test]
    fn fresh_pane_write_reprobes_cached_authority_after_server_restart() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane: Arc<dyn Pane> = test_client_pane(&inner, 152, 138);
        mux.add_pane(&pane)
            .expect("register fresh successor-reprobe pane");
        let registration = mux
            .capture_pane_registration(&pane)
            .expect("capture fresh successor-reprobe registration");
        inner.reliable_input_queue.state.lock().worker_running = true;
        let stale_registration = ReliablePaneRegistrationIdentityV1::from_bytes([0x52; 16]);
        let pane_authority = test_pane_authority(stale_registration);
        let delivery = ReliablePaneWriteDelivery::new();
        inner
            .reliable_input_queue
            .enqueue_pane_write(
                &inner,
                registration,
                138,
                Arc::clone(&pane_authority),
                delivery,
                b"successor",
            )
            .expect("fresh accepted write queues behind a stale session-bound cache");
        let entry = inner.reliable_input_queue.state.lock().pending[0].clone();

        let successor_probe = inner
            .reliable_input_queue
            .claim_front_pane_write_attempt(
                &entry,
                SERVER_RESTART_RENDER_CONNECTION_IDENTITY.session_incarnation,
            )
            .expect("a never-attempted write may safely probe the successor server");
        assert_eq!(successor_probe.pane_registration, None);
        assert_eq!(successor_probe.data, b"successor");
        assert_eq!(cached_pane_registration(&pane_authority), None);

        let successor_registration = ReliablePaneRegistrationIdentityV1::from_bytes([0x53; 16]);
        assert!(inner.reliable_input_queue.bind_front_pane_authority(
            &entry,
            pane_authority_binding(
                SERVER_RESTART_RENDER_CONNECTION_IDENTITY.session_incarnation,
                successor_registration,
            ),
        ));
        let successor_effect_attempt = inner
            .reliable_input_queue
            .claim_front_pane_write_attempt(
                &entry,
                SERVER_RESTART_RENDER_CONNECTION_IDENTITY.session_incarnation,
            )
            .expect("successor-bound retry may carry only the successor registration");
        assert_eq!(
            successor_effect_attempt.pane_registration,
            Some(successor_registration)
        );
        assert_ne!(
            successor_effect_attempt.pane_registration,
            Some(stale_registration)
        );
        inner.reliable_input_queue.retire("test_complete");
    }

    #[test]
    fn pane_writer_flush_is_nonblocking_on_mux_thread_and_waits_without_queue_lock_off_thread() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane = test_client_pane(&inner, 148, 134);
        let pane_for_mux: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&pane_for_mux)
            .expect("register flush-test pane");
        inner.reliable_input_queue.state.lock().worker_running = true;

        assert_eq!(
            std::io::Write::write(&mut *pane.writer.lock(), b"pending")
                .expect("pending bytes transfer bounded ownership"),
            7
        );
        for _ in 0..2 {
            let error = std::io::Write::flush(&mut *pane.writer.lock())
                .expect_err("mux-main-thread flush must never block its own scheduler");
            assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        }
        let entry = inner.reliable_input_queue.state.lock().pending[0].clone();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let pane_for_flush = Arc::clone(&pane);
        let flush_thread = std::thread::spawn(move || {
            result_tx
                .send(std::io::Write::flush(&mut *pane_for_flush.writer.lock()))
                .expect("flush result receiver stays live");
        });
        assert!(matches!(
            result_rx.recv_timeout(Duration::from_millis(20)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        assert!(
            inner.reliable_input_queue.state.try_lock().is_some(),
            "off-thread flush must wait without retaining the reliable-input queue mutex"
        );
        assert!(inner
            .reliable_input_queue
            .complete_front(&entry, "test_applied"));
        result_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("settled flush must wake")
            .expect("successful settlement must flush cleanly");
        flush_thread.join().expect("flush waiter exits");

        assert_eq!(
            std::io::Write::write(&mut *pane.writer.lock(), b"quarantine")
                .expect("second bounded write queues"),
            10
        );
        let failed = inner.reliable_input_queue.state.lock().pending[0].clone();
        assert!(inner.reliable_input_queue.fail_front(
            &failed,
            "outcome_indeterminate",
            ReliablePaneWriteFailure::Indeterminate,
        ));
        for _ in 0..2 {
            let error = std::io::Write::flush(&mut *pane.writer.lock())
                .expect_err("terminal delivery failure must remain sticky");
            assert_eq!(error.kind(), std::io::ErrorKind::Other);
        }
        let error = std::io::Write::write(&mut *pane.writer.lock(), b"must-not-queue")
            .expect_err("sticky quarantine must reject subsequent writer ownership");
        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert!(inner.reliable_input_queue.state.lock().pending.is_empty());
    }

    #[test]
    fn pane_write_delivery_terminal_state_blocks_clean_flush_and_readmission_atomically() {
        let delivery = ReliablePaneWriteDelivery::new();
        delivery
            .try_accept_chunk()
            .expect("clean delivery accepts its first bounded chunk");
        delivery.finish_chunk(Some(ReliablePaneWriteFailure::Indeterminate));

        assert_eq!(
            delivery.flush_pending(),
            Err(ReliablePaneWriteFailure::Indeterminate),
            "terminal settlement must never be projected as a clean zero-pending flush"
        );
        assert_eq!(
            delivery.try_accept_chunk(),
            Err(ReliablePaneWriteFailure::Indeterminate),
            "sticky quarantine must linearize against concurrent new admission"
        );
        assert_eq!(delivery.pending_chunks(), 0);
    }

    #[test]
    fn terminal_pane_write_failure_retires_later_owned_chunks_but_preserves_keys() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane: Arc<dyn Pane> = test_client_pane(&inner, 150, 136);
        mux.add_pane(&pane).expect("register terminal-stream pane");
        let registration = mux
            .capture_pane_registration(&pane)
            .expect("capture terminal-stream pane registration");
        inner.reliable_input_queue.state.lock().worker_running = true;
        let pane_authority =
            test_pane_authority(ReliablePaneRegistrationIdentityV1::from_bytes([0x50; 16]));
        let delivery = ReliablePaneWriteDelivery::new();

        inner
            .reliable_input_queue
            .enqueue_pane_write(
                &inner,
                registration.clone(),
                136,
                Arc::clone(&pane_authority),
                Arc::clone(&delivery),
                b"first",
            )
            .expect("first writer chunk queues");
        inner
            .reliable_input_queue
            .enqueue(
                &inner,
                registration.clone(),
                Arc::clone(&pane_authority),
                ReliableKeyEventV1 {
                    pane_id: 136,
                    pane_registration: None,
                    event: KeyEvent {
                        key: KeyCode::Char('u'),
                        modifiers: KeyModifiers::NONE,
                    },
                    input_serial: InputSerial::empty(),
                    kind: ReliableKeyEventKindV1::KeyUp,
                },
            )
            .expect("key-up queues between writer chunks");
        inner
            .reliable_input_queue
            .enqueue_pane_write(
                &inner,
                registration,
                136,
                pane_authority,
                Arc::clone(&delivery),
                b"must-not-follow",
            )
            .expect("later writer chunk transfers ownership before terminal settlement");
        assert_eq!(delivery.pending_chunks(), 2);
        let failed = inner.reliable_input_queue.state.lock().pending[0].clone();

        assert!(inner.reliable_input_queue.fail_pane_write_stream(
            &failed,
            "outcome_indeterminate",
            ReliablePaneWriteFailure::Indeterminate,
        ));
        let state = inner.reliable_input_queue.state.lock();
        assert_eq!(state.pending.len(), 1);
        assert!(state.pending[0].key_request().is_some());
        assert_eq!(state.pending_bytes, RELIABLE_KEY_INPUT_ESTIMATED_BYTES);
        drop(state);
        assert_eq!(delivery.pending_chunks(), 0);
        assert_eq!(
            delivery.sticky_failure(),
            Some(ReliablePaneWriteFailure::Indeterminate)
        );
        assert!(inner.reliable_input_queue.state.lock().worker_running);

        // The settled chunk is no longer the FIFO front. A worker that stops
        // on that stale front must release `worker_running`, or no later
        // enqueue would start a worker and input would pile up unsent.
        assert!(!inner.reliable_input_queue.fail_pane_write_stream(
            &failed,
            "outcome_indeterminate",
            ReliablePaneWriteFailure::Indeterminate,
        ));
        let state = inner.reliable_input_queue.state.lock();
        assert!(!state.worker_running);
        assert_eq!(state.pending.len(), 1, "the queued key-up is kept");
        drop(state);
        assert_eq!(inner.reliable_input_queue.retire("test_complete"), 1);
    }

    #[test]
    fn pane_write_codec_upgrade_race_uses_one_exact_generation_authority() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        let pane: Arc<dyn Pane> = test_client_pane(&inner, 151, 137);
        mux.add_pane(&pane)
            .expect("register pane-write codec-upgrade race pane");
        let registration = mux
            .capture_pane_registration(&pane)
            .expect("capture pane-write codec-upgrade race registration");
        inner.reliable_input_queue.state.lock().worker_running = true;
        let pane_authority =
            test_pane_authority(ReliablePaneRegistrationIdentityV1::from_bytes([0x51; 16]));
        let delivery = ReliablePaneWriteDelivery::new();

        peer.activate_reconnect_generation(&inner.client)
            .expect("install an unready generation for bounded queue admission");
        inner
            .reliable_input_queue
            .enqueue_pane_write(
                &inner,
                registration,
                137,
                pane_authority,
                Arc::clone(&delivery),
                b"upgrade",
            )
            .expect("an unready transport may retain bounded pane bytes");
        // A Legacy46 mux (no reliable pane writes) replaced by a current one,
        // as when a fleet host's legacy mux is retired for a current mux.
        peer.replace_ready_generation(&inner.client, LEGACY46_CODEC_VERSION)
            .expect("install the exact Legacy46 generation at the audit cut");
        let entry = inner.reliable_input_queue.state.lock().pending[0].clone();
        inner
            .reliable_input_queue
            .arm_after_pane_write_scope_capture_generation_barrier(
                peer.clone(),
                CODEC_VERSION_MIN_SUPPORTED,
            );

        let raced = promise::spawn::block_on(ReliableInputQueue::attempt(
            &inner.reliable_input_queue,
            &inner,
            &entry,
        ));
        assert!(matches!(
            raced,
            ReliableInputAttempt::Retry(delay, "transport_not_ready")
                if delay == RELIABLE_INPUT_TRANSPORT_RETRY_DELAY
        ));
        assert_eq!(
            inner.client.agreed_codec_version(),
            Some(CODEC_VERSION_MIN_SUPPORTED),
            "the successor current generation must remain authoritative"
        );
        assert!(
            peer.is_empty(),
            "the retired Legacy46 scope must not enqueue PDU100 on its successor"
        );
        assert_eq!(delivery.pending_chunks(), 1);
        assert_eq!(delivery.sticky_failure(), None);

        let (settled, wire) = promise::spawn::block_on(futures::future::join(
            ReliableInputQueue::attempt(&inner.reliable_input_queue, &inner, &entry),
            peer.respond_next_reliable_pane_write(ReliablePaneWriteOutcomeV1::AppliedPrefix {
                bytes: 7,
            }),
        ));
        assert!(matches!(
            settled,
            ReliableInputAttempt::Complete("applied_prefix")
        ));
        let wire = wire.expect("the exact successor generation receives the retained bytes");
        assert_eq!(wire.request.data, b"upgrade");
        assert_eq!(wire.request.pane_id, 137);
        assert!(inner
            .reliable_input_queue
            .complete_front(&entry, "applied_prefix"));
        assert_eq!(delivery.pending_chunks(), 0);
        assert_eq!(delivery.sticky_failure(), None);
    }

    #[test]
    fn accepted_pane_write_survives_temporary_pre_v64_generation() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        peer.replace_ready_generation(&inner.client, CODEC_VERSION_MIN_SUPPORTED)
            .expect("install the oldest current admission generation");
        let pane: Arc<dyn Pane> = test_client_pane(&inner, 157, 143);
        mux.add_pane(&pane)
            .expect("register temporary codec-downgrade pane");
        let registration = mux
            .capture_pane_registration(&pane)
            .expect("capture temporary codec-downgrade registration");
        inner.reliable_input_queue.state.lock().worker_running = true;
        let pane_authority =
            test_pane_authority(ReliablePaneRegistrationIdentityV1::from_bytes([0x55; 16]));
        let delivery = ReliablePaneWriteDelivery::new();
        inner
            .reliable_input_queue
            .enqueue_pane_write(
                &inner,
                registration,
                143,
                pane_authority,
                Arc::clone(&delivery),
                b"retained",
            )
            .expect("v64 admission transfers exact byte ownership");
        let entry = inner.reliable_input_queue.state.lock().pending[0].clone();
        inner
            .reliable_input_queue
            .arm_after_pane_write_scope_capture_generation_barrier(
                peer.clone(),
                LEGACY46_CODEC_VERSION,
            );

        let retired_scope = promise::spawn::block_on(ReliableInputQueue::attempt(
            &inner.reliable_input_queue,
            &inner,
            &entry,
        ));
        assert!(matches!(
            retired_scope,
            ReliableInputAttempt::Retry(delay, "transport_not_ready")
                if delay == RELIABLE_INPUT_TRANSPORT_RETRY_DELAY
        ));
        // A Legacy46 peer (a codec-46 fleet mux) has no reliable-write dialect:
        // the retained bytes go out once as a legacy PDU9 WriteToPane instead
        // of being held back forever (release-wave B-M5).
        let (pre_v64, wire) = promise::spawn::block_on(futures::future::join(
            ReliableInputQueue::attempt(&inner.reliable_input_queue, &inner, &entry),
            peer.respond_next_unit(),
        ));
        assert!(matches!(
            pre_v64,
            ReliableInputAttempt::Complete("legacy_applied")
        ));
        let Pdu::WriteToPane(write) = wire.expect("the pre-v64 peer receives one legacy write")
        else {
            panic!("expected a legacy WriteToPane");
        };
        assert_eq!(write.data, b"retained");
        assert_eq!(write.pane_id, 143);
        assert!(inner
            .reliable_input_queue
            .complete_front(&entry, "legacy_applied"));
        assert_eq!(delivery.pending_chunks(), 0);
        assert_eq!(delivery.sticky_failure(), None);
    }

    #[test]
    fn pane_writer_on_a_pre_v64_peer_accepts_input_for_legacy_delivery() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let (inner, peer) = test_client_inner_with_rpc_peer(17);
        peer.replace_ready_generation(&inner.client, LEGACY46_CODEC_VERSION)
            .expect("install an explicit Legacy46 test peer");
        let pane = test_client_pane(&inner, 149, 135);
        let pane_for_mux: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&pane_for_mux)
            .expect("register old-codec pane");
        inner.reliable_input_queue.state.lock().worker_running = true;

        // Release-wave B-M5: a GUI on a Legacy46 (codec 46) mux must still
        // accept typed input; it is queued for at-most-once legacy delivery.
        let accepted = b"typed-on-legacy46";
        assert_eq!(
            std::io::Write::write(&mut *pane.writer.lock(), accepted)
                .expect("a Legacy46 peer accepts writer-path input"),
            accepted.len()
        );
        assert_eq!(inner.reliable_input_queue.state.lock().pending.len(), 1);
        assert_eq!(pane.writer.lock().delivery.sticky_failure(), None);
        inner.reliable_input_queue.retire("test_complete");
    }

    #[test]
    fn user_input_on_the_mux_thread_is_queued_without_waiting_for_delivery() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane = test_client_pane(&inner, 160, 146);
        let pane_for_mux: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&pane_for_mux)
            .expect("register user-input pane");
        inner.reliable_input_queue.state.lock().worker_running = true;

        // The FIFO now owns the bytes and runs on this thread, so they are
        // still pending; that is not a failure to send them.
        pane_for_mux
            .send_user_input(b"composed")
            .expect("queued user input is sent");
        assert_eq!(inner.reliable_input_queue.state.lock().pending.len(), 1);
        assert_eq!(pane.writer.lock().delivery.pending_chunks(), 1);
        assert_eq!(pane.writer.lock().delivery.sticky_failure(), None);
        inner.reliable_input_queue.retire("test_complete");
    }

    #[test]
    fn reliable_input_scheduler_rejection_precedes_queue_mutation() {
        let scope = MuxTestScope::enter();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane = test_client_pane(&inner, 44, 30);
        let pane_for_mux: Arc<dyn Pane> = pane;
        mux.add_pane(&pane_for_mux)
            .expect("reliable-input rejection test pane should register");
        let registration = mux
            .capture_pane_registration(&pane_for_mux)
            .expect("reliable-input rejection test needs exact pane authority");

        let error = inner
            .reliable_input_queue
            .enqueue(
                &inner,
                registration,
                Arc::new(Mutex::new(None)),
                ReliableKeyEventV1 {
                    pane_id: 30,
                    pane_registration: None,
                    event: KeyEvent {
                        key: KeyCode::Char('r'),
                        modifiers: KeyModifiers::NONE,
                    },
                    input_serial: InputSerial::from_millis_since_epoch(1),
                    kind: ReliableKeyEventKindV1::KeyDown,
                },
            )
            .expect_err("the test harness has no bounded main-thread generation");
        assert!(error.to_string().contains("before queue mutation"));
        let state = inner.reliable_input_queue.state.lock();
        assert!(state.pending.is_empty());
        assert!(!state.worker_running);
    }

    #[test]
    fn reliable_input_domain_detach_atomically_retires_and_closes_admission() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane: Arc<dyn Pane> = test_client_pane(&inner, 45, 31);
        mux.add_pane(&pane).expect("register detach test pane");
        let registration = mux
            .capture_pane_registration(&pane)
            .expect("capture detach test pane registration");
        {
            let mut state = inner.reliable_input_queue.state.lock();
            state.worker_running = true;
        }
        let pane_authority = Arc::new(Mutex::new(None));
        let request = ReliableKeyEventV1 {
            pane_id: 31,
            pane_registration: None,
            event: KeyEvent {
                key: KeyCode::Char('d'),
                modifiers: KeyModifiers::NONE,
            },
            input_serial: InputSerial::from_millis_since_epoch(1),
            kind: ReliableKeyEventKindV1::KeyDown,
        };
        inner
            .reliable_input_queue
            .enqueue(
                &inner,
                registration.clone(),
                Arc::clone(&pane_authority),
                request.clone(),
            )
            .expect("pre-detach input should be retained");

        inner.mark_detached();
        assert!(inner.is_detached());
        {
            let state = inner.reliable_input_queue.state.lock();
            assert!(state.domain_detached);
            assert!(state.pending.is_empty());
            assert!(!state.worker_running);
        }
        assert!(
            inner
                .reliable_input_queue
                .enqueue(&inner, registration, pane_authority, request)
                .is_err(),
            "detached-domain admission must remain closed after retirement"
        );
    }

    #[test]
    fn reliable_input_pane_authority_retirement_is_exact_registration_scoped() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let first_pane: Arc<dyn Pane> = test_client_pane(&inner, 43, 29);
        let second_pane: Arc<dyn Pane> = test_client_pane(&inner, 44, 30);
        mux.add_pane(&first_pane)
            .expect("register first client pane");
        mux.add_pane(&second_pane)
            .expect("register second client pane");
        let first_registration = mux
            .capture_pane_registration(&first_pane)
            .expect("capture first exact client pane registration");
        let second_registration = mux
            .capture_pane_registration(&second_pane)
            .expect("capture second exact client pane registration");
        let first_authority = ReliablePaneRegistrationIdentityV1::from_bytes([0x61; 16]);
        let second_authority = ReliablePaneRegistrationIdentityV1::from_bytes([0x62; 16]);
        let first_authority_cache = test_pane_authority(first_authority);
        let second_authority_cache = test_pane_authority(second_authority);
        let request = |pane_id, pane_registration, input_serial| ReliableKeyEventV1 {
            pane_id,
            pane_registration: Some(pane_registration),
            event: KeyEvent {
                key: KeyCode::Char('q'),
                modifiers: KeyModifiers::NONE,
            },
            input_serial: InputSerial::from_millis_since_epoch(input_serial),
            kind: ReliableKeyEventKindV1::KeyDown,
        };
        let first = QueuedReliableInput {
            registration: first_registration,
            pane_authority: Arc::clone(&first_authority_cache),
            payload: QueuedReliableInputPayload::Key {
                request: request(29, first_authority, 1),
                trace_context: None,
                initial_rpc_scope: None,
                attempted_authority: None,
                effect_may_have_reached: false,
            },
        };
        let second = QueuedReliableInput {
            registration: second_registration,
            pane_authority: Arc::clone(&second_authority_cache),
            payload: QueuedReliableInputPayload::Key {
                request: request(30, second_authority, 2),
                trace_context: None,
                initial_rpc_scope: None,
                attempted_authority: None,
                effect_may_have_reached: false,
            },
        };
        {
            let mut state = inner.reliable_input_queue.state.lock();
            state.pending_bytes = first
                .estimated_bytes()
                .saturating_add(second.estimated_bytes());
            state.pending.push_back(first.clone());
            state.pending.push_back(second.clone());
            state.worker_running = true;
        }

        assert!(inner
            .reliable_input_queue
            .retire_front_pane_authority(&first, "pane_registration_mismatch"));
        assert_eq!(*first_authority_cache.lock(), None);
        assert_eq!(
            cached_pane_registration(&second_authority_cache),
            Some(second_authority)
        );
        let state = inner.reliable_input_queue.state.lock();
        assert_eq!(state.pending.len(), 1);
        assert!(
            state.pending[0]
                .registration
                .same_registration(&second.registration),
            "retiring one pane generation must preserve another pane's FIFO work"
        );
        assert_eq!(state.pending[0].key_request(), second.key_request());
    }

    fn test_render_application_update(
        connection_generation: u64,
        pane_id: PaneId,
        scheduler_sequence: u64,
        attempt: u64,
        kind: RenderApplicationKind,
        base_state: Option<RenderStateIdentity>,
        state_sequence: u64,
    ) -> RenderApplicationUpdate {
        const RENDER_GENERATION: u64 = 101;
        let surface_sequence =
            usize::try_from(state_sequence).expect("test state sequence should fit SequenceNo");
        let bonus_lines = if kind == RenderApplicationKind::Snapshot {
            (0isize..24)
                .map(|row| {
                    let line = if row == 0 {
                        Line::from_text("ready", &CellAttributes::default(), surface_sequence, None)
                    } else {
                        Line::with_width(80, surface_sequence)
                    };
                    (row, line)
                })
                .collect()
        } else {
            vec![(
                0,
                Line::from_text("ready", &CellAttributes::default(), surface_sequence, None),
            )]
        };
        RenderApplicationUpdate {
            identity: RenderApplicationIdentity {
                protocol_version: RENDER_APPLICATION_PROTOCOL_VERSION,
                token: RenderApplicationToken {
                    connection_generation,
                    coordinator_instance: 103,
                    scheduler_sequence,
                    attempt,
                    ledger_instance: 107,
                    render_generation: RENDER_GENERATION,
                    ledger_obligation: scheduler_sequence,
                },
                pane_id,
                base_state,
                resulting_state: RenderStateIdentity {
                    render_generation: RENDER_GENERATION,
                    state_sequence,
                },
                kind,
            },
            retry_budget: RenderApplicationRetryBudget {
                attempt_ordinal: u16::try_from(attempt)
                    .expect("test attempt should fit the retry ordinal"),
                max_attempts: 3,
                remaining_millis: 250,
            },
            surface: GetPaneRenderChangesResponse {
                pane_id,
                mouse_grabbed: true,
                alt_screen_active: true,
                cursor_position: StableCursorPosition::default(),
                dimensions: RenderableDimensions {
                    cols: 80,
                    viewport_rows: 24,
                    scrollback_rows: 24,
                    physical_top: 0,
                    scrollback_top: 0,
                    dpi: 96,
                    pixel_width: 800,
                    pixel_height: 480,
                    reverse_video: false,
                },
                tiered_scrollback_status: None,
                dirty_lines: std::iter::once(0..1).collect(),
                title: "render-application".to_string(),
                working_dir: None,
                bonus_lines: SerializedLines::from(bonus_lines),
                input_serial: None,
                seqno: surface_sequence,
            },
            semantic_zones: if kind == RenderApplicationKind::Snapshot {
                RenderComponentUpdate::Replace(GetSemanticZonesResponse {
                    pane_id,
                    zones: Vec::new(),
                    zone_texts: Vec::new(),
                    last_exit_code: None,
                })
            } else {
                RenderComponentUpdate::Unchanged
            },
            palette: if kind == RenderApplicationKind::Snapshot {
                RenderComponentUpdate::Replace(SetPalette {
                    pane_id,
                    palette: Arc::new(ColorPalette::default()),
                })
            } else {
                RenderComponentUpdate::Unchanged
            },
            alerts: Vec::new(),
            connection_identity: TEST_RENDER_CONNECTION_IDENTITY,
        }
    }

    fn settlement(disposition: ClientRenderApplicationDisposition) -> RenderApplicationResult {
        match disposition {
            ClientRenderApplicationDisposition::Settlement(result) => result,
            ClientRenderApplicationDisposition::DuplicateInProgress => {
                panic!("test expected a terminal render-application settlement")
            }
            ClientRenderApplicationDisposition::ProtocolViolation(error) => {
                panic!(
                    "test expected a settlement, got protocol violation: {}",
                    error
                )
            }
        }
    }

    struct NoopClipboard;

    impl Clipboard for NoopClipboard {
        fn set_contents(
            &self,
            _selection: wezterm_term::ClipboardSelection,
            _data: Option<String>,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct ReentrantClipboard {
        pane: std::sync::Weak<ClientPane>,
        callback_ran: Arc<AtomicBool>,
    }

    impl Clipboard for ReentrantClipboard {
        fn set_contents(
            &self,
            _selection: wezterm_term::ClipboardSelection,
            _data: Option<String>,
        ) -> anyhow::Result<()> {
            let pane = self
                .pane
                .upgrade()
                .ok_or_else(|| anyhow::anyhow!("test client pane was dropped"))?;
            let clipboard_guard = pane.clipboard.try_lock().ok_or_else(|| {
                anyhow::anyhow!("clipboard callback ran while the ClientPane mutex was held")
            })?;
            drop(clipboard_guard);

            let replacement: Arc<dyn Clipboard> = Arc::new(NoopClipboard);
            pane.set_clipboard(&replacement);
            self.callback_ran.store(true, Ordering::Release);
            Ok(())
        }
    }

    #[test]
    fn historical_remote_delivery_waits_off_reader_in_event_and_commit_order() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let executor = promise::spawn::SimpleExecutor::try_with_limits(
            promise::spawn::MainThreadAdmissionLimits::new(64, 1024 * 1024, 0, 0).unwrap(),
        )
        .unwrap();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let names = Arc::new(StdMutex::new(Vec::<String>::new()));
        let held = Arc::new(StdMutex::new(None::<mux::HistoricalAlertCompletion>));
        let callback_names = Arc::clone(&names);
        let callback_held = Arc::clone(&held);
        let _subscriber = mux
            .subscribe_historical_alerts(
                |_| true,
                |_| Some((0, 0)),
                move |_| {
                    let names = Arc::clone(&callback_names);
                    let held = Arc::clone(&callback_held);
                    Ok(Box::new(move |_, alert, completion| {
                        let Alert::SetUserVar { name, .. } = alert else {
                            panic!("expected historical user variable")
                        };
                        names.lock().unwrap().push(name);
                        assert!(held.lock().unwrap().replace(completion).is_none());
                    }))
                },
            )
            .unwrap();
        let inner = test_client_inner(17);
        let pane = test_client_pane(&inner, 40, 29);
        let dynamic: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&dynamic).unwrap();
        let registration = mux.capture_pane_registration(&dynamic).unwrap();
        let rpc = inner.client.rpc_scope();
        let mut update = test_render_application_update(
            rpc.connection_generation().unwrap().get(),
            pane.remote_pane_id,
            109,
            1,
            RenderApplicationKind::Snapshot,
            None,
            1,
        );
        let alert = |name: &str| NotifyAlert {
            pane_id: pane.remote_pane_id,
            alert: Alert::SetUserVar {
                name: name.into(),
                value: "value".into(),
            },
        };
        update.alerts = vec![alert("first"), alert("second")];
        let result = promise::spawn::block_on(pane.apply_render_application(
            &registration,
            &rpc,
            update.clone(),
        ));
        settlement(result).validate_for(&update).unwrap();
        let pump = |count: usize| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while names.lock().unwrap().len() < count {
                while executor.try_tick().unwrap() {}
                assert!(
                    std::time::Instant::now() < deadline,
                    "historical remote delivery stalled"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        pump(1);
        // The first consumer is still pending, but a real subsequent reader
        // application on the same RPC scope must commit and return now.
        promise::spawn::block_on(pane.process_unilateral(
            &registration,
            &rpc,
            Pdu::NotifyAlert(alert("legacy")),
        ))
        .unwrap();
        assert_eq!(
            pane.user_vars.lock().get("legacy").map(String::as_str),
            Some("value")
        );
        while executor.try_tick().unwrap() {}
        assert_eq!(&*names.lock().unwrap(), &["first"]);
        // Model a metadata request made by the still-running first Lua
        // callback. State publication must complete independently of that
        // callback's historical receipt, including the later legacy event.
        let mut snapshot = pane.capture_user_vars_snapshot(1024, 1024 * 1024).unwrap();
        {
            let mut ready = Box::pin(snapshot.wait_ready());
            // State publication passes through a background admission task
            // before reaching this executor. Draining it once cannot prove
            // that the background task has been scheduled. Keep the first
            // historical callback held throughout the bounded readiness wait.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                while executor.try_tick().unwrap() {}
                let progress = promise::spawn::block_on(std::future::poll_fn(|context| {
                    Poll::Ready(ready.as_mut().poll(context))
                }));
                if matches!(progress, Poll::Ready(())) {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "metadata snapshot must not await Lua historical completion"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        assert!(held.lock().unwrap().is_some());
        assert_eq!(&*names.lock().unwrap(), &["first"]);
        assert_eq!(
            snapshot.take_user_vars().get("legacy").map(String::as_str),
            Some("value")
        );
        drop(snapshot);
        drop(held.lock().unwrap().take());
        pump(2);
        assert_eq!(&*names.lock().unwrap(), &["first", "second"]);
        drop(held.lock().unwrap().take());
        pump(3);
        assert_eq!(&*names.lock().unwrap(), &["first", "second", "legacy"]);
        drop(held.lock().unwrap().take());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while executor.admission_snapshot().active_tasks != 0 {
            while executor.try_tick().unwrap() {}
            assert!(
                std::time::Instant::now() < deadline,
                "historical credits did not return"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn historical_subscriber_refusal_precedes_both_remote_mutations() {
        use std::sync::atomic::AtomicUsize;
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let admitted = Arc::new(AtomicUsize::new(0));
        let returned = Arc::new(AtomicUsize::new(0));
        struct ReturnCredit(Arc<AtomicUsize>);
        impl Drop for ReturnCredit {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let count = Arc::clone(&admitted);
        let returns = Arc::clone(&returned);
        let _first = mux
            .subscribe_historical_alerts(
                |_| true,
                |_| Some((1, 4096)),
                move |_| {
                    let permit = match promise::spawn::try_reserve_main_thread(
                        promise::spawn::MainThreadServiceClass::Render,
                        4096,
                    ) {
                        promise::spawn::MainThreadReservationOutcome::Reserved(permit) => permit,
                        _ => return Err(mux::pane::PaneActionAdmissionRefusal::Capacity),
                    };
                    count.fetch_add(1, Ordering::SeqCst);
                    let credit = ReturnCredit(Arc::clone(&returns));
                    Ok(Box::new(move |_, _, completion| {
                        drop((permit, credit, completion));
                    }))
                },
            )
            .unwrap();
        let _second = mux
            .subscribe_historical_alerts(
                |_| true,
                |_| Some((1, 4096)),
                |_| Err(mux::pane::PaneActionAdmissionRefusal::Capacity),
            )
            .unwrap();
        let inner = test_client_inner(17);
        let pane = test_client_pane(&inner, 40, 29);
        let dynamic: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&dynamic).unwrap();
        let registration = mux.capture_pane_registration(&dynamic).unwrap();
        let rpc = inner.client.rpc_scope();
        let generation = rpc.connection_generation().unwrap().get();
        let mut update = test_render_application_update(
            generation,
            pane.remote_pane_id,
            109,
            1,
            RenderApplicationKind::Snapshot,
            None,
            1,
        );
        let alert = Alert::SetUserVar {
            name: "funded-test".into(),
            value: "must-not-commit".into(),
        };
        update.alerts = vec![NotifyAlert {
            pane_id: pane.remote_pane_id,
            alert: alert.clone(),
        }];
        let before_sequence = pane.get_current_seqno();
        let before_title = pane.get_title();
        let _settlement =
            promise::spawn::block_on(pane.apply_render_application(&registration, &rpc, update));
        assert_eq!(pane.get_current_seqno(), before_sequence);
        assert_eq!(pane.get_title(), before_title);
        assert!(!pane.user_vars.lock().contains_key("funded-test"));
        assert_eq!(admitted.load(Ordering::SeqCst), 1);
        assert_eq!(returned.load(Ordering::SeqCst), 1);
        // Temporary render refusal leaves the reader generation usable. The
        // legacy protocol has no NACK, so it must fail this exact generation
        // explicitly instead of committing then losing the historical event.
        assert!(rpc.connection_generation().is_some());
        let result = promise::spawn::block_on(pane.process_unilateral(
            &registration,
            &rpc,
            Pdu::NotifyAlert(NotifyAlert {
                pane_id: pane.remote_pane_id,
                alert,
            }),
        ));
        assert!(result.is_err());
        assert!(!pane.user_vars.lock().contains_key("funded-test"));
        assert_eq!(admitted.load(Ordering::SeqCst), 2);
        assert_eq!(returned.load(Ordering::SeqCst), 2);
        assert!(rpc
            .commit_sync(RpcConsumerKind::PaneUnilateral, || ())
            .is_err());
    }

    #[test]
    fn render_application_acks_only_after_atomic_apply_and_deduplicates_retry() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let observed = Arc::new(StdMutex::new(Vec::new()));
        let observed_for_subscriber = Arc::clone(&observed);
        mux.subscribe(move |notification| {
            if let MuxNotification::Alert { pane_id: 40, alert } = notification {
                observed_for_subscriber.lock().unwrap().push(alert);
            }
            true
        })
        .expect("render-application subscription should allocate an identifier");

        let inner = test_client_inner(17);
        let pane = test_client_pane(&inner, 40, 29);
        let pane_for_mux: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&pane_for_mux)
            .expect("render-application test pane should register");
        let registration = mux
            .capture_pane_registration(&pane_for_mux)
            .expect("render-application test pane should retain exact registration");
        let rpc = inner.client.rpc_scope();
        let connection_generation = rpc
            .connection_generation()
            .expect("test RPC scope should carry an exact generation")
            .get();

        let mut update = test_render_application_update(
            connection_generation,
            pane.remote_pane_id,
            109,
            1,
            RenderApplicationKind::Snapshot,
            None,
            1,
        );
        let semantic_zone = SemanticZone {
            start_y: 0,
            start_x: 0,
            end_y: 0,
            end_x: 5,
            semantic_type: SemanticType::Prompt,
        };
        update.semantic_zones = RenderComponentUpdate::Replace(GetSemanticZonesResponse {
            pane_id: pane.remote_pane_id,
            zones: vec![semantic_zone],
            zone_texts: vec!["ready".to_string()],
            last_exit_code: Some(0),
        });
        let application_palette = ColorPalette::default();
        update.palette = RenderComponentUpdate::Replace(SetPalette {
            pane_id: pane.remote_pane_id,
            palette: Arc::new(application_palette.clone()),
        });
        update.alerts = vec![
            NotifyAlert {
                pane_id: pane.remote_pane_id,
                alert: Alert::OutputSinceFocusLost,
            },
            NotifyAlert {
                pane_id: pane.remote_pane_id,
                alert: Alert::Progress(Progress::Percentage(64)),
            },
        ];
        update
            .validate()
            .expect("complete snapshot fixture should satisfy the wire contract");

        let result = promise::spawn::block_on(pane.apply_render_application(
            &registration,
            &rpc,
            update.clone(),
        ));
        settlement(result)
            .validate_for(&update)
            .expect("ACK must bind the fully applied update");

        assert_eq!(pane.get_current_seqno(), 1);
        assert_eq!(pane.get_title(), "render-application");
        assert!(pane.is_mouse_grabbed());
        assert!(pane.is_alt_screen_active());
        assert!(pane.has_unseen_output());
        assert_eq!(pane.get_progress(), Progress::Percentage(64));
        assert_eq!(pane.get_semantic_zones().unwrap(), vec![semantic_zone]);
        assert_eq!(
            pane.get_text_from_semantic_zone(semantic_zone).unwrap(),
            "ready"
        );
        assert_eq!(pane.get_semantic_exit_code().unwrap(), Some(0));
        assert_eq!(*pane.palette.lock(), application_palette);
        let (_, lines) = pane.get_lines(0..1);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].as_str(), "ready");
        assert_eq!(
            *observed.lock().unwrap(),
            vec![
                Alert::PaletteChanged,
                Alert::OutputSinceFocusLost,
                Alert::Progress(Progress::Percentage(64)),
            ],
            "each atomic component must become observable exactly once before ACK"
        );

        let mut retry = update.clone();
        retry.identity.token.attempt = 2;
        retry.retry_budget.attempt_ordinal = 2;
        let retry_result = promise::spawn::block_on(pane.apply_render_application(
            &registration,
            &rpc,
            retry.clone(),
        ));
        settlement(retry_result)
            .validate_for(&retry)
            .expect("idempotent retry ACK must bind the retry attempt identity");
        assert_eq!(
            *observed.lock().unwrap(),
            vec![
                Alert::PaletteChanged,
                Alert::OutputSinceFocusLost,
                Alert::Progress(Progress::Percentage(64)),
            ],
            "an already-applied logical update must never replay event-like alerts"
        );
        assert_eq!(
            pane.render_application_counters(),
            ClientRenderApplicationCounters {
                applications_started: 1,
                acknowledgements: 1,
                duplicate_acknowledgements: 1,
                duplicate_in_progress: 0,
                nacks: 0,
                cancelled_attempts: 0,
            }
        );

        let reset_snapshot = test_render_application_update(
            connection_generation,
            pane.remote_pane_id,
            113,
            1,
            RenderApplicationKind::Snapshot,
            None,
            2,
        );
        let reset_result = promise::spawn::block_on(pane.apply_render_application(
            &registration,
            &rpc,
            reset_snapshot.clone(),
        ));
        settlement(reset_result)
            .validate_for(&reset_snapshot)
            .expect("authoritative snapshot without state alerts should ACK");
        assert!(!pane.has_unseen_output());
        assert_eq!(pane.get_progress(), Progress::None);
    }

    #[test]
    fn render_application_state_rejects_gap_stale_generation_and_wrong_pane() {
        let connection_generation = 11;
        let pane_id = 29;
        let snapshot = test_render_application_update(
            connection_generation,
            pane_id,
            109,
            1,
            RenderApplicationKind::Snapshot,
            None,
            4,
        );
        let state = Mutex::new(ClientRenderApplicationState::default());
        assert!(matches!(
            state.lock().begin(
                Some(TEST_RENDER_CONNECTION_IDENTITY),
                Some(connection_generation),
                pane_id,
                snapshot.connection_identity,
                snapshot.identity,
            ),
            ClientRenderApplicationBegin::Nack {
                reason: RenderApplicationNackReason::GenerationMismatch,
                observed_state: RenderApplicationObservedState::NotApplicable,
            }
        ));
        assert!(
            state.lock().prepare_authoritative_bootstrap(
                TEST_RENDER_CONNECTION_IDENTITY,
                connection_generation,
            ),
            "the first committed connection must require an authoritative snapshot"
        );
        assert!(matches!(
            state.lock().begin(
                Some(TEST_RENDER_CONNECTION_IDENTITY),
                Some(connection_generation),
                pane_id,
                snapshot.connection_identity,
                snapshot.identity,
            ),
            ClientRenderApplicationBegin::Apply
        ));
        ClientRenderApplicationGuard::new(&state, snapshot.connection_identity, snapshot.identity)
            .acknowledge();

        let gap = test_render_application_update(
            connection_generation,
            pane_id,
            113,
            1,
            RenderApplicationKind::Delta,
            Some(RenderStateIdentity {
                render_generation: 101,
                state_sequence: 6,
            }),
            7,
        );
        assert!(matches!(
            state.lock().begin(
                Some(TEST_RENDER_CONNECTION_IDENTITY),
                Some(connection_generation),
                pane_id,
                gap.connection_identity,
                gap.identity,
            ),
            ClientRenderApplicationBegin::Nack {
                reason: RenderApplicationNackReason::DetectedGap,
                observed_state: RenderApplicationObservedState::Applied(RenderStateIdentity {
                    render_generation: 101,
                    state_sequence: 4,
                }),
            }
        ));

        let stale = test_render_application_update(
            connection_generation,
            pane_id,
            127,
            1,
            RenderApplicationKind::Delta,
            Some(RenderStateIdentity {
                render_generation: 101,
                state_sequence: 3,
            }),
            5,
        );
        assert!(matches!(
            state.lock().begin(
                Some(TEST_RENDER_CONNECTION_IDENTITY),
                Some(connection_generation),
                pane_id,
                stale.connection_identity,
                stale.identity,
            ),
            ClientRenderApplicationBegin::Nack {
                reason: RenderApplicationNackReason::BaseMismatch,
                observed_state: RenderApplicationObservedState::Applied(RenderStateIdentity {
                    render_generation: 101,
                    state_sequence: 4,
                }),
            }
        ));

        let next = test_render_application_update(
            connection_generation,
            pane_id,
            131,
            1,
            RenderApplicationKind::Delta,
            Some(snapshot.identity.resulting_state),
            5,
        );
        assert!(matches!(
            state.lock().begin(
                Some(TEST_RENDER_CONNECTION_IDENTITY),
                Some(connection_generation + 1),
                pane_id,
                next.connection_identity,
                next.identity,
            ),
            ClientRenderApplicationBegin::Nack {
                reason: RenderApplicationNackReason::GenerationMismatch,
                ..
            }
        ));
        assert!(matches!(
            state.lock().begin(
                Some(SUCCESSOR_RENDER_CONNECTION_IDENTITY),
                Some(connection_generation),
                pane_id,
                snapshot.connection_identity,
                snapshot.identity,
            ),
            ClientRenderApplicationBegin::Nack {
                reason: RenderApplicationNackReason::GenerationMismatch,
                ..
            }
        ));
        assert!(matches!(
            state.lock().begin(
                Some(TEST_RENDER_CONNECTION_IDENTITY),
                Some(connection_generation),
                pane_id + 1,
                next.connection_identity,
                next.identity,
            ),
            ClientRenderApplicationBegin::Nack {
                reason: RenderApplicationNackReason::MalformedOrIncomplete {
                    component: RenderApplicationComponent::Surface,
                },
                observed_state: RenderApplicationObservedState::NotApplicable,
            }
        ));

        let successor_generation = connection_generation + 1;
        assert!(
            state.lock().prepare_authoritative_bootstrap(
                SUCCESSOR_RENDER_CONNECTION_IDENTITY,
                successor_generation,
            ),
            "a successor connection must reset inherited render authority"
        );
        assert_eq!(
            state.lock().observation(),
            RenderApplicationObservedState::Uninitialized,
            "a successor must not inherit the predecessor baseline"
        );

        let mut reconnect_delta = test_render_application_update(
            successor_generation,
            pane_id,
            137,
            1,
            RenderApplicationKind::Delta,
            Some(snapshot.identity.resulting_state),
            5,
        );
        reconnect_delta.connection_identity = SUCCESSOR_RENDER_CONNECTION_IDENTITY;
        assert!(matches!(
            state.lock().begin(
                Some(SUCCESSOR_RENDER_CONNECTION_IDENTITY),
                Some(successor_generation),
                pane_id,
                reconnect_delta.connection_identity,
                reconnect_delta.identity,
            ),
            ClientRenderApplicationBegin::Nack {
                reason: RenderApplicationNackReason::BaseMismatch,
                observed_state: RenderApplicationObservedState::Uninitialized,
            }
        ));

        let mut reconnect_snapshot = test_render_application_update(
            successor_generation,
            pane_id,
            139,
            1,
            RenderApplicationKind::Snapshot,
            None,
            1,
        );
        reconnect_snapshot.connection_identity = SUCCESSOR_RENDER_CONNECTION_IDENTITY;
        assert!(matches!(
            state.lock().begin(
                Some(SUCCESSOR_RENDER_CONNECTION_IDENTITY),
                Some(successor_generation),
                pane_id,
                reconnect_snapshot.connection_identity,
                reconnect_snapshot.identity,
            ),
            ClientRenderApplicationBegin::Apply
        ));
        ClientRenderApplicationGuard::new(
            &state,
            reconnect_snapshot.connection_identity,
            reconnect_snapshot.identity,
        )
        .acknowledge();
        assert_eq!(
            state.lock().applied_state,
            Some(reconnect_snapshot.identity.resulting_state),
            "the authoritative successor snapshot may restart its sequence below the predecessor"
        );
    }

    #[test]
    fn render_application_in_progress_retry_is_coalesced_and_cancellation_safe() {
        let connection_generation = 11;
        let pane_id = 29;
        let first = test_render_application_update(
            connection_generation,
            pane_id,
            109,
            1,
            RenderApplicationKind::Snapshot,
            None,
            1,
        );
        let mut retry = first.clone();
        retry.identity.token.attempt = 2;
        retry.retry_budget.attempt_ordinal = 2;
        let state = Mutex::new(ClientRenderApplicationState::default());
        assert!(state.lock().prepare_authoritative_bootstrap(
            TEST_RENDER_CONNECTION_IDENTITY,
            connection_generation,
        ));
        assert!(matches!(
            state.lock().begin(
                Some(TEST_RENDER_CONNECTION_IDENTITY),
                Some(connection_generation),
                pane_id,
                first.connection_identity,
                first.identity,
            ),
            ClientRenderApplicationBegin::Apply
        ));
        let guard =
            ClientRenderApplicationGuard::new(&state, first.connection_identity, first.identity);
        assert!(matches!(
            state.lock().begin(
                Some(TEST_RENDER_CONNECTION_IDENTITY),
                Some(connection_generation),
                pane_id,
                retry.connection_identity,
                retry.identity,
            ),
            ClientRenderApplicationBegin::DuplicateInProgress
        ));
        drop(guard);

        {
            let state = state.lock();
            assert!(state.applying.is_none());
            assert_eq!(state.counters.applications_started, 1);
            assert_eq!(state.counters.duplicate_in_progress, 1);
            assert_eq!(state.counters.cancelled_attempts, 1);
        }
        assert!(matches!(
            state.lock().begin(
                Some(TEST_RENDER_CONNECTION_IDENTITY),
                Some(connection_generation),
                pane_id,
                retry.connection_identity,
                retry.identity,
            ),
            ClientRenderApplicationBegin::Apply
        ));
    }

    #[test]
    fn successor_bootstrap_revokes_predecessor_inflight_guard_without_aliasing() {
        let first_generation = 11;
        let successor_generation = 12;
        let pane_id = 29;
        let first = test_render_application_update(
            first_generation,
            pane_id,
            109,
            1,
            RenderApplicationKind::Snapshot,
            None,
            1,
        );
        let state = Mutex::new(ClientRenderApplicationState::default());
        assert!(state
            .lock()
            .prepare_authoritative_bootstrap(TEST_RENDER_CONNECTION_IDENTITY, first_generation,));
        assert!(matches!(
            state.lock().begin(
                Some(TEST_RENDER_CONNECTION_IDENTITY),
                Some(first_generation),
                pane_id,
                first.connection_identity,
                first.identity,
            ),
            ClientRenderApplicationBegin::Apply
        ));
        let predecessor_guard =
            ClientRenderApplicationGuard::new(&state, first.connection_identity, first.identity);

        assert!(state.lock().prepare_authoritative_bootstrap(
            SUCCESSOR_RENDER_CONNECTION_IDENTITY,
            successor_generation,
        ));
        predecessor_guard.acknowledge();
        {
            let state = state.lock();
            assert_eq!(
                state.active_connection_identity,
                Some(SUCCESSOR_RENDER_CONNECTION_IDENTITY)
            );
            assert_eq!(
                state.active_connection_generation,
                Some(successor_generation)
            );
            assert!(state.applied_state.is_none());
            assert!(state.applying.is_none());
            assert_eq!(state.counters.cancelled_attempts, 1);
            assert_eq!(state.counters.acknowledgements, 0);
        }

        let mut successor = test_render_application_update(
            successor_generation,
            pane_id,
            113,
            1,
            RenderApplicationKind::Snapshot,
            None,
            1,
        );
        successor.connection_identity = SUCCESSOR_RENDER_CONNECTION_IDENTITY;
        assert!(matches!(
            state.lock().begin(
                Some(SUCCESSOR_RENDER_CONNECTION_IDENTITY),
                Some(successor_generation),
                pane_id,
                successor.connection_identity,
                successor.identity,
            ),
            ClientRenderApplicationBegin::Apply
        ));
        let successor_guard = ClientRenderApplicationGuard::new(
            &state,
            successor.connection_identity,
            successor.identity,
        );
        assert!(
            !state.lock().prepare_authoritative_bootstrap(
                SUCCESSOR_RENDER_CONNECTION_IDENTITY,
                successor_generation,
            ),
            "replaying the same committed topology identity must not cancel live successor work"
        );
        successor_guard.acknowledge();
        let state = state.lock();
        assert_eq!(
            state.applied_state,
            Some(successor.identity.resulting_state)
        );
        assert_eq!(state.counters.cancelled_attempts, 1);
        assert_eq!(state.counters.acknowledgements, 1);
    }

    #[test]
    fn restart_route_failover_and_bootstrap_disconnect_never_inherit_state() {
        let reused_numeric_generation = 1;
        let pane_id = 29;
        let first = test_render_application_update(
            reused_numeric_generation,
            pane_id,
            109,
            1,
            RenderApplicationKind::Snapshot,
            None,
            97,
        );
        let state = Mutex::new(ClientRenderApplicationState::default());
        assert!(state.lock().prepare_authoritative_bootstrap(
            TEST_RENDER_CONNECTION_IDENTITY,
            reused_numeric_generation,
        ));
        assert!(matches!(
            state.lock().begin(
                Some(TEST_RENDER_CONNECTION_IDENTITY),
                Some(reused_numeric_generation),
                pane_id,
                first.connection_identity,
                first.identity,
            ),
            ClientRenderApplicationBegin::Apply
        ));
        ClientRenderApplicationGuard::new(&state, first.connection_identity, first.identity)
            .acknowledge();

        assert!(state.lock().prepare_authoritative_bootstrap(
            ROUTE_FAILOVER_RENDER_CONNECTION_IDENTITY,
            reused_numeric_generation,
        ));
        assert_eq!(
            state.lock().observation(),
            RenderApplicationObservedState::Uninitialized,
            "a fresh topology stream must fence numeric generation reuse"
        );
        let mut abandoned_route_snapshot = test_render_application_update(
            reused_numeric_generation,
            pane_id,
            113,
            1,
            RenderApplicationKind::Snapshot,
            None,
            1,
        );
        abandoned_route_snapshot.connection_identity = ROUTE_FAILOVER_RENDER_CONNECTION_IDENTITY;
        assert!(matches!(
            state.lock().begin(
                Some(ROUTE_FAILOVER_RENDER_CONNECTION_IDENTITY),
                Some(reused_numeric_generation),
                pane_id,
                abandoned_route_snapshot.connection_identity,
                abandoned_route_snapshot.identity,
            ),
            ClientRenderApplicationBegin::Apply
        ));
        let abandoned_route_guard = ClientRenderApplicationGuard::new(
            &state,
            abandoned_route_snapshot.connection_identity,
            abandoned_route_snapshot.identity,
        );

        assert!(state.lock().prepare_authoritative_bootstrap(
            SERVER_RESTART_RENDER_CONNECTION_IDENTITY,
            reused_numeric_generation,
        ));
        abandoned_route_guard.acknowledge();
        {
            let state = state.lock();
            assert_eq!(
                state.active_connection_identity,
                Some(SERVER_RESTART_RENDER_CONNECTION_IDENTITY)
            );
            assert_eq!(
                state.observation(),
                RenderApplicationObservedState::Uninitialized,
                "disconnect during route bootstrap must retain no partial baseline"
            );
            assert!(state.applying.is_none());
            assert_eq!(state.counters.cancelled_attempts, 1);
            assert_eq!(state.counters.acknowledgements, 1);
        }

        let stale_predecessor_delta = test_render_application_update(
            reused_numeric_generation,
            pane_id,
            127,
            1,
            RenderApplicationKind::Delta,
            Some(first.identity.resulting_state),
            98,
        );
        for stale in [&first, &stale_predecessor_delta, &abandoned_route_snapshot] {
            assert!(matches!(
                state.lock().begin(
                    Some(SERVER_RESTART_RENDER_CONNECTION_IDENTITY),
                    Some(reused_numeric_generation),
                    pane_id,
                    stale.connection_identity,
                    stale.identity,
                ),
                ClientRenderApplicationBegin::Nack {
                    reason: RenderApplicationNackReason::GenerationMismatch,
                    observed_state: RenderApplicationObservedState::Uninitialized,
                }
            ));
        }

        let mut restarted_server_snapshot = test_render_application_update(
            reused_numeric_generation,
            pane_id,
            131,
            1,
            RenderApplicationKind::Snapshot,
            None,
            1,
        );
        restarted_server_snapshot.connection_identity = SERVER_RESTART_RENDER_CONNECTION_IDENTITY;
        assert!(matches!(
            state.lock().begin(
                Some(SERVER_RESTART_RENDER_CONNECTION_IDENTITY),
                Some(reused_numeric_generation),
                pane_id,
                restarted_server_snapshot.connection_identity,
                restarted_server_snapshot.identity,
            ),
            ClientRenderApplicationBegin::Apply
        ));
        ClientRenderApplicationGuard::new(
            &state,
            restarted_server_snapshot.connection_identity,
            restarted_server_snapshot.identity,
        )
        .acknowledge();
        let state = state.lock();
        assert_eq!(
            state.applied_connection_identity,
            Some(SERVER_RESTART_RENDER_CONNECTION_IDENTITY)
        );
        assert_eq!(
            state.applied_state,
            Some(restarted_server_snapshot.identity.resulting_state)
        );
        assert_eq!(state.counters.cancelled_attempts, 1);
        assert_eq!(state.counters.acknowledgements, 2);
    }

    #[test]
    fn render_application_resource_validation_is_typed_and_bounded() {
        let update = test_render_application_update(
            11,
            29,
            109,
            1,
            RenderApplicationKind::Snapshot,
            None,
            1,
        );

        let title_limits = ClientRenderApplicationLimits {
            title_bytes: 4,
            ..ClientRenderApplicationLimits::default()
        };
        assert_eq!(
            validate_render_application_resources(&update, title_limits),
            Err(RenderApplicationNackReason::BoundedResourceRejected {
                resource: RenderApplicationResource::Title,
                requested: 18,
                limit: 4,
            })
        );

        let line_limits = ClientRenderApplicationLimits {
            lines: 0,
            ..ClientRenderApplicationLimits::default()
        };
        assert_eq!(
            validate_render_application_resources(&update, line_limits),
            Err(RenderApplicationNackReason::BoundedResourceRejected {
                resource: RenderApplicationResource::Lines,
                requested: 24,
                limit: 0,
            })
        );

        let mut incomplete = update.clone();
        incomplete.surface.bonus_lines = SerializedLines::default();
        assert_eq!(
            validate_render_application_resources(
                &incomplete,
                ClientRenderApplicationLimits::default(),
            ),
            Err(RenderApplicationNackReason::MalformedOrIncomplete {
                component: RenderApplicationComponent::Lines,
            })
        );

        let mut semantic = update.clone();
        semantic.semantic_zones = RenderComponentUpdate::Replace(GetSemanticZonesResponse {
            pane_id: 29,
            zones: vec![SemanticZone {
                start_y: 0,
                start_x: 0,
                end_y: 0,
                end_x: 5,
                semantic_type: SemanticType::Output,
            }],
            zone_texts: Vec::new(),
            last_exit_code: None,
        });
        assert_eq!(
            validate_render_application_resources(
                &semantic,
                ClientRenderApplicationLimits::default(),
            ),
            Err(RenderApplicationNackReason::MalformedOrIncomplete {
                component: RenderApplicationComponent::SemanticZones,
            })
        );

        let mut alert = update;
        alert.alerts.push(NotifyAlert {
            pane_id: 29,
            alert: Alert::OutputSinceFocusLost,
        });
        let alert_limits = ClientRenderApplicationLimits {
            supports_alerts: false,
            ..ClientRenderApplicationLimits::default()
        };
        assert_eq!(
            validate_render_application_resources(&alert, alert_limits),
            Err(RenderApplicationNackReason::UnsupportedResource {
                resource: RenderApplicationResource::Alerts,
            })
        );

        alert.alerts.clear();
        alert.alerts.push(NotifyAlert {
            pane_id: 29,
            alert: Alert::WindowTitleChanged("oversize".to_string()),
        });
        let alert_limits = ClientRenderApplicationLimits {
            alert_text_bytes: 4,
            ..ClientRenderApplicationLimits::default()
        };
        assert_eq!(
            validate_render_application_resources(&alert, alert_limits),
            Err(RenderApplicationNackReason::BoundedResourceRejected {
                resource: RenderApplicationResource::Alerts,
                requested: 8,
                limit: 4,
            })
        );
    }

    #[test]
    fn render_application_rejects_wrong_registration_without_mutating_either_pane() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane_a = test_client_pane(&inner, 41, 29);
        let pane_b = test_client_pane(&inner, 42, 30);
        let pane_a_for_mux: Arc<dyn Pane> = pane_a.clone();
        let pane_b_for_mux: Arc<dyn Pane> = pane_b.clone();
        mux.add_pane(&pane_a_for_mux)
            .expect("first render-application registration should bind");
        mux.add_pane(&pane_b_for_mux)
            .expect("second render-application registration should bind");
        let pane_b_registration = mux
            .capture_pane_registration(&pane_b_for_mux)
            .expect("second pane should retain exact registration");
        let rpc = inner.client.rpc_scope();
        let connection_generation = rpc
            .connection_generation()
            .expect("test RPC scope should carry an exact generation")
            .get();
        let update = test_render_application_update(
            connection_generation,
            pane_a.remote_pane_id,
            109,
            1,
            RenderApplicationKind::Snapshot,
            None,
            1,
        );
        let mut invalid_protocol = update.clone();
        invalid_protocol.identity.protocol_version =
            RENDER_APPLICATION_PROTOCOL_VERSION.saturating_add(1);
        assert_eq!(
            promise::spawn::block_on(pane_a.apply_render_application(
                &pane_b_registration,
                &rpc,
                invalid_protocol,
            )),
            ClientRenderApplicationDisposition::ProtocolViolation(
                RenderApplicationContractError::UnsupportedProtocolVersion,
            )
        );

        let result = settlement(promise::spawn::block_on(pane_a.apply_render_application(
            &pane_b_registration,
            &rpc,
            update.clone(),
        )));
        assert_eq!(
            result.outcome,
            RenderApplicationOutcome::Nack(RenderApplicationNack {
                reason: RenderApplicationNackReason::ApplicationFailure {
                    stage: RenderApplicationStage::Commit,
                },
                observed_state: RenderApplicationObservedState::NotApplicable,
            })
        );
        result
            .validate_for(&update)
            .expect("wrong-registration NACK should retain exact attempt identity");
        assert_eq!(pane_a.get_current_seqno(), 0);
        assert_eq!(pane_a.get_title(), "shell");
        assert_eq!(pane_b.get_current_seqno(), 0);
        assert_eq!(pane_b.get_title(), "shell");
        assert_eq!(
            pane_a.render_application_counters(),
            ClientRenderApplicationCounters {
                applications_started: 1,
                acknowledgements: 0,
                duplicate_acknowledgements: 0,
                duplicate_in_progress: 0,
                nacks: 1,
                cancelled_attempts: 0,
            }
        );
    }

    #[test]
    fn render_application_geometry_reconciles_tab_without_topology_snapshot() {
        assert_render_geometry_reconciles_tab(true);
    }

    #[test]
    fn legacy_render_geometry_reconciles_tab_without_topology_snapshot() {
        assert_render_geometry_reconciles_tab(false);
    }

    fn assert_render_geometry_reconciles_tab(modern: bool) {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let old_size = TerminalSize {
            cols: 120,
            rows: 24,
            pixel_width: 1200,
            pixel_height: 480,
            dpi: 96,
        };
        let pane = Arc::new(ClientPane::new(&inner, 40, 23, 29, old_size, "shell", false).unwrap());
        let rpc = inner.client.rpc_scope();
        pane.prepare_render_application_bootstrap(&rpc).unwrap();
        let pane_for_mux: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&pane_for_mux).unwrap();
        let registration = mux.capture_pane_registration(&pane_for_mux).unwrap();
        let tab = Arc::new(mux::tab::Tab::new(&old_size));
        mux.add_tab_no_panes(&tab).unwrap();
        tab.assign_pane(&pane_for_mux);
        let window = mux.new_empty_window(Some("render-geometry".to_string()), None);
        mux.add_tab_to_window(&tab, *window).unwrap();
        assert_eq!(tab.get_size(), old_size);
        let update = test_render_application_update(
            rpc.connection_generation().unwrap().get(),
            pane.remote_pane_id,
            109,
            1,
            RenderApplicationKind::Snapshot,
            None,
            1,
        );
        if modern {
            let result = promise::spawn::block_on(pane.apply_render_application(
                &registration,
                &rpc,
                update.clone(),
            ));
            let result = settlement(result);
            result.validate_for(&update).unwrap();
            assert!(matches!(
                result.outcome,
                RenderApplicationOutcome::Applied { .. }
            ));
        } else {
            promise::spawn::block_on(pane.process_unilateral(
                &registration,
                &rpc,
                Pdu::GetPaneRenderChangesResponse(update.surface),
            ))
            .unwrap();
        }
        assert_eq!(pane.get_dimensions().cols, 80);
        assert_eq!(
            tab.get_size(),
            TerminalSize {
                cols: 80,
                pixel_width: 800,
                ..old_size
            },
            "render-only geometry must update the containing tab"
        );
    }

    #[test]
    fn render_delta_updates_authoritative_alt_screen_state() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane = Arc::new(
            ClientPane::new(
                &inner,
                31,
                23,
                29,
                TerminalSize {
                    cols: 80,
                    rows: 24,
                    pixel_width: 800,
                    pixel_height: 480,
                    dpi: 96,
                },
                "shell",
                false,
            )
            .unwrap(),
        );
        let pane_for_mux: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&pane_for_mux)
            .expect("render-delta test pane should register");
        let registration = mux
            .capture_pane_registration(&pane_for_mux)
            .expect("render-delta test pane should retain exact registration");
        let rpc = inner.client.rpc_scope();
        assert!(!pane.is_alt_screen_active());

        promise::spawn::block_on(async {
            pane.process_unilateral(
                &registration,
                &rpc,
                Pdu::GetPaneRenderChangesResponse(GetPaneRenderChangesResponse {
                    pane_id: 29,
                    mouse_grabbed: false,
                    alt_screen_active: true,
                    cursor_position: StableCursorPosition::default(),
                    dimensions: RenderableDimensions {
                        cols: 80,
                        viewport_rows: 24,
                        scrollback_rows: 24,
                        physical_top: 0,
                        scrollback_top: 0,
                        dpi: 96,
                        pixel_width: 800,
                        pixel_height: 480,
                        reverse_video: false,
                    },
                    tiered_scrollback_status: None,
                    dirty_lines: Vec::new(),
                    title: "shell".to_string(),
                    working_dir: None,
                    bonus_lines: SerializedLines::default(),
                    input_serial: None,
                    seqno: 1,
                }),
            )
            .await
        })
        .expect("render delta should apply");

        assert!(pane.is_alt_screen_active());
    }

    #[test]
    fn render_delta_exposes_tiered_scrollback_status_via_pane_trait() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane = Arc::new(
            ClientPane::new(
                &inner,
                32,
                23,
                30,
                TerminalSize {
                    cols: 80,
                    rows: 24,
                    pixel_width: 800,
                    pixel_height: 480,
                    dpi: 96,
                },
                "shell",
                false,
            )
            .unwrap(),
        );
        let pane_for_mux: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&pane_for_mux)
            .expect("tiered-status test pane should register");
        let registration = mux
            .capture_pane_registration(&pane_for_mux)
            .expect("tiered-status test pane should retain exact registration");
        let rpc = inner.client.rpc_scope();

        // Before any remote render delta arrives, status is None.
        assert_eq!(pane_for_mux.get_tiered_scrollback_status(), None);

        let expected = PaneTieredScrollbackStatus {
            tiering_enabled: true,
            configured_scrollback_rows: 100_000,
            configured_hot_lines: 1_000,
            configured_warm_max_bytes: 50 * 1024 * 1024,
            visible_rows: 24,
            in_memory_scrollback_rows: 1_500,
            warm_resident_lines: 500,
            warm_resident_bytes: 2 * 1024 * 1024,
            warm_spill_lines_total: 500,
            warm_spill_bytes_total: 2 * 1024 * 1024,
            cold_spill_lines_total: 0,
            cold_spill_bytes_total: 0,
            cold_sink_retained_lines: 0,
            cold_sink_retained_bytes: 0,
            cold_worker_peak_backlog_depth: 0,
            cold_worker_completion_throughput_lines_per_sec: 0,
            cold_worker_completed_lines_total: 0,
            cold_worker_completed_batches_total: 0,
            cold_worker_cancellation_count: 0,
        };

        promise::spawn::block_on(async {
            pane.process_unilateral(
                &registration,
                &rpc,
                Pdu::GetPaneRenderChangesResponse(GetPaneRenderChangesResponse {
                    pane_id: 30,
                    mouse_grabbed: false,
                    alt_screen_active: false,
                    cursor_position: StableCursorPosition::default(),
                    dimensions: RenderableDimensions {
                        cols: 80,
                        viewport_rows: 24,
                        scrollback_rows: 1_500,
                        physical_top: 1_476,
                        scrollback_top: 0,
                        dpi: 96,
                        pixel_width: 800,
                        pixel_height: 480,
                        reverse_video: false,
                    },
                    tiered_scrollback_status: Some(expected),
                    dirty_lines: Vec::new(),
                    title: "shell".to_string(),
                    working_dir: None,
                    bonus_lines: SerializedLines::default(),
                    input_serial: None,
                    seqno: 1,
                }),
            )
            .await
        })
        .expect("render delta with tiered status should apply");

        // Regression proof for ft-mgy5t2.15: dyn Pane::get_tiered_scrollback_status
        // must delegate to RenderableState instead of inheriting Pane's default None.
        assert_eq!(pane_for_mux.get_tiered_scrollback_status(), Some(expected));

        // Subsequent delta without tiered status clears stale telemetry.
        promise::spawn::block_on(async {
            pane.process_unilateral(
                &registration,
                &rpc,
                Pdu::GetPaneRenderChangesResponse(GetPaneRenderChangesResponse {
                    pane_id: 30,
                    mouse_grabbed: false,
                    alt_screen_active: false,
                    cursor_position: StableCursorPosition::default(),
                    dimensions: RenderableDimensions {
                        cols: 80,
                        viewport_rows: 24,
                        scrollback_rows: 1_500,
                        physical_top: 1_476,
                        scrollback_top: 0,
                        dpi: 96,
                        pixel_width: 800,
                        pixel_height: 480,
                        reverse_video: false,
                    },
                    tiered_scrollback_status: None,
                    dirty_lines: Vec::new(),
                    title: "shell".to_string(),
                    working_dir: None,
                    bonus_lines: SerializedLines::default(),
                    input_serial: None,
                    seqno: 2,
                }),
            )
            .await
        })
        .expect("render delta clearing tiered status should apply");

        assert_eq!(pane_for_mux.get_tiered_scrollback_status(), None);
    }

    #[test]
    fn registration_slot_is_stable_and_rejects_concurrent_mux_owners() {
        let _scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let first_mux = Arc::new(Mux::new(None));
        let second_mux = Arc::new(Mux::new(None));
        let inner = test_client_inner(17);
        let pane = Arc::new(
            ClientPane::new(
                &inner,
                33,
                23,
                29,
                TerminalSize {
                    cols: 80,
                    rows: 24,
                    pixel_width: 800,
                    pixel_height: 480,
                    dpi: 96,
                },
                "shell",
                false,
            )
            .unwrap(),
        );

        assert!(
            Arc::ptr_eq(pane.mux_registration_slot(), pane.mux_registration_slot()),
            "a production ClientPane must expose one stable registration slot"
        );

        let pane_for_mux: Arc<dyn Pane> = pane.clone();
        first_mux
            .add_pane(&pane_for_mux)
            .expect("the first mux should bind the ClientPane");
        let slot_registration = pane
            .mux_registration_slot()
            .load()
            .expect("publication must populate the pane-owned slot");
        let registry_registration = first_mux
            .capture_pane_registration(&pane_for_mux)
            .expect("the mux registry must expose the same exact registration");
        assert!(
            slot_registration.same_registration(&registry_registration),
            "the production pane slot and mux registry must carry one generation authority"
        );

        let error = second_mux
            .add_pane(&pane_for_mux)
            .expect_err("one ClientPane object cannot be bound to two mux owners");
        assert!(
            error
                .to_string()
                .contains("already bound to a live or draining mux registration"),
            "unexpected dual-owner rejection: {:#}",
            error,
        );
    }

    #[test]
    fn live_user_variable_churn_fails_before_exceeding_retention_bounds() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane = test_client_pane(&inner, 32, 29);
        let dynamic: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&dynamic).unwrap();
        let registration = mux.capture_pane_registration(&dynamic).unwrap();
        let rpc = inner.client.rpc_scope();
        let initial = (0..MAX_CLIENT_USER_VARS)
            .map(|index| (format!("key-{index}"), String::new()))
            .collect();
        pane.apply_user_vars_snapshot(&registration, &rpc, initial)
            .unwrap();
        let result = promise::spawn::block_on(pane.process_unilateral(
            &registration,
            &rpc,
            Pdu::NotifyAlert(NotifyAlert {
                pane_id: 29,
                alert: Alert::SetUserVar {
                    name: "one-too-many".into(),
                    value: "rejected".into(),
                },
            }),
        ));
        assert!(result.is_err());
        assert_eq!(pane.user_vars.lock().len(), MAX_CLIENT_USER_VARS);
        assert!(!pane.has_user_var("one-too-many"));
        assert!(
            !rpc.is_ready(),
            "overflow must retire the exact connection explicitly"
        );
    }

    #[test]
    fn user_variable_text_bounds_account_for_repeated_key_replacement() {
        let map = HashMap::from([(
            "key".to_string(),
            "x".repeat(MAX_CLIENT_USER_VAR_TEXT_BYTES - 3),
        )]);
        assert!(validate_user_var_updates(&map, [("key", "small"), ("key", "new")]).is_ok());
        assert!(validate_user_var_updates(&map, [("another-key", "")]).is_err());
        assert!(validate_user_var_updates(&map, [("key", ""), ("another-key", "value")]).is_ok());
        assert_eq!(
            map["key"].len(),
            MAX_CLIENT_USER_VAR_TEXT_BYTES - 3,
            "preflight must not mutate before every bound has been checked"
        );
    }

    #[test]
    fn full_source_snapshot_allows_bounded_live_rollover_until_refresh() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane = test_client_pane(&inner, 32, 29);
        let dynamic: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&dynamic).unwrap();
        let registration = mux.capture_pane_registration(&dynamic).unwrap();
        let rpc = inner.client.rpc_scope();
        let initial: HashMap<_, _> = (0..MAX_PANE_USER_VARS)
            .map(|index| (format!("key-{index}"), String::new()))
            .collect();
        pane.apply_user_vars_snapshot(&registration, &rpc, initial.clone())
            .unwrap();
        promise::spawn::block_on(pane.process_unilateral(
            &registration,
            &rpc,
            Pdu::NotifyAlert(NotifyAlert {
                pane_id: 29,
                alert: Alert::SetUserVar {
                    name: "new-key".into(),
                    value: "ready".into(),
                },
            }),
        ))
        .unwrap();
        assert!(rpc.is_ready());
        assert_eq!(pane.user_vars.lock().len(), MAX_PANE_USER_VARS + 1);
        let busy = pane
            .capture_user_vars_snapshot(MAX_PANE_USER_VARS, MAX_PANE_USER_VAR_TEXT_BYTES)
            .err()
            .unwrap();
        assert!(busy.is::<mux::pane::PaneUserVarsSnapshotBusy>());
        let mut refreshed = initial;
        refreshed.remove("key-0");
        refreshed.insert("new-key".into(), "ready".into());
        pane.apply_user_vars_snapshot(&registration, &rpc, refreshed)
            .unwrap();
        assert!(!pane.has_user_var("key-0"));
        assert!(pane.has_user_var("new-key"));
        assert!(pane
            .capture_user_vars_snapshot(MAX_PANE_USER_VARS, MAX_PANE_USER_VAR_TEXT_BYTES)
            .is_ok());
    }

    #[test]
    fn user_variable_snapshot_replaces_evicted_values_without_historical_callbacks() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let events = Arc::new(StdMutex::new(Vec::new()));
        let observed = Arc::clone(&events);
        mux.subscribe(move |notification| {
            if let MuxNotification::Alert {
                alert: Alert::SetUserVar { name, value },
                ..
            } = notification
            {
                observed.lock().unwrap().push((name, value));
            }
            true
        })
        .unwrap();
        let inner = test_client_inner(17);
        let pane = test_client_pane(&inner, 32, 29);
        let dynamic: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&dynamic).unwrap();
        let registration = mux.capture_pane_registration(&dynamic).unwrap();
        let rpc = inner.client.rpc_scope();
        pane.user_vars
            .lock()
            .insert("evicted-before-reconnect".into(), "old".into());
        let snapshot: HashMap<_, _> = (0..600)
            .map(|index| (format!("variable-{index}"), format!("value-{index}")))
            .collect();
        assert!(pane
            .apply_user_vars_snapshot(&registration, &rpc, snapshot.clone())
            .unwrap());
        assert_eq!(pane.copy_user_vars(), snapshot);
        assert!(
            !pane
                .apply_user_vars_snapshot(&registration, &rpc, snapshot)
                .unwrap(),
            "an unchanged census must not request another title refresh"
        );
        assert!(pane
            .apply_user_vars_snapshot(&registration, &rpc, HashMap::new())
            .unwrap());
        assert!(
            pane.copy_user_vars().is_empty(),
            "an empty source map authoritatively removes old values"
        );
        assert!(
            events.lock().unwrap().is_empty(),
            "initial metadata must not synthesize historical user-var events"
        );
        let _locked = pane.user_vars.lock();
        let busy = pane
            .capture_user_vars_snapshot(1024, 1024 * 1024)
            .err()
            .expect("snapshot capture must not block behind a map commit");
        assert!(busy.is::<mux::pane::PaneUserVarsSnapshotBusy>());
    }

    #[test]
    fn user_variable_snapshot_rejects_wrong_removed_and_retired_owners() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane = test_client_pane(&inner, 32, 29);
        let other = test_client_pane(&inner, 33, 30);
        let dynamic: Arc<dyn Pane> = pane.clone();
        let other_dynamic: Arc<dyn Pane> = other.clone();
        mux.add_pane(&dynamic).unwrap();
        mux.add_pane(&other_dynamic).unwrap();
        let registration = mux.capture_pane_registration(&dynamic).unwrap();
        let other_registration = mux.capture_pane_registration(&other_dynamic).unwrap();
        let rpc = inner.client.rpc_scope();
        let snapshot = || HashMap::from([("state".into(), "must-not-apply".into())]);
        assert!(!pane
            .apply_user_vars_snapshot(&other_registration, &rpc, snapshot())
            .unwrap());
        mux.remove_pane(pane.pane_id());
        assert!(!pane
            .apply_user_vars_snapshot(&registration, &rpc, snapshot())
            .unwrap());
        rpc.abort_exact_generation("retire snapshot test generation");
        assert!(other
            .apply_user_vars_snapshot(&other_registration, &rpc, snapshot())
            .is_err());
        assert!(pane.copy_user_vars().is_empty());
        assert!(other.copy_user_vars().is_empty());
    }

    #[test]
    fn unilateral_state_alert_is_forwarded_exactly_once() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let observed = Arc::new(StdMutex::new(Vec::new()));
        let observed_for_subscriber = Arc::clone(&observed);
        mux.subscribe(move |notification| {
            if let MuxNotification::Alert { pane_id: 32, alert } = notification {
                observed_for_subscriber.lock().unwrap().push(alert);
            }
            true
        })
        .expect("test mux subscription should allocate an identifier");

        let inner = test_client_inner(17);
        let pane = Arc::new(
            ClientPane::new(
                &inner,
                32,
                23,
                29,
                TerminalSize {
                    cols: 80,
                    rows: 24,
                    pixel_width: 800,
                    pixel_height: 480,
                    dpi: 96,
                },
                "shell",
                false,
            )
            .unwrap(),
        );
        let pane_for_mux: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&pane_for_mux)
            .expect("unilateral-alert test pane should register");
        let registration = mux
            .capture_pane_registration(&pane_for_mux)
            .expect("unilateral-alert test pane should retain exact registration");
        let rpc = inner.client.rpc_scope();

        promise::spawn::block_on(async {
            pane.process_unilateral(
                &registration,
                &rpc,
                Pdu::NotifyAlert(NotifyAlert {
                    pane_id: 29,
                    alert: Alert::OutputSinceFocusLost,
                }),
            )
            .await?;
            pane.process_unilateral(
                &registration,
                &rpc,
                Pdu::NotifyAlert(NotifyAlert {
                    pane_id: 29,
                    alert: Alert::Progress(Progress::Percentage(64)),
                }),
            )
            .await
        })
        .expect("unilateral alerts should apply");

        assert!(*pane.unseen_output.lock());
        assert_eq!(*pane.progress.lock(), Progress::Percentage(64));
        assert_eq!(
            *observed.lock().unwrap(),
            vec![
                Alert::OutputSinceFocusLost,
                Alert::Progress(Progress::Percentage(64)),
            ],
            "state mutation and notification forwarding must not emit duplicate alerts"
        );
    }

    #[test]
    fn unilateral_rejects_registration_for_a_different_pane() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let observed = Arc::new(StdMutex::new(Vec::new()));
        let observed_for_subscriber = Arc::clone(&observed);
        mux.subscribe(move |notification| {
            if let MuxNotification::Alert { pane_id, alert } = notification {
                observed_for_subscriber
                    .lock()
                    .unwrap()
                    .push((pane_id, alert));
            }
            true
        })
        .expect("wrong-registration test subscription should allocate an identifier");

        let inner = test_client_inner(17);
        let pane_a = test_client_pane(&inner, 34, 29);
        let pane_b = test_client_pane(&inner, 35, 30);
        let pane_a_for_mux: Arc<dyn Pane> = pane_a.clone();
        let pane_b_for_mux: Arc<dyn Pane> = pane_b.clone();
        mux.add_pane(&pane_a_for_mux)
            .expect("first wrong-registration test pane should register");
        mux.add_pane(&pane_b_for_mux)
            .expect("second wrong-registration test pane should register");
        let pane_b_registration = mux
            .capture_pane_registration(&pane_b_for_mux)
            .expect("second pane should retain exact registration");
        let rpc = inner.client.rpc_scope();

        promise::spawn::block_on(async {
            pane_a
                .process_unilateral(
                    &pane_b_registration,
                    &rpc,
                    Pdu::NotifyAlert(NotifyAlert {
                        pane_id: 29,
                        alert: Alert::OutputSinceFocusLost,
                    }),
                )
                .await
        })
        .expect("a wrong registration should be discarded without failing the reader");

        assert!(!*pane_a.unseen_output.lock());
        assert!(!*pane_b.unseen_output.lock());
        assert!(
            observed.lock().unwrap().is_empty(),
            "a registration for pane B must not authorize pane A or emit B-attributed alerts"
        );
    }

    #[test]
    fn unilateral_clipboard_callback_can_reenter_set_clipboard() {
        let scope = MuxTestScope::enter_with_parked_main_thread_scheduler();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);
        let inner = test_client_inner(17);
        let pane = test_client_pane(&inner, 36, 31);
        let pane_for_mux: Arc<dyn Pane> = pane.clone();
        mux.add_pane(&pane_for_mux)
            .expect("clipboard reentrancy test pane should register");
        let registration = mux
            .capture_pane_registration(&pane_for_mux)
            .expect("clipboard reentrancy test pane should retain exact registration");
        let rpc = inner.client.rpc_scope();

        let callback_ran = Arc::new(AtomicBool::new(false));
        let clipboard: Arc<dyn Clipboard> = Arc::new(ReentrantClipboard {
            pane: Arc::downgrade(&pane),
            callback_ran: Arc::clone(&callback_ran),
        });
        pane.set_clipboard(&clipboard);

        promise::spawn::block_on(async {
            pane.process_unilateral(
                &registration,
                &rpc,
                Pdu::SetClipboard(SetClipboard {
                    pane_id: 31,
                    clipboard: Some("copied text".to_string()),
                    selection: wezterm_term::ClipboardSelection::Clipboard,
                }),
            )
            .await
        })
        .expect("clipboard callback should run outside the ClientPane clipboard mutex");

        assert!(
            callback_ran.load(Ordering::Acquire),
            "the clipboard callback should reenter set_clipboard without deadlocking"
        );
    }

    #[test]
    fn process_unilateral_render_application_update_emits_applied_and_nack_settlements() {
        let scope = MuxTestScope::enter();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        scope.set_mux(&mux);

        let (inner, peer) = test_client_inner_with_rpc_peer(23);
        inner
            .client
            .enable_established_capabilities_for_test(codec::TopologyCapabilities::FENCED_SNAPSHOT_V1);
        let pane = register_resize_test_pane(&mux, &executor, &inner, &peer, 50, 31);
        let pane_for_mux: Arc<dyn Pane> = pane.clone();
        let registration = mux
            .capture_pane_registration(&pane_for_mux)
            .expect("render-application unilateral test pane should retain exact registration");
        let rpc = inner.client.rpc_scope();

        // 1. Valid snapshot update: ClientPane::process_unilateral must apply
        //    atomically and emit Pdu::RenderApplicationResult(Applied) on the
        //    same generation scope.
        let mut snapshot_update = test_render_application_update(
            rpc.connection_generation().unwrap().get(),
            pane.remote_pane_id,
            109,
            1,
            RenderApplicationKind::Snapshot,
            None,
            10,
        );
        snapshot_update.connection_identity = rpc.render_connection_identity().unwrap();
        let expected_identity = snapshot_update.identity;
        let expected_connection = snapshot_update.connection_identity;

        let sent_ack = promise::spawn::block_on(async {
            let apply_fut = pane.process_unilateral(
                &registration,
                &rpc,
                Pdu::RenderApplicationUpdate(snapshot_update),
            );
            let peer_fut = peer.respond_next_unit();
            let ((), sent) = futures::future::try_join(apply_fut, peer_fut)
                .await
                .expect("valid RenderApplicationUpdate should apply and emit RenderApplicationResult");
            sent
        });

        match sent_ack {
            Pdu::RenderApplicationResult(result) => {
                assert_eq!(result.identity, expected_identity);
                assert_eq!(result.connection_identity, expected_connection);
                assert_eq!(
                    result.outcome,
                    RenderApplicationOutcome::Applied {
                        applied_state: expected_identity.resulting_state,
                    }
                );
            }
            other => panic!(
                "expected Pdu::RenderApplicationResult(Applied), got {:?}",
                other
            ),
        }

        // 2. Forward-skipped delta update must NOT advance the surface and must
        //    emit Pdu::RenderApplicationResult(Nack(DetectedGap)) carrying the
        //    client's observed applied state for authoritative resync.
        let mut bad_delta = test_render_application_update(
            rpc.connection_generation().unwrap().get(),
            pane.remote_pane_id,
            110,
            2,
            RenderApplicationKind::Delta,
            Some(RenderStateIdentity {
                render_generation: expected_identity.resulting_state.render_generation,
                state_sequence: 99,
            }),
            100,
        );
        bad_delta.connection_identity = expected_connection;
        let bad_identity = bad_delta.identity;

        let sent_nack = promise::spawn::block_on(async {
            let apply_fut = pane.process_unilateral(
                &registration,
                &rpc,
                Pdu::RenderApplicationUpdate(bad_delta),
            );
            let peer_fut = peer.respond_next_unit();
            let ((), sent) = futures::future::try_join(apply_fut, peer_fut)
                .await
                .expect("gap delta should emit NACK settlement cleanly");
            sent
        });

        match sent_nack {
            Pdu::RenderApplicationResult(result) => {
                assert_eq!(result.identity, bad_identity);
                assert_eq!(result.connection_identity, expected_connection);
                match result.outcome {
                    RenderApplicationOutcome::Nack(nack) => {
                        assert_eq!(nack.reason, RenderApplicationNackReason::DetectedGap);
                        assert_eq!(
                            nack.observed_state,
                            RenderApplicationObservedState::Applied(
                                expected_identity.resulting_state
                            )
                        );
                    }
                    other => panic!("expected Nack(DetectedGap), got {:?}", other),
                }
            }
            other => panic!(
                "expected Pdu::RenderApplicationResult(Nack), got {:?}",
                other
            ),
        }
    }
}
