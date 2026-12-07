use frankenterm_terminal_wire::*;

fn id(value: &str) -> Id {
    Id::new(value).unwrap()
}

fn dimensions(columns: u16) -> Dimensions {
    Dimensions {
        columns,
        rows: 24,
        pixel_width: 0,
        pixel_height: 0,
    }
}

fn scope() -> Scope {
    Scope {
        identity: PaneIdentity {
            host: id("host-a"),
            pane: id("20000000-0000-4000-8000-000000000001"),
            incarnation: id("30000000-0000-4000-8000-000000000002"),
        },
        epoch: WireU64(9_007_199_254_740_993),
    }
}

fn capabilities() -> Vec<Capability> {
    vec![
        Capability::TerminalState,
        Capability::Input,
        Capability::Resize,
        Capability::Control,
        Capability::Events,
        Capability::ResourceReferences,
    ]
}

fn hello(required: Vec<Capability>) -> Hello {
    Hello {
        host: id("host-a"),
        hello_id: id("hello-a"),
        asset: Sha256::new(&"a".repeat(64)).unwrap(),
        required: required.try_into().unwrap(),
        optional: Capabilities::new(),
    }
}

fn pair(required: Vec<Capability>) -> (ServerSession, BrowserSession) {
    let hello = hello(required);
    let mut server = ServerSession::new(
        id("host-a"),
        id("session-a"),
        hello.asset.clone(),
        hello.required.clone(),
    )
    .unwrap();
    let mut browser = BrowserSession::new(hello).unwrap();
    let welcome = server.negotiate(&browser.hello_frame().unwrap()).unwrap();
    browser.accept_welcome(&welcome).unwrap();
    (server, browser)
}

fn bind(server: &mut ServerSession, browser: &mut BrowserSession, sequence: u64) {
    server
        .bind_scope(scope(), dimensions(80), WireU64(sequence))
        .unwrap();
    browser
        .bind_scope(scope(), dimensions(80), WireU64(sequence))
        .unwrap();
}

fn effect(scope: Scope, fence: u64) -> Mutation {
    Mutation {
        scope,
        request_id: id("request-a"),
        lease_fence: WireU64(fence),
    }
}

fn modifiers() -> Modifiers {
    Modifiers {
        shift: false,
        alt: false,
        control: false,
        super_key: false,
    }
}

fn request(message: ClientMessage) -> Vec<u8> {
    encode_client(&ClientFrame::new(Some(id("session-a")), message).unwrap()).unwrap()
}

fn ack(sequence: u64) -> ClientMessage {
    ClientMessage::AppliedAck(AppliedAck {
        scope: scope(),
        sequence: WireU64(sequence),
    })
}

fn patch(columns: u16) -> GridPatch {
    let style = CellStyle {
        foreground: Color::Default,
        background: Color::Default,
        underline_color: Color::Default,
        underline: Underline::None,
        attributes: 0,
    };
    let cells = (0..columns)
        .map(|column| Cell {
            column,
            text: Text::new("x").unwrap(),
            width: 1,
            style: style.clone(),
            hyperlink: None,
            image: None,
        })
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    GridPatch {
        dimensions: dimensions(columns),
        cursor: Cursor {
            column: 0,
            row: 0,
            visible: true,
            blink: false,
            shape: CursorShape::Block,
        },
        lines: vec![Line {
            row: 0,
            stable_row: WireI64(-1),
            cells,
        }]
        .try_into()
        .unwrap(),
        hyperlinks: BoundedVec::new(),
        images: BoundedVec::new(),
    }
}

fn delta(columns: u16, base: u64, sequence: u64) -> ServerMessage {
    ServerMessage::Delta(Delta {
        scope: scope(),
        base_sequence: WireU64(base),
        sequence: WireU64(sequence),
        modes: TerminalModes {
            alternate_screen: false,
            mouse_tracking: false,
            bracketed_paste: true,
        },
        patch: patch(columns),
    })
}

#[test]
fn handshake_failure_does_not_open_or_reset_a_session() {
    let configuration = hello(capabilities());
    let mut server = ServerSession::new(
        id("host-a"),
        id("session-a"),
        configuration.asset.clone(),
        configuration.required.clone(),
    )
    .unwrap();
    assert_eq!(
        server.decode_request(&request(ack(0))),
        Err(WireError::NotNegotiated)
    );
    assert_eq!(
        server.bind_scope(scope(), dimensions(80), WireU64(0)),
        Err(WireError::NotNegotiated)
    );

    let mut wrong = configuration.clone();
    wrong.asset = Sha256::new(&"b".repeat(64)).unwrap();
    let bad = encode_client(&ClientFrame::new(None, ClientMessage::Hello(wrong)).unwrap()).unwrap();
    assert_eq!(server.negotiate(&bad), Err(WireError::AssetMismatch));
    assert_eq!(
        server.decode_request(&request(ack(0))),
        Err(WireError::NotNegotiated)
    );

    let mut browser = BrowserSession::new(configuration).unwrap();
    let hello_bytes = browser.hello_frame().unwrap();
    let welcome_bytes = server.negotiate(&hello_bytes).unwrap();
    let mut wrong_welcome = decode_server(&welcome_bytes).unwrap();
    let ServerMessage::Welcome(welcome) = &mut wrong_welcome.message else {
        panic!("welcome");
    };
    welcome.hello_id = id("other-hello");
    assert_eq!(
        browser.accept_welcome(&encode_server(&wrong_welcome).unwrap()),
        Err(WireError::IdentityMismatch)
    );
    browser.accept_welcome(&welcome_bytes).unwrap();
    assert_eq!(
        server.negotiate(&hello_bytes),
        Err(WireError::AlreadyNegotiated)
    );
    assert_eq!(
        browser.accept_welcome(&welcome_bytes),
        Err(WireError::AlreadyNegotiated)
    );
    assert_eq!(browser.hello_frame(), Err(WireError::AlreadyNegotiated));
    let ping = browser
        .encode_request(ClientMessage::Ping(Ping {
            nonce: WireU64(u64::MAX),
        }))
        .unwrap();
    assert!(server.decode_request(&ping).is_ok());
}

#[test]
fn negotiation_requires_requested_capabilities_and_pins_the_session() {
    let configuration = hello(vec![Capability::TerminalState, Capability::Input]);
    let mut server = ServerSession::new(
        id("host-a"),
        id("session-a"),
        configuration.asset.clone(),
        vec![Capability::TerminalState].try_into().unwrap(),
    )
    .unwrap();
    let bytes =
        encode_client(&ClientFrame::new(None, ClientMessage::Hello(configuration)).unwrap())
            .unwrap();
    assert_eq!(
        server.negotiate(&bytes),
        Err(WireError::UnsupportedCapability)
    );

    let (mut server, mut browser) = pair(vec![Capability::TerminalState]);
    bind(&mut server, &mut browser, 10);
    let wrong =
        encode_client(&ClientFrame::new(Some(id("different-session")), ack(0)).unwrap()).unwrap();
    assert_eq!(
        server.decode_request(&wrong),
        Err(WireError::IdentityMismatch)
    );
    let input = ClientMessage::Paste(PasteRequest {
        effect: effect(scope(), 1),
        text: Text::new("x").unwrap(),
    });
    assert_eq!(
        server.decode_request(&request(input)),
        Err(WireError::UnsupportedCapability)
    );
    assert_eq!(
        server.record_lease(&scope(), WireU64(1), true),
        Err(WireError::UnsupportedCapability)
    );
}

#[test]
fn state_only_deltas_require_explicit_capability_on_both_session_boundaries() {
    let ServerMessage::Delta(mut update) = delta(80, 10, 11) else {
        panic!("delta");
    };
    update.patch.lines = BoundedVec::new();
    update.patch.cursor.column = 1;
    let message = ServerMessage::Delta(update);
    let frame = ServerFrame::new(Some(id("session-a")), message.clone()).unwrap();
    let encoded = encode_server(&frame).unwrap();

    let (mut server, mut browser) = pair(vec![Capability::TerminalState]);
    bind(&mut server, &mut browser, 10);
    assert_eq!(
        server.encode_response(message.clone()),
        Err(WireError::UnsupportedCapability)
    );
    assert_eq!(
        browser.decode_response(&encoded),
        Err(WireError::UnsupportedCapability)
    );
    assert!(server.encode_response(delta(80, 10, 11)).is_ok());

    let (mut server, mut browser) = pair(vec![Capability::TerminalState, Capability::StateDeltas]);
    bind(&mut server, &mut browser, 10);
    let response = server.encode_response(message).unwrap();
    assert_eq!(browser.decode_response(&response).unwrap(), frame);
    assert_eq!(
        server.decode_request(&request(ack(11))),
        Err(WireError::StaleSequence),
        "encoding a metadata delta is not delivery or application"
    );

    let (mut server, mut browser) = pair(vec![Capability::StateDeltas]);
    bind(&mut server, &mut browser, 10);
    assert_eq!(
        server.encode_response(frame.message.clone()),
        Err(WireError::UnsupportedCapability),
        "state_deltas does not replace terminal_state"
    );
    assert_eq!(
        browser.decode_response(&encoded),
        Err(WireError::UnsupportedCapability)
    );
}

#[test]
fn terminal_lifecycle_and_optional_detections_have_independent_capabilities() {
    let lifecycle = [
        (PaneEventKind::Created, None, None),
        (PaneEventKind::Resized, None, Some(dimensions(100))),
        (
            PaneEventKind::TitleChanged,
            Some(Text::new("compiling").unwrap()),
            None,
        ),
        (PaneEventKind::Gap, None, None),
        (PaneEventKind::Closed, None, None),
    ];
    for capability in [Capability::TerminalState, Capability::Events] {
        let (mut server, mut browser) = pair(vec![capability]);
        bind(&mut server, &mut browser, 10);
        for (event, title, dimensions) in &lifecycle {
            let message = ServerMessage::PaneEvent(PaneEvent {
                scope: scope(),
                event: *event,
                title: title.clone(),
                dimensions: dimensions.clone(),
            });
            let frame = ServerFrame::new(Some(id("session-a")), message.clone()).unwrap();
            let encoded = encode_server(&frame).unwrap();
            if capability == Capability::TerminalState {
                assert_eq!(server.encode_response(message).unwrap(), encoded);
                assert_eq!(browser.decode_response(&encoded).unwrap(), frame);
            } else {
                assert_eq!(
                    server.encode_response(message),
                    Err(WireError::UnsupportedCapability)
                );
                assert_eq!(
                    browser.decode_response(&encoded),
                    Err(WireError::UnsupportedCapability)
                );
            }
        }

        let detection = ServerMessage::Detection(Detection {
            scope: scope(),
            event_id: WireU64(1),
            rule_id: Text::new("codex.usage.reached").unwrap(),
            severity: Severity::Warning,
            detected_at_ms: WireU64(1),
        });
        let frame = ServerFrame::new(Some(id("session-a")), detection.clone()).unwrap();
        let encoded = encode_server(&frame).unwrap();
        if capability == Capability::Events {
            assert_eq!(server.encode_response(detection).unwrap(), encoded);
            assert_eq!(browser.decode_response(&encoded).unwrap(), frame);
        } else {
            assert_eq!(
                server.encode_response(detection),
                Err(WireError::UnsupportedCapability)
            );
            assert_eq!(
                browser.decode_response(&encoded),
                Err(WireError::UnsupportedCapability)
            );
        }
    }
}

#[test]
fn every_scoped_request_rejects_a_stale_epoch_before_it_can_be_dispatched() {
    let (mut server, mut browser) = pair(capabilities());
    bind(&mut server, &mut browser, 10);
    server.record_lease(&scope(), WireU64(7), true).unwrap();
    let mut stale = scope();
    stale.epoch = WireU64(1);
    let read = ReadRequest {
        scope: stale.clone(),
        request_id: id("request-a"),
    };
    let lease = LeaseRequest {
        scope: stale.clone(),
        request_id: id("request-a"),
        lease_fence: WireU64(7),
    };
    let messages = vec![
        ClientMessage::SnapshotRequest(read.clone()),
        ClientMessage::AcquireControl(read),
        ClientMessage::AppliedAck(AppliedAck {
            scope: stale.clone(),
            sequence: WireU64(0),
        }),
        ClientMessage::Resync(Resync {
            scope: stale.clone(),
            last_applied: WireU64(0),
            reason: ResyncReason::Gap,
        }),
        ClientMessage::Unsubscribe(Unsubscribe {
            request_id: id("request-a"),
            scopes: vec![stale.clone()].try_into().unwrap(),
        }),
        ClientMessage::Key(KeyRequest {
            effect: effect(stale.clone(), 7),
            key: Key::Named(NamedKey::Enter),
            modifiers: modifiers(),
            action: KeyAction::Press,
        }),
        ClientMessage::Paste(PasteRequest {
            effect: effect(stale.clone(), 7),
            text: Text::new("x").unwrap(),
        }),
        ClientMessage::Mouse(MouseRequest {
            effect: effect(stale.clone(), 7),
            kind: MouseKind::Move,
            button: MouseButton::None,
            column: 0,
            row: 0,
            wheel_rows: 0,
            modifiers: modifiers(),
        }),
        ClientMessage::Resize(ResizeRequest {
            effect: effect(stale, 7),
            dimensions: dimensions(100),
        }),
        ClientMessage::RenewControl(lease.clone()),
        ClientMessage::ReleaseControl(lease),
    ];
    for message in messages {
        assert_eq!(
            server.decode_request(&request(message)),
            Err(WireError::StaleScope)
        );
    }
    for field in ["host", "pane", "incarnation"] {
        let mut wrong = scope();
        match field {
            "host" => wrong.identity.host = id("other-host"),
            "pane" => wrong.identity.pane = id("other-pane"),
            _ => wrong.identity.incarnation = id("other-incarnation"),
        }
        let bytes = request(ClientMessage::AppliedAck(AppliedAck {
            scope: wrong,
            sequence: WireU64(0),
        }));
        assert_eq!(
            server.decode_request(&bytes),
            Err(if field == "host" {
                WireError::IdentityMismatch
            } else {
                WireError::StaleScope
            })
        );
    }
    let foreign = ClientMessage::Subscribe(Subscribe {
        request_id: id("subscribe"),
        panes: vec![PaneIdentity {
            host: id("other-host"),
            pane: id("pane"),
            incarnation: id("incarnation"),
        }]
        .try_into()
        .unwrap(),
    });
    assert_eq!(
        server.decode_request(&request(foreign)),
        Err(WireError::IdentityMismatch)
    );
    assert!(server.decode_request(&request(ack(0))).is_ok());
}

#[test]
fn encoding_and_decoding_do_not_advance_delivery_or_issue_an_applied_ack() {
    let (mut server, mut browser) = pair(capabilities());
    bind(&mut server, &mut browser, 10);
    let bytes = server.encode_response(delta(80, 10, 11)).unwrap();
    assert!(browser.decode_response(&bytes).is_ok());
    assert_eq!(
        server.decode_request(&request(ack(11))),
        Err(WireError::StaleSequence)
    );
    assert_eq!(
        browser.encode_request(ack(11)),
        Err(WireError::StaleSequence)
    );
    server
        .record_delivery(&scope(), WireU64(10), WireU64(11))
        .unwrap();
    browser
        .record_delivery(&scope(), WireU64(10), WireU64(11))
        .unwrap();
    let applied = browser.encode_request(ack(11)).unwrap();
    assert!(server.decode_request(&applied).is_ok());
    assert!(
        server.decode_request(&applied).is_ok(),
        "duplicate applied ACK is idempotent"
    );
    assert_eq!(
        server.decode_request(&request(ack(10))),
        Err(WireError::StaleSequence)
    );
    assert_eq!(
        server.record_delivery(&scope(), WireU64(10), WireU64(12)),
        Err(WireError::StaleSequence)
    );
    assert_eq!(
        browser.decode_response(&bytes),
        Err(WireError::StaleSequence)
    );
    assert_eq!(WireU64(u64::MAX).next(), Err(WireError::StaleSequence));
}

#[test]
fn retired_lease_fences_cannot_resurrect_and_delayed_revokes_cannot_retire_a_new_lease() {
    let (mut server, mut browser) = pair(capabilities());
    bind(&mut server, &mut browser, 10);
    for active in [true, false] {
        server.record_lease(&scope(), WireU64(7), active).unwrap();
        browser.record_lease(&scope(), WireU64(7), active).unwrap();
    }
    assert_eq!(
        server.record_lease(&scope(), WireU64(7), true),
        Err(WireError::StaleLease)
    );
    let grant = ServerMessage::LeaseState(LeaseState {
        scope: scope(),
        request_id: id("lease"),
        disposition: LeaseDisposition::Granted,
        fence: Some(WireU64(7)),
        ttl_ms: 1000,
    });
    assert_eq!(
        server.encode_response(grant.clone()),
        Err(WireError::StaleLease)
    );
    let untrusted =
        encode_server(&ServerFrame::new(Some(id("session-a")), grant).unwrap()).unwrap();
    assert_eq!(
        browser.decode_response(&untrusted),
        Err(WireError::StaleLease)
    );

    server.record_lease(&scope(), WireU64(8), true).unwrap();
    browser.record_lease(&scope(), WireU64(8), true).unwrap();
    let old_revoke = ServerMessage::LeaseState(LeaseState {
        scope: scope(),
        request_id: id("old-revoke"),
        disposition: LeaseDisposition::Revoked,
        fence: Some(WireU64(7)),
        ttl_ms: 0,
    });
    let bytes =
        encode_server(&ServerFrame::new(Some(id("session-a")), old_revoke).unwrap()).unwrap();
    assert_eq!(browser.decode_response(&bytes), Err(WireError::StaleLease));
    let input = browser
        .encode_request(ClientMessage::Paste(PasteRequest {
            effect: effect(scope(), 8),
            text: Text::new("only-current-fence").unwrap(),
        }))
        .unwrap();
    assert!(server.decode_request(&input).is_ok());
    for active in [true, false] {
        server
            .record_lease(&scope(), WireU64(u64::MAX), active)
            .unwrap();
    }
    assert_eq!(
        server.record_lease(&scope(), WireU64(u64::MAX), true),
        Err(WireError::StaleLease)
    );
    assert_eq!(
        server.record_lease(&scope(), WireU64(0), true),
        Err(WireError::StaleLease)
    );
}

#[test]
fn resize_updates_geometry_without_refunding_ack_or_lease_watermarks() {
    let (mut server, mut browser) = pair(capabilities());
    bind(&mut server, &mut browser, 10);
    server.record_lease(&scope(), WireU64(9), true).unwrap();
    browser.record_lease(&scope(), WireU64(9), true).unwrap();
    let applied = browser.encode_request(ack(8)).unwrap();
    server.decode_request(&applied).unwrap();
    let resize = browser
        .encode_request(ClientMessage::Resize(ResizeRequest {
            effect: effect(scope(), 9),
            dimensions: dimensions(120),
        }))
        .unwrap();
    server.decode_request(&resize).unwrap();
    assert_eq!(
        server.encode_response(delta(120, 10, 11)),
        Err(WireError::StaleScope)
    );
    server.update_dimensions(&scope(), dimensions(120)).unwrap();
    let bytes = server.encode_response(delta(120, 10, 11)).unwrap();
    assert_eq!(browser.decode_response(&bytes), Err(WireError::StaleScope));
    browser
        .update_dimensions(&scope(), dimensions(120))
        .unwrap();
    assert!(browser.decode_response(&bytes).is_ok());
    assert_eq!(
        server.decode_request(&request(ack(7))),
        Err(WireError::StaleSequence)
    );
    assert_eq!(
        browser.encode_request(ack(7)),
        Err(WireError::StaleSequence)
    );
    assert_eq!(
        server.record_lease(&scope(), WireU64(8), true),
        Err(WireError::StaleLease)
    );
    let mouse = browser
        .encode_request(ClientMessage::Mouse(MouseRequest {
            effect: named_effect(scope(), 9, "mouse-after-resize"),
            kind: MouseKind::Move,
            button: MouseButton::None,
            column: 100,
            row: 0,
            wheel_rows: 0,
            modifiers: modifiers(),
        }))
        .unwrap();
    assert!(server.decode_request(&mouse).is_ok());
    let mut invalid = dimensions(120);
    invalid.columns = 0;
    assert_eq!(
        server.update_dimensions(&scope(), invalid),
        Err(WireError::InvalidBounds)
    );
    assert!(
        server.decode_request(&mouse).is_ok(),
        "invalid resize must not corrupt geometry"
    );
}

#[test]
fn resize_receipts_work_without_negotiating_keyboard_input() {
    let (mut server, mut browser) = pair(vec![
        Capability::TerminalState,
        Capability::Control,
        Capability::Resize,
    ]);
    bind(&mut server, &mut browser, 10);
    server.record_lease(&scope(), WireU64(1), true).unwrap();
    browser.record_lease(&scope(), WireU64(1), true).unwrap();
    let resize = browser
        .encode_request(ClientMessage::Resize(ResizeRequest {
            effect: effect(scope(), 1),
            dimensions: dimensions(120),
        }))
        .unwrap();
    server.decode_request(&resize).unwrap();
    let receipt = server
        .encode_response(ServerMessage::ResizeReceipt(ResizeReceipt {
            effect: effect(scope(), 1),
            disposition: ReceiptDisposition::Accepted,
            dimensions: Some(dimensions(120)),
            reason: None,
        }))
        .unwrap();
    assert!(matches!(
        browser.decode_response(&receipt).unwrap().message,
        ServerMessage::ResizeReceipt(_)
    ));
    assert_eq!(
        server.encode_response(ServerMessage::InputReceipt(InputReceipt {
            effect: effect(scope(), 1),
            disposition: ReceiptDisposition::Accepted,
            input_serial: Some(WireU64(1)),
            reason: None,
        })),
        Err(WireError::UnsupportedCapability)
    );
}

#[test]
fn subscription_bound_and_explicit_incarnation_replacement_preserve_other_scopes() {
    let (mut server, _) = pair(capabilities());
    for pane in 0..MAX_SUBSCRIPTIONS {
        let mut next = scope();
        next.identity.pane = id(&format!("pane-{pane}"));
        server.bind_scope(next, dimensions(80), WireU64(0)).unwrap();
    }
    assert_eq!(
        server.bind_scope(scope(), dimensions(80), WireU64(0)),
        Err(WireError::LimitExceeded)
    );
    let mut old = scope();
    old.identity.pane = id("pane-0");
    let mut replacement = old.clone();
    replacement.identity.incarnation = id("replacement");
    assert_eq!(
        server.bind_scope(replacement.clone(), dimensions(80), WireU64(0)),
        Err(WireError::StaleScope)
    );
    server.unbind_scope(&old).unwrap();
    server
        .bind_scope(replacement, dimensions(80), WireU64(0))
        .unwrap();
    let stale = ClientMessage::SnapshotRequest(ReadRequest {
        scope: old,
        request_id: id("old"),
    });
    assert_eq!(
        server.decode_request(&request(stale)),
        Err(WireError::StaleScope)
    );
    let mut unaffected = scope();
    unaffected.identity.pane = id("pane-1");
    assert!(
        server
            .decode_request(&request(ClientMessage::SnapshotRequest(ReadRequest {
                scope: unaffected,
                request_id: id("still-live"),
            })))
            .is_ok()
    );
}

#[test]
fn retired_scopes_cannot_refund_ack_or_lease_fences() {
    let (mut server, mut browser) = pair(capabilities());
    // Fill all but one of the distinct-identity slots before revisiting the
    // remaining registration. Compaction must work at capacity, not just while
    // there is room to append another tombstone.
    for index in 0..127 {
        let mut archived = scope();
        archived.identity.pane = id(&format!("archived-{index}"));
        server
            .bind_scope(archived.clone(), dimensions(80), WireU64(0))
            .unwrap();
        browser
            .bind_scope(archived.clone(), dimensions(80), WireU64(0))
            .unwrap();
        server.unbind_scope(&archived).unwrap();
        browser.unbind_scope(&archived).unwrap();
    }
    bind(&mut server, &mut browser, 10);
    let old = scope();
    let old_ack = browser.encode_request(ack(10)).unwrap();
    server.decode_request(&old_ack).unwrap();
    server.record_lease(&old, WireU64(7), true).unwrap();
    browser.record_lease(&old, WireU64(7), true).unwrap();
    let old_input = browser
        .encode_request(ClientMessage::Paste(PasteRequest {
            effect: effect(old.clone(), 7),
            text: Text::new("retired-input").unwrap(),
        }))
        .unwrap();
    let old_grant = ServerMessage::LeaseState(LeaseState {
        scope: old.clone(),
        request_id: id("old-grant"),
        disposition: LeaseDisposition::Granted,
        fence: Some(WireU64(7)),
        ttl_ms: 1000,
    });
    let delayed_grant = server.encode_response(old_grant.clone()).unwrap();
    let old_offer = ServerMessage::Subscribed(Subscribed {
        scope: old.clone(),
        request_id: id("old-subscription"),
        sequence: WireU64(10),
        dimensions: dimensions(80),
    });
    let delayed_offer = server.encode_response(old_offer.clone()).unwrap();
    server.record_lease(&old, WireU64(7), false).unwrap();
    browser.record_lease(&old, WireU64(7), false).unwrap();
    server.unbind_scope(&old).unwrap();
    browser.unbind_scope(&old).unwrap();

    for advance in 1..=512 {
        let mut revisited = old.clone();
        revisited.epoch = WireU64(old.epoch.0 + advance);
        server
            .bind_scope(revisited.clone(), dimensions(80), WireU64(0))
            .unwrap();
        browser
            .bind_scope(revisited.clone(), dimensions(80), WireU64(0))
            .unwrap();
        server.unbind_scope(&revisited).unwrap();
        browser.unbind_scope(&revisited).unwrap();
        assert_eq!(server.unbind_scope(&revisited), Err(WireError::StaleScope));
        assert_eq!(browser.unbind_scope(&revisited), Err(WireError::StaleScope));
    }

    for epoch in [
        WireU64(0),
        WireU64(old.epoch.0 - 1),
        old.epoch,
        WireU64(old.epoch.0 + 256),
        WireU64(old.epoch.0 + 512),
    ] {
        let mut retired = old.clone();
        retired.epoch = epoch;
        assert_eq!(
            server.bind_scope(retired.clone(), dimensions(80), WireU64(0)),
            Err(WireError::StaleScope)
        );
        assert_eq!(
            browser.bind_scope(retired, dimensions(80), WireU64(0)),
            Err(WireError::StaleScope)
        );
    }
    assert_eq!(
        server.record_lease(&old, WireU64(7), true),
        Err(WireError::StaleScope)
    );
    assert_eq!(
        browser.record_lease(&old, WireU64(7), true),
        Err(WireError::StaleScope)
    );
    assert_eq!(
        server.encode_response(old_grant),
        Err(WireError::StaleScope)
    );
    assert_eq!(
        server.encode_response(old_offer),
        Err(WireError::StaleScope)
    );
    assert_eq!(
        browser.decode_response(&delayed_offer),
        Err(WireError::StaleScope)
    );

    // Resetting watermarks is valid only behind a fresh subscription epoch.
    let mut next = old;
    next.epoch = WireU64(next.epoch.0 + 513);
    server
        .bind_scope(next.clone(), dimensions(80), WireU64(0))
        .unwrap();
    browser
        .bind_scope(next.clone(), dimensions(80), WireU64(0))
        .unwrap();
    server.record_lease(&next, WireU64(1), true).unwrap();
    browser.record_lease(&next, WireU64(1), true).unwrap();
    for stale in [&old_ack, &old_input] {
        assert_eq!(server.decode_request(stale), Err(WireError::StaleScope));
    }
    assert_eq!(
        browser.decode_response(&delayed_grant),
        Err(WireError::StaleScope)
    );
    let current_ack = browser
        .encode_request(ClientMessage::AppliedAck(AppliedAck {
            scope: next.clone(),
            sequence: WireU64(0),
        }))
        .unwrap();
    server.decode_request(&current_ack).unwrap();
    let current_input = browser
        .encode_request(ClientMessage::Paste(PasteRequest {
            effect: effect(next, 1),
            text: Text::new("current-input").unwrap(),
        }))
        .unwrap();
    server.decode_request(&current_input).unwrap();
}

#[test]
fn retired_maximum_epoch_requires_a_new_incarnation() {
    let (mut server, mut browser) = pair(capabilities());
    let mut retired = scope();
    retired.epoch = WireU64(u64::MAX);
    server
        .bind_scope(retired.clone(), dimensions(80), WireU64(0))
        .unwrap();
    browser
        .bind_scope(retired.clone(), dimensions(80), WireU64(0))
        .unwrap();
    server.unbind_scope(&retired).unwrap();
    browser.unbind_scope(&retired).unwrap();
    for epoch in [WireU64(0), WireU64(u64::MAX)] {
        let mut reused = retired.clone();
        reused.epoch = epoch;
        assert_eq!(
            server.bind_scope(reused.clone(), dimensions(80), WireU64(0)),
            Err(WireError::StaleScope)
        );
        assert_eq!(
            browser.bind_scope(reused, dimensions(80), WireU64(0)),
            Err(WireError::StaleScope)
        );
    }

    // Incarnations are opaque identities, not ordered counters. An explicit
    // replacement may begin its own epoch sequence without reviving the old one.
    let mut replacement = retired.clone();
    replacement.identity.incarnation = id("replacement-incarnation");
    replacement.epoch = WireU64(1);
    server
        .bind_scope(replacement.clone(), dimensions(80), WireU64(0))
        .unwrap();
    browser
        .bind_scope(replacement.clone(), dimensions(80), WireU64(0))
        .unwrap();
    let current_ack = browser
        .encode_request(ClientMessage::AppliedAck(AppliedAck {
            scope: replacement.clone(),
            sequence: WireU64(0),
        }))
        .unwrap();
    server.decode_request(&current_ack).unwrap();
    server.unbind_scope(&replacement).unwrap();
    browser.unbind_scope(&replacement).unwrap();
    assert_eq!(
        server.bind_scope(retired.clone(), dimensions(80), WireU64(0)),
        Err(WireError::StaleScope)
    );
    assert_eq!(
        browser.bind_scope(retired, dimensions(80), WireU64(0)),
        Err(WireError::StaleScope)
    );
}

#[test]
fn exhausted_retirement_history_stops_new_bindings_without_retaining_live_authority() {
    let (mut server, mut browser) = pair(capabilities());
    bind(&mut server, &mut browser, 10);
    server.record_lease(&scope(), WireU64(7), true).unwrap();
    browser.record_lease(&scope(), WireU64(7), true).unwrap();
    let mut retired = scope();

    // The first 128 distinct identities fit the history; the next still
    // removes the binding, but stops admission instead of evicting a fence.
    for index in 1..=129 {
        retired.identity.pane = id(&format!("retired-{index}"));
        retired.epoch = WireU64(1);
        server
            .bind_scope(retired.clone(), dimensions(80), WireU64(0))
            .unwrap();
        browser
            .bind_scope(retired.clone(), dimensions(80), WireU64(0))
            .unwrap();
        server.record_lease(&retired, WireU64(1), true).unwrap();
        browser.record_lease(&retired, WireU64(1), true).unwrap();
        server.unbind_scope(&retired).unwrap();
        browser.unbind_scope(&retired).unwrap();
        // An invalid repeated retirement must not consume additional history.
        assert_eq!(server.unbind_scope(&retired), Err(WireError::StaleScope));
        assert_eq!(browser.unbind_scope(&retired), Err(WireError::StaleScope));
        let stale_input = ClientMessage::Paste(PasteRequest {
            effect: effect(retired.clone(), 1),
            text: Text::new("retired-input").unwrap(),
        });
        assert_eq!(
            server.decode_request(&request(stale_input.clone())),
            Err(WireError::StaleScope)
        );
        assert_eq!(
            browser.encode_request(stale_input),
            Err(WireError::StaleScope)
        );
    }
    let mut fresh = retired.clone();
    fresh.identity.pane = id("fresh-pane");
    for target in [retired.clone(), fresh] {
        assert_eq!(
            server.bind_scope(target.clone(), dimensions(80), WireU64(0)),
            Err(WireError::LimitExceeded)
        );
        assert_eq!(
            browser.bind_scope(target, dimensions(80), WireU64(0)),
            Err(WireError::LimitExceeded)
        );
    }
    retired.identity.pane = id("retired-1");
    assert_eq!(
        server.bind_scope(retired.clone(), dimensions(80), WireU64(0)),
        Err(WireError::StaleScope)
    );
    assert_eq!(
        browser.bind_scope(retired, dimensions(80), WireU64(0)),
        Err(WireError::StaleScope)
    );

    // Saturation is local to new bindings. Unrelated existing streams remain
    // usable and their lease can still be retired without a history slot.
    let current = browser
        .encode_request(ClientMessage::Paste(PasteRequest {
            effect: effect(scope(), 7),
            text: Text::new("unaffected-input").unwrap(),
        }))
        .unwrap();
    server.decode_request(&current).unwrap();
    server.unbind_scope(&scope()).unwrap();
    browser.unbind_scope(&scope()).unwrap();
    assert_eq!(server.decode_request(&current), Err(WireError::StaleScope));
}

fn named_effect(scope: Scope, fence: u64, request_id: &str) -> Mutation {
    Mutation {
        scope,
        request_id: id(request_id),
        lease_fence: WireU64(fence),
    }
}

fn mutation_request(effect: Mutation, variant: usize) -> ClientMessage {
    match variant % 4 {
        0 => ClientMessage::Key(KeyRequest {
            effect,
            key: Key::Text(Text::new("private-input-fixture").unwrap()),
            modifiers: modifiers(),
            action: KeyAction::Press,
        }),
        1 => ClientMessage::Paste(PasteRequest {
            effect,
            text: Text::new("private-input-fixture").unwrap(),
        }),
        2 => ClientMessage::Mouse(MouseRequest {
            effect,
            kind: MouseKind::Move,
            button: MouseButton::None,
            column: 0,
            row: 0,
            wheel_rows: 0,
            modifiers: modifiers(),
        }),
        _ => ClientMessage::Resize(ResizeRequest {
            effect,
            dimensions: dimensions(120),
        }),
    }
}

fn mutation_receipt(
    effect: Mutation,
    resize: bool,
    disposition: ReceiptDisposition,
) -> ServerMessage {
    let reason = match disposition {
        ReceiptDisposition::Accepted => None,
        ReceiptDisposition::Denied => Some(WireError::Denied),
        ReceiptDisposition::Indeterminate => Some(WireError::Indeterminate),
    };
    if resize {
        ServerMessage::ResizeReceipt(ResizeReceipt {
            effect,
            disposition,
            dimensions: (disposition == ReceiptDisposition::Accepted).then_some(dimensions(120)),
            reason,
        })
    } else {
        ServerMessage::InputReceipt(InputReceipt {
            effect,
            disposition,
            input_serial: (disposition == ReceiptDisposition::Accepted)
                .then_some(WireU64(9_007_199_254_740_995)),
            reason,
        })
    }
}

#[test]
fn mutation_receipts_require_the_exact_pending_request_and_settle_every_outcome_once() {
    for resize in [false, true] {
        for disposition in [
            ReceiptDisposition::Accepted,
            ReceiptDisposition::Denied,
            ReceiptDisposition::Indeterminate,
        ] {
            let (mut server, mut browser) = pair(capabilities());
            bind(&mut server, &mut browser, 10);
            let mut other = scope();
            other.identity.pane = id("other-pane");
            server
                .bind_scope(other.clone(), dimensions(80), WireU64(10))
                .unwrap();
            browser
                .bind_scope(other.clone(), dimensions(80), WireU64(10))
                .unwrap();
            for target in [scope(), other.clone()] {
                server.record_lease(&target, WireU64(7), true).unwrap();
                browser.record_lease(&target, WireU64(7), true).unwrap();
            }
            let sent = effect(scope(), 7);
            let receipt = ServerFrame::new(
                Some(id("session-a")),
                mutation_receipt(sent.clone(), resize, disposition),
            )
            .unwrap();
            let bytes = encode_server(&receipt).unwrap();
            assert_eq!(
                browser.decode_response(&bytes),
                Err(WireError::UncorrelatedReceipt),
                "a bound scope and valid lease do not establish a request"
            );
            let command = mutation_request(sent.clone(), if resize { 3 } else { 1 });
            server
                .decode_request(&browser.encode_request(command.clone()).unwrap())
                .unwrap();
            assert_eq!(
                browser.encode_request(command),
                Err(WireError::InvalidState)
            );
            assert_eq!(
                browser.encode_request(mutation_request(effect(other.clone(), 7), 0)),
                Err(WireError::InvalidState),
                "an in-flight request ID is unique across panes and request families"
            );
            assert!(!format!("{browser:?}").contains("private-input-fixture"));

            let mut unknown = sent.clone();
            unknown.request_id = id("never-sent");
            let mut wrong_fence = sent.clone();
            wrong_fence.lease_fence = WireU64(8);
            let mut wrong_pane = sent.clone();
            wrong_pane.scope = other;
            for wrong in [unknown, wrong_fence, wrong_pane] {
                let frame = ServerFrame::new(
                    Some(id("session-a")),
                    mutation_receipt(wrong, resize, disposition),
                )
                .unwrap();
                assert_eq!(
                    browser.decode_response(&encode_server(&frame).unwrap()),
                    Err(WireError::UncorrelatedReceipt)
                );
                assert_eq!(
                    browser.settle_mutation_receipt(&frame),
                    Err(WireError::UncorrelatedReceipt)
                );
            }
            let wrong_kind = ServerFrame::new(
                Some(id("session-a")),
                mutation_receipt(sent.clone(), !resize, disposition),
            )
            .unwrap();
            assert_eq!(
                browser.decode_response(&encode_server(&wrong_kind).unwrap()),
                Err(WireError::UncorrelatedReceipt)
            );
            let mut wrong_session = receipt.clone();
            wrong_session.session = Some(id("other-session"));
            assert_eq!(
                browser.settle_mutation_receipt(&wrong_session),
                Err(WireError::IdentityMismatch)
            );

            // A later lease revocation cannot erase the outcome of an earlier
            // request. It still requires that request's exact original fence.
            server.record_lease(&scope(), WireU64(7), false).unwrap();
            browser.record_lease(&scope(), WireU64(7), false).unwrap();
            assert_eq!(browser.decode_response(&bytes).unwrap(), receipt);
            assert_eq!(browser.decode_response(&bytes).unwrap(), receipt);
            browser.settle_mutation_receipt(&receipt).unwrap();
            assert_eq!(
                browser.decode_response(&bytes),
                Err(WireError::UncorrelatedReceipt)
            );
            assert_eq!(
                browser.settle_mutation_receipt(&receipt),
                Err(WireError::UncorrelatedReceipt)
            );
        }
    }
}

#[test]
fn pending_mutation_capacity_is_released_only_by_settlement_or_exact_scope_retirement() {
    let (mut server, mut browser) = pair(capabilities());
    bind(&mut server, &mut browser, 10);
    let mut other = scope();
    other.identity.pane = id("other-pane");
    server
        .bind_scope(other.clone(), dimensions(80), WireU64(10))
        .unwrap();
    browser
        .bind_scope(other.clone(), dimensions(80), WireU64(10))
        .unwrap();
    for target in [scope(), other.clone()] {
        server.record_lease(&target, WireU64(7), true).unwrap();
        browser.record_lease(&target, WireU64(7), true).unwrap();
    }
    let mut pending = Vec::new();
    for index in 0..MAX_PENDING_MUTATIONS {
        let target = if index < MAX_PENDING_MUTATIONS / 2 {
            scope()
        } else {
            other.clone()
        };
        let effect = named_effect(target, 7, &format!("pending-{index}"));
        let encoded = browser
            .encode_request(mutation_request(effect.clone(), index))
            .unwrap();
        server.decode_request(&encoded).unwrap();
        pending.push(effect);
    }
    let extra = mutation_request(named_effect(other.clone(), 7, "extra"), 1);
    assert_eq!(
        browser.encode_request(extra.clone()),
        Err(WireError::LimitExceeded)
    );
    let ping = browser
        .encode_request(ClientMessage::Ping(Ping { nonce: WireU64(1) }))
        .unwrap();
    server.decode_request(&ping).unwrap();

    let settled_index = MAX_PENDING_MUTATIONS / 2;
    let receipt = ServerFrame::new(
        Some(id("session-a")),
        mutation_receipt(
            pending[settled_index].clone(),
            settled_index % 4 == 3,
            ReceiptDisposition::Denied,
        ),
    )
    .unwrap();
    let bytes = encode_server(&receipt).unwrap();
    browser.decode_response(&bytes).unwrap();
    assert_eq!(
        browser.encode_request(extra.clone()),
        Err(WireError::LimitExceeded),
        "decode-only inspection does not settle the request"
    );
    browser.settle_mutation_receipt(&receipt).unwrap();
    browser.encode_request(extra).unwrap();
    assert_eq!(
        browser.decode_response(&bytes),
        Err(WireError::UncorrelatedReceipt)
    );

    browser.unbind_scope(&scope()).unwrap();
    let retired = ServerFrame::new(
        Some(id("session-a")),
        mutation_receipt(pending[0].clone(), false, ReceiptDisposition::Accepted),
    )
    .unwrap();
    assert_eq!(
        browser.decode_response(&encode_server(&retired).unwrap()),
        Err(WireError::StaleScope)
    );
    for index in 0..MAX_PENDING_MUTATIONS / 2 {
        browser
            .encode_request(mutation_request(
                named_effect(other.clone(), 7, &format!("after-retirement-{index}")),
                index,
            ))
            .unwrap();
    }
    assert_eq!(browser.unbind_scope(&scope()), Err(WireError::StaleScope));
    assert_eq!(
        browser.encode_request(mutation_request(named_effect(other, 7, "still-full"), 1,)),
        Err(WireError::LimitExceeded),
        "retirement must not refund another pane's pending requests"
    );
}

#[test]
fn rejected_mutation_encoding_cannot_create_receipt_authority_or_consume_a_slot() {
    let (mut server, mut browser) = pair(capabilities());
    bind(&mut server, &mut browser, 10);
    browser.record_lease(&scope(), WireU64(7), true).unwrap();
    // JSON escaping makes this admitted paste exceed the frame byte limit.
    let too_large = ClientMessage::Paste(PasteRequest {
        effect: effect(scope(), 7),
        text: Text::new(&"\0".repeat(MAX_PASTE_BYTES)).unwrap(),
    });
    assert_eq!(
        browser.encode_request(too_large),
        Err(WireError::FrameTooLarge)
    );
    let receipt = ServerFrame::new(
        Some(id("session-a")),
        mutation_receipt(effect(scope(), 7), false, ReceiptDisposition::Accepted),
    )
    .unwrap();
    let bytes = encode_server(&receipt).unwrap();
    assert_eq!(
        browser.decode_response(&bytes),
        Err(WireError::UncorrelatedReceipt)
    );
    browser
        .encode_request(mutation_request(effect(scope(), 7), 1))
        .unwrap();
    browser.decode_response(&bytes).unwrap();
    browser.settle_mutation_receipt(&receipt).unwrap();
}
