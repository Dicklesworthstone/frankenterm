//! Browser application contracts: assertions inspect the installed model, not
//! only an encoder/decoder round trip or queue admission.

use frankenterm_browser_ui::terminal_model::{
    MAX_MODEL_PANES, MAX_PENDING_SNAPSHOTS, MAX_RETIRED_SCOPES, RECOVERY_INTERVAL_MS,
    SNAPSHOT_TIMEOUT_MS,
};
use frankenterm_browser_ui::{ApplyOutcome, TerminalClient, TerminalModel};
use frankenterm_terminal_wire::*;

fn id(value: &str) -> Id {
    Id::new(value).unwrap()
}
fn json(value: &impl serde::Serialize) -> String {
    serde_json::to_string(value).unwrap()
}
fn dims(columns: u16, rows: u16) -> Dimensions {
    Dimensions {
        columns,
        rows,
        pixel_width: 0,
        pixel_height: 0,
    }
}
fn cursor() -> Cursor {
    Cursor {
        column: 0,
        row: 0,
        visible: true,
        blink: false,
        shape: CursorShape::Bar,
    }
}
fn modes() -> TerminalModes {
    TerminalModes {
        alternate_screen: false,
        mouse_tracking: false,
        bracketed_paste: true,
    }
}
fn style() -> CellStyle {
    CellStyle {
        foreground: Color::Rgb([12, 34, 56]),
        background: Color::Indexed(17),
        underline_color: Color::Default,
        underline: Underline::Curly,
        attributes: STYLE_BOLD | STYLE_ITALIC | STYLE_STRIKETHROUGH,
    }
}
fn scope(pane: &str, epoch: u64) -> Scope {
    Scope {
        identity: PaneIdentity {
            host: id("host"),
            pane: id(pane),
            incarnation: id("incarnation"),
        },
        epoch: WireU64(epoch),
    }
}
fn line(row: u16, columns: u16, text: &str, link: Option<u64>) -> Line {
    let cells = (0..columns)
        .map(|column| Cell {
            column,
            text: Text::new(if column == 0 { text } else { " " }).unwrap(),
            width: 1,
            style: style(),
            hyperlink: link.map(WireU64),
            image: None,
        })
        .collect::<Vec<_>>();
    Line {
        row,
        stable_row: WireI64(i64::from(row) - 1000),
        cells: BoundedVec::try_from(cells).unwrap(),
    }
}
fn link(number: u64, tail: &str) -> Hyperlink {
    Hyperlink {
        id: WireU64(number),
        uri: Text::new(&format!("https://example.invalid/{tail}")).unwrap(),
    }
}
fn frozen(
    scope: &Scope,
    dimensions: &Dimensions,
    snapshot_id: u64,
    sequence: u64,
) -> FrozenSnapshot {
    FrozenSnapshot {
        scope: scope.clone(),
        snapshot_id: WireU64(snapshot_id),
        sequence: WireU64(sequence),
        dimensions: dimensions.clone(),
        cursor: cursor(),
        modes: modes(),
        title: Text::new("terminal").unwrap(),
        cwd: None,
        lines: BoundedVec::try_from(
            (0..dimensions.rows)
                .map(|row| line(row, dimensions.columns, "a", None))
                .collect::<Vec<_>>(),
        )
        .unwrap(),
        hyperlinks: BoundedVec::new(),
        images: BoundedVec::new(),
    }
}
fn bytes(message: ServerMessage) -> Vec<u8> {
    encode_server(&ServerFrame::new(Some(id("session")), message).unwrap()).unwrap()
}

fn state_delta(scope: &Scope, dimensions: &Dimensions, base: u64) -> Delta {
    Delta {
        scope: scope.clone(),
        base_sequence: WireU64(base),
        sequence: WireU64(base).next().unwrap(),
        modes: modes(),
        patch: GridPatch {
            dimensions: dimensions.clone(),
            cursor: cursor(),
            lines: BoundedVec::new(),
            hyperlinks: BoundedVec::new(),
            images: BoundedVec::new(),
        },
    }
}

fn title_event(scope: &Scope, title: &str) -> ServerMessage {
    ServerMessage::PaneEvent(PaneEvent {
        scope: scope.clone(),
        event: PaneEventKind::TitleChanged,
        title: Some(Text::new(title).unwrap()),
        dimensions: None,
    })
}

fn screen_title(client: &TerminalClient, scope: &Scope) -> String {
    let metadata: serde_json::Value =
        serde_json::from_str(&client.screen_metadata_json(&json(scope)).unwrap()).unwrap();
    metadata["title"].as_str().unwrap().to_owned()
}

struct Fixture {
    server: ServerSession,
    client: TerminalClient,
    scope: Scope,
    dimensions: Dimensions,
}
impl Fixture {
    fn new(columns: u16, rows: u16) -> Self {
        Self::with_capabilities(
            columns,
            rows,
            vec![
                Capability::TerminalState,
                Capability::StateDeltas,
                Capability::ResourceReferences,
                Capability::Control,
                Capability::Input,
                Capability::Resize,
                Capability::Events,
            ],
        )
    }

    fn with_capabilities(columns: u16, rows: u16, capabilities: Vec<Capability>) -> Self {
        let scope = scope("pane", 1);
        let dimensions = dims(columns, rows);
        let caps = Capabilities::try_from(capabilities).unwrap();
        let asset = Sha256::new(&"a".repeat(64)).unwrap();
        let hello = ClientFrame::new(
            None,
            ClientMessage::Hello(Hello {
                host: id("host"),
                hello_id: id("hello"),
                asset: asset.clone(),
                required: caps.clone(),
                optional: Capabilities::new(),
            }),
        )
        .unwrap();
        let mut client = TerminalClient::from_hello_frame(&encode_client(&hello).unwrap()).unwrap();
        let mut server = ServerSession::new(id("host"), id("session"), asset, caps).unwrap();
        let welcome = server.negotiate(&client.hello_frame().unwrap()).unwrap();
        client.accept_welcome(&welcome).unwrap();
        server
            .bind_scope(scope.clone(), dimensions.clone(), WireU64(0))
            .unwrap();
        client
            .bind_scope(&json(&scope), &json(&dimensions), "0")
            .unwrap();
        Self {
            server,
            client,
            scope,
            dimensions,
        }
    }
    fn publish(&self, snapshot_id: u64, sequence: u64) -> Vec<Vec<u8>> {
        self.server
            .encode_snapshot(frozen(&self.scope, &self.dimensions, snapshot_id, sequence))
            .unwrap()
            .into_frames()
    }
    fn apply(&mut self, frames: &[Vec<u8>], now_ms: u64) {
        for frame in frames {
            self.client.ingest_server(frame, now_ms).unwrap();
        }
    }
    fn text(&self) -> String {
        self.client
            .screen_text_page(&json(&self.scope), 0, self.dimensions.rows.min(64))
            .unwrap()
    }
}

#[test]
fn native_multichunk_snapshot_installs_rich_model_before_ack() {
    let mut fixture = Fixture::new(4, 65);
    let target = 9_007_199_254_740_993;
    let mut snapshot = frozen(&fixture.scope, &fixture.dimensions, 7, target);
    let mut rows = snapshot.lines.into_vec();
    let mut rich = line(0, 4, "界", Some(target));
    let mut cells = rich.cells.into_vec();
    cells[0].width = 2;
    cells[0].image = Some(WireU64(target + 2));
    cells[1].text = Text::new("").unwrap();
    cells[1].width = 0;
    cells[1].image = Some(WireU64(target + 2));
    cells[2].text = Text::new("e\u{301}").unwrap();
    cells[3].text = Text::new("z").unwrap();
    rich.cells = BoundedVec::try_from(cells).unwrap();
    rows[0] = rich.clone();
    rows[64] = line(64, 4, "z", Some(target));
    snapshot.lines = BoundedVec::try_from(rows).unwrap();
    snapshot.hyperlinks = BoundedVec::try_from(vec![link(target, "a")]).unwrap();
    snapshot.images = BoundedVec::try_from(vec![ImageReference {
        id: WireU64(target + 2),
        digest: Sha256::new(&"b".repeat(64)).unwrap(),
        pixel_width: 8,
        pixel_height: 12,
        media_type: Text::new("image/png").unwrap(),
    }])
    .unwrap();
    let frames = fixture
        .server
        .encode_snapshot(snapshot)
        .unwrap()
        .into_frames();
    assert!(
        frames.len() >= 4,
        "actual producer must emit multiple chunks"
    );
    let scope_json = json(&fixture.scope);
    let fabricated = ClientMessage::AppliedAck(AppliedAck {
        scope: fixture.scope.clone(),
        sequence: WireU64(0),
    });
    assert_eq!(
        fixture.client.encode_request(&json(&fabricated)),
        Err(WireError::StaleSequence)
    );
    assert_eq!(
        fixture.client.record_delivery(&scope_json, "0", "0"),
        Err(WireError::StaleSequence)
    );
    for frame in &frames[..frames.len() - 1] {
        fixture.client.ingest_server(frame, 100).unwrap();
        assert!(
            fixture
                .client
                .model()
                .screen(&fixture.scope)
                .unwrap()
                .is_none()
        );
        assert_eq!(fixture.client.take_applied_ack(&scope_json).unwrap(), None);
    }
    assert!(matches!(
        fixture
            .client
            .ingest_server(frames.last().unwrap(), 101)
            .unwrap(),
        ApplyOutcome::Applied { .. }
    ));
    let screen = fixture
        .client
        .model()
        .screen(&fixture.scope)
        .unwrap()
        .unwrap();
    assert_eq!(screen.sequence(), WireU64(target));
    assert_eq!(screen.lines().len(), 65);
    assert_eq!(screen.lines()[0], rich);
    assert_eq!(screen.cursor(), &cursor());
    assert_eq!(screen.modes(), &modes());
    assert_eq!(screen.hyperlinks().get(&target), Some(&link(target, "a")));
    assert_eq!(screen.images()[&(target + 2)].pixel_height, 12);
    assert_eq!(
        fixture.client.screen_text_page(&scope_json, 0, 1).unwrap(),
        "界e\u{301}z"
    );
    let row_json = fixture.client.screen_row_json(&scope_json, 0).unwrap();
    assert!(row_json.contains("9007199254740993"));
    assert!(row_json.contains("curly"));
    let ack = fixture
        .client
        .take_applied_ack(&scope_json)
        .unwrap()
        .unwrap();
    assert_eq!(
        fixture.server.decode_request(&ack),
        Err(WireError::StaleSequence)
    );
    fixture
        .server
        .record_delivery(&fixture.scope, WireU64(0), WireU64(target))
        .unwrap();
    assert_eq!(
        fixture.server.decode_request(&ack).unwrap().message,
        ClientMessage::AppliedAck(AppliedAck {
            scope: fixture.scope.clone(),
            sequence: WireU64(target)
        })
    );
    assert!(
        fixture
            .client
            .take_applied_ack(&scope_json)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        fixture
            .client
            .record_delivery(&scope_json, "0", &(target + 1).to_string()),
        Err(WireError::StaleSequence)
    );
    fixture
        .client
        .record_delivery(&scope_json, "0", &target.to_string())
        .unwrap();
}

#[test]
fn sequence_zero_is_a_real_baseline_only_after_a_snapshot() {
    let mut fixture = Fixture::new(2, 1);
    let scope_json = json(&fixture.scope);
    assert!(
        fixture
            .client
            .take_applied_ack(&scope_json)
            .unwrap()
            .is_none()
    );
    let frames = fixture.publish(1, 0);
    fixture.apply(&frames, 0);
    assert_eq!(
        fixture
            .client
            .model()
            .applied_sequence(&fixture.scope)
            .unwrap(),
        Some(WireU64(0))
    );
    let ack = fixture
        .client
        .take_applied_ack(&scope_json)
        .unwrap()
        .unwrap();
    fixture
        .server
        .record_delivery(&fixture.scope, WireU64(0), WireU64(0))
        .unwrap();
    assert_eq!(
        fixture.server.decode_request(&ack).unwrap().message,
        ClientMessage::AppliedAck(AppliedAck {
            scope: fixture.scope.clone(),
            sequence: WireU64(0)
        })
    );
}

#[test]
fn out_of_order_chunks_and_exact_duplicates_install_once() {
    let mut fixture = Fixture::new(4, 65);
    let frames = fixture.publish(1, 10);
    assert_eq!(frames.len(), 4);
    fixture.client.ingest_server(&frames[0], 1).unwrap();
    fixture.client.ingest_server(&frames[2], 2).unwrap();
    assert!(matches!(
        fixture.client.ingest_server(&frames[2], 3).unwrap(),
        ApplyOutcome::Duplicate { .. }
    ));
    fixture.client.ingest_server(&frames[1], 4).unwrap();
    fixture.client.ingest_server(&frames[3], 5).unwrap();
    let before = fixture.text();
    assert!(matches!(
        fixture.client.ingest_server(&frames[3], 6).unwrap(),
        ApplyOutcome::Duplicate { .. }
    ));
    assert!(matches!(
        fixture.client.ingest_server(&frames[1], 7).unwrap(),
        ApplyOutcome::Duplicate { .. }
    ));
    assert_eq!(fixture.text(), before);
}

#[test]
fn incomplete_or_mismatched_end_never_advances_model_or_codec() {
    for corrupt_totals in [false, true] {
        let mut fixture = Fixture::new(4, 65);
        let frames = fixture.publish(1, 10);
        fixture.client.ingest_server(&frames[0], 1).unwrap();
        fixture.client.ingest_server(&frames[1], 2).unwrap();
        if corrupt_totals {
            fixture.client.ingest_server(&frames[2], 3).unwrap();
        }
        let mut end = decode_server(frames.last().unwrap()).unwrap();
        if corrupt_totals {
            let ServerMessage::SnapshotEnd(value) = &mut end.message else {
                panic!("end");
            };
            value.total_bytes += 1;
        }
        assert_eq!(
            fixture
                .client
                .ingest_server(&encode_server(&end).unwrap(), 4),
            Err(WireError::SnapshotIncomplete)
        );
        assert!(
            fixture
                .client
                .model()
                .screen(&fixture.scope)
                .unwrap()
                .is_none()
        );
        assert!(
            fixture
                .client
                .take_applied_ack(&json(&fixture.scope))
                .unwrap()
                .is_none()
        );
        let delta = Delta {
            scope: fixture.scope.clone(),
            base_sequence: WireU64(0),
            sequence: WireU64(1),
            modes: modes(),
            patch: GridPatch {
                dimensions: fixture.dimensions.clone(),
                cursor: cursor(),
                lines: BoundedVec::try_from(vec![line(0, 4, "x", None)]).unwrap(),
                hyperlinks: BoundedVec::new(),
                images: BoundedVec::new(),
            },
        };
        assert!(
            fixture
                .client
                .decode_server(&bytes(ServerMessage::Delta(delta)))
                .is_ok(),
            "failed End must leave the codec cursor at zero"
        );
        let replacement = fixture.publish(2, 11);
        fixture.apply(&replacement, 1000);
        assert_eq!(
            fixture
                .client
                .model()
                .applied_sequence(&fixture.scope)
                .unwrap(),
            Some(WireU64(11))
        );
    }
}

#[test]
fn stale_and_foreign_frames_cannot_destroy_a_newer_snapshot() {
    let mut fixture = Fixture::new(4, 65);
    let frames = fixture.publish(2, 4);
    fixture.client.ingest_server(&frames[0], 1).unwrap();
    let mut old_start = decode_server(&frames[0]).unwrap();
    let ServerMessage::SnapshotStart(start) = &mut old_start.message else {
        panic!("start");
    };
    start.snapshot_id = WireU64(1);
    start.sequence = WireU64(3);
    assert!(matches!(
        fixture
            .client
            .ingest_server(&encode_server(&old_start).unwrap(), 2)
            .unwrap(),
        ApplyOutcome::Duplicate { .. }
    ));
    let mut old = decode_server(&frames[1]).unwrap();
    let ServerMessage::SnapshotChunk(chunk) = &mut old.message else {
        panic!("chunk");
    };
    chunk.snapshot_id = WireU64(1);
    chunk.sequence = WireU64(3);
    assert!(matches!(
        fixture
            .client
            .ingest_server(&encode_server(&old).unwrap(), 3)
            .unwrap(),
        ApplyOutcome::Duplicate { .. }
    ));
    let mut old_end = decode_server(frames.last().unwrap()).unwrap();
    let ServerMessage::SnapshotEnd(end) = &mut old_end.message else {
        panic!("end");
    };
    end.snapshot_id = WireU64(1);
    end.sequence = WireU64(3);
    assert!(matches!(
        fixture
            .client
            .ingest_server(&encode_server(&old_end).unwrap(), 4)
            .unwrap(),
        ApplyOutcome::Duplicate { .. }
    ));
    let mut foreign = decode_server(&frames[1]).unwrap();
    let ServerMessage::SnapshotChunk(chunk) = &mut foreign.message else {
        panic!("chunk");
    };
    chunk.scope.epoch = WireU64(99);
    assert_eq!(
        fixture
            .client
            .ingest_server(&encode_server(&foreign).unwrap(), 5),
        Err(WireError::StaleScope)
    );
    assert_eq!(
        fixture.client.ingest_server(b"not JSON", 6),
        Err(WireError::Malformed)
    );
    let delta = Delta {
        scope: fixture.scope.clone(),
        base_sequence: WireU64(99),
        sequence: WireU64(100),
        modes: modes(),
        patch: GridPatch {
            dimensions: fixture.dimensions.clone(),
            cursor: cursor(),
            lines: BoundedVec::try_from(vec![line(0, 4, "x", None)]).unwrap(),
            hyperlinks: BoundedVec::new(),
            images: BoundedVec::new(),
        },
    };
    let foreign_session = ServerFrame::new(
        Some(id("other-session")),
        ServerMessage::Delta(delta.clone()),
    )
    .unwrap();
    assert_eq!(
        fixture
            .client
            .ingest_server(&encode_server(&foreign_session).unwrap(), 7),
        Err(WireError::IdentityMismatch)
    );
    let mut foreign_scope = delta;
    foreign_scope.scope.identity.pane = id("other-pane");
    assert_eq!(
        fixture
            .client
            .ingest_server(&bytes(ServerMessage::Delta(foreign_scope)), 8),
        Err(WireError::StaleScope)
    );
    for frame in &frames[1..] {
        fixture.client.ingest_server(frame, 9).unwrap();
    }
    assert_eq!(
        fixture
            .client
            .model()
            .applied_sequence(&fixture.scope)
            .unwrap(),
        Some(WireU64(4))
    );
}

#[test]
fn conflicting_chunk_resources_abort_without_publishing_partial_state() {
    let mut fixture = Fixture::new(4, 65);
    let mut snapshot = frozen(&fixture.scope, &fixture.dimensions, 1, 10);
    let mut rows = snapshot.lines.into_vec();
    rows[0] = line(0, 4, "a", Some(9));
    rows[64] = line(64, 4, "z", Some(9));
    snapshot.lines = BoundedVec::try_from(rows).unwrap();
    snapshot.hyperlinks = BoundedVec::try_from(vec![link(9, "a")]).unwrap();
    let frames = fixture
        .server
        .encode_snapshot(snapshot)
        .unwrap()
        .into_frames();
    fixture.client.ingest_server(&frames[0], 1).unwrap();
    fixture.client.ingest_server(&frames[1], 2).unwrap();
    let mut conflicting = decode_server(&frames[2]).unwrap();
    let ServerMessage::SnapshotChunk(chunk) = &mut conflicting.message else {
        panic!("chunk");
    };
    chunk.patch.hyperlinks = BoundedVec::try_from(vec![link(9, "b")]).unwrap();
    assert_eq!(
        fixture
            .client
            .ingest_server(&encode_server(&conflicting).unwrap(), 3),
        Err(WireError::InvalidState)
    );
    assert!(
        fixture
            .client
            .model()
            .screen(&fixture.scope)
            .unwrap()
            .is_none()
    );
    assert!(
        fixture
            .client
            .take_applied_ack(&json(&fixture.scope))
            .unwrap()
            .is_none()
    );
}

#[test]
fn delta_preserves_untouched_rows_and_reclaims_only_unused_resources() {
    let mut fixture = Fixture::new(2, 2);
    let mut snapshot = frozen(&fixture.scope, &fixture.dimensions, 1, 10);
    snapshot.lines =
        BoundedVec::try_from(vec![line(0, 2, "a", Some(1)), line(1, 2, "b", Some(2))]).unwrap();
    snapshot.hyperlinks = BoundedVec::try_from(vec![link(1, "one"), link(2, "two")]).unwrap();
    let frames = fixture
        .server
        .encode_snapshot(snapshot)
        .unwrap()
        .into_frames();
    fixture.apply(&frames, 1);
    fixture
        .server
        .record_delivery(&fixture.scope, WireU64(0), WireU64(10))
        .unwrap();
    let delta = Delta {
        scope: fixture.scope.clone(),
        base_sequence: WireU64(10),
        sequence: WireU64(11),
        modes: modes(),
        patch: GridPatch {
            dimensions: fixture.dimensions.clone(),
            cursor: cursor(),
            lines: BoundedVec::try_from(vec![line(0, 2, "x", Some(3))]).unwrap(),
            hyperlinks: BoundedVec::try_from(vec![link(3, "three")]).unwrap(),
            images: BoundedVec::new(),
        },
    };
    let encoded = fixture
        .server
        .encode_response(ServerMessage::Delta(delta))
        .unwrap();
    fixture.client.ingest_server(&encoded, 2).unwrap();
    let screen = fixture
        .client
        .model()
        .screen(&fixture.scope)
        .unwrap()
        .unwrap();
    assert_eq!(screen.lines()[1], line(1, 2, "b", Some(2)));
    assert!(!screen.hyperlinks().contains_key(&1));
    assert_eq!(screen.hyperlinks().get(&2), Some(&link(2, "two")));
    assert_eq!(screen.hyperlinks().get(&3), Some(&link(3, "three")));
    let before = fixture.text();
    let mut bad_line = line(0, 2, "!", None);
    bad_line.stable_row = WireI64(-999);
    let bad_delta = Delta {
        scope: fixture.scope.clone(),
        base_sequence: WireU64(11),
        sequence: WireU64(12),
        modes: modes(),
        patch: GridPatch {
            dimensions: fixture.dimensions.clone(),
            cursor: cursor(),
            lines: BoundedVec::try_from(vec![bad_line]).unwrap(),
            hyperlinks: BoundedVec::new(),
            images: BoundedVec::new(),
        },
    };
    let bad_bytes = bytes(ServerMessage::Delta(bad_delta));
    assert_eq!(
        fixture.client.ingest_server(&bad_bytes, 3),
        Err(WireError::InvalidState)
    );
    assert_eq!(fixture.text(), before);
    assert_eq!(
        fixture
            .client
            .model()
            .applied_sequence(&fixture.scope)
            .unwrap(),
        Some(WireU64(11))
    );
    assert_eq!(
        fixture
            .client
            .model()
            .recovery_reason(&fixture.scope)
            .unwrap(),
        Some(ResyncReason::Gap)
    );
    assert!(
        fixture.client.decode_server(&bad_bytes).is_ok(),
        "failed application cannot advance codec baseline"
    );
    assert!(
        fixture
            .client
            .take_applied_ack(&json(&fixture.scope))
            .unwrap()
            .is_none()
    );

    // Recovery must replace the indexes as well as the visible rows. A new
    // update after resnapshot may reuse a coordinate from the discarded screen.
    let recovered = fixture.publish(2, 20);
    fixture.apply(&recovered, 4);
    let mut replacement = line(0, 2, "recovered", Some(2));
    replacement.stable_row = WireI64(42);
    let mut next = state_delta(&fixture.scope, &fixture.dimensions, 20);
    next.patch.lines = BoundedVec::try_from(vec![replacement.clone()]).unwrap();
    next.patch.hyperlinks = BoundedVec::try_from(vec![link(2, "new lifetime")]).unwrap();
    fixture
        .client
        .ingest_server(&bytes(ServerMessage::Delta(next)), 5)
        .unwrap();
    let recovered = fixture
        .client
        .model()
        .screen(&fixture.scope)
        .unwrap()
        .unwrap();
    assert_eq!(recovered.lines()[0], replacement);
    assert_eq!(recovered.hyperlinks().len(), 1);
    assert_eq!(
        recovered.hyperlinks().get(&2),
        Some(&link(2, "new lifetime"))
    );
    assert_eq!(recovered.sequence(), WireU64(21));
}

#[test]
fn incremental_row_updates_match_independently_assembled_full_snapshots() {
    use std::collections::BTreeSet;

    fn image(number: u64) -> ImageReference {
        ImageReference {
            id: WireU64(number),
            digest: Sha256::new(&format!("{number:064x}")).unwrap(),
            pixel_width: 8,
            pixel_height: 12,
            media_type: Text::new("image/png").unwrap(),
        }
    }
    fn resources(rows: &[Line]) -> (Vec<Hyperlink>, Vec<ImageReference>) {
        let links: BTreeSet<_> = rows
            .iter()
            .flat_map(|row| row.cells.as_slice())
            .filter_map(|cell| cell.hyperlink.map(|id| id.0))
            .collect();
        let images: BTreeSet<_> = rows
            .iter()
            .flat_map(|row| row.cells.as_slice())
            .filter_map(|cell| cell.image.map(|id| id.0))
            .collect();
        (
            links
                .into_iter()
                .map(|id| link(id, "shared/Ω/\"quoted\""))
                .collect(),
            images.into_iter().map(image).collect(),
        )
    }

    let mut fixture = Fixture::new(4, 8);
    let initial = fixture.publish(1, 9);
    fixture.apply(&initial, 0);
    fixture
        .server
        .record_delivery(&fixture.scope, WireU64(0), WireU64(9))
        .unwrap();
    let mut expected_rows = frozen(&fixture.scope, &fixture.dimensions, 1, 9)
        .lines
        .into_vec();
    let mut expected_cursor = cursor();
    let mut expected_modes = modes();
    for step in 0u16..40 {
        let base = 9 + u64::from(step);
        let sequence = base + 1;
        let mut changed = Vec::new();
        if step % 7 == 0 {
            // Stable rows are a permutation, so removing/reinserting one at a
            // time would erase the new owner of the next row in this swap.
            let first = usize::from(step % 8);
            let second = (first + 1) % 8;
            let coordinate = expected_rows[first].stable_row;
            expected_rows[first].stable_row = expected_rows[second].stable_row;
            expected_rows[second].stable_row = coordinate;
            changed.extend([expected_rows[first].clone(), expected_rows[second].clone()]);
        } else if step % 5 != 0 {
            let row = step % 8;
            let resource = (step % 4 != 0).then_some(u64::from(step % 3 + 1));
            let mut replacement = line(
                row,
                4,
                ["e\u{301}", "Ω", "\\", "\""][usize::from(step % 4)],
                resource,
            );
            replacement.stable_row = expected_rows[usize::from(row)].stable_row;
            let mut cells = replacement.cells.into_vec();
            for cell in &mut cells {
                cell.image = resource.map(WireU64);
            }
            replacement.cells = BoundedVec::try_from(cells).unwrap();
            expected_rows[usize::from(row)] = replacement.clone();
            changed.push(replacement);
        }
        expected_cursor.row = step % 8;
        expected_cursor.column = step % 4;
        expected_cursor.blink = !expected_cursor.blink;
        expected_modes.mouse_tracking = step % 2 == 0;
        expected_modes.bracketed_paste = step % 3 == 0;
        let (links, images) = resources(&changed);
        let delta = Delta {
            scope: fixture.scope.clone(),
            base_sequence: WireU64(base),
            sequence: WireU64(sequence),
            modes: expected_modes.clone(),
            patch: GridPatch {
                dimensions: fixture.dimensions.clone(),
                cursor: expected_cursor.clone(),
                lines: BoundedVec::try_from(changed).unwrap(),
                hyperlinks: BoundedVec::try_from(links).unwrap(),
                images: BoundedVec::try_from(images).unwrap(),
            },
        };
        let encoded = fixture
            .server
            .encode_response(ServerMessage::Delta(delta))
            .unwrap();
        fixture.client.ingest_server(&encoded, sequence).unwrap();
        fixture
            .server
            .record_delivery(&fixture.scope, WireU64(base), WireU64(sequence))
            .unwrap();

        let (links, images) = resources(&expected_rows);
        let mut snapshot = frozen(&fixture.scope, &fixture.dimensions, sequence, sequence);
        snapshot.lines = BoundedVec::try_from(expected_rows.clone()).unwrap();
        snapshot.cursor = expected_cursor.clone();
        snapshot.modes = expected_modes.clone();
        snapshot.hyperlinks = BoundedVec::try_from(links).unwrap();
        snapshot.images = BoundedVec::try_from(images).unwrap();
        let mut oracle = TerminalModel::new();
        oracle
            .bind_scope(
                fixture.scope.clone(),
                fixture.dimensions.clone(),
                WireU64(0),
            )
            .unwrap();
        for frame in fixture
            .server
            .encode_snapshot(snapshot)
            .unwrap()
            .into_frames()
        {
            oracle
                .ingest(
                    decode_server(&frame).unwrap().message,
                    frame.len(),
                    sequence,
                )
                .unwrap();
        }
        let incremental = fixture
            .client
            .model()
            .screen(&fixture.scope)
            .unwrap()
            .unwrap();
        let complete = oracle.screen(&fixture.scope).unwrap().unwrap();
        assert_eq!(incremental.lines(), complete.lines(), "step {step}");
        assert_eq!(
            incremental.hyperlinks(),
            complete.hyperlinks(),
            "step {step}"
        );
        assert_eq!(incremental.images(), complete.images(), "step {step}");
        assert_eq!(incremental.cursor(), complete.cursor(), "step {step}");
        assert_eq!(incremental.modes(), complete.modes(), "step {step}");
        for row in 0..8 {
            assert_eq!(
                fixture
                    .client
                    .model()
                    .row_json(&fixture.scope, row)
                    .unwrap(),
                oracle.row_json(&fixture.scope, row).unwrap(),
                "step {step}, row {row}"
            );
        }
        let ack = fixture
            .client
            .take_applied_ack(&json(&fixture.scope))
            .unwrap()
            .unwrap();
        let ClientMessage::AppliedAck(ack) = fixture.server.decode_request(&ack).unwrap().message
        else {
            panic!("applied ACK");
        };
        assert_eq!(ack.sequence, WireU64(sequence));
        assert!(matches!(
            fixture.client.ingest_server(&encoded, sequence).unwrap(),
            ApplyOutcome::Duplicate { .. }
        ));
        assert!(
            fixture
                .client
                .take_applied_ack(&json(&fixture.scope))
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn cursor_and_mode_deltas_preserve_rich_rows_and_ack_exact_sequence() {
    let mut fixture = Fixture::new(4, 2);
    let mut snapshot = frozen(&fixture.scope, &fixture.dimensions, 1, 9);
    snapshot.lines = BoundedVec::try_from(vec![
        line(0, 4, "e\u{301}", Some(1)),
        line(1, 4, "Ω", Some(2)),
    ])
    .unwrap();
    snapshot.hyperlinks = BoundedVec::try_from(vec![link(1, "one"), link(2, "two")]).unwrap();
    let frames = fixture
        .server
        .encode_snapshot(snapshot)
        .unwrap()
        .into_frames();
    fixture.apply(&frames, 0);
    fixture
        .server
        .record_delivery(&fixture.scope, WireU64(0), WireU64(9))
        .unwrap();
    let initial_ack = fixture
        .client
        .take_applied_ack(&json(&fixture.scope))
        .unwrap()
        .unwrap();
    fixture.server.decode_request(&initial_ack).unwrap();
    let before = fixture.text();
    let rows = fixture
        .client
        .model()
        .screen(&fixture.scope)
        .unwrap()
        .unwrap()
        .lines()
        .to_vec();

    let mut delta = state_delta(&fixture.scope, &fixture.dimensions, 9);
    delta.patch.cursor.column = 3;
    delta.patch.cursor.row = 1;
    delta.patch.cursor.visible = false;
    delta.patch.cursor.blink = true;
    delta.patch.cursor.shape = CursorShape::Block;
    let cursor_bytes = fixture
        .server
        .encode_response(ServerMessage::Delta(delta.clone()))
        .unwrap();
    assert_eq!(
        fixture.client.ingest_server(&cursor_bytes, 1).unwrap(),
        ApplyOutcome::Applied {
            scope: fixture.scope.clone(),
            sequence: WireU64(10)
        }
    );
    fixture
        .server
        .record_delivery(&fixture.scope, WireU64(9), WireU64(10))
        .unwrap();
    let ack = fixture
        .client
        .take_applied_ack(&json(&fixture.scope))
        .unwrap()
        .unwrap();
    let ClientMessage::AppliedAck(ack) = fixture.server.decode_request(&ack).unwrap().message
    else {
        panic!("applied ack");
    };
    assert_eq!(ack.sequence, WireU64(10));
    assert!(matches!(
        fixture.client.ingest_server(&cursor_bytes, 2).unwrap(),
        ApplyOutcome::Duplicate {
            sequence: WireU64(10),
            ..
        }
    ));
    assert!(
        fixture
            .client
            .take_applied_ack(&json(&fixture.scope))
            .unwrap()
            .is_none()
    );

    delta.base_sequence = WireU64(10);
    delta.sequence = WireU64(11);
    delta.modes.mouse_tracking = true;
    delta.modes.bracketed_paste = false;
    let mode_bytes = fixture
        .server
        .encode_response(ServerMessage::Delta(delta.clone()))
        .unwrap();
    fixture.client.ingest_server(&mode_bytes, 3).unwrap();
    fixture
        .server
        .record_delivery(&fixture.scope, WireU64(10), WireU64(11))
        .unwrap();
    let screen = fixture
        .client
        .model()
        .screen(&fixture.scope)
        .unwrap()
        .unwrap();
    assert_eq!(screen.sequence(), WireU64(11));
    assert_eq!(screen.cursor(), &delta.patch.cursor);
    assert_eq!(screen.modes(), &delta.modes);
    assert_eq!(screen.lines(), rows.as_slice());
    assert_eq!(screen.hyperlinks().get(&1), Some(&link(1, "one")));
    assert_eq!(screen.hyperlinks().get(&2), Some(&link(2, "two")));
    assert_eq!(fixture.text(), before);
    let ack = fixture
        .client
        .take_applied_ack(&json(&fixture.scope))
        .unwrap()
        .unwrap();
    let ClientMessage::AppliedAck(ack) = fixture.server.decode_request(&ack).unwrap().message
    else {
        panic!("applied ack");
    };
    assert_eq!(ack.sequence, WireU64(11));
}

#[test]
fn state_only_deltas_require_a_complete_contiguous_matching_baseline() {
    for scenario in ["missing", "gap", "alternate", "no_op", "pending"] {
        let mut fixture = Fixture::new(2, 2);
        if scenario != "missing" {
            let frames = fixture.publish(1, 10);
            fixture.apply(&frames, 0);
            fixture
                .client
                .take_applied_ack(&json(&fixture.scope))
                .unwrap();
        }
        if scenario == "pending" {
            let frames = fixture.publish(2, 12);
            fixture.client.ingest_server(&frames[0], 1).unwrap();
        }
        let before = fixture
            .client
            .screen_metadata_json(&json(&fixture.scope))
            .unwrap();
        let mut delta = state_delta(&fixture.scope, &fixture.dimensions, 10);
        delta.patch.cursor.column = 1;
        let expected = match scenario {
            "missing" => WireError::SnapshotIncomplete,
            "gap" => {
                delta.base_sequence = WireU64(11);
                delta.sequence = WireU64(12);
                WireError::StaleSequence
            }
            "alternate" => {
                delta.modes.alternate_screen = true;
                WireError::StaleScope
            }
            "no_op" => {
                delta.patch.cursor = cursor();
                WireError::InvalidState
            }
            "pending" => WireError::StaleSequence,
            _ => unreachable!(),
        };
        assert_eq!(
            fixture
                .client
                .ingest_server(&bytes(ServerMessage::Delta(delta)), 2),
            Err(expected),
            "{scenario}"
        );
        let old: serde_json::Value = serde_json::from_str(&before).unwrap();
        let current: serde_json::Value = serde_json::from_str(
            &fixture
                .client
                .screen_metadata_json(&json(&fixture.scope))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            current["applied_sequence"], old["applied_sequence"],
            "{scenario}"
        );
        assert_eq!(current["cursor"], old["cursor"], "{scenario}");
        assert_eq!(current["modes"], old["modes"], "{scenario}");
        assert!(
            fixture
                .client
                .take_applied_ack(&json(&fixture.scope))
                .unwrap()
                .is_none()
        );
        assert!(
            fixture
                .client
                .take_recovery_request(&json(&fixture.scope), "recover", 3)
                .unwrap()
                .is_some(),
            "{scenario} must retain a bounded recovery path"
        );
        let recovered = fixture.publish(3, 13);
        fixture.apply(&recovered, 4);
        assert_eq!(
            fixture
                .client
                .model()
                .applied_sequence(&fixture.scope)
                .unwrap(),
            Some(WireU64(13))
        );
        assert!(
            fixture
                .client
                .model()
                .recovery_reason(&fixture.scope)
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn title_events_update_live_metadata_and_survive_an_inflight_snapshot() {
    let mut fixture = Fixture::new(4, 65);
    let initial = fixture.publish(1, 10);
    fixture.apply(&initial, 0);
    fixture
        .client
        .take_applied_ack(&json(&fixture.scope))
        .unwrap();
    let before = fixture.text();
    fixture
        .client
        .ingest_server(&bytes(title_event(&fixture.scope, "working 🦀")), 1)
        .unwrap();
    assert_eq!(screen_title(&fixture.client, &fixture.scope), "working 🦀");
    assert_eq!(
        fixture
            .client
            .model()
            .applied_sequence(&fixture.scope)
            .unwrap(),
        Some(WireU64(10))
    );
    assert!(
        fixture
            .client
            .take_applied_ack(&json(&fixture.scope))
            .unwrap()
            .is_none()
    );
    assert_eq!(fixture.text(), before);

    let next = fixture.publish(2, 11);
    fixture.client.ingest_server(&next[0], 2).unwrap();
    fixture.client.ingest_server(&next[1], 3).unwrap();
    for (tick, title) in [(4, "compiling \"demo\" 🦀"), (5, "ready")] {
        fixture
            .client
            .ingest_server(&bytes(title_event(&fixture.scope, title)), tick)
            .unwrap();
        assert_eq!(screen_title(&fixture.client, &fixture.scope), title);
    }
    assert!(matches!(
        fixture.client.ingest_server(&next[0], 6).unwrap(),
        ApplyOutcome::Staged { received: 1, .. }
    ));
    fixture.apply(&next[2..], 7);
    assert_eq!(screen_title(&fixture.client, &fixture.scope), "ready");
    assert_eq!(
        fixture
            .client
            .model()
            .applied_sequence(&fixture.scope)
            .unwrap(),
        Some(WireU64(11))
    );

    let mut foreign = fixture.scope.clone();
    foreign.epoch = WireU64(2);
    assert_eq!(
        fixture
            .client
            .ingest_server(&bytes(title_event(&foreign, "foreign")), 8),
        Err(WireError::StaleScope)
    );
    assert_eq!(screen_title(&fixture.client, &fixture.scope), "ready");
    fixture
        .client
        .ingest_server(&bytes(title_event(&fixture.scope, "")), 9)
        .unwrap();
    assert_eq!(screen_title(&fixture.client, &fixture.scope), "");

    // A later Start contains newer authoritative metadata. The override is
    // scoped to its transfer and cannot pin an old title for the session.
    let later = fixture.publish(3, 12);
    fixture.apply(&later, 10);
    assert_eq!(screen_title(&fixture.client, &fixture.scope), "terminal");
}

#[test]
fn title_event_before_initial_snapshot_commit_does_not_create_a_baseline() {
    let mut fixture = Fixture::new(2, 2);
    let frames = fixture.publish(1, 10);
    fixture.client.ingest_server(&frames[0], 0).unwrap();
    fixture
        .client
        .ingest_server(&bytes(title_event(&fixture.scope, "started")), 1)
        .unwrap();
    assert!(
        fixture
            .client
            .model()
            .screen(&fixture.scope)
            .unwrap()
            .is_none()
    );
    assert!(
        fixture
            .client
            .take_applied_ack(&json(&fixture.scope))
            .unwrap()
            .is_none()
    );
    fixture.apply(&frames[1..], 2);
    assert_eq!(screen_title(&fixture.client, &fixture.scope), "started");
    assert_eq!(
        fixture
            .client
            .model()
            .applied_sequence(&fixture.scope)
            .unwrap(),
        Some(WireU64(10))
    );
}

#[test]
fn mode_switch_and_forward_gap_require_full_recovery() {
    for alternate in [false, true] {
        let mut fixture = Fixture::new(2, 2);
        let frames = fixture.publish(1, 10);
        fixture.apply(&frames, 1);
        let before = fixture.text();
        let mut changed_modes = modes();
        changed_modes.alternate_screen = alternate;
        let delta = Delta {
            scope: fixture.scope.clone(),
            base_sequence: WireU64(if alternate { 10 } else { 11 }),
            sequence: WireU64(if alternate { 11 } else { 12 }),
            modes: changed_modes,
            patch: GridPatch {
                dimensions: fixture.dimensions.clone(),
                cursor: cursor(),
                lines: BoundedVec::try_from(vec![line(0, 2, "x", None)]).unwrap(),
                hyperlinks: BoundedVec::new(),
                images: BoundedVec::new(),
            },
        };
        assert_eq!(
            fixture
                .client
                .ingest_server(&bytes(ServerMessage::Delta(delta)), 2),
            Err(if alternate {
                WireError::StaleScope
            } else {
                WireError::StaleSequence
            })
        );
        assert_eq!(fixture.text(), before);
        assert!(
            !fixture
                .client
                .model()
                .screen(&fixture.scope)
                .unwrap()
                .unwrap()
                .modes()
                .alternate_screen
        );
        let request = fixture
            .client
            .take_recovery_request(&json(&fixture.scope), "recover", 3)
            .unwrap()
            .unwrap();
        let ClientMessage::Resync(resync) = decode_client(&request).unwrap().message else {
            panic!("resync");
        };
        assert_eq!(resync.last_applied, WireU64(10));
        assert!(
            fixture
                .client
                .take_applied_ack(&json(&fixture.scope))
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn duplicates_cannot_extend_timeout_or_exceed_raw_transfer_budget() {
    let mut fixture = Fixture::new(4, 65);
    let frames = fixture.publish(1, 10);
    fixture.client.ingest_server(&frames[0], 100).unwrap();
    fixture.client.ingest_server(&frames[1], 14_000).unwrap();
    fixture.client.ingest_server(&frames[0], 15_099).unwrap();
    assert_eq!(
        fixture.client.expire_snapshots(1),
        0,
        "backwards clock keeps the high-water mark"
    );
    assert_eq!(
        fixture.client.expire_snapshots(100 + SNAPSHOT_TIMEOUT_MS),
        1
    );
    assert_eq!(
        fixture.client.ingest_server(frames.last().unwrap(), 15_101),
        Err(WireError::SnapshotIncomplete)
    );
    assert!(
        fixture
            .client
            .model()
            .screen(&fixture.scope)
            .unwrap()
            .is_none()
    );

    let mut fixture = Fixture::new(4, 65);
    let frames = fixture.publish(1, 10);
    fixture.client.ingest_server(&frames[0], 0).unwrap();
    let mut padded = frames[1].clone();
    padded.resize(MAX_FRAME_BYTES, b' ');
    let mut limited = false;
    for tick in 1..=40 {
        match fixture.client.ingest_server(&padded, tick) {
            Ok(_) => {}
            Err(WireError::LimitExceeded) => {
                limited = true;
                break;
            }
            Err(error) => panic!("unexpected raw-byte outcome: {error:?}"),
        }
    }
    assert!(
        limited,
        "duplicate raw bytes must consume the 8MiB transfer bound"
    );
    assert!(
        fixture
            .client
            .take_applied_ack(&json(&fixture.scope))
            .unwrap()
            .is_none()
    );
}

#[test]
fn terminal_state_only_client_recovers_resize_and_gap_and_retires_closed_panes() {
    let mut fixture = Fixture::with_capabilities(2, 2, vec![Capability::TerminalState]);
    let scope_json = json(&fixture.scope);
    let initial = fixture.publish(1, 10);
    fixture.apply(&initial, 0);
    fixture
        .server
        .record_delivery(&fixture.scope, WireU64(0), WireU64(10))
        .unwrap();
    let ack = fixture
        .client
        .take_applied_ack(&scope_json)
        .unwrap()
        .unwrap();
    fixture.server.decode_request(&ack).unwrap();

    let title = fixture
        .server
        .encode_response(title_event(&fixture.scope, "working"))
        .unwrap();
    fixture.client.ingest_server(&title, 1).unwrap();
    assert_eq!(screen_title(&fixture.client, &fixture.scope), "working");

    let dimensions = dims(3, 2);
    fixture
        .server
        .update_dimensions(&fixture.scope, dimensions.clone())
        .unwrap();
    let resized = fixture
        .server
        .encode_response(ServerMessage::PaneEvent(PaneEvent {
            scope: fixture.scope.clone(),
            event: PaneEventKind::Resized,
            title: None,
            dimensions: Some(dimensions.clone()),
        }))
        .unwrap();
    fixture.client.ingest_server(&resized, 2).unwrap();
    assert!(
        fixture
            .client
            .model()
            .screen(&fixture.scope)
            .unwrap()
            .is_none()
    );
    assert_eq!(fixture.client.take_applied_ack(&scope_json).unwrap(), None);
    let recovery = fixture
        .client
        .take_recovery_request(&scope_json, "resize-recovery", 3)
        .unwrap()
        .unwrap();
    assert!(matches!(
        fixture.server.decode_request(&recovery).unwrap().message,
        ClientMessage::SnapshotRequest(_)
    ));
    fixture.dimensions = dimensions;
    let resized_snapshot = fixture.publish(2, 11);
    fixture.apply(&resized_snapshot, 4);
    fixture
        .server
        .record_delivery(&fixture.scope, WireU64(10), WireU64(11))
        .unwrap();
    assert_eq!(
        fixture
            .client
            .model()
            .screen(&fixture.scope)
            .unwrap()
            .unwrap()
            .dimensions(),
        &fixture.dimensions
    );
    let ack = fixture
        .client
        .take_applied_ack(&scope_json)
        .unwrap()
        .unwrap();
    fixture.server.decode_request(&ack).unwrap();

    let gap = fixture
        .server
        .encode_response(ServerMessage::PaneEvent(PaneEvent {
            scope: fixture.scope.clone(),
            event: PaneEventKind::Gap,
            title: None,
            dimensions: None,
        }))
        .unwrap();
    fixture.client.ingest_server(&gap, 5).unwrap();
    assert_eq!(
        fixture
            .client
            .model()
            .recovery_reason(&fixture.scope)
            .unwrap(),
        Some(ResyncReason::Gap)
    );
    let recovery = fixture
        .client
        .take_recovery_request(&scope_json, "gap-recovery", 6)
        .unwrap()
        .unwrap();
    let ClientMessage::Resync(recovery) = fixture.server.decode_request(&recovery).unwrap().message
    else {
        panic!("gap recovery must retain the installed sequence");
    };
    assert_eq!(recovery.last_applied, WireU64(11));
    let recovered_snapshot = fixture.publish(3, 12);
    fixture.apply(&recovered_snapshot, 7);
    assert_eq!(
        fixture
            .client
            .model()
            .applied_sequence(&fixture.scope)
            .unwrap(),
        Some(WireU64(12))
    );
    assert_eq!(
        fixture
            .client
            .model()
            .recovery_reason(&fixture.scope)
            .unwrap(),
        None
    );

    let closed = fixture
        .server
        .encode_response(ServerMessage::PaneEvent(PaneEvent {
            scope: fixture.scope.clone(),
            event: PaneEventKind::Closed,
            title: None,
            dimensions: None,
        }))
        .unwrap();
    fixture.client.ingest_server(&closed, 8).unwrap();
    assert_eq!(
        fixture.client.take_applied_ack(&scope_json),
        Err(WireError::StaleScope)
    );
    assert_eq!(
        fixture
            .client
            .bind_scope(&scope_json, &json(&fixture.dimensions), "0"),
        Err(WireError::StaleScope)
    );
}

#[test]
fn resize_and_retirement_discard_old_baseline_and_staging() {
    let mut fixture = Fixture::new(2, 2);
    // Leave one identity slot for the pane revisited below. BrowserSession and
    // TerminalModel must compact the same history at the capacity boundary.
    for index in 0..(MAX_RETIRED_SCOPES - 1) {
        let archived = scope(&format!("archived-{index}"), 1);
        fixture
            .client
            .bind_scope(&json(&archived), &json(&dims(2, 2)), "0")
            .unwrap();
        fixture.client.unbind_scope(&json(&archived)).unwrap();
    }
    let frames = fixture.publish(1, 10);
    fixture.apply(&frames, 0);
    let next = fixture.publish(2, 11);
    fixture.client.ingest_server(&next[0], 1).unwrap();
    fixture
        .client
        .record_lease(&json(&fixture.scope), "9", true)
        .unwrap();
    fixture
        .client
        .update_dimensions(&json(&fixture.scope), &json(&dims(3, 2)))
        .unwrap();
    assert!(
        fixture
            .client
            .model()
            .screen(&fixture.scope)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        fixture.client.model().watermark(&fixture.scope).unwrap(),
        WireU64(10)
    );
    assert!(
        fixture
            .client
            .take_applied_ack(&json(&fixture.scope))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        fixture
            .client
            .record_lease(&json(&fixture.scope), "8", true),
        Err(WireError::StaleLease)
    );
    fixture.client.unbind_scope(&json(&fixture.scope)).unwrap();
    assert_eq!(
        fixture
            .client
            .bind_scope(&json(&fixture.scope), &json(&dims(2, 2)), "0"),
        Err(WireError::StaleScope)
    );
    for epoch in 2..=513 {
        let mut revisited = fixture.scope.clone();
        revisited.epoch = WireU64(epoch);
        fixture
            .client
            .bind_scope(&json(&revisited), &json(&dims(2, 2)), "0")
            .unwrap();
        fixture.client.unbind_scope(&json(&revisited)).unwrap();
    }
    for epoch in [1, 257, 513] {
        let mut stale = fixture.scope.clone();
        stale.epoch = WireU64(epoch);
        assert_eq!(
            fixture
                .client
                .bind_scope(&json(&stale), &json(&dims(2, 2)), "0"),
            Err(WireError::StaleScope)
        );
    }
    let mut replacement = fixture.scope.clone();
    replacement.epoch = WireU64(514);
    fixture
        .client
        .bind_scope(&json(&replacement), &json(&dims(2, 2)), "0")
        .unwrap();
    for stale in frames.iter().chain(&next) {
        assert_eq!(
            fixture.client.ingest_server(stale, 2),
            Err(WireError::StaleScope)
        );
    }
    let closed = bytes(ServerMessage::PaneEvent(PaneEvent {
        scope: fixture.scope.clone(),
        event: PaneEventKind::Closed,
        title: None,
        dimensions: None,
    }));
    assert_eq!(
        fixture.client.ingest_server(&closed, 2),
        Err(WireError::StaleScope)
    );
    assert_eq!(
        fixture.client.unbind_scope(&json(&fixture.scope)),
        Err(WireError::StaleScope)
    );
    assert_eq!(
        fixture
            .client
            .record_lease(&json(&fixture.scope), "9", true),
        Err(WireError::StaleScope)
    );
    assert!(
        fixture
            .client
            .model()
            .screen(&replacement)
            .unwrap()
            .is_none()
    );
    // Late frames and callbacks cannot poison the next real publication. A new
    // subscription can install a lower sequence and ACK only that new image.
    fixture.server.unbind_scope(&fixture.scope).unwrap();
    fixture
        .server
        .bind_scope(replacement.clone(), dims(2, 2), WireU64(0))
        .unwrap();
    fixture.scope = replacement;
    let current = fixture.publish(3, 1);
    fixture.apply(&current, 3);
    assert_eq!(
        fixture
            .client
            .model()
            .applied_sequence(&fixture.scope)
            .unwrap(),
        Some(WireU64(1))
    );
    assert_eq!(fixture.text(), "a \na ");
    fixture
        .server
        .record_delivery(&fixture.scope, WireU64(0), WireU64(1))
        .unwrap();
    let ack = fixture
        .client
        .take_applied_ack(&json(&fixture.scope))
        .unwrap()
        .unwrap();
    assert_eq!(
        fixture.server.decode_request(&ack).unwrap().message,
        ClientMessage::AppliedAck(AppliedAck {
            scope: fixture.scope.clone(),
            sequence: WireU64(1),
        })
    );
}

fn declared_start(
    scope: &Scope,
    dimensions: &Dimensions,
    chunks: u16,
    total_bytes: u32,
) -> SnapshotStart {
    SnapshotStart {
        scope: scope.clone(),
        snapshot_id: WireU64(1),
        sequence: WireU64(1),
        dimensions: dimensions.clone(),
        cursor: cursor(),
        modes: modes(),
        title: Text::new("").unwrap(),
        cwd: None,
        chunks,
        total_cells: dimensions.cell_count(),
        total_bytes,
    }
}

#[test]
fn pane_pending_and_aggregate_reservations_are_bounded_before_allocation() {
    let mut model = TerminalModel::new();
    for pane in 0..MAX_MODEL_PANES {
        model
            .bind_scope(scope(&format!("pane-{pane}"), 1), dims(4, 64), WireU64(0))
            .unwrap();
    }
    assert_eq!(
        model.bind_scope(scope("one-too-many", 1), dims(1, 1), WireU64(0)),
        Err(WireError::LimitExceeded)
    );
    for pane in 0..MAX_PENDING_SNAPSHOTS {
        model
            .ingest(
                ServerMessage::SnapshotStart(declared_start(
                    &scope(&format!("pane-{pane}"), 1),
                    &dims(4, 64),
                    1,
                    1000,
                )),
                200,
                0,
            )
            .unwrap();
    }
    let next_scope = scope("pane-4", 1);
    assert_eq!(
        model.ingest(
            ServerMessage::SnapshotStart(declared_start(&next_scope, &dims(4, 64), 1, 1000)),
            200,
            0
        ),
        Err(WireError::LimitExceeded)
    );
    model.abort_snapshot(&scope("pane-0", 1)).unwrap();
    model
        .ingest(
            ServerMessage::SnapshotStart(declared_start(&next_scope, &dims(4, 64), 1, 1000)),
            200,
            0,
        )
        .unwrap();

    let mut model = TerminalModel::new();
    for pane in 0..3 {
        let scope = scope(&format!("large-{pane}"), 1);
        model
            .bind_scope(scope.clone(), dims(4, 64), WireU64(0))
            .unwrap();
        let result = model.ingest(
            ServerMessage::SnapshotStart(declared_start(&scope, &dims(4, 64), 24, 6 * 1024 * 1024)),
            200,
            0,
        );
        if pane < 2 {
            assert!(result.is_ok());
        } else {
            assert_eq!(result, Err(WireError::LimitExceeded));
        }
    }
}

#[test]
fn recovery_retries_clock_exhaustion_and_tombstones_fail_closed() {
    let mut fixture = Fixture::new(1, 1);
    let scope_json = json(&fixture.scope);
    for attempt in 0..3 {
        let request = fixture
            .client
            .take_recovery_request(&scope_json, "request", attempt * RECOVERY_INTERVAL_MS)
            .unwrap()
            .unwrap();
        assert!(matches!(
            decode_client(&request).unwrap().message,
            ClientMessage::SnapshotRequest(_)
        ));
        assert!(
            fixture
                .client
                .take_recovery_request(&scope_json, "request", attempt * RECOVERY_INTERVAL_MS)
                .unwrap()
                .is_none()
        );
    }
    assert!(
        fixture
            .client
            .take_recovery_request(&scope_json, "request", 10_000)
            .unwrap()
            .is_none()
    );
    let mut model = TerminalModel::new();
    let target = scope("clock", 1);
    model
        .bind_scope(target.clone(), dims(1, 1), WireU64(0))
        .unwrap();
    assert_eq!(
        model.ingest(
            ServerMessage::SnapshotStart(declared_start(&target, &dims(1, 1), 1, 100)),
            100,
            u64::MAX
        ),
        Err(WireError::InvalidBounds)
    );
    assert!(
        model
            .recovery_request(&target, id("request"))
            .unwrap()
            .is_none()
    );

    let mut model = TerminalModel::new();
    for index in 0..=MAX_RETIRED_SCOPES {
        let target = scope(&format!("retired-{index}"), 1);
        model
            .bind_scope(target.clone(), dims(1, 1), WireU64(0))
            .unwrap();
        model.unbind_scope(&target).unwrap();
        assert!(
            model.screen(&target).is_err(),
            "history capacity cannot prevent retirement"
        );
    }
    assert_eq!(
        model.bind_scope(scope("new-pane", 1), dims(1, 1), WireU64(0)),
        Err(WireError::LimitExceeded)
    );
}

#[test]
fn mutation_receipts_remain_correlated_across_snapshot_failure_and_settle_once() {
    let mut fixture = Fixture::new(2, 2);
    let baseline = fixture.publish(1, 10);
    fixture.apply(&baseline, 0);
    fixture
        .server
        .record_delivery(&fixture.scope, WireU64(0), WireU64(10))
        .unwrap();
    let original_text = fixture.text();
    fixture
        .server
        .record_lease(&fixture.scope, WireU64(7), true)
        .unwrap();
    fixture
        .client
        .record_lease(&json(&fixture.scope), "7", true)
        .unwrap();
    let input = Mutation {
        scope: fixture.scope.clone(),
        request_id: id("pending-input"),
        lease_fence: WireU64(7),
    };
    let resize = Mutation {
        scope: fixture.scope.clone(),
        request_id: id("pending-resize"),
        lease_fence: WireU64(7),
    };
    for request in [
        ClientMessage::Paste(PasteRequest {
            effect: input.clone(),
            text: Text::new("input awaiting a receipt").unwrap(),
        }),
        ClientMessage::Resize(ResizeRequest {
            effect: resize.clone(),
            dimensions: dims(3, 2),
        }),
    ] {
        let encoded = fixture.client.encode_request(&json(&request)).unwrap();
        fixture.server.decode_request(&encoded).unwrap();
    }

    let incomplete = fixture.publish(2, 11);
    fixture.client.ingest_server(&incomplete[0], 1).unwrap();
    assert_eq!(
        fixture.client.ingest_server(incomplete.last().unwrap(), 2),
        Err(WireError::SnapshotIncomplete)
    );
    assert_eq!(fixture.text(), original_text);
    assert_eq!(
        fixture.client.model().watermark(&fixture.scope).unwrap(),
        WireU64(10)
    );

    let wrong_kind = bytes(ServerMessage::InputReceipt(InputReceipt {
        effect: resize.clone(),
        disposition: ReceiptDisposition::Accepted,
        input_serial: Some(WireU64(1)),
        reason: None,
    }));
    assert_eq!(
        fixture.client.ingest_server(&wrong_kind, 3),
        Err(WireError::UncorrelatedReceipt)
    );
    let accepted = ServerMessage::InputReceipt(InputReceipt {
        effect: input,
        disposition: ReceiptDisposition::Accepted,
        input_serial: Some(WireU64(9_007_199_254_740_995)),
        reason: None,
    });
    let indeterminate = ServerMessage::ResizeReceipt(ResizeReceipt {
        effect: resize,
        disposition: ReceiptDisposition::Indeterminate,
        dimensions: None,
        reason: Some(WireError::Indeterminate),
    });
    for receipt in [accepted, indeterminate] {
        let encoded = bytes(receipt.clone());
        // Inspection does not consume the request; application does.
        fixture.client.decode_server(&encoded).unwrap();
        assert_eq!(
            fixture.client.ingest_server(&encoded, 4).unwrap(),
            ApplyOutcome::Event { message: receipt }
        );
        assert_eq!(
            fixture.client.ingest_server(&encoded, 5),
            Err(WireError::UncorrelatedReceipt)
        );
    }
    assert_eq!(fixture.text(), original_text);
    assert_eq!(
        fixture
            .client
            .model()
            .recovery_reason(&fixture.scope)
            .unwrap(),
        Some(ResyncReason::SnapshotRejected),
        "operation receipts cannot manufacture a terminal baseline"
    );
    assert!(
        fixture
            .client
            .take_applied_ack(&json(&fixture.scope))
            .unwrap()
            .is_none()
    );
    let recovery = fixture.publish(3, 11);
    fixture.apply(&recovery, 6);
    assert_eq!(
        fixture
            .client
            .model()
            .applied_sequence(&fixture.scope)
            .unwrap(),
        Some(WireU64(11))
    );
}
