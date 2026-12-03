//! Wait condition execution and polling logic.
//!
//! Implements the runtime evaluation of `WaitCondition` variants including
//! pattern matching, pane idle detection, stable tail monitoring, text matching,
//! sleep, and external signals.
//!
//! Extracted from `workflows.rs` as part of strangler fig refactoring (ft-c45am).

#[allow(clippy::wildcard_imports)]
use super::*;

// ============================================================================
// Wait Condition Execution
// ============================================================================

use crate::ingest::Osc133State;
use crate::patterns::PatternEngine;
use crate::runtime_async::{
    ContextError, ContextErrorKind, RuntimeTime, RwLock, sleep_with_cx, timeout_with_cx_typed,
    timer_now_with_cx, until_cancelled,
};
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

/// In-memory registry of named external signals (ft-6gqga).
///
/// External waits are level-triggered: once a key is signaled, waits for that
/// key succeed until the signal is cleared.
#[derive(Debug, Default)]
pub struct ExternalSignalRegistry {
    fired: Mutex<HashSet<String>>,
}

impl ExternalSignalRegistry {
    /// Create an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn fired_guard(&self) -> MutexGuard<'_, HashSet<String>> {
        match self.fired.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                self.fired.clear_poison();
                poisoned.into_inner()
            }
        }
    }

    /// Record that the named external signal has been raised.
    pub fn signal(&self, key: impl Into<String>) {
        let key = key.into();
        let key = key.trim();
        if key.is_empty() {
            return;
        }
        self.fired_guard().insert(key.to_string());
    }

    /// Returns true once the named signal has been raised.
    #[must_use]
    pub fn is_signaled(&self, key: &str) -> bool {
        let key = key.trim();
        if key.is_empty() {
            return false;
        }
        self.fired_guard().contains(key)
    }

    /// Clear a previously raised signal.
    pub fn clear(&self, key: &str) {
        let key = key.trim();
        if key.is_empty() {
            return;
        }
        self.fired_guard().remove(key);
    }

    /// Number of distinct fired signal keys.
    #[must_use]
    pub fn len(&self) -> usize {
        self.fired_guard().len()
    }

    /// Returns true when no signals are currently raised.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Result of waiting for a condition.
#[derive(Debug, Clone)]
pub enum WaitConditionResult {
    /// Condition was satisfied.
    Satisfied {
        /// Time spent waiting in milliseconds.
        elapsed_ms: u64,
        /// Number of polls performed.
        polls: usize,
        /// Additional context about how the condition was satisfied.
        context: Option<String>,
    },
    /// Timeout elapsed without condition being satisfied.
    TimedOut {
        /// Time spent waiting in milliseconds.
        elapsed_ms: u64,
        /// Number of polls performed.
        polls: usize,
        /// Last observed state (for debugging).
        last_observed: Option<String>,
    },
    /// Condition cannot be evaluated (e.g., external signal not supported).
    Unsupported {
        /// Reason why the condition is unsupported.
        reason: String,
    },
}

impl WaitConditionResult {
    /// Check if the condition was satisfied.
    #[must_use]
    pub fn is_satisfied(&self) -> bool {
        matches!(self, Self::Satisfied { .. })
    }

    /// Check if the wait timed out.
    #[must_use]
    pub fn is_timed_out(&self) -> bool {
        matches!(self, Self::TimedOut { .. })
    }

    /// Get elapsed time in milliseconds, if available.
    #[must_use]
    pub fn elapsed_ms(&self) -> Option<u64> {
        match self {
            Self::Satisfied { elapsed_ms, .. } | Self::TimedOut { elapsed_ms, .. } => {
                Some(*elapsed_ms)
            }
            Self::Unsupported { .. } => None,
        }
    }
}

fn wait_clock_now(cx: &crate::cx::Cx) -> RuntimeTime {
    timer_now_with_cx(cx)
}

pub(super) fn wait_deadline_after(
    start: RuntimeTime,
    timeout: Duration,
    label: &str,
) -> crate::Result<RuntimeTime> {
    let timeout_nanos = u64::try_from(timeout.as_nanos()).map_err(|_| {
        crate::Error::Workflow(crate::error::WorkflowError::Aborted(format!(
            "{label} timeout is too large: {timeout:?}"
        )))
    })?;
    let deadline_nanos = start.as_nanos().checked_add(timeout_nanos).ok_or_else(|| {
        crate::Error::Workflow(crate::error::WorkflowError::Aborted(format!(
            "{label} deadline overflows the runtime clock: start={start}, timeout={timeout:?}"
        )))
    })?;
    Ok(RuntimeTime::from_nanos(deadline_nanos))
}

pub(super) fn wait_timed_out(deadline: RuntimeTime, now: RuntimeTime) -> bool {
    now >= deadline
}

fn wait_poll_forbidden(
    deadline: RuntimeTime,
    now: RuntimeTime,
    polls: usize,
    max_polls: usize,
) -> bool {
    wait_timed_out(deadline, now) || polls >= max_polls
}

pub(super) fn wait_remaining(deadline: RuntimeTime, now: RuntimeTime) -> Duration {
    Duration::from_nanos(deadline.duration_since(now))
}

fn wait_elapsed(start: RuntimeTime, now: RuntimeTime) -> Duration {
    Duration::from_nanos(now.duration_since(start))
}

fn wait_elapsed_ms(start: RuntimeTime, now: RuntimeTime) -> u64 {
    duration_millis_u64(wait_elapsed(start, now))
}

fn duration_millis_u64(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn wait_context_failure_code(cx: &crate::cx::Cx, error: &ContextError) -> &'static str {
    match error.kind() {
        ContextErrorKind::DeadlineExceeded => "wait_deadline_exceeded",
        ContextErrorKind::CancelTimeout => "wait_cancellation_cleanup_timeout",
        ContextErrorKind::PollQuotaExhausted => "wait_poll_budget_exhausted",
        ContextErrorKind::CostQuotaExhausted => "wait_cost_budget_exhausted",
        ContextErrorKind::Cancelled => {
            match cx.cancel_reason().map(|reason| reason.root_cause().kind) {
                Some(
                    crate::outcome::CancelKind::Timeout | crate::outcome::CancelKind::Deadline,
                ) => "wait_deadline_exceeded",
                Some(crate::outcome::CancelKind::PollQuota) => "wait_poll_budget_exhausted",
                Some(crate::outcome::CancelKind::CostBudget) => "wait_cost_budget_exhausted",
                _ => "wait_context_cancelled",
            }
        }
        _ => "wait_context_failure",
    }
}

fn wait_cancelled(cx: &crate::cx::Cx, label: &str, error: &ContextError) -> crate::Error {
    let failure_class = wait_context_failure_code(cx, error);
    crate::Error::Workflow(crate::error::WorkflowError::Aborted(format!(
        "{label} cancelled (error_class={failure_class})"
    )))
}

fn wait_checkpoint(cx: &crate::cx::Cx, label: &str) -> crate::Result<()> {
    cx.checkpoint()
        .map_err(|err| wait_cancelled(cx, label, &err))
}

async fn wait_sleep_with_cx(
    cx: &crate::cx::Cx,
    duration: Duration,
    label: &str,
) -> crate::Result<()> {
    u64::try_from(duration.as_nanos()).map_err(|_| {
        crate::Error::Workflow(crate::error::WorkflowError::Aborted(format!(
            "{label} duration is too large: {duration:?}"
        )))
    })?;
    let mut remaining = duration;
    while !remaining.is_zero() {
        wait_checkpoint(cx, label)?;
        let chunk = remaining.min(Duration::from_millis(50));
        if sleep_with_cx(cx, chunk).await.is_err() {
            if let Err(error) = cx.checkpoint() {
                return Err(wait_cancelled(cx, label, &error));
            }
            return Err(crate::Error::Workflow(
                crate::error::WorkflowError::Aborted(format!(
                    "{label} timer failed (error_class=wait_timer_failed)"
                )),
            ));
        }
        wait_checkpoint(cx, label)?;
        remaining = remaining.saturating_sub(chunk);
    }
    Ok(())
}

/// Options for wait condition execution.
#[derive(Debug, Clone)]
pub struct WaitConditionOptions {
    /// Number of tail lines to poll for pattern matching.
    pub tail_lines: usize,
    /// Initial polling interval.
    pub poll_initial: Duration,
    /// Maximum polling interval.
    pub poll_max: Duration,
    /// Maximum number of polls before forcing timeout.
    pub max_polls: usize,
    /// Whether to use fallback heuristics for PaneIdle when OSC 133 unavailable.
    pub allow_idle_heuristics: bool,
}

impl Default for WaitConditionOptions {
    fn default() -> Self {
        Self {
            tail_lines: 200,
            poll_initial: Duration::from_millis(50),
            poll_max: Duration::from_secs(1),
            max_polls: 10_000,
            allow_idle_heuristics: true,
        }
    }
}

enum WaitPatternEngine<'a> {
    Unavailable,
    Borrowed(&'a PatternEngine),
    Shared(&'a RwLock<PatternEngine>),
}

/// A fresh idle observation for the exact pane a wait is bound to.
///
/// Implementations must reject unavailable or changed source identity rather
/// than converting an elapsed timer or an old prompt snapshot into success.
pub trait PaneIdleSource: Sync {
    /// Read current shell-idle evidence and a bounded description for this pane.
    fn observe_idle_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> BoxFuture<'a, crate::Result<(bool, String)>>;
}

struct CountingWaitSource<'a, S: PaneTextSource + Sync + ?Sized> {
    source: &'a S,
    polls: &'a AtomicUsize,
}

impl<S: PaneTextSource + Sync + ?Sized> PaneTextSource for CountingWaitSource<'_, S> {
    type Fut<'a>
        = std::pin::Pin<Box<dyn std::future::Future<Output = crate::Result<String>> + Send + 'a>>
    where
        Self: 'a;

    fn get_text(&self, pane_id: u64, escapes: bool) -> Self::Fut<'_> {
        self.polls.fetch_add(1, Ordering::Relaxed);
        Box::pin(self.source.get_text(pane_id, escapes))
    }

    fn get_text_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        escapes: bool,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = crate::Result<String>> + Send + 'a>>
    where
        Self: 'a + Sync,
    {
        self.polls.fetch_add(1, Ordering::Relaxed);
        self.source.get_text_with_cx(cx, pane_id, escapes)
    }

    fn get_text_tail_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        escapes: bool,
        tail_lines: usize,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = crate::Result<String>> + Send + 'a>>
    where
        Self: 'a + Sync,
    {
        self.polls.fetch_add(1, Ordering::Relaxed);
        self.source
            .get_text_tail_with_cx(cx, pane_id, escapes, tail_lines)
    }
}

/// Executor for wait conditions.
///
/// This struct wraps the necessary dependencies for executing wait conditions:
/// - `PaneTextSource` for reading pane text (via PaneWaiter)
/// - `PatternEngine` for pattern detection
/// - OSC 133 state for idle detection
///
/// # Example
///
/// ```ignore
/// let executor = WaitConditionExecutor::new(&client, &pattern_engine)
///     .with_osc_state(&osc_state);
///
/// let result = executor.execute(
///     &WaitCondition::pattern("prompt.ready"),
///     pane_id,
///     Duration::from_secs(10),
/// ).await?;
/// ```
pub struct WaitConditionExecutor<'a, S: PaneTextSource + Sync + ?Sized> {
    source: &'a S,
    pattern_engine: WaitPatternEngine<'a>,
    osc_state: Option<&'a Osc133State>,
    idle_source: Option<&'a dyn PaneIdleSource>,
    options: WaitConditionOptions,
    external_signals: Option<&'a ExternalSignalRegistry>,
}

impl<'a, S: PaneTextSource + Sync + ?Sized> WaitConditionExecutor<'a, S> {
    /// Create a new executor with required dependencies.
    #[must_use]
    pub fn new(source: &'a S, pattern_engine: &'a PatternEngine) -> Self {
        Self {
            source,
            pattern_engine: WaitPatternEngine::Borrowed(pattern_engine),
            osc_state: None,
            idle_source: None,
            options: WaitConditionOptions::default(),
            external_signals: None,
        }
    }

    /// Use the configured pattern registry, including live pack changes.
    /// The read guard is held only while detecting patterns in one observation.
    #[must_use]
    pub fn new_shared(source: &'a S, pattern_engine: &'a RwLock<PatternEngine>) -> Self {
        Self {
            pattern_engine: WaitPatternEngine::Shared(pattern_engine),
            ..Self::new_without_patterns(source)
        }
    }

    /// Execute conditions that do not need a pattern registry.
    /// Pattern waits fail explicitly rather than using unrelated default packs.
    #[must_use]
    pub fn new_without_patterns(source: &'a S) -> Self {
        Self {
            source,
            pattern_engine: WaitPatternEngine::Unavailable,
            osc_state: None,
            idle_source: None,
            options: WaitConditionOptions::default(),
            external_signals: None,
        }
    }

    /// Set OSC 133 state for deterministic idle detection.
    #[must_use]
    pub fn with_osc_state(mut self, osc_state: &'a Osc133State) -> Self {
        self.osc_state = Some(osc_state);
        self
    }

    /// Prefer a fresh, identity-checked idle observation on every poll over a
    /// caller-supplied OSC snapshot or heuristic prompt matching.
    #[must_use]
    pub fn with_idle_source(mut self, source: &'a dyn PaneIdleSource) -> Self {
        self.idle_source = Some(source);
        self
    }

    /// Attach an external signal registry used by `WaitCondition::External`.
    #[must_use]
    pub fn with_external_signals(mut self, registry: &'a ExternalSignalRegistry) -> Self {
        self.external_signals = Some(registry);
        self
    }

    /// Override default options.
    #[must_use]
    pub fn with_options(mut self, options: WaitConditionOptions) -> Self {
        self.options = options;
        self
    }

    /// Execute a wait condition.
    ///
    /// This method blocks until the condition is satisfied or the timeout elapses.
    /// It reuses the PaneWaiter infrastructure for consistent polling behavior.
    /// The deadline is a half-open interval: observations are eligible only
    /// while `now < deadline`. Consequently a zero timeout performs no poll and
    /// returns `TimedOut` even when the condition was already true; a sleep whose
    /// duration equals its timeout also returns `TimedOut`. `max_polls` is an
    /// observation budget, so the final allowed poll may still satisfy a
    /// condition if it completes strictly before the deadline.
    /// ft-tr5a0 Cx-first sibling of [`Self::execute`].
    pub async fn execute_with_cx(
        &self,
        cx: &crate::cx::Cx,
        condition: &WaitCondition,
        context_pane_id: u64,
        timeout: Duration,
    ) -> crate::Result<WaitConditionResult> {
        wait_checkpoint(cx, "wait execution")?;
        let start = wait_clock_now(cx);
        let deadline = wait_deadline_after(start, timeout, "wait execution")?;
        let polls = AtomicUsize::new(0);
        if matches!(
            condition,
            WaitCondition::Sleep { .. } | WaitCondition::External { .. }
        ) {
            // These loops own every await and already cap their timers to the
            // deadline; preserve their condition-specific timeout evidence.
            // Their own errors, a cancellation included, return as they are.
            // Only an outcome that completed alongside a cancellation yields
            // to the checkpoint, so it is never reported after the cancel.
            let outcome = until_cancelled(
                cx,
                self.execute_inner(cx, condition, context_pane_id, timeout, &polls),
            )
            .await
            .map_err(|error| wait_cancelled(cx, "wait execution", error.as_ref()))??;
            wait_checkpoint(cx, "wait execution after timer")?;
            return Ok(outcome);
        }
        // The polling loops reject late observations, but a pane backend or a
        // pattern writer can remain pending without waking on cancellation.
        // Bound the whole operation, including those dependency waits.
        let result = until_cancelled(
            cx,
            timeout_with_cx_typed(
                cx,
                timeout,
                self.execute_inner(cx, condition, context_pane_id, timeout, &polls),
            ),
        )
        .await;
        wait_checkpoint(cx, "wait execution after observation")?;
        let observed_at = wait_clock_now(cx);
        match result {
            Ok(Ok(Ok(WaitConditionResult::Satisfied { .. })))
                if wait_timed_out(deadline, observed_at) =>
            {
                Ok(WaitConditionResult::TimedOut {
                    elapsed_ms: wait_elapsed_ms(start, observed_at),
                    polls: polls.load(Ordering::Relaxed),
                    last_observed: None,
                })
            }
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Ok(WaitConditionResult::TimedOut {
                elapsed_ms: wait_elapsed_ms(start, observed_at),
                polls: polls.load(Ordering::Relaxed),
                last_observed: None,
            }),
            Err(error) => Err(wait_cancelled(cx, "wait execution", error.as_ref())),
        }
    }

    pub async fn execute(
        &self,
        condition: &WaitCondition,
        context_pane_id: u64,
        timeout: Duration,
    ) -> crate::Result<WaitConditionResult> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.execute_with_cx(&cx, condition, context_pane_id, timeout)
            .await
    }

    async fn execute_inner(
        &self,
        cx: &crate::cx::Cx,
        condition: &WaitCondition,
        context_pane_id: u64,
        timeout: Duration,
        polls_observed: &AtomicUsize,
    ) -> crate::Result<WaitConditionResult> {
        match condition {
            WaitCondition::Pattern { pane_id, rule_id } => {
                let target_pane = pane_id.unwrap_or(context_pane_id);
                self.execute_pattern_wait(cx, target_pane, rule_id, timeout, polls_observed)
                    .await
            }
            WaitCondition::PaneIdle {
                pane_id,
                idle_threshold_ms,
            } => {
                let target_pane = pane_id.unwrap_or(context_pane_id);
                self.execute_pane_idle_wait(
                    cx,
                    target_pane,
                    *idle_threshold_ms,
                    timeout,
                    polls_observed,
                )
                .await
            }
            WaitCondition::StableTail {
                pane_id,
                stable_for_ms,
            } => {
                let target_pane = pane_id.unwrap_or(context_pane_id);
                self.execute_stable_tail_wait(
                    cx,
                    target_pane,
                    *stable_for_ms,
                    timeout,
                    polls_observed,
                )
                .await
            }
            WaitCondition::TextMatch { pane_id, matcher } => {
                let target_pane = pane_id.unwrap_or(context_pane_id);
                self.execute_text_match_wait(cx, target_pane, matcher, timeout, polls_observed)
                    .await
            }
            WaitCondition::Sleep { duration_ms } => {
                let dur = Duration::from_millis(*duration_ms);
                let start = wait_clock_now(cx);
                let deadline = wait_deadline_after(start, timeout, "sleep")?;
                if wait_timed_out(deadline, start) {
                    return Ok(WaitConditionResult::TimedOut {
                        elapsed_ms: 0,
                        polls: 0,
                        last_observed: Some(format!(
                            "sleep duration {duration_ms}ms reached zero timeout"
                        )),
                    });
                }

                let sleep_duration = dur.min(wait_remaining(deadline, start));
                wait_sleep_with_cx(cx, sleep_duration, "sleep wait condition").await?;
                wait_checkpoint(cx, "sleep wait condition after timer")?;
                let now = wait_clock_now(cx);
                if dur >= timeout || wait_timed_out(deadline, now) {
                    Ok(WaitConditionResult::TimedOut {
                        elapsed_ms: duration_millis_u64(timeout),
                        polls: 0,
                        last_observed: Some(format!(
                            "sleep duration {duration_ms}ms reached timeout {}ms",
                            duration_millis_u64(timeout)
                        )),
                    })
                } else {
                    Ok(WaitConditionResult::Satisfied {
                        elapsed_ms: wait_elapsed_ms(start, now),
                        polls: 0,
                        context: Some("sleep completed".to_string()),
                    })
                }
            }
            WaitCondition::External { key } => {
                if key.trim().is_empty() {
                    return Ok(WaitConditionResult::Unsupported {
                        reason: "external signal key cannot be empty".to_string(),
                    });
                }

                let Some(registry) = self.external_signals else {
                    return Ok(WaitConditionResult::Unsupported {
                        reason: format!(
                            "External signal '{key}' requires external signal registry; call \
                             WaitConditionExecutor::with_external_signals(registry) before execute()"
                        ),
                    });
                };

                let start = wait_clock_now(cx);
                let deadline = wait_deadline_after(start, timeout, "external")?;
                let mut polls = 0usize;
                let mut interval = self.options.poll_initial;
                loop {
                    wait_checkpoint(cx, "external signal wait")?;
                    let before_poll = wait_clock_now(cx);
                    if wait_poll_forbidden(deadline, before_poll, polls, self.options.max_polls) {
                        return Ok(WaitConditionResult::TimedOut {
                            elapsed_ms: wait_elapsed_ms(start, before_poll),
                            polls,
                            last_observed: Some(format!(
                                "external signal '{key}' not fired within {}ms",
                                timeout.as_millis()
                            )),
                        });
                    }

                    polls = polls.saturating_add(1);
                    polls_observed.store(polls, Ordering::Relaxed);
                    let signaled = registry.is_signaled(key);
                    wait_checkpoint(cx, "external signal wait after registry read")?;
                    let observed_at = wait_clock_now(cx);
                    if wait_timed_out(deadline, observed_at) {
                        return Ok(WaitConditionResult::TimedOut {
                            elapsed_ms: wait_elapsed_ms(start, observed_at),
                            polls,
                            last_observed: Some(format!(
                                "external signal '{key}' not fired within {}ms",
                                timeout.as_millis()
                            )),
                        });
                    }
                    if signaled {
                        return Ok(WaitConditionResult::Satisfied {
                            elapsed_ms: wait_elapsed_ms(start, observed_at),
                            polls,
                            context: Some(format!("external signal '{key}' fired")),
                        });
                    }

                    if polls >= self.options.max_polls {
                        return Ok(WaitConditionResult::TimedOut {
                            elapsed_ms: wait_elapsed_ms(start, observed_at),
                            polls,
                            last_observed: Some(format!(
                                "external signal '{key}' not fired within {}ms",
                                timeout.as_millis()
                            )),
                        });
                    }

                    let remaining = wait_remaining(deadline, observed_at);
                    let sleep_duration = interval.min(remaining);
                    if !sleep_duration.is_zero() {
                        wait_sleep_with_cx(cx, sleep_duration, "external signal wait").await?;
                    }
                    interval = interval.saturating_mul(2).min(self.options.poll_max);
                }
            }
        }
    }

    /// Execute a pattern wait condition.
    ///
    /// Polls pane text using PaneWaiter, runs pattern detection, and checks
    /// for the specified rule_id. Stops early on match.
    async fn execute_pattern_wait(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        rule_id: &str,
        timeout: Duration,
        polls_observed: &AtomicUsize,
    ) -> crate::Result<WaitConditionResult> {
        if matches!(self.pattern_engine, WaitPatternEngine::Unavailable) {
            return Ok(WaitConditionResult::Unsupported {
                reason: "pattern wait requires the configured pattern engine".to_string(),
            });
        }
        let start = wait_clock_now(cx);
        let deadline = wait_deadline_after(start, timeout, "pattern")?;
        let mut polls = 0usize;
        let mut interval = self.options.poll_initial;
        let mut last_detection_summary: Option<String> = None;

        let timeout_ms = duration_millis_u64(timeout);
        tracing::info!(pane_id, rule_id, timeout_ms, "pattern_wait start");

        loop {
            wait_checkpoint(cx, "pattern wait")?;
            let before_poll = wait_clock_now(cx);
            if wait_poll_forbidden(deadline, before_poll, polls, self.options.max_polls) {
                return Ok(WaitConditionResult::TimedOut {
                    elapsed_ms: wait_elapsed_ms(start, before_poll),
                    polls,
                    last_observed: last_detection_summary,
                });
            }
            polls = polls.saturating_add(1);
            polls_observed.store(polls, Ordering::Relaxed);

            let text_result = self
                .source
                .get_text_tail_with_cx(cx, pane_id, false, self.options.tail_lines)
                .await;
            wait_checkpoint(cx, "pattern wait after pane read")?;
            let text = text_result?;
            let after_read = wait_clock_now(cx);
            if wait_timed_out(deadline, after_read) {
                return Ok(WaitConditionResult::TimedOut {
                    elapsed_ms: wait_elapsed_ms(start, after_read),
                    polls,
                    last_observed: last_detection_summary,
                });
            }
            let tail = tail_text(&text, self.options.tail_lines);

            // Run pattern detection
            let detections = match &self.pattern_engine {
                WaitPatternEngine::Borrowed(engine) => engine.detect(tail),
                WaitPatternEngine::Shared(engine) => engine.read().await.detect(tail),
                WaitPatternEngine::Unavailable => unreachable!("pattern engine checked above"),
            };
            wait_checkpoint(cx, "pattern wait after detection")?;
            let observed_at = wait_clock_now(cx);
            if wait_timed_out(deadline, observed_at) {
                return Ok(WaitConditionResult::TimedOut {
                    elapsed_ms: wait_elapsed_ms(start, observed_at),
                    polls,
                    last_observed: last_detection_summary,
                });
            }

            // Check for matching rule
            if detections
                .iter()
                .any(|detection| detection.rule_id == rule_id)
            {
                let elapsed_ms = wait_elapsed_ms(start, observed_at);
                tracing::info!(pane_id, rule_id, elapsed_ms, polls, "pattern_wait matched");
                return Ok(WaitConditionResult::Satisfied {
                    elapsed_ms,
                    polls,
                    context: Some(format!("matched rule {rule_id}")),
                });
            }

            // Update last detection summary for debugging
            if !detections.is_empty() {
                let rule_ids: Vec<&str> = detections.iter().map(|d| d.rule_id.as_str()).collect();
                last_detection_summary = Some(format!("detected: [{}]", rule_ids.join(", ")));
            }

            // Check timeout
            if polls >= self.options.max_polls {
                let elapsed_ms = wait_elapsed_ms(start, observed_at);
                tracing::info!(pane_id, rule_id, elapsed_ms, polls, "pattern_wait timeout");
                return Ok(WaitConditionResult::TimedOut {
                    elapsed_ms,
                    polls,
                    last_observed: last_detection_summary,
                });
            }

            // Sleep with backoff
            let remaining = wait_remaining(deadline, observed_at);
            let sleep_duration = interval.min(remaining);
            if !sleep_duration.is_zero() {
                wait_sleep_with_cx(cx, sleep_duration, "pattern wait").await?;
            }

            interval = interval.saturating_mul(2);
            if interval > self.options.poll_max {
                interval = self.options.poll_max;
            }
        }
    }

    /// Execute a pane idle wait condition.
    ///
    /// Primary: Uses OSC 133 state to detect prompt (deterministic).
    /// Fallback: Uses heuristic prompt matching if OSC 133 unavailable.
    async fn execute_pane_idle_wait(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        idle_threshold_ms: u64,
        timeout: Duration,
        polls_observed: &AtomicUsize,
    ) -> crate::Result<WaitConditionResult> {
        let start = wait_clock_now(cx);
        let deadline = wait_deadline_after(start, timeout, "pane_idle")?;
        let mut polls = 0usize;
        let mut interval = self.options.poll_initial;
        let idle_threshold = Duration::from_millis(idle_threshold_ms);

        // Track when we first observed idle state (for threshold)
        let mut idle_since: Option<RuntimeTime> = None;
        #[allow(unused_assignments)]
        let mut last_state_desc: Option<String> = None;

        let timeout_ms = duration_millis_u64(timeout);
        tracing::info!(
            pane_id,
            idle_threshold_ms,
            timeout_ms,
            has_osc_state = self.osc_state.is_some(),
            "pane_idle_wait start"
        );

        loop {
            wait_checkpoint(cx, "pane idle wait")?;
            let before_poll = wait_clock_now(cx);
            if wait_poll_forbidden(deadline, before_poll, polls, self.options.max_polls) {
                return Ok(WaitConditionResult::TimedOut {
                    elapsed_ms: wait_elapsed_ms(start, before_poll),
                    polls,
                    last_observed: last_state_desc,
                });
            }
            polls = polls.saturating_add(1);
            polls_observed.store(polls, Ordering::Relaxed);

            // Check idle state
            let state_result = self.check_idle_state(cx, pane_id).await;
            wait_checkpoint(cx, "pane idle wait after state read")?;
            let (is_idle, state_desc) = state_result?;
            let observed_at = wait_clock_now(cx);
            if wait_timed_out(deadline, observed_at) {
                return Ok(WaitConditionResult::TimedOut {
                    elapsed_ms: wait_elapsed_ms(start, observed_at),
                    polls,
                    last_observed: last_state_desc,
                });
            }
            last_state_desc = Some(state_desc.clone());

            if is_idle {
                // Track idle duration
                let idle_start = idle_since.get_or_insert(observed_at);
                let idle_duration = wait_elapsed(*idle_start, observed_at);

                if idle_duration >= idle_threshold {
                    let elapsed_ms = wait_elapsed_ms(start, observed_at);
                    tracing::info!(
                        pane_id,
                        elapsed_ms,
                        polls,
                        idle_duration_ms = %idle_duration.as_millis(),
                        state = %state_desc,
                        "pane_idle_wait satisfied"
                    );
                    return Ok(WaitConditionResult::Satisfied {
                        elapsed_ms,
                        polls,
                        context: Some(format!(
                            "idle for {}ms ({})",
                            idle_duration.as_millis(),
                            state_desc
                        )),
                    });
                }
            } else {
                // Reset idle tracking - activity detected
                idle_since = None;
            }

            // Check timeout
            if polls >= self.options.max_polls {
                let elapsed_ms = wait_elapsed_ms(start, observed_at);
                tracing::info!(pane_id, elapsed_ms, polls, "pane_idle_wait timeout");
                return Ok(WaitConditionResult::TimedOut {
                    elapsed_ms,
                    polls,
                    last_observed: last_state_desc,
                });
            }

            // Sleep with backoff
            let remaining = wait_remaining(deadline, observed_at);
            let sleep_duration = interval.min(remaining);
            if !sleep_duration.is_zero() {
                wait_sleep_with_cx(cx, sleep_duration, "pane idle wait").await?;
            }

            interval = interval.saturating_mul(2);
            if interval > self.options.poll_max {
                interval = self.options.poll_max;
            }
        }
    }

    /// Check if pane is currently idle.
    ///
    /// Returns (is_idle, description) for logging/debugging.
    async fn check_idle_state(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
    ) -> crate::Result<(bool, String)> {
        if let Some(source) = self.idle_source {
            return source.observe_idle_with_cx(cx, pane_id).await;
        }
        // Primary: Use OSC 133 state if available
        if let Some(osc_state) = self.osc_state {
            let shell_state = &osc_state.state;
            let is_idle = shell_state.is_at_prompt();
            let desc = format!("osc133:{shell_state:?}");
            return Ok((is_idle, desc));
        }

        // Fallback: Use heuristic prompt detection
        if self.options.allow_idle_heuristics {
            let text_result = self
                .source
                .get_text_tail_with_cx(cx, pane_id, false, self.options.tail_lines.min(10))
                .await;
            wait_checkpoint(cx, "pane idle heuristic after pane read")?;
            let text = text_result?;
            let (is_idle, desc) = heuristic_idle_check(&text, self.options.tail_lines);
            return Ok((is_idle, format!("heuristic:{desc}")));
        }

        // No idle detection available
        Ok((false, "no_osc133_no_heuristics".to_string()))
    }

    /// Execute a stable tail wait condition.
    ///
    /// Waits until the tail content remains unchanged for `stable_for_ms`.
    async fn execute_stable_tail_wait(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        stable_for_ms: u64,
        timeout: Duration,
        polls_observed: &AtomicUsize,
    ) -> crate::Result<WaitConditionResult> {
        let start = wait_clock_now(cx);
        let deadline = wait_deadline_after(start, timeout, "stable_tail")?;
        let mut polls = 0usize;
        let mut interval = self.options.poll_initial;
        let stable_for = Duration::from_millis(stable_for_ms);

        let mut last_hash: Option<u64> = None;
        let mut last_change_at = start;
        let mut last_tail_len: usize = 0;

        let timeout_ms = duration_millis_u64(timeout);
        tracing::info!(pane_id, stable_for_ms, timeout_ms, "stable_tail_wait start");

        loop {
            wait_checkpoint(cx, "stable tail wait")?;
            let before_poll = wait_clock_now(cx);
            if wait_poll_forbidden(deadline, before_poll, polls, self.options.max_polls) {
                let last_observed = last_hash.map(|hash| {
                    format!(
                        "last_hash={:016x} tail_len={} stable_for_ms={}",
                        hash, last_tail_len, stable_for_ms
                    )
                });
                return Ok(WaitConditionResult::TimedOut {
                    elapsed_ms: wait_elapsed_ms(start, before_poll),
                    polls,
                    last_observed,
                });
            }
            polls = polls.saturating_add(1);
            polls_observed.store(polls, Ordering::Relaxed);

            let text_result = self
                .source
                .get_text_tail_with_cx(cx, pane_id, false, self.options.tail_lines)
                .await;
            wait_checkpoint(cx, "stable tail wait after pane read")?;
            let text = text_result?;
            let observed_at = wait_clock_now(cx);
            if wait_timed_out(deadline, observed_at) {
                let last_observed = last_hash.map(|hash| {
                    format!(
                        "last_hash={:016x} tail_len={} stable_for_ms={}",
                        hash, last_tail_len, stable_for_ms
                    )
                });
                return Ok(WaitConditionResult::TimedOut {
                    elapsed_ms: wait_elapsed_ms(start, observed_at),
                    polls,
                    last_observed,
                });
            }
            let tail = tail_text(&text, self.options.tail_lines);
            let tail_hash = stable_hash(tail.as_bytes());
            let tail_len = tail.len();
            wait_checkpoint(cx, "stable tail wait after hashing")?;
            let decision_at = wait_clock_now(cx);
            if wait_timed_out(deadline, decision_at) {
                let last_observed = last_hash.map(|hash| {
                    format!(
                        "last_hash={:016x} tail_len={} stable_for_ms={}",
                        hash, last_tail_len, stable_for_ms
                    )
                });
                return Ok(WaitConditionResult::TimedOut {
                    elapsed_ms: wait_elapsed_ms(start, decision_at),
                    polls,
                    last_observed,
                });
            }

            if let Some(prev_hash) = last_hash {
                if prev_hash == tail_hash {
                    let stable_duration = wait_elapsed(last_change_at, decision_at);
                    if stable_duration >= stable_for {
                        let elapsed_ms = wait_elapsed_ms(start, decision_at);
                        tracing::info!(
                            pane_id,
                            elapsed_ms,
                            polls,
                            stable_duration_ms = %stable_duration.as_millis(),
                            tail_len,
                            "stable_tail_wait satisfied"
                        );
                        return Ok(WaitConditionResult::Satisfied {
                            elapsed_ms,
                            polls,
                            context: Some(format!(
                                "stable for {}ms (tail_len={}, hash={:016x})",
                                stable_duration.as_millis(),
                                tail_len,
                                tail_hash
                            )),
                        });
                    }
                } else {
                    last_change_at = decision_at;
                }
            } else {
                last_change_at = decision_at;
            }

            last_hash = Some(tail_hash);
            if tail_len != last_tail_len {
                last_tail_len = tail_len;
            }

            if polls >= self.options.max_polls {
                let elapsed_ms = wait_elapsed_ms(start, decision_at);
                tracing::info!(pane_id, elapsed_ms, polls, "stable_tail_wait timeout");
                let last_observed = last_hash.map(|hash| {
                    let tail_len = last_tail_len;
                    format!(
                        "last_hash={:016x} tail_len={} stable_for_ms={}",
                        hash, tail_len, stable_for_ms
                    )
                });
                return Ok(WaitConditionResult::TimedOut {
                    elapsed_ms,
                    polls,
                    last_observed,
                });
            }

            let remaining = wait_remaining(deadline, decision_at);
            let sleep_duration = interval.min(remaining);
            if !sleep_duration.is_zero() {
                wait_sleep_with_cx(cx, sleep_duration, "stable tail wait").await?;
            }

            interval = interval.saturating_mul(2);
            if interval > self.options.poll_max {
                interval = self.options.poll_max;
            }
        }
    }

    async fn execute_text_match_wait(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        matcher: &TextMatch,
        timeout: Duration,
        polls_observed: &AtomicUsize,
    ) -> crate::Result<WaitConditionResult> {
        let start = wait_clock_now(cx);
        let deadline = wait_deadline_after(start, timeout, "text_match")?;
        if wait_poll_forbidden(deadline, start, 0, self.options.max_polls) {
            return Ok(WaitConditionResult::TimedOut {
                elapsed_ms: 0,
                polls: 0,
                last_observed: Some(format!("timeout {}", matcher.description())),
            });
        }
        let matcher_result = matcher.to_wait_matcher();
        wait_checkpoint(cx, "text match wait after matcher preparation")?;
        let prepared_at = wait_clock_now(cx);
        if wait_timed_out(deadline, prepared_at) {
            return Ok(WaitConditionResult::TimedOut {
                elapsed_ms: wait_elapsed_ms(start, prepared_at),
                polls: 0,
                last_observed: Some(format!("timeout {}", matcher.description())),
            });
        }
        let wait_matcher = matcher_result?;
        let counted_source = CountingWaitSource {
            source: self.source,
            polls: polls_observed,
        };
        let waiter = PaneWaiter::new(&counted_source).with_options(WaitOptions {
            tail_lines: self.options.tail_lines,
            escapes: false,
            poll_initial: self.options.poll_initial,
            poll_max: self.options.poll_max,
            max_polls: self.options.max_polls,
        });

        let wait_result = waiter
            .wait_for_with_cx(
                cx,
                pane_id,
                &wait_matcher,
                wait_remaining(deadline, prepared_at),
            )
            .await;
        wait_checkpoint(cx, "text match wait after pane wait")?;
        let result = wait_result?;
        let observed_at = wait_clock_now(cx);
        if wait_timed_out(deadline, observed_at) {
            let polls = match &result {
                WaitResult::Matched { polls, .. }
                | WaitResult::TimedOut { polls, .. }
                | WaitResult::Cancelled { polls, .. } => *polls,
            };
            return Ok(WaitConditionResult::TimedOut {
                elapsed_ms: wait_elapsed_ms(start, observed_at),
                polls,
                last_observed: Some(format!("timeout {}", matcher.description())),
            });
        }
        match result {
            WaitResult::Matched { elapsed_ms, polls } => Ok(WaitConditionResult::Satisfied {
                elapsed_ms,
                polls,
                context: Some(format!("matched {}", matcher.description())),
            }),
            WaitResult::TimedOut {
                elapsed_ms, polls, ..
            } => Ok(WaitConditionResult::TimedOut {
                elapsed_ms,
                polls,
                last_observed: Some(format!("timeout {}", matcher.description())),
            }),
            WaitResult::Cancelled {
                reason: _reason,
                polls,
            } => {
                tracing::info!(pane_id, polls, "text match wait cancelled");
                if let Err(error) = cx.checkpoint() {
                    Err(wait_cancelled(cx, "text match wait", &error))
                } else {
                    Err(crate::Error::Workflow(
                        crate::error::WorkflowError::Aborted(
                            "text match wait cancelled (error_class=pane_wait_cancelled)"
                                .to_string(),
                        ),
                    ))
                }
            }
        }
    }
}

/// Heuristic idle check based on pane text patterns.
///
/// This is a best-effort fallback when OSC 133 shell integration is not available.
/// It looks for common shell prompt patterns in the last few lines.
///
/// Returns (is_idle, description) where description explains the heuristic result.
#[allow(clippy::items_after_statements)]
pub(super) fn heuristic_idle_check(text: &str, tail_lines: usize) -> (bool, String) {
    let tail = tail_text(text, tail_lines.min(10)); // Only check last 10 lines for heuristics
    let last_line = tail.lines().last().unwrap_or("");
    let trimmed = last_line.trim_end();

    // Common prompt endings that suggest idle state
    // Note: These are intentionally broad and may have false positives
    const PROMPT_ENDINGS: [&str; 7] = [
        "$ ",   // bash/sh default
        "# ",   // root prompt
        "> ",   // zsh/fish
        "% ",   // tcsh/zsh
        ">>> ", // Python REPL
        "... ", // Python continuation
        "❯ ",   // starship/custom
    ];

    // Check if line ends with a prompt pattern (with trailing space for cursor position)
    // We check the UNTRIMMED last_line to preserve trailing space significance
    for ending in PROMPT_ENDINGS {
        if last_line.ends_with(ending) {
            return (true, format!("ends_with_prompt({})", ending.trim()));
        }
    }

    // Also check trimmed line for prompts where trailing space was stripped,
    // but only if the line looks like a shell prompt (contains @ or : typical of user@host:path)
    // This avoids false positives like "Progress: 50%" matching "%" prompt
    const PROMPT_CHARS: [char; 5] = ['$', '#', '>', '%', '❯'];
    if let Some(last_char) = trimmed.chars().last() {
        if PROMPT_CHARS.contains(&last_char) {
            // Require prompt-like context: user@host pattern or very short line (just prompt)
            let has_user_host = trimmed.contains('@') && trimmed.contains(':');
            let is_short_prompt = trimmed.len() <= 3; // e.g., "$ " or "❯"
            if has_user_host || is_short_prompt {
                return (true, format!("ends_with_prompt_char({last_char})"));
            }
        }
    }

    // Check for empty or whitespace-only last line (might indicate prompt)
    if trimmed.is_empty() && !tail.is_empty() {
        // Look at second-to-last line (raw, with trailing spaces)
        let lines: Vec<&str> = tail.lines().collect();
        if lines.len() >= 2 {
            let prev_line_raw = lines[lines.len() - 2];
            for ending in PROMPT_ENDINGS {
                if prev_line_raw.ends_with(ending) {
                    return (true, format!("prev_line_prompt({})", ending.trim()));
                }
            }
        }
    }

    (
        false,
        format!(
            "no_prompt_detected(last_len={},last_hash={:016x})",
            trimmed.len(),
            stable_hash(trimmed.as_bytes())
        ),
    )
}

/// Test utility that truncates a string without splitting UTF-8.
///
/// `max_len` is measured in bytes. When `s` exceeds the budget the
/// prefix is cut at the largest UTF-8 char boundary at or below
/// `max_len - 3` so multi-byte codepoints (Cyrillic, CJK, emoji) do
/// not panic the slice. Production wait diagnostics deliberately retain only
/// structural lengths and hashes, never arbitrary pane content.
#[cfg(test)]
pub(super) fn truncate_for_log(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        return s.to_string();
    }
    let budget = max_len.saturating_sub(3).min(s.len());
    let mut boundary = budget;
    while boundary > 0 && !s.is_char_boundary(boundary) {
        boundary -= 1;
    }
    format!("{}...", &s[..boundary])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::{Osc133State, ShellState};
    use crate::patterns::{AgentType, PatternEngine, PatternPack, RuleDef, Severity};
    use crate::runtime_async::CompatRuntime;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // ========================================================================
    // MockPaneSource (local copy for wait_execution tests)
    // ========================================================================

    struct MockPaneSource {
        texts: StdMutex<Vec<String>>,
        call_count: AtomicUsize,
    }

    impl MockPaneSource {
        fn new(texts: Vec<String>) -> Self {
            Self {
                texts: StdMutex::new(texts),
                call_count: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.call_count.load(Ordering::Relaxed)
        }
    }

    impl crate::wezterm::PaneTextSource for MockPaneSource {
        type Fut<'a> =
            std::pin::Pin<Box<dyn std::future::Future<Output = crate::Result<String>> + Send + 'a>>;

        fn get_text(&self, _pane_id: u64, _escapes: bool) -> Self::Fut<'_> {
            let count = self.call_count.fetch_add(1, Ordering::Relaxed);
            let texts = self.texts.lock().unwrap();
            let text = if count < texts.len() {
                texts[count].clone()
            } else {
                texts.last().cloned().unwrap_or_default()
            };
            Box::pin(async move { Ok(text) })
        }
    }

    struct ScriptedIdleSource {
        observations: Vec<Option<bool>>,
        calls: AtomicUsize,
    }

    impl PaneIdleSource for ScriptedIdleSource {
        fn observe_idle_with_cx<'a>(
            &'a self,
            _cx: &'a crate::cx::Cx,
            _pane_id: u64,
        ) -> BoxFuture<'a, crate::Result<(bool, String)>> {
            let call = self.calls.fetch_add(1, Ordering::Relaxed);
            let observation = self
                .observations
                .get(call)
                .or_else(|| self.observations.last())
                .copied()
                .flatten();
            Box::pin(async move {
                observation
                    .map(|idle| (idle, "fresh semantic observation".to_string()))
                    .ok_or_else(|| {
                        crate::Error::Wezterm(crate::error::WeztermError::CommandFailed(
                            "live semantic source unavailable".to_string(),
                        ))
                    })
            })
        }
    }

    struct CancelOnReadPaneSource {
        cancel_cx: crate::cx::Cx,
        text: String,
    }

    impl CancelOnReadPaneSource {
        fn new(cancel_cx: crate::cx::Cx, text: impl Into<String>) -> Self {
            Self {
                cancel_cx,
                text: text.into(),
            }
        }
    }

    impl crate::wezterm::PaneTextSource for CancelOnReadPaneSource {
        type Fut<'a> =
            std::pin::Pin<Box<dyn std::future::Future<Output = crate::Result<String>> + Send + 'a>>;

        fn get_text(&self, _pane_id: u64, _escapes: bool) -> Self::Fut<'_> {
            let cancel_cx = self.cancel_cx.clone();
            let text = self.text.clone();
            Box::pin(async move {
                cancel_cx.cancel_with(
                    crate::outcome::CancelKind::User,
                    Some("SECRET post-read cancellation detail"),
                );
                Ok(text)
            })
        }
    }

    struct CancelAndFailPaneSource {
        cancel_cx: crate::cx::Cx,
    }

    impl crate::wezterm::PaneTextSource for CancelAndFailPaneSource {
        type Fut<'a> =
            std::pin::Pin<Box<dyn std::future::Future<Output = crate::Result<String>> + Send + 'a>>;

        fn get_text(&self, _pane_id: u64, _escapes: bool) -> Self::Fut<'_> {
            let cancel_cx = self.cancel_cx.clone();
            Box::pin(async move {
                cancel_cx.cancel_with(
                    crate::outcome::CancelKind::User,
                    Some("SECRET cancellation concurrent with backend failure"),
                );
                Err(crate::Error::Workflow(
                    crate::error::WorkflowError::Aborted(
                        "SECRET pane backend failure must not win".to_string(),
                    ),
                ))
            })
        }
    }

    struct DelayedPaneSource {
        delay: Duration,
        text: String,
    }

    impl DelayedPaneSource {
        fn new(delay: Duration, text: impl Into<String>) -> Self {
            Self {
                delay,
                text: text.into(),
            }
        }
    }

    impl crate::wezterm::PaneTextSource for DelayedPaneSource {
        type Fut<'a> =
            std::pin::Pin<Box<dyn std::future::Future<Output = crate::Result<String>> + Send + 'a>>;

        fn get_text(&self, _pane_id: u64, _escapes: bool) -> Self::Fut<'_> {
            let text = self.text.clone();
            Box::pin(async move { Ok(text) })
        }

        fn get_text_with_cx<'a>(
            &'a self,
            cx: &'a crate::cx::Cx,
            _pane_id: u64,
            _escapes: bool,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = crate::Result<String>> + Send + 'a>>
        where
            Self: 'a + Sync,
        {
            let delay = self.delay;
            let text = self.text.clone();
            Box::pin(async move {
                wait_sleep_with_cx(cx, delay, "delayed pane source").await?;
                Ok(text)
            })
        }
    }

    fn test_runtime() -> crate::runtime_async::Runtime {
        crate::runtime_async::RuntimeBuilder::multi_thread()
            .build()
            .unwrap()
    }

    // ========================================================================
    // WaitConditionResult Tests
    // ========================================================================

    #[test]
    fn wait_condition_result_satisfied_is_satisfied() {
        let result = WaitConditionResult::Satisfied {
            elapsed_ms: 100,
            polls: 5,
            context: Some("matched".to_string()),
        };
        assert!(result.is_satisfied());
        assert!(!result.is_timed_out());
        assert_eq!(result.elapsed_ms(), Some(100));
    }

    #[test]
    fn wait_condition_result_timed_out_is_timed_out() {
        let result = WaitConditionResult::TimedOut {
            elapsed_ms: 5000,
            polls: 100,
            last_observed: Some("some state".to_string()),
        };
        assert!(!result.is_satisfied());
        assert!(result.is_timed_out());
        assert_eq!(result.elapsed_ms(), Some(5000));
    }

    #[test]
    fn wait_condition_result_unsupported_has_no_elapsed() {
        let result = WaitConditionResult::Unsupported {
            reason: "not implemented".to_string(),
        };
        assert!(!result.is_satisfied());
        assert!(!result.is_timed_out());
        assert_eq!(result.elapsed_ms(), None);
    }

    #[test]
    fn wait_condition_result_satisfied_with_no_context() {
        let result = WaitConditionResult::Satisfied {
            elapsed_ms: 0,
            polls: 1,
            context: None,
        };
        assert!(result.is_satisfied());
        assert_eq!(result.elapsed_ms(), Some(0));
    }

    #[test]
    fn wait_condition_result_timed_out_with_no_observed() {
        let result = WaitConditionResult::TimedOut {
            elapsed_ms: 10000,
            polls: 50,
            last_observed: None,
        };
        assert!(result.is_timed_out());
        assert_eq!(result.elapsed_ms(), Some(10000));
    }

    // ========================================================================
    // WaitConditionOptions Tests
    // ========================================================================

    #[test]
    fn wait_condition_options_defaults() {
        let opts = WaitConditionOptions::default();
        assert_eq!(opts.tail_lines, 200);
        assert_eq!(opts.poll_initial, Duration::from_millis(50));
        assert_eq!(opts.poll_max, Duration::from_secs(1));
        assert_eq!(opts.max_polls, 10_000);
        assert!(opts.allow_idle_heuristics);
    }

    #[test]
    fn wait_condition_options_custom() {
        let opts = WaitConditionOptions {
            tail_lines: 50,
            poll_initial: Duration::from_millis(10),
            poll_max: Duration::from_millis(500),
            max_polls: 100,
            allow_idle_heuristics: false,
        };
        assert_eq!(opts.tail_lines, 50);
        assert_eq!(opts.poll_initial, Duration::from_millis(10));
        assert!(!opts.allow_idle_heuristics);
    }

    #[test]
    fn duration_millis_u64_saturates_huge_duration() {
        assert_eq!(duration_millis_u64(Duration::from_millis(42)), 42);
        assert_eq!(duration_millis_u64(Duration::from_secs(u64::MAX)), u64::MAX);
    }

    // ========================================================================
    // truncate_for_log Tests
    // ========================================================================

    #[test]
    fn truncate_for_log_short_string() {
        assert_eq!(truncate_for_log("hello", 10), "hello");
    }

    #[test]
    fn truncate_for_log_exact_length() {
        assert_eq!(truncate_for_log("hello", 5), "hello");
    }

    #[test]
    fn truncate_for_log_truncates_long_string() {
        let result = truncate_for_log("hello world this is a long string", 10);
        assert!(result.ends_with("..."));
        assert!(result.len() <= 10);
    }

    #[test]
    fn truncate_for_log_empty_string() {
        assert_eq!(truncate_for_log("", 10), "");
    }

    #[test]
    fn truncate_for_log_zero_max() {
        let result = truncate_for_log("hello", 0);
        assert!(result.ends_with("..."));
    }

    #[test]
    fn truncate_for_log_max_three() {
        // max_len=3 means saturating_sub(3)=0, so we get "..."
        let result = truncate_for_log("hello", 3);
        assert_eq!(result, "...");
    }

    #[test]
    fn truncate_for_log_does_not_panic_on_emoji_at_boundary() {
        // Regression: the prior implementation sliced by byte index
        // at `max_len - 3`, which on a 4-byte codepoint landed mid-
        // char and panicked with "byte index is not a char boundary".
        // The fix snaps `boundary` down to the largest valid
        // char-boundary at or below `max_len - 3`.
        let result = truncate_for_log("🎉ab", 5);
        assert!(
            result.ends_with("..."),
            "emoji input must truncate to suffix '...'; got {result:?}"
        );
        // The fix snaps to byte 0 (below the 🎉's 4-byte footprint)
        // and emits just the ellipsis rather than panicking.
        assert!(
            !result.contains('\u{FFFD}'),
            "truncation must not introduce replacement chars"
        );
    }

    #[test]
    fn truncate_for_log_does_not_panic_on_cyrillic_at_boundary() {
        // Cyrillic chars are 2 bytes. Pick a max_len that lands
        // mid-char to exercise the boundary snap.
        let input = "привет мир"; // 19 bytes
        for max_len in 4..=19 {
            let result = truncate_for_log(input, max_len);
            // Either the full string or a truncated prefix + "..."
            assert!(
                result == input || result.ends_with("..."),
                "truncate_for_log({input:?}, {max_len}) produced unexpected output {result:?}"
            );
        }
    }

    #[test]
    fn truncate_for_log_does_not_panic_on_cjk_at_boundary() {
        // CJK chars are 3 bytes. Walk every possible boundary.
        let input = "日本語テスト"; // 6 chars × 3 bytes = 18 bytes
        for max_len in 0..=20 {
            let _ = truncate_for_log(input, max_len);
        }
    }

    #[test]
    fn truncate_for_log_max_len_below_ellipsis_emits_ellipsis_only() {
        // max_len < 3 previously produced "..." (length 3, greater
        // than the requested budget). The fix keeps the same output
        // — this is acceptable for a logging helper — but cements it
        // as a regression guard.
        assert_eq!(truncate_for_log("x", 0), "...");
        assert_eq!(truncate_for_log("xy", 1), "...");
        assert_eq!(truncate_for_log("xyz", 2), "...");
    }

    #[test]
    fn truncate_for_log_exact_utf8_boundary_preserves_budgeted_prefix() {
        // `max_len - 3` lands exactly on a valid UTF-8 boundary here:
        // "пр" is 4 bytes. We should preserve that full prefix rather
        // than backing off an extra character.
        assert_eq!(truncate_for_log("привет", 7), "пр...");
    }

    // ========================================================================
    // heuristic_idle_check Tests
    // ========================================================================

    #[test]
    fn heuristic_idle_detects_bash_prompt() {
        let text = "some output\nuser@host:~/dir$ ";
        let (is_idle, desc) = heuristic_idle_check(text, 10);
        assert!(is_idle, "should detect bash prompt: {desc}");
        assert!(desc.contains("prompt"), "desc: {desc}");
    }

    #[test]
    fn heuristic_idle_detects_root_prompt() {
        let text = "output\nroot@server:/# ";
        let (is_idle, desc) = heuristic_idle_check(text, 10);
        assert!(is_idle, "should detect root prompt: {desc}");
    }

    #[test]
    fn heuristic_idle_detects_zsh_prompt() {
        let text = "output\nuser@host:~/dir% ";
        let (is_idle, desc) = heuristic_idle_check(text, 10);
        assert!(is_idle, "should detect zsh prompt: {desc}");
    }

    #[test]
    fn heuristic_idle_detects_fish_prompt() {
        let text = "output\nuser@host ~/dir> ";
        let (is_idle, desc) = heuristic_idle_check(text, 10);
        assert!(is_idle, "should detect fish prompt: {desc}");
    }

    #[test]
    fn heuristic_idle_detects_python_repl() {
        let text = "Python 3.11.0\n>>> ";
        let (is_idle, desc) = heuristic_idle_check(text, 10);
        assert!(is_idle, "should detect python prompt: {desc}");
    }

    #[test]
    fn heuristic_idle_detects_python_continuation() {
        let text = ">>> def foo():\n... ";
        let (is_idle, desc) = heuristic_idle_check(text, 10);
        assert!(is_idle, "should detect python continuation: {desc}");
    }

    #[test]
    fn heuristic_idle_detects_starship_prompt() {
        let text = "some output\n❯ ";
        let (is_idle, desc) = heuristic_idle_check(text, 10);
        assert!(is_idle, "should detect starship prompt: {desc}");
    }

    #[test]
    fn heuristic_idle_rejects_running_command() {
        let text = "Compiling frankenterm v0.1.0\nBuilding [=====>] 50/100";
        let (is_idle, desc) = heuristic_idle_check(text, 10);
        assert!(!is_idle, "should not detect prompt in build output: {desc}");
    }

    #[test]
    fn heuristic_idle_rejects_progress_percent() {
        // "%" should NOT match as a prompt when in context like "50%"
        let text = "Downloading: 50%";
        let (is_idle, desc) = heuristic_idle_check(text, 10);
        assert!(!is_idle, "should not false-positive on percentage: {desc}");
    }

    #[test]
    fn heuristic_idle_empty_text() {
        let (is_idle, desc) = heuristic_idle_check("", 10);
        assert!(!is_idle, "empty text is not idle: {desc}");
    }

    #[test]
    fn heuristic_idle_empty_last_line_with_prompt_on_prev() {
        // When last line is empty, checks previous line for prompt
        let text = "user@host:~/dir$ \n";
        let (is_idle, desc) = heuristic_idle_check(text, 10);
        assert!(is_idle, "should detect prompt on previous line: {desc}");
    }

    #[test]
    fn heuristic_idle_short_prompt_char() {
        // Very short prompt (just "$") should be detected
        let text = "output\n$";
        let (is_idle, desc) = heuristic_idle_check(text, 10);
        assert!(is_idle, "should detect short $ prompt: {desc}");
    }

    #[test]
    fn heuristic_idle_user_host_pattern_with_dollar() {
        // user@host:path$ (trimmed, no trailing space)
        let text = "output\nuser@host:~/projects$";
        let (is_idle, desc) = heuristic_idle_check(text, 10);
        assert!(is_idle, "should detect user@host prompt: {desc}");
    }

    #[test]
    fn heuristic_idle_limits_to_10_lines() {
        // Even with tail_lines=200, heuristic only checks last 10
        let mut text = String::new();
        for i in 0..20 {
            text.push_str(&format!("line {i}\n"));
        }
        text.push_str("user@host:~/dir$ ");
        let (is_idle, _) = heuristic_idle_check(&text, 200);
        assert!(is_idle, "should still detect prompt in last 10 lines");
    }

    // ========================================================================
    // WaitConditionExecutor Construction Tests
    // ========================================================================

    #[test]
    fn executor_new_has_default_options() {
        let source = MockPaneSource::new(vec!["text".into()]);
        let engine = PatternEngine::new();
        let executor = WaitConditionExecutor::new(&source, &engine);
        assert!(executor.osc_state.is_none());
        assert_eq!(executor.options.tail_lines, 200);
        assert!(executor.options.allow_idle_heuristics);
    }

    #[test]
    fn executor_with_osc_state() {
        let source = MockPaneSource::new(vec!["text".into()]);
        let engine = PatternEngine::new();
        let osc = Osc133State::new();
        let executor = WaitConditionExecutor::new(&source, &engine).with_osc_state(&osc);
        assert!(executor.osc_state.is_some());
    }

    #[test]
    fn executor_with_custom_options() {
        let source = MockPaneSource::new(vec!["text".into()]);
        let engine = PatternEngine::new();
        let opts = WaitConditionOptions {
            tail_lines: 50,
            poll_initial: Duration::from_millis(10),
            poll_max: Duration::from_millis(100),
            max_polls: 5,
            allow_idle_heuristics: false,
        };
        let executor = WaitConditionExecutor::new(&source, &engine).with_options(opts);
        assert_eq!(executor.options.tail_lines, 50);
        assert_eq!(executor.options.max_polls, 5);
        assert!(!executor.options.allow_idle_heuristics);
    }

    #[test]
    fn shared_executor_uses_configured_packs_and_observes_pack_replacement() {
        let rt = test_runtime();
        rt.block_on(async {
            // PatternEngine::with_packs validates built-in packs, whose rule
            // ids need a reserved agent prefix; only file packs may use custom
            // ones.
            let rule = RuleDef {
                id: "wezterm.workspace.ready".to_string(),
                zone: None,
                agent_type: AgentType::Wezterm,
                event_type: "ready".to_string(),
                severity: Severity::Info,
                anchors: vec!["WORKSPACE_READY".to_string()],
                regex: None,
                description: "Workspace-specific readiness".to_string(),
                remediation: None,
                workflow: None,
                manual_fix: None,
                preview_command: None,
                learn_more_url: None,
            };
            let engine = RwLock::new(
                PatternEngine::with_packs(vec![PatternPack::new(
                    "workspace:test",
                    "1",
                    vec![rule],
                )])
                .unwrap(),
            );
            let source = MockPaneSource::new(vec!["WORKSPACE_READY".to_string()]);
            let executor = WaitConditionExecutor::new_shared(&source, &engine).with_options(
                WaitConditionOptions {
                    max_polls: 1,
                    ..WaitConditionOptions::default()
                },
            );
            let condition = WaitCondition::pattern("wezterm.workspace.ready");
            assert!(
                executor
                    .execute(&condition, 1, Duration::from_secs(1))
                    .await
                    .unwrap()
                    .is_satisfied()
            );

            *engine.write().await = PatternEngine::with_packs(Vec::new()).unwrap();
            assert!(
                executor
                    .execute(&condition, 1, Duration::from_secs(1))
                    .await
                    .unwrap()
                    .is_timed_out()
            );
            assert_eq!(source.calls(), 2);
        });
    }

    #[test]
    fn executor_without_patterns_still_observes_text_and_rejects_pattern_waits() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec!["ready".to_string()]);
        let executor = WaitConditionExecutor::new_without_patterns(&source);
        let unsupported = rt
            .block_on(executor.execute(
                &WaitCondition::pattern("workspace.custom.ready"),
                1,
                Duration::from_secs(1),
            ))
            .unwrap();
        assert!(matches!(
            unsupported,
            WaitConditionResult::Unsupported { .. }
        ));
        assert_eq!(source.calls(), 0, "missing packs must not start polling");
        assert!(
            rt.block_on(executor.execute(
                &WaitCondition::text_match(TextMatch::substring("ready")),
                1,
                Duration::from_secs(1),
            ))
            .unwrap()
            .is_satisfied()
        );
        assert_eq!(source.calls(), 1);
    }

    struct TailRecordingPaneSource {
        requests: StdMutex<Vec<(u64, bool, usize)>>,
    }

    impl PaneTextSource for TailRecordingPaneSource {
        type Fut<'a> = std::future::Ready<crate::Result<String>>;

        fn get_text(&self, _pane_id: u64, _escapes: bool) -> Self::Fut<'_> {
            panic!("workflow waits must not fetch the complete pane history");
        }

        fn get_text_tail_with_cx<'a>(
            &'a self,
            _cx: &'a crate::cx::Cx,
            pane_id: u64,
            escapes: bool,
            tail_lines: usize,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = crate::Result<String>> + Send + 'a>>
        where
            Self: 'a + Sync,
        {
            self.requests
                .lock()
                .unwrap()
                .push((pane_id, escapes, tail_lines));
            Box::pin(async move { Ok("ready\n$ ".to_string()) })
        }
    }

    #[test]
    fn every_workflow_pane_wait_propagates_its_tail_limit() {
        let rt = test_runtime();
        let engine = PatternEngine::with_packs(Vec::new()).unwrap();
        for (condition, expected_limit, satisfied) in [
            (WaitCondition::pattern("absent.rule"), 37, false),
            (WaitCondition::pane_idle(0), 10, true),
            (WaitCondition::stable_tail(0), 37, true),
            (
                WaitCondition::text_match(TextMatch::substring("ready")),
                37,
                true,
            ),
        ] {
            let source = TailRecordingPaneSource {
                requests: StdMutex::new(Vec::new()),
            };
            let executor =
                WaitConditionExecutor::new(&source, &engine).with_options(WaitConditionOptions {
                    tail_lines: 37,
                    poll_initial: Duration::ZERO,
                    poll_max: Duration::ZERO,
                    max_polls: 2,
                    ..WaitConditionOptions::default()
                });
            let result = rt
                .block_on(executor.execute(&condition, 7, Duration::from_secs(5)))
                .unwrap();
            assert_eq!(result.is_satisfied(), satisfied, "{condition:?}");
            let polls = match result {
                WaitConditionResult::Satisfied { polls, .. }
                | WaitConditionResult::TimedOut { polls, .. } => polls,
                other @ WaitConditionResult::Unsupported { .. } => {
                    panic!("unexpected pane-wait result: {other:?}")
                }
            };
            let requests = source.requests.lock().unwrap();
            assert!(!requests.is_empty());
            assert_eq!(requests.len(), polls, "counting wrappers must forward once");
            assert!(
                requests
                    .iter()
                    .all(|request| *request == (7, false, expected_limit)),
                "{requests:?}"
            );
        }
    }

    struct PendingPaneSource;

    impl PaneTextSource for PendingPaneSource {
        type Fut<'a> = std::future::Pending<crate::Result<String>>;

        fn get_text(&self, _pane_id: u64, _escapes: bool) -> Self::Fut<'_> {
            std::future::pending()
        }
    }

    #[test]
    fn every_pane_wait_bounds_a_backend_that_never_returns() {
        let rt = test_runtime();
        let source = PendingPaneSource;
        let engine = PatternEngine::new();
        let executor = WaitConditionExecutor::new(&source, &engine);
        for condition in [
            WaitCondition::pattern("workspace.ready"),
            WaitCondition::pane_idle(0),
            WaitCondition::stable_tail(0),
            WaitCondition::text_match(TextMatch::substring("ready")),
        ] {
            let start = Instant::now();
            let result = rt
                .block_on(executor.execute(&condition, 1, Duration::from_millis(10)))
                .unwrap();
            assert!(
                matches!(result, WaitConditionResult::TimedOut { polls: 1, .. }),
                "{result:?}"
            );
            assert!(start.elapsed() < Duration::from_secs(1));
        }
    }

    #[test]
    fn pane_wait_cancellation_interrupts_a_backend_without_cancellation_support() {
        let rt = test_runtime();
        let cx = crate::cx::for_testing();
        let cancel_cx = cx.clone();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            cancel_cx.cancel_with(crate::outcome::CancelKind::User, Some("pending read test"));
        });
        let source = PendingPaneSource;
        let executor = WaitConditionExecutor::new_without_patterns(&source);
        let start = Instant::now();
        let error = rt
            .block_on(executor.execute_with_cx(
                &cx,
                &WaitCondition::text_match(TextMatch::substring("ready")),
                1,
                Duration::from_secs(30),
            ))
            .expect_err("cancellation must drop the pending backend read");
        canceller.join().unwrap();
        assert_finite_post_read_cancellation(&error);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn shared_pattern_lock_wait_is_bounded_by_the_observation_deadline() {
        let rt = test_runtime();
        rt.block_on(async {
            let engine = RwLock::new(PatternEngine::new());
            let source = MockPaneSource::new(vec!["ready".to_string()]);
            let executor = WaitConditionExecutor::new_shared(&source, &engine);
            let guard = engine.write().await;
            let result = executor
                .execute(
                    &WaitCondition::pattern("workspace.ready"),
                    1,
                    Duration::from_millis(10),
                )
                .await
                .unwrap();
            assert!(
                matches!(result, WaitConditionResult::TimedOut { polls: 1, .. }),
                "{result:?}"
            );
            assert_eq!(source.calls(), 1);
            drop(guard);
        });
    }

    // ========================================================================
    // execute() dispatch: Sleep
    // ========================================================================

    #[test]
    fn execute_sleep_condition() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec![]);
        let engine = PatternEngine::new();
        let executor = WaitConditionExecutor::new(&source, &engine);

        let condition = WaitCondition::Sleep { duration_ms: 10 };
        let result = rt.block_on(executor.execute(&condition, 1, Duration::from_secs(5)));
        let result = result.unwrap();

        assert!(result.is_satisfied());
        if let WaitConditionResult::Satisfied { polls, context, .. } = result {
            assert_eq!(polls, 0);
            assert_eq!(context.as_deref(), Some("sleep completed"));
        }
        // MockPaneSource should not have been called for Sleep
        assert_eq!(source.calls(), 0);
    }

    #[test]
    fn execute_sleep_times_out_when_duration_exceeds_timeout() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec![]);
        let engine = PatternEngine::new();
        let executor = WaitConditionExecutor::new(&source, &engine);

        // Sleep 10 seconds but timeout is 50ms: the condition was not
        // satisfied just because the executor stopped waiting.
        let condition = WaitCondition::Sleep { duration_ms: 10000 };
        let start = Instant::now();
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_millis(50)))
            .unwrap();

        assert!(result.is_timed_out());
        if let WaitConditionResult::TimedOut {
            elapsed_ms,
            polls,
            last_observed,
        } = result
        {
            assert_eq!(elapsed_ms, 50);
            assert_eq!(polls, 0);
            assert!(
                last_observed
                    .as_deref()
                    .is_some_and(|s| s.contains("reached timeout")),
                "unexpected last_observed: {last_observed:?}"
            );
        } else {
            panic!("expected TimedOut");
        }
        // Should complete near 50ms, not 10 seconds
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn execute_sleep_treats_duration_equal_to_timeout_as_timed_out() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec![]);
        let engine = PatternEngine::new();
        let executor = WaitConditionExecutor::new(&source, &engine);
        let condition = WaitCondition::Sleep { duration_ms: 10 };

        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_millis(10)))
            .expect("equal sleep deadline should produce an outcome");

        assert!(result.is_timed_out(), "unexpected result: {result:?}");
        assert_eq!(result.elapsed_ms(), Some(10));
        assert_eq!(source.calls(), 0);
    }

    #[test]
    fn zero_timeout_forbids_every_supported_wait_observation() {
        let rt = test_runtime();
        let rule = RuleDef {
            id: "wezterm.error_detect".to_string(),
            zone: None,
            agent_type: AgentType::Wezterm,
            event_type: "error".to_string(),
            severity: Severity::Warning,
            anchors: vec!["ERROR".to_string()],
            regex: None,
            description: "zero-timeout regression rule".to_string(),
            remediation: None,
            workflow: None,
            manual_fix: None,
            preview_command: None,
            learn_more_url: None,
        };
        let engine = PatternEngine::with_packs(vec![PatternPack::new(
            "test:zero-timeout",
            "1.0.0",
            vec![rule],
        )])
        .expect("zero-timeout pattern pack");
        let source = MockPaneSource::new(vec!["ERROR\n$ ".to_string()]);
        let signals = ExternalSignalRegistry::new();
        signals.signal("already-fired");
        let executor = WaitConditionExecutor::new(&source, &engine).with_external_signals(&signals);
        let conditions = [
            WaitCondition::Pattern {
                pane_id: None,
                rule_id: "wezterm.error_detect".to_string(),
            },
            WaitCondition::PaneIdle {
                pane_id: None,
                idle_threshold_ms: 0,
            },
            WaitCondition::StableTail {
                pane_id: None,
                stable_for_ms: 0,
            },
            WaitCondition::TextMatch {
                pane_id: None,
                matcher: TextMatch::substring("ERROR"),
            },
            WaitCondition::Sleep { duration_ms: 0 },
            WaitCondition::External {
                key: "already-fired".to_string(),
            },
        ];

        rt.block_on(async {
            for condition in &conditions {
                let cx = crate::cx::for_testing();
                let result = executor
                    .execute_with_cx(&cx, condition, 1, Duration::ZERO)
                    .await
                    .expect("zero-timeout wait should produce an outcome");
                assert!(
                    matches!(
                        &result,
                        WaitConditionResult::TimedOut {
                            elapsed_ms: 0,
                            polls: 0,
                            ..
                        }
                    ),
                    "zero timeout must win before observing {condition:?}: {result:?}"
                );
            }
        });
        assert_eq!(
            source.calls(),
            0,
            "zero-timeout waits must not read pane content"
        );
    }

    #[test]
    fn execute_with_cx_sleep_observes_mid_flight_cancel() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec![]);
        let engine = PatternEngine::new();
        let executor = WaitConditionExecutor::new(&source, &engine);

        let cx = crate::cx::for_testing();
        let cancel_cx = cx.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            cancel_cx.cancel_with(
                crate::outcome::CancelKind::User,
                Some("sleep wait cancellation regression"),
            );
        });

        let condition = WaitCondition::Sleep {
            duration_ms: 60_000,
        };
        let start = Instant::now();
        let err = rt
            .block_on(executor.execute_with_cx(&cx, &condition, 1, Duration::from_secs(60)))
            .expect_err("mid-flight Cx cancel should abort sleep wait");

        let _ = handle.join();

        assert!(
            matches!(
                &err,
                crate::Error::Workflow(crate::error::WorkflowError::Aborted(message))
                    if message.contains("sleep wait condition cancelled")
            ),
            "unexpected sleep wait error: {err:?}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "sleep wait should not run until timeout after cancellation"
        );
        assert_eq!(source.calls(), 0);
    }

    // ========================================================================
    // execute() dispatch: External
    // ========================================================================

    #[test]
    fn execute_external_returns_unsupported_without_registry() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec![]);
        let engine = PatternEngine::new();
        let executor = WaitConditionExecutor::new(&source, &engine);

        let condition = WaitCondition::External {
            key: "test_signal".to_string(),
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_secs(1)))
            .unwrap();

        assert!(
            matches!(
                &result,
                WaitConditionResult::Unsupported { reason }
                    if reason.contains("test_signal")
                        && reason.contains("external signal registry")
            ),
            "expected Unsupported mentioning key and registry, got {result:?}"
        );
    }

    #[test]
    fn execute_external_returns_unsupported_for_empty_key() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec![]);
        let engine = PatternEngine::new();
        let registry = ExternalSignalRegistry::new();
        let executor =
            WaitConditionExecutor::new(&source, &engine).with_external_signals(&registry);

        let condition = WaitCondition::External {
            key: " \n ".to_string(),
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_secs(1)))
            .unwrap();

        assert!(
            matches!(
                &result,
                WaitConditionResult::Unsupported { reason }
                    if reason.contains("external signal key cannot be empty")
            ),
            "expected Unsupported for empty key, got {result:?}"
        );
    }

    #[test]
    fn external_signal_registry_contract() {
        let registry = ExternalSignalRegistry::new();
        assert!(registry.is_empty());
        assert!(!registry.is_signaled("build.ready"));

        registry.signal("build.ready");
        assert!(registry.is_signaled("build.ready"));
        assert_eq!(registry.len(), 1);

        registry.signal("build.ready");
        assert_eq!(registry.len(), 1);

        registry.signal("workflow.approved");
        assert_eq!(registry.len(), 2);

        registry.signal(" deploy.ready ");
        assert_eq!(registry.len(), 3);
        assert!(registry.is_signaled("deploy.ready"));
        assert!(registry.is_signaled(" deploy.ready "));
        registry.clear(" deploy.ready ");
        assert!(!registry.is_signaled("deploy.ready"));
        assert_eq!(registry.len(), 2);

        registry.signal(" \t ");
        assert_eq!(registry.len(), 2);
        assert!(!registry.is_signaled(" \t "));

        registry.clear("build.ready");
        assert!(!registry.is_signaled("build.ready"));
        assert!(registry.is_signaled("workflow.approved"));
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn external_signal_registry_recovers_from_poisoned_lock() {
        let registry = ExternalSignalRegistry::new();
        registry.signal("before");

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut fired = registry
                .fired
                .lock()
                .expect("test signal registry should start unpoisoned");
            fired.insert("during".to_string());
            panic!("poison external signal registry");
        }));
        assert!(result.is_err());

        assert!(registry.is_signaled("before"));
        assert!(registry.is_signaled("during"));
        assert_eq!(registry.len(), 2);

        registry.signal("after");
        assert!(registry.is_signaled("after"));
        registry.clear("during");
        assert!(!registry.is_signaled("during"));
        assert_eq!(registry.len(), 2);
    }

    #[test]
    fn ft_6gqga_execute_external_returns_satisfied_when_signal_prefired() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec![]);
        let engine = PatternEngine::new();
        let registry = ExternalSignalRegistry::new();
        registry.signal("approved");
        let executor =
            WaitConditionExecutor::new(&source, &engine).with_external_signals(&registry);

        let condition = WaitCondition::External {
            key: "approved".to_string(),
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_secs(1)))
            .unwrap();

        assert!(result.is_satisfied(), "expected Satisfied, got {result:?}");
        if let WaitConditionResult::Satisfied { context, .. } = &result {
            assert!(
                context.as_deref().unwrap_or("").contains("approved"),
                "context should name the fired signal: {context:?}"
            );
        }
    }

    #[test]
    fn ft_6gqga_execute_external_returns_timed_out_when_signal_never_fires() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec![]);
        let engine = PatternEngine::new();
        let registry = ExternalSignalRegistry::new();
        let opts = WaitConditionOptions {
            poll_initial: Duration::from_millis(1),
            poll_max: Duration::from_millis(5),
            max_polls: 100,
            ..WaitConditionOptions::default()
        };
        let executor = WaitConditionExecutor::new(&source, &engine)
            .with_external_signals(&registry)
            .with_options(opts);

        let condition = WaitCondition::External {
            key: "never_fires".to_string(),
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_millis(20)))
            .unwrap();

        assert!(result.is_timed_out(), "expected TimedOut, got {result:?}");
        if let WaitConditionResult::TimedOut { last_observed, .. } = &result {
            assert!(
                last_observed
                    .as_deref()
                    .unwrap_or("")
                    .contains("never_fires"),
                "last_observed should name the unfired signal: {last_observed:?}"
            );
        }
    }

    #[test]
    fn execute_with_cx_external_observes_mid_flight_cancel() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec![]);
        let engine = PatternEngine::new();
        let registry = ExternalSignalRegistry::new();
        let opts = WaitConditionOptions {
            poll_initial: Duration::from_millis(5),
            poll_max: Duration::from_millis(50),
            max_polls: 10_000,
            ..WaitConditionOptions::default()
        };
        let executor = WaitConditionExecutor::new(&source, &engine)
            .with_external_signals(&registry)
            .with_options(opts);

        let cx = crate::cx::for_testing();
        let cancel_cx = cx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            cancel_cx.cancel_with(
                crate::outcome::CancelKind::User,
                Some("external wait cancellation regression"),
            );
        });

        let condition = WaitCondition::External {
            key: "never_fires".to_string(),
        };
        let start = Instant::now();
        let err = rt
            .block_on(executor.execute_with_cx(&cx, &condition, 1, Duration::from_secs(60)))
            .expect_err("mid-flight Cx cancel should abort external wait");

        assert!(
            matches!(
                &err,
                crate::Error::Workflow(crate::error::WorkflowError::Aborted(message))
                    if message.contains("external signal wait cancelled")
            ),
            "unexpected external wait error: {err:?}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "external wait should not run until timeout after cancellation"
        );
    }

    #[test]
    fn external_signal_wait_respects_max_polls_without_busy_spin() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec![]);
        let engine = PatternEngine::new();
        let registry = ExternalSignalRegistry::new();
        let opts = WaitConditionOptions {
            poll_initial: Duration::ZERO,
            poll_max: Duration::ZERO,
            max_polls: 3,
            ..WaitConditionOptions::default()
        };
        let executor = WaitConditionExecutor::new(&source, &engine)
            .with_external_signals(&registry)
            .with_options(opts);

        let condition = WaitCondition::External {
            key: "never_fires".to_string(),
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_secs(60)))
            .unwrap();

        assert!(
            result.is_timed_out(),
            "expected max-poll timeout, got {result:?}"
        );
        if let WaitConditionResult::TimedOut {
            polls,
            last_observed,
            ..
        } = &result
        {
            assert_eq!(*polls, 3);
            assert!(
                last_observed
                    .as_deref()
                    .unwrap_or("")
                    .contains("never_fires"),
                "last_observed should name the unfired signal: {last_observed:?}"
            );
        }
    }

    #[test]
    fn external_signal_wait_rejects_unrepresentable_timeout() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec![]);
        let engine = PatternEngine::new();
        let registry = ExternalSignalRegistry::new();
        let opts = WaitConditionOptions {
            poll_initial: Duration::ZERO,
            poll_max: Duration::ZERO,
            max_polls: 1,
            ..WaitConditionOptions::default()
        };
        let executor = WaitConditionExecutor::new(&source, &engine)
            .with_external_signals(&registry)
            .with_options(opts);

        let condition = WaitCondition::External {
            key: "never_fires".to_string(),
        };
        let error = rt
            .block_on(executor.execute(&condition, 1, Duration::MAX))
            .expect_err("unrepresentable timeout must fail closed");

        assert!(
            error.to_string().contains("timeout is too large"),
            "unexpected overflow error: {error}"
        );
    }

    // ========================================================================
    // execute() dispatch: TextMatch
    // ========================================================================

    #[test]
    fn execute_text_match_substring_immediate() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec!["hello world\n$ ".to_string()]);
        let engine = PatternEngine::new();
        let executor = WaitConditionExecutor::new(&source, &engine);

        let condition = WaitCondition::TextMatch {
            pane_id: None,
            matcher: TextMatch::substring("hello"),
        };
        let result = rt
            .block_on(executor.execute(&condition, 42, Duration::from_secs(1)))
            .unwrap();

        assert!(result.is_satisfied());
        if let WaitConditionResult::Satisfied { polls, .. } = result {
            assert_eq!(polls, 1, "should match on first poll");
        }
    }

    #[test]
    fn execute_text_match_substring_after_delay() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec![
            "compiling...".to_string(),
            "compiling...".to_string(),
            "done\n$ ".to_string(),
        ]);
        let engine = PatternEngine::new();
        let opts = WaitConditionOptions {
            poll_initial: Duration::from_millis(1),
            poll_max: Duration::from_millis(10),
            max_polls: 100,
            ..WaitConditionOptions::default()
        };
        let executor = WaitConditionExecutor::new(&source, &engine).with_options(opts);

        let condition = WaitCondition::TextMatch {
            pane_id: None,
            matcher: TextMatch::substring("done"),
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_secs(5)))
            .unwrap();

        assert!(result.is_satisfied());
        assert!(source.calls() >= 3, "should have polled at least 3 times");
    }

    #[test]
    fn execute_text_match_regex() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec!["error code: 42\n$ ".to_string()]);
        let engine = PatternEngine::new();
        let executor = WaitConditionExecutor::new(&source, &engine);

        let condition = WaitCondition::TextMatch {
            pane_id: None,
            matcher: TextMatch::regex(r"error code: \d+"),
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_secs(1)))
            .unwrap();

        assert!(result.is_satisfied());
    }

    #[test]
    fn execute_text_match_timeout() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec!["nothing relevant".to_string()]);
        let engine = PatternEngine::new();
        let opts = WaitConditionOptions {
            poll_initial: Duration::from_millis(1),
            poll_max: Duration::from_millis(5),
            max_polls: 10,
            ..WaitConditionOptions::default()
        };
        let executor = WaitConditionExecutor::new(&source, &engine).with_options(opts);

        let condition = WaitCondition::TextMatch {
            pane_id: None,
            matcher: TextMatch::substring("never_found"),
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_millis(50)))
            .unwrap();

        assert!(result.is_timed_out());
    }

    #[test]
    fn execute_text_match_uses_explicit_pane_id() {
        // When pane_id is Some, it should override context_pane_id
        let rt = test_runtime();
        let source = MockPaneSource::new(vec!["target text".to_string()]);
        let engine = PatternEngine::new();
        let executor = WaitConditionExecutor::new(&source, &engine);

        let condition = WaitCondition::TextMatch {
            pane_id: Some(99),
            matcher: TextMatch::substring("target"),
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_secs(1)))
            .unwrap();

        assert!(result.is_satisfied());
    }

    // ========================================================================
    // execute() dispatch: StableTail
    // ========================================================================

    #[test]
    fn execute_stable_tail_immediate_stability() {
        let rt = test_runtime();
        // All polls return the same text — should stabilize quickly
        let source = MockPaneSource::new(vec!["stable output\n$ ".to_string()]);
        let engine = PatternEngine::new();
        let opts = WaitConditionOptions {
            poll_initial: Duration::from_millis(1),
            poll_max: Duration::from_millis(5),
            max_polls: 100,
            ..WaitConditionOptions::default()
        };
        let executor = WaitConditionExecutor::new(&source, &engine).with_options(opts);

        let condition = WaitCondition::StableTail {
            pane_id: None,
            stable_for_ms: 5, // Very short stability requirement
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_secs(5)))
            .unwrap();

        assert!(
            result.is_satisfied(),
            "stable text should satisfy: {result:?}"
        );
        if let WaitConditionResult::Satisfied { context, .. } = &result {
            let ctx = context.as_deref().unwrap_or("");
            assert!(ctx.contains("stable for"), "context: {ctx}");
        }
    }

    #[test]
    fn execute_stable_tail_changing_text_times_out() {
        let rt = test_runtime();
        // Each poll returns different text — never stabilizes
        let texts: Vec<String> = (0..50).map(|i| format!("changing output {i}")).collect();
        let source = MockPaneSource::new(texts);
        let engine = PatternEngine::new();
        let opts = WaitConditionOptions {
            poll_initial: Duration::from_millis(1),
            poll_max: Duration::from_millis(2),
            max_polls: 20,
            ..WaitConditionOptions::default()
        };
        let executor = WaitConditionExecutor::new(&source, &engine).with_options(opts);

        let condition = WaitCondition::StableTail {
            pane_id: None,
            stable_for_ms: 1000, // Long stability requirement
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_millis(50)))
            .unwrap();

        assert!(result.is_timed_out());
    }

    #[test]
    fn changing_tail_resets_stability_even_after_threshold_has_elapsed() {
        let rt = test_runtime();
        let source = MockPaneSource::new((0..6).map(|i| format!("changed {i}")).collect());
        let executor = WaitConditionExecutor::new_without_patterns(&source).with_options(
            WaitConditionOptions {
                poll_initial: Duration::from_millis(5),
                poll_max: Duration::from_millis(5),
                max_polls: 6,
                ..WaitConditionOptions::default()
            },
        );
        let result = rt
            .block_on(executor.execute(&WaitCondition::stable_tail(1), 1, Duration::from_secs(1)))
            .unwrap();
        assert!(
            result.is_timed_out(),
            "elapsed time cannot replace unchanged observations: {result:?}"
        );
        assert_eq!(source.call_count.load(Ordering::Relaxed), 6);
    }

    // ========================================================================
    // execute() dispatch: PaneIdle with OSC 133
    // ========================================================================

    #[test]
    fn live_idle_source_overrides_stale_prompt_and_never_falls_back_on_error() {
        let rt = test_runtime();
        rt.block_on(async {
            let source = MockPaneSource::new(vec!["$ ".to_string()]);
            let mut stale_prompt = Osc133State::new();
            stale_prompt.state = ShellState::PromptActive;
            for (observations, expected) in [
                (vec![Some(false), Some(false)], "timeout"),
                (vec![Some(false), Some(true)], "satisfied"),
                (vec![None], "unavailable"),
            ] {
                let live = ScriptedIdleSource {
                    observations,
                    calls: AtomicUsize::new(0),
                };
                let executor = WaitConditionExecutor::new_without_patterns(&source)
                    .with_osc_state(&stale_prompt)
                    .with_idle_source(&live)
                    .with_options(WaitConditionOptions {
                        poll_initial: Duration::from_millis(1),
                        poll_max: Duration::from_millis(1),
                        max_polls: 2,
                        allow_idle_heuristics: true,
                        ..WaitConditionOptions::default()
                    });
                let result = executor
                    .execute(&WaitCondition::pane_idle(0), 77, Duration::from_secs(1))
                    .await;
                match expected {
                    "timeout" => assert!(result.unwrap().is_timed_out()),
                    "satisfied" => {
                        assert!(result.unwrap().is_satisfied());
                        assert_eq!(live.calls.load(Ordering::Relaxed), 2);
                    }
                    _ => assert!(
                        result
                            .unwrap_err()
                            .to_string()
                            .contains("live semantic source unavailable")
                    ),
                }
            }
            assert_eq!(
                source.call_count.load(Ordering::Relaxed),
                0,
                "live idle evidence must not consult prompt heuristics"
            );
        });
    }

    #[test]
    fn execute_pane_idle_with_osc133_prompt_active() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec!["$ ".to_string()]);
        let engine = PatternEngine::new();
        let mut osc = Osc133State::new();
        osc.state = ShellState::PromptActive;

        let opts = WaitConditionOptions {
            poll_initial: Duration::from_millis(1),
            poll_max: Duration::from_millis(5),
            max_polls: 100,
            ..WaitConditionOptions::default()
        };
        let executor = WaitConditionExecutor::new(&source, &engine)
            .with_osc_state(&osc)
            .with_options(opts);

        let condition = WaitCondition::PaneIdle {
            pane_id: None,
            idle_threshold_ms: 0, // Zero threshold — immediate satisfaction
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_secs(1)))
            .unwrap();

        assert!(
            result.is_satisfied(),
            "PromptActive with 0 threshold should satisfy: {result:?}"
        );
    }

    #[test]
    fn execute_pane_idle_with_osc133_command_running() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec!["running...".to_string()]);
        let engine = PatternEngine::new();
        let mut osc = Osc133State::new();
        osc.state = ShellState::CommandRunning;

        let opts = WaitConditionOptions {
            poll_initial: Duration::from_millis(1),
            poll_max: Duration::from_millis(2),
            max_polls: 5,
            ..WaitConditionOptions::default()
        };
        let executor = WaitConditionExecutor::new(&source, &engine)
            .with_osc_state(&osc)
            .with_options(opts);

        let condition = WaitCondition::PaneIdle {
            pane_id: None,
            idle_threshold_ms: 0,
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_millis(50)))
            .unwrap();

        assert!(
            result.is_timed_out(),
            "CommandRunning should not be idle: {result:?}"
        );
    }

    #[test]
    fn execute_pane_idle_with_osc133_command_finished() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec!["done\n$ ".to_string()]);
        let engine = PatternEngine::new();
        let mut osc = Osc133State::new();
        osc.state = ShellState::CommandFinished { exit_code: Some(0) };

        let opts = WaitConditionOptions {
            poll_initial: Duration::from_millis(1),
            poll_max: Duration::from_millis(5),
            max_polls: 100,
            ..WaitConditionOptions::default()
        };
        let executor = WaitConditionExecutor::new(&source, &engine)
            .with_osc_state(&osc)
            .with_options(opts);

        let condition = WaitCondition::PaneIdle {
            pane_id: None,
            idle_threshold_ms: 0,
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_secs(1)))
            .unwrap();

        assert!(result.is_satisfied());
    }

    // ========================================================================
    // execute() dispatch: PaneIdle with heuristics
    // ========================================================================

    #[test]
    fn execute_pane_idle_heuristic_bash_prompt() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec!["user@host:~/dir$ ".to_string()]);
        let engine = PatternEngine::new();

        let opts = WaitConditionOptions {
            poll_initial: Duration::from_millis(1),
            poll_max: Duration::from_millis(5),
            max_polls: 100,
            allow_idle_heuristics: true,
            ..WaitConditionOptions::default()
        };
        // No OSC state — forces heuristic fallback
        let executor = WaitConditionExecutor::new(&source, &engine).with_options(opts);

        let condition = WaitCondition::PaneIdle {
            pane_id: None,
            idle_threshold_ms: 0,
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_secs(1)))
            .unwrap();

        assert!(
            result.is_satisfied(),
            "heuristic should detect bash prompt: {result:?}"
        );
    }

    #[test]
    fn execute_pane_idle_no_osc_no_heuristics() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec!["user@host:~/dir$ ".to_string()]);
        let engine = PatternEngine::new();

        let opts = WaitConditionOptions {
            poll_initial: Duration::from_millis(1),
            poll_max: Duration::from_millis(2),
            max_polls: 5,
            allow_idle_heuristics: false,
            ..WaitConditionOptions::default()
        };
        let executor = WaitConditionExecutor::new(&source, &engine).with_options(opts);

        let condition = WaitCondition::PaneIdle {
            pane_id: None,
            idle_threshold_ms: 0,
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_millis(50)))
            .unwrap();

        // With no OSC state and heuristics disabled, should always return not-idle → timeout
        assert!(
            result.is_timed_out(),
            "no osc + no heuristics → never idle: {result:?}"
        );
    }

    // ========================================================================
    // execute() dispatch: Pattern
    // ========================================================================

    #[test]
    fn execute_pattern_wait_matches_rule() {
        let rt = test_runtime();
        // Create a pattern engine with a test rule that matches "ERROR"
        let rule = RuleDef {
            id: "wezterm.error_detect".to_string(),
            zone: None,
            agent_type: AgentType::Wezterm,
            event_type: "error".to_string(),
            severity: Severity::Warning,
            anchors: vec!["ERROR".to_string()],
            regex: None,
            description: "Test error detection".to_string(),
            remediation: None,
            workflow: None,
            manual_fix: None,
            preview_command: None,
            learn_more_url: None,
        };
        let pack = PatternPack::new("test:pack", "1.0.0", vec![rule]);
        let engine = PatternEngine::with_packs(vec![pack]).unwrap();

        let source = MockPaneSource::new(vec!["ERROR: something went wrong".to_string()]);
        let opts = WaitConditionOptions {
            poll_initial: Duration::from_millis(1),
            poll_max: Duration::from_millis(10),
            max_polls: 100,
            ..WaitConditionOptions::default()
        };
        let executor = WaitConditionExecutor::new(&source, &engine).with_options(opts);

        let condition = WaitCondition::Pattern {
            pane_id: None,
            rule_id: "wezterm.error_detect".to_string(),
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_secs(5)))
            .unwrap();

        assert!(
            result.is_satisfied(),
            "should detect ERROR pattern: {result:?}"
        );
        if let WaitConditionResult::Satisfied { context, .. } = &result {
            let ctx = context.as_deref().unwrap_or("");
            assert!(ctx.contains("matched"), "context: {ctx}");
        }
    }

    #[test]
    fn execute_pattern_wait_timeout_no_match() {
        let rt = test_runtime();
        let engine = PatternEngine::new(); // Default engine won't match our text

        let source = MockPaneSource::new(vec!["normal output".to_string()]);
        let opts = WaitConditionOptions {
            poll_initial: Duration::from_millis(1),
            poll_max: Duration::from_millis(2),
            max_polls: 5,
            ..WaitConditionOptions::default()
        };
        let executor = WaitConditionExecutor::new(&source, &engine).with_options(opts);

        let condition = WaitCondition::Pattern {
            pane_id: None,
            rule_id: "nonexistent.rule".to_string(),
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_millis(50)))
            .unwrap();

        assert!(result.is_timed_out());
    }

    #[test]
    fn execute_pattern_wait_uses_explicit_pane_id() {
        let rt = test_runtime();
        let engine = PatternEngine::new();
        let source = MockPaneSource::new(vec!["text".to_string()]);
        let opts = WaitConditionOptions {
            poll_initial: Duration::from_millis(1),
            poll_max: Duration::from_millis(2),
            max_polls: 3,
            ..WaitConditionOptions::default()
        };
        let executor = WaitConditionExecutor::new(&source, &engine).with_options(opts);

        // Even with pane_id=Some(99), the MockPaneSource ignores pane_id
        // This test verifies the dispatch doesn't panic
        let condition = WaitCondition::Pattern {
            pane_id: Some(99),
            rule_id: "any.rule".to_string(),
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_millis(20)))
            .unwrap();

        // Will timeout since no matching rule, but shouldn't panic
        assert!(result.is_timed_out());
    }

    // ========================================================================
    // check_idle_state Tests (via execute_pane_idle_wait)
    // ========================================================================

    #[test]
    fn check_idle_osc133_input_active_is_idle() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec!["$ ".to_string()]);
        let engine = PatternEngine::new();
        let mut osc = Osc133State::new();
        osc.state = ShellState::InputActive;

        let opts = WaitConditionOptions {
            poll_initial: Duration::from_millis(1),
            poll_max: Duration::from_millis(5),
            max_polls: 100,
            ..WaitConditionOptions::default()
        };
        let executor = WaitConditionExecutor::new(&source, &engine)
            .with_osc_state(&osc)
            .with_options(opts);

        let condition = WaitCondition::PaneIdle {
            pane_id: None,
            idle_threshold_ms: 0,
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_secs(1)))
            .unwrap();

        assert!(
            result.is_satisfied(),
            "InputActive is at_prompt: {result:?}"
        );
    }

    #[test]
    fn check_idle_osc133_unknown_is_not_idle() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec!["...".to_string()]);
        let engine = PatternEngine::new();
        let osc = Osc133State::new(); // Default = ShellState::Unknown

        let opts = WaitConditionOptions {
            poll_initial: Duration::from_millis(1),
            poll_max: Duration::from_millis(2),
            max_polls: 5,
            ..WaitConditionOptions::default()
        };
        let executor = WaitConditionExecutor::new(&source, &engine)
            .with_osc_state(&osc)
            .with_options(opts);

        let condition = WaitCondition::PaneIdle {
            pane_id: None,
            idle_threshold_ms: 0,
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_millis(20)))
            .unwrap();

        assert!(
            result.is_timed_out(),
            "Unknown shell state is not idle: {result:?}"
        );
    }

    // ========================================================================
    // Max polls enforcement
    // ========================================================================

    #[test]
    fn execute_respects_max_polls_limit() {
        let rt = test_runtime();
        let source = MockPaneSource::new(vec!["no match".to_string()]);
        let engine = PatternEngine::new();
        let opts = WaitConditionOptions {
            poll_initial: Duration::from_millis(1),
            poll_max: Duration::from_millis(1),
            max_polls: 3, // Very low limit
            ..WaitConditionOptions::default()
        };
        let executor = WaitConditionExecutor::new(&source, &engine).with_options(opts);

        let condition = WaitCondition::TextMatch {
            pane_id: None,
            matcher: TextMatch::substring("never_found"),
        };
        let result = rt
            .block_on(executor.execute(&condition, 1, Duration::from_secs(60)))
            .unwrap();

        assert!(result.is_timed_out());
        if let WaitConditionResult::TimedOut { polls, .. } = result {
            // PaneWaiter enforces max_polls, so total polls should be small
            assert!(polls <= 5, "should respect max_polls, got {polls}");
        }
    }

    #[test]
    fn sleep_wait_uses_cx_virtual_time_without_wall_delay() {
        let completed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let completed_task = std::sync::Arc::clone(&completed);
        let mut runtime = asupersync::LabRuntime::new(
            asupersync::LabConfig::new(7301)
                .with_auto_advance()
                .worker_count(2)
                .max_steps(50_000),
        );
        let region = runtime
            .state
            .create_root_region(asupersync::Budget::INFINITE);
        let (task_id, _handle) = runtime
            .state
            .create_task(region, asupersync::Budget::INFINITE, async move {
                let cx = crate::cx::Cx::current().expect("LabRuntime task should expose Cx");
                let source = MockPaneSource::new(Vec::new());
                let engine = PatternEngine::new();
                let executor = WaitConditionExecutor::new(&source, &engine);
                let result = executor
                    .execute_with_cx(
                        &cx,
                        &WaitCondition::Sleep { duration_ms: 5_000 },
                        1,
                        Duration::from_secs(10),
                    )
                    .await
                    .expect("virtual-time sleep wait should complete");
                assert!(result.is_satisfied());
                assert_eq!(result.elapsed_ms(), Some(5_000));
                completed_task.store(true, std::sync::atomic::Ordering::SeqCst);
            })
            .expect("spawn virtual-time wait task");
        runtime.scheduler.lock().schedule(task_id, 0);

        let wall_start = Instant::now();
        let report = runtime.run_with_auto_advance();
        let wall_elapsed = wall_start.elapsed();

        assert!(
            !matches!(
                report.termination,
                asupersync::lab::AutoAdvanceTermination::StuckBailout
            ),
            "LabRuntime wait should not get stuck: {:?}",
            report.termination
        );
        assert!(
            runtime.now() >= asupersync::Time::from_secs(5),
            "virtual time should advance through the five-second wait"
        );
        // A wall-clock wait cannot finish in under five seconds, so any bound
        // below five seconds catches one. Four leaves room for a loaded
        // machine: on Windows the full parallel suite pushed this run past the
        // old one-second bound, while it takes 0.35 s alone (fwl26).
        assert!(
            wall_elapsed < Duration::from_secs(4),
            "virtual-time wait must not consume five wall-clock seconds, took {wall_elapsed:?}"
        );
        assert!(
            completed.load(std::sync::atomic::Ordering::SeqCst),
            "wait task should complete"
        );
    }

    #[test]
    fn pane_observations_arriving_after_deadline_are_discarded_under_virtual_time() {
        let observed = std::sync::Arc::new(std::sync::Mutex::new(None));
        let observed_task = std::sync::Arc::clone(&observed);
        let mut runtime = asupersync::LabRuntime::new(
            asupersync::LabConfig::new(7303)
                .with_auto_advance()
                .worker_count(2)
                .max_steps(50_000),
        );
        let region = runtime
            .state
            .create_root_region(asupersync::Budget::INFINITE);
        let (task_id, _handle) = runtime
            .state
            .create_task(region, asupersync::Budget::INFINITE, async move {
                let cx = crate::cx::Cx::current().expect("LabRuntime task should expose Cx");
                let rule = RuleDef {
                    id: "wezterm.error_detect".to_string(),
                    zone: None,
                    agent_type: AgentType::Wezterm,
                    event_type: "error".to_string(),
                    severity: Severity::Warning,
                    anchors: vec!["ERROR".to_string()],
                    regex: None,
                    description: "late-match regression rule".to_string(),
                    remediation: None,
                    workflow: None,
                    manual_fix: None,
                    preview_command: None,
                    learn_more_url: None,
                };
                let engine = PatternEngine::with_packs(vec![PatternPack::new(
                    "test:late-match",
                    "1.0.0",
                    vec![rule],
                )])
                .expect("late-match pattern pack");
                let source =
                    DelayedPaneSource::new(Duration::from_millis(10), "ERROR arrived too late\n$ ");
                let executor = WaitConditionExecutor::new(&source, &engine);
                let conditions = [
                    WaitCondition::Pattern {
                        pane_id: None,
                        rule_id: "wezterm.error_detect".to_string(),
                    },
                    WaitCondition::PaneIdle {
                        pane_id: None,
                        idle_threshold_ms: 0,
                    },
                    WaitCondition::StableTail {
                        pane_id: None,
                        stable_for_ms: 0,
                    },
                    WaitCondition::TextMatch {
                        pane_id: None,
                        matcher: TextMatch::substring("ERROR"),
                    },
                ];
                let mut results = Vec::with_capacity(conditions.len());
                for condition in &conditions {
                    let result = executor
                        .execute_with_cx(&cx, condition, 1, Duration::from_millis(5))
                        .await
                        .expect("late pane read should produce a timeout outcome");
                    results.push(result);
                }
                *observed_task.lock().expect("result lock") = Some(results);
            })
            .expect("spawn virtual-time late-match task");
        runtime.scheduler.lock().schedule(task_id, 0);

        let report = runtime.run_with_auto_advance();
        let results = observed
            .lock()
            .expect("result lock")
            .take()
            .expect("late-match task should store its result");

        assert_eq!(results.len(), 4);
        for result in &results {
            assert!(
                result.is_timed_out(),
                "late pane observation must lose: {result:?}"
            );
            assert!(
                result.elapsed_ms().is_some_and(|elapsed| elapsed >= 5),
                "timeout should be measured on the Cx clock: {result:?}"
            );
        }
        assert!(
            !matches!(
                report.termination,
                asupersync::lab::AutoAdvanceTermination::StuckBailout
            ),
            "late-match virtual-time task should not get stuck: {:?}",
            report.termination
        );
    }

    #[test]
    fn external_wait_timeout_uses_same_cx_virtual_clock() {
        let observed = std::sync::Arc::new(std::sync::Mutex::new(None));
        let observed_task = std::sync::Arc::clone(&observed);
        // Pattern compilation and runtime construction are fixture setup, not
        // part of the virtual wait's wall-clock bound.
        let source = MockPaneSource::new(Vec::new());
        let engine = PatternEngine::new();
        let signals = ExternalSignalRegistry::new();
        let mut runtime = asupersync::LabRuntime::new(
            asupersync::LabConfig::new(7302)
                .with_auto_advance()
                .worker_count(2)
                .max_steps(50_000),
        );
        let region = runtime
            .state
            .create_root_region(asupersync::Budget::INFINITE);
        let (task_id, _handle) = runtime
            .state
            .create_task(region, asupersync::Budget::INFINITE, async move {
                let cx = crate::cx::Cx::current().expect("LabRuntime task should expose Cx");
                let executor =
                    WaitConditionExecutor::new(&source, &engine).with_external_signals(&signals);
                let result = executor
                    .execute_with_cx(
                        &cx,
                        &WaitCondition::External {
                            key: "never-fired".to_string(),
                        },
                        1,
                        Duration::from_secs(5),
                    )
                    .await
                    .expect("virtual-time external wait should produce timeout result");
                *observed_task.lock().expect("result lock") = Some(result);
            })
            .expect("spawn virtual-time external wait task");
        runtime.scheduler.lock().schedule(task_id, 0);

        let wall_start = Instant::now();
        let report = runtime.run_with_auto_advance();
        let wall_elapsed = wall_start.elapsed();
        let result = observed
            .lock()
            .expect("result lock")
            .take()
            .expect("external wait task should store its result");

        assert!(result.is_timed_out(), "unexpected result: {result:?}");
        assert_eq!(result.elapsed_ms(), Some(5_000));
        assert_eq!(report.virtual_elapsed_ms(), 5_000);
        assert!(
            report.auto_advances > 0,
            "wait must use virtual timer deadlines"
        );
        assert!(
            report.total_wakeups > 0,
            "virtual timers must wake the wait"
        );
        assert!(
            !matches!(
                report.termination,
                asupersync::lab::AutoAdvanceTermination::StuckBailout
            ),
            "LabRuntime external wait should not get stuck: {:?}",
            report.termination
        );
        assert!(
            wall_elapsed < Duration::from_secs(1),
            "five virtual seconds must finish within one wall-clock second: {wall_elapsed:?}"
        );
    }

    fn post_read_cancellation_error(condition: WaitCondition) -> crate::Error {
        let rt = test_runtime();
        let cx = crate::cx::for_testing();
        let source = CancelOnReadPaneSource::new(cx.clone(), "ERROR matching pane content");
        let engine = PatternEngine::new();
        let executor = WaitConditionExecutor::new(&source, &engine);

        rt.block_on(executor.execute_with_cx(&cx, &condition, 1, Duration::from_secs(5)))
            .expect_err("cancellation concurrent with pane-read completion must win")
    }

    fn assert_finite_post_read_cancellation(error: &crate::Error) {
        let crate::Error::Workflow(crate::error::WorkflowError::Aborted(message)) = error else {
            panic!("unexpected post-read cancellation error: {error:?}");
        };
        assert!(message.contains("wait_context_cancelled"), "{message}");
        assert!(!message.contains("SECRET"), "{message}");
        assert!(!message.contains("matching pane content"), "{message}");
    }

    #[test]
    fn pattern_wait_rechecks_cx_after_pane_read_before_matching() {
        let error = post_read_cancellation_error(WaitCondition::Pattern {
            pane_id: None,
            rule_id: "wezterm.error_detect".to_string(),
        });
        assert_finite_post_read_cancellation(&error);
    }

    #[test]
    fn pane_idle_wait_rechecks_cx_after_heuristic_pane_read() {
        let error = post_read_cancellation_error(WaitCondition::PaneIdle {
            pane_id: None,
            idle_threshold_ms: 0,
        });
        assert_finite_post_read_cancellation(&error);
    }

    #[test]
    fn stable_tail_wait_rechecks_cx_after_pane_read_before_hashing() {
        let error = post_read_cancellation_error(WaitCondition::StableTail {
            pane_id: None,
            stable_for_ms: 0,
        });
        assert_finite_post_read_cancellation(&error);
    }

    #[test]
    fn post_read_context_failure_wins_over_concurrent_backend_error() {
        let conditions = [
            WaitCondition::Pattern {
                pane_id: None,
                rule_id: "wezterm.error_detect".to_string(),
            },
            WaitCondition::PaneIdle {
                pane_id: None,
                idle_threshold_ms: 0,
            },
            WaitCondition::StableTail {
                pane_id: None,
                stable_for_ms: 0,
            },
            WaitCondition::TextMatch {
                pane_id: None,
                matcher: TextMatch::substring("ERROR"),
            },
        ];

        for condition in conditions {
            let rt = test_runtime();
            let cx = crate::cx::for_testing();
            let source = CancelAndFailPaneSource {
                cancel_cx: cx.clone(),
            };
            let engine = PatternEngine::new();
            let executor = WaitConditionExecutor::new(&source, &engine);
            let error = rt
                .block_on(executor.execute_with_cx(&cx, &condition, 1, Duration::from_secs(5)))
                .expect_err("post-read context failure must win over backend error");

            assert_finite_post_read_cancellation(&error);
            let rendered = error.to_string();
            assert!(!rendered.contains("backend failure"), "{rendered}");
        }
    }

    #[test]
    fn heuristic_idle_diagnostic_never_contains_pane_text() {
        let secret = "SECRET token-bearing terminal output";
        let (_, diagnostic) = heuristic_idle_check(secret, 10);
        assert!(diagnostic.contains("last_len="), "{diagnostic}");
        assert!(diagnostic.contains("last_hash="), "{diagnostic}");
        assert!(!diagnostic.contains("SECRET"), "{diagnostic}");
        assert!(!diagnostic.contains("terminal output"), "{diagnostic}");
    }
}
