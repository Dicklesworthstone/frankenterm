//! Core portable multiplexer state machine (`PortableMuxCore`) parameterized
//! strictly over injected [`ClockPort`], [`PtyPort`], [`PersistencePort`],
//! [`AuthorizationPort`], and [`RendererPort`].

use crate::ports::{
    AuthDecision, AuthTarget, AuthorizationPort, ClockPort, DurableInputKey, DurableInputRecord,
    GuardianAdoptionCandidate, MuxAction, PersistedRecoveryCheckpoint, PersistencePort, PtyPort,
    PtyWriteOutcome, RenderDeliveryUpdate, RenderNackReason, RenderSettlement,
    RenderSettlementOutcome, RenderUpdateKind, RendererEnqueueOutcome, RendererPort,
};
use crate::topology::{ClientFocusBinding, PaneRecord, TopologySnapshot, TopologyTree};
use crate::types::{
    ClientId, DeliveryStage, Dimensions, GuardianIncarnationId, GuardianOwnershipState,
    InputSerial, LeaseFence, MuxCoreError, MuxCoreLimits, PaneId, PaneLifecycle,
    PaneRegistrationId, RedactedInputSummary, SessionIncarnationId, SplitAxis,
    StaleRegistrationReason, StreamSequence, TabId, TopologyRevision, WindowId,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Explicit request for a fenced, idempotent pane input write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputWriteRequest<'a> {
    pub client_id: ClientId,
    pub pane_id: PaneId,
    pub pane_registration: PaneRegistrationId,
    pub expected_topology_revision: TopologyRevision,
    pub input_serial: InputSerial,
    pub payload: &'a [u8],
}

/// Typed receipt returned by [`PortableMuxCore::send_input`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputWriteReceipt {
    pub session_incarnation: SessionIncarnationId,
    pub topology_revision: TopologyRevision,
    pub pane_id: PaneId,
    pub input_serial: InputSerial,
    pub payload: RedactedInputSummary,
    pub stage: DeliveryStage,
    pub disposition: InputWriteDisposition,
    pub journal_sequence: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputWriteDisposition {
    DurableFull { applied_bytes: usize },
    DurablePrefix { applied_bytes: usize },
    DuplicateApplied { applied_bytes: usize },
    KnownNotApplied,
    Unresolved { replay_permitted: bool },
}

/// Per-pane recovery disposition produced by [`PortableMuxCore::recover_from_persistence`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "disposition", rename_all = "snake_case")]
pub enum RecoveredPaneDisposition {
    AdoptedLive {
        pane_id: PaneId,
        guardian_generation: u64,
        lease_fence: LeaseFence,
        output_watermark_bytes: u64,
    },
    RestoredModelOnlyInert {
        pane_id: PaneId,
    },
    RefusedStaleRegistration {
        pane_id: PaneId,
        reason: StaleRegistrationReason,
    },
}

/// Summary returned by [`PortableMuxCore::recover_from_persistence`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub prior_session_incarnation: SessionIncarnationId,
    pub new_session_incarnation: SessionIncarnationId,
    pub topology_revision: TopologyRevision,
    pub pane_dispositions: Vec<RecoveredPaneDisposition>,
    pub refused_orphan_candidates: Vec<(PaneId, StaleRegistrationReason)>,
    pub preserved_focus_clients: Vec<ClientId>,
    pub fenced_focus_clients: Vec<(ClientId, StaleRegistrationReason)>,
    pub preserved_durable_inputs: usize,
    pub preserved_unresolved_inputs: usize,
}

/// Redacted, deterministic transcript event emitted on every state transition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptEntry {
    pub ordinal: u64,
    pub timestamp_ms: u64,
    pub session_incarnation: SessionIncarnationId,
    pub topology_revision: TopologyRevision,
    pub stage: Option<DeliveryStage>,
    pub event: TranscriptEvent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TranscriptEvent {
    WindowCreated {
        window_id: WindowId,
        tab_id: TabId,
        pane_id: PaneId,
        dimensions: Dimensions,
    },
    PaneSplit {
        parent_pane_id: PaneId,
        new_pane_id: PaneId,
        axis: SplitAxis,
        ratio_bps: u16,
        dimensions: Dimensions,
    },
    PaneResized {
        pane_id: PaneId,
        dimensions: Dimensions,
    },
    PaneClosed {
        pane_id: PaneId,
    },
    ClientAttached {
        client_id: ClientId,
        connection_generation: u64,
    },
    ClientDetached {
        client_id: ClientId,
        connection_generation: u64,
    },
    ClientFocusUpdated {
        client_id: ClientId,
        pane_id: Option<PaneId>,
    },
    InputSettled {
        client_id: ClientId,
        pane_id: PaneId,
        input_serial: InputSerial,
        payload: RedactedInputSummary,
        disposition: InputWriteDisposition,
    },
    InputRejected {
        client_id: ClientId,
        pane_id: PaneId,
        input_serial: InputSerial,
        reason: String,
    },
    RenderQueued {
        client_id: ClientId,
        pane_id: PaneId,
        connection_generation: u64,
        sequence: StreamSequence,
        attempt: u16,
        kind: RenderUpdateKind,
        queue_depth: usize,
    },
    RenderBackpressureResync {
        client_id: ClientId,
        pane_id: PaneId,
        queue_depth: usize,
        capacity: usize,
    },
    RenderApplied {
        client_id: ClientId,
        pane_id: PaneId,
        connection_generation: u64,
        sequence: StreamSequence,
        attempt: u16,
    },
    RenderNacked {
        client_id: ClientId,
        pane_id: PaneId,
        connection_generation: u64,
        sequence: StreamSequence,
        attempt: u16,
        reason: RenderNackReason,
    },
    GuardianCrashed {
        guardian_incarnation: GuardianIncarnationId,
        affected_panes: Vec<PaneId>,
    },
    RecoveryCompleted {
        adopted_live: usize,
        non_live: usize,
        preserved_unresolved_inputs: usize,
    },
}

#[derive(Debug, Clone)]
struct InFlightRender {
    pane_id: PaneId,
    pane_registration: PaneRegistrationId,
    render_generation: u64,
    sequence: StreamSequence,
    base_sequence: Option<StreamSequence>,
    attempt: u16,
    kind: RenderUpdateKind,
    enqueued_at_ms: u64,
    redirtied_in_flight: bool,
}

#[derive(Debug, Clone)]
struct ClientStreamState {
    connection_generation: u64,
    subscriptions: BTreeSet<PaneId>,
    dirty_queue: VecDeque<PaneId>,
    dirty_set: BTreeSet<PaneId>,
    needs_authoritative_snapshot: BTreeSet<PaneId>,
    in_flight: Option<InFlightRender>,
    pending_retry: Option<InFlightRender>,
    last_applied_sequence: BTreeMap<PaneId, StreamSequence>,
    last_stage_by_pane: BTreeMap<PaneId, DeliveryStage>,
    backpressure_resyncs: u64,
    stale_settlements_rejected: u64,
}

impl ClientStreamState {
    fn new(connection_generation: u64) -> Self {
        Self {
            connection_generation,
            subscriptions: BTreeSet::new(),
            dirty_queue: VecDeque::new(),
            dirty_set: BTreeSet::new(),
            needs_authoritative_snapshot: BTreeSet::new(),
            in_flight: None,
            pending_retry: None,
            last_applied_sequence: BTreeMap::new(),
            last_stage_by_pane: BTreeMap::new(),
            backpressure_resyncs: 0,
            stale_settlements_rejected: 0,
        }
    }

    fn mark_dirty(&mut self, pane_id: PaneId, max_queue_depth: usize) -> bool {
        if !self.subscriptions.contains(&pane_id) {
            return false;
        }
        if let Some(in_flight) = self.in_flight.as_mut()
            && in_flight.pane_id == pane_id
        {
            in_flight.redirtied_in_flight = true;
            return true;
        }
        if self.dirty_set.contains(&pane_id) {
            return true;
        }
        if self.dirty_queue.len() >= max_queue_depth {
            // Bounded overflow coalesces into authoritative snapshot recovery
            // rather than growing the queue unboundedly.
            self.dirty_queue.clear();
            self.dirty_set.clear();
            for &sub in &self.subscriptions {
                self.needs_authoritative_snapshot.insert(sub);
            }
            if let Some(&first) = self.subscriptions.iter().next() {
                self.dirty_queue.push_back(first);
                self.dirty_set.insert(first);
            }
            self.backpressure_resyncs = self.backpressure_resyncs.saturating_add(1);
            return true;
        }
        self.dirty_set.insert(pane_id);
        self.dirty_queue.push_back(pane_id);
        true
    }
}

/// Snapshot of a client's delivery accounting counters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientDeliveryMetrics {
    pub connection_generation: u64,
    pub dirty_queue_len: usize,
    pub in_flight_count: usize,
    pub backpressure_resyncs: u64,
    pub stale_settlements_rejected: u64,
    pub last_stage_by_pane: BTreeMap<PaneId, DeliveryStage>,
    pub last_applied_sequence: BTreeMap<PaneId, StreamSequence>,
}

/// Portable FrankenTerm multiplexer core with zero host runtime and zero VT parser.
pub struct PortableMuxCore<C, P, S, A, R> {
    clock: C,
    pty: P,
    persistence: S,
    auth: A,
    renderer: R,
    limits: MuxCoreLimits,
    topology: TopologyTree,
    clients: BTreeMap<ClientId, ClientStreamState>,
    input_ledger: BTreeMap<DurableInputKey, DurableInputRecord>,
    transcript: VecDeque<TranscriptEntry>,
    transcript_ordinal: u64,
    next_connection_generation: u64,
}

impl<C, P, S, A, R> PortableMuxCore<C, P, S, A, R>
where
    C: ClockPort,
    P: PtyPort,
    S: PersistencePort,
    A: AuthorizationPort,
    R: RendererPort,
{
    #[must_use]
    pub fn new(
        session_incarnation: SessionIncarnationId,
        limits: MuxCoreLimits,
        clock: C,
        pty: P,
        persistence: S,
        auth: A,
        renderer: R,
    ) -> Self {
        Self {
            clock,
            pty,
            persistence,
            auth,
            renderer,
            limits,
            topology: TopologyTree::new(session_incarnation),
            clients: BTreeMap::new(),
            input_ledger: BTreeMap::new(),
            transcript: VecDeque::new(),
            transcript_ordinal: 0,
            next_connection_generation: 1,
        }
    }

    #[must_use]
    pub const fn session_incarnation(&self) -> SessionIncarnationId {
        self.topology.session_incarnation
    }

    #[must_use]
    pub const fn topology_revision(&self) -> TopologyRevision {
        self.topology.revision()
    }

    #[must_use]
    pub fn topology_snapshot(&self) -> TopologySnapshot {
        self.topology.snapshot()
    }

    #[must_use]
    pub fn pane(&self, pane_id: PaneId) -> Option<&PaneRecord> {
        self.topology.pane(pane_id)
    }

    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }

    pub fn clock_mut(&mut self) -> &mut C {
        &mut self.clock
    }

    #[must_use]
    pub const fn pty(&self) -> &P {
        &self.pty
    }

    pub fn pty_mut(&mut self) -> &mut P {
        &mut self.pty
    }

    #[must_use]
    pub const fn persistence(&self) -> &S {
        &self.persistence
    }

    pub fn persistence_mut(&mut self) -> &mut S {
        &mut self.persistence
    }

    #[must_use]
    pub const fn auth(&self) -> &A {
        &self.auth
    }

    pub fn auth_mut(&mut self) -> &mut A {
        &mut self.auth
    }

    #[must_use]
    pub const fn renderer(&self) -> &R {
        &self.renderer
    }

    pub fn renderer_mut(&mut self) -> &mut R {
        &mut self.renderer
    }

    #[must_use]
    pub fn transcript(&self) -> Vec<TranscriptEntry> {
        self.transcript.iter().cloned().collect()
    }

    /// Deterministic SHA-256 hex digest over the redacted transcript.
    pub fn transcript_digest_hex(&self) -> Result<String, MuxCoreError> {
        let entries = self.transcript();
        let bytes =
            serde_json::to_vec(&entries).map_err(|err| MuxCoreError::PersistenceFailure {
                detail: format!("serialize transcript: {err}"),
            })?;
        Ok(hex::encode(Sha256::digest(&bytes)))
    }

    #[must_use]
    pub fn client_metrics(&self, client_id: &ClientId) -> Option<ClientDeliveryMetrics> {
        let state = self.clients.get(client_id)?;
        Some(ClientDeliveryMetrics {
            connection_generation: state.connection_generation,
            dirty_queue_len: state.dirty_queue.len(),
            in_flight_count: usize::from(state.in_flight.is_some()),
            backpressure_resyncs: state.backpressure_resyncs,
            stale_settlements_rejected: state.stale_settlements_rejected,
            last_stage_by_pane: state.last_stage_by_pane.clone(),
            last_applied_sequence: state.last_applied_sequence.clone(),
        })
    }

    fn record_transcript(&mut self, stage: Option<DeliveryStage>, event: TranscriptEvent) {
        self.transcript_ordinal = self.transcript_ordinal.saturating_add(1);
        if self.transcript.len() >= self.limits.max_transcript_entries {
            self.transcript.pop_front();
        }
        self.transcript.push_back(TranscriptEntry {
            ordinal: self.transcript_ordinal,
            timestamp_ms: self.clock.now_millis(),
            session_incarnation: self.topology.session_incarnation,
            topology_revision: self.topology.revision(),
            stage,
            event,
        });
    }

    fn persist_topology_checkpoint(&mut self) -> Result<(), MuxCoreError> {
        let snapshot = self.topology.snapshot();
        let topology_digest_hex = snapshot.canonical_digest_hex()?;
        let topology_json =
            serde_json::to_string(&snapshot).map_err(|err| MuxCoreError::PersistenceFailure {
                detail: format!("encode checkpoint json: {err}"),
            })?;
        self.persistence
            .save_checkpoint(PersistedRecoveryCheckpoint {
                session_incarnation: self.topology.session_incarnation,
                topology_revision: self.topology.revision(),
                saved_at_ms: self.clock.now_millis(),
                topology_json,
                topology_digest_hex,
            })
            .map_err(|err| MuxCoreError::PersistenceFailure {
                detail: err.to_string(),
            })
    }

    fn check_auth(
        &self,
        client_id: &ClientId,
        action: MuxAction,
        target: &AuthTarget,
    ) -> Result<(), MuxCoreError> {
        match self.auth.authorize(client_id, action, target) {
            AuthDecision::Allow => Ok(()),
            AuthDecision::Deny { code } => Err(MuxCoreError::AuthorizationDenied { code }),
        }
    }

    fn require_topology_revision(&self, expected: TopologyRevision) -> Result<(), MuxCoreError> {
        let actual = self.topology.revision();
        if actual != expected {
            return Err(MuxCoreError::StaleTopologyRevision { expected, actual });
        }
        Ok(())
    }

    // ------------------------------------------------------------------------
    // Client lifecycle & subscriptions
    // ------------------------------------------------------------------------

    pub fn attach_client(&mut self, client_id: ClientId) -> Result<u64, MuxCoreError> {
        if self.clients.contains_key(&client_id) {
            return Err(MuxCoreError::ClientAlreadyAttached {
                client_id: client_id.0,
            });
        }
        if self.clients.len() >= self.limits.max_clients {
            return Err(MuxCoreError::LimitExceeded {
                limit: "max_clients",
            });
        }
        let conn_gen = self.next_connection_generation;
        self.next_connection_generation = self.next_connection_generation.saturating_add(1);
        self.clients
            .insert(client_id.clone(), ClientStreamState::new(conn_gen));
        self.topology
            .client_focus
            .entry(client_id.clone())
            .or_insert_with(|| ClientFocusBinding {
                client_id: client_id.clone(),
                active_workspace: "default".to_owned(),
                focused_window_id: None,
                focused_tab_id: None,
                focused_pane_id: None,
                focused_pane_registration: None,
            });
        self.record_transcript(
            None,
            TranscriptEvent::ClientAttached {
                client_id,
                connection_generation: conn_gen,
            },
        );
        Ok(conn_gen)
    }

    pub fn detach_client(&mut self, client_id: &ClientId) -> Result<u64, MuxCoreError> {
        let removed =
            self.clients
                .remove(client_id)
                .ok_or_else(|| MuxCoreError::ClientNotAttached {
                    client_id: client_id.0.clone(),
                })?;
        self.record_transcript(
            None,
            TranscriptEvent::ClientDetached {
                client_id: client_id.clone(),
                connection_generation: removed.connection_generation,
            },
        );
        Ok(removed.connection_generation)
    }

    /// Reconnect an existing or detached client on a fresh monotonic connection
    /// generation, requiring authoritative snapshots for all resubscribed panes.
    pub fn reconnect_client(
        &mut self,
        client_id: ClientId,
        subscribe_panes: &[PaneId],
    ) -> Result<u64, MuxCoreError> {
        if self.clients.contains_key(&client_id) {
            let _ = self.detach_client(&client_id)?;
        }
        let conn_gen = self.attach_client(client_id.clone())?;
        for &pane_id in subscribe_panes {
            self.subscribe_pane(&client_id, pane_id)?;
        }
        Ok(conn_gen)
    }

    pub fn subscribe_pane(
        &mut self,
        client_id: &ClientId,
        pane_id: PaneId,
    ) -> Result<(), MuxCoreError> {
        let pane = self
            .topology
            .pane(pane_id)
            .ok_or(MuxCoreError::PaneNotFound { pane_id })?
            .clone();
        self.check_auth(
            client_id,
            MuxAction::View,
            &AuthTarget {
                window_id: Some(pane.window_id),
                pane_id: Some(pane_id),
                durable_pane_id: Some(pane.durable_pane_id),
            },
        )?;
        let max_subs = self.limits.max_subscriptions_per_client;
        let max_q = self.limits.max_render_queue_depth_per_client;
        let state =
            self.clients
                .get_mut(client_id)
                .ok_or_else(|| MuxCoreError::ClientNotAttached {
                    client_id: client_id.0.clone(),
                })?;
        if !state.subscriptions.contains(&pane_id) && state.subscriptions.len() >= max_subs {
            return Err(MuxCoreError::LimitExceeded {
                limit: "max_subscriptions_per_client",
            });
        }
        state.subscriptions.insert(pane_id);
        state.needs_authoritative_snapshot.insert(pane_id);
        state.mark_dirty(pane_id, max_q);
        Ok(())
    }

    pub fn unsubscribe_pane(
        &mut self,
        client_id: &ClientId,
        pane_id: PaneId,
    ) -> Result<(), MuxCoreError> {
        let state =
            self.clients
                .get_mut(client_id)
                .ok_or_else(|| MuxCoreError::ClientNotAttached {
                    client_id: client_id.0.clone(),
                })?;
        state.subscriptions.remove(&pane_id);
        state.dirty_set.remove(&pane_id);
        state.dirty_queue.retain(|id| *id != pane_id);
        state.needs_authoritative_snapshot.remove(&pane_id);
        Ok(())
    }

    pub fn set_client_focus(
        &mut self,
        client_id: &ClientId,
        workspace: impl Into<String>,
        pane_id: PaneId,
        expected_registration: PaneRegistrationId,
    ) -> Result<(), MuxCoreError> {
        let pane = self
            .topology
            .pane(pane_id)
            .ok_or(MuxCoreError::PaneNotFound { pane_id })?
            .clone();
        if pane.registration_id != expected_registration {
            return Err(MuxCoreError::StalePaneRegistration { pane_id });
        }
        self.check_auth(
            client_id,
            MuxAction::Focus,
            &AuthTarget {
                window_id: Some(pane.window_id),
                pane_id: Some(pane_id),
                durable_pane_id: Some(pane.durable_pane_id),
            },
        )?;
        self.topology.client_focus.insert(
            client_id.clone(),
            ClientFocusBinding {
                client_id: client_id.clone(),
                active_workspace: workspace.into(),
                focused_window_id: Some(pane.window_id),
                focused_tab_id: Some(pane.tab_id),
                focused_pane_id: Some(pane_id),
                focused_pane_registration: Some(pane.registration_id),
            },
        );
        self.persist_topology_checkpoint()?;
        self.record_transcript(
            None,
            TranscriptEvent::ClientFocusUpdated {
                client_id: client_id.clone(),
                pane_id: Some(pane_id),
            },
        );
        Ok(())
    }

    // ------------------------------------------------------------------------
    // Topology mutations (window / split / resize / close)
    // ------------------------------------------------------------------------

    pub fn create_window(
        &mut self,
        client_id: &ClientId,
        workspace: impl Into<String>,
        title: impl Into<String>,
        dimensions: Dimensions,
        guardian: GuardianOwnershipState,
    ) -> Result<(WindowId, TabId, PaneRecord), MuxCoreError> {
        self.check_auth(
            client_id,
            MuxAction::Split,
            &AuthTarget {
                window_id: None,
                pane_id: None,
                durable_pane_id: None,
            },
        )?;
        let (window_id, tab_id, pane) = self.topology.create_window_with_initial_pane(
            workspace.into(),
            title.into(),
            dimensions,
            guardian,
            self.limits,
        )?;
        if let Err(err) = self.pty.spawn_pty(pane.durable_pane_id, dimensions) {
            let _ = self.topology.close_pane(pane.pane_id);
            return Err(MuxCoreError::PtyFailure {
                detail: err.to_string(),
            });
        }
        self.persist_topology_checkpoint()?;
        self.record_transcript(
            None,
            TranscriptEvent::WindowCreated {
                window_id,
                tab_id,
                pane_id: pane.pane_id,
                dimensions,
            },
        );
        Ok((window_id, tab_id, pane))
    }

    pub fn split_pane(
        &mut self,
        client_id: &ClientId,
        target_pane_id: PaneId,
        expected_topology_revision: TopologyRevision,
        axis: SplitAxis,
        ratio_bps: u16,
        new_dimensions: Dimensions,
        guardian: GuardianOwnershipState,
    ) -> Result<PaneRecord, MuxCoreError> {
        self.require_topology_revision(expected_topology_revision)?;
        let target = self
            .topology
            .pane(target_pane_id)
            .ok_or(MuxCoreError::PaneNotFound {
                pane_id: target_pane_id,
            })?
            .clone();
        self.check_auth(
            client_id,
            MuxAction::Split,
            &AuthTarget {
                window_id: Some(target.window_id),
                pane_id: Some(target_pane_id),
                durable_pane_id: Some(target.durable_pane_id),
            },
        )?;
        let new_pane = self.topology.split_pane(
            target_pane_id,
            axis,
            ratio_bps,
            new_dimensions,
            guardian,
            self.limits,
        )?;
        if let Err(err) = self.pty.spawn_pty(new_pane.durable_pane_id, new_dimensions) {
            let _ = self.topology.close_pane(new_pane.pane_id);
            return Err(MuxCoreError::PtyFailure {
                detail: err.to_string(),
            });
        }
        self.persist_topology_checkpoint()?;
        self.record_transcript(
            None,
            TranscriptEvent::PaneSplit {
                parent_pane_id: target_pane_id,
                new_pane_id: new_pane.pane_id,
                axis,
                ratio_bps,
                dimensions: new_dimensions,
            },
        );
        Ok(new_pane)
    }

    pub fn resize_pane(
        &mut self,
        client_id: &ClientId,
        pane_id: PaneId,
        expected_registration: PaneRegistrationId,
        expected_topology_revision: TopologyRevision,
        dimensions: Dimensions,
    ) -> Result<PaneRecord, MuxCoreError> {
        self.require_topology_revision(expected_topology_revision)?;
        let existing = self
            .topology
            .pane(pane_id)
            .ok_or(MuxCoreError::PaneNotFound { pane_id })?
            .clone();
        if existing.registration_id != expected_registration {
            return Err(MuxCoreError::StalePaneRegistration { pane_id });
        }
        if existing.lifecycle != PaneLifecycle::Live {
            return Err(MuxCoreError::PaneNotLive {
                pane_id,
                lifecycle: existing.lifecycle,
            });
        }
        self.check_auth(
            client_id,
            MuxAction::Resize,
            &AuthTarget {
                window_id: Some(existing.window_id),
                pane_id: Some(pane_id),
                durable_pane_id: Some(existing.durable_pane_id),
            },
        )?;
        dimensions.validate()?;
        self.pty
            .resize_pty(&existing.durable_pane_id, dimensions)
            .map_err(|err| MuxCoreError::PtyFailure {
                detail: err.to_string(),
            })?;
        let updated = self.topology.resize_pane(pane_id, dimensions)?;
        self.mark_pane_dirty_all(pane_id);
        self.persist_topology_checkpoint()?;
        self.record_transcript(
            None,
            TranscriptEvent::PaneResized {
                pane_id,
                dimensions,
            },
        );
        Ok(updated)
    }

    pub fn close_pane(
        &mut self,
        client_id: &ClientId,
        pane_id: PaneId,
        expected_registration: PaneRegistrationId,
        expected_topology_revision: TopologyRevision,
    ) -> Result<PaneRecord, MuxCoreError> {
        self.require_topology_revision(expected_topology_revision)?;
        let existing = self
            .topology
            .pane(pane_id)
            .ok_or(MuxCoreError::PaneNotFound { pane_id })?
            .clone();
        if existing.registration_id != expected_registration {
            return Err(MuxCoreError::StalePaneRegistration { pane_id });
        }
        self.check_auth(
            client_id,
            MuxAction::Close,
            &AuthTarget {
                window_id: Some(existing.window_id),
                pane_id: Some(pane_id),
                durable_pane_id: Some(existing.durable_pane_id),
            },
        )?;
        if existing.lifecycle == PaneLifecycle::Live {
            let _ = self.pty.close_pty(&existing.durable_pane_id);
        }
        let closed = self.topology.close_pane(pane_id)?;
        for state in self.clients.values_mut() {
            state.subscriptions.remove(&pane_id);
            state.dirty_set.remove(&pane_id);
            state.dirty_queue.retain(|id| *id != pane_id);
            state.needs_authoritative_snapshot.remove(&pane_id);
            if state
                .in_flight
                .as_ref()
                .is_some_and(|flight| flight.pane_id == pane_id)
            {
                state.in_flight = None;
            }
            if state
                .pending_retry
                .as_ref()
                .is_some_and(|retry| retry.pane_id == pane_id)
            {
                state.pending_retry = None;
            }
        }
        self.persist_topology_checkpoint()?;
        self.record_transcript(None, TranscriptEvent::PaneClosed { pane_id });
        Ok(closed)
    }

    // ------------------------------------------------------------------------
    // Reliable input delivery (fenced, idempotent, zero duplicate keystrokes)
    // ------------------------------------------------------------------------

    pub fn send_input(
        &mut self,
        request: InputWriteRequest<'_>,
    ) -> Result<InputWriteReceipt, MuxCoreError> {
        if request.input_serial == 0 {
            return Err(MuxCoreError::InvalidInputSerial);
        }
        if request.payload.is_empty() || request.payload.len() > self.limits.max_input_bytes {
            return Err(MuxCoreError::InvalidInputPayload {
                max_bytes: self.limits.max_input_bytes,
            });
        }
        let payload_summary = RedactedInputSummary::from_bytes(request.payload);

        // 1. Check topology revision fence BEFORE touching PTY or journal!
        if let Err(err) = self.require_topology_revision(request.expected_topology_revision) {
            self.record_transcript(
                Some(DeliveryStage::KnownNotApplied),
                TranscriptEvent::InputRejected {
                    client_id: request.client_id,
                    pane_id: request.pane_id,
                    input_serial: request.input_serial,
                    reason: "stale_topology_revision".to_owned(),
                },
            );
            return Err(err);
        }

        // 2. Check pane existence & exact registration identity.
        let pane = match self.topology.pane(request.pane_id) {
            Some(pane) => pane.clone(),
            None => {
                self.record_transcript(
                    Some(DeliveryStage::KnownNotApplied),
                    TranscriptEvent::InputRejected {
                        client_id: request.client_id,
                        pane_id: request.pane_id,
                        input_serial: request.input_serial,
                        reason: "pane_not_found".to_owned(),
                    },
                );
                return Err(MuxCoreError::PaneNotFound {
                    pane_id: request.pane_id,
                });
            }
        };
        if pane.registration_id != request.pane_registration {
            self.record_transcript(
                Some(DeliveryStage::KnownNotApplied),
                TranscriptEvent::InputRejected {
                    client_id: request.client_id,
                    pane_id: request.pane_id,
                    input_serial: request.input_serial,
                    reason: "stale_pane_registration".to_owned(),
                },
            );
            return Err(MuxCoreError::StalePaneRegistration {
                pane_id: request.pane_id,
            });
        }

        // 3. Enforce explicit AuthorizationPort BEFORE any ledger or PTY effect!
        if let Err(err) = self.check_auth(
            &request.client_id,
            MuxAction::Input,
            &AuthTarget {
                window_id: Some(pane.window_id),
                pane_id: Some(request.pane_id),
                durable_pane_id: Some(pane.durable_pane_id),
            },
        ) {
            self.record_transcript(
                Some(DeliveryStage::KnownNotApplied),
                TranscriptEvent::InputRejected {
                    client_id: request.client_id,
                    pane_id: request.pane_id,
                    input_serial: request.input_serial,
                    reason: "authorization_denied".to_owned(),
                },
            );
            return Err(err);
        }

        let key = DurableInputKey {
            client_id: request.client_id.clone(),
            pane_id: request.pane_id,
            pane_registration: request.pane_registration,
            input_serial: request.input_serial,
        };

        // 4. Reconcile exact retries against the durable input ledger FIRST
        //    (even on non-live panes so preserved Unresolved/Durable records
        //    report exact prior disposition instead of blindly replaying!).
        if let Some(existing) = self.input_ledger.get(&key).cloned() {
            if existing.payload != payload_summary {
                return Err(MuxCoreError::InputPayloadConflict {
                    input_serial: request.input_serial,
                });
            }
            match existing.stage {
                DeliveryStage::Durable => {
                    let applied_bytes = existing.applied_bytes.unwrap_or(payload_summary.byte_len);
                    let disposition = InputWriteDisposition::DuplicateApplied { applied_bytes };
                    self.record_transcript(
                        Some(DeliveryStage::Durable),
                        TranscriptEvent::InputSettled {
                            client_id: request.client_id,
                            pane_id: request.pane_id,
                            input_serial: request.input_serial,
                            payload: payload_summary.clone(),
                            disposition,
                        },
                    );
                    return Ok(InputWriteReceipt {
                        session_incarnation: self.topology.session_incarnation,
                        topology_revision: self.topology.revision(),
                        pane_id: request.pane_id,
                        input_serial: request.input_serial,
                        payload: payload_summary,
                        stage: DeliveryStage::Durable,
                        disposition,
                        journal_sequence: None,
                    });
                }
                DeliveryStage::Unresolved => {
                    let disposition = InputWriteDisposition::Unresolved {
                        replay_permitted: false,
                    };
                    self.record_transcript(
                        Some(DeliveryStage::Unresolved),
                        TranscriptEvent::InputSettled {
                            client_id: request.client_id,
                            pane_id: request.pane_id,
                            input_serial: request.input_serial,
                            payload: payload_summary.clone(),
                            disposition,
                        },
                    );
                    return Ok(InputWriteReceipt {
                        session_incarnation: self.topology.session_incarnation,
                        topology_revision: self.topology.revision(),
                        pane_id: request.pane_id,
                        input_serial: request.input_serial,
                        payload: payload_summary,
                        stage: DeliveryStage::Unresolved,
                        disposition,
                        journal_sequence: None,
                    });
                }
                DeliveryStage::KnownNotApplied => {
                    // Proven zero-byte failure is explicitly retryable below.
                }
                DeliveryStage::Queued | DeliveryStage::Written | DeliveryStage::Applied => {
                    // Any non-terminal persisted intent is conservatively Unresolved.
                    let disposition = InputWriteDisposition::Unresolved {
                        replay_permitted: false,
                    };
                    return Ok(InputWriteReceipt {
                        session_incarnation: self.topology.session_incarnation,
                        topology_revision: self.topology.revision(),
                        pane_id: request.pane_id,
                        input_serial: request.input_serial,
                        payload: payload_summary,
                        stage: DeliveryStage::Unresolved,
                        disposition,
                        journal_sequence: None,
                    });
                }
            }
        }

        // 5. Refuse writes to non-live (ModelOnlyInert / Ended) panes fail-closed!
        if pane.lifecycle != PaneLifecycle::Live {
            self.record_transcript(
                Some(DeliveryStage::KnownNotApplied),
                TranscriptEvent::InputRejected {
                    client_id: request.client_id,
                    pane_id: request.pane_id,
                    input_serial: request.input_serial,
                    reason: "pane_not_live".to_owned(),
                },
            );
            return Err(MuxCoreError::PaneNotLive {
                pane_id: request.pane_id,
                lifecycle: pane.lifecycle,
            });
        }

        // Check bounded per-client ledger capacity before admitting new intent.
        let client_entries = self
            .input_ledger
            .keys()
            .filter(|k| k.client_id == request.client_id)
            .count();
        if !self.input_ledger.contains_key(&key)
            && client_entries >= self.limits.max_input_ledger_entries_per_client
        {
            return Err(MuxCoreError::LimitExceeded {
                limit: "max_input_ledger_entries_per_client",
            });
        }

        // 6. Persist pre-write intent (`Unresolved` fence) BEFORE calling `PtyPort::write_input`.
        let intent = DurableInputRecord {
            key: key.clone(),
            durable_pane_id: pane.durable_pane_id,
            payload: payload_summary.clone(),
            stage: DeliveryStage::Unresolved,
            applied_bytes: None,
            replay_permitted: false,
            recorded_at_ms: self.clock.now_millis(),
        };
        self.persistence
            .append_input_intent(intent.clone())
            .map_err(|err| MuxCoreError::PersistenceFailure {
                detail: err.to_string(),
            })?;
        self.input_ledger.insert(key.clone(), intent);

        // 7. Execute bounded PTY write AT MOST ONCE.
        let write_outcome = match self.pty.write_input(&pane.durable_pane_id, request.payload) {
            Ok(outcome) => outcome,
            Err(_) => PtyWriteOutcome::KnownNotApplied,
        };

        let (target_stage, target_applied, replay_permitted, provisional_disposition) =
            match write_outcome {
                PtyWriteOutcome::Full { written_bytes } => (
                    DeliveryStage::Durable,
                    Some(written_bytes),
                    false,
                    InputWriteDisposition::DurableFull {
                        applied_bytes: written_bytes,
                    },
                ),
                PtyWriteOutcome::Partial { written_bytes } => (
                    DeliveryStage::Durable,
                    Some(written_bytes),
                    false,
                    InputWriteDisposition::DurablePrefix {
                        applied_bytes: written_bytes,
                    },
                ),
                PtyWriteOutcome::KnownNotApplied => (
                    DeliveryStage::KnownNotApplied,
                    Some(0),
                    true,
                    InputWriteDisposition::KnownNotApplied,
                ),
                PtyWriteOutcome::Indeterminate => (
                    DeliveryStage::Unresolved,
                    None,
                    false,
                    InputWriteDisposition::Unresolved {
                        replay_permitted: false,
                    },
                ),
            };

        // 8. Commit outcome durably. If persistence sync crashes AFTER a write,
        //    conservatively preserve `Unresolved { replay_permitted: false }`!
        let committed_at = self.clock.now_millis();
        let (final_stage, final_applied, final_disposition, journal_seq) =
            if target_stage == DeliveryStage::Unresolved {
                (
                    DeliveryStage::Unresolved,
                    None,
                    InputWriteDisposition::Unresolved {
                        replay_permitted: false,
                    },
                    None,
                )
            } else {
                match self.persistence.commit_input_outcome(
                    &key,
                    target_stage,
                    target_applied,
                    replay_permitted,
                    committed_at,
                ) {
                    Ok(seq) => (
                        target_stage,
                        target_applied,
                        provisional_disposition,
                        Some(seq),
                    ),
                    Err(_) => {
                        if target_stage == DeliveryStage::KnownNotApplied {
                            (
                                DeliveryStage::KnownNotApplied,
                                Some(0),
                                InputWriteDisposition::KnownNotApplied,
                                None,
                            )
                        } else {
                            // PTY write occurred, durable sync interrupted -> Unresolved!
                            (
                                DeliveryStage::Unresolved,
                                None,
                                InputWriteDisposition::Unresolved {
                                    replay_permitted: false,
                                },
                                None,
                            )
                        }
                    }
                }
            };

        if let Some(entry) = self.input_ledger.get_mut(&key) {
            entry.stage = final_stage;
            entry.applied_bytes = final_applied;
            entry.replay_permitted = final_stage == DeliveryStage::KnownNotApplied;
            entry.recorded_at_ms = committed_at;
        }

        self.record_transcript(
            Some(final_stage),
            TranscriptEvent::InputSettled {
                client_id: request.client_id,
                pane_id: request.pane_id,
                input_serial: request.input_serial,
                payload: payload_summary.clone(),
                disposition: final_disposition,
            },
        );

        Ok(InputWriteReceipt {
            session_incarnation: self.topology.session_incarnation,
            topology_revision: self.topology.revision(),
            pane_id: request.pane_id,
            input_serial: request.input_serial,
            payload: payload_summary,
            stage: final_stage,
            disposition: final_disposition,
            journal_sequence: journal_seq,
        })
    }

    // ------------------------------------------------------------------------
    // Output polling & bounded ordered render delivery accounting
    // ------------------------------------------------------------------------

    /// Pull up to `max_bytes` of opaque output bytes from the injected `PtyPort`,
    /// advancing the pane's durable output watermark and render sequence without
    /// invoking any VT parser, and marking subscribed clients dirty.
    pub fn poll_pty_output(
        &mut self,
        pane_id: PaneId,
        max_bytes: usize,
    ) -> Result<usize, MuxCoreError> {
        let durable_id = self
            .topology
            .pane(pane_id)
            .ok_or(MuxCoreError::PaneNotFound { pane_id })?
            .durable_pane_id;
        let chunk = self
            .pty
            .read_output(&durable_id, max_bytes)
            .map_err(|err| MuxCoreError::PtyFailure {
                detail: err.to_string(),
            })?;
        let count = chunk.bytes.len();
        if count > 0 {
            if let Some(pane) = self.topology.pane_mut(pane_id) {
                let delta = u64::try_from(count).unwrap_or(u64::MAX);
                pane.output_watermark_bytes = pane.output_watermark_bytes.saturating_add(delta);
                pane.render_state_sequence = pane.render_state_sequence.saturating_add(1);
                if let GuardianOwnershipState::Attached {
                    output_watermark_bytes,
                    ..
                } = &mut pane.guardian
                {
                    *output_watermark_bytes = pane.output_watermark_bytes;
                }
            }
            self.mark_pane_dirty_all(pane_id);
        }
        Ok(count)
    }

    /// Explicitly mark a pane dirty (e.g., from an external model/row update),
    /// incrementing its render state sequence and scheduling all subscribed clients.
    pub fn mark_pane_dirty(&mut self, pane_id: PaneId) -> Result<StreamSequence, MuxCoreError> {
        let seq = {
            let pane = self
                .topology
                .pane_mut(pane_id)
                .ok_or(MuxCoreError::PaneNotFound { pane_id })?;
            pane.render_state_sequence = pane.render_state_sequence.saturating_add(1);
            pane.render_state_sequence
        };
        self.mark_pane_dirty_all(pane_id);
        Ok(seq)
    }

    fn mark_pane_dirty_all(&mut self, pane_id: PaneId) {
        let max_q = self.limits.max_render_queue_depth_per_client;
        for state in self.clients.values_mut() {
            state.mark_dirty(pane_id, max_q);
        }
    }

    /// Emit at most one bounded render obligation for `client_id` to `RendererPort`.
    /// Enqueue ALWAYS reports `DeliveryStage::Queued`, NEVER `Applied`.
    pub fn pump_client_render(
        &mut self,
        client_id: &ClientId,
    ) -> Result<Option<RenderDeliveryUpdate>, MuxCoreError> {
        let now_ms = self.clock.now_millis();
        let (candidate, connection_generation) = {
            let state =
                self.clients
                    .get_mut(client_id)
                    .ok_or_else(|| MuxCoreError::ClientNotAttached {
                        client_id: client_id.0.clone(),
                    })?;
            if state.in_flight.is_some() {
                return Ok(None);
            }
            if let Some(retry) = state.pending_retry.take() {
                if now_ms.saturating_sub(retry.enqueued_at_ms)
                    >= self.limits.render_retry_deadline_millis
                    || retry.attempt >= self.limits.max_render_attempts
                {
                    state.needs_authoritative_snapshot.insert(retry.pane_id);
                    state.mark_dirty(retry.pane_id, self.limits.max_render_queue_depth_per_client);
                    return Ok(None);
                }
                (Some(retry), state.connection_generation)
            } else {
                let mut next_pane = None;
                while let Some(pane_id) = state.dirty_queue.pop_front() {
                    state.dirty_set.remove(&pane_id);
                    if state.subscriptions.contains(&pane_id) {
                        next_pane = Some(pane_id);
                        break;
                    }
                }
                let Some(pane_id) = next_pane else {
                    return Ok(None);
                };
                let Some(pane) = self.topology.pane(pane_id) else {
                    return Ok(None);
                };
                let force_snapshot = state.needs_authoritative_snapshot.remove(&pane_id);
                let base_sequence = if force_snapshot {
                    None
                } else {
                    state
                        .last_applied_sequence
                        .get(&pane_id)
                        .copied()
                        .filter(|&prev| prev < pane.render_state_sequence)
                };
                let kind = if base_sequence.is_some() {
                    RenderUpdateKind::Delta
                } else {
                    RenderUpdateKind::Snapshot
                };
                (
                    Some(InFlightRender {
                        pane_id,
                        pane_registration: pane.registration_id,
                        render_generation: state.connection_generation,
                        sequence: pane.render_state_sequence,
                        base_sequence,
                        attempt: 1,
                        kind,
                        enqueued_at_ms: now_ms,
                        redirtied_in_flight: false,
                    }),
                    state.connection_generation,
                )
            }
        };

        let Some(flight) = candidate else {
            return Ok(None);
        };
        let Some(pane) = self.topology.pane(flight.pane_id).cloned() else {
            return Ok(None);
        };

        let update = RenderDeliveryUpdate {
            session_incarnation: self.topology.session_incarnation,
            connection_generation,
            topology_revision: self.topology.revision(),
            pane_id: flight.pane_id,
            pane_registration: flight.pane_registration,
            render_generation: flight.render_generation,
            sequence: flight.sequence,
            base_sequence: flight.base_sequence,
            attempt: flight.attempt,
            kind: flight.kind,
            dimensions: pane.dimensions,
            output_watermark_bytes: pane.output_watermark_bytes,
            stage: DeliveryStage::Queued,
        };

        match self.renderer.enqueue_render(client_id, &update) {
            RendererEnqueueOutcome::Queued { queue_depth, .. } => {
                if let Some(state) = self.clients.get_mut(client_id) {
                    state
                        .last_stage_by_pane
                        .insert(flight.pane_id, DeliveryStage::Queued);
                    state.in_flight = Some(flight.clone());
                }
                self.record_transcript(
                    Some(DeliveryStage::Queued),
                    TranscriptEvent::RenderQueued {
                        client_id: client_id.clone(),
                        pane_id: update.pane_id,
                        connection_generation,
                        sequence: update.sequence,
                        attempt: update.attempt,
                        kind: update.kind,
                        queue_depth,
                    },
                );
                Ok(Some(update))
            }
            RendererEnqueueOutcome::BackpressureQueueFull {
                queue_depth,
                capacity,
            } => {
                // Slow renderer: coalesce into bounded authoritative snapshot recovery!
                if let Some(state) = self.clients.get_mut(client_id) {
                    state.backpressure_resyncs = state.backpressure_resyncs.saturating_add(1);
                    state.needs_authoritative_snapshot.insert(flight.pane_id);
                    state.mark_dirty(
                        flight.pane_id,
                        self.limits.max_render_queue_depth_per_client,
                    );
                }
                self.record_transcript(
                    Some(DeliveryStage::Queued),
                    TranscriptEvent::RenderBackpressureResync {
                        client_id: client_id.clone(),
                        pane_id: flight.pane_id,
                        queue_depth,
                        capacity,
                    },
                );
                Ok(None)
            }
            RendererEnqueueOutcome::Disconnected => {
                let _ = self.detach_client(client_id);
                Ok(None)
            }
        }
    }

    /// Poll one settlement from `RendererPort` and apply it via [`Self::handle_render_settlement`].
    pub fn poll_and_apply_settlement(
        &mut self,
        client_id: &ClientId,
    ) -> Result<Option<RenderSettlement>, MuxCoreError> {
        let Some(settlement) = self.renderer.poll_settlement(client_id) else {
            return Ok(None);
        };
        self.handle_render_settlement(client_id, settlement.clone())?;
        Ok(Some(settlement))
    }

    /// Settle an explicit client render `Applied` or typed `Nack`.
    /// Rejects stale/wrong-generation/wrong-attempt/wrong-registration settlements fail-closed.
    pub fn handle_render_settlement(
        &mut self,
        client_id: &ClientId,
        settlement: RenderSettlement,
    ) -> Result<DeliveryStage, MuxCoreError> {
        let max_q = self.limits.max_render_queue_depth_per_client;
        let max_attempts = self.limits.max_render_attempts;
        let state =
            self.clients
                .get_mut(client_id)
                .ok_or_else(|| MuxCoreError::ClientNotAttached {
                    client_id: client_id.0.clone(),
                })?;

        let matches_flight = state.in_flight.as_ref().is_some_and(|flight| {
            state.connection_generation == settlement.connection_generation
                && flight.pane_id == settlement.pane_id
                && flight.pane_registration == settlement.pane_registration
                && flight.render_generation == settlement.render_generation
                && flight.sequence == settlement.sequence
                && flight.attempt == settlement.attempt
        });

        if !matches_flight {
            state.stale_settlements_rejected = state.stale_settlements_rejected.saturating_add(1);
            return Err(MuxCoreError::StaleRenderSettlement {
                pane_id: settlement.pane_id,
            });
        }

        let Some(flight) = state.in_flight.take() else {
            return Err(MuxCoreError::StaleRenderSettlement {
                pane_id: settlement.pane_id,
            });
        };

        match settlement.outcome {
            RenderSettlementOutcome::Applied { applied_sequence } => {
                if applied_sequence != flight.sequence {
                    state.stale_settlements_rejected =
                        state.stale_settlements_rejected.saturating_add(1);
                    state.in_flight = Some(flight);
                    return Err(MuxCoreError::StaleRenderSettlement {
                        pane_id: settlement.pane_id,
                    });
                }
                state
                    .last_applied_sequence
                    .insert(flight.pane_id, applied_sequence);
                state
                    .last_stage_by_pane
                    .insert(flight.pane_id, DeliveryStage::Applied);
                if flight.redirtied_in_flight {
                    state.mark_dirty(flight.pane_id, max_q);
                }
                self.record_transcript(
                    Some(DeliveryStage::Applied),
                    TranscriptEvent::RenderApplied {
                        client_id: client_id.clone(),
                        pane_id: flight.pane_id,
                        connection_generation: settlement.connection_generation,
                        sequence: flight.sequence,
                        attempt: flight.attempt,
                    },
                );
                Ok(DeliveryStage::Applied)
            }
            RenderSettlementOutcome::Nack { reason, .. } => {
                let requires_snapshot = matches!(
                    reason,
                    RenderNackReason::DetectedGap | RenderNackReason::BaseMismatch
                );
                let next_attempt = flight.attempt.saturating_add(1);
                if next_attempt <= max_attempts {
                    let retry = InFlightRender {
                        attempt: next_attempt,
                        kind: if requires_snapshot {
                            RenderUpdateKind::Snapshot
                        } else {
                            flight.kind
                        },
                        base_sequence: if requires_snapshot {
                            None
                        } else {
                            flight.base_sequence
                        },
                        ..flight
                    };
                    state.pending_retry = Some(retry);
                } else {
                    state.needs_authoritative_snapshot.insert(flight.pane_id);
                    state.mark_dirty(flight.pane_id, max_q);
                }
                state
                    .last_stage_by_pane
                    .insert(flight.pane_id, DeliveryStage::Queued);
                self.record_transcript(
                    Some(DeliveryStage::Queued),
                    TranscriptEvent::RenderNacked {
                        client_id: client_id.clone(),
                        pane_id: settlement.pane_id,
                        connection_generation: settlement.connection_generation,
                        sequence: settlement.sequence,
                        attempt: settlement.attempt,
                        reason,
                    },
                );
                Ok(DeliveryStage::Queued)
            }
        }
    }

    // ------------------------------------------------------------------------
    // Guardian crash transitions & persistence-backed recovery reconciliation
    // ------------------------------------------------------------------------

    /// Transition all panes owned by `guardian_incarnation` into explicit
    /// `CrashPendingAdoption` state without fabricating liveness or dropping
    /// topology/input history, and persist the recovery checkpoint.
    pub fn handle_guardian_crash(
        &mut self,
        guardian_incarnation: GuardianIncarnationId,
    ) -> Result<Vec<PaneId>, MuxCoreError> {
        let mut affected = Vec::new();
        for pane in self.topology.panes.values_mut() {
            if let GuardianOwnershipState::Attached {
                guardian_incarnation: owner,
                guardian_generation,
                output_watermark_bytes,
                ..
            } = pane.guardian
                && owner == guardian_incarnation
            {
                pane.guardian = GuardianOwnershipState::CrashPendingAdoption {
                    prior_guardian_incarnation: owner,
                    prior_guardian_generation: guardian_generation,
                    output_watermark_bytes,
                };
                pane.lifecycle = PaneLifecycle::ModelOnlyInert;
                affected.push(pane.pane_id);
            }
        }
        if !affected.is_empty() {
            self.topology.bump_revision();
            self.persist_topology_checkpoint()?;
        }
        self.record_transcript(
            None,
            TranscriptEvent::GuardianCrashed {
                guardian_incarnation,
                affected_panes: affected.clone(),
            },
        );
        Ok(affected)
    }

    /// Reconstruct a fresh `PortableMuxCore` incarnation from `PersistencePort`
    /// and observed `GuardianAdoptionCandidate`s, reconciling:
    /// - genuine live guardian adoption vs model-only inert vs stale/orphan refusals
    /// - window/tab/split layout preservation
    /// - per-client focus preservation vs stale focus fencing
    /// - durable & unresolved input ledger preservation (zero blind replay!)
    pub fn recover_from_persistence(
        new_session_incarnation: SessionIncarnationId,
        limits: MuxCoreLimits,
        clock: C,
        pty: P,
        persistence: S,
        auth: A,
        renderer: R,
        guardian_available: bool,
        adoption_candidates: &[GuardianAdoptionCandidate],
    ) -> Result<(Self, RecoveryReport), MuxCoreError> {
        let checkpoint = persistence
            .load_checkpoint()
            .map_err(|err| MuxCoreError::PersistenceFailure {
                detail: err.to_string(),
            })?
            .ok_or_else(|| MuxCoreError::PersistenceFailure {
                detail: "no persisted recovery checkpoint found".to_owned(),
            })?;

        let snapshot: TopologySnapshot =
            serde_json::from_str(&checkpoint.topology_json).map_err(|err| {
                MuxCoreError::PersistenceFailure {
                    detail: format!("decode checkpoint json: {err}"),
                }
            })?;
        let computed_digest = snapshot.canonical_digest_hex()?;
        if computed_digest != checkpoint.topology_digest_hex {
            return Err(MuxCoreError::PersistenceFailure {
                detail: "checkpoint topology digest mismatch".to_owned(),
            });
        }
        let persisted_inputs =
            persistence
                .load_input_records()
                .map_err(|err| MuxCoreError::PersistenceFailure {
                    detail: err.to_string(),
                })?;

        let prior_incarnation = snapshot.session_incarnation;
        let mut core = Self::new(
            new_session_incarnation,
            limits,
            clock,
            pty,
            persistence,
            auth,
            renderer,
        );
        core.topology = TopologyTree::from_snapshot(snapshot, new_session_incarnation);

        let mut candidate_by_pane: BTreeMap<PaneId, &GuardianAdoptionCandidate> = BTreeMap::new();
        for cand in adoption_candidates {
            candidate_by_pane.insert(cand.pane_id, cand);
        }

        let mut pane_dispositions = Vec::new();
        let mut adopted_live_count: usize = 0;
        let mut non_live_count: usize = 0;

        for pane in core.topology.panes.values_mut() {
            let candidate = candidate_by_pane.remove(&pane.pane_id);
            match (&pane.guardian, candidate) {
                (GuardianOwnershipState::ModelOnly, Some(_)) => {
                    pane.lifecycle = PaneLifecycle::ModelOnlyInert;
                    pane.guardian = GuardianOwnershipState::UnadoptedInert {
                        reason: StaleRegistrationReason::ModelOnlyCannotAdoptLive,
                    };
                    pane_dispositions.push(RecoveredPaneDisposition::RefusedStaleRegistration {
                        pane_id: pane.pane_id,
                        reason: StaleRegistrationReason::ModelOnlyCannotAdoptLive,
                    });
                    non_live_count += 1;
                }
                (GuardianOwnershipState::ModelOnly, None) => {
                    pane.lifecycle = PaneLifecycle::ModelOnlyInert;
                    pane_dispositions.push(RecoveredPaneDisposition::RestoredModelOnlyInert {
                        pane_id: pane.pane_id,
                    });
                    non_live_count += 1;
                }
                (
                    GuardianOwnershipState::Attached {
                        guardian_incarnation: expected_guardian,
                        guardian_generation: expected_gen,
                        ..
                    }
                    | GuardianOwnershipState::CrashPendingAdoption {
                        prior_guardian_incarnation: expected_guardian,
                        prior_guardian_generation: expected_gen,
                        ..
                    },
                    cand_opt,
                ) => {
                    if !guardian_available {
                        pane.lifecycle = PaneLifecycle::ModelOnlyInert;
                        pane.guardian = GuardianOwnershipState::UnadoptedInert {
                            reason: StaleRegistrationReason::GuardianUnavailable,
                        };
                        pane_dispositions.push(
                            RecoveredPaneDisposition::RefusedStaleRegistration {
                                pane_id: pane.pane_id,
                                reason: StaleRegistrationReason::GuardianUnavailable,
                            },
                        );
                        non_live_count += 1;
                        continue;
                    }
                    let Some(cand) = cand_opt else {
                        pane.lifecycle = PaneLifecycle::ModelOnlyInert;
                        pane.guardian = GuardianOwnershipState::UnadoptedInert {
                            reason: StaleRegistrationReason::GuardianUnavailable,
                        };
                        pane_dispositions.push(
                            RecoveredPaneDisposition::RefusedStaleRegistration {
                                pane_id: pane.pane_id,
                                reason: StaleRegistrationReason::GuardianUnavailable,
                            },
                        );
                        non_live_count += 1;
                        continue;
                    };

                    let refusal = if !cand.live {
                        Some(StaleRegistrationReason::GuardianChildEnded)
                    } else if cand.durable_pane_id != pane.durable_pane_id {
                        Some(StaleRegistrationReason::DurablePaneIdMismatch)
                    } else if cand.observed_registration != pane.registration_id {
                        Some(StaleRegistrationReason::RegistrationMismatch)
                    } else if cand.guardian_incarnation != *expected_guardian {
                        Some(StaleRegistrationReason::GuardianIncarnationMismatch)
                    } else if cand.guardian_generation < *expected_gen {
                        Some(StaleRegistrationReason::GuardianGenerationRegression)
                    } else {
                        None
                    };

                    if let Some(reason) = refusal {
                        pane.lifecycle = PaneLifecycle::ModelOnlyInert;
                        pane.guardian = GuardianOwnershipState::UnadoptedInert { reason };
                        pane_dispositions.push(
                            RecoveredPaneDisposition::RefusedStaleRegistration {
                                pane_id: pane.pane_id,
                                reason,
                            },
                        );
                        non_live_count += 1;
                    } else {
                        let next_gen = cand.guardian_generation.saturating_add(1);
                        let next_fence = next_gen;
                        pane.lifecycle = PaneLifecycle::Live;
                        pane.output_watermark_bytes =
                            pane.output_watermark_bytes.max(cand.output_watermark_bytes);
                        pane.guardian = GuardianOwnershipState::Attached {
                            guardian_incarnation: cand.guardian_incarnation,
                            guardian_generation: next_gen,
                            lease_fence: next_fence,
                            output_watermark_bytes: pane.output_watermark_bytes,
                        };
                        pane_dispositions.push(RecoveredPaneDisposition::AdoptedLive {
                            pane_id: pane.pane_id,
                            guardian_generation: next_gen,
                            lease_fence: next_fence,
                            output_watermark_bytes: pane.output_watermark_bytes,
                        });
                        adopted_live_count += 1;
                    }
                }
                (GuardianOwnershipState::UnadoptedInert { reason }, _) => {
                    let reason = *reason;
                    pane.lifecycle = PaneLifecycle::ModelOnlyInert;
                    pane_dispositions.push(RecoveredPaneDisposition::RefusedStaleRegistration {
                        pane_id: pane.pane_id,
                        reason,
                    });
                    non_live_count += 1;
                }
            }
        }

        let refused_orphan_candidates: Vec<(PaneId, StaleRegistrationReason)> = candidate_by_pane
            .into_keys()
            .map(|pane_id| (pane_id, StaleRegistrationReason::UnknownAdoptionCandidate))
            .collect();

        // Reconcile per-client focus bindings: preserve exact matches, fence stale registrations.
        let mut preserved_focus_clients = Vec::new();
        let mut fenced_focus_clients = Vec::new();
        let pane_regs: BTreeMap<PaneId, PaneRegistrationId> = core
            .topology
            .panes
            .iter()
            .map(|(&id, p)| (id, p.registration_id))
            .collect();
        for (client_id, binding) in &mut core.topology.client_focus {
            if let Some(target_pane) = binding.focused_pane_id {
                match (
                    pane_regs.get(&target_pane),
                    binding.focused_pane_registration,
                ) {
                    (Some(&actual_reg), Some(expected_reg)) if actual_reg == expected_reg => {
                        preserved_focus_clients.push(client_id.clone());
                    }
                    (Some(_), _) => {
                        binding.focused_pane_id = None;
                        binding.focused_pane_registration = None;
                        fenced_focus_clients.push((
                            client_id.clone(),
                            StaleRegistrationReason::RegistrationMismatch,
                        ));
                    }
                    (None, _) => {
                        binding.focused_pane_id = None;
                        binding.focused_pane_registration = None;
                        fenced_focus_clients.push((
                            client_id.clone(),
                            StaleRegistrationReason::TargetPaneMissing,
                        ));
                    }
                }
            }
        }

        // Restore durable & unresolved input ledger without replaying anything.
        let mut preserved_durable_inputs: usize = 0;
        let mut preserved_unresolved_inputs: usize = 0;
        for mut record in persisted_inputs {
            match record.stage {
                DeliveryStage::Durable => {
                    record.replay_permitted = false;
                    preserved_durable_inputs += 1;
                    core.input_ledger.insert(record.key.clone(), record);
                }
                DeliveryStage::Unresolved
                | DeliveryStage::Queued
                | DeliveryStage::Written
                | DeliveryStage::Applied => {
                    record.stage = DeliveryStage::Unresolved;
                    record.replay_permitted = false;
                    preserved_unresolved_inputs += 1;
                    core.input_ledger.insert(record.key.clone(), record);
                }
                DeliveryStage::KnownNotApplied => {
                    core.input_ledger.insert(record.key.clone(), record);
                }
            }
        }

        core.persist_topology_checkpoint()?;
        core.record_transcript(
            None,
            TranscriptEvent::RecoveryCompleted {
                adopted_live: adopted_live_count,
                non_live: non_live_count,
                preserved_unresolved_inputs,
            },
        );

        let report = RecoveryReport {
            prior_session_incarnation: prior_incarnation,
            new_session_incarnation,
            topology_revision: core.topology.revision(),
            pane_dispositions,
            refused_orphan_candidates,
            preserved_focus_clients,
            fenced_focus_clients,
            preserved_durable_inputs,
            preserved_unresolved_inputs,
        };
        Ok((core, report))
    }
}
