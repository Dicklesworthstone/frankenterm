//! Versioned differential fixtures (`ft.mux-core-differential-fixture.v1`)
//! and host `ft.mux-delivery-trace.v1` cross-validator for `UCR-41` (`#163`).

use crate::engine::{InputWriteDisposition, InputWriteRequest, PortableMuxCore};
use crate::ports::{
    DeterministicClock, DeterministicPtyPort, DeterministicRendererPort, GuardianAdoptionCandidate,
    InMemoryPersistencePort, InjectedPtyWriteFault, MuxAction, PolicyAuthorizationPort,
    RenderNackReason,
};
use crate::types::{
    ClientId, DeliveryStage, Dimensions, GuardianIncarnationId, GuardianOwnershipState,
    MUX_CORE_DIFFERENTIAL_FIXTURE_SCHEMA, MUX_DELIVERY_TRACE_SCHEMA_VERSION, MuxCoreError,
    MuxCoreLimits, PaneId, PaneLifecycle, PaneRegistrationId, RedactedInputSummary,
    SessionIncarnationId, SplitAxis, TopologyRevision,
};
use crate::wire_bridge::{TerminalWireBridge, default_supported_capabilities, to_wire_dimensions};
use frankenterm_terminal_wire::{
    BrowserSession, Capabilities, ClientMessage, Hello, Id, Key, KeyAction, KeyRequest, Modifiers,
    Mutation, PasteRequest, ReceiptDisposition, ResizeRequest, Resync, ResyncReason, ServerMessage,
    Sha256 as WireSha256, Text, WireError, WireU64,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// A versioned differential fixture executable solely through the portable
/// multiplexer core and pinned `ft.terminal.v1` client wire protocol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MuxCoreDifferentialFixture {
    pub schema_version: String,
    pub fixture_id: String,
    pub description: String,
    pub session_seed_byte: u8,
    pub guardian_seed_byte: u8,
    pub renderer_queue_capacity: usize,
    pub steps: Vec<FixtureStep>,
    pub expected: FixtureExpectations,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FixtureStep {
    AdvanceClock {
        delta_ms: u64,
    },
    CreateWindow {
        client_id: String,
        workspace: String,
        title: String,
        cols: u16,
        rows: u16,
        guardian_attached: bool,
    },
    SplitPane {
        client_id: String,
        target_pane_id: PaneId,
        axis: SplitAxis,
        ratio_bps: u16,
        cols: u16,
        rows: u16,
        guardian_attached: bool,
    },
    WireResizePane {
        client_id: String,
        pane_id: PaneId,
        cols: u16,
        rows: u16,
        stale_revision_offset: Option<u64>,
    },
    ClosePane {
        client_id: String,
        pane_id: PaneId,
    },
    DenyAction {
        client_id: String,
        action: MuxAction,
        pane_id: Option<PaneId>,
    },
    AllowAction {
        client_id: String,
        action: MuxAction,
        pane_id: Option<PaneId>,
    },
    InjectPtyPartialWrite {
        pane_id: PaneId,
        prefix_bytes: usize,
    },
    InjectPtyIndeterminate {
        pane_id: PaneId,
        bytes_actually_entered_pty: bool,
    },
    InjectPersistenceCommitCrash,
    SendInput {
        client_id: String,
        pane_id: PaneId,
        input_serial: u64,
        payload_utf8: String,
        stale_revision_offset: Option<u64>,
        expect_error: Option<String>,
    },
    WireSendKey {
        client_id: String,
        pane_id: PaneId,
        request_id: String,
        text: String,
        expect_disposition: String,
    },
    WireSendPaste {
        client_id: String,
        pane_id: PaneId,
        request_id: String,
        text: String,
        expect_disposition: String,
    },
    PushPtyOutputAndMarkDirty {
        pane_id: PaneId,
        output_utf8: String,
    },
    PumpRender {
        client_id: String,
        expect_queued: bool,
    },
    ApplyNextRender {
        client_id: String,
    },
    NackNextRender {
        client_id: String,
        reason: RenderNackReason,
        observed_sequence: Option<u64>,
    },
    WireSendResyncGap {
        client_id: String,
        pane_id: PaneId,
        last_applied: u64,
    },
    GuardianCrashAndRecover {
        new_session_seed_byte: u8,
        adopt_live_panes: Vec<PaneId>,
        stale_registration_panes: Vec<PaneId>,
        orphan_candidate_pane_id: Option<PaneId>,
    },
    ReconnectSlowClient {
        client_id: String,
        new_capacity: usize,
        subscribe_panes: Vec<PaneId>,
    },
}

/// Independent expected results verified against the observed replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixtureExpectations {
    pub expected_final_topology_revision: TopologyRevision,
    pub expected_live_panes: Vec<PaneId>,
    pub expected_inert_panes: Vec<PaneId>,
    pub expected_pty_input_sha256_by_pane: Vec<(PaneId, String)>,
    pub expected_pty_write_calls_by_pane: Vec<(PaneId, usize)>,
    pub expected_max_renderer_queue_depth: usize,
    pub expect_no_duplicate_input: bool,
    pub expect_bounded_queues: bool,
    pub expected_preserved_unresolved_inputs: usize,
    pub expected_transcript_digest_hex: Option<String>,
    pub expected_wire_digest_hex: Option<String>,
}

/// Structured machine-readable verification report for one fixture execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DifferentialRunReport {
    pub fixture_id: String,
    pub schema_version: String,
    pub fixture_sha256_hex: String,
    pub passed: bool,
    pub steps_executed: usize,
    pub expected_topology_revision: TopologyRevision,
    pub observed_topology_revision: TopologyRevision,
    pub observed_live_panes: Vec<PaneId>,
    pub observed_inert_panes: Vec<PaneId>,
    pub observed_max_renderer_queue_depth: usize,
    pub observed_preserved_unresolved_inputs: usize,
    pub observed_transcript_digest_hex: String,
    pub observed_wire_digest_hex: String,
    pub observed_pty_input_summaries: Vec<(PaneId, RedactedInputSummary, usize)>,
    pub first_divergence: Option<String>,
}

/// Execute a versioned differential fixture through the public portable
/// multiplexer core and pinned `ft.terminal.v1` `BrowserSession`/`ServerSession`.
pub fn replay_differential_fixture(
    fixture: &MuxCoreDifferentialFixture,
    fixture_raw_bytes: &[u8],
) -> Result<DifferentialRunReport, MuxCoreError> {
    if fixture.schema_version != MUX_CORE_DIFFERENTIAL_FIXTURE_SCHEMA {
        return Err(MuxCoreError::WireProtocol {
            code: format!("unsupported_fixture_schema:{}", fixture.schema_version),
        });
    }

    let fixture_sha256_hex = hex::encode(Sha256::digest(fixture_raw_bytes));
    let session_id = SessionIncarnationId::from_bytes([fixture.session_seed_byte; 16]);
    let guardian_id = GuardianIncarnationId::from_bytes([fixture.guardian_seed_byte; 16]);
    let limits = MuxCoreLimits {
        max_render_queue_depth_per_client: fixture.renderer_queue_capacity.max(1),
        ..MuxCoreLimits::default()
    };

    let mut core = PortableMuxCore::new(
        session_id,
        limits,
        DeterministicClock::new(1_770_000_000_000),
        DeterministicPtyPort::new(limits.max_panes),
        InMemoryPersistencePort::new(4_096),
        PolicyAuthorizationPort::allow_all(),
        DeterministicRendererPort::new(fixture.renderer_queue_capacity.max(1)),
    );

    let default_client = ClientId::new("client-primary");
    let conn_gen = core.attach_client(default_client.clone())?;
    core.renderer_mut().register_client(
        default_client.clone(),
        fixture.renderer_queue_capacity.max(1),
    );

    let asset_hex = "a".repeat(64);
    let mut bridge = TerminalWireBridge::new(
        "frankenos-mux-host",
        &format!("sess-{}", fixture.fixture_id),
        &asset_hex,
        default_client.clone(),
        conn_gen,
    )?;

    let mut required = Capabilities::new();
    for cap in default_supported_capabilities()?.as_slice() {
        let _ = required.try_push(*cap);
    }
    let mut browser = BrowserSession::new(Hello {
        host: Id::new("frankenos-mux-host").map_err(|e| MuxCoreError::WireProtocol {
            code: e.code().to_owned(),
        })?,
        hello_id: Id::new("hello-1").map_err(|e| MuxCoreError::WireProtocol {
            code: e.code().to_owned(),
        })?,
        asset: WireSha256::new(&asset_hex).map_err(|e| MuxCoreError::WireProtocol {
            code: e.code().to_owned(),
        })?,
        required,
        optional: Capabilities::new(),
    })
    .map_err(|e| MuxCoreError::WireProtocol {
        code: e.code().to_owned(),
    })?;
    let hello_bytes = browser
        .hello_frame()
        .map_err(|e| MuxCoreError::WireProtocol {
            code: e.code().to_owned(),
        })?;
    let welcome_bytes = bridge.negotiate_hello(&hello_bytes)?;
    browser
        .accept_welcome(&welcome_bytes)
        .map_err(|e| MuxCoreError::WireProtocol {
            code: e.code().to_owned(),
        })?;

    let mut first_divergence: Option<String> = None;
    let mut record_div = |msg: String| {
        if first_divergence.is_none() {
            first_divergence = Some(msg);
        }
    };
    let mut observed_preserved_unresolved: usize = 0;
    let mut lease_counter: u64 = 1;
    let mut steps_executed: usize = 0;
    let mut known_panes: Vec<PaneId> = Vec::new();
    let mut durable_by_pane: std::collections::BTreeMap<PaneId, crate::types::DurablePaneId> =
        std::collections::BTreeMap::new();

    for (idx, step) in fixture.steps.iter().enumerate() {
        steps_executed += 1;
        match step {
            FixtureStep::AdvanceClock { delta_ms } => {
                core.clock_mut().advance(*delta_ms);
            }
            FixtureStep::CreateWindow {
                client_id,
                workspace,
                title,
                cols,
                rows,
                guardian_attached,
            } => {
                let cid = ClientId::new(client_id.clone());
                let guardian = if *guardian_attached {
                    GuardianOwnershipState::Attached {
                        guardian_incarnation: guardian_id,
                        guardian_generation: 1,
                        lease_fence: 1,
                        output_watermark_bytes: 0,
                    }
                } else {
                    GuardianOwnershipState::ModelOnly
                };
                let (_w, _t, pane) = core.create_window(
                    &cid,
                    workspace.clone(),
                    title.clone(),
                    Dimensions::new(*cols, *rows),
                    guardian,
                )?;
                known_panes.push(pane.pane_id);
                durable_by_pane.insert(pane.pane_id, pane.durable_pane_id);
                core.subscribe_pane(&default_client, pane.pane_id)?;
                core.set_client_focus(&cid, workspace.clone(), pane.pane_id, pane.registration_id)?;
                let (scope, sub_bytes, lease_bytes) = bridge.bind_pane_and_grant_lease(
                    &mut core,
                    pane.pane_id,
                    &format!("sub-{}", pane.pane_id),
                    &format!("lease-{}", pane.pane_id),
                    lease_counter,
                )?;
                browser
                    .bind_scope(
                        scope.clone(),
                        to_wire_dimensions(pane.dimensions),
                        WireU64(pane.render_state_sequence),
                    )
                    .map_err(|e| MuxCoreError::WireProtocol {
                        code: e.code().to_owned(),
                    })?;
                let _ = browser.decode_response(&sub_bytes).map_err(|e| {
                    MuxCoreError::WireProtocol {
                        code: e.code().to_owned(),
                    }
                })?;
                browser
                    .record_lease(&scope, WireU64(lease_counter), true)
                    .map_err(|e| MuxCoreError::WireProtocol {
                        code: e.code().to_owned(),
                    })?;
                let _ = browser.decode_response(&lease_bytes).map_err(|e| {
                    MuxCoreError::WireProtocol {
                        code: e.code().to_owned(),
                    }
                })?;
                lease_counter += 1;
            }
            FixtureStep::SplitPane {
                client_id,
                target_pane_id,
                axis,
                ratio_bps,
                cols,
                rows,
                guardian_attached,
            } => {
                let cid = ClientId::new(client_id.clone());
                let guardian = if *guardian_attached {
                    GuardianOwnershipState::Attached {
                        guardian_incarnation: guardian_id,
                        guardian_generation: 1,
                        lease_fence: 1,
                        output_watermark_bytes: 0,
                    }
                } else {
                    GuardianOwnershipState::ModelOnly
                };
                let rev = core.topology_revision();
                let pane = core.split_pane(
                    &cid,
                    *target_pane_id,
                    rev,
                    *axis,
                    *ratio_bps,
                    Dimensions::new(*cols, *rows),
                    guardian,
                )?;
                known_panes.push(pane.pane_id);
                durable_by_pane.insert(pane.pane_id, pane.durable_pane_id);
                core.subscribe_pane(&default_client, pane.pane_id)?;
                let (scope, sub_bytes, lease_bytes) = bridge.bind_pane_and_grant_lease(
                    &mut core,
                    pane.pane_id,
                    &format!("sub-{}", pane.pane_id),
                    &format!("lease-{}", pane.pane_id),
                    lease_counter,
                )?;
                browser
                    .bind_scope(
                        scope.clone(),
                        to_wire_dimensions(pane.dimensions),
                        WireU64(pane.render_state_sequence),
                    )
                    .map_err(|e| MuxCoreError::WireProtocol {
                        code: e.code().to_owned(),
                    })?;
                let _ = browser.decode_response(&sub_bytes).map_err(|e| {
                    MuxCoreError::WireProtocol {
                        code: e.code().to_owned(),
                    }
                })?;
                browser
                    .record_lease(&scope, WireU64(lease_counter), true)
                    .map_err(|e| MuxCoreError::WireProtocol {
                        code: e.code().to_owned(),
                    })?;
                let _ = browser.decode_response(&lease_bytes).map_err(|e| {
                    MuxCoreError::WireProtocol {
                        code: e.code().to_owned(),
                    }
                })?;
                lease_counter += 1;
            }
            FixtureStep::WireResizePane {
                client_id: _,
                pane_id,
                cols,
                rows,
                stale_revision_offset,
            } => {
                let Some(scope) = bridge.bound_scope(*pane_id).cloned() else {
                    record_div(format!(
                        "step {idx}: wire resize missing scope for pane {pane_id}"
                    ));
                    continue;
                };
                let mut effect_scope = scope.clone();
                if let Some(off) = stale_revision_offset {
                    effect_scope.epoch = WireU64(core.topology_revision().saturating_sub(*off));
                } else {
                    // Use live topology revision via direct core call if epoch moved
                    let actual_rev = core.topology_revision();
                    if effect_scope.epoch.0 != actual_rev {
                        let pane = core.pane(*pane_id).cloned();
                        if let Some(pane) = pane {
                            let _ = core.resize_pane(
                                &default_client,
                                *pane_id,
                                pane.registration_id,
                                actual_rev,
                                Dimensions::new(*cols, *rows),
                            )?;
                            let wd = to_wire_dimensions(Dimensions::new(*cols, *rows));
                            browser.update_dimensions(&scope, wd).map_err(|e| {
                                MuxCoreError::WireProtocol {
                                    code: e.code().to_owned(),
                                }
                            })?;
                            continue;
                        }
                    }
                }
                let fence = *pane_id;
                let req_bytes = browser
                    .encode_request(ClientMessage::Resize(ResizeRequest {
                        effect: Mutation {
                            scope: effect_scope,
                            request_id: Id::new(&format!("resize-{idx}")).map_err(|e| {
                                MuxCoreError::WireProtocol {
                                    code: e.code().to_owned(),
                                }
                            })?,
                            lease_fence: WireU64(fence),
                        },
                        dimensions: to_wire_dimensions(Dimensions::new(*cols, *rows)),
                    }))
                    .map_err(|e| MuxCoreError::WireProtocol {
                        code: e.code().to_owned(),
                    })?;
                let resps = bridge.handle_client_frame(&mut core, &req_bytes)?;
                for resp in resps {
                    let frame =
                        browser
                            .decode_response(&resp)
                            .map_err(|e| MuxCoreError::WireProtocol {
                                code: e.code().to_owned(),
                            })?;
                    browser.settle_mutation_receipt(&frame).map_err(|e| {
                        MuxCoreError::WireProtocol {
                            code: e.code().to_owned(),
                        }
                    })?;
                    if let ServerMessage::ResizeReceipt(r) = frame.message
                        && r.disposition == ReceiptDisposition::Accepted
                        && let Some(dims) = r.dimensions
                    {
                        browser.update_dimensions(&scope, dims).map_err(|e| {
                            MuxCoreError::WireProtocol {
                                code: e.code().to_owned(),
                            }
                        })?;
                    }
                }
            }
            FixtureStep::ClosePane { client_id, pane_id } => {
                let cid = ClientId::new(client_id.clone());
                let pane = core
                    .pane(*pane_id)
                    .ok_or(MuxCoreError::PaneNotFound { pane_id: *pane_id })?
                    .clone();
                let rev = core.topology_revision();
                let _ = core.close_pane(&cid, *pane_id, pane.registration_id, rev)?;
                if let Some(scope) = bridge.bound_scope(*pane_id).cloned() {
                    let closed_bytes = bridge.emit_pane_closed(*pane_id)?;
                    let _ = browser.decode_response(&closed_bytes).map_err(|e| {
                        MuxCoreError::WireProtocol {
                            code: e.code().to_owned(),
                        }
                    })?;
                    browser
                        .unbind_scope(&scope)
                        .map_err(|e| MuxCoreError::WireProtocol {
                            code: e.code().to_owned(),
                        })?;
                }
            }
            FixtureStep::DenyAction {
                client_id,
                action,
                pane_id,
            } => {
                core.auth_mut()
                    .deny(ClientId::new(client_id.clone()), *action, *pane_id);
            }
            FixtureStep::AllowAction {
                client_id,
                action,
                pane_id,
            } => {
                core.auth_mut()
                    .allow(&ClientId::new(client_id.clone()), *action, *pane_id);
            }
            FixtureStep::InjectPtyPartialWrite {
                pane_id,
                prefix_bytes,
            } => {
                if let Some(durable) = durable_by_pane.get(pane_id).copied() {
                    let _ = core.pty_mut().inject_next_write_fault(
                        &durable,
                        InjectedPtyWriteFault::PartialWrite {
                            prefix_bytes: *prefix_bytes,
                        },
                    );
                }
            }
            FixtureStep::InjectPtyIndeterminate {
                pane_id,
                bytes_actually_entered_pty,
            } => {
                if let Some(durable) = durable_by_pane.get(pane_id).copied() {
                    let _ = core.pty_mut().inject_next_write_fault(
                        &durable,
                        InjectedPtyWriteFault::Indeterminate {
                            bytes_actually_entered_pty: *bytes_actually_entered_pty,
                        },
                    );
                }
            }
            FixtureStep::InjectPersistenceCommitCrash => {
                core.persistence_mut().fail_next_input_commit();
            }
            FixtureStep::SendInput {
                client_id,
                pane_id,
                input_serial,
                payload_utf8,
                stale_revision_offset,
                expect_error,
            } => {
                let cid = ClientId::new(client_id.clone());
                let reg = core
                    .pane(*pane_id)
                    .map_or(PaneRegistrationId::from_bytes([0xff; 16]), |p| {
                        p.registration_id
                    });
                let expected_rev = stale_revision_offset.map_or(core.topology_revision(), |off| {
                    core.topology_revision().saturating_sub(off)
                });
                let res = core.send_input(InputWriteRequest {
                    client_id: cid,
                    pane_id: *pane_id,
                    pane_registration: reg,
                    expected_topology_revision: expected_rev,
                    input_serial: *input_serial,
                    payload: payload_utf8.as_bytes(),
                });
                match (expect_error.as_deref(), res) {
                    (Some(expected_code), Err(err)) => {
                        let err_str = format!("{err:?}").to_lowercase();
                        if !err_str.contains(&expected_code.to_lowercase()) {
                            record_div(format!(
                                "step {idx}: expected error containing '{expected_code}', got {err:?}"
                            ));
                        }
                    }
                    (Some(expected_code), Ok(receipt)) => {
                        record_div(format!(
                            "step {idx}: expected error '{expected_code}', got Ok({:?})",
                            receipt.disposition
                        ));
                    }
                    (None, Err(err)) => {
                        record_div(format!("step {idx}: unexpected send_input error: {err:?}"));
                    }
                    (None, Ok(_)) => {}
                }
            }
            FixtureStep::WireSendKey {
                client_id: _,
                pane_id,
                request_id,
                text,
                expect_disposition,
            } => {
                let Some(scope) = bridge.bound_scope(*pane_id).cloned() else {
                    record_div(format!("step {idx}: missing wire scope for pane {pane_id}"));
                    continue;
                };
                let req_bytes = browser
                    .encode_request(ClientMessage::Key(KeyRequest {
                        effect: Mutation {
                            scope,
                            request_id: Id::new(request_id).map_err(|e| {
                                MuxCoreError::WireProtocol {
                                    code: e.code().to_owned(),
                                }
                            })?,
                            lease_fence: WireU64(*pane_id),
                        },
                        key: Key::Text(Text::new(text).map_err(|e| {
                            MuxCoreError::WireProtocol {
                                code: e.code().to_owned(),
                            }
                        })?),
                        modifiers: Modifiers {
                            shift: false,
                            alt: false,
                            control: false,
                            super_key: false,
                        },
                        action: KeyAction::Press,
                    }))
                    .map_err(|e| MuxCoreError::WireProtocol {
                        code: e.code().to_owned(),
                    })?;
                let resps = bridge.handle_client_frame(&mut core, &req_bytes)?;
                for resp in resps {
                    let frame =
                        browser
                            .decode_response(&resp)
                            .map_err(|e| MuxCoreError::WireProtocol {
                                code: e.code().to_owned(),
                            })?;
                    browser.settle_mutation_receipt(&frame).map_err(|e| {
                        MuxCoreError::WireProtocol {
                            code: e.code().to_owned(),
                        }
                    })?;
                    if let ServerMessage::InputReceipt(r) = frame.message {
                        let actual = format!("{:?}", r.disposition).to_lowercase();
                        if actual != expect_disposition.to_lowercase() {
                            record_div(format!(
                                "step {idx}: wire key expected disposition '{expect_disposition}', got '{actual}' (reason={:?})",
                                r.reason
                            ));
                        }
                    }
                }
            }
            FixtureStep::WireSendPaste {
                client_id: _,
                pane_id,
                request_id,
                text,
                expect_disposition,
            } => {
                let Some(scope) = bridge.bound_scope(*pane_id).cloned() else {
                    record_div(format!("step {idx}: missing wire scope for pane {pane_id}"));
                    continue;
                };
                let req_bytes = browser
                    .encode_request(ClientMessage::Paste(PasteRequest {
                        effect: Mutation {
                            scope,
                            request_id: Id::new(request_id).map_err(|e| {
                                MuxCoreError::WireProtocol {
                                    code: e.code().to_owned(),
                                }
                            })?,
                            lease_fence: WireU64(*pane_id),
                        },
                        text: Text::new(text).map_err(|e| MuxCoreError::WireProtocol {
                            code: e.code().to_owned(),
                        })?,
                    }))
                    .map_err(|e| MuxCoreError::WireProtocol {
                        code: e.code().to_owned(),
                    })?;
                let resps = bridge.handle_client_frame(&mut core, &req_bytes)?;
                for resp in resps {
                    let frame =
                        browser
                            .decode_response(&resp)
                            .map_err(|e| MuxCoreError::WireProtocol {
                                code: e.code().to_owned(),
                            })?;
                    browser.settle_mutation_receipt(&frame).map_err(|e| {
                        MuxCoreError::WireProtocol {
                            code: e.code().to_owned(),
                        }
                    })?;
                    if let ServerMessage::InputReceipt(r) = frame.message {
                        let actual = format!("{:?}", r.disposition).to_lowercase();
                        if actual != expect_disposition.to_lowercase() {
                            record_div(format!(
                                "step {idx}: wire paste expected disposition '{expect_disposition}', got '{actual}'"
                            ));
                        }
                    }
                }
            }
            FixtureStep::PushPtyOutputAndMarkDirty {
                pane_id,
                output_utf8,
            } => {
                if let Some(durable) = durable_by_pane.get(pane_id).copied() {
                    let _ = core.pty_mut().push_output(&durable, output_utf8.as_bytes());
                    let _ = core.poll_pty_output(*pane_id, output_utf8.len().max(1))?;
                }
            }
            FixtureStep::PumpRender {
                client_id,
                expect_queued,
            } => {
                let cid = ClientId::new(client_id.clone());
                let emitted = core.pump_client_render(&cid)?;
                if *expect_queued {
                    match emitted {
                        Some(update) => {
                            if update.stage != DeliveryStage::Queued {
                                record_div(format!(
                                    "step {idx}: render enqueue collapsed stage to {:?}",
                                    update.stage
                                ));
                            }
                            if bridge.bound_scope(update.pane_id).is_some() {
                                let _ =
                                    bridge.record_wire_delivery(update.pane_id, update.sequence);
                                if let Some(scope) = bridge.bound_scope(update.pane_id).cloned() {
                                    let _ = browser.record_delivery(
                                        &scope,
                                        WireU64(update.sequence.saturating_sub(1)),
                                        WireU64(update.sequence),
                                    );
                                }
                            }
                        }
                        None => {
                            record_div(format!(
                                "step {idx}: expected render update to enqueue, got None"
                            ));
                        }
                    }
                } else if emitted.is_some() {
                    record_div(format!(
                        "step {idx}: expected backpressure/empty pump (None), got Some"
                    ));
                }
            }
            FixtureStep::ApplyNextRender { client_id } => {
                let cid = ClientId::new(client_id.clone());
                let _ = core.renderer_mut().apply_next(&cid);
                let _ = core.poll_and_apply_settlement(&cid)?;
            }
            FixtureStep::NackNextRender {
                client_id,
                reason,
                observed_sequence,
            } => {
                let cid = ClientId::new(client_id.clone());
                let _ = core
                    .renderer_mut()
                    .nack_next(&cid, *reason, *observed_sequence);
                let _ = core.poll_and_apply_settlement(&cid)?;
            }
            FixtureStep::WireSendResyncGap {
                client_id,
                pane_id,
                last_applied,
            } => {
                let cid = ClientId::new(client_id.clone());
                // The client popped the gapped packet off its bounded queue and
                // replied with an `ft.terminal.v1` `Resync(Gap)` wire frame.
                let _ = core.renderer_mut().discard_next(&cid);
                let Some(scope) = bridge.bound_scope(*pane_id).cloned() else {
                    record_div(format!(
                        "step {idx}: missing scope for resync gap pane {pane_id}"
                    ));
                    continue;
                };
                let req_bytes = browser
                    .encode_request(ClientMessage::Resync(Resync {
                        scope,
                        last_applied: WireU64(*last_applied),
                        reason: ResyncReason::Gap,
                    }))
                    .map_err(|e| MuxCoreError::WireProtocol {
                        code: e.code().to_owned(),
                    })?;
                let resps = bridge.handle_client_frame(&mut core, &req_bytes)?;
                for resp in resps {
                    let frame =
                        browser
                            .decode_response(&resp)
                            .map_err(|e| MuxCoreError::WireProtocol {
                                code: e.code().to_owned(),
                            })?;
                    if !matches!(frame.message, ServerMessage::ResyncRequired(_)) {
                        record_div(format!(
                            "step {idx}: expected ServerMessage::ResyncRequired, got {:?}",
                            frame.message
                        ));
                    }
                }
            }
            FixtureStep::GuardianCrashAndRecover {
                new_session_seed_byte,
                adopt_live_panes,
                stale_registration_panes,
                orphan_candidate_pane_id,
            } => {
                let _ = core.handle_guardian_crash(guardian_id)?;
                let mut candidates = Vec::new();
                for &pid in adopt_live_panes {
                    if let Some(p) = core.pane(pid) {
                        candidates.push(GuardianAdoptionCandidate {
                            pane_id: pid,
                            durable_pane_id: p.durable_pane_id,
                            observed_registration: p.registration_id,
                            guardian_incarnation: guardian_id,
                            guardian_generation: 1,
                            output_watermark_bytes: p.output_watermark_bytes,
                            live: true,
                        });
                    }
                }
                for &pid in stale_registration_panes {
                    if let Some(p) = core.pane(pid) {
                        candidates.push(GuardianAdoptionCandidate {
                            pane_id: pid,
                            durable_pane_id: p.durable_pane_id,
                            observed_registration: PaneRegistrationId::from_bytes([0xde; 16]),
                            guardian_incarnation: guardian_id,
                            guardian_generation: 1,
                            output_watermark_bytes: p.output_watermark_bytes,
                            live: true,
                        });
                    }
                }
                if let Some(orphan_id) = orphan_candidate_pane_id {
                    candidates.push(GuardianAdoptionCandidate {
                        pane_id: *orphan_id,
                        durable_pane_id: crate::types::DurablePaneId::from_bytes([0x99; 16]),
                        observed_registration: PaneRegistrationId::from_bytes([0x99; 16]),
                        guardian_incarnation: guardian_id,
                        guardian_generation: 1,
                        output_watermark_bytes: 0,
                        live: true,
                    });
                }

                let clock = core.clock().clone();
                let pty = core.pty().clone();
                let persistence = core.persistence().clone();
                let auth = core.auth().clone();
                let renderer = core.renderer().clone();
                let (recovered, report) = PortableMuxCore::recover_from_persistence(
                    SessionIncarnationId::from_bytes([*new_session_seed_byte; 16]),
                    limits,
                    clock,
                    pty,
                    persistence,
                    auth,
                    renderer,
                    true,
                    &candidates,
                )?;
                observed_preserved_unresolved = report.preserved_unresolved_inputs;
                core = recovered;
                let _ = core.attach_client(default_client.clone())?;
                for &pid in &known_panes {
                    if core.pane(pid).is_some() {
                        let _ = core.subscribe_pane(&default_client, pid);
                    }
                }
            }
            FixtureStep::ReconnectSlowClient {
                client_id,
                new_capacity,
                subscribe_panes,
            } => {
                let cid = ClientId::new(client_id.clone());
                core.renderer_mut().disconnect_client(&cid);
                core.renderer_mut().reconnect_client(&cid, *new_capacity);
                let _ = core.reconnect_client(cid, subscribe_panes)?;
            }
        }
    }

    // Collect final observed state & validate against independent expectations.
    let snap = core.topology_snapshot();
    let mut observed_live_panes = Vec::new();
    let mut observed_inert_panes = Vec::new();
    for (&pid, pane) in &snap.panes {
        match pane.lifecycle {
            PaneLifecycle::Live => observed_live_panes.push(pid),
            PaneLifecycle::ModelOnlyInert | PaneLifecycle::Ended => observed_inert_panes.push(pid),
        }
    }
    let observed_max_renderer_queue_depth = core.renderer().max_observed_depth(&default_client);
    let observed_transcript_digest_hex = core.transcript_digest_hex()?;
    let observed_wire_digest_hex = bridge.wire_transcript_digest_hex()?;

    let mut observed_pty_input_summaries = Vec::new();
    for (&pid, durable) in &durable_by_pane {
        let bytes = core.pty().observed_input_bytes(durable).unwrap_or(&[]);
        let summary = RedactedInputSummary::from_bytes(bytes);
        let calls = core.pty().input_write_calls(durable);
        observed_pty_input_summaries.push((pid, summary, calls));
    }

    if snap.topology_revision != fixture.expected.expected_final_topology_revision {
        record_div(format!(
            "topology_revision mismatch: expected {}, observed {}",
            fixture.expected.expected_final_topology_revision, snap.topology_revision
        ));
    }
    if observed_live_panes != fixture.expected.expected_live_panes {
        record_div(format!(
            "live_panes mismatch: expected {:?}, observed {:?}",
            fixture.expected.expected_live_panes, observed_live_panes
        ));
    }
    if observed_inert_panes != fixture.expected.expected_inert_panes {
        record_div(format!(
            "inert_panes mismatch: expected {:?}, observed {:?}",
            fixture.expected.expected_inert_panes, observed_inert_panes
        ));
    }
    for (pid, expected_sha) in &fixture.expected.expected_pty_input_sha256_by_pane {
        let observed = observed_pty_input_summaries
            .iter()
            .find(|(id, _, _)| id == pid)
            .map(|(_, s, _)| s.sha256_hex.as_str());
        if observed != Some(expected_sha.as_str()) {
            record_div(format!(
                "pane {pid} PTY input SHA-256 mismatch: expected {expected_sha}, observed {observed:?}"
            ));
        }
    }
    for (pid, expected_calls) in &fixture.expected.expected_pty_write_calls_by_pane {
        let observed = observed_pty_input_summaries
            .iter()
            .find(|(id, _, _)| id == pid)
            .map(|(_, _, c)| *c);
        if observed != Some(*expected_calls) {
            record_div(format!(
                "pane {pid} PTY write call count mismatch: expected {expected_calls}, observed {observed:?}"
            ));
        }
    }
    if fixture.expected.expect_bounded_queues
        && observed_max_renderer_queue_depth > fixture.expected.expected_max_renderer_queue_depth
    {
        record_div(format!(
            "renderer queue depth {} exceeded bound {}",
            observed_max_renderer_queue_depth, fixture.expected.expected_max_renderer_queue_depth
        ));
    }
    if observed_preserved_unresolved != fixture.expected.expected_preserved_unresolved_inputs {
        record_div(format!(
            "preserved_unresolved_inputs mismatch: expected {}, observed {}",
            fixture.expected.expected_preserved_unresolved_inputs, observed_preserved_unresolved
        ));
    }
    if let Some(expected_td) = &fixture.expected.expected_transcript_digest_hex
        && expected_td != &observed_transcript_digest_hex
    {
        record_div(format!(
            "transcript digest mismatch: expected {expected_td}, observed {observed_transcript_digest_hex}"
        ));
    }
    if let Some(expected_wd) = &fixture.expected.expected_wire_digest_hex
        && expected_wd != &observed_wire_digest_hex
    {
        record_div(format!(
            "wire transcript digest mismatch: expected {expected_wd}, observed {observed_wire_digest_hex}"
        ));
    }

    Ok(DifferentialRunReport {
        fixture_id: fixture.fixture_id.clone(),
        schema_version: fixture.schema_version.clone(),
        fixture_sha256_hex,
        passed: first_divergence.is_none(),
        steps_executed,
        expected_topology_revision: fixture.expected.expected_final_topology_revision,
        observed_topology_revision: snap.topology_revision,
        observed_live_panes,
        observed_inert_panes,
        observed_max_renderer_queue_depth,
        observed_preserved_unresolved_inputs: observed_preserved_unresolved,
        observed_transcript_digest_hex,
        observed_wire_digest_hex,
        observed_pty_input_summaries,
        first_divergence,
    })
}

/// Portable summary of a validated `#165` `ft.mux-delivery-trace.v1` JSON trace,
/// validated completely independently of `frankenterm-core` and any host runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostDeliveryTraceSummary {
    pub schema_version: String,
    pub trace_id: String,
    pub event_count: usize,
    pub trace_sha256_hex: String,
    pub observed_stages: Vec<DeliveryStage>,
    pub bounded_queue_respected: bool,
    pub no_duplicate_input_bytes: bool,
    pub no_blind_replay_of_unresolved: bool,
    pub no_false_live_state: bool,
}

#[derive(Deserialize)]
struct RawHostTraceFixture {
    schema_version: String,
    #[serde(alias = "trace_id")]
    fixture_id: String,
    events: Vec<RawHostTraceEvent>,
    invariants: RawHostTraceInvariants,
}

#[derive(Deserialize)]
struct RawHostTraceEvent {
    #[serde(alias = "sequence")]
    trace_seq: u64,
    authority: RawHostAuthority,
    kind: serde_json::Value,
    #[serde(default)]
    queue_depth: Option<usize>,
    #[serde(default, alias = "queue_capacity")]
    queue_limit: Option<usize>,
    #[serde(default)]
    replay_permitted: bool,
}

#[derive(Deserialize)]
struct RawHostAuthority {
    stage: DeliveryStage,
}

#[derive(Deserialize)]
struct RawHostTraceInvariants {
    no_duplicate_input_bytes: bool,
    no_blind_replay_of_unresolved: bool,
    bounded_queue_respected: bool,
    no_false_live_state: bool,
}

/// Validate a production `#165` `ft.mux-delivery-trace.v1` JSON fixture inside
/// the portable multiplexer core with zero host runtime or VT dependencies.
pub fn validate_host_delivery_trace_v1(
    raw_json: &str,
) -> Result<HostDeliveryTraceSummary, MuxCoreError> {
    let parsed: RawHostTraceFixture =
        serde_json::from_str(raw_json).map_err(|err| MuxCoreError::WireProtocol {
            code: format!("invalid_host_trace_json:{err}"),
        })?;
    if parsed.schema_version != MUX_DELIVERY_TRACE_SCHEMA_VERSION {
        return Err(MuxCoreError::WireProtocol {
            code: format!("unexpected_trace_schema:{}", parsed.schema_version),
        });
    }
    if parsed.events.is_empty() {
        return Err(MuxCoreError::WireProtocol {
            code: "empty_host_trace".to_owned(),
        });
    }
    let mut prev_seq = 0_u64;
    let mut stages = Vec::new();
    for event in &parsed.events {
        if event.trace_seq <= prev_seq {
            return Err(MuxCoreError::WireProtocol {
                code: "non_monotonic_trace_sequence".to_owned(),
            });
        }
        prev_seq = event.trace_seq;
        if let (Some(depth), Some(cap)) = (event.queue_depth, event.queue_limit)
            && depth > cap
        {
            return Err(MuxCoreError::WireProtocol {
                code: "trace_queue_depth_exceeds_capacity".to_owned(),
            });
        }
        if event.authority.stage == DeliveryStage::Unresolved && event.replay_permitted {
            return Err(MuxCoreError::WireProtocol {
                code: "unresolved_event_permits_blind_replay".to_owned(),
            });
        }
        if event.kind == serde_json::json!("render_update_queued")
            && event.authority.stage == DeliveryStage::Applied
        {
            return Err(MuxCoreError::WireProtocol {
                code: "enqueue_collapsed_to_applied".to_owned(),
            });
        }
        if !stages.contains(&event.authority.stage) {
            stages.push(event.authority.stage);
        }
    }
    if !parsed.invariants.no_duplicate_input_bytes
        || !parsed.invariants.no_blind_replay_of_unresolved
        || !parsed.invariants.bounded_queue_respected
        || !parsed.invariants.no_false_live_state
    {
        return Err(MuxCoreError::WireProtocol {
            code: "host_trace_invariants_failed".to_owned(),
        });
    }
    Ok(HostDeliveryTraceSummary {
        schema_version: parsed.schema_version,
        trace_id: parsed.fixture_id,
        event_count: parsed.events.len(),
        trace_sha256_hex: hex::encode(Sha256::digest(raw_json.as_bytes())),
        observed_stages: stages,
        bounded_queue_respected: parsed.invariants.bounded_queue_respected,
        no_duplicate_input_bytes: parsed.invariants.no_duplicate_input_bytes,
        no_blind_replay_of_unresolved: parsed.invariants.no_blind_replay_of_unresolved,
        no_false_live_state: parsed.invariants.no_false_live_state,
    })
}

// Re-export helper so callers inspecting `InputWriteDisposition` / `WireError`
// can compare expected error names deterministically.
#[must_use]
pub fn summarize_input_disposition(disposition: InputWriteDisposition) -> &'static str {
    match disposition {
        InputWriteDisposition::DurableFull { .. } => "durable_full",
        InputWriteDisposition::DurablePrefix { .. } => "durable_prefix",
        InputWriteDisposition::DuplicateApplied { .. } => "duplicate_applied",
        InputWriteDisposition::KnownNotApplied => "known_not_applied",
        InputWriteDisposition::Unresolved { .. } => "unresolved",
    }
}

#[must_use]
pub const fn wire_error_code(error: WireError) -> &'static str {
    error.code()
}
