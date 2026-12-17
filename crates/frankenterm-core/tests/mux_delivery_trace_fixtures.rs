//! Portable, runtime-free, VT-parser-free validation of committed
//! `ft.mux-delivery-trace.v1` differential fixtures consumed by `#163`.

use frankenterm_core::mux_delivery::{
    DeliveryAckStage, MUX_DELIVERY_TRACE_SCHEMA_VERSION, MuxDeliveryError,
    MuxDeliveryTraceEventKind, MuxDeliveryTraceFixture,
};

#[test]
fn committed_production_delivery_recovery_fixture_validates_all_invariants() {
    let raw = include_str!("fixtures/mux_delivery/production_delivery_recovery_v1.json");
    let fixture = MuxDeliveryTraceFixture::from_json_validated(raw)
        .expect("committed production trace fixture must validate");

    assert_eq!(fixture.schema_version, MUX_DELIVERY_TRACE_SCHEMA_VERSION);
    assert!(fixture.invariants.no_duplicate_input_bytes);
    assert!(fixture.invariants.no_blind_replay_of_unresolved);
    assert!(fixture.invariants.bounded_queue_respected);
    assert!(fixture.invariants.eventual_render_converged);
    assert!(fixture.invariants.no_false_live_state);

    // Must cover queued vs applied vs durable vs unresolved, dropped wake,
    // partial write, slow-client reconnect, and stale registration refusal.
    assert!(
        fixture
            .events
            .iter()
            .any(|e| e.authority.stage == DeliveryAckStage::Queued)
    );
    assert!(
        fixture
            .events
            .iter()
            .any(|e| e.authority.stage == DeliveryAckStage::Applied)
    );
    assert!(
        fixture
            .events
            .iter()
            .any(|e| e.authority.stage == DeliveryAckStage::Durable
                && e.authority.ordered_offsets.is_partial_input_write())
    );
    assert!(
        fixture
            .events
            .iter()
            .any(|e| e.authority.stage == DeliveryAckStage::Unresolved && !e.replay_permitted)
    );
    assert!(fixture.events.iter().any(|e| e.wake_dropped));
    assert!(
        fixture
            .events
            .iter()
            .any(|e| matches!(e.kind, MuxDeliveryTraceEventKind::SlowClientDisconnected))
    );
    assert!(
        fixture
            .events
            .iter()
            .any(|e| matches!(e.kind, MuxDeliveryTraceEventKind::ClientReconnectedSnapshot))
    );
    assert!(fixture.events.iter().any(|e| matches!(
        e.kind,
        MuxDeliveryTraceEventKind::StaleRegistrationRefused { .. }
    )));

    // Negative control: mutating an Unresolved event to permit blind replay must fail closed.
    let mut tampered = fixture;
    let unresolved = tampered
        .events
        .iter_mut()
        .find(|e| e.authority.stage == DeliveryAckStage::Unresolved)
        .unwrap();
    unresolved.replay_permitted = true;
    assert!(matches!(
        tampered.validate(),
        Err(MuxDeliveryError::RecoveryHonestyViolation { .. })
    ));
}
