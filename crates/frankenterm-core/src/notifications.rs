//! Notification interface + shared payloads.
//!
//! Centralizes payload formatting and redaction before dispatching to
//! delivery backends (webhook, desktop, etc.).

use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// =============================================================================
// br-ft-wd0fc: notifications Mutex poison-recovery observability counter
// =============================================================================
//
// Pre-fix the 2 production lock-sites on notification cooldown
// state already used `unwrap_or_else(|e| e.into_inner())` for
// fail-soft poison recovery — correct but invisible. Same defect
// class as ft-ky7nf / ft-l65jg / ft-rln0q.
static NOTIFICATIONS_LOCK_POISONED_COUNT: AtomicU64 = AtomicU64::new(0);
static NOTIFICATIONS_CLOCK_ANOMALY_COUNT: AtomicU64 = AtomicU64::new(0);

/// Read the current count of recovered notification-cooldown
/// Mutex-poison events. Non-zero values mean a prior thread
/// panicked while holding the cooldown state lock; the
/// notification path continued (fail-soft) after recovering.
#[must_use]
pub fn notifications_lock_poisoned_count() -> u64 {
    NOTIFICATIONS_LOCK_POISONED_COUNT.load(Ordering::Relaxed)
}

/// Number of notification timestamp fallbacks caused by a host clock before
/// `UNIX_EPOCH`.
#[must_use]
pub fn notifications_clock_anomaly_count() -> u64 {
    NOTIFICATIONS_CLOCK_ANOMALY_COUNT.load(Ordering::Relaxed)
}

/// Test-only reset of the counter so tests don't observe
/// cross-test pollution.
#[cfg(test)]
pub fn reset_notifications_lock_poisoned_count_for_test() {
    NOTIFICATIONS_LOCK_POISONED_COUNT.store(0, Ordering::Relaxed);
}

#[cfg(test)]
fn reset_notifications_clock_anomaly_count_for_test() {
    NOTIFICATIONS_CLOCK_ANOMALY_COUNT.store(0, Ordering::Relaxed);
}

/// Recover a poisoned guard via [`std::sync::PoisonError::into_inner`]
/// and bump the `NOTIFICATIONS_LOCK_POISONED_COUNT` observability
/// counter on recovery. [ft-wd0fc]
fn record_poison_and_recover<T>(poison: std::sync::PoisonError<T>) -> T {
    NOTIFICATIONS_LOCK_POISONED_COUNT.fetch_add(1, Ordering::Relaxed);
    poison.into_inner()
}

fn record_notifications_clock_anomaly() {
    NOTIFICATIONS_CLOCK_ANOMALY_COUNT.fetch_add(1, Ordering::Relaxed);
}

use crate::event_templates::{RenderedEvent, render_event};
use crate::events::{
    Event, EventBus, EventSubscriber, NotificationGate, NotifyDecision, RecvError,
    event_identity_key,
};
use crate::patterns::Detection;
use crate::policy::Redactor;
use crate::runtime_async::LockAcquireError;
use crate::storage::{StorageHandle, StoredEvent};

fn notification_lock_error(error: LockAcquireError) -> crate::Error {
    use crate::error::RuntimeOperationSource;

    let source = match error {
        LockAcquireError::Cancelled => {
            RuntimeOperationSource::Cancelled("lock acquisition cancelled".to_string())
        }
        LockAcquireError::DeadlineExceeded => RuntimeOperationSource::DeadlineExceeded,
        LockAcquireError::PollQuotaExhausted => RuntimeOperationSource::PollQuotaExhausted,
        LockAcquireError::CostBudgetExhausted => RuntimeOperationSource::CostBudgetExhausted,
        LockAcquireError::ContextFailure => RuntimeOperationSource::ContextFailure,
        LockAcquireError::TimedOut { .. } => RuntimeOperationSource::LockTimedOut,
        LockAcquireError::Poisoned => RuntimeOperationSource::LockPoisoned,
        LockAcquireError::PolledAfterCompletion => RuntimeOperationSource::PolledAfterCompletion,
    };
    crate::Error::RuntimeOperation {
        operation: "notification.mute_store",
        source,
    }
}

/// Unified notification payload for all senders.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationPayload {
    /// Event type (rule_id).
    pub event_type: String,
    /// Pane where the event was detected.
    pub pane_id: u64,
    /// ISO 8601 timestamp.
    pub timestamp: String,
    /// Human-readable summary (redacted).
    pub summary: String,
    /// Longer description (redacted).
    pub description: String,
    /// Severity level (lowercase).
    pub severity: String,
    /// Agent type.
    pub agent_type: String,
    /// Confidence score 0.0-1.0.
    pub confidence: f64,
    /// Suggested quick-fix command (redacted), if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quick_fix: Option<String>,
    /// Number of similar events suppressed since the last notification.
    pub suppressed_since_last: u64,
}

impl NotificationPayload {
    /// Build a redacted payload from a detection and rendered template.
    #[must_use]
    pub fn from_detection(
        detection: &Detection,
        pane_id: u64,
        rendered: &RenderedEvent,
        suppressed_since_last: u64,
    ) -> Self {
        let redactor = Redactor::new();
        Self::from_detection_with_redactor(
            detection,
            pane_id,
            rendered,
            suppressed_since_last,
            &redactor,
        )
    }

    /// Build a redacted payload using a provided redactor (useful for tests).
    #[must_use]
    pub fn from_detection_with_redactor(
        detection: &Detection,
        pane_id: u64,
        rendered: &RenderedEvent,
        suppressed_since_last: u64,
        redactor: &Redactor,
    ) -> Self {
        let quick_fix = rendered
            .suggestions
            .first()
            .and_then(|s| s.command.clone())
            .map(|command| redact_text(redactor, &command));

        Self {
            event_type: detection.rule_id.clone(),
            pane_id,
            timestamp: now_iso8601(),
            summary: redact_text(redactor, &rendered.summary),
            description: redact_text(redactor, &rendered.description),
            severity: severity_str(detection),
            agent_type: detection.agent_type.to_string(),
            confidence: detection.confidence,
            quick_fix,
            suppressed_since_last,
        }
    }
}

fn redact_text(redactor: &Redactor, text: &str) -> String {
    let normalized = crate::output::normalize_terminal_text_for_redaction(text);
    redactor.redact(&normalized)
}

fn severity_str(detection: &Detection) -> String {
    match detection.severity {
        crate::patterns::Severity::Info => "info".to_string(),
        crate::patterns::Severity::Warning => "warning".to_string(),
        crate::patterns::Severity::Critical => "critical".to_string(),
    }
}

fn now_iso8601() -> String {
    let ts = epoch_secs_now();
    chrono::DateTime::from_timestamp(ts as i64, 0)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| format!("{ts}"))
}

fn epoch_secs_now() -> u64 {
    epoch_secs_from(SystemTime::now())
}

fn epoch_secs_from(now: SystemTime) -> u64 {
    match now.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs(),
        Err(err) => {
            record_notifications_clock_anomaly();
            tracing::warn!(
                target: "ft.notifications.clock",
                event = "notifications_clock_anomaly",
                pre_epoch_secs = err.duration().as_secs(),
                "system clock is before UNIX_EPOCH; notification timestamp falling back to 0 (ft-6opx5)"
            );
            0
        }
    }
}

fn epoch_ms_from(now: SystemTime) -> i64 {
    match now.duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_millis()).unwrap_or(0),
        Err(err) => {
            record_notifications_clock_anomaly();
            tracing::warn!(
                target: "ft.notifications.clock",
                event = "notifications_clock_anomaly",
                pre_epoch_secs = err.duration().as_secs(),
                "system clock is before UNIX_EPOCH; notification timestamp falling back to 0 (ft-6opx5)"
            );
            0
        }
    }
}

/// Record of a single delivery attempt for observability.
#[derive(Debug, Clone, Serialize)]
pub struct NotificationDeliveryRecord {
    /// Target name (endpoint, backend, etc.).
    pub target: String,
    /// Whether the delivery was accepted.
    pub accepted: bool,
    /// HTTP status code or equivalent (0 for non-HTTP senders).
    pub status_code: u16,
    /// Optional error message.
    pub error: Option<String>,
}

/// Delivery outcome for a notification sender.
#[derive(Debug, Clone, Serialize)]
pub struct NotificationDelivery {
    /// Sender name or identifier.
    pub sender: String,
    /// Whether the delivery succeeded.
    pub success: bool,
    /// Whether the delivery was rate limited.
    pub rate_limited: bool,
    /// Optional error message.
    pub error: Option<String>,
    /// Per-target delivery records (if any).
    pub records: Vec<NotificationDeliveryRecord>,
}

/// Async notification sender interface.
pub trait NotificationSender: Send + Sync {
    /// Sender identifier used in logs and delivery records.
    fn name(&self) -> &'static str;

    /// Send the notification payload.
    fn send<'a>(&'a self, payload: &'a NotificationPayload) -> NotificationFuture<'a>;

    /// Send the notification payload bound to the caller's asupersync
    /// capability context (ft-xbnl0.2.3 Cx-first trait extension).
    ///
    /// Default implementation delegates to [`send`](Self::send) which
    /// uses ambient Cx. Concrete implementations with a Cx-aware
    /// transport (e.g. webhook HTTP clients, SMTP senders) SHOULD
    /// override this method to propagate caller Cx through to the
    /// underlying cancellable I/O.
    ///
    /// The `cx` parameter lifetime matches the returned future so
    /// overrides can thread cx into async operations held by the
    /// future.
    fn send_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        payload: &'a NotificationPayload,
    ) -> NotificationFuture<'a> {
        self.send(payload)
    }
}

/// Notification future type.
pub type NotificationFuture<'a> = Pin<Box<dyn Future<Output = NotificationDelivery> + Send + 'a>>;

/// Rate-limited sender wrapper.
pub struct RateLimitedSender<S> {
    inner: S,
    min_interval: Duration,
    last_sent: Mutex<Option<Instant>>,
}

impl<S> RateLimitedSender<S> {
    /// Wrap a sender with a minimum interval between deliveries.
    #[must_use]
    pub fn new(inner: S, min_interval: Duration) -> Self {
        Self {
            inner,
            min_interval,
            last_sent: Mutex::new(None),
        }
    }

    /// Access the wrapped sender.
    #[must_use]
    pub fn inner(&self) -> &S {
        &self.inner
    }
}

impl<S> NotificationSender for RateLimitedSender<S>
where
    S: NotificationSender,
{
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn send<'a>(&'a self, payload: &'a NotificationPayload) -> NotificationFuture<'a> {
        let now = Instant::now();
        let mut guard = self
            .last_sent
            .lock()
            .unwrap_or_else(record_poison_and_recover);
        let within_window = guard
            .as_ref()
            .is_some_and(|last| now.duration_since(*last) < self.min_interval);

        if within_window {
            let delivery = NotificationDelivery {
                sender: self.name().to_string(),
                success: false,
                rate_limited: true,
                error: Some("rate_limited".to_string()),
                records: Vec::new(),
            };
            return Box::pin(async move { delivery });
        }

        *guard = Some(now);
        drop(guard);
        self.inner.send(payload)
    }

    /// ft-xbnl0.2.3: Cx-first send forwards through the wrapped
    /// sender's `send_with_cx`. Without this override the trait
    /// default would delegate to our `send()` which loses cx at the
    /// wrapper boundary.
    fn send_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        payload: &'a NotificationPayload,
    ) -> NotificationFuture<'a> {
        let now = Instant::now();
        let mut guard = self
            .last_sent
            .lock()
            .unwrap_or_else(record_poison_and_recover);
        let within_window = guard
            .as_ref()
            .is_some_and(|last| now.duration_since(*last) < self.min_interval);

        if within_window {
            let delivery = NotificationDelivery {
                sender: self.name().to_string(),
                success: false,
                rate_limited: true,
                error: Some("rate_limited".to_string()),
                records: Vec::new(),
            };
            return Box::pin(async move { delivery });
        }

        *guard = Some(now);
        drop(guard);
        self.inner.send_with_cx(cx, payload)
    }
}

/// Outcome of attempting to notify about a detection.
#[derive(Debug, Clone)]
pub struct NotificationOutcome {
    /// Gate decision (send / filtered / deduped / throttled).
    pub decision: NotifyDecision,
    /// Delivery results per sender (empty if not sent).
    pub deliveries: Vec<NotificationDelivery>,
}

/// Notification pipeline that gates and fans out deliveries.
pub struct NotificationPipeline {
    gate: NotificationGate,
    senders: Vec<Box<dyn NotificationSender>>,
    mute_store: Option<Arc<crate::runtime_async::RwLock<StorageHandle>>>,
    /// Standalone callers retain the built-in policy. A storage-backed pipeline
    /// uses that handle's immutable workspace policy for each delivery.
    fallback_redactor: Redactor,
}

impl NotificationPipeline {
    /// Create a pipeline with a gate and sender list.
    #[must_use]
    pub fn new(gate: NotificationGate, senders: Vec<Box<dyn NotificationSender>>) -> Self {
        Self {
            gate,
            senders,
            mute_store: None,
            fallback_redactor: Redactor::new(),
        }
    }

    /// Create a pipeline with persistent mutes and the storage handle's
    /// configured redaction policy. Filtering and deduplication still use the
    /// original event identity; only the outgoing presentation is redacted.
    #[must_use]
    pub fn with_mute_store(
        gate: NotificationGate,
        senders: Vec<Box<dyn NotificationSender>>,
        storage: Arc<crate::runtime_async::RwLock<StorageHandle>>,
    ) -> Self {
        Self {
            gate,
            senders,
            mute_store: Some(storage),
            fallback_redactor: Redactor::new(),
        }
    }

    /// Number of active senders in this pipeline.
    #[must_use]
    pub fn sender_count(&self) -> usize {
        self.senders.len()
    }

    /// Gate and dispatch a detection event.
    ///
    /// # Errors
    ///
    /// Returns a typed runtime error if the mute-store lock cannot be acquired,
    /// or propagates a storage cancellation/backend error from the mute query.
    pub async fn handle_detection(
        &mut self,
        detection: &Detection,
        pane_id: u64,
        pane_uuid: Option<&str>,
        event_id: Option<i64>,
    ) -> crate::Result<NotificationOutcome> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.handle_detection_with_cx(&cx, detection, pane_id, pane_uuid, event_id)
            .await
    }

    /// Gate and dispatch a detection event, bound to the caller's
    /// asupersync capability context (ft-xbnl0.2.3 Cx-first entry
    /// point).
    ///
    /// The internal `mute_store` RwLock acquire uses `read_with_cx(cx)`
    /// (the primitive from tick 9) so a caller-cancelled mute-check
    /// propagates cleanly through the lock wait. The storage handle is
    /// cloned before the DB read so the RwLock guard is not held across
    /// storage I/O.
    ///
    /// # Errors
    ///
    /// Returns a typed runtime error if the mute-store lock cannot be acquired,
    /// or propagates a storage cancellation/backend error from the mute query.
    pub async fn handle_detection_with_cx(
        &mut self,
        cx: &crate::cx::Cx,
        detection: &Detection,
        pane_id: u64,
        pane_uuid: Option<&str>,
        event_id: Option<i64>,
    ) -> crate::Result<NotificationOutcome> {
        let storage_handle = if let Some(storage) = &self.mute_store {
            let identity_key = event_identity_key(detection, pane_id, pane_uuid);
            let now_ms = now_epoch_ms();
            let storage_handle = storage
                .read_with_cx(cx)
                .await
                .map_err(notification_lock_error)?
                .clone();
            let muted = storage_handle
                .is_event_muted_with_cx(cx, &identity_key, now_ms)
                .await?;
            if muted {
                return Ok(NotificationOutcome {
                    decision: NotifyDecision::Filtered,
                    deliveries: Vec::new(),
                });
            }
            Some(storage_handle)
        } else {
            None
        };

        let decision = self.gate.should_notify(detection, pane_id, pane_uuid);
        Ok(match decision {
            NotifyDecision::Send {
                suppressed_since_last,
            } => {
                let redactor = storage_handle
                    .as_ref()
                    .map_or(&self.fallback_redactor, StorageHandle::redactor);
                let rendered = render_detection(detection, pane_id, event_id, redactor);
                let payload = NotificationPayload::from_detection_with_redactor(
                    detection,
                    pane_id,
                    &rendered,
                    suppressed_since_last,
                    redactor,
                );
                // ft-xbnl0.2.3: thread caller cx through each sender so
                // Cx-aware transports (webhooks, SMTP, etc.) respect
                // outer-scope cancellation.
                let deliveries = self.dispatch_payload_with_cx(cx, &payload).await;
                NotificationOutcome {
                    decision,
                    deliveries,
                }
            }
            _ => NotificationOutcome {
                decision,
                deliveries: Vec::new(),
            },
        })
    }

    /// Cx-first payload dispatch (ft-xbnl0.2.3). Threads caller cx
    /// through `NotificationSender::send_with_cx` so each sender's
    /// cancellable I/O honors caller cancellation. The
    /// `handle_detection_with_cx` path uses this helper.
    async fn dispatch_payload_with_cx(
        &self,
        cx: &crate::cx::Cx,
        payload: &NotificationPayload,
    ) -> Vec<NotificationDelivery> {
        // Channels are independent. Deliver to all of them at once so one
        // stalled transport (an unreachable SMTP relay or webhook waiting out
        // its timeout) cannot hold back another channel for this payload.
        // Watcher subscriptions additionally use NotificationService to isolate
        // subsequent events. Results keep sender order.
        futures::future::join_all(
            self.senders
                .iter()
                .map(|sender| sender.send_with_cx(cx, payload)),
        )
        .await
    }
}

/// Owns one bounded detection subscription and delivery loop per sender.
///
/// A slow transport can exhaust only its own `EventBus` backlog. Other channels
/// continue receiving later detections without waiting for that transport's
/// timeout. Every channel uses the same filtering, deduplication and cooldown
/// policy, with independent counters and delivery clocks. Persistent mutes and
/// configured redaction are checked by each pipeline immediately before send.
///
/// Subscriptions are created synchronously, before the watcher starts capture.
/// The service polls a fixed number of owned futures, never a detached task per
/// event. Cancellation or dropping the service drops all in-flight deliveries
/// and subscriptions; it does not retry possibly completed external effects.
pub struct NotificationService {
    channels: Vec<NotificationChannel>,
}

struct NotificationChannel {
    name: &'static str,
    pipeline: NotificationPipeline,
    subscriber: EventSubscriber,
}

impl NotificationService {
    /// Subscribe every sender using a fresh gate with the same operator policy.
    #[must_use]
    pub fn new(
        mut gate_factory: impl FnMut() -> NotificationGate,
        senders: Vec<Box<dyn NotificationSender>>,
        mute_store: Option<Arc<crate::runtime_async::RwLock<StorageHandle>>>,
        event_bus: &EventBus,
    ) -> Self {
        let channels = senders
            .into_iter()
            .map(|sender| {
                let name = sender.name();
                let pipeline = if let Some(storage) = &mute_store {
                    NotificationPipeline::with_mute_store(
                        gate_factory(),
                        vec![sender],
                        Arc::clone(storage),
                    )
                } else {
                    NotificationPipeline::new(gate_factory(), vec![sender])
                };
                NotificationChannel {
                    name,
                    pipeline,
                    subscriber: event_bus.subscribe_detections(),
                }
            })
            .collect();
        Self { channels }
    }

    /// Deliver until the bus closes or the caller cancels the service.
    ///
    /// Each channel retains at most one in-flight send, plus the existing
    /// bounded `EventBus` backlog. A full backlog reports that channel's exact
    /// missed count; it never produces a fabricated delivery acknowledgement.
    pub async fn run_with_cx(self, cx: &crate::cx::Cx) {
        let channels = self
            .channels
            .into_iter()
            .map(|channel| channel.run_with_cx(cx));
        // This outer owner also interrupts a custom sender whose default
        // send_with_cx implementation does not itself observe cancellation.
        let _ =
            crate::runtime_async::until_cancelled(cx, futures::future::join_all(channels)).await;
    }
}

impl NotificationChannel {
    async fn run_with_cx(mut self, cx: &crate::cx::Cx) {
        tracing::info!(sender = self.name, "Notification channel started");
        loop {
            // Ready backlogs and fast senders must yield so every channel,
            // including cancellation and delayed deliveries, gets polled.
            if crate::runtime_async::task::yield_now_with_cx(cx)
                .await
                .is_err()
            {
                break;
            }
            match self.subscriber.recv_cx(cx).await {
                Ok(Event::PatternDetected {
                    pane_id,
                    pane_uuid,
                    detection,
                    event_id,
                }) => {
                    let outcome = match self
                        .pipeline
                        .handle_detection_with_cx(
                            cx,
                            &detection,
                            pane_id,
                            pane_uuid.as_deref(),
                            event_id,
                        )
                        .await
                    {
                        Ok(outcome) => outcome,
                        Err(error) => {
                            if matches!(
                                &error,
                                crate::Error::Cancelled(_)
                                    | crate::Error::RuntimeOperation {
                                        source: crate::error::RuntimeOperationSource::Cancelled(_),
                                        ..
                                    }
                            ) {
                                break;
                            }
                            tracing::warn!(
                                sender = self.name,
                                pane_id,
                                rule_id = %detection.rule_id,
                                %error,
                                "Notification channel mute check failed"
                            );
                            continue;
                        }
                    };
                    match outcome.decision {
                        NotifyDecision::Send {
                            suppressed_since_last,
                        } => {
                            for delivery in outcome.deliveries {
                                if delivery.success {
                                    tracing::info!(
                                        sender = self.name,
                                        pane_id,
                                        rule_id = %detection.rule_id,
                                        suppressed_since_last,
                                        "Notification delivered"
                                    );
                                } else if delivery.rate_limited {
                                    tracing::debug!(
                                        sender = self.name,
                                        pane_id,
                                        rule_id = %detection.rule_id,
                                        "Notification rate limited"
                                    );
                                } else {
                                    tracing::warn!(
                                        sender = self.name,
                                        pane_id,
                                        rule_id = %detection.rule_id,
                                        error = ?delivery.error,
                                        "Notification delivery failed"
                                    );
                                }
                            }
                        }
                        NotifyDecision::Filtered => tracing::debug!(
                            sender = self.name,
                            pane_id,
                            rule_id = %detection.rule_id,
                            "Notification filtered"
                        ),
                        NotifyDecision::Deduplicated { suppressed_count } => tracing::debug!(
                            sender = self.name,
                            pane_id,
                            rule_id = %detection.rule_id,
                            suppressed = suppressed_count,
                            "Notification deduplicated"
                        ),
                        NotifyDecision::Throttled { total_suppressed } => tracing::debug!(
                            sender = self.name,
                            pane_id,
                            rule_id = %detection.rule_id,
                            suppressed = total_suppressed,
                            "Notification throttled"
                        ),
                    }
                }
                Ok(_) => {}
                Err(RecvError::Lagged { missed_count }) => tracing::warn!(
                    sender = self.name,
                    missed = missed_count,
                    "Notification channel lagged; detections were not delivered"
                ),
                Err(RecvError::Closed | RecvError::Cancelled) => break,
            }
        }
        tracing::info!(sender = self.name, "Notification channel stopped");
    }
}

fn render_detection(
    detection: &Detection,
    pane_id: u64,
    event_id: Option<i64>,
    redactor: &Redactor,
) -> RenderedEvent {
    let event = StoredEvent {
        id: event_id.unwrap_or(0),
        pane_id,
        rule_id: detection.rule_id.clone(),
        agent_type: detection.agent_type.to_string(),
        event_type: detection.event_type.clone(),
        severity: severity_str(detection),
        confidence: detection.confidence,
        extracted: Some(detection.extracted.clone()),
        matched_text: Some(detection.matched_text.clone()),
        segment_id: None,
        detected_at: now_epoch_ms(),
        dedupe_key: None,
        handled_at: None,
        handled_by_workflow_id: None,
        handled_status: None,
    };

    // Templates can stringify nested extracted values. Scrub their raw string
    // leaves before JSON encoding hides terminal controls behind escape text;
    // the completed payload is normalized and redacted again before dispatch.
    render_event(&crate::export::redact_event(event, redactor))
}

fn now_epoch_ms() -> i64 {
    epoch_ms_from(SystemTime::now())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{EventFilter, NotificationGate};
    use crate::patterns::{AgentType, Severity};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn run_async_test<F>(future: F)
    where
        F: std::future::Future<Output = ()>,
    {
        use crate::runtime_async::CompatRuntime;
        let runtime = crate::runtime_async::RuntimeBuilder::current_thread()
            .enable_all()
            .build()
            .expect("failed to build notifications test runtime");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(future);
        }));
        crate::runtime_async::test_support::finish_test_runtime(runtime, result);
    }

    #[test]
    fn notification_lock_errors_preserve_finite_failure_identity() {
        use crate::error::RuntimeOperationSource;

        let cases = [
            (
                LockAcquireError::Cancelled,
                RuntimeOperationSource::Cancelled("lock acquisition cancelled".to_string()),
            ),
            (
                LockAcquireError::DeadlineExceeded,
                RuntimeOperationSource::DeadlineExceeded,
            ),
            (
                LockAcquireError::PollQuotaExhausted,
                RuntimeOperationSource::PollQuotaExhausted,
            ),
            (
                LockAcquireError::CostBudgetExhausted,
                RuntimeOperationSource::CostBudgetExhausted,
            ),
            (
                LockAcquireError::ContextFailure,
                RuntimeOperationSource::ContextFailure,
            ),
            (
                LockAcquireError::TimedOut { deadline_nanos: 73 },
                RuntimeOperationSource::LockTimedOut,
            ),
            (
                LockAcquireError::Poisoned,
                RuntimeOperationSource::LockPoisoned,
            ),
            (
                LockAcquireError::PolledAfterCompletion,
                RuntimeOperationSource::PolledAfterCompletion,
            ),
        ];

        for (lock_error, expected_source) in cases {
            match notification_lock_error(lock_error) {
                crate::Error::RuntimeOperation { operation, source } => {
                    assert_eq!(operation, "notification.mute_store");
                    assert_eq!(source, expected_source);
                }
                other => panic!("expected RuntimeOperation, got {other:?}"),
            }
        }
    }

    fn test_detection() -> Detection {
        Detection {
            rule_id: "core.codex:usage_reached".to_string(),
            agent_type: AgentType::Codex,
            event_type: "usage_reached".to_string(),
            severity: Severity::Warning,
            confidence: 0.95,
            extracted: serde_json::json!({}),
            matched_text: "Rate limit exceeded".to_string(),
            span: (0, 19),
        }
    }

    fn test_rendered() -> RenderedEvent {
        RenderedEvent {
            summary: "My API key is sk-abc123456789012345678901234567890123456789012345678901"
                .to_string(),
            description: "Key: sk-abc123456789012345678901234567890123456789012345678901".to_string(),
            suggestions: vec![crate::event_templates::Suggestion {
                text: "Use API key".to_string(),
                command: Some(
                    "export OPENAI_API_KEY=sk-abc123456789012345678901234567890123456789012345678901"
                        .to_string(),
                ),
                doc_link: None,
            }],
            severity: Severity::Warning,
        }
    }

    #[test]
    fn payload_redacts_sensitive_fields() {
        let payload =
            NotificationPayload::from_detection(&test_detection(), 3, &test_rendered(), 0);
        assert!(!payload.summary.contains("sk-abc"));
        assert!(!payload.description.contains("sk-abc"));
        assert!(payload.quick_fix.is_some());
        assert!(!payload.quick_fix.unwrap().contains("sk-abc"));
    }

    const WORKSPACE_NOTIFICATION_CANARY: &str = "warehouse-notification-secret";
    const WORKSPACE_NOTIFICATION_SPLIT: &str = "warehouse-notifi\x1b[31mcation-secret\x1b[0m";

    fn notification_policy(placeholder: &str) -> crate::config::RedactionConfig {
        crate::config::RedactionConfig {
            patterns: vec![WORKSPACE_NOTIFICATION_CANARY.to_string()],
            placeholder: placeholder.to_string(),
            ..Default::default()
        }
    }

    fn workspace_notification_detection() -> Detection {
        let mut detection = test_detection();
        detection.rule_id = "saved_search.alert".to_string();
        detection.event_type = "saved_search.alert".to_string();
        detection.extracted = serde_json::json!({
            "search_name": format!("visible {WORKSPACE_NOTIFICATION_SPLIT}"),
            "query": {
                "nested": [{"value": WORKSPACE_NOTIFICATION_SPLIT}],
                "plain": "visible"
            },
            "scope": "pane 7",
            "match_count": 1,
            "snippet": WORKSPACE_NOTIFICATION_SPLIT
        });
        detection
    }

    #[test]
    fn payload_normalizes_controls_before_builtin_and_custom_redaction() {
        let redactor = notification_policy("[PRIVATE]").build_redactor().unwrap();
        assert_eq!(
            Redactor::new().redact(WORKSPACE_NOTIFICATION_CANARY),
            WORKSPACE_NOTIFICATION_CANARY,
            "this fixture must exercise an operator-defined pattern"
        );
        let key = "sk-\x1b[31mabc123456789012345678901234567890123456789012345678901";
        let text = format!("visible {WORKSPACE_NOTIFICATION_SPLIT} {key}");
        let rendered = RenderedEvent {
            summary: text.clone(),
            description: text.clone(),
            suggestions: vec![crate::event_templates::Suggestion::with_command(
                "Inspect", text,
            )],
            severity: Severity::Warning,
        };
        let payload = NotificationPayload::from_detection_with_redactor(
            &test_detection(),
            7,
            &rendered,
            3,
            &redactor,
        );
        for field in [
            payload.summary.as_str(),
            payload.description.as_str(),
            payload.quick_fix.as_deref().unwrap(),
        ] {
            assert!(field.contains("visible"));
            assert!(field.contains("[PRIVATE]"));
            assert!(!field.contains("warehouse"));
            assert!(!field.contains("sk-"));
            assert!(!field.contains('\x1b'));
        }
        assert_eq!(payload.event_type, "core.codex:usage_reached");
        assert_eq!(payload.pane_id, 7);
        assert_eq!(payload.suppressed_since_last, 3);
    }

    #[test]
    fn notification_templates_scrub_nested_strings_before_json_encoding() {
        let detection = workspace_notification_detection();
        let redactor = notification_policy("[WORKSPACE]").build_redactor().unwrap();
        let rendered = render_detection(&detection, 7, Some(42), &redactor);
        let payload = NotificationPayload::from_detection_with_redactor(
            &detection, 7, &rendered, 0, &redactor,
        );
        let serialized = serde_json::to_string(&payload).unwrap();
        assert!(payload.summary.contains("[WORKSPACE]"));
        assert!(payload.description.contains("[WORKSPACE]"));
        assert!(
            payload
                .quick_fix
                .as_deref()
                .unwrap()
                .contains("[WORKSPACE]")
        );
        assert!(payload.description.contains("nested"));
        assert!(payload.description.contains("visible"));
        assert!(!serialized.contains("warehouse"));
        assert!(!serialized.contains("\\u001b"));
        assert_eq!(payload.event_type, detection.rule_id);
        assert_eq!(payload.agent_type, "codex");
        assert_eq!(payload.severity, "warning");
        assert_eq!(payload.confidence, detection.confidence);
        assert_eq!(
            detection.extracted["snippet"].as_str(),
            Some(WORKSPACE_NOTIFICATION_SPLIT),
            "outgoing redaction must not change the event used for identity and gating"
        );
    }

    #[test]
    fn storage_backed_notification_pipelines_use_independent_workspace_policies() {
        run_async_test(async {
            let alpha_dir = tempfile::tempdir().unwrap();
            let beta_dir = tempfile::tempdir().unwrap();
            let alpha = StorageHandle::with_config(
                alpha_dir.path().join("alpha.db").to_str().unwrap(),
                crate::storage::StorageConfig {
                    redaction_config: notification_policy("[ALPHA]"),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let beta = StorageHandle::with_config(
                beta_dir.path().join("beta.db").to_str().unwrap(),
                crate::storage::StorageConfig {
                    redaction_config: notification_policy("[BETA]"),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let gate = || {
                NotificationGate::from_config(
                    EventFilter::allow_all(),
                    Duration::from_secs(60),
                    Duration::from_secs(60),
                )
            };
            let sent = Arc::new(Mutex::new(Vec::new()));
            let mut alpha_pipeline = NotificationPipeline::with_mute_store(
                gate(),
                vec![Box::new(MockSender::new("alpha", Arc::clone(&sent)))],
                Arc::new(crate::runtime_async::RwLock::new(alpha.clone())),
            );
            let mut beta_pipeline = NotificationPipeline::with_mute_store(
                gate(),
                vec![Box::new(MockSender::new("beta", Arc::clone(&sent)))],
                Arc::new(crate::runtime_async::RwLock::new(beta.clone())),
            );
            let detection = workspace_notification_detection();
            let cx = crate::cx::for_request();
            for (index, marker) in ["[ALPHA]", "[BETA]", "[ALPHA]"].into_iter().enumerate() {
                let pipeline = if index == 1 {
                    &mut beta_pipeline
                } else {
                    &mut alpha_pipeline
                };
                let pane_id = u64::try_from(index).unwrap() + 7;
                let outcome = pipeline
                    .handle_detection_with_cx(&cx, &detection, pane_id, None, Some(42))
                    .await
                    .unwrap();
                assert!(matches!(outcome.decision, NotifyDecision::Send { .. }));
                assert!(outcome.deliveries[0].success);
                let payload = sent.lock().unwrap().last().unwrap().clone();
                assert_eq!(payload.pane_id, pane_id);
                assert_eq!(payload.event_type, detection.rule_id);
                assert!(payload.summary.contains(marker));
                assert!(payload.description.contains(marker));
                assert!(payload.quick_fix.as_deref().unwrap().contains(marker));
                let serialized = serde_json::to_string(&payload).unwrap();
                assert!(!serialized.contains("warehouse"));
                assert!(!serialized.contains("\\u001b"));
                assert!(matches!(
                    pipeline
                        .handle_detection_with_cx(&cx, &detection, pane_id, None, Some(43))
                        .await
                        .unwrap()
                        .decision,
                    NotifyDecision::Deduplicated { .. }
                ));
            }
            assert_eq!(sent.lock().unwrap().len(), 3);
            alpha.shutdown().await.unwrap();
            beta.shutdown().await.unwrap();
        });
    }

    #[derive(Clone)]
    struct MockSender {
        name: &'static str,
        sent: Arc<Mutex<Vec<NotificationPayload>>>,
        /// Separate bucket populated only by `send_with_cx`. Lets tests
        /// distinguish the Cx-first delivery path from the ambient
        /// `send` fallback — without this, the default trait impl
        /// `send_with_cx → send` would be indistinguishable from a
        /// Cx-aware override at the MockSender level.
        cx_sent: Arc<Mutex<Vec<NotificationPayload>>>,
    }

    impl MockSender {
        fn new(name: &'static str, sent: Arc<Mutex<Vec<NotificationPayload>>>) -> Self {
            Self {
                name,
                cx_sent: Arc::clone(&sent),
                sent,
            }
        }

        fn with_cx_sent(
            name: &'static str,
            sent: Arc<Mutex<Vec<NotificationPayload>>>,
            cx_sent: Arc<Mutex<Vec<NotificationPayload>>>,
        ) -> Self {
            Self {
                name,
                sent,
                cx_sent,
            }
        }
    }

    impl NotificationSender for MockSender {
        fn name(&self) -> &'static str {
            self.name
        }

        fn send<'a>(&'a self, payload: &'a NotificationPayload) -> NotificationFuture<'a> {
            let sent = Arc::clone(&self.sent);
            let payload = payload.clone();
            Box::pin(async move {
                let mut guard = sent.lock().unwrap_or_else(record_poison_and_recover);
                guard.push(payload);
                NotificationDelivery {
                    sender: "mock".to_string(),
                    success: true,
                    rate_limited: false,
                    error: None,
                    records: Vec::new(),
                }
            })
        }

        /// Cx-first override. Records into a separate bucket so tests
        /// can assert which path (`send` vs `send_with_cx`) the caller
        /// took. Without this override, the `NotificationSender` trait
        /// default would delegate to `send`, making the two paths
        /// indistinguishable at the MockSender boundary.
        fn send_with_cx<'a>(
            &'a self,
            _cx: &'a crate::cx::Cx,
            payload: &'a NotificationPayload,
        ) -> NotificationFuture<'a> {
            let cx_sent = Arc::clone(&self.cx_sent);
            let payload = payload.clone();
            Box::pin(async move {
                let mut guard = cx_sent.lock().unwrap_or_else(record_poison_and_recover);
                guard.push(payload);
                NotificationDelivery {
                    sender: "mock".to_string(),
                    success: true,
                    rate_limited: false,
                    error: None,
                    records: Vec::new(),
                }
            })
        }
    }

    #[derive(Default)]
    struct HeldDeliveryState {
        released: std::sync::atomic::AtomicBool,
        active: std::sync::atomic::AtomicUsize,
        dropped: AtomicU64,
        sent: Mutex<Vec<u64>>,
        waker: Mutex<Option<std::task::Waker>>,
    }

    impl HeldDeliveryState {
        fn release(&self) {
            self.released.store(true, Ordering::Release);
            if let Some(waker) = self.waker.lock().unwrap().take() {
                waker.wake();
            }
        }
    }

    struct ActiveDelivery(Arc<HeldDeliveryState>);

    impl Drop for ActiveDelivery {
        fn drop(&mut self) {
            self.0.active.fetch_sub(1, Ordering::AcqRel);
            self.0.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Deliberately ignores `Cx`, so the service must own cancellation of its
    /// in-flight future even for a sender using the trait's default method.
    struct HeldSender(Arc<HeldDeliveryState>);

    impl NotificationSender for HeldSender {
        fn name(&self) -> &'static str {
            "held"
        }

        fn send<'a>(&'a self, payload: &'a NotificationPayload) -> NotificationFuture<'a> {
            Box::pin(async move {
                self.0.active.fetch_add(1, Ordering::AcqRel);
                let _active = ActiveDelivery(Arc::clone(&self.0));
                futures::future::poll_fn(|task| {
                    let mut waker = self.0.waker.lock().unwrap();
                    if self.0.released.load(Ordering::Acquire) {
                        std::task::Poll::Ready(())
                    } else {
                        *waker = Some(task.waker().clone());
                        std::task::Poll::Pending
                    }
                })
                .await;
                self.0.sent.lock().unwrap().push(payload.pane_id);
                NotificationDelivery {
                    sender: self.name().to_string(),
                    success: true,
                    rate_limited: false,
                    error: None,
                    records: Vec::new(),
                }
            })
        }
    }

    fn service_gate() -> NotificationGate {
        NotificationGate::from_config(
            EventFilter::allow_all(),
            Duration::from_secs(60),
            Duration::from_secs(60),
        )
    }

    fn service_detection(pane_id: u64) -> Event {
        Event::PatternDetected {
            pane_id,
            pane_uuid: Some(format!("capture-{pane_id}")),
            detection: test_detection(),
            event_id: None,
        }
    }

    async fn wait_service_turns(mut condition: impl FnMut() -> bool) {
        for _ in 0..128 {
            if condition() {
                return;
            }
            crate::runtime_async::yield_now().await;
        }
        assert!(
            condition(),
            "notification service did not make bounded progress"
        );
    }

    #[test]
    fn service_delivers_later_events_while_another_channel_is_stalled() {
        run_async_test(async {
            let bus = EventBus::new(8);
            let held = Arc::new(HeldDeliveryState::default());
            let fast_sent = Arc::new(Mutex::new(Vec::new()));
            let service = NotificationService::new(
                service_gate,
                vec![
                    Box::new(HeldSender(Arc::clone(&held))),
                    Box::new(MockSender::new("fast", Arc::clone(&fast_sent))),
                ],
                None,
                &bus,
            );
            // Subscriptions must exist before the service is first polled.
            assert_eq!(bus.subscriber_count(), 2);
            assert_eq!(bus.publish(service_detection(7)), 2);
            let cx = crate::cx::for_testing();
            futures::join!(service.run_with_cx(&cx), async {
                wait_service_turns(|| {
                    held.active.load(Ordering::Acquire) == 1 && fast_sent.lock().unwrap().len() == 1
                })
                .await;
                // A duplicate remains suppressed independently for both
                // channels; a distinct later event must reach the fast one.
                assert_eq!(bus.publish(service_detection(7)), 2);
                assert_eq!(bus.publish(service_detection(8)), 2);
                wait_service_turns(|| fast_sent.lock().unwrap().len() == 2).await;
                assert!(held.sent.lock().unwrap().is_empty());
                assert_eq!(held.active.load(Ordering::Acquire), 1);
                held.release();
                wait_service_turns(|| held.sent.lock().unwrap().len() == 2).await;
                cx.cancel_with(
                    crate::outcome::CancelKind::User,
                    Some("service test complete"),
                );
            });
            assert_eq!(*held.sent.lock().unwrap(), [7, 8]);
            assert_eq!(
                fast_sent
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|payload| payload.pane_id)
                    .collect::<Vec<_>>(),
                [7, 8]
            );
            assert_eq!(held.active.load(Ordering::Acquire), 0);
            assert_eq!(bus.subscriber_count(), 0);
        });
    }

    #[test]
    fn service_slow_channel_overflow_does_not_drop_healthy_channel_events() {
        run_async_test(async {
            let bus = EventBus::new(2);
            let held = Arc::new(HeldDeliveryState::default());
            let fast_sent = Arc::new(Mutex::new(Vec::new()));
            let service = NotificationService::new(
                service_gate,
                vec![
                    Box::new(HeldSender(Arc::clone(&held))),
                    Box::new(MockSender::new("fast", Arc::clone(&fast_sent))),
                ],
                None,
                &bus,
            );
            let cx = crate::cx::for_testing();
            assert_eq!(bus.publish(service_detection(1)), 2);
            futures::join!(service.run_with_cx(&cx), async {
                wait_service_turns(|| {
                    held.active.load(Ordering::Acquire) == 1 && fast_sent.lock().unwrap().len() == 1
                })
                .await;
                for pane_id in 2..=6 {
                    assert_eq!(bus.publish(service_detection(pane_id)), 2);
                    wait_service_turns(|| {
                        fast_sent.lock().unwrap().len() == usize::try_from(pane_id).unwrap()
                    })
                    .await;
                }
                assert!(held.sent.lock().unwrap().is_empty());
                held.release();
                wait_service_turns(|| held.sent.lock().unwrap().len() == 3).await;
                cx.cancel_with(
                    crate::outcome::CancelKind::User,
                    Some("overflow test complete"),
                );
            });
            assert_eq!(*held.sent.lock().unwrap(), [1, 5, 6]);
            assert_eq!(
                fast_sent
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|payload| payload.pane_id)
                    .collect::<Vec<_>>(),
                [1, 2, 3, 4, 5, 6]
            );
            assert!(bus.metrics().snapshot().subscriber_lag_events >= 3);
            assert_eq!(bus.subscriber_count(), 0);
        });
    }

    #[test]
    fn service_cancellation_and_owner_drop_retire_every_in_flight_send() {
        run_async_test(async {
            for cancel in [true, false] {
                let bus = EventBus::new(2);
                let first = Arc::new(HeldDeliveryState::default());
                let second = Arc::new(HeldDeliveryState::default());
                let service = NotificationService::new(
                    service_gate,
                    vec![
                        Box::new(HeldSender(Arc::clone(&first))),
                        Box::new(HeldSender(Arc::clone(&second))),
                    ],
                    None,
                    &bus,
                );
                let cx = crate::cx::for_testing();
                assert_eq!(bus.publish(service_detection(7)), 2);
                let owner = Box::pin(service.run_with_cx(&cx));
                let started = Box::pin(wait_service_turns(|| {
                    first.active.load(Ordering::Acquire) == 1
                        && second.active.load(Ordering::Acquire) == 1
                }));
                let owner = match futures::future::select(owner, started).await {
                    futures::future::Either::Right(((), owner)) => owner,
                    futures::future::Either::Left(_) => {
                        panic!("live channels must remain owned while their sends are pending")
                    }
                };
                if cancel {
                    cx.cancel_with(crate::outcome::CancelKind::User, Some("cancel held sends"));
                    let deadline = Box::pin(async {
                        for _ in 0..128 {
                            crate::runtime_async::yield_now().await;
                        }
                    });
                    assert!(
                        matches!(
                            futures::future::select(owner, deadline).await,
                            futures::future::Either::Left(((), _))
                        ),
                        "cancellation must retire Cx-ignoring senders within bounded turns"
                    );
                } else {
                    drop(owner);
                }
                for state in [&first, &second] {
                    assert_eq!(state.active.load(Ordering::Acquire), 0);
                    assert_eq!(state.dropped.load(Ordering::Relaxed), 1);
                    assert!(state.sent.lock().unwrap().is_empty());
                }
                assert_eq!(bus.subscriber_count(), 0);
            }
        });
    }

    #[test]
    fn pipeline_sends_when_gate_allows() {
        run_async_test(async {
            let filter = EventFilter::allow_all();
            let gate = NotificationGate::from_config(
                filter,
                Duration::from_secs(60),
                Duration::from_secs(60),
            );
            let sent = Arc::new(Mutex::new(Vec::new()));
            let sender = MockSender::new("mock", Arc::clone(&sent));
            let mut pipeline = NotificationPipeline::new(gate, vec![Box::new(sender)]);

            let outcome = pipeline
                .handle_detection(&test_detection(), 7, None, Some(42))
                .await
                .expect("notification pipeline");

            assert!(matches!(outcome.decision, NotifyDecision::Send { .. }));
            assert_eq!(outcome.deliveries.len(), 1);
            assert_eq!(sent.lock().unwrap().len(), 1);
        });
    }

    #[test]
    fn pipeline_filters_events() {
        run_async_test(async {
            let include: Vec<String> = Vec::new();
            let exclude = vec!["core.*".to_string()];
            let agent_types: Vec<String> = Vec::new();
            let filter = EventFilter::from_config(&include, &exclude, None, &agent_types);
            let gate = NotificationGate::from_config(
                filter,
                Duration::from_secs(60),
                Duration::from_secs(60),
            );
            let sent = Arc::new(Mutex::new(Vec::new()));
            let sender = MockSender::new("mock", Arc::clone(&sent));
            let mut pipeline = NotificationPipeline::new(gate, vec![Box::new(sender)]);

            let outcome = pipeline
                .handle_detection(&test_detection(), 7, None, None)
                .await
                .expect("notification pipeline");

            assert!(matches!(outcome.decision, NotifyDecision::Filtered));
            assert!(outcome.deliveries.is_empty());
            assert!(sent.lock().unwrap().is_empty());
        });
    }

    #[test]
    fn pipeline_deduplicates_repeated_events() {
        run_async_test(async {
            let filter = EventFilter::allow_all();
            let gate = NotificationGate::from_config(
                filter,
                Duration::from_secs(300),
                Duration::from_secs(60),
            );
            let sent = Arc::new(Mutex::new(Vec::new()));
            let sender = MockSender::new("mock", Arc::clone(&sent));
            let mut pipeline = NotificationPipeline::new(gate, vec![Box::new(sender)]);

            let _ = pipeline
                .handle_detection(&test_detection(), 7, None, None)
                .await
                .expect("notification pipeline");
            let outcome = pipeline
                .handle_detection(&test_detection(), 7, None, None)
                .await
                .expect("notification pipeline");

            assert!(matches!(
                outcome.decision,
                NotifyDecision::Deduplicated { .. }
            ));
            assert_eq!(sent.lock().unwrap().len(), 1);
        });
    }

    // ========================================================================
    // Redaction tests (bd-wolc)
    // ========================================================================

    #[test]
    fn payload_redacts_openai_key_in_summary() {
        let detection = test_detection();
        let rendered = RenderedEvent {
            summary: "Token: sk-abc123456789012345678901234567890123456789012345678901".to_string(),
            description: "No secrets here".to_string(),
            suggestions: vec![],
            severity: Severity::Warning,
        };
        let payload = NotificationPayload::from_detection(&detection, 1, &rendered, 0);
        assert!(
            !payload.summary.contains("sk-abc"),
            "OpenAI key should be redacted from summary"
        );
        assert!(
            payload.summary.contains("[REDACTED]"),
            "should contain redaction marker"
        );
    }

    #[test]
    fn payload_redacts_github_token_in_description() {
        let detection = test_detection();
        let rendered = RenderedEvent {
            summary: "Alert".to_string(),
            description: "GH token: ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789".to_string(),
            suggestions: vec![],
            severity: Severity::Warning,
        };
        let payload = NotificationPayload::from_detection(&detection, 1, &rendered, 0);
        assert!(
            !payload.description.contains("ghp_"),
            "GitHub token should be redacted from description"
        );
    }

    #[test]
    fn payload_redacts_quick_fix_command() {
        let detection = test_detection();
        let rendered = RenderedEvent {
            summary: "Set API key".to_string(),
            description: "Configure key".to_string(),
            suggestions: vec![crate::event_templates::Suggestion {
                text: "Set key".to_string(),
                command: Some(
                    "export KEY=sk-abc123456789012345678901234567890123456789012345678901"
                        .to_string(),
                ),
                doc_link: None,
            }],
            severity: Severity::Warning,
        };
        let payload = NotificationPayload::from_detection(&detection, 1, &rendered, 0);
        let fix = payload.quick_fix.expect("should have quick_fix");
        assert!(
            !fix.contains("sk-abc"),
            "quick_fix should not contain raw secret"
        );
    }

    #[test]
    fn payload_with_no_secrets_passes_through() {
        let detection = test_detection();
        let rendered = RenderedEvent {
            summary: "Agent usage limit reached".to_string(),
            description: "The codex agent hit its rate limit.".to_string(),
            suggestions: vec![],
            severity: Severity::Warning,
        };
        let payload = NotificationPayload::from_detection(&detection, 5, &rendered, 3);
        assert_eq!(payload.summary, "Agent usage limit reached");
        assert_eq!(payload.description, "The codex agent hit its rate limit.");
        assert_eq!(payload.suppressed_since_last, 3);
    }

    #[test]
    fn payload_redacts_database_url_password() {
        let detection = test_detection();
        let rendered = RenderedEvent {
            summary: "DB: postgres://admin:hunter2@db.example.com:5432/prod".to_string(),
            description: "Connection failed".to_string(),
            suggestions: vec![],
            severity: Severity::Critical,
        };
        let payload = NotificationPayload::from_detection(&detection, 1, &rendered, 0);
        assert!(
            !payload.summary.contains("hunter2"),
            "DB password should be redacted"
        );
    }

    #[test]
    fn payload_json_serialization_does_not_leak_secrets() {
        let payload =
            NotificationPayload::from_detection(&test_detection(), 3, &test_rendered(), 0);
        let json = serde_json::to_string(&payload).expect("serialize");
        assert!(
            !json.contains("sk-abc"),
            "JSON should not contain raw API key"
        );
    }

    #[test]
    fn payload_preserves_metadata_fields() {
        let detection = Detection {
            rule_id: "custom.agent:session_end".to_string(),
            agent_type: AgentType::Gemini,
            event_type: "session_end".to_string(),
            severity: Severity::Info,
            confidence: 0.85,
            extracted: serde_json::json!({"count": 42}),
            matched_text: "Session ended".to_string(),
            span: (0, 13),
        };
        let rendered = RenderedEvent {
            summary: "Session ended".to_string(),
            description: "Agent session concluded".to_string(),
            suggestions: vec![],
            severity: Severity::Info,
        };
        let payload = NotificationPayload::from_detection(&detection, 99, &rendered, 7);
        assert_eq!(payload.event_type, "custom.agent:session_end");
        assert_eq!(payload.pane_id, 99);
        assert_eq!(payload.severity, "info");
        assert_eq!(payload.agent_type, "gemini");
        assert!((payload.confidence - 0.85).abs() < f64::EPSILON);
        assert_eq!(payload.suppressed_since_last, 7);
        assert!(payload.quick_fix.is_none());
    }

    // ========================================================================
    // Rate limiting (RateLimitedSender)
    // ========================================================================

    #[test]
    fn rate_limited_sender_allows_first_send() {
        run_async_test(async {
            let sent = Arc::new(Mutex::new(Vec::new()));
            let inner = MockSender::new("inner", Arc::clone(&sent));
            let limited = RateLimitedSender::new(inner, Duration::from_secs(60));

            let payload =
                NotificationPayload::from_detection(&test_detection(), 1, &test_rendered(), 0);
            let delivery = limited.send(&payload).await;

            assert!(delivery.success);
            assert!(!delivery.rate_limited);
            assert_eq!(sent.lock().unwrap().len(), 1);
        });
    }

    #[test]
    fn rate_limited_sender_blocks_rapid_second_send() {
        run_async_test(async {
            let sent = Arc::new(Mutex::new(Vec::new()));
            let inner = MockSender::new("inner", Arc::clone(&sent));
            let limited = RateLimitedSender::new(inner, Duration::from_secs(60));

            let payload =
                NotificationPayload::from_detection(&test_detection(), 1, &test_rendered(), 0);

            // First send succeeds
            let d1 = limited.send(&payload).await;
            assert!(d1.success);

            // Immediate second send is rate limited
            let d2 = limited.send(&payload).await;
            assert!(!d2.success);
            assert!(d2.rate_limited);
            assert_eq!(
                d2.error.as_deref(),
                Some("rate_limited"),
                "should report rate_limited error"
            );

            // Only 1 delivery reached the inner sender
            assert_eq!(sent.lock().unwrap().len(), 1);
        });
    }

    #[test]
    fn rate_limited_sender_allows_after_interval() {
        run_async_test(async {
            let sent = Arc::new(Mutex::new(Vec::new()));
            let inner = MockSender::new("inner", Arc::clone(&sent));
            let limited = RateLimitedSender::new(inner, Duration::from_millis(10));

            let payload =
                NotificationPayload::from_detection(&test_detection(), 1, &test_rendered(), 0);

            let d1 = limited.send(&payload).await;
            assert!(d1.success);

            // Wait for rate limit to expire
            std::thread::sleep(Duration::from_millis(15));

            let d2 = limited.send(&payload).await;
            assert!(d2.success, "should allow send after interval");
            assert!(!d2.rate_limited);
            assert_eq!(sent.lock().unwrap().len(), 2);
        });
    }

    #[test]
    fn rate_limited_sender_exposes_inner() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let inner = MockSender::new("test_inner", Arc::clone(&sent));
        let limited = RateLimitedSender::new(inner, Duration::from_secs(60));
        assert_eq!(limited.inner().name, "test_inner");
    }

    /// ft-xbnl0.2.3 Cx-first: RateLimitedSender::send_with_cx must
    /// forward cx to the wrapped sender. Pins the tick 35 fix — the
    /// wrapper's Cx-first path reaches the inner sender's Cx-aware
    /// surface instead of falling back to the ambient `send()`.
    #[test]
    fn rate_limited_sender_with_cx_forwards_to_inner() {
        run_async_test(async {
            let sent = Arc::new(Mutex::new(Vec::new()));
            let cx_sent = Arc::new(Mutex::new(Vec::new()));
            let inner = MockSender::with_cx_sent("inner", Arc::clone(&sent), Arc::clone(&cx_sent));
            let limited = RateLimitedSender::new(inner, Duration::from_millis(10));
            let payload =
                NotificationPayload::from_detection(&test_detection(), 1, &test_rendered(), 0);

            let cx = crate::cx::for_request();
            let d1 = limited.send_with_cx(&cx, &payload).await;
            assert!(
                d1.success,
                "first send_with_cx should succeed when within rate limit"
            );
            assert!(
                !d1.rate_limited,
                "first send_with_cx must not be rate-limited"
            );

            // Immediate second send should hit the rate limit (the
            // within_window check runs before forwarding to inner).
            let d2 = limited.send_with_cx(&cx, &payload).await;
            assert!(
                d2.rate_limited,
                "immediate second send_with_cx should be rate-limited"
            );
            assert!(!d2.success);

            // Exactly one delivery reached the inner's Cx-aware surface —
            // proving the wrapper forwarded through `send_with_cx`
            // rather than falling back to `send`. Both the rate-limited
            // second attempt (short-circuit in the wrapper) and the
            // ambient `send` path must not populate the inner at all.
            assert_eq!(
                cx_sent.lock().unwrap().len(),
                1,
                "first send_with_cx should have reached inner.send_with_cx"
            );
            assert!(
                sent.lock().unwrap().is_empty(),
                "wrapper must not fall back to inner.send (ambient path)"
            );
        });
    }

    #[test]
    fn rate_limited_sender_name_delegates() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let inner = MockSender::new("delegate_name", Arc::clone(&sent));
        let limited = RateLimitedSender::new(inner, Duration::from_secs(60));
        assert_eq!(limited.name(), "delegate_name");
    }

    // ========================================================================
    // Pipeline: multi-sender fan-out
    // ========================================================================

    #[test]
    fn pipeline_fans_out_to_multiple_senders() {
        run_async_test(async {
            let filter = EventFilter::allow_all();
            let gate = NotificationGate::from_config(
                filter,
                Duration::from_secs(60),
                Duration::from_secs(60),
            );

            let sent_a = Arc::new(Mutex::new(Vec::new()));
            let sent_b = Arc::new(Mutex::new(Vec::new()));
            let sender_a = MockSender::new("a", Arc::clone(&sent_a));
            let sender_b = MockSender::new("b", Arc::clone(&sent_b));
            let mut pipeline =
                NotificationPipeline::new(gate, vec![Box::new(sender_a), Box::new(sender_b)]);

            let outcome = pipeline
                .handle_detection(&test_detection(), 1, None, None)
                .await
                .expect("notification pipeline");

            assert!(matches!(outcome.decision, NotifyDecision::Send { .. }));
            assert_eq!(
                outcome.deliveries.len(),
                2,
                "should deliver to both senders"
            );
            assert_eq!(sent_a.lock().unwrap().len(), 1);
            assert_eq!(sent_b.lock().unwrap().len(), 1);
        });
    }

    #[test]
    fn pipeline_sender_count() {
        let filter = EventFilter::allow_all();
        let gate =
            NotificationGate::from_config(filter, Duration::from_secs(60), Duration::from_secs(60));

        let sent = Arc::new(Mutex::new(Vec::new()));
        let s1 = MockSender::new("s1", Arc::clone(&sent));
        let s2 = MockSender::new("s2", Arc::clone(&sent));
        let pipeline = NotificationPipeline::new(gate, vec![Box::new(s1), Box::new(s2)]);

        assert_eq!(pipeline.sender_count(), 2);
    }

    #[test]
    fn pipeline_empty_senders_still_returns_outcome() {
        run_async_test(async {
            let filter = EventFilter::allow_all();
            let gate = NotificationGate::from_config(
                filter,
                Duration::from_secs(60),
                Duration::from_secs(60),
            );
            let mut pipeline = NotificationPipeline::new(gate, vec![]);

            let outcome = pipeline
                .handle_detection(&test_detection(), 1, None, None)
                .await
                .expect("notification pipeline");

            assert!(matches!(outcome.decision, NotifyDecision::Send { .. }));
            assert!(
                outcome.deliveries.is_empty(),
                "no senders means no deliveries"
            );
        });
    }

    // ========================================================================
    // Pipeline: mute store integration
    // ========================================================================

    #[test]
    fn pipeline_with_mute_store_blocks_muted_events() {
        run_async_test(async {
            use crate::events::event_identity_key;
            use crate::storage::{EventMuteRecord, StorageHandle};

            let db_path =
                std::env::temp_dir().join(format!("wa_notif_test_mute_{}.db", std::process::id()));
            let db_str = db_path.to_string_lossy().to_string();
            let _ = std::fs::remove_file(&db_path);
            let _ = std::fs::remove_file(format!("{db_str}-wal"));
            let _ = std::fs::remove_file(format!("{db_str}-shm"));

            let storage = StorageHandle::new(&db_str).await.expect("open test db");

            // Mute the event
            let detection = test_detection();
            let identity_key = event_identity_key(&detection, 7, None);
            let now_ms = crate::storage::now_ms();
            storage
                .add_event_mute(EventMuteRecord {
                    identity_key,
                    scope: "workspace".to_string(),
                    created_at: now_ms,
                    expires_at: None,
                    created_by: Some("test".to_string()),
                    reason: Some("too noisy".to_string()),
                })
                .await
                .unwrap();

            let filter = EventFilter::allow_all();
            let gate = NotificationGate::from_config(
                filter,
                Duration::from_secs(60),
                Duration::from_secs(60),
            );
            let sent = Arc::new(Mutex::new(Vec::new()));
            let sender = MockSender::new("mock", Arc::clone(&sent));
            let storage_arc = Arc::new(crate::runtime_async::RwLock::new(storage));
            let mut pipeline =
                NotificationPipeline::with_mute_store(gate, vec![Box::new(sender)], storage_arc);

            let outcome = pipeline
                .handle_detection(&detection, 7, None, None)
                .await
                .expect("notification pipeline");

            assert!(
                matches!(outcome.decision, NotifyDecision::Filtered),
                "muted event should be filtered"
            );
            assert!(
                sent.lock().unwrap().is_empty(),
                "muted event should not be sent"
            );

            let _ = std::fs::remove_file(&db_path);
            let _ = std::fs::remove_file(format!("{db_str}-wal"));
            let _ = std::fs::remove_file(format!("{db_str}-shm"));
        });
    }

    /// ft-xbnl0.2.3 Cx-first: handle_detection_with_cx with a fresh Cx
    /// behaves identically to handle_detection for the mute-filter path.
    /// Pins no-regression on the Cx-first variant.
    #[test]
    fn pipeline_with_cx_mute_store_blocks_muted_events() {
        run_async_test(async {
            use crate::events::event_identity_key;
            use crate::storage::{EventMuteRecord, StorageHandle};

            let db_path = std::env::temp_dir()
                .join(format!("wa_notif_cx_test_mute_{}.db", std::process::id()));
            let db_str = db_path.to_string_lossy().to_string();
            let _ = std::fs::remove_file(&db_path);
            let _ = std::fs::remove_file(format!("{db_str}-wal"));
            let _ = std::fs::remove_file(format!("{db_str}-shm"));

            let storage = StorageHandle::new(&db_str).await.expect("open test db");

            let detection = test_detection();
            let identity_key = event_identity_key(&detection, 7, None);
            let now_ms = crate::storage::now_ms();
            storage
                .add_event_mute(EventMuteRecord {
                    identity_key,
                    scope: "workspace".to_string(),
                    created_at: now_ms,
                    expires_at: None,
                    created_by: Some("test".to_string()),
                    reason: Some("too noisy".to_string()),
                })
                .await
                .unwrap();

            let filter = EventFilter::allow_all();
            let gate = NotificationGate::from_config(
                filter,
                Duration::from_secs(60),
                Duration::from_secs(60),
            );
            let sent = Arc::new(Mutex::new(Vec::new()));
            let sender = MockSender::new("mock", Arc::clone(&sent));
            let storage_arc = Arc::new(crate::runtime_async::RwLock::new(storage));
            let mut pipeline =
                NotificationPipeline::with_mute_store(gate, vec![Box::new(sender)], storage_arc);

            let cx = crate::cx::for_request();
            let outcome = pipeline
                .handle_detection_with_cx(&cx, &detection, 7, None, None)
                .await
                .expect("notification pipeline");

            assert!(
                matches!(outcome.decision, NotifyDecision::Filtered),
                "muted event should be filtered under Cx-first path"
            );
            assert!(
                sent.lock().unwrap().is_empty(),
                "muted event should not be sent under Cx-first path"
            );

            let _ = std::fs::remove_file(&db_path);
            let _ = std::fs::remove_file(format!("{db_str}-wal"));
            let _ = std::fs::remove_file(format!("{db_str}-shm"));
        });
    }

    #[test]
    fn pipeline_with_cx_pre_cancelled_mute_store_returns_typed_cancellation() {
        run_async_test(async {
            use crate::error::RuntimeOperationSource;
            use crate::storage::StorageHandle;

            let db_path = std::env::temp_dir().join(format!(
                "wa_notif_cx_cancelled_mute_{}.db",
                std::process::id()
            ));
            let db_str = db_path.to_string_lossy().to_string();
            let storage = StorageHandle::new(&db_str).await.expect("open test db");

            let filter = EventFilter::allow_all();
            let gate = NotificationGate::from_config(
                filter,
                Duration::from_secs(60),
                Duration::from_secs(60),
            );
            let sent = Arc::new(Mutex::new(Vec::new()));
            let sender = MockSender::new("mock", Arc::clone(&sent));
            let storage_arc = Arc::new(crate::runtime_async::RwLock::new(storage));
            let mut pipeline =
                NotificationPipeline::with_mute_store(gate, vec![Box::new(sender)], storage_arc);

            let cx = crate::cx::for_testing();
            cx.cancel_with(
                crate::outcome::CancelKind::User,
                Some("pre-cancel notification mute-store lock"),
            );
            let error = pipeline
                .handle_detection_with_cx(&cx, &test_detection(), 7, None, None)
                .await
                .expect_err("pre-cancelled mute-store lock must fail");

            assert!(
                matches!(
                    error,
                    crate::Error::RuntimeOperation {
                        operation: "notification.mute_store",
                        source: RuntimeOperationSource::Cancelled(_),
                    }
                ),
                "pre-cancelled mute-store lock must remain a typed cancellation"
            );
            assert!(sent.lock().unwrap().is_empty());
        });
    }

    /// ft-xbnl0.2.3 Cx-first: `NotificationPipeline::dispatch_payload_with_cx`
    /// must route through each sender's `send_with_cx` entry point
    /// rather than falling back to the ambient `send`. This regression
    /// guard pairs with the webhook tick 38 test — it pins the
    /// pipeline→sender Cx-forward contract. Without this, a future
    /// refactor of the pipeline that regressed to `sender.send(...)`
    /// would be silent because MockSender's default-trait delegation
    /// would hide the difference.
    ///
    /// Uses `MockSender::with_cx_sent` so the two paths populate
    /// separate buckets. Fans out across two senders to additionally
    /// verify that cx reaches every sender in the vec (not just the
    /// first).
    #[test]
    fn pipeline_handle_detection_with_cx_invokes_sender_cx_path() {
        run_async_test(async {
            let filter = EventFilter::allow_all();
            let gate = NotificationGate::from_config(
                filter,
                Duration::from_secs(60),
                Duration::from_secs(60),
            );

            let sent_a = Arc::new(Mutex::new(Vec::new()));
            let cx_sent_a = Arc::new(Mutex::new(Vec::new()));
            let sender_a =
                MockSender::with_cx_sent("mock_a", Arc::clone(&sent_a), Arc::clone(&cx_sent_a));

            let sent_b = Arc::new(Mutex::new(Vec::new()));
            let cx_sent_b = Arc::new(Mutex::new(Vec::new()));
            let sender_b =
                MockSender::with_cx_sent("mock_b", Arc::clone(&sent_b), Arc::clone(&cx_sent_b));

            let mut pipeline =
                NotificationPipeline::new(gate, vec![Box::new(sender_a), Box::new(sender_b)]);

            let cx = crate::cx::for_request();
            let outcome = pipeline
                .handle_detection_with_cx(&cx, &test_detection(), 7, None, Some(42))
                .await
                .expect("notification pipeline");

            assert!(
                matches!(outcome.decision, NotifyDecision::Send { .. }),
                "gate should allow send on fresh test detection"
            );
            assert_eq!(
                outcome.deliveries.len(),
                2,
                "both senders should be attempted under Cx-first path"
            );

            // Each sender's cx-aware surface was invoked exactly once.
            assert_eq!(
                cx_sent_a.lock().unwrap().len(),
                1,
                "sender_a.send_with_cx must be invoked by pipeline Cx-first path"
            );
            assert_eq!(
                cx_sent_b.lock().unwrap().len(),
                1,
                "sender_b.send_with_cx must be invoked by pipeline Cx-first path"
            );

            // Ambient `send` path was not touched at all.
            assert!(
                sent_a.lock().unwrap().is_empty(),
                "pipeline Cx-first path must NOT fall back to sender_a.send"
            );
            assert!(
                sent_b.lock().unwrap().is_empty(),
                "pipeline Cx-first path must NOT fall back to sender_b.send"
            );
        });
    }

    /// One channel stalled on its transport must not hold back the others.
    /// The stalled sender is listed first and completes only after the fast
    /// sender has delivered, so sequential dispatch can never finish.
    #[test]
    fn a_stalled_sender_does_not_delay_the_other_channels() {
        struct Handoff {
            fast_delivered: std::sync::atomic::AtomicBool,
            stalled_waker: Mutex<Option<std::task::Waker>>,
        }
        struct StalledSender(Arc<Handoff>);
        struct FastSender(Arc<Handoff>);
        fn delivered(sender: &str) -> NotificationDelivery {
            NotificationDelivery {
                sender: sender.to_string(),
                success: true,
                rate_limited: false,
                error: None,
                records: Vec::new(),
            }
        }
        impl NotificationSender for StalledSender {
            fn name(&self) -> &'static str {
                "stalled"
            }

            fn send<'a>(&'a self, _payload: &'a NotificationPayload) -> NotificationFuture<'a> {
                let handoff = Arc::clone(&self.0);
                Box::pin(std::future::poll_fn(move |task| {
                    if handoff
                        .fast_delivered
                        .load(std::sync::atomic::Ordering::Acquire)
                    {
                        return std::task::Poll::Ready(delivered("stalled"));
                    }
                    *handoff
                        .stalled_waker
                        .lock()
                        .unwrap_or_else(record_poison_and_recover) = Some(task.waker().clone());
                    std::task::Poll::Pending
                }))
            }
        }
        impl NotificationSender for FastSender {
            fn name(&self) -> &'static str {
                "fast"
            }

            fn send<'a>(&'a self, _payload: &'a NotificationPayload) -> NotificationFuture<'a> {
                let handoff = Arc::clone(&self.0);
                Box::pin(async move {
                    handoff
                        .fast_delivered
                        .store(true, std::sync::atomic::Ordering::Release);
                    let waker = handoff
                        .stalled_waker
                        .lock()
                        .unwrap_or_else(record_poison_and_recover)
                        .take();
                    if let Some(waker) = waker {
                        waker.wake();
                    }
                    delivered("fast")
                })
            }
        }

        run_async_test(async {
            let handoff = Arc::new(Handoff {
                fast_delivered: std::sync::atomic::AtomicBool::new(false),
                stalled_waker: Mutex::new(None),
            });
            let gate = NotificationGate::from_config(
                EventFilter::allow_all(),
                Duration::from_secs(60),
                Duration::from_secs(60),
            );
            let senders: Vec<Box<dyn NotificationSender>> = vec![
                Box::new(StalledSender(Arc::clone(&handoff))),
                Box::new(FastSender(Arc::clone(&handoff))),
            ];
            let mut pipeline = NotificationPipeline::new(gate, senders);
            let cx = crate::cx::for_request();
            let outcome = crate::runtime_async::timeout(
                Duration::from_secs(5),
                Box::pin(pipeline.handle_detection_with_cx(
                    &cx,
                    &test_detection(),
                    7,
                    None,
                    Some(42),
                )),
            )
            .await
            .expect("a stalled channel must not block the other senders")
            .expect("notification pipeline");
            let senders: Vec<_> = outcome
                .deliveries
                .iter()
                .map(|delivery| delivery.sender.as_str())
                .collect();
            assert_eq!(senders, ["stalled", "fast"], "results keep sender order");
        });
    }

    // ========================================================================
    // Failure handling mock
    // ========================================================================

    /// Mock sender that simulates failures.
    struct FailingSender;

    impl NotificationSender for FailingSender {
        fn name(&self) -> &'static str {
            "failing"
        }

        fn send<'a>(&'a self, _payload: &'a NotificationPayload) -> NotificationFuture<'a> {
            Box::pin(async {
                NotificationDelivery {
                    sender: "failing".to_string(),
                    success: false,
                    rate_limited: false,
                    error: Some("connection refused".to_string()),
                    records: Vec::new(),
                }
            })
        }
    }

    #[test]
    fn pipeline_handles_sender_failure_gracefully() {
        run_async_test(async {
            let filter = EventFilter::allow_all();
            let gate = NotificationGate::from_config(
                filter,
                Duration::from_secs(60),
                Duration::from_secs(60),
            );
            let mut pipeline = NotificationPipeline::new(gate, vec![Box::new(FailingSender)]);

            let outcome = pipeline
                .handle_detection(&test_detection(), 1, None, None)
                .await
                .expect("notification pipeline");

            assert!(matches!(outcome.decision, NotifyDecision::Send { .. }));
            assert_eq!(outcome.deliveries.len(), 1);
            assert!(!outcome.deliveries[0].success);
            assert_eq!(
                outcome.deliveries[0].error.as_deref(),
                Some("connection refused")
            );
        });
    }

    #[test]
    fn pipeline_partial_failure_still_delivers_to_healthy_senders() {
        run_async_test(async {
            let filter = EventFilter::allow_all();
            let gate = NotificationGate::from_config(
                filter,
                Duration::from_secs(60),
                Duration::from_secs(60),
            );
            let sent = Arc::new(Mutex::new(Vec::new()));
            let good_sender = MockSender::new("good", Arc::clone(&sent));
            let mut pipeline = NotificationPipeline::new(
                gate,
                vec![Box::new(FailingSender), Box::new(good_sender)],
            );

            let outcome = pipeline
                .handle_detection(&test_detection(), 1, None, None)
                .await
                .expect("notification pipeline");

            assert_eq!(outcome.deliveries.len(), 2);
            // First delivery fails
            assert!(!outcome.deliveries[0].success);
            // Second delivery succeeds
            assert!(outcome.deliveries[1].success);
            // Good sender received the payload
            assert_eq!(sent.lock().unwrap().len(), 1);
        });
    }

    // ========================================================================
    // Failure sender doesn't leak secrets
    // ========================================================================

    #[test]
    fn failed_delivery_error_does_not_contain_payload() {
        run_async_test(async {
            let filter = EventFilter::allow_all();
            let gate = NotificationGate::from_config(
                filter,
                Duration::from_secs(60),
                Duration::from_secs(60),
            );
            let mut pipeline = NotificationPipeline::new(gate, vec![Box::new(FailingSender)]);

            let outcome = pipeline
                .handle_detection(&test_detection(), 1, None, None)
                .await
                .expect("notification pipeline");

            // Error message should not contain the event payload or secrets
            let err = outcome.deliveries[0].error.as_deref().unwrap_or("");
            assert!(!err.contains("sk-abc"), "error should not leak secrets");
        });
    }

    // ========================================================================
    // Helper function tests
    // ========================================================================

    #[test]
    fn severity_str_maps_all_variants() {
        let mut d = test_detection();
        d.severity = Severity::Info;
        assert_eq!(severity_str(&d), "info");
        d.severity = Severity::Warning;
        assert_eq!(severity_str(&d), "warning");
        d.severity = Severity::Critical;
        assert_eq!(severity_str(&d), "critical");
    }

    #[test]
    fn now_iso8601_produces_valid_timestamp() {
        let ts = now_iso8601();
        // Should contain 'T' separator (ISO 8601 format)
        assert!(ts.contains('T'), "should be ISO 8601 format: {ts}");
    }

    #[test]
    fn notification_epoch_helpers_record_pre_epoch_anomaly_ft_6opx5() {
        reset_notifications_clock_anomaly_count_for_test();

        let post_epoch = UNIX_EPOCH + Duration::from_secs(5);
        assert_eq!(epoch_secs_from(post_epoch), 5);
        assert_eq!(epoch_ms_from(post_epoch), 5_000);
        assert_eq!(notifications_clock_anomaly_count(), 0);

        let pre_epoch = UNIX_EPOCH - Duration::from_secs(3);
        assert_eq!(epoch_secs_from(pre_epoch), 0);
        assert_eq!(notifications_clock_anomaly_count(), 1);
        assert_eq!(epoch_ms_from(pre_epoch), 0);
        assert_eq!(notifications_clock_anomaly_count(), 2);
    }

    // ========================================================================
    // NotificationDeliveryRecord / NotificationDelivery
    // ========================================================================

    #[test]
    fn delivery_record_serializes() {
        let record = NotificationDeliveryRecord {
            target: "slack-webhook".to_string(),
            accepted: true,
            status_code: 200,
            error: None,
        };
        let json = serde_json::to_string(&record).expect("serialize");
        assert!(json.contains("slack-webhook"));
        assert!(json.contains("200"));
    }

    #[test]
    fn delivery_with_error_serializes() {
        let delivery = NotificationDelivery {
            sender: "webhook".to_string(),
            success: false,
            rate_limited: false,
            error: Some("timeout".to_string()),
            records: vec![NotificationDeliveryRecord {
                target: "https://hooks.example.com".to_string(),
                accepted: false,
                status_code: 0,
                error: Some("connection reset".to_string()),
            }],
        };
        let json = serde_json::to_string(&delivery).expect("serialize");
        assert!(json.contains("timeout"));
        assert!(json.contains("connection reset"));
    }

    // ========================================================================
    // Expanded pure unit tests (wa-1u90p.7.1)
    // ========================================================================

    #[test]
    fn notification_payload_serde_roundtrip() {
        let payload = NotificationPayload {
            event_type: "test.event".to_string(),
            pane_id: 42,
            timestamp: "2026-01-15T00:00:00Z".to_string(),
            summary: "Test summary".to_string(),
            description: "Test description".to_string(),
            severity: "warning".to_string(),
            agent_type: "codex".to_string(),
            confidence: 0.95,
            quick_fix: Some("fix-cmd".to_string()),
            suppressed_since_last: 3,
        };
        let json = serde_json::to_string(&payload).unwrap();
        let parsed: NotificationPayload = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.event_type, "test.event");
        assert_eq!(parsed.pane_id, 42);
        assert_eq!(parsed.severity, "warning");
        assert!((parsed.confidence - 0.95).abs() < f64::EPSILON);
        assert_eq!(parsed.quick_fix.as_deref(), Some("fix-cmd"));
        assert_eq!(parsed.suppressed_since_last, 3);
    }

    #[test]
    fn notification_payload_serde_without_quick_fix() {
        let payload = NotificationPayload {
            event_type: "evt".to_string(),
            pane_id: 1,
            timestamp: "now".to_string(),
            summary: "s".to_string(),
            description: "d".to_string(),
            severity: "info".to_string(),
            agent_type: "claude_code".to_string(),
            confidence: 1.0,
            quick_fix: None,
            suppressed_since_last: 0,
        };
        let json = serde_json::to_string(&payload).unwrap();
        // quick_fix should be absent from JSON (skip_serializing_if = None)
        assert!(!json.contains("quick_fix"));
    }

    #[test]
    fn notification_payload_clone() {
        let payload = NotificationPayload {
            event_type: "e".to_string(),
            pane_id: 5,
            timestamp: "t".to_string(),
            summary: "s".to_string(),
            description: "d".to_string(),
            severity: "info".to_string(),
            agent_type: "gemini".to_string(),
            confidence: 0.5,
            quick_fix: None,
            suppressed_since_last: 0,
        };
        let c = payload.clone();
        assert_eq!(c.event_type, "e");
        assert_eq!(c.pane_id, 5);
    }

    #[test]
    fn notification_payload_debug() {
        let payload = NotificationPayload {
            event_type: "debug-test".to_string(),
            pane_id: 0,
            timestamp: "now".to_string(),
            summary: "s".to_string(),
            description: "d".to_string(),
            severity: "critical".to_string(),
            agent_type: "a".to_string(),
            confidence: 0.0,
            quick_fix: None,
            suppressed_since_last: 0,
        };
        let dbg = format!("{:?}", payload);
        assert!(dbg.contains("NotificationPayload"));
        assert!(dbg.contains("debug-test"));
    }

    #[test]
    fn delivery_record_clone() {
        let record = NotificationDeliveryRecord {
            target: "slack".to_string(),
            accepted: true,
            status_code: 200,
            error: None,
        };
        let c = record.clone();
        assert_eq!(c.target, "slack");
        assert!(c.accepted);
        assert_eq!(c.status_code, 200);
        assert!(c.error.is_none());
    }

    #[test]
    fn delivery_record_debug() {
        let record = NotificationDeliveryRecord {
            target: "webhook".to_string(),
            accepted: false,
            status_code: 500,
            error: Some("server error".to_string()),
        };
        let dbg = format!("{:?}", record);
        assert!(dbg.contains("webhook"));
        assert!(dbg.contains("500"));
    }

    #[test]
    fn delivery_clone() {
        let delivery = NotificationDelivery {
            sender: "test".to_string(),
            success: true,
            rate_limited: false,
            error: None,
            records: vec![],
        };
        let c = delivery.clone();
        assert_eq!(c.sender, "test");
        assert!(c.success);
        assert!(c.records.is_empty());
    }

    #[test]
    fn delivery_debug() {
        let delivery = NotificationDelivery {
            sender: "test".to_string(),
            success: false,
            rate_limited: true,
            error: Some("rate_limited".to_string()),
            records: vec![],
        };
        let dbg = format!("{:?}", delivery);
        assert!(dbg.contains("NotificationDelivery"));
        assert!(dbg.contains("rate_limited"));
    }

    #[test]
    fn delivery_with_multiple_records_serializes() {
        let delivery = NotificationDelivery {
            sender: "multi".to_string(),
            success: true,
            rate_limited: false,
            error: None,
            records: vec![
                NotificationDeliveryRecord {
                    target: "target-a".to_string(),
                    accepted: true,
                    status_code: 200,
                    error: None,
                },
                NotificationDeliveryRecord {
                    target: "target-b".to_string(),
                    accepted: false,
                    status_code: 503,
                    error: Some("unavailable".to_string()),
                },
            ],
        };
        let json = serde_json::to_string(&delivery).unwrap();
        assert!(json.contains("target-a"));
        assert!(json.contains("target-b"));
        assert!(json.contains("503"));
    }

    #[test]
    fn notification_outcome_debug() {
        let outcome = NotificationOutcome {
            decision: NotifyDecision::Filtered,
            deliveries: vec![],
        };
        let dbg = format!("{:?}", outcome);
        assert!(dbg.contains("NotificationOutcome"));
        assert!(dbg.contains("Filtered"));
    }

    #[test]
    fn notification_outcome_clone() {
        let outcome = NotificationOutcome {
            decision: NotifyDecision::Filtered,
            deliveries: vec![NotificationDelivery {
                sender: "s".to_string(),
                success: true,
                rate_limited: false,
                error: None,
                records: vec![],
            }],
        };
        let c = outcome.clone();
        assert_eq!(c.deliveries.len(), 1);
    }

    #[test]
    fn pipeline_sender_count_zero() {
        let filter = EventFilter::allow_all();
        let gate =
            NotificationGate::from_config(filter, Duration::from_secs(60), Duration::from_secs(60));
        let pipeline = NotificationPipeline::new(gate, vec![]);
        assert_eq!(pipeline.sender_count(), 0);
    }

    #[test]
    fn severity_str_info() {
        let mut d = test_detection();
        d.severity = Severity::Info;
        assert_eq!(severity_str(&d), "info");
    }

    #[test]
    fn severity_str_critical() {
        let mut d = test_detection();
        d.severity = Severity::Critical;
        assert_eq!(severity_str(&d), "critical");
    }

    #[test]
    fn now_epoch_ms_is_positive() {
        let ms = now_epoch_ms();
        assert!(ms > 0, "epoch ms should be positive");
    }

    #[test]
    fn now_iso8601_contains_year() {
        let ts = now_iso8601();
        assert!(ts.starts_with("20"), "should start with year: {ts}");
    }

    #[test]
    fn payload_confidence_boundary_zero() {
        let mut detection = test_detection();
        detection.confidence = 0.0;
        let rendered = RenderedEvent {
            summary: "test".to_string(),
            description: "test".to_string(),
            suggestions: vec![],
            severity: Severity::Info,
        };
        let payload = NotificationPayload::from_detection(&detection, 1, &rendered, 0);
        assert!(payload.confidence.abs() < f64::EPSILON);
    }

    #[test]
    fn payload_confidence_boundary_one() {
        let mut detection = test_detection();
        detection.confidence = 1.0;
        let rendered = RenderedEvent {
            summary: "test".to_string(),
            description: "test".to_string(),
            suggestions: vec![],
            severity: Severity::Info,
        };
        let payload = NotificationPayload::from_detection(&detection, 1, &rendered, 0);
        assert!((payload.confidence - 1.0).abs() < f64::EPSILON);
    }
}
