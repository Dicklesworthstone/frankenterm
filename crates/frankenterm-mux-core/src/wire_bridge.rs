//! Adapter bridging [`PortableMuxCore`] directly to the pinned
//! `frankenterm-terminal-wire` (`ft.terminal.v1`) client/server wire protocol
//! (`ServerSession` / `BrowserSession`) with zero host runtime and zero VT parser.

use crate::engine::{InputWriteDisposition, InputWriteRequest, PortableMuxCore};
use crate::ports::{
    AuthorizationPort, ClockPort, PersistencePort, PtyPort, RenderNackReason, RenderSettlement,
    RenderSettlementOutcome, RendererPort,
};
use crate::types::{
    ClientId, Dimensions, InputSerial, MuxCoreError, PaneId, PaneRegistrationId,
    RedactedInputSummary, TopologyRevision,
};
use frankenterm_terminal_wire::{
    Capabilities, Capability, ClientFrame, ClientMessage, Dimensions as WireDimensions, Id,
    InputReceipt, Key, LeaseDisposition, LeaseState, NamedKey, PaneEvent, PaneEventKind,
    PaneIdentity, ProtocolError, ReceiptDisposition, ResizeReceipt, Resync, ResyncReason, Scope,
    ServerMessage, ServerSession, Sha256 as WireSha256, Subscribed, WireError, WireU64,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Default capability set supported by the portable multiplexer wire bridge.
pub fn default_supported_capabilities() -> Result<Capabilities, MuxCoreError> {
    let mut caps = Capabilities::new();
    for cap in [
        Capability::TerminalState,
        Capability::StateDeltas,
        Capability::Input,
        Capability::Resize,
        Capability::Control,
    ] {
        caps.try_push(cap).map_err(map_wire_err)?;
    }
    Ok(caps)
}

#[must_use]
pub fn to_wire_dimensions(dims: Dimensions) -> WireDimensions {
    WireDimensions {
        columns: dims.cols,
        rows: dims.rows,
        pixel_width: dims.pixel_width,
        pixel_height: dims.pixel_height,
    }
}

#[must_use]
pub const fn from_wire_dimensions(dims: WireDimensions) -> Dimensions {
    Dimensions {
        cols: dims.columns,
        rows: dims.rows,
        pixel_width: dims.pixel_width,
        pixel_height: dims.pixel_height,
    }
}

fn map_wire_err(err: WireError) -> MuxCoreError {
    MuxCoreError::WireProtocol {
        code: err.code().to_owned(),
    }
}

fn key_to_bytes(key: &Key) -> Vec<u8> {
    match key {
        Key::Text(text) => text.as_str().as_bytes().to_vec(),
        Key::Named(named) => match named {
            NamedKey::Enter => b"\r".to_vec(),
            NamedKey::Tab => b"\t".to_vec(),
            NamedKey::Escape => vec![0x1b],
            NamedKey::Backspace => vec![0x7f],
            NamedKey::Delete => b"\x1b[3~".to_vec(),
            NamedKey::Insert => b"\x1b[2~".to_vec(),
            NamedKey::Home => b"\x1b[H".to_vec(),
            NamedKey::End => b"\x1b[F".to_vec(),
            NamedKey::PageUp => b"\x1b[5~".to_vec(),
            NamedKey::PageDown => b"\x1b[6~".to_vec(),
            NamedKey::ArrowUp => b"\x1b[A".to_vec(),
            NamedKey::ArrowDown => b"\x1b[B".to_vec(),
            NamedKey::ArrowLeft => b"\x1b[D".to_vec(),
            NamedKey::ArrowRight => b"\x1b[C".to_vec(),
        },
        Key::Function(n) => format!("<F{n}>").into_bytes(),
    }
}

#[derive(Debug, Clone)]
struct BoundWirePane {
    pane_id: PaneId,
    registration: PaneRegistrationId,
    scope: Scope,
    bound_topology_revision: TopologyRevision,
    lease_fence: u64,
    delivered_sequence: u64,
}

/// Redacted transcript item for a single wire frame exchanged over `ft.terminal.v1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedWireTranscriptItem {
    pub direction: String,
    pub message_kind: String,
    pub frame_sha256_hex: String,
    pub redacted_input: Option<RedactedInputSummary>,
    pub outcome: String,
}

/// Bridges one client's pinned `ft.terminal.v1` `ServerSession` directly to a
/// [`PortableMuxCore`], tracking exact pane scopes, lease fences, delivery
/// watermarks, and redacted wire transcripts.
pub struct TerminalWireBridge {
    host_id: Id,
    client_id: ClientId,
    connection_generation: u64,
    server: ServerSession,
    bound_by_pane: BTreeMap<PaneId, BoundWirePane>,
    request_serial_by_id: BTreeMap<String, InputSerial>,
    next_input_serial: InputSerial,
    wire_transcript: Vec<RedactedWireTranscriptItem>,
}

impl TerminalWireBridge {
    pub fn new(
        host_id: &str,
        session_id: &str,
        asset_sha256: &str,
        client_id: ClientId,
        connection_generation: u64,
    ) -> Result<Self, MuxCoreError> {
        let host = Id::new(host_id).map_err(map_wire_err)?;
        let session = Id::new(session_id).map_err(map_wire_err)?;
        let asset = WireSha256::new(asset_sha256).map_err(map_wire_err)?;
        let supported = default_supported_capabilities()?;
        let server =
            ServerSession::new(host.clone(), session, asset, supported).map_err(map_wire_err)?;
        Ok(Self {
            host_id: host,
            client_id,
            connection_generation,
            server,
            bound_by_pane: BTreeMap::new(),
            request_serial_by_id: BTreeMap::new(),
            next_input_serial: 1,
            wire_transcript: Vec::new(),
        })
    }

    pub fn negotiate_hello(&mut self, hello_bytes: &[u8]) -> Result<Vec<u8>, MuxCoreError> {
        self.record_wire_frame("client_to_server", "hello", hello_bytes, None, "received");
        let welcome = self.server.negotiate(hello_bytes).map_err(map_wire_err)?;
        self.record_wire_frame("server_to_client", "welcome", &welcome, None, "negotiated");
        Ok(welcome)
    }

    #[must_use]
    pub fn wire_transcript(&self) -> &[RedactedWireTranscriptItem] {
        &self.wire_transcript
    }

    pub fn wire_transcript_digest_hex(&self) -> Result<String, MuxCoreError> {
        let bytes = serde_json::to_vec(&self.wire_transcript).map_err(|err| {
            MuxCoreError::PersistenceFailure {
                detail: format!("serialize wire transcript: {err}"),
            }
        })?;
        Ok(hex::encode(Sha256::digest(&bytes)))
    }

    #[must_use]
    pub fn bound_scope(&self, pane_id: PaneId) -> Option<&Scope> {
        self.bound_by_pane.get(&pane_id).map(|b| &b.scope)
    }

    /// Bind a live pane in the wire session and grant an initial control lease,
    /// returning the encoded `Subscribed` + `LeaseState(Granted)` server frames.
    pub fn bind_pane_and_grant_lease<C, P, S, A, R>(
        &mut self,
        core: &mut PortableMuxCore<C, P, S, A, R>,
        pane_id: PaneId,
        request_id: &str,
        lease_request_id: &str,
        lease_fence: u64,
    ) -> Result<(Scope, Vec<u8>, Vec<u8>), MuxCoreError>
    where
        C: ClockPort,
        P: PtyPort,
        S: PersistencePort,
        A: AuthorizationPort,
        R: RendererPort,
    {
        let pane = core
            .pane(pane_id)
            .ok_or(MuxCoreError::PaneNotFound { pane_id })?
            .clone();
        let rev = core.topology_revision();
        let scope = Scope {
            identity: PaneIdentity {
                host: self.host_id.clone(),
                pane: Id::new(&format!("pane-{pane_id}")).map_err(map_wire_err)?,
                incarnation: Id::new(&pane.registration_id.to_hex()).map_err(map_wire_err)?,
            },
            epoch: WireU64(rev),
        };
        let wire_dims = to_wire_dimensions(pane.dimensions);
        let initial_seq = pane.render_state_sequence;

        self.server
            .bind_scope(scope.clone(), wire_dims.clone(), WireU64(initial_seq))
            .map_err(map_wire_err)?;
        self.server
            .record_lease(&scope, WireU64(lease_fence), true)
            .map_err(map_wire_err)?;

        let subscribed = self
            .server
            .encode_response(ServerMessage::Subscribed(Subscribed {
                scope: scope.clone(),
                request_id: Id::new(request_id).map_err(map_wire_err)?,
                sequence: WireU64(initial_seq),
                dimensions: wire_dims,
            }))
            .map_err(map_wire_err)?;
        self.record_wire_frame("server_to_client", "subscribed", &subscribed, None, "bound");

        let lease = self
            .server
            .encode_response(ServerMessage::LeaseState(LeaseState {
                scope: scope.clone(),
                request_id: Id::new(lease_request_id).map_err(map_wire_err)?,
                disposition: LeaseDisposition::Granted,
                fence: Some(WireU64(lease_fence)),
                ttl_ms: 30_000,
            }))
            .map_err(map_wire_err)?;
        self.record_wire_frame("server_to_client", "lease_state", &lease, None, "granted");

        self.bound_by_pane.insert(
            pane_id,
            BoundWirePane {
                pane_id,
                registration: pane.registration_id,
                scope: scope.clone(),
                bound_topology_revision: rev,
                lease_fence,
                delivered_sequence: initial_seq,
            },
        );
        Ok((scope, subscribed, lease))
    }

    /// Record a delivered render sequence in the wire session so the client's
    /// subsequent `AppliedAck` is admitted on the wire.
    pub fn record_wire_delivery(
        &mut self,
        pane_id: PaneId,
        sequence: u64,
    ) -> Result<(), MuxCoreError> {
        let bound = self
            .bound_by_pane
            .get_mut(&pane_id)
            .ok_or(MuxCoreError::PaneNotFound { pane_id })?;
        let previous = bound.delivered_sequence;
        let next = sequence.max(previous);
        self.server
            .record_delivery(&bound.scope, WireU64(previous), WireU64(next))
            .map_err(map_wire_err)?;
        bound.delivered_sequence = next;
        Ok(())
    }

    /// Emit a `PaneEvent(Closed)` and retire the pane scope in `ServerSession`.
    pub fn emit_pane_closed(&mut self, pane_id: PaneId) -> Result<Vec<u8>, MuxCoreError> {
        let bound = self
            .bound_by_pane
            .remove(&pane_id)
            .ok_or(MuxCoreError::PaneNotFound { pane_id })?;
        let bytes = self
            .server
            .encode_response(ServerMessage::PaneEvent(PaneEvent {
                scope: bound.scope.clone(),
                event: PaneEventKind::Closed,
                title: None,
                dimensions: None,
            }))
            .map_err(map_wire_err)?;
        self.server
            .unbind_scope(&bound.scope)
            .map_err(map_wire_err)?;
        self.record_wire_frame("server_to_client", "pane_event", &bytes, None, "closed");
        Ok(bytes)
    }

    /// Decode and dispatch one pinned `ft.terminal.v1` client frame directly
    /// against `PortableMuxCore`, returning the encoded server response frame(s).
    pub fn handle_client_frame<C, P, S, A, R>(
        &mut self,
        core: &mut PortableMuxCore<C, P, S, A, R>,
        frame_bytes: &[u8],
    ) -> Result<Vec<Vec<u8>>, MuxCoreError>
    where
        C: ClockPort,
        P: PtyPort,
        S: PersistencePort,
        A: AuthorizationPort,
        R: RendererPort,
    {
        let decoded: ClientFrame = self
            .server
            .decode_request(frame_bytes)
            .map_err(map_wire_err)?;
        match decoded.message {
            ClientMessage::Key(req) => {
                let bytes = key_to_bytes(&req.key);
                let summary = RedactedInputSummary::from_bytes(&bytes);
                self.record_wire_frame(
                    "client_to_server",
                    "key",
                    frame_bytes,
                    Some(summary),
                    "decoded",
                );
                let resp = self.dispatch_input_mutation(core, req.effect, &bytes)?;
                Ok(vec![resp])
            }
            ClientMessage::Paste(req) => {
                let bytes = req.text.as_str().as_bytes().to_vec();
                let summary = RedactedInputSummary::from_bytes(&bytes);
                self.record_wire_frame(
                    "client_to_server",
                    "paste",
                    frame_bytes,
                    Some(summary),
                    "decoded",
                );
                let resp = self.dispatch_input_mutation(core, req.effect, &bytes)?;
                Ok(vec![resp])
            }
            ClientMessage::Resize(req) => {
                self.record_wire_frame("client_to_server", "resize", frame_bytes, None, "decoded");
                let Some(bound) = self.find_bound_by_scope(&req.effect.scope).cloned() else {
                    let err_bytes = self
                        .server
                        .encode_response(ServerMessage::ResizeReceipt(ResizeReceipt {
                            effect: req.effect,
                            disposition: ReceiptDisposition::Denied,
                            dimensions: None,
                            reason: Some(WireError::StaleScope),
                        }))
                        .map_err(map_wire_err)?;
                    self.record_wire_frame(
                        "server_to_client",
                        "resize_receipt",
                        &err_bytes,
                        None,
                        "denied_stale_scope",
                    );
                    return Ok(vec![err_bytes]);
                };
                let target_dims = from_wire_dimensions(req.dimensions.clone());
                let (disposition, dimensions, reason, label) = match core.resize_pane(
                    &self.client_id,
                    bound.pane_id,
                    bound.registration,
                    req.effect.scope.epoch.0,
                    target_dims,
                ) {
                    Ok(updated) => {
                        let wire_dims = to_wire_dimensions(updated.dimensions);
                        self.server
                            .update_dimensions(&bound.scope, wire_dims.clone())
                            .map_err(map_wire_err)?;
                        if let Some(entry) = self.bound_by_pane.get_mut(&bound.pane_id) {
                            entry.bound_topology_revision = core.topology_revision();
                        }
                        (
                            ReceiptDisposition::Accepted,
                            Some(wire_dims),
                            None,
                            "accepted",
                        )
                    }
                    Err(MuxCoreError::AuthorizationDenied { .. }) => (
                        ReceiptDisposition::Denied,
                        None,
                        Some(WireError::Denied),
                        "denied_auth",
                    ),
                    Err(
                        MuxCoreError::StaleTopologyRevision { .. }
                        | MuxCoreError::StalePaneRegistration { .. },
                    ) => (
                        ReceiptDisposition::Denied,
                        None,
                        Some(WireError::StaleScope),
                        "denied_stale_topology",
                    ),
                    Err(_) => (
                        ReceiptDisposition::Denied,
                        None,
                        Some(WireError::InvalidBounds),
                        "denied_error",
                    ),
                };
                let resp = self
                    .server
                    .encode_response(ServerMessage::ResizeReceipt(ResizeReceipt {
                        effect: req.effect,
                        disposition,
                        dimensions,
                        reason,
                    }))
                    .map_err(map_wire_err)?;
                self.record_wire_frame("server_to_client", "resize_receipt", &resp, None, label);
                Ok(vec![resp])
            }
            ClientMessage::AppliedAck(ack) => {
                self.record_wire_frame(
                    "client_to_server",
                    "applied_ack",
                    frame_bytes,
                    None,
                    "decoded",
                );
                let Some(bound) = self.find_bound_by_scope(&ack.scope).cloned() else {
                    let err_bytes = self
                        .server
                        .encode_response(ServerMessage::Error(ProtocolError {
                            request_id: None,
                            scope: Some(ack.scope),
                            code: WireError::StaleScope,
                        }))
                        .map_err(map_wire_err)?;
                    return Ok(vec![err_bytes]);
                };
                let settlement = RenderSettlement {
                    connection_generation: self.connection_generation,
                    pane_id: bound.pane_id,
                    pane_registration: bound.registration,
                    render_generation: self.connection_generation,
                    sequence: ack.sequence.0,
                    attempt: 1,
                    outcome: RenderSettlementOutcome::Applied {
                        applied_sequence: ack.sequence.0,
                    },
                };
                let _ = core.handle_render_settlement(&self.client_id, settlement);
                Ok(Vec::new())
            }
            ClientMessage::Resync(resync) => {
                self.record_wire_frame("client_to_server", "resync", frame_bytes, None, "decoded");
                let Some(bound) = self.find_bound_by_scope(&resync.scope).cloned() else {
                    let err_bytes = self
                        .server
                        .encode_response(ServerMessage::Error(ProtocolError {
                            request_id: None,
                            scope: Some(resync.scope),
                            code: WireError::StaleScope,
                        }))
                        .map_err(map_wire_err)?;
                    return Ok(vec![err_bytes]);
                };
                let nack_reason = match resync.reason {
                    ResyncReason::Gap => RenderNackReason::DetectedGap,
                    ResyncReason::EpochChanged
                    | ResyncReason::BaselineMissing
                    | ResyncReason::SnapshotRejected
                    | ResyncReason::Trimmed => RenderNackReason::BaseMismatch,
                };
                let settlement = RenderSettlement {
                    connection_generation: self.connection_generation,
                    pane_id: bound.pane_id,
                    pane_registration: bound.registration,
                    render_generation: self.connection_generation,
                    sequence: bound.delivered_sequence,
                    attempt: 1,
                    outcome: RenderSettlementOutcome::Nack {
                        reason: nack_reason,
                        observed_sequence: Some(resync.last_applied.0),
                    },
                };
                let _ = core.handle_render_settlement(&self.client_id, settlement);
                let resp = self
                    .server
                    .encode_response(ServerMessage::ResyncRequired(Resync {
                        scope: bound.scope,
                        last_applied: resync.last_applied,
                        reason: resync.reason,
                    }))
                    .map_err(map_wire_err)?;
                self.record_wire_frame(
                    "server_to_client",
                    "resync_required",
                    &resp,
                    None,
                    "resync_scheduled",
                );
                Ok(vec![resp])
            }
            ClientMessage::Ping(ping) => {
                let resp = self
                    .server
                    .encode_response(ServerMessage::Pong(ping))
                    .map_err(map_wire_err)?;
                self.record_wire_frame("server_to_client", "pong", &resp, None, "pong");
                Ok(vec![resp])
            }
            _ => Ok(Vec::new()),
        }
    }

    fn dispatch_input_mutation<C, P, S, A, R>(
        &mut self,
        core: &mut PortableMuxCore<C, P, S, A, R>,
        effect: frankenterm_terminal_wire::Mutation,
        bytes: &[u8],
    ) -> Result<Vec<u8>, MuxCoreError>
    where
        C: ClockPort,
        P: PtyPort,
        S: PersistencePort,
        A: AuthorizationPort,
        R: RendererPort,
    {
        let Some(bound) = self.find_bound_by_scope(&effect.scope).cloned() else {
            let resp = self
                .server
                .encode_response(ServerMessage::InputReceipt(InputReceipt {
                    effect,
                    disposition: ReceiptDisposition::Denied,
                    input_serial: None,
                    reason: Some(WireError::StaleScope),
                }))
                .map_err(map_wire_err)?;
            self.record_wire_frame(
                "server_to_client",
                "input_receipt",
                &resp,
                None,
                "denied_stale_scope",
            );
            return Ok(resp);
        };
        if effect.lease_fence.0 != bound.lease_fence {
            let resp = self
                .server
                .encode_response(ServerMessage::InputReceipt(InputReceipt {
                    effect,
                    disposition: ReceiptDisposition::Denied,
                    input_serial: None,
                    reason: Some(WireError::StaleLease),
                }))
                .map_err(map_wire_err)?;
            self.record_wire_frame(
                "server_to_client",
                "input_receipt",
                &resp,
                None,
                "denied_stale_lease",
            );
            return Ok(resp);
        }

        let req_id_key = effect.request_id.as_str().to_owned();
        let serial = if let Some(&existing) = self.request_serial_by_id.get(&req_id_key) {
            existing
        } else {
            let allocated = self.next_input_serial;
            self.next_input_serial = self.next_input_serial.saturating_add(1);
            self.request_serial_by_id.insert(req_id_key, allocated);
            allocated
        };

        let result = core.send_input(InputWriteRequest {
            client_id: self.client_id.clone(),
            pane_id: bound.pane_id,
            pane_registration: bound.registration,
            expected_topology_revision: effect.scope.epoch.0,
            input_serial: serial,
            payload: bytes,
        });

        let (disposition, wire_serial, reason, label) = match result {
            Ok(receipt) => match receipt.disposition {
                InputWriteDisposition::DurableFull { .. }
                | InputWriteDisposition::DurablePrefix { .. }
                | InputWriteDisposition::DuplicateApplied { .. } => (
                    ReceiptDisposition::Accepted,
                    Some(WireU64(serial)),
                    None,
                    "accepted",
                ),
                InputWriteDisposition::Unresolved { .. } => (
                    ReceiptDisposition::Indeterminate,
                    Some(WireU64(serial)),
                    Some(WireError::Indeterminate),
                    "indeterminate",
                ),
                InputWriteDisposition::KnownNotApplied => (
                    ReceiptDisposition::Denied,
                    Some(WireU64(serial)),
                    Some(WireError::Unavailable),
                    "known_not_applied",
                ),
            },
            Err(MuxCoreError::AuthorizationDenied { .. }) => (
                ReceiptDisposition::Denied,
                None,
                Some(WireError::Denied),
                "denied_auth",
            ),
            Err(
                MuxCoreError::StaleTopologyRevision { .. }
                | MuxCoreError::StalePaneRegistration { .. },
            ) => (
                ReceiptDisposition::Denied,
                None,
                Some(WireError::StaleScope),
                "denied_stale_topology",
            ),
            Err(MuxCoreError::PaneNotLive { .. }) => (
                ReceiptDisposition::Denied,
                None,
                Some(WireError::Unavailable),
                "denied_not_live",
            ),
            Err(_) => (
                ReceiptDisposition::Denied,
                None,
                Some(WireError::InvalidState),
                "denied_error",
            ),
        };

        let resp = self
            .server
            .encode_response(ServerMessage::InputReceipt(InputReceipt {
                effect,
                disposition,
                input_serial: wire_serial,
                reason,
            }))
            .map_err(map_wire_err)?;
        self.record_wire_frame("server_to_client", "input_receipt", &resp, None, label);
        Ok(resp)
    }

    fn find_bound_by_scope(&self, scope: &Scope) -> Option<&BoundWirePane> {
        self.bound_by_pane
            .values()
            .find(|bound| bound.scope == *scope)
    }

    fn record_wire_frame(
        &mut self,
        direction: &str,
        message_kind: &str,
        frame_bytes: &[u8],
        redacted_input: Option<RedactedInputSummary>,
        outcome: &str,
    ) {
        self.wire_transcript.push(RedactedWireTranscriptItem {
            direction: direction.to_owned(),
            message_kind: message_kind.to_owned(),
            frame_sha256_hex: hex::encode(Sha256::digest(frame_bytes)),
            redacted_input,
            outcome: outcome.to_owned(),
        });
    }
}
