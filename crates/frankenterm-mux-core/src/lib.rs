//! Portable FrankenTerm multiplexer core (`FrankenOS UCR-41`).
//!
//! Preserves stable identities, monotonic topology revisions, ordered streams,
//! explicit delivery accounting (`Queued`, `Written`, `Applied`, `Durable`,
//! `Unresolved`, `KnownNotApplied`), and guardian crash/recovery transitions
//! while injecting bounded PTY, clock, persistence, authorization, and
//! renderer ports.
//!
//! ## Dependency Isolation Invariant
//! This crate forbids `unsafe` code and links **neither** a host async runtime
//! (`tokio`, `asupersync`, `smol`, `mio`) **nor** any VT parser/terminal
//! emulator (`vtparse`, `vte`, `frankenterm-term`, `termwiz`), OS PTY, Lua,
//! SSH, windowing, or SQLite stack.

#![forbid(unsafe_code)]

pub mod engine;
pub mod fixtures;
pub mod ports;
pub mod topology;
pub mod types;
pub mod wire_bridge;

pub use engine::{
    ClientDeliveryMetrics, InputWriteDisposition, InputWriteReceipt, InputWriteRequest,
    PortableMuxCore, RecoveredPaneDisposition, RecoveryReport, TranscriptEntry, TranscriptEvent,
};
pub use fixtures::{
    DifferentialRunReport, FixtureExpectations, FixtureStep, HostDeliveryTraceSummary,
    MuxCoreDifferentialFixture, replay_differential_fixture, summarize_input_disposition,
    validate_host_delivery_trace_v1, wire_error_code,
};
pub use ports::{
    AuthDecision, AuthTarget, AuthorizationPort, ClockPort, DeterministicClock,
    DeterministicPtyPort, DeterministicRendererPort, DurableInputKey, DurableInputRecord,
    GuardianAdoptionCandidate, InMemoryPersistencePort, InjectedPtyWriteFault, MuxAction,
    PersistedRecoveryCheckpoint, PersistenceError, PersistencePort, PolicyAuthorizationPort,
    PtyOutputChunk, PtyPort, PtyPortError, PtyWriteOutcome, RenderDeliveryUpdate, RenderNackReason,
    RenderSettlement, RenderSettlementOutcome, RenderUpdateKind, RendererEnqueueOutcome,
    RendererPort,
};
pub use topology::{
    ClientFocusBinding, PaneRecord, SplitNode, TabState, TopologySnapshot, TopologyTree,
    WindowState,
};
pub use types::{
    ClientId, DeliveryStage, Dimensions, DurablePaneId, GuardianIncarnationId,
    GuardianOwnershipState, InputSerial, LeaseFence, MUX_CORE_DIFFERENTIAL_FIXTURE_SCHEMA,
    MUX_DELIVERY_TRACE_SCHEMA_VERSION, MuxCoreError, MuxCoreLimits, PaneId, PaneLifecycle,
    PaneRegistrationId, RedactedInputSummary, RenderGeneration, SessionIncarnationId, SplitAxis,
    StaleRegistrationReason, StreamSequence, TabId, TopologyRevision, WindowId,
    derive_deterministic_id16,
};
pub use wire_bridge::{
    RedactedWireTranscriptItem, TerminalWireBridge, default_supported_capabilities,
    from_wire_dimensions, to_wire_dimensions,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn new_test_core(
        renderer_cap: usize,
    ) -> PortableMuxCore<
        DeterministicClock,
        DeterministicPtyPort,
        InMemoryPersistencePort,
        PolicyAuthorizationPort,
        DeterministicRendererPort,
    > {
        let limits = MuxCoreLimits {
            max_render_queue_depth_per_client: renderer_cap,
            ..MuxCoreLimits::default()
        };
        PortableMuxCore::new(
            SessionIncarnationId::from_bytes([0x11; 16]),
            limits,
            DeterministicClock::new(1_000),
            DeterministicPtyPort::new(64),
            InMemoryPersistencePort::new(256),
            PolicyAuthorizationPort::allow_all(),
            DeterministicRendererPort::new(renderer_cap),
        )
    }

    #[test]
    fn repeated_input_and_partial_write_never_duplicate_pty_bytes() {
        let mut core = new_test_core(4);
        let client = ClientId::new("c1");
        core.attach_client(client.clone()).unwrap();
        let (_w, _t, pane) = core
            .create_window(
                &client,
                "work",
                "main",
                Dimensions::new(80, 24),
                GuardianOwnershipState::ModelOnly,
            )
            .unwrap();
        let rev = core.topology_revision();

        // Inject partial write of 4 bytes out of 10.
        core.pty_mut()
            .inject_next_write_fault(
                &pane.durable_pane_id,
                InjectedPtyWriteFault::PartialWrite { prefix_bytes: 4 },
            )
            .unwrap();
        let r1 = core
            .send_input(InputWriteRequest {
                client_id: client.clone(),
                pane_id: pane.pane_id,
                pane_registration: pane.registration_id,
                expected_topology_revision: rev,
                input_serial: 1,
                payload: b"PARTIAL_OK",
            })
            .unwrap();
        assert_eq!(r1.stage, DeliveryStage::Durable);
        assert_eq!(
            r1.disposition,
            InputWriteDisposition::DurablePrefix { applied_bytes: 4 }
        );
        assert_eq!(
            core.pty().observed_input_bytes(&pane.durable_pane_id),
            Some(b"PART".as_slice())
        );

        // Retrying exact serial 1 MUST return DuplicateApplied(4) with 0 new PTY writes!
        let r1_retry = core
            .send_input(InputWriteRequest {
                client_id: client.clone(),
                pane_id: pane.pane_id,
                pane_registration: pane.registration_id,
                expected_topology_revision: rev,
                input_serial: 1,
                payload: b"PARTIAL_OK",
            })
            .unwrap();
        assert_eq!(
            r1_retry.disposition,
            InputWriteDisposition::DuplicateApplied { applied_bytes: 4 }
        );
        assert_eq!(core.pty().input_write_calls(&pane.durable_pane_id), 1);
        assert_eq!(
            core.pty().observed_input_bytes(&pane.durable_pane_id),
            Some(b"PART".as_slice())
        );

        // Same serial with DIFFERENT payload MUST fail closed.
        let conflict = core.send_input(InputWriteRequest {
            client_id: client,
            pane_id: pane.pane_id,
            pane_registration: pane.registration_id,
            expected_topology_revision: rev,
            input_serial: 1,
            payload: b"DIFFERENT!",
        });
        assert!(matches!(
            conflict,
            Err(MuxCoreError::InputPayloadConflict { input_serial: 1 })
        ));
    }

    #[test]
    fn guardian_crash_and_recovery_refuses_false_live_state_and_preserves_unresolved() {
        let mut core = new_test_core(4);
        let client = ClientId::new("c1");
        let guardian = GuardianIncarnationId::from_bytes([0xaa; 16]);
        core.attach_client(client.clone()).unwrap();
        let (_w, _t, p1) = core
            .create_window(
                &client,
                "work",
                "main",
                Dimensions::new(80, 24),
                GuardianOwnershipState::Attached {
                    guardian_incarnation: guardian,
                    guardian_generation: 1,
                    lease_fence: 1,
                    output_watermark_bytes: 0,
                },
            )
            .unwrap();
        let rev = core.topology_revision();
        let p2 = core
            .split_pane(
                &client,
                p1.pane_id,
                rev,
                SplitAxis::Vertical,
                5_000,
                Dimensions::new(40, 24),
                GuardianOwnershipState::ModelOnly,
            )
            .unwrap();
        let rev = core.topology_revision();

        // Crash right before durable commit on p1 -> must quarantine as Unresolved!
        core.persistence_mut().fail_next_input_commit();
        let unresolved = core
            .send_input(InputWriteRequest {
                client_id: client.clone(),
                pane_id: p1.pane_id,
                pane_registration: p1.registration_id,
                expected_topology_revision: rev,
                input_serial: 7,
                payload: b"SYNC_CUT",
            })
            .unwrap();
        assert_eq!(unresolved.stage, DeliveryStage::Unresolved);
        assert_eq!(
            unresolved.disposition,
            InputWriteDisposition::Unresolved {
                replay_permitted: false
            }
        );

        let affected = core.handle_guardian_crash(guardian).unwrap();
        assert_eq!(affected, vec![p1.pane_id]);

        // Recover: adopt p1 legitimately, attempt forged live adoption of ModelOnly p2 -> refused!
        let (mut recovered, report) = PortableMuxCore::recover_from_persistence(
            SessionIncarnationId::from_bytes([0x22; 16]),
            MuxCoreLimits::default(),
            core.clock().clone(),
            core.pty().clone(),
            core.persistence().clone(),
            core.auth().clone(),
            core.renderer().clone(),
            true,
            &[
                GuardianAdoptionCandidate {
                    pane_id: p1.pane_id,
                    durable_pane_id: p1.durable_pane_id,
                    observed_registration: p1.registration_id,
                    guardian_incarnation: guardian,
                    guardian_generation: 1,
                    output_watermark_bytes: 128,
                    live: true,
                },
                GuardianAdoptionCandidate {
                    pane_id: p2.pane_id,
                    durable_pane_id: p2.durable_pane_id,
                    observed_registration: p2.registration_id,
                    guardian_incarnation: guardian,
                    guardian_generation: 1,
                    output_watermark_bytes: 0,
                    live: true,
                },
            ],
        )
        .unwrap();

        assert_eq!(report.preserved_unresolved_inputs, 1);
        assert_eq!(
            recovered.pane(p1.pane_id).unwrap().lifecycle,
            PaneLifecycle::Live
        );
        assert_eq!(
            recovered.pane(p2.pane_id).unwrap().lifecycle,
            PaneLifecycle::ModelOnlyInert
        );

        // Retrying unresolved serial 7 after recovery MUST NOT replay blindly!
        let calls_before = recovered.pty().input_write_calls(&p1.durable_pane_id);
        let post_rev = recovered.topology_revision();
        let retry = recovered
            .send_input(InputWriteRequest {
                client_id: client.clone(),
                pane_id: p1.pane_id,
                pane_registration: p1.registration_id,
                expected_topology_revision: post_rev,
                input_serial: 7,
                payload: b"SYNC_CUT",
            })
            .unwrap();
        assert_eq!(
            retry.disposition,
            InputWriteDisposition::Unresolved {
                replay_permitted: false
            }
        );
        assert_eq!(
            recovered.pty().input_write_calls(&p1.durable_pane_id),
            calls_before
        );

        // Writing fresh input to non-live p2 MUST fail closed!
        let err = recovered.send_input(InputWriteRequest {
            client_id: client,
            pane_id: p2.pane_id,
            pane_registration: p2.registration_id,
            expected_topology_revision: post_rev,
            input_serial: 8,
            payload: b"NOPE",
        });
        assert!(matches!(
            err,
            Err(MuxCoreError::PaneNotLive {
                lifecycle: PaneLifecycle::ModelOnlyInert,
                ..
            })
        ));
    }

    #[test]
    fn slow_renderer_and_stream_gap_converge_bounded() {
        let mut core = new_test_core(1);
        let client = ClientId::new("slow-c");
        core.attach_client(client.clone()).unwrap();
        core.renderer_mut().register_client(client.clone(), 1);
        let (_w, _t, pane) = core
            .create_window(
                &client,
                "work",
                "main",
                Dimensions::new(80, 24),
                GuardianOwnershipState::ModelOnly,
            )
            .unwrap();
        core.subscribe_pane(&client, pane.pane_id).unwrap();

        // Pump initial snapshot -> Queued (NEVER Applied).
        let u1 = core.pump_client_render(&client).unwrap().unwrap();
        assert_eq!(u1.stage, DeliveryStage::Queued);
        assert_eq!(u1.kind, RenderUpdateKind::Snapshot);

        // Redirty while in-flight.
        let s2 = core.mark_pane_dirty(pane.pane_id).unwrap();
        assert!(s2 > u1.sequence);

        // Client NACKs with DetectedGap -> attempt 2 forces Snapshot!
        core.renderer_mut()
            .nack_next(&client, RenderNackReason::DetectedGap, Some(0));
        core.poll_and_apply_settlement(&client).unwrap();
        let u2 = core.pump_client_render(&client).unwrap().unwrap();
        assert_eq!(u2.attempt, 2);
        assert_eq!(u2.kind, RenderUpdateKind::Snapshot);

        // Client ACKs u2 -> advances to Applied, redirtied s2 becomes claimable.
        core.renderer_mut().apply_next(&client);
        core.poll_and_apply_settlement(&client).unwrap();
        let metrics = core.client_metrics(&client).unwrap();
        assert_eq!(
            metrics.last_stage_by_pane.get(&pane.pane_id),
            Some(&DeliveryStage::Applied)
        );
        assert!(core.renderer().max_observed_depth(&client) <= 1);
    }
}
