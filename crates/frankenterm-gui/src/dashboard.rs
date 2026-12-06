//! Dashboard models for frankenterm-gui.
//!
//! `LivePaneDashboard` powers the visible pane dashboard with current mux
//! registrations, text filtering, and exact focus selection. The older agent
//! panel models below remain available for the future watcher integration.
//! Live activity hints use observed GUI input/output and terminal title hints;
//! fresh, exact watcher captures supplement panes without local observations.
//! Neither source grants mutation authority or proves process health.
#![allow(dead_code)]

use frankenterm_core::agent_pane_state::{
    AgentDetectionConfig, AgentPaneState, AutoLayoutPolicy, PaneActivityTimestamps,
};
use frankenterm_core::agent_provider::AgentProvider;
use mux::pane::PaneId;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub(crate) mod agent_activity;

/// Bound the operator's pane picker independently of the mux's fleet limit.
pub const MAX_LIVE_DASHBOARD_PANES: usize = 4096;
const MAX_DASHBOARD_TEXT_CHARS: usize = 256;

/// Display metadata from one exact, live mux registration. Activity is an
/// advisory GUI observation, not watcher-confirmed agent ownership.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveDashboardPane {
    pub pane_id: PaneId,
    pub registration: [u8; 16],
    pub tab_id: mux::tab::TabId,
    pub tab_position: usize,
    pub domain: String,
    pub title: String,
    pub is_focused: bool,
    pub watcher_state: Option<AgentPaneState>,
    pub activity: Option<AgentActivityHint>,
}

/// A title may suggest a provider; silence after local input warrants inspection.
/// Neither observation authorizes an intervention (ft-7h5da.7.10).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentActivityHint {
    pub provider: AgentProvider,
    pub state: Option<AgentPaneState>,
    pub recent_output: bool,
    pub awaiting_output: bool,
}

impl AgentActivityHint {
    pub fn label(&self) -> String {
        let activity = match self.state {
            Some(AgentPaneState::Active) if self.recent_output => "recent output",
            Some(AgentPaneState::Active) if self.awaiting_output => "waiting for output",
            Some(AgentPaneState::Active) => "observing",
            Some(AgentPaneState::Thinking) => "waiting for output",
            Some(AgentPaneState::Stuck) => "no response observed",
            Some(AgentPaneState::Idle) => "quiet",
            Some(AgentPaneState::Human) | None => "observing",
        };
        format!("{}? · {activity}", self.provider)
    }

    pub fn needs_attention(&self) -> bool {
        self.state == Some(AgentPaneState::Stuck)
    }
}

#[derive(Debug)]
struct AgentOutputCounter {
    registration: [u8; 16],
    count: AtomicU64,
}

/// Captured before an input attempt and committed only after a successful write.
/// Keeping the exact counter also rejects a completion after pane/provider reuse.
pub struct AgentInputObservation {
    pane_id: PaneId,
    output: Arc<AgentOutputCounter>,
    before_output: u64,
}

/// Exact output observations, independent of the lossy/aliased repaint bitmap.
/// The lock only swaps or clones a bounded immutable index; pane callbacks and
/// destruction of the old index happen outside it. Output needs no GUI task.
#[derive(Default)]
pub struct AgentOutputObservations {
    tracked: Mutex<Arc<HashMap<PaneId, Arc<AgentOutputCounter>>>>,
}

impl AgentOutputObservations {
    pub fn replace_tracked(&self, activity: &LiveAgentActivity) {
        let next = Arc::new(
            activity
                .panes
                .iter()
                .map(|(&id, pane)| (id, Arc::clone(&pane.output)))
                .collect(),
        );
        let previous = {
            let mut tracked = self.tracked.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::replace(&mut *tracked, next)
        };
        drop(previous);
    }

    pub fn record(&self, pane_id: PaneId, registration: [u8; 16]) {
        let tracked = Arc::clone(&self.tracked.lock().unwrap_or_else(|p| p.into_inner()));
        if let Some(output) = tracked.get(&pane_id)
            && output.registration == registration
        {
            let _ = output
                .count
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                    count.checked_add(1)
                });
        }
    }
}

#[derive(Debug)]
struct ObservedPaneActivity {
    output: Arc<AgentOutputCounter>,
    observed_output: u64,
    title: String,
    provider: Option<AgentProvider>,
    first_observed_ms: u64,
    last_output_ms: Option<u64>,
    last_input_ms: Option<u64>,
    awaiting_output: bool,
}

impl ObservedPaneActivity {
    fn synchronize_output(&mut self, now_ms: u64) {
        let count = self.output.count.load(Ordering::Relaxed);
        if self.observed_output != count {
            self.observed_output = count;
            self.last_output_ms = Some(now_ms);
            self.awaiting_output = false;
        }
    }
}

/// Bounded GUI-only observations fenced against numeric pane-ID reuse.
/// Retains no command text, terminal output, process queries, or storage reads.
#[derive(Default)]
pub struct LiveAgentActivity {
    panes: HashMap<PaneId, ObservedPaneActivity>,
    published: HashMap<[u8; 16], AgentActivityHint>,
}

impl LiveAgentActivity {
    pub fn observe(&mut self, pane_id: PaneId, registration: [u8; 16], title: &str, now_ms: u64) {
        if !self.panes.contains_key(&pane_id) && self.panes.len() >= MAX_LIVE_DASHBOARD_PANES {
            return;
        }
        let title = dashboard_text(title);
        let pane = self
            .panes
            .entry(pane_id)
            .or_insert_with(|| ObservedPaneActivity {
                output: Arc::new(AgentOutputCounter {
                    registration,
                    count: AtomicU64::new(0),
                }),
                observed_output: 0,
                title: String::new(),
                provider: None,
                first_observed_ms: now_ms,
                last_output_ms: None,
                last_input_ms: None,
                awaiting_output: false,
            });
        if pane.output.registration != registration || pane.title != title {
            let diagnostics = AgentProvider::diagnostics_from_process_name(&title);
            let provider = if diagnostics.ambiguous || diagnostics.is_unknown() {
                None
            } else {
                diagnostics.selected
            };
            if pane.output.registration != registration || pane.provider != provider {
                // Replace the counter too: a delayed source callback holding an
                // old index cannot update a replacement pane or provider hint.
                pane.output = Arc::new(AgentOutputCounter {
                    registration,
                    count: AtomicU64::new(0),
                });
                pane.observed_output = 0;
                pane.first_observed_ms = now_ms;
                pane.last_output_ms = None;
                pane.last_input_ms = None;
                pane.awaiting_output = false;
            }
            pane.title = title;
            pane.provider = provider;
        }
        pane.synchronize_output(now_ms);
    }

    pub fn input_observation(
        &self,
        pane_id: PaneId,
        registration: [u8; 16],
    ) -> Option<AgentInputObservation> {
        let pane = self.panes.get(&pane_id)?;
        if pane.output.registration != registration {
            return None;
        }
        Some(AgentInputObservation {
            pane_id,
            output: Arc::clone(&pane.output),
            before_output: pane.output.count.load(Ordering::Relaxed),
        })
    }

    pub fn record_input(&mut self, observation: AgentInputObservation, now_ms: u64) {
        if let Some(pane) = self.panes.get_mut(&observation.pane_id)
            && Arc::ptr_eq(&pane.output, &observation.output)
        {
            pane.synchronize_output(now_ms);
            pane.last_input_ms = Some(now_ms);
            // Output can arrive while the write completes. Do not discard that
            // response and later accuse the pane of failing to produce output.
            pane.awaiting_output = pane.observed_output == observation.before_output;
        }
    }

    pub fn hint(
        &self,
        pane_id: PaneId,
        registration: [u8; 16],
        now_ms: u64,
        config: &AgentDetectionConfig,
    ) -> Option<AgentActivityHint> {
        if !config.enabled {
            return None;
        }
        let pane = self.panes.get(&pane_id)?;
        if pane.output.registration != registration || now_ms < pane.first_observed_ms {
            return None;
        }
        let provider = pane.provider.clone()?;
        let new_output = pane.output.count.load(Ordering::Relaxed) != pane.observed_output;
        let last_output_ms = if new_output {
            Some(now_ms)
        } else {
            pane.last_output_ms
        };
        let state = if last_output_ms.is_none()
            && pane.last_input_ms.is_none()
            && now_ms.saturating_sub(pane.first_observed_ms) < config.idle_silence_ms
        {
            // Observing a quiet pane is not evidence that it just emitted output.
            None
        } else {
            let mut last_output_ms = last_output_ms.unwrap_or(pane.first_observed_ms);
            if pane.awaiting_output && !new_output {
                // Input after output within the same millisecond still starts
                // a response grace period. The window's clock starts at 1 ms.
                last_output_ms = last_output_ms.min(
                    pane.last_input_ms
                        .unwrap_or(pane.first_observed_ms)
                        .saturating_sub(1),
                );
            }
            Some(
                PaneActivityTimestamps {
                    last_output_ms,
                    last_input_ms: pane.last_input_ms.unwrap_or(pane.first_observed_ms),
                    is_agent: true,
                    flagged_stuck: false,
                }
                .classify(now_ms, config),
            )
        };
        Some(AgentActivityHint {
            provider,
            state,
            recent_output: last_output_ms.is_some_and(|output| {
                now_ms.saturating_sub(output) < config.active_output_threshold_ms
            }),
            awaiting_output: pane.awaiting_output && !new_output,
        })
    }

    /// Returns true only when the visible hints changed, not on every status
    /// tick. Quiet windows must not acquire an unconditional repaint loop.
    pub fn publish(&mut self, now_ms: u64, config: &AgentDetectionConfig) -> bool {
        let next = self
            .panes
            .iter()
            .filter_map(|(&id, pane)| {
                let registration = pane.output.registration;
                self.hint(id, registration, now_ms, config)
                    .map(|hint| (registration, hint))
            })
            .collect();
        if self.published == next {
            false
        } else {
            self.published = next;
            true
        }
    }

    pub fn retain(&mut self, registrations: &HashSet<[u8; 16]>) {
        self.panes
            .retain(|_, pane| registrations.contains(&pane.output.registration));
    }

    pub fn remove(&mut self, pane_id: PaneId) {
        self.panes.remove(&pane_id);
    }

    pub fn clear(&mut self) {
        self.panes.clear();
    }
}

/// Keep terminal-controlled titles out of the dashboard's control syntax and
/// bound their contribution to filtering and layout.
pub fn dashboard_text(text: &str) -> String {
    text.chars()
        .take(MAX_DASHBOARD_TEXT_CHARS)
        .filter(|ch| !ch.is_control())
        .collect()
}

impl LiveDashboardPane {
    pub fn label(&self) -> String {
        format!(
            "{}Tab {} / pane {} · {} · {}{}",
            if self.is_focused { "● " } else { "" },
            self.tab_position.saturating_add(1),
            self.pane_id,
            self.domain,
            self.title,
            self.activity
                .as_ref()
                .filter(|hint| hint.state.is_some())
                .map(|hint| format!(" · {}", hint.label()))
                .or_else(|| {
                    self.watcher_state
                        .map(|state| format!(" · captured agent · {}", state.as_token()))
                })
                .or_else(|| {
                    self.activity
                        .as_ref()
                        .map(|hint| format!(" · {}", hint.label()))
                })
                .unwrap_or_default(),
        )
    }

    fn matches(&self, query: &str) -> bool {
        let text = self.label().to_lowercase();
        query.split_whitespace().all(|word| text.contains(word))
    }
}

/// Selection is tied to the registration generation rather than a row index
/// or reusable numeric pane id. Refreshing cannot silently retarget Enter.
#[derive(Default)]
pub struct LivePaneDashboard {
    panes: Vec<LiveDashboardPane>,
    query: String,
    selected: Option<[u8; 16]>,
    initialized: bool,
    attention_only: bool,
    pub truncated: bool,
}

impl LivePaneDashboard {
    pub fn replace_panes(&mut self, mut panes: Vec<LiveDashboardPane>, truncated: bool) {
        self.truncated = truncated || panes.len() > MAX_LIVE_DASHBOARD_PANES;
        panes.truncate(MAX_LIVE_DASHBOARD_PANES);
        self.panes = panes;
        let matches = self.matching_indices();
        if !self.initialized {
            self.selected = matches
                .iter()
                .find(|&&index| self.panes[index].is_focused)
                .or_else(|| matches.first())
                .map(|&index| self.panes[index].registration);
            self.initialized = true;
        } else if !matches
            .iter()
            .any(|&index| Some(self.panes[index].registration) == self.selected)
        {
            self.selected = None;
        }
    }

    pub fn panes(&self) -> &[LiveDashboardPane] {
        &self.panes
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn attention_only(&self) -> bool {
        self.attention_only
    }

    pub fn set_attention_only(&mut self, enabled: bool) {
        self.attention_only = enabled;
        self.selected = self
            .matching_indices()
            .first()
            .map(|&index| self.panes[index].registration);
    }

    pub fn set_query(&mut self, query: String) {
        self.query = dashboard_text(&query);
        self.selected = self
            .matching_indices()
            .first()
            .map(|&index| self.panes[index].registration);
    }

    pub fn matching_indices(&self) -> Vec<usize> {
        let query = self.query.to_lowercase();
        self.panes
            .iter()
            .enumerate()
            .filter_map(|(index, pane)| {
                (pane.matches(&query)
                    && (!self.attention_only
                        || pane
                            .activity
                            .as_ref()
                            .is_some_and(AgentActivityHint::needs_attention)))
                .then_some(index)
            })
            .collect()
    }

    pub fn selected_registration(&self) -> Option<[u8; 16]> {
        self.selected
    }

    pub fn selected_row(&self, matches: &[usize]) -> Option<usize> {
        matches
            .iter()
            .position(|&index| Some(self.panes[index].registration) == self.selected)
    }

    pub fn move_selection(&mut self, forward: bool) {
        let matches = self.matching_indices();
        if matches.is_empty() {
            self.selected = None;
            return;
        }
        let row = match self.selected_row(&matches) {
            Some(row) if forward => row.saturating_add(1).min(matches.len() - 1),
            Some(row) => row.saturating_sub(1),
            None if forward => 0,
            None => matches.len() - 1,
        };
        self.selected = Some(self.panes[matches[row]].registration);
    }
}

/// Which section of the dashboard is currently focused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DashboardSection {
    #[default]
    PaneList,
    Health,
    Events,
    Search,
}

impl DashboardSection {
    pub fn next(self) -> Self {
        match self {
            Self::PaneList => Self::Health,
            Self::Health => Self::Events,
            Self::Events => Self::Search,
            Self::Search => Self::PaneList,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::PaneList => "Panes",
            Self::Health => "Health",
            Self::Events => "Events",
            Self::Search => "Search",
        }
    }
}

/// A row in the pane list section.
#[derive(Debug, Clone)]
pub struct PaneListEntry {
    pub pane_id: PaneId,
    pub title: String,
    pub agent_state: AgentPaneState,
    pub agent_name: Option<String>,
    pub backpressure_tier: String,
    pub is_focused: bool,
}

/// An event entry in the events section.
#[derive(Debug, Clone)]
pub struct DashboardEvent {
    pub timestamp_ms: u64,
    pub pane_id: Option<PaneId>,
    pub severity: EventSeverity,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventSeverity {
    Info,
    Warning,
    Error,
}

/// A search result entry.
#[derive(Debug, Clone)]
pub struct SearchResult {
    pub pane_id: PaneId,
    pub pane_title: String,
    pub line_number: i64,
    pub matched_text: String,
}

/// Dashboard panel state.
#[derive(Debug)]
pub struct DashboardPanel {
    /// Whether the dashboard is visible.
    pub visible: bool,
    /// Which section is focused.
    pub active_section: DashboardSection,
    /// Width of the dashboard panel in pixels (side panel mode).
    pub panel_width_px: u32,
    /// Position: left or right side.
    pub position: DashboardPosition,
    /// Pane list entries (updated each render tick).
    pub pane_entries: Vec<PaneListEntry>,
    /// Selected pane index in the list.
    pub selected_pane_idx: usize,
    /// Recent events ring buffer.
    pub events: Vec<DashboardEvent>,
    /// Maximum events to keep.
    pub max_events: usize,
    /// Search query text.
    pub search_query: String,
    /// Search results.
    pub search_results: Vec<SearchResult>,
    /// Current auto-layout policy.
    pub auto_layout: AutoLayoutPolicy,
    /// Summary stats.
    pub stats: DashboardStats,
}

/// Dashboard panel position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DashboardPosition {
    #[default]
    Right,
    Left,
}

/// Aggregate statistics shown at the top of the dashboard.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DashboardStats {
    pub total_panes: usize,
    pub agent_panes: usize,
    pub active_count: usize,
    pub thinking_count: usize,
    pub stuck_count: usize,
    pub idle_count: usize,
    pub human_count: usize,
}

impl DashboardStats {
    /// Compute stats from agent state map.
    pub fn from_states(states: &HashMap<PaneId, AgentPaneState>, total_panes: usize) -> Self {
        let mut stats = Self {
            total_panes,
            ..Default::default()
        };
        for state in states.values() {
            match state {
                AgentPaneState::Active => {
                    stats.active_count += 1;
                    stats.agent_panes += 1;
                }
                AgentPaneState::Thinking => {
                    stats.thinking_count += 1;
                    stats.agent_panes += 1;
                }
                AgentPaneState::Stuck => {
                    stats.stuck_count += 1;
                    stats.agent_panes += 1;
                }
                AgentPaneState::Idle => {
                    stats.idle_count += 1;
                    stats.agent_panes += 1;
                }
                AgentPaneState::Human => {
                    stats.human_count += 1;
                }
            }
        }
        stats
    }
}

impl Default for DashboardPanel {
    fn default() -> Self {
        Self {
            visible: false,
            active_section: DashboardSection::default(),
            panel_width_px: 320,
            position: DashboardPosition::default(),
            pane_entries: Vec::new(),
            selected_pane_idx: 0,
            events: Vec::new(),
            max_events: 200,
            search_query: String::new(),
            search_results: Vec::new(),
            auto_layout: AutoLayoutPolicy::default(),
            stats: DashboardStats::default(),
        }
    }
}

impl DashboardPanel {
    pub fn toggle(&mut self) {
        self.visible = !self.visible;
    }

    pub fn next_section(&mut self) {
        self.active_section = self.active_section.next();
    }

    pub fn select_next_pane(&mut self) {
        if !self.pane_entries.is_empty() {
            self.selected_pane_idx = (self.selected_pane_idx + 1) % self.pane_entries.len();
        }
    }

    pub fn select_prev_pane(&mut self) {
        if !self.pane_entries.is_empty() {
            self.selected_pane_idx = self
                .selected_pane_idx
                .checked_sub(1)
                .unwrap_or(self.pane_entries.len() - 1);
        }
    }

    /// Returns the PaneId of the currently selected pane, if any.
    pub fn selected_pane_id(&self) -> Option<PaneId> {
        self.pane_entries
            .get(self.selected_pane_idx)
            .map(|e| e.pane_id)
    }

    /// Push an event, evicting oldest if at capacity.
    pub fn push_event(&mut self, event: DashboardEvent) {
        if self.events.len() >= self.max_events {
            self.events.remove(0);
        }
        self.events.push(event);
    }

    /// Update pane list from current mux state and agent detection.
    pub fn update_pane_list(
        &mut self,
        entries: Vec<PaneListEntry>,
        agent_states: &HashMap<PaneId, AgentPaneState>,
    ) {
        self.pane_entries = entries;
        self.stats = DashboardStats::from_states(agent_states, self.pane_entries.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live_pane(pane_id: PaneId, generation: u8, title: &str) -> LiveDashboardPane {
        LiveDashboardPane {
            watcher_state: None,
            pane_id,
            registration: [generation; 16],
            tab_id: 7,
            tab_position: 0,
            domain: "build-host".into(),
            title: title.into(),
            is_focused: false,
            activity: None,
        }
    }

    #[test]
    fn watcher_labels_fill_unknown_state_without_overriding_local_observations() {
        let mut pane = live_pane(1, 1, "agent");
        pane.watcher_state = Some(AgentPaneState::Idle);
        assert!(pane.label().ends_with("captured agent · idle"));
        pane.activity = Some(AgentActivityHint {
            provider: AgentProvider::Claude,
            state: None,
            recent_output: false,
            awaiting_output: false,
        });
        assert!(pane.label().ends_with("captured agent · idle"));
        let hint = pane.activity.as_mut().unwrap();
        hint.state = Some(AgentPaneState::Active);
        hint.recent_output = true;
        assert!(pane.label().ends_with("claude? · recent output"));
        pane.activity.as_mut().unwrap().state = None;
        pane.watcher_state = None;
        assert!(pane.label().ends_with("claude? · observing"));
    }

    #[test]
    fn live_refresh_preserves_exact_selection_across_reorder() {
        let first = live_pane(1, 1, "first");
        let second = live_pane(2, 2, "second");
        let mut panel = LivePaneDashboard::default();
        panel.replace_panes(vec![first.clone(), second.clone()], false);
        panel.move_selection(true);
        panel.replace_panes(vec![second, first], false);
        assert_eq!(panel.selected_registration(), Some([2; 16]));
        assert_eq!(panel.selected_row(&panel.matching_indices()), Some(0));
    }

    #[test]
    fn retired_selection_never_inherits_a_reused_pane_id() {
        let mut panel = LivePaneDashboard::default();
        panel.replace_panes(vec![live_pane(5, 1, "old")], false);
        panel.replace_panes(vec![live_pane(5, 2, "replacement")], false);
        assert_eq!(panel.selected_registration(), None);
        assert_eq!(panel.selected_row(&panel.matching_indices()), None);
        panel.move_selection(true);
        assert_eq!(panel.selected_registration(), Some([2; 16]));
        panel.replace_panes(vec![], false);
        panel.move_selection(false);
        assert_eq!(panel.selected_registration(), None);
    }

    #[test]
    fn live_dashboard_filters_all_terms_and_handles_no_matches() {
        let mut panel = LivePaneDashboard::default();
        panel.replace_panes(
            vec![live_pane(1, 1, "Compile Rust"), live_pane(2, 2, "Python")],
            false,
        );
        panel.set_query("RUST BUILD-HOST".into());
        assert_eq!(panel.matching_indices(), vec![0]);
        assert_eq!(panel.selected_registration(), Some([1; 16]));
        panel.set_query("absent".into());
        panel.move_selection(true);
        assert!(panel.matching_indices().is_empty());
        assert_eq!(panel.selected_registration(), None);
    }

    #[test]
    fn live_dashboard_bounds_rows_and_terminal_controlled_text() {
        let mut panel = LivePaneDashboard::default();
        panel.replace_panes(
            (0..MAX_LIVE_DASHBOARD_PANES + 1)
                .map(|id| live_pane(id, 1, "pane"))
                .collect(),
            false,
        );
        assert_eq!(panel.panes().len(), MAX_LIVE_DASHBOARD_PANES);
        assert!(panel.truncated);
        assert_eq!(dashboard_text("a\nb\rc\t\u{1b}"), "abc");
        assert_eq!(dashboard_text(&"λ".repeat(1024)).chars().count(), 256);
        assert!(dashboard_text(&format!("{}claude", "\n".repeat(256))).is_empty());
    }

    fn input(activity: &mut LiveAgentActivity, pane_id: PaneId, generation: u8, now_ms: u64) {
        let observation = activity
            .input_observation(pane_id, [generation; 16])
            .expect("exact tracked input target");
        activity.record_input(observation, now_ms);
    }

    #[test]
    fn live_activity_observes_response_and_quiet_transitions() {
        let config = AgentDetectionConfig::default();
        let output = AgentOutputObservations::default();
        let mut activity = LiveAgentActivity::default();
        activity.observe(1, [1; 16], "claude", 1);
        output.replace_tracked(&activity);
        let initial = activity.hint(1, [1; 16], 1, &config).unwrap();
        assert_eq!(initial.state, None);
        assert_eq!(initial.label(), "claude? · observing");

        output.record(1, [1; 16]);
        activity.observe(1, [1; 16], "claude", 10);
        assert!(
            activity
                .hint(1, [1; 16], 10, &config)
                .unwrap()
                .recent_output
        );
        input(&mut activity, 1, 1, 11);
        assert_eq!(
            activity.hint(1, [1; 16], 5_011, &config).unwrap().state,
            Some(AgentPaneState::Thinking),
        );
        let quiet = activity.hint(1, [1; 16], 30_011, &config).unwrap();
        assert!(quiet.needs_attention());
        assert_eq!(quiet.label(), "claude? · no response observed");

        // A renderer can see published output immediately, before a status tick.
        output.record(1, [1; 16]);
        let resumed = activity.hint(1, [1; 16], 30_012, &config).unwrap();
        assert_eq!(resumed.state, Some(AgentPaneState::Active));
        assert!(resumed.recent_output);
        assert!(!resumed.awaiting_output);
        activity.observe(1, [1; 16], "claude", 30_012);
        assert_eq!(
            activity.hint(1, [1; 16], 90_012, &config).unwrap().state,
            Some(AgentPaneState::Idle),
        );
    }

    #[test]
    fn input_only_and_classifier_fallback_do_not_claim_recent_output() {
        let config = AgentDetectionConfig::default();
        let output = AgentOutputObservations::default();
        let mut activity = LiveAgentActivity::default();
        activity.observe(1, [1; 16], "codex", 1);
        output.replace_tracked(&activity);
        input(&mut activity, 1, 1, 2);
        let waiting = activity.hint(1, [1; 16], 2, &config).unwrap();
        assert_eq!(waiting.state, Some(AgentPaneState::Active));
        assert!(!waiting.recent_output);
        assert_eq!(waiting.label(), "codex? · waiting for output");

        output.record(1, [1; 16]);
        activity.observe(1, [1; 16], "codex", 3);
        let fallback = activity.hint(1, [1; 16], 5_003, &config).unwrap();
        assert_eq!(fallback.state, Some(AgentPaneState::Active));
        assert!(!fallback.recent_output);
        assert!(!fallback.awaiting_output);
        assert_eq!(fallback.label(), "codex? · observing");
    }

    #[test]
    fn output_during_input_write_counts_as_observed_response() {
        let config = AgentDetectionConfig::default();
        let output = AgentOutputObservations::default();
        let mut activity = LiveAgentActivity::default();
        activity.observe(1, [1; 16], "codex", 1);
        output.replace_tracked(&activity);
        let pending = activity.input_observation(1, [1; 16]).unwrap();
        output.record(1, [1; 16]);
        activity.record_input(pending, 2);
        let hint = activity.hint(1, [1; 16], 30_002, &config).unwrap();
        assert!(!hint.awaiting_output);
        assert!(!hint.needs_attention());
    }

    #[test]
    fn same_millisecond_input_after_output_starts_a_response_grace_period() {
        let config = AgentDetectionConfig::default();
        let output = AgentOutputObservations::default();
        let mut activity = LiveAgentActivity::default();
        activity.observe(1, [1; 16], "codex", 1);
        output.replace_tracked(&activity);
        output.record(1, [1; 16]);
        activity.observe(1, [1; 16], "codex", 10);
        input(&mut activity, 1, 1, 10);
        assert_eq!(
            activity.hint(1, [1; 16], 5_010, &config).unwrap().state,
            Some(AgentPaneState::Thinking),
        );
        assert!(
            activity
                .hint(1, [1; 16], 30_010, &config)
                .unwrap()
                .needs_attention()
        );
    }

    #[test]
    fn stale_input_and_output_cannot_cross_registration_reuse() {
        let config = AgentDetectionConfig::default();
        let output = AgentOutputObservations::default();
        let mut activity = LiveAgentActivity::default();
        activity.observe(7, [1; 16], "codex", 1);
        output.replace_tracked(&activity);
        let pending_input = activity.input_observation(7, [1; 16]).unwrap();
        let old_index = Arc::clone(&output.tracked.lock().unwrap());

        activity.observe(7, [2; 16], "codex", 2);
        output.replace_tracked(&activity);
        activity.record_input(pending_input, 3);
        output.record(7, [1; 16]);
        // Also cover an already-running callback that retained the prior index.
        old_index
            .get(&7)
            .unwrap()
            .count
            .fetch_add(1, Ordering::Relaxed);
        assert!(activity.input_observation(7, [1; 16]).is_none());
        assert!(activity.hint(7, [1; 16], 30_002, &config).is_none());
        let replacement = activity.hint(7, [2; 16], 30_002, &config).unwrap();
        assert_eq!(replacement.state, None);
        assert!(!replacement.recent_output);
        assert!(!replacement.awaiting_output);
    }

    #[test]
    fn exact_output_does_not_alias_repaint_bitmap_ids() {
        let config = AgentDetectionConfig::default();
        let output = AgentOutputObservations::default();
        let mut activity = LiveAgentActivity::default();
        activity.observe(1, [1; 16], "codex", 1);
        activity.observe(4097, [2; 16], "claude", 1);
        output.replace_tracked(&activity);
        output.record(1, [1; 16]);
        assert!(activity.hint(1, [1; 16], 2, &config).unwrap().recent_output);
        let other = activity.hint(4097, [2; 16], 2, &config).unwrap();
        assert_eq!(other.state, None);
        assert!(!other.recent_output);
    }

    #[test]
    fn title_hints_reset_when_provider_changes_and_reject_ambiguity() {
        let config = AgentDetectionConfig::default();
        let output = AgentOutputObservations::default();
        let mut activity = LiveAgentActivity::default();
        activity.observe(1, [1; 16], "codex", 1);
        output.replace_tracked(&activity);
        let pending = activity.input_observation(1, [1; 16]).unwrap();
        input(&mut activity, 1, 1, 2);
        activity.observe(1, [1; 16], "claude", 3);
        activity.record_input(pending, 4);
        output.record(1, [1; 16]);
        let changed = activity.hint(1, [1; 16], 30_003, &config).unwrap();
        assert_eq!(changed.provider, AgentProvider::Claude);
        assert_eq!(changed.state, None);
        assert!(!changed.awaiting_output);
        assert!(!changed.recent_output);
        activity.observe(1, [1; 16], "claude codex", 30_004);
        assert!(activity.hint(1, [1; 16], 30_004, &config).is_none());
        activity.observe(1, [1; 16], "ordinary shell", 30_005);
        assert!(activity.hint(1, [1; 16], 30_005, &config).is_none());
    }

    #[test]
    fn observer_is_bounded_and_prunes_closed_registrations() {
        let mut activity = LiveAgentActivity::default();
        for id in 0..MAX_LIVE_DASHBOARD_PANES + 1 {
            let mut registration = [0; 16];
            registration[..8].copy_from_slice(&(id as u64).to_le_bytes());
            activity.observe(id, registration, "codex", 1);
        }
        assert_eq!(activity.panes.len(), MAX_LIVE_DASHBOARD_PANES);
        assert!(!activity.panes.contains_key(&MAX_LIVE_DASHBOARD_PANES));
        activity.retain(&HashSet::from([[0; 16]]));
        assert_eq!(activity.panes.len(), 1);
        activity.observe(MAX_LIVE_DASHBOARD_PANES, [9; 16], "codex", 2);
        let output = AgentOutputObservations::default();
        output.replace_tracked(&activity);
        assert_eq!(output.tracked.lock().unwrap().len(), 2);
        activity.remove(0);
        assert_eq!(activity.panes.len(), 1);
    }

    #[test]
    fn hints_respect_disable_clock_origin_and_change_only_publication() {
        let config = AgentDetectionConfig::default();
        let mut activity = LiveAgentActivity::default();
        activity.observe(1, [1; 16], "codex", 10);
        assert!(activity.hint(1, [1; 16], 9, &config).is_none());
        assert!(activity.publish(10, &config));
        assert!(!activity.publish(11, &config));
        assert!(activity.publish(60_010, &config));
        assert!(!activity.publish(60_011, &config));
        let disabled = AgentDetectionConfig {
            enabled: false,
            ..config
        };
        assert!(activity.hint(1, [1; 16], 60_012, &disabled).is_none());
        assert!(activity.publish(60_012, &disabled));
        assert!(!activity.publish(60_013, &disabled));
        activity.clear();
        assert!(!activity.publish(60_014, &disabled));
    }

    #[test]
    fn attention_filter_uses_observed_state_and_preserves_exact_selection() {
        let config = AgentDetectionConfig::default();
        let mut activity = LiveAgentActivity::default();
        activity.observe(2, [2; 16], "codex", 1);
        input(&mut activity, 2, 2, 2);
        let mut quiet = live_pane(2, 2, "codex");
        quiet.activity = activity.hint(2, [2; 16], 30_002, &config);
        let spoofed = live_pane(1, 1, "codex? · no response observed");
        let mut panel = LivePaneDashboard::default();
        panel.set_attention_only(true);
        panel.replace_panes(vec![spoofed.clone(), quiet.clone()], false);
        assert!(panel.attention_only());
        assert_eq!(panel.matching_indices(), vec![1]);
        assert_eq!(panel.selected_registration(), Some([2; 16]));
        assert!(
            panel.panes()[1]
                .label()
                .contains("codex? · no response observed")
        );
        quiet.activity = None;
        panel.replace_panes(vec![spoofed, quiet], false);
        assert!(panel.matching_indices().is_empty());
        assert_eq!(panel.selected_registration(), None);
        panel.set_attention_only(false);
        assert_eq!(panel.matching_indices(), vec![0, 1]);
    }

    #[test]
    fn dashboard_toggle() {
        let mut panel = DashboardPanel::default();
        assert!(!panel.visible);
        panel.toggle();
        assert!(panel.visible);
        panel.toggle();
        assert!(!panel.visible);
    }

    #[test]
    fn section_cycling() {
        let mut panel = DashboardPanel::default();
        assert_eq!(panel.active_section, DashboardSection::PaneList);
        panel.next_section();
        assert_eq!(panel.active_section, DashboardSection::Health);
        panel.next_section();
        assert_eq!(panel.active_section, DashboardSection::Events);
        panel.next_section();
        assert_eq!(panel.active_section, DashboardSection::Search);
        panel.next_section();
        assert_eq!(panel.active_section, DashboardSection::PaneList);
    }

    #[test]
    fn pane_selection_wraps() {
        let mut panel = DashboardPanel::default();
        panel.pane_entries = vec![
            PaneListEntry {
                pane_id: 1,
                title: "pane1".into(),
                agent_state: AgentPaneState::Active,
                agent_name: Some("Claude".into()),
                backpressure_tier: "Green".into(),
                is_focused: true,
            },
            PaneListEntry {
                pane_id: 2,
                title: "pane2".into(),
                agent_state: AgentPaneState::Idle,
                agent_name: None,
                backpressure_tier: "Green".into(),
                is_focused: false,
            },
        ];
        assert_eq!(panel.selected_pane_idx, 0);
        panel.select_next_pane();
        assert_eq!(panel.selected_pane_idx, 1);
        panel.select_next_pane();
        assert_eq!(panel.selected_pane_idx, 0); // wraps
        panel.select_prev_pane();
        assert_eq!(panel.selected_pane_idx, 1); // wraps backward
    }

    #[test]
    fn stats_from_states() {
        let mut states = HashMap::new();
        states.insert(1, AgentPaneState::Active);
        states.insert(2, AgentPaneState::Thinking);
        states.insert(3, AgentPaneState::Stuck);
        states.insert(4, AgentPaneState::Idle);
        states.insert(5, AgentPaneState::Human);
        let stats = DashboardStats::from_states(&states, 5);
        assert_eq!(stats.total_panes, 5);
        assert_eq!(stats.agent_panes, 4);
        assert_eq!(stats.active_count, 1);
        assert_eq!(stats.thinking_count, 1);
        assert_eq!(stats.stuck_count, 1);
        assert_eq!(stats.idle_count, 1);
        assert_eq!(stats.human_count, 1);
    }

    #[test]
    fn event_ring_buffer() {
        let mut panel = DashboardPanel::default();
        panel.max_events = 3;
        for i in 0..5 {
            panel.push_event(DashboardEvent {
                timestamp_ms: i * 1000,
                pane_id: Some(i as PaneId),
                severity: EventSeverity::Info,
                message: format!("event {i}"),
            });
        }
        assert_eq!(panel.events.len(), 3);
        assert_eq!(panel.events[0].message, "event 2");
        assert_eq!(panel.events[2].message, "event 4");
    }
}
