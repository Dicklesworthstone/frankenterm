//! Operational interactive input protection, adaptive/fixed backpressure
//! scheduling, and live presentation-path latency instrumentation (GH #173 /
//! ft-3agml / ft-1memj.25).
//!
//! Wires three previously disconnected components into one live scheduling and
//! telemetry pipeline used by [`crate::runtime::ObservationRuntime`] and live
//! terminal loops:
//! - [`InputReserveController`] (`crate::input_reserve`): bounded interactive
//!   reserve floors and S3-FIFO admission for deferrable viewport/scrollback/
//!   background capture work.
//! - [`PacBayesBackpressure`] (`crate::aegis_backpressure`): PAC-Bayesian
//!   adaptive throttling with explicit conservative [`BackpressureControlMode::FixedFallback`]
//!   and [`BackpressureControlMode::Disabled`] off switch.
//! - [`LivePresentationTracer`]: single-clock-domain monotonic instrumentation
//!   over [`InputLatencyStage`] (`KeyEvent -> PtyWrite -> PtyRead ->
//!   TermUpdate -> RenderSubmit -> GpuPresent`), emitting
//!   [`InputLatencyEvidenceClass::LiveObserved`] only when all live markers are
//!   present on compatible clocks and explicitly reporting missing markers,
//!   clock-domain switches, unavailable telemetry, and [`InputLatencyEvidenceClass::ProxyOnly`]
//!   proxy traces.
//!
//! # Core invariants
//! - Accepted interactive inputs are strictly ordered, never lost, never
//!   duplicated, and never reordered — independent of frame cadence.
//! - Deferrable background/capture overload is bounded; excess items are either
//!   deferred for eventual progress or shed with explicit [`ObservationGapMarker`]
//!   and [`ShedMarker`] diagnostics.
//! - Every frame stall is retained in [`InteractivePressureCoordinator::stalls`]
//!   for honest policy comparison across adaptive, fixed, and disabled modes.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::aegis_backpressure::{
    ExternalCauseEvidence, PacBayesBackpressure, PacBayesConfig, PacBayesThrottleActions,
    QueueObservation,
};
use crate::backpressure::BackpressureTier;
use crate::input_latency::{
    InputLatencyClockDomainId, InputLatencyCollector, InputLatencyEvidenceClass,
    InputLatencyMeasurement, InputLatencyProducerId, InputLatencyStage, InputLatencyTimestamp,
    Percentile, percentile_nearest_rank,
};
use crate::input_reserve::{
    BudgetPartition, InputReserveConfig, InputReserveController, ShedAction, ShedMarker,
    ShedReason, WorkItem, WorkItemClass,
};

// =============================================================================
// Backpressure control modes & coordinator configuration
// =============================================================================

/// Operating mode for interactive input reserve and backpressure scheduling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackpressureControlMode {
    /// Adaptive PAC-Bayesian backpressure coupled to bounded interactive reserve.
    AdaptivePacBayes,
    /// Conservative deterministic fixed reserve fallback (no adaptive updates).
    FixedFallback,
    /// Explicit off switch: disables adaptive control and reserve partitioning
    /// (schedules pending work in arrival FIFO order up to total frame budget).
    Disabled,
}

/// Configuration for [`InteractivePressureCoordinator`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InteractivePressureConfig {
    /// Requested control mode (`AdaptivePacBayes`, `FixedFallback`, `Disabled`).
    pub mode: BackpressureControlMode,
    /// Total work-unit budget available per scheduling frame.
    pub frame_budget_units: u32,
    /// Target frame cadence duration in microseconds (e.g. 16_667 us for 60 fps).
    pub frame_cadence_budget_us: u64,
    /// Conservative interactive budget fraction used under `FixedFallback` (0.0..=1.0).
    pub fixed_interactive_fraction: f64,
    /// Maximum background work units per frame under `FixedFallback`.
    pub fixed_background_max_units: u32,
    /// Maximum deferrable background items retained for eventual progress before
    /// emitting explicit [`ObservationGapMarker`] gaps on overflow.
    pub max_deferred_background_items: usize,
    /// Minimum background budget granted when interactive input backlog is empty
    /// (ensures eventual background progress after overload subsides).
    pub min_background_progress_units: u32,
    /// Bounded interactive reserve & S3-FIFO configuration.
    pub input_reserve: InputReserveConfig,
    /// PAC-Bayesian adaptive backpressure configuration.
    pub pac_bayes: PacBayesConfig,
}

impl Default for InteractivePressureConfig {
    fn default() -> Self {
        Self {
            mode: BackpressureControlMode::AdaptivePacBayes,
            frame_budget_units: 100,
            frame_cadence_budget_us: 16_667,
            fixed_interactive_fraction: 0.60,
            fixed_background_max_units: 40,
            max_deferred_background_items: 64,
            min_background_progress_units: 10,
            input_reserve: InputReserveConfig::default(),
            pac_bayes: PacBayesConfig::default(),
        }
    }
}

// =============================================================================
// Ordered interactive inputs, deferrable background work, gaps & stalls
// =============================================================================

/// One accepted interactive user input event (lossless, strictly ordered).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractiveInputEvent {
    /// Monotonic acceptance sequence assigned by the coordinator (0, 1, 2, ...).
    pub seq: u64,
    /// Target interactive pane ID.
    pub pane_id: u64,
    /// Raw encoded key/input bytes destined for the pane's PTY.
    pub payload: Vec<u8>,
    /// Scheduling work-unit cost.
    pub work_units: u32,
    /// Wall-clock acceptance timestamp (ms).
    pub accepted_at_ms: u64,
    /// Latency trace ID linked to [`LivePresentationTracer`].
    pub trace_id: u64,
}

/// One deferrable non-input work item (viewport resize/reflow, scrollback, capture).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeferrableWorkItem {
    /// Unique work-item identifier.
    pub id: u64,
    /// Pane that owns the work item.
    pub pane_id: u64,
    /// Per-pane stream sequence for explicit gap accounting if shed.
    pub stream_seq: u64,
    /// Non-input classification (`ViewportCore`, `ViewportOverscan`,
    /// `ColdScrollback`, or `BackgroundCapture`).
    pub class: WorkItemClass,
    /// Scheduling work-unit cost.
    pub work_units: u32,
    /// Wall-clock submission timestamp (ms).
    pub submitted_at_ms: u64,
}

/// Explicit gap emitted whenever lossy observation/background work is shed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationGapMarker {
    pub pane_id: u64,
    pub class: WorkItemClass,
    pub dropped_seq_start: u64,
    pub dropped_seq_end: u64,
    pub dropped_count: u64,
    pub reason: ShedReason,
    pub recorded_at_ms: u64,
}

/// Retained record of one frame stall (never dropped or suppressed).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StallRecord {
    pub frame_index: u64,
    pub effective_mode: BackpressureControlMode,
    pub observed_frame_duration_us: u64,
    pub frame_budget_us: u64,
    pub queue_fill_ratio: f64,
    pub severity: f64,
    pub input_backlog: usize,
    pub deferred_background_len: usize,
    pub recorded_at_ms: u64,
}

/// Internal arrival-ordered entry used only when `BackpressureControlMode::Disabled`.
#[derive(Debug, Clone)]
enum ArrivalEntry {
    Input(InteractiveInputEvent),
    Deferrable(DeferrableWorkItem),
}

/// Output of one [`InteractivePressureCoordinator::schedule_frame`] tick.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InteractiveFrameDecision {
    pub frame_index: u64,
    pub requested_mode: BackpressureControlMode,
    pub effective_mode: BackpressureControlMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    pub telemetry_available: bool,
    pub tier: BackpressureTier,
    pub severity: f64,
    pub partition: BudgetPartition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pac_bayes_actions: Option<PacBayesThrottleActions>,
    /// Ordered interactive inputs dispatched during this frame (lossless).
    pub scheduled_inputs: Vec<InteractiveInputEvent>,
    /// Deferrable resize/reflow/scrollback/capture items dispatched this frame.
    pub scheduled_deferrable: Vec<DeferrableWorkItem>,
    /// Items deferred to the bounded backlog for eventual background progress.
    pub deferred_count: usize,
    /// Shed markers emitted by [`InputReserveController`] during this frame.
    pub shed_markers: Vec<ShedMarker>,
    /// Explicit observation gaps emitted for shed lossy background items.
    pub gap_markers: Vec<ObservationGapMarker>,
    /// Whether this frame exceeded `frame_cadence_budget_us` and recorded a stall.
    pub stall_recorded: bool,
}

/// Operational metrics snapshot from [`InteractivePressureCoordinator`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InteractivePressureSnapshot {
    pub requested_mode: BackpressureControlMode,
    pub frames_scheduled: u64,
    pub inputs_accepted: u64,
    pub inputs_scheduled: u64,
    pub pending_inputs: usize,
    pub deferrable_submitted: u64,
    pub deferrable_scheduled: u64,
    pub deferred_background_len: usize,
    pub total_gaps_emitted: usize,
    pub total_shed_markers: usize,
    pub total_stalls_retained: usize,
    pub adaptive_observations: usize,
}

/// Production coordinator combining lossless interactive input ordering,
/// [`InputReserveController`], and [`PacBayesBackpressure`] with explicit
/// `FixedFallback` and `Disabled` off switch.
#[derive(Debug)]
pub struct InteractivePressureCoordinator {
    config: InteractivePressureConfig,
    reserve: InputReserveController,
    pac_bayes: PacBayesBackpressure,
    pending_inputs: VecDeque<InteractiveInputEvent>,
    pending_deferrable: VecDeque<DeferrableWorkItem>,
    deferred_background: VecDeque<DeferrableWorkItem>,
    /// Arrival-order queue preserved strictly for `BackpressureControlMode::Disabled`.
    disabled_fifo: VecDeque<ArrivalEntry>,
    item_meta: HashMap<u64, DeferrableWorkItem>,
    next_input_seq: u64,
    next_work_id: u64,
    frames_scheduled: u64,
    inputs_accepted: u64,
    inputs_scheduled: u64,
    deferrable_submitted: u64,
    deferrable_scheduled: u64,
    gaps: Vec<ObservationGapMarker>,
    shed_markers: Vec<ShedMarker>,
    stalls: Vec<StallRecord>,
}

impl InteractivePressureCoordinator {
    /// Construct a new coordinator with explicit mode, reserve, and PAC-Bayes settings.
    #[must_use]
    pub fn new(config: InteractivePressureConfig) -> Self {
        let reserve = InputReserveController::new(config.input_reserve.clone());
        let pac_bayes = PacBayesBackpressure::new(config.pac_bayes.clone());
        Self {
            config,
            reserve,
            pac_bayes,
            pending_inputs: VecDeque::new(),
            pending_deferrable: VecDeque::new(),
            deferred_background: VecDeque::new(),
            disabled_fifo: VecDeque::new(),
            item_meta: HashMap::new(),
            next_input_seq: 0,
            next_work_id: 1,
            frames_scheduled: 0,
            inputs_accepted: 0,
            inputs_scheduled: 0,
            deferrable_submitted: 0,
            deferrable_scheduled: 0,
            gaps: Vec::new(),
            shed_markers: Vec::new(),
            stalls: Vec::new(),
        }
    }

    /// Construct with default configuration (`AdaptivePacBayes`).
    #[must_use]
    pub fn with_defaults() -> Self {
        Self::new(InteractivePressureConfig::default())
    }

    /// Access current configuration.
    #[must_use]
    pub fn config(&self) -> &InteractivePressureConfig {
        &self.config
    }

    /// Switch control mode dynamically (e.g. toggling `AdaptivePacBayes`,
    /// `FixedFallback`, or `Disabled` off switch).
    pub fn set_mode(&mut self, mode: BackpressureControlMode) {
        self.config.mode = mode;
    }

    /// Access the live [`InputReserveController`].
    #[must_use]
    pub fn reserve(&self) -> &InputReserveController {
        &self.reserve
    }

    /// Access the live [`PacBayesBackpressure`] controller.
    #[must_use]
    pub fn pac_bayes(&self) -> &PacBayesBackpressure {
        &self.pac_bayes
    }

    /// All retained stall records (never truncated or silently dropped).
    #[must_use]
    pub fn stalls(&self) -> &[StallRecord] {
        &self.stalls
    }

    /// All explicit observation gap markers emitted for lossy background work.
    #[must_use]
    pub fn gap_markers(&self) -> &[ObservationGapMarker] {
        &self.gaps
    }

    /// All shed markers observed across frames.
    #[must_use]
    pub fn shed_markers(&self) -> &[ShedMarker] {
        &self.shed_markers
    }

    /// Snapshot operational counters.
    #[must_use]
    pub fn snapshot(&self) -> InteractivePressureSnapshot {
        InteractivePressureSnapshot {
            requested_mode: self.config.mode,
            frames_scheduled: self.frames_scheduled,
            inputs_accepted: self.inputs_accepted,
            inputs_scheduled: self.inputs_scheduled,
            pending_inputs: self.pending_inputs.len()
                + self
                    .disabled_fifo
                    .iter()
                    .filter(|e| matches!(e, ArrivalEntry::Input(_)))
                    .count(),
            deferrable_submitted: self.deferrable_submitted,
            deferrable_scheduled: self.deferrable_scheduled,
            deferred_background_len: self.deferred_background.len(),
            total_gaps_emitted: self.gaps.len(),
            total_shed_markers: self.shed_markers.len(),
            total_stalls_retained: self.stalls.len(),
            adaptive_observations: self.pac_bayes.total_observations(),
        }
    }

    /// Accept a lossless interactive input event and return its assigned monotonic sequence.
    pub fn accept_input(
        &mut self,
        pane_id: u64,
        payload: Vec<u8>,
        work_units: u32,
        accepted_at_ms: u64,
        trace_id: u64,
    ) -> InteractiveInputEvent {
        let seq = self.next_input_seq;
        self.next_input_seq = self.next_input_seq.saturating_add(1);
        self.inputs_accepted = self.inputs_accepted.saturating_add(1);
        let event = InteractiveInputEvent {
            seq,
            pane_id,
            payload,
            work_units: work_units.max(1),
            accepted_at_ms,
            trace_id,
        };
        if self.config.mode == BackpressureControlMode::Disabled {
            self.disabled_fifo
                .push_back(ArrivalEntry::Input(event.clone()));
        } else {
            self.pending_inputs.push_back(event.clone());
        }
        event
    }

    /// Submit a deferrable work item (viewport resize/reflow, cold scrollback,
    /// or background capture). `WorkItemClass::Input` is redirected safely to
    /// `ViewportCore` here so lossless inputs always enter via [`Self::accept_input`].
    pub fn submit_deferrable(
        &mut self,
        pane_id: u64,
        stream_seq: u64,
        class: WorkItemClass,
        work_units: u32,
        submitted_at_ms: u64,
    ) -> DeferrableWorkItem {
        let safe_class = if class == WorkItemClass::Input {
            WorkItemClass::ViewportCore
        } else {
            class
        };
        let id = self.next_work_id;
        self.next_work_id = self.next_work_id.saturating_add(1);
        self.deferrable_submitted = self.deferrable_submitted.saturating_add(1);
        let item = DeferrableWorkItem {
            id,
            pane_id,
            stream_seq,
            class: safe_class,
            work_units: work_units.max(1),
            submitted_at_ms,
        };
        if self.config.mode == BackpressureControlMode::Disabled {
            self.disabled_fifo
                .push_back(ArrivalEntry::Deferrable(item.clone()));
        } else {
            self.pending_deferrable.push_back(item.clone());
        }
        item
    }

    fn record_gap(
        &mut self,
        item: &DeferrableWorkItem,
        reason: ShedReason,
        recorded_at_ms: u64,
        frame_gaps: &mut Vec<ObservationGapMarker>,
    ) {
        let gap = ObservationGapMarker {
            pane_id: item.pane_id,
            class: item.class,
            dropped_seq_start: item.stream_seq,
            dropped_seq_end: item.stream_seq,
            dropped_count: 1,
            reason,
            recorded_at_ms,
        };
        self.gaps.push(gap.clone());
        frame_gaps.push(gap);
    }

    fn enqueue_deferred_or_gap(
        &mut self,
        item: DeferrableWorkItem,
        reason: ShedReason,
        now_ms: u64,
        frame_gaps: &mut Vec<ObservationGapMarker>,
    ) {
        let is_lossy_shed = matches!(
            reason,
            ShedReason::ColdSeverityShed | ShedReason::StaleTimeout
        ) || item.class == WorkItemClass::ColdScrollback;

        if is_lossy_shed {
            // Lossy cold/stale observation shed explicitly records a gap
            // instead of silently disappearing.
            self.record_gap(&item, reason, now_ms, frame_gaps);
        } else {
            if self.deferred_background.len() >= self.config.max_deferred_background_items.max(1) {
                if let Some(evicted) = self.deferred_background.pop_front() {
                    self.record_gap(&evicted, ShedReason::CapacityOverflow, now_ms, frame_gaps);
                }
            }
            self.deferred_background.push_back(item);
        }
    }

    /// Execute one scheduling frame over accepted inputs and deferrable work.
    ///
    /// Pass `observed_frame_duration_us: None` when frame telemetry is
    /// unavailable; under `AdaptivePacBayes`, the coordinator safely falls back
    /// to `FixedFallback` and reports `fallback_reason: Some("telemetry_unavailable")`.
    pub fn schedule_frame(
        &mut self,
        primary_pane_id: u64,
        now_ms: u64,
        observed_frame_duration_us: Option<u64>,
        external_cause: Option<ExternalCauseEvidence>,
    ) -> InteractiveFrameDecision {
        let frame_index = self.frames_scheduled;
        self.frames_scheduled = self.frames_scheduled.saturating_add(1);
        let telemetry_available = observed_frame_duration_us.is_some();
        let frame_dropped =
            observed_frame_duration_us.is_some_and(|dur| dur > self.config.frame_cadence_budget_us);

        // Drain any items left in disabled_fifo if mode was switched dynamically.
        if self.config.mode != BackpressureControlMode::Disabled && !self.disabled_fifo.is_empty() {
            while let Some(entry) = self.disabled_fifo.pop_front() {
                match entry {
                    ArrivalEntry::Input(inp) => self.pending_inputs.push_back(inp),
                    ArrivalEntry::Deferrable(def) => self.pending_deferrable.push_back(def),
                }
            }
        } else if self.config.mode == BackpressureControlMode::Disabled {
            while let Some(inp) = self.pending_inputs.pop_front() {
                self.disabled_fifo.push_back(ArrivalEntry::Input(inp));
            }
            while let Some(def) = self.pending_deferrable.pop_front() {
                self.disabled_fifo.push_back(ArrivalEntry::Deferrable(def));
            }
            while let Some(def) = self.deferred_background.pop_front() {
                self.disabled_fifo.push_back(ArrivalEntry::Deferrable(def));
            }
        }

        let total_cap = self.config.input_reserve.s3fifo.total_capacity.max(1);
        let backlog_items = if self.config.mode == BackpressureControlMode::Disabled {
            self.disabled_fifo.len()
        } else {
            self.pending_inputs.len()
                + self.pending_deferrable.len()
                + self.deferred_background.len()
        };
        let fill_ratio = (backlog_items as f64 / total_cap as f64).clamp(0.0, 1.0);

        let (effective_mode, fallback_reason, tier, severity, pac_bayes_actions) =
            match self.config.mode {
                BackpressureControlMode::Disabled => (
                    BackpressureControlMode::Disabled,
                    None,
                    BackpressureTier::Green,
                    0.0,
                    None,
                ),
                BackpressureControlMode::FixedFallback => {
                    let (t, sev) = fixed_tier_and_severity(fill_ratio, frame_dropped);
                    (BackpressureControlMode::FixedFallback, None, t, sev, None)
                }
                BackpressureControlMode::AdaptivePacBayes => {
                    if !telemetry_available {
                        let (t, sev) = fixed_tier_and_severity(fill_ratio, false);
                        (
                            BackpressureControlMode::FixedFallback,
                            Some("telemetry_unavailable".to_string()),
                            t,
                            sev,
                            None,
                        )
                    } else {
                        let actions = self.pac_bayes.observe(&QueueObservation {
                            pane_id: primary_pane_id,
                            fill_ratio,
                            frame_dropped,
                            external_cause,
                        });
                        let t = tier_from_severity(actions.severity, fill_ratio);
                        (
                            BackpressureControlMode::AdaptivePacBayes,
                            None,
                            t,
                            actions.severity,
                            Some(actions),
                        )
                    }
                }
            };

        let mut stall_recorded = false;
        if let Some(dur_us) = observed_frame_duration_us {
            if dur_us > self.config.frame_cadence_budget_us {
                stall_recorded = true;
                self.stalls.push(StallRecord {
                    frame_index,
                    effective_mode,
                    observed_frame_duration_us: dur_us,
                    frame_budget_us: self.config.frame_cadence_budget_us,
                    queue_fill_ratio: fill_ratio,
                    severity,
                    input_backlog: self.pending_inputs.len(),
                    deferred_background_len: self.deferred_background.len(),
                    recorded_at_ms: now_ms,
                });
            }
        }

        // Disabled off-switch: unreserved arrival-order FIFO up to total frame budget.
        if effective_mode == BackpressureControlMode::Disabled {
            let mut used = 0u32;
            let mut scheduled_inputs = Vec::new();
            let mut scheduled_deferrable = Vec::new();
            while let Some(front) = self.disabled_fifo.front() {
                let cost = match front {
                    ArrivalEntry::Input(i) => i.work_units,
                    ArrivalEntry::Deferrable(d) => d.work_units,
                };
                if used > 0 && used.saturating_add(cost) > self.config.frame_budget_units {
                    break;
                }
                used = used.saturating_add(cost);
                match self.disabled_fifo.pop_front().expect("checked front") {
                    ArrivalEntry::Input(inp) => {
                        self.inputs_scheduled = self.inputs_scheduled.saturating_add(1);
                        scheduled_inputs.push(inp);
                    }
                    ArrivalEntry::Deferrable(def) => {
                        self.deferrable_scheduled = self.deferrable_scheduled.saturating_add(1);
                        scheduled_deferrable.push(def);
                    }
                }
            }
            let partition = BudgetPartition {
                interactive_budget: self.config.frame_budget_units,
                background_budget: self.config.frame_budget_units,
                shed_action: ShedAction::None,
            };
            return InteractiveFrameDecision {
                frame_index,
                requested_mode: self.config.mode,
                effective_mode,
                fallback_reason,
                telemetry_available,
                tier,
                severity,
                partition,
                pac_bayes_actions,
                scheduled_inputs,
                scheduled_deferrable,
                deferred_count: self.disabled_fifo.len(),
                shed_markers: Vec::new(),
                gap_markers: Vec::new(),
                stall_recorded,
            };
        }

        // Reserved modes (AdaptivePacBayes or FixedFallback):
        // 1. Drain lossless interactive inputs FIRST in strict monotonic sequence order.
        //
        // `ReserveFloorPolicy::partition` computes the guaranteed minimum floor
        // (`interactive_budget`) that background work may never steal. Under
        // `AdaptivePacBayes`, interactive inputs may burst up to the full frame
        // budget (reserving `min_background_progress_units` only when the
        // PAC-Bayes starvation guard is active and deferrable work is waiting),
        // while always keeping at least `partition.interactive_budget`.
        let mut scheduled_inputs = Vec::new();
        let mut input_units_used = 0u32;
        let input_backlog_u32 = u32::try_from(self.pending_inputs.len()).unwrap_or(u32::MAX);
        let has_deferrable = !self.pending_deferrable.is_empty()
            || !self.deferred_background.is_empty()
            || self.reserve.metrics().queue_stats.small_len > 0
            || self.reserve.metrics().queue_stats.main_len > 0;
        let starvation_guard_active = pac_bayes_actions
            .as_ref()
            .is_some_and(|a| a.starvation_guard_active);
        let interactive_cap = if effective_mode == BackpressureControlMode::FixedFallback {
            let fixed_share = ((f64::from(self.config.frame_budget_units)
                * self.config.fixed_interactive_fraction.clamp(0.1, 1.0))
            .round() as u32)
                .max(1);
            if has_deferrable {
                fixed_share
            } else {
                self.config.frame_budget_units.max(1)
            }
        } else {
            let reserve_floor = self
                .reserve
                .policy()
                .partition(
                    self.config.frame_budget_units,
                    tier,
                    severity,
                    input_backlog_u32,
                )
                .interactive_budget
                .max(1);
            let reserved_for_bg = if starvation_guard_active && has_deferrable {
                self.config.min_background_progress_units
            } else {
                0
            };
            self.config
                .frame_budget_units
                .saturating_sub(reserved_for_bg)
                .max(reserve_floor)
                .max(1)
        };
        while let Some(front) = self.pending_inputs.front() {
            if input_units_used > 0
                && input_units_used.saturating_add(front.work_units) > interactive_cap
            {
                break;
            }
            let inp = self.pending_inputs.pop_front().expect("checked front");
            input_units_used = input_units_used.saturating_add(inp.work_units);
            self.inputs_scheduled = self.inputs_scheduled.saturating_add(1);
            scheduled_inputs.push(inp);
        }

        // 2. Feed deferred background items (for eventual progress) + newly submitted
        //    deferrable items through InputReserveController::submit & schedule_frame.
        let mut frame_shed_markers = Vec::new();
        let mut frame_gap_markers = Vec::new();

        // Re-admit bounded deferred background items at the S3-FIFO small-queue
        // capacity pace once incoming burst submissions subside (or when the
        // starvation guard fires) so deferred work makes guaranteed eventual
        // progress without immediately self-evicting back out of the small ring.
        let small_cap =
            ((total_cap as f64 * self.config.input_reserve.s3fifo.small_fraction).ceil() as usize)
                .max(1);
        let readmit_limit = if self.pending_deferrable.is_empty() {
            self.deferred_background.len().min(small_cap)
        } else if starvation_guard_active {
            self.deferred_background.len().min(small_cap.min(2))
        } else {
            0
        };
        for _ in 0..readmit_limit {
            if let Some(def) = self.deferred_background.pop_front() {
                self.submit_to_reserve(
                    def,
                    tier,
                    severity,
                    now_ms,
                    &mut frame_shed_markers,
                    &mut frame_gap_markers,
                );
            }
        }
        while let Some(def) = self.pending_deferrable.pop_front() {
            self.submit_to_reserve(
                def,
                tier,
                severity,
                now_ms,
                &mut frame_shed_markers,
                &mut frame_gap_markers,
            );
        }

        let remaining_budget = self
            .config
            .frame_budget_units
            .saturating_sub(input_units_used);
        let effective_tier_for_reserve = if self.pending_inputs.is_empty()
            && scheduled_inputs.is_empty()
            && remaining_budget >= self.config.min_background_progress_units
            && tier == BackpressureTier::Black
        {
            // When interactive work has completely drained, relax IsolateInteractive
            // to Red so deferred background work makes eventual progress.
            BackpressureTier::Red
        } else {
            tier
        };

        let reserve_budget = if effective_mode == BackpressureControlMode::FixedFallback {
            remaining_budget.min(
                self.config
                    .fixed_background_max_units
                    .max(self.config.min_background_progress_units),
            )
        } else {
            remaining_budget
        };

        let remaining_inputs_u32 = u32::try_from(self.pending_inputs.len()).unwrap_or(u32::MAX);
        let frame_res = self.reserve.schedule_frame(
            reserve_budget,
            effective_tier_for_reserve,
            severity,
            remaining_inputs_u32,
            now_ms,
        );

        let mut scheduled_deferrable = Vec::with_capacity(frame_res.selected.len());
        for selected in frame_res.selected {
            if let Some(def) = self.item_meta.remove(&selected.id) {
                self.deferrable_scheduled = self.deferrable_scheduled.saturating_add(1);
                scheduled_deferrable.push(def);
            }
        }

        for marker in frame_res.shed_markers {
            self.shed_markers.push(marker.clone());
            frame_shed_markers.push(marker.clone());
            if let Some(def) = self.item_meta.remove(&marker.item_id) {
                self.enqueue_deferred_or_gap(def, marker.reason, now_ms, &mut frame_gap_markers);
            }
        }

        let reserve_stats = self.reserve.metrics().queue_stats;
        let total_deferred =
            self.deferred_background.len() + reserve_stats.small_len + reserve_stats.main_len;

        InteractiveFrameDecision {
            frame_index,
            requested_mode: self.config.mode,
            effective_mode,
            fallback_reason,
            telemetry_available,
            tier,
            severity,
            partition: frame_res.partition,
            pac_bayes_actions,
            scheduled_inputs,
            scheduled_deferrable,
            deferred_count: total_deferred,
            shed_markers: frame_shed_markers,
            gap_markers: frame_gap_markers,
            stall_recorded,
        }
    }

    fn submit_to_reserve(
        &mut self,
        def: DeferrableWorkItem,
        tier: BackpressureTier,
        severity: f64,
        now_ms: u64,
        frame_shed_markers: &mut Vec<ShedMarker>,
        frame_gap_markers: &mut Vec<ObservationGapMarker>,
    ) {
        let work_item = WorkItem {
            id: def.id,
            pane_id: def.pane_id,
            class: def.class,
            work_units: def.work_units,
            submitted_at_ms: def.submitted_at_ms,
            sequence: 0,
        };
        self.item_meta.insert(def.id, def);
        let admit_shed = self.reserve.submit(work_item, tier, severity, now_ms);
        for marker in admit_shed {
            self.shed_markers.push(marker.clone());
            frame_shed_markers.push(marker.clone());
            if let Some(evicted) = self.item_meta.remove(&marker.item_id) {
                self.enqueue_deferred_or_gap(evicted, marker.reason, now_ms, frame_gap_markers);
            }
        }
    }
}

fn fixed_tier_and_severity(fill_ratio: f64, frame_dropped: bool) -> (BackpressureTier, f64) {
    if fill_ratio >= 0.90 && frame_dropped {
        (BackpressureTier::Black, 0.90)
    } else if fill_ratio >= 0.70 || frame_dropped {
        (BackpressureTier::Red, 0.65)
    } else if fill_ratio >= 0.40 {
        (BackpressureTier::Yellow, 0.35)
    } else {
        (BackpressureTier::Green, 0.0)
    }
}

fn tier_from_severity(severity: f64, fill_ratio: f64) -> BackpressureTier {
    if severity >= 0.85 || (severity >= 0.75 && fill_ratio >= 0.90) {
        BackpressureTier::Black
    } else if severity >= 0.50 || fill_ratio >= 0.75 {
        BackpressureTier::Red
    } else if severity >= 0.20 || fill_ratio >= 0.45 {
        BackpressureTier::Yellow
    } else {
        BackpressureTier::Green
    }
}

// =============================================================================
// Live monotonic presentation-path latency instrumentation (vs ProxyOnly)
// =============================================================================

/// Why a stage or end-to-end interval could not be measured.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UnmeasuredStageReason {
    MissingMarker,
    ClockDomainChanged {
        from_stage: InputLatencyStage,
        to_stage: InputLatencyStage,
        from_clock_domain_id: u64,
        to_clock_domain_id: u64,
    },
    TimestampRegressed {
        from_stage: InputLatencyStage,
        to_stage: InputLatencyStage,
    },
    TelemetryUnavailable,
}

/// Explicit report of an unmeasured stage transition or missing presentation marker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnmeasuredStageReport {
    pub trace_id: u64,
    pub stage: InputLatencyStage,
    pub reason: UnmeasuredStageReason,
}

/// Measured percentile summary for one single-clock-domain adjacent stage interval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveStageSummary {
    pub sample_count: usize,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
}

/// Honest live-vs-proxy presentation-path latency report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LivePresentationLatencyReport {
    /// `LiveObserved` ONLY when produced by [`LivePresentationTracer`] with
    /// available telemetry and at least one complete single-clock-domain sample;
    /// `ProxyOnly` for offline/synthetic collectors.
    pub evidence_class: InputLatencyEvidenceClass,
    pub telemetry_available: bool,
    pub clock_domain_id: u64,
    pub producer_id: u64,
    pub total_traces: usize,
    pub complete_samples: usize,
    pub incomplete_samples: usize,
    pub clock_mismatch_samples: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_p50_us: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_p95_us: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_p99_us: Option<u64>,
    pub measured_stages: BTreeMap<String, LiveStageSummary>,
    pub unmeasured_stages: Vec<UnmeasuredStageReport>,
}

/// Live monotonic presentation-path latency tracer bound to a single
/// `std::time::Instant` origin and explicit clock-domain / producer identity.
#[derive(Debug)]
pub struct LivePresentationTracer {
    origin: Instant,
    producer_id: InputLatencyProducerId,
    clock_domain_id: InputLatencyClockDomainId,
    telemetry_available: bool,
    next_trace_id: u64,
    in_flight: BTreeMap<u64, InputLatencyMeasurement>,
    completed: Vec<InputLatencyMeasurement>,
}

impl LivePresentationTracer {
    /// Create a live tracer with explicit non-zero producer and monotonic clock domain IDs.
    #[must_use]
    pub fn new(producer_id: u64, clock_domain_id: u64) -> Self {
        Self {
            origin: Instant::now(),
            producer_id: InputLatencyProducerId::new(producer_id.max(1)).expect("non-zero"),
            clock_domain_id: InputLatencyClockDomainId::new(clock_domain_id.max(1))
                .expect("non-zero"),
            telemetry_available: true,
            next_trace_id: 1,
            in_flight: BTreeMap::new(),
            completed: Vec::new(),
        }
    }

    /// Toggle whether live presentation telemetry is available (false reports
    /// `TelemetryUnavailable` explicitly instead of fabricating zeros).
    pub fn set_telemetry_available(&mut self, available: bool) {
        self.telemetry_available = available;
    }

    #[must_use]
    pub fn clock_domain_id(&self) -> InputLatencyClockDomainId {
        self.clock_domain_id
    }

    #[must_use]
    pub fn producer_id(&self) -> InputLatencyProducerId {
        self.producer_id
    }

    fn now_us(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    /// Begin a live input trace at `KeyEvent` using the shared monotonic clock.
    pub fn begin_input(&mut self) -> u64 {
        let trace_id = self.next_trace_id;
        self.next_trace_id = self.next_trace_id.saturating_add(1);
        let mut m = InputLatencyMeasurement::new(trace_id);
        if self.telemetry_available {
            let _ = m.record_stage(
                InputLatencyStage::KeyEvent,
                InputLatencyTimestamp::new(self.now_us(), self.producer_id, self.clock_domain_id),
            );
        }
        self.in_flight.insert(trace_id, m);
        trace_id
    }

    /// Record a live downstream stage (`PtyWrite`, `PtyRead`, `TermUpdate`,
    /// `RenderSubmit`, `GpuPresent`) on the tracer's monotonic clock domain.
    pub fn mark_stage(&mut self, trace_id: u64, stage: InputLatencyStage) {
        if !self.telemetry_available {
            return;
        }
        let ts = self.now_us();
        if let Some(m) = self.in_flight.get_mut(&trace_id) {
            let _ = m.record_stage(
                stage,
                InputLatencyTimestamp::new(ts, self.producer_id, self.clock_domain_id),
            );
        }
    }

    /// Record a stage timestamp carrying an explicit external clock domain ID
    /// (e.g. a GPU or remote clock domain); if it differs from the predecessor's
    /// domain, [`Self::report`] refuses subtraction and reports `ClockDomainChanged`.
    pub fn mark_stage_with_clock_domain(
        &mut self,
        trace_id: u64,
        stage: InputLatencyStage,
        timestamp_us: u64,
        producer_id: InputLatencyProducerId,
        clock_domain_id: InputLatencyClockDomainId,
    ) {
        if !self.telemetry_available {
            return;
        }
        if let Some(m) = self.in_flight.get_mut(&trace_id) {
            let _ = m.record_stage(
                stage,
                InputLatencyTimestamp::new(timestamp_us, producer_id, clock_domain_id),
            );
        }
    }

    /// Finalize an in-flight trace (even if presentation markers were omitted).
    pub fn finish_trace(&mut self, trace_id: u64) {
        if let Some(m) = self.in_flight.remove(&trace_id) {
            self.completed.push(m);
        }
    }

    /// Produce an honest live presentation-path latency report.
    #[must_use]
    pub fn report(&self) -> LivePresentationLatencyReport {
        let all_traces: Vec<&InputLatencyMeasurement> = self
            .completed
            .iter()
            .chain(self.in_flight.values())
            .collect();

        if !self.telemetry_available {
            let unmeasured = all_traces
                .iter()
                .map(|m| UnmeasuredStageReport {
                    trace_id: m.id,
                    stage: InputLatencyStage::KeyEvent,
                    reason: UnmeasuredStageReason::TelemetryUnavailable,
                })
                .collect();
            return LivePresentationLatencyReport {
                evidence_class: InputLatencyEvidenceClass::LiveObserved,
                telemetry_available: false,
                clock_domain_id: self.clock_domain_id.get(),
                producer_id: self.producer_id.get(),
                total_traces: all_traces.len(),
                complete_samples: 0,
                incomplete_samples: all_traces.len(),
                clock_mismatch_samples: 0,
                total_p50_us: None,
                total_p95_us: None,
                total_p99_us: None,
                measured_stages: BTreeMap::new(),
                unmeasured_stages: unmeasured,
            };
        }

        let mut complete_totals = Vec::new();
        let mut stage_buckets: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        let mut unmeasured_stages = Vec::new();
        let mut incomplete_samples = 0usize;
        let mut clock_mismatch_samples = 0usize;

        for m in &all_traces {
            let mut trace_complete = true;
            let mut trace_clock_mismatch = false;

            // Check every declared stage for missing markers first.
            for &stage in InputLatencyStage::ALL {
                if m.stage_timestamp(stage).is_none() {
                    trace_complete = false;
                    unmeasured_stages.push(UnmeasuredStageReport {
                        trace_id: m.id,
                        stage,
                        reason: UnmeasuredStageReason::MissingMarker,
                    });
                }
            }

            // Inspect every adjacent stage pair independently so partial traces
            // still report genuinely measured earlier stages while explicitly
            // flagging any clock-domain change or regression.
            for pair in InputLatencyStage::ALL.windows(2) {
                let from = pair[0];
                let to = pair[1];
                let (Some(ts_from), Some(ts_to)) = (m.stage_timestamp(from), m.stage_timestamp(to))
                else {
                    continue;
                };
                if ts_from.clock_domain_id != ts_to.clock_domain_id {
                    trace_complete = false;
                    trace_clock_mismatch = true;
                    unmeasured_stages.push(UnmeasuredStageReport {
                        trace_id: m.id,
                        stage: to,
                        reason: UnmeasuredStageReason::ClockDomainChanged {
                            from_stage: from,
                            to_stage: to,
                            from_clock_domain_id: ts_from.clock_domain_id.get(),
                            to_clock_domain_id: ts_to.clock_domain_id.get(),
                        },
                    });
                    continue;
                }
                if ts_to.timestamp_us < ts_from.timestamp_us {
                    trace_complete = false;
                    unmeasured_stages.push(UnmeasuredStageReport {
                        trace_id: m.id,
                        stage: to,
                        reason: UnmeasuredStageReason::TimestampRegressed {
                            from_stage: from,
                            to_stage: to,
                        },
                    });
                    continue;
                }
                let delta_us = ts_to.timestamp_us - ts_from.timestamp_us;
                let key = format!("{}->{}", from.label(), to.label());
                stage_buckets.entry(key).or_default().push(delta_us);
            }

            if trace_clock_mismatch {
                clock_mismatch_samples += 1;
            }
            if trace_complete {
                if let Ok(total_us) = m.total_latency_us() {
                    complete_totals.push(total_us);
                } else {
                    incomplete_samples += 1;
                }
            } else {
                incomplete_samples += 1;
            }
        }

        complete_totals.sort_unstable();
        let total_p50_us = percentile_nearest_rank(&complete_totals, Percentile::P50);
        let total_p95_us = percentile_nearest_rank(&complete_totals, Percentile::P95);
        let total_p99_us = percentile_nearest_rank(&complete_totals, Percentile::P99);

        let mut measured_stages = BTreeMap::new();
        for (stage_key, mut values) in stage_buckets {
            values.sort_unstable();
            if let (Some(p50), Some(p95), Some(p99), Some(&max_us)) = (
                percentile_nearest_rank(&values, Percentile::P50),
                percentile_nearest_rank(&values, Percentile::P95),
                percentile_nearest_rank(&values, Percentile::P99),
                values.last(),
            ) {
                measured_stages.insert(
                    stage_key,
                    LiveStageSummary {
                        sample_count: values.len(),
                        p50_us: p50,
                        p95_us: p95,
                        p99_us: p99,
                        max_us,
                    },
                );
            }
        }

        LivePresentationLatencyReport {
            evidence_class: InputLatencyEvidenceClass::LiveObserved,
            telemetry_available: true,
            clock_domain_id: self.clock_domain_id.get(),
            producer_id: self.producer_id.get(),
            total_traces: all_traces.len(),
            complete_samples: complete_totals.len(),
            incomplete_samples,
            clock_mismatch_samples,
            total_p50_us,
            total_p95_us,
            total_p99_us,
            measured_stages,
            unmeasured_stages,
        }
    }
}

/// Summarize an offline/synthetic [`InputLatencyCollector`] while permanently
/// preserving [`InputLatencyEvidenceClass::ProxyOnly`] so proxy data can never
/// be mistaken for live presentation-path proof.
#[must_use]
pub fn summarize_proxy_latency_collector(
    collector: &InputLatencyCollector,
) -> LivePresentationLatencyReport {
    let valid = collector.validate_evidence().is_ok();
    let total_p50_us = if valid {
        collector.total_latency_percentile(Percentile::P50).ok()
    } else {
        None
    };
    let total_p95_us = if valid {
        collector.total_latency_percentile(Percentile::P95).ok()
    } else {
        None
    };
    let total_p99_us = if valid {
        collector.total_latency_percentile(Percentile::P99).ok()
    } else {
        None
    };
    LivePresentationLatencyReport {
        evidence_class: InputLatencyEvidenceClass::ProxyOnly,
        telemetry_available: true,
        clock_domain_id: 0,
        producer_id: 0,
        total_traces: collector.count(),
        complete_samples: if valid { collector.count() } else { 0 },
        incomplete_samples: if valid { 0 } else { collector.count() },
        clock_mismatch_samples: 0,
        total_p50_us,
        total_p95_us,
        total_p99_us,
        measured_stages: BTreeMap::new(),
        unmeasured_stages: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lossless_inputs_preserve_exact_order_across_frames_under_overload() {
        let mut coord = InteractivePressureCoordinator::new(InteractivePressureConfig {
            frame_budget_units: 30,
            fixed_interactive_fraction: 0.6,
            ..Default::default()
        });
        for i in 0..50u64 {
            coord.submit_deferrable(99, i, WorkItemClass::BackgroundCapture, 10, 1_000);
        }
        for i in 0..10u64 {
            coord.accept_input(1, vec![b'a' + (i as u8)], 5, 1_000 + i, i + 1);
        }
        let mut seen = Vec::new();
        for frame in 0..6u64 {
            let dec = coord.schedule_frame(1, 1_010 + frame * 16, Some(8_000), None);
            for inp in dec.scheduled_inputs {
                seen.push(inp.seq);
            }
        }
        assert_eq!(seen, (0..10u64).collect::<Vec<_>>());
    }

    #[test]
    fn unavailable_telemetry_falls_back_to_fixed_and_reports_explicitly() {
        let mut coord = InteractivePressureCoordinator::with_defaults();
        coord.accept_input(1, b"x".to_vec(), 5, 1_000, 1);
        let dec = coord.schedule_frame(1, 1_016, None, None);
        assert_eq!(
            dec.requested_mode,
            BackpressureControlMode::AdaptivePacBayes
        );
        assert_eq!(dec.effective_mode, BackpressureControlMode::FixedFallback);
        assert_eq!(
            dec.fallback_reason.as_deref(),
            Some("telemetry_unavailable")
        );
        assert!(!dec.telemetry_available);
        assert_eq!(coord.pac_bayes().total_observations(), 0);
    }
}
