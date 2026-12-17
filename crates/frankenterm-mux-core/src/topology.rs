//! Deterministic topology tree (`Window -> Tab -> SplitNode -> Pane`) with
//! monotonic topology revisions, non-reusable pane registration identities,
//! and per-client focus bindings.

use crate::types::{
    ClientId, Dimensions, DurablePaneId, GuardianOwnershipState, MuxCoreError, MuxCoreLimits,
    PaneId, PaneLifecycle, PaneRegistrationId, SessionIncarnationId, SplitAxis, TabId,
    TopologyRevision, WindowId, derive_deterministic_id16,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Binary split tree representing pane layout inside a tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "node", rename_all = "snake_case")]
pub enum SplitNode {
    Leaf {
        pane_id: PaneId,
    },
    Split {
        axis: SplitAxis,
        ratio_bps: u16,
        first: Box<Self>,
        second: Box<Self>,
    },
}

impl SplitNode {
    /// Replace `Leaf { pane_id: target }` with a split containing `target` and `new_pane`.
    pub fn split_leaf(
        &mut self,
        target: PaneId,
        new_pane: PaneId,
        axis: SplitAxis,
        ratio_bps: u16,
    ) -> bool {
        match self {
            Self::Leaf { pane_id } if *pane_id == target => {
                *self = Self::Split {
                    axis,
                    ratio_bps,
                    first: Box::new(Self::Leaf { pane_id: target }),
                    second: Box::new(Self::Leaf { pane_id: new_pane }),
                };
                true
            }
            Self::Leaf { .. } => false,
            Self::Split { first, second, .. } => {
                first.split_leaf(target, new_pane, axis, ratio_bps)
                    || second.split_leaf(target, new_pane, axis, ratio_bps)
            }
        }
    }

    /// Remove `target` from the split tree, promoting its sibling when present.
    /// Returns `(removed, remaining_tree)`.
    #[must_use]
    pub fn remove_leaf(self, target: PaneId) -> (bool, Option<Self>) {
        match self {
            Self::Leaf { pane_id } if pane_id == target => (true, None),
            Self::Leaf { pane_id } => (false, Some(Self::Leaf { pane_id })),
            Self::Split {
                axis,
                ratio_bps,
                first,
                second,
            } => {
                let (removed_first, next_first) = first.remove_leaf(target);
                if removed_first {
                    return match next_first {
                        Some(f) => (
                            true,
                            Some(Self::Split {
                                axis,
                                ratio_bps,
                                first: Box::new(f),
                                second,
                            }),
                        ),
                        None => (true, Some(*second)),
                    };
                }
                let Some(f) = next_first else {
                    return (false, Some(*second));
                };
                let (removed_second, next_second) = second.remove_leaf(target);
                if removed_second {
                    return match next_second {
                        Some(s) => (
                            true,
                            Some(Self::Split {
                                axis,
                                ratio_bps,
                                first: Box::new(f),
                                second: Box::new(s),
                            }),
                        ),
                        None => (true, Some(f)),
                    };
                }
                match next_second {
                    Some(s) => (
                        false,
                        Some(Self::Split {
                            axis,
                            ratio_bps,
                            first: Box::new(f),
                            second: Box::new(s),
                        }),
                    ),
                    None => (false, Some(f)),
                }
            }
        }
    }

    /// Deterministic ordered list of leaf pane IDs in this split tree.
    pub fn collect_panes(&self, out: &mut Vec<PaneId>) {
        match self {
            Self::Leaf { pane_id } => out.push(*pane_id),
            Self::Split { first, second, .. } => {
                first.collect_panes(out);
                second.collect_panes(out);
            }
        }
    }
}

/// Stable pane metadata maintained by the portable multiplexer topology.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneRecord {
    pub pane_id: PaneId,
    pub window_id: WindowId,
    pub tab_id: TabId,
    pub durable_pane_id: DurablePaneId,
    pub registration_id: PaneRegistrationId,
    pub dimensions: Dimensions,
    pub lifecycle: PaneLifecycle,
    pub guardian: GuardianOwnershipState,
    pub render_state_sequence: u64,
    pub output_watermark_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabState {
    pub tab_id: TabId,
    pub window_id: WindowId,
    pub title: String,
    pub layout: SplitNode,
    pub active_pane_id: PaneId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowState {
    pub window_id: WindowId,
    pub workspace: String,
    pub tab_ids: Vec<TabId>,
    pub active_tab_id: Option<TabId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientFocusBinding {
    pub client_id: ClientId,
    pub active_workspace: String,
    pub focused_window_id: Option<WindowId>,
    pub focused_tab_id: Option<TabId>,
    pub focused_pane_id: Option<PaneId>,
    pub focused_pane_registration: Option<PaneRegistrationId>,
}

/// Serializable coherent snapshot of the entire multiplexer topology.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologySnapshot {
    pub session_incarnation: SessionIncarnationId,
    pub topology_revision: TopologyRevision,
    pub next_window_id: WindowId,
    pub next_tab_id: TabId,
    pub next_pane_id: PaneId,
    pub registration_counter: u64,
    pub windows: BTreeMap<WindowId, WindowState>,
    pub tabs: BTreeMap<TabId, TabState>,
    pub panes: BTreeMap<PaneId, PaneRecord>,
    pub client_focus: BTreeMap<ClientId, ClientFocusBinding>,
}

impl TopologySnapshot {
    /// Deterministic SHA-256 hex digest over canonical JSON encoding.
    pub fn canonical_digest_hex(&self) -> Result<String, MuxCoreError> {
        let bytes = serde_json::to_vec(self).map_err(|err| MuxCoreError::PersistenceFailure {
            detail: format!("serialize topology snapshot: {err}"),
        })?;
        Ok(hex::encode(Sha256::digest(&bytes)))
    }
}

/// Authoritative in-memory topology state machine.
#[derive(Debug, Clone)]
pub struct TopologyTree {
    pub(crate) session_incarnation: SessionIncarnationId,
    pub(crate) topology_revision: TopologyRevision,
    pub(crate) next_window_id: WindowId,
    pub(crate) next_tab_id: TabId,
    pub(crate) next_pane_id: PaneId,
    pub(crate) registration_counter: u64,
    pub(crate) windows: BTreeMap<WindowId, WindowState>,
    pub(crate) tabs: BTreeMap<TabId, TabState>,
    pub(crate) panes: BTreeMap<PaneId, PaneRecord>,
    pub(crate) client_focus: BTreeMap<ClientId, ClientFocusBinding>,
}

impl TopologyTree {
    #[must_use]
    pub const fn new(session_incarnation: SessionIncarnationId) -> Self {
        Self {
            session_incarnation,
            topology_revision: 1,
            next_window_id: 1,
            next_tab_id: 1,
            next_pane_id: 1,
            registration_counter: 0,
            windows: BTreeMap::new(),
            tabs: BTreeMap::new(),
            panes: BTreeMap::new(),
            client_focus: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn from_snapshot(
        snapshot: TopologySnapshot,
        new_session_incarnation: SessionIncarnationId,
    ) -> Self {
        Self {
            session_incarnation: new_session_incarnation,
            topology_revision: snapshot.topology_revision.saturating_add(1),
            next_window_id: snapshot.next_window_id,
            next_tab_id: snapshot.next_tab_id,
            next_pane_id: snapshot.next_pane_id,
            registration_counter: snapshot.registration_counter,
            windows: snapshot.windows,
            tabs: snapshot.tabs,
            panes: snapshot.panes,
            client_focus: snapshot.client_focus,
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> TopologySnapshot {
        TopologySnapshot {
            session_incarnation: self.session_incarnation,
            topology_revision: self.topology_revision,
            next_window_id: self.next_window_id,
            next_tab_id: self.next_tab_id,
            next_pane_id: self.next_pane_id,
            registration_counter: self.registration_counter,
            windows: self.windows.clone(),
            tabs: self.tabs.clone(),
            panes: self.panes.clone(),
            client_focus: self.client_focus.clone(),
        }
    }

    #[must_use]
    pub const fn revision(&self) -> TopologyRevision {
        self.topology_revision
    }

    #[must_use]
    pub fn pane(&self, pane_id: PaneId) -> Option<&PaneRecord> {
        self.panes.get(&pane_id)
    }

    #[must_use]
    pub fn pane_mut(&mut self, pane_id: PaneId) -> Option<&mut PaneRecord> {
        self.panes.get_mut(&pane_id)
    }

    #[must_use]
    pub fn window(&self, window_id: WindowId) -> Option<&WindowState> {
        self.windows.get(&window_id)
    }

    #[must_use]
    pub fn tab(&self, tab_id: TabId) -> Option<&TabState> {
        self.tabs.get(&tab_id)
    }

    pub(crate) fn allocate_pane_identities(
        &mut self,
    ) -> (PaneId, DurablePaneId, PaneRegistrationId) {
        let pane_id = self.next_pane_id;
        self.next_pane_id = self.next_pane_id.saturating_add(1);
        self.registration_counter = self.registration_counter.saturating_add(1);
        let durable = DurablePaneId::from_bytes(derive_deterministic_id16(
            b"ft.mux-core.durable-pane.v1\0",
            self.session_incarnation.as_bytes(),
            self.registration_counter,
        ));
        let registration = PaneRegistrationId::from_bytes(derive_deterministic_id16(
            b"ft.mux-core.pane-reg.v1\0",
            self.session_incarnation.as_bytes(),
            self.registration_counter,
        ));
        (pane_id, durable, registration)
    }

    pub(crate) fn bump_revision(&mut self) -> TopologyRevision {
        self.topology_revision = self.topology_revision.saturating_add(1);
        self.topology_revision
    }

    pub(crate) fn create_window_with_initial_pane(
        &mut self,
        workspace: String,
        title: String,
        dimensions: Dimensions,
        guardian: GuardianOwnershipState,
        limits: MuxCoreLimits,
    ) -> Result<(WindowId, TabId, PaneRecord), MuxCoreError> {
        dimensions.validate()?;
        if self.windows.len() >= limits.max_windows {
            return Err(MuxCoreError::LimitExceeded {
                limit: "max_windows",
            });
        }
        if self.panes.len() >= limits.max_panes {
            return Err(MuxCoreError::LimitExceeded { limit: "max_panes" });
        }

        let window_id = self.next_window_id;
        self.next_window_id = self.next_window_id.saturating_add(1);
        let tab_id = self.next_tab_id;
        self.next_tab_id = self.next_tab_id.saturating_add(1);
        let (pane_id, durable_pane_id, registration_id) = self.allocate_pane_identities();

        let pane = PaneRecord {
            pane_id,
            window_id,
            tab_id,
            durable_pane_id,
            registration_id,
            dimensions,
            lifecycle: PaneLifecycle::Live,
            guardian,
            render_state_sequence: 1,
            output_watermark_bytes: 0,
        };
        let tab = TabState {
            tab_id,
            window_id,
            title,
            layout: SplitNode::Leaf { pane_id },
            active_pane_id: pane_id,
        };
        let window = WindowState {
            window_id,
            workspace,
            tab_ids: vec![tab_id],
            active_tab_id: Some(tab_id),
        };
        self.windows.insert(window_id, window);
        self.tabs.insert(tab_id, tab);
        self.panes.insert(pane_id, pane.clone());
        self.bump_revision();
        Ok((window_id, tab_id, pane))
    }

    pub(crate) fn split_pane(
        &mut self,
        target_pane_id: PaneId,
        axis: SplitAxis,
        ratio_bps: u16,
        new_dimensions: Dimensions,
        guardian: GuardianOwnershipState,
        limits: MuxCoreLimits,
    ) -> Result<PaneRecord, MuxCoreError> {
        new_dimensions.validate()?;
        if !(1_000..=9_000).contains(&ratio_bps) {
            return Err(MuxCoreError::InvalidSplitRatio { ratio_bps });
        }
        if self.panes.len() >= limits.max_panes {
            return Err(MuxCoreError::LimitExceeded { limit: "max_panes" });
        }
        let target = self
            .panes
            .get(&target_pane_id)
            .ok_or(MuxCoreError::PaneNotFound {
                pane_id: target_pane_id,
            })?
            .clone();
        let (new_pane_id, durable_pane_id, registration_id) = self.allocate_pane_identities();
        let tab = self
            .tabs
            .get_mut(&target.tab_id)
            .ok_or(MuxCoreError::TabNotFound {
                tab_id: target.tab_id,
            })?;
        if !tab
            .layout
            .split_leaf(target_pane_id, new_pane_id, axis, ratio_bps)
        {
            return Err(MuxCoreError::PaneNotFound {
                pane_id: target_pane_id,
            });
        }
        tab.active_pane_id = new_pane_id;
        let pane = PaneRecord {
            pane_id: new_pane_id,
            window_id: target.window_id,
            tab_id: target.tab_id,
            durable_pane_id,
            registration_id,
            dimensions: new_dimensions,
            lifecycle: PaneLifecycle::Live,
            guardian,
            render_state_sequence: 1,
            output_watermark_bytes: 0,
        };
        self.panes.insert(new_pane_id, pane.clone());
        self.bump_revision();
        Ok(pane)
    }

    pub(crate) fn resize_pane(
        &mut self,
        pane_id: PaneId,
        dimensions: Dimensions,
    ) -> Result<PaneRecord, MuxCoreError> {
        dimensions.validate()?;
        let pane = self
            .panes
            .get_mut(&pane_id)
            .ok_or(MuxCoreError::PaneNotFound { pane_id })?;
        pane.dimensions = dimensions;
        pane.render_state_sequence = pane.render_state_sequence.saturating_add(1);
        let updated = pane.clone();
        self.bump_revision();
        Ok(updated)
    }

    pub(crate) fn close_pane(&mut self, pane_id: PaneId) -> Result<PaneRecord, MuxCoreError> {
        let mut closed = self
            .panes
            .remove(&pane_id)
            .ok_or(MuxCoreError::PaneNotFound { pane_id })?;
        closed.lifecycle = PaneLifecycle::Ended;

        if let Some(tab) = self.tabs.get_mut(&closed.tab_id) {
            let layout = std::mem::replace(&mut tab.layout, SplitNode::Leaf { pane_id: 0 });
            let (_removed, remaining) = layout.remove_leaf(pane_id);
            if let Some(next_layout) = remaining {
                let mut leaves = Vec::new();
                next_layout.collect_panes(&mut leaves);
                tab.layout = next_layout;
                if tab.active_pane_id == pane_id
                    && let Some(&first) = leaves.first()
                {
                    tab.active_pane_id = first;
                }
            } else {
                let tab_id = closed.tab_id;
                let window_id = closed.window_id;
                self.tabs.remove(&tab_id);
                if let Some(window) = self.windows.get_mut(&window_id) {
                    window.tab_ids.retain(|id| *id != tab_id);
                    if window.active_tab_id == Some(tab_id) {
                        window.active_tab_id = window.tab_ids.first().copied();
                    }
                    if window.tab_ids.is_empty() {
                        self.windows.remove(&window_id);
                    }
                }
            }
        }

        // Fence any client focus pointing at the closed pane.
        for focus in self.client_focus.values_mut() {
            if focus.focused_pane_id == Some(pane_id) {
                focus.focused_pane_id = None;
                focus.focused_pane_registration = None;
            }
        }

        self.bump_revision();
        Ok(closed)
    }
}
