use super::capture_identity::{
    query_capture_stream_page_backend, query_capture_stream_snapshot_backend,
    query_recent_capture_stream_start_backend, record_segment_capture_backend,
};
use super::*;

fn stream_connection() -> rusqlite::Connection {
    let connection = rusqlite::Connection::open_in_memory().expect("open stream fixture");
    initialize_schema(&connection).expect("initialize stream fixture");
    connection
        .execute_batch(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed)
             VALUES (7, 'local', 1, 1, 1), (8, 'local', 1, 1, 1);",
        )
        .expect("seed stream panes");
    connection
}

fn stream_backend() -> RusqliteBackend {
    RusqliteBackend::new(stream_connection()).expect("install backend authority")
}

fn append(backend: &dyn StorageBackend, pane_id: u64, seq: u64, at: i64) -> Segment {
    insert_output_segment_with_seq_backend(
        backend,
        pane_id,
        seq,
        "stream fixture",
        None,
        None,
        at,
        "test-catalog",
    )
    .expect("allocate segment")
}

fn authority(connection: &rusqlite::Connection) -> (String, i64) {
    connection
        .query_row(
            "SELECT cursor_epoch, max_segment_id FROM segment_stream_state WHERE singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read stream authority")
}

const STREAM_CAPTURE_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const STREAM_CAPTURE_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const STREAM_CAPTURE_C: &str = "cccccccccccccccccccccccccccccccc";

fn capture_stream_fixture() -> RusqliteBackend {
    let backend = stream_backend();
    backend
        .execute_batch(
            "INSERT INTO pane_capture_bindings (capture_uuid, pane_id, created_at)
             VALUES ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 7, 1),
                    ('bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 7, 1),
                    ('cccccccccccccccccccccccccccccccc', 8, 1);
             UPDATE panes SET pane_uuid = 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'
             WHERE pane_id = 7;",
        )
        .unwrap();
    for (pane, seq, at, capture) in [
        (7, 0, 100, Some(STREAM_CAPTURE_B)),
        (7, 1, 90, Some(STREAM_CAPTURE_A)),
        (8, 0, 80, Some(STREAM_CAPTURE_C)),
        (7, 2, 70, Some(STREAM_CAPTURE_A)),
        (7, 3, 60, None),
        (7, 4, 50, Some(STREAM_CAPTURE_A)),
        (7, 5, 40, Some(STREAM_CAPTURE_B)),
    ] {
        let segment = append(&backend, pane, seq, at);
        record_segment_capture_backend(&backend, &segment, capture).unwrap();
    }
    backend
}

#[test]
fn capture_recent_window_is_not_displaced_by_reused_pane_output() {
    let backend = capture_stream_fixture();
    // More than a complete recent window belongs to the successor. A numeric
    // pane query followed by client-side filtering cannot find capture A.
    for seq in 6..=134 {
        let segment = append(&backend, 7, seq, 10);
        record_segment_capture_backend(&backend, &segment, Some(STREAM_CAPTURE_B)).unwrap();
    }
    let last = append(&backend, 8, 1, 1);
    let (numeric, numeric_after) =
        query_recent_segment_stream_start_backend(&backend, 7, SEGMENT_STREAM_RECENT_MAX).unwrap();
    assert!(numeric_after > 6);
    assert!(numeric.tail_segment_id > 6);
    for (count, expected_after) in [(1, 4), (2, 2), (3, 0), (SEGMENT_STREAM_RECENT_MAX, 0)] {
        let (snapshot, after) =
            query_recent_capture_stream_start_backend(&backend, 7, count, STREAM_CAPTURE_A)
                .unwrap();
        assert_eq!(after, expected_after);
        assert_eq!(snapshot.tail_segment_id, 6);
        assert_eq!(snapshot.max_segment_id, last.id);
        let page = query_capture_stream_page_backend(
            &backend,
            &SegmentScanQuery {
                after_id: Some(after),
                pane_id: Some(7),
                ..SegmentScanQuery::default()
            },
            STREAM_CAPTURE_A,
        )
        .unwrap();
        let expected: Vec<i64> = [2, 4, 6].into_iter().filter(|id| *id > after).collect();
        assert_eq!(
            page.segments.iter().map(|row| row.id).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(page.snapshot, snapshot);
        assert!(
            page.capture_uuids
                .values()
                .all(|uuid| uuid == STREAM_CAPTURE_A)
        );
    }
}

#[test]
fn capture_stream_scope_precedes_page_limit_and_time_filters() {
    let backend = capture_stream_fixture();
    let mut query = SegmentScanQuery {
        pane_id: Some(7),
        limit: 1,
        ..SegmentScanQuery::default()
    };
    for expected in [2, 4, 6] {
        let page = query_capture_stream_page_backend(&backend, &query, STREAM_CAPTURE_A).unwrap();
        assert_eq!(page.segments.len(), 1);
        assert_eq!(page.segments[0].id, expected);
        assert_eq!(
            page.capture_uuids.get(&expected).map(String::as_str),
            Some(STREAM_CAPTURE_A)
        );
        assert_eq!(page.snapshot.tail_segment_id, 6);
        assert_eq!(page.snapshot.max_segment_id, 7);
        query.after_id = Some(expected);
    }
    let drained = query_capture_stream_page_backend(&backend, &query, STREAM_CAPTURE_A).unwrap();
    assert!(drained.segments.is_empty());
    assert_eq!(drained.snapshot.tail_segment_id, 6);
    let page = query_capture_stream_page_backend(
        &backend,
        &SegmentScanQuery {
            pane_id: Some(7),
            since: Some(60),
            until: Some(80),
            limit: 1,
            ..SegmentScanQuery::default()
        },
        STREAM_CAPTURE_A,
    )
    .unwrap();
    assert_eq!(
        page.segments.iter().map(|row| row.id).collect::<Vec<_>>(),
        [4]
    );
    assert_eq!(page.snapshot.tail_segment_id, 6);
    assert_eq!(page.segments[0].captured_at, 70);
}

#[test]
fn capture_stream_retention_preserves_authority_without_replacement_fallback() {
    let backend = capture_stream_fixture();
    let initial = query_capture_stream_snapshot_backend(&backend, 7, STREAM_CAPTURE_A).unwrap();
    backend
        .execute("DELETE FROM output_segments WHERE id = 6")
        .unwrap();
    let (retained, after) =
        query_recent_capture_stream_start_backend(&backend, 7, 1, STREAM_CAPTURE_A).unwrap();
    assert_eq!(after, 2);
    assert_eq!(retained.tail_segment_id, 4);
    assert_eq!(retained.cursor_epoch, initial.cursor_epoch);
    assert_eq!(retained.max_segment_id, initial.max_segment_id);
    backend
        .execute("DELETE FROM output_segments WHERE id IN (2, 4)")
        .unwrap();
    let (empty, after) =
        query_recent_capture_stream_start_backend(&backend, 7, 1, STREAM_CAPTURE_A).unwrap();
    assert_eq!(after, 0);
    assert_eq!(empty.tail_segment_id, 0);
    assert_eq!(empty.max_segment_id, 7);
    let page = query_capture_stream_page_backend(
        &backend,
        &SegmentScanQuery {
            after_id: Some(6),
            pane_id: Some(7),
            ..SegmentScanQuery::default()
        },
        STREAM_CAPTURE_A,
    )
    .unwrap();
    assert!(page.segments.is_empty());
    assert!(page.capture_uuids.is_empty());
    assert_eq!(page.snapshot, empty);
    let replacement = capture_stream_fixture();
    let replacement_snapshot =
        query_capture_stream_snapshot_backend(&replacement, 7, STREAM_CAPTURE_A).unwrap();
    assert_ne!(replacement_snapshot.cursor_epoch, initial.cursor_epoch);
    backend
        .execute_batch(
            "DROP TRIGGER segment_stream_state_delete_guard; DELETE FROM segment_stream_state;",
        )
        .unwrap();
    assert!(query_capture_stream_snapshot_backend(&backend, 7, STREAM_CAPTURE_A).is_err());
    assert!(query_recent_capture_stream_start_backend(&backend, 7, 1, STREAM_CAPTURE_A).is_err());
    assert!(
        query_capture_stream_page_backend(
            &backend,
            &SegmentScanQuery {
                pane_id: Some(7),
                ..SegmentScanQuery::default()
            },
            STREAM_CAPTURE_A,
        )
        .is_err()
    );
}

#[test]
fn capture_stream_refuses_unknown_crossed_and_invalid_scopes() {
    let backend = capture_stream_fixture();
    // Schema foreign keys alone do not prove the binding and segment refer
    // to the same pane. Reads must refuse this deliberately corrupted pair.
    backend
        .execute("UPDATE output_segment_captures SET capture_uuid = 'cccccccccccccccccccccccccccccccc' WHERE segment_id = 7")
        .unwrap();
    for (pane, uuid) in [
        (7, "dddddddddddddddddddddddddddddddd"),
        (8, STREAM_CAPTURE_A),
        (7, STREAM_CAPTURE_C),
    ] {
        let (snapshot, after) =
            query_recent_capture_stream_start_backend(&backend, pane, 1, uuid).unwrap();
        assert_eq!(snapshot.tail_segment_id, 0);
        assert_eq!(snapshot.max_segment_id, 7);
        assert_eq!(after, 0);
        let page = query_capture_stream_page_backend(
            &backend,
            &SegmentScanQuery {
                pane_id: Some(pane),
                ..SegmentScanQuery::default()
            },
            uuid,
        )
        .unwrap();
        assert!(page.segments.is_empty());
        assert_eq!(page.snapshot, snapshot);
    }
    for invalid in ["", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", "not-a-uuid", "é"] {
        assert!(query_capture_stream_snapshot_backend(&backend, 7, invalid).is_err());
        assert!(query_recent_capture_stream_start_backend(&backend, 7, 1, invalid).is_err());
        assert!(
            query_capture_stream_page_backend(
                &backend,
                &SegmentScanQuery {
                    pane_id: Some(7),
                    ..SegmentScanQuery::default()
                },
                invalid,
            )
            .is_err()
        );
    }
    for count in [0, SEGMENT_STREAM_RECENT_MAX + 1, usize::MAX] {
        assert!(
            query_recent_capture_stream_start_backend(&backend, 7, count, STREAM_CAPTURE_A)
                .is_err()
        );
    }
    for query in [
        SegmentScanQuery::default(),
        SegmentScanQuery {
            pane_id: Some(u64::MAX),
            ..SegmentScanQuery::default()
        },
        SegmentScanQuery {
            pane_id: Some(7),
            after_id: Some(-1),
            ..SegmentScanQuery::default()
        },
        SegmentScanQuery {
            pane_id: Some(7),
            limit: SEGMENT_STREAM_PAGE_MAX + 1,
            ..SegmentScanQuery::default()
        },
    ] {
        assert!(query_capture_stream_page_backend(&backend, &query, STREAM_CAPTURE_A).is_err());
    }
}

#[test]
fn scoped_stream_handle_preserves_unscoped_reads_and_rejects_unpaired_uuid() {
    run_storage_async_test(async {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("capture-stream.db");
        let storage = StorageHandle::new(&path.to_string_lossy()).await.unwrap();
        let cx = crate::cx::for_testing();
        let unscoped = storage
            .get_segment_stream_snapshot_with_cx(&cx, None)
            .await
            .unwrap();
        assert_eq!(
            storage
                .get_segment_stream_snapshot_scoped_with_cx(&cx, None, None)
                .await
                .unwrap(),
            unscoped,
        );
        let page = storage
            .get_segments_stream_page_scoped_with_cx(&cx, SegmentScanQuery::default(), None)
            .await
            .unwrap();
        assert_eq!(page.snapshot, unscoped);
        assert!(page.segments.is_empty());
        let recent = storage
            .get_recent_segment_stream_start_scoped_with_cx(&cx, 7, 1, None)
            .await
            .unwrap();
        assert_eq!(
            recent,
            storage
                .get_recent_segment_stream_start_with_cx(&cx, 7, 1)
                .await
                .unwrap()
        );
        assert!(
            storage
                .get_segment_stream_snapshot_scoped_with_cx(&cx, None, Some(STREAM_CAPTURE_A))
                .await
                .is_err()
        );
        assert!(
            storage
                .get_segments_stream_page_scoped_with_cx(
                    &cx,
                    SegmentScanQuery::default(),
                    Some(STREAM_CAPTURE_A),
                )
                .await
                .is_err()
        );
        let (unknown, after) = storage
            .get_recent_segment_stream_start_scoped_with_cx(&cx, 7, 1, Some(STREAM_CAPTURE_A))
            .await
            .unwrap();
        assert_eq!(unknown, unscoped);
        assert_eq!(after, 0);
        storage.shutdown().await.unwrap();
    });
}

#[test]
fn segment_ids_survive_highest_deletion_full_prune_and_reopen() {
    run_storage_async_test(async {
        let directory = tempfile::tempdir().expect("stream directory");
        let path = directory.path().join("stream.db");
        let db_path = path.to_string_lossy().to_string();
        let storage = StorageHandle::new(&db_path).await.expect("open stream");
        storage
            .upsert_pane(PaneRecord {
                pane_id: 7,
                pane_uuid: None,
                domain: "local".into(),
                window_id: None,
                tab_id: None,
                title: None,
                cwd: None,
                tty_name: None,
                first_seen_at: 1,
                last_seen_at: 1,
                observed: true,
                ignore_reason: None,
                last_decision_at: None,
            })
            .await
            .expect("seed pane");
        let first = storage.append_segment(7, "first", None).await.unwrap();
        let second = storage.append_segment(7, "second", None).await.unwrap();
        assert!(second.id > first.id);
        let connection = rusqlite::Connection::open(&path).expect("open retention fixture");
        connection
            .execute("DELETE FROM output_segments WHERE id = ?1", [second.id])
            .expect("delete highest retained ID");
        let third = storage.append_segment(7, "third", None).await.unwrap();
        assert!(
            third.id > second.id,
            "deleted IDs cannot be allocated again"
        );

        let cx = crate::cx::for_testing();
        let before = storage
            .get_segment_stream_snapshot_with_cx(&cx, Some(7))
            .await
            .unwrap();
        assert_eq!(storage.prune_segments_before(i64::MAX).await.unwrap(), 2);
        let empty = storage
            .get_segments_stream_page_with_cx(&cx, SegmentScanQuery::default())
            .await
            .unwrap();
        assert!(empty.segments.is_empty());
        assert_eq!(empty.snapshot.cursor_epoch, before.cursor_epoch);
        assert_eq!(empty.snapshot.max_segment_id, third.id);
        assert_eq!(empty.snapshot.tail_segment_id, 0);
        storage.shutdown().await.unwrap();
        drop(storage);
        drop(connection);

        let reopened = StorageHandle::new(&db_path).await.expect("reopen stream");
        let fourth = reopened.append_segment(7, "fourth", None).await.unwrap();
        assert!(fourth.id > third.id);
        let after = reopened
            .get_segment_stream_snapshot_with_cx(&cx, Some(7))
            .await
            .unwrap();
        assert_eq!(after.cursor_epoch, before.cursor_epoch);
        assert_eq!(after.max_segment_id, fourth.id);
        reopened.shutdown().await.unwrap();
    });
}

#[test]
fn segment_allocation_guards_abort_reuse_and_preserve_rollback() {
    let connection = stream_connection();
    let epoch = authority(&connection).0;
    connection.execute_batch("BEGIN IMMEDIATE").unwrap();
    connection
        .execute(
            "INSERT INTO output_segments (id, pane_id, seq, content, content_len, captured_at)
             VALUES (50, 7, 0, 'rolledbacktoken', 15, 1)",
            [],
        )
        .unwrap();
    assert_eq!(authority(&connection).1, 50);
    connection.execute_batch("ROLLBACK").unwrap();
    assert_eq!(authority(&connection), (epoch.clone(), 0));

    connection
        .execute(
            "INSERT INTO output_segments (id, pane_id, seq, content, content_len, captured_at)
             VALUES (50, 7, 0, 'kepttoken', 9, 1)",
            [],
        )
        .unwrap();
    for sql in [
        "DELETE FROM segment_stream_state",
        "UPDATE segment_stream_state SET max_segment_id = 49",
        "UPDATE segment_stream_state SET max_segment_id = 9223372036854775808.0",
        "UPDATE segment_stream_state SET max_segment_id = 'invalid'",
        "UPDATE segment_stream_state SET cursor_epoch = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'",
        "INSERT OR REPLACE INTO segment_stream_state VALUES (1, 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 0)",
        "UPDATE output_segments SET id = 51 WHERE id = 50",
        "UPDATE output_segments SET rowid = 51 WHERE id = 50",
        "UPDATE output_segments SET _rowid_ = 51 WHERE id = 50",
        "UPDATE output_segments SET oid = 51 WHERE id = 50",
    ] {
        assert!(connection.execute(sql, []).is_err(), "must reject {sql}");
    }
    assert_eq!(authority(&connection), (epoch, 50));
    connection
        .execute("DELETE FROM output_segments", [])
        .unwrap();
    for sql in [
        "INSERT INTO output_segments (id, pane_id, seq, content, content_len, captured_at)
         VALUES (50, 7, 0, 'reusetoken', 10, 1)",
        "INSERT INTO output_segments (pane_id, seq, content, content_len, captured_at)
         VALUES (7, 0, 'reusetoken', 10, 1)",
    ] {
        assert!(connection.execute(sql, []).is_err(), "must reject ID reuse");
    }
    let remaining: i64 = connection
        .query_row("SELECT COUNT(*) FROM output_segments", [], |row| row.get(0))
        .unwrap();
    let stale_fts: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM output_segments_fts WHERE output_segments_fts MATCH 'reusetoken'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!((remaining, stale_fts), (0, 0));
    let backend = RusqliteBackend::new(connection).unwrap();
    assert_eq!(append(&backend, 7, 0, 2).id, 51);
}

#[test]
fn segment_allocator_exhaustion_fails_without_mutation() {
    let backend = stream_backend();
    backend
        .execute("UPDATE segment_stream_state SET max_segment_id = 9223372036854775807")
        .unwrap();
    let error = insert_output_segment_with_seq_backend(
        &backend,
        7,
        0,
        "never stored",
        None,
        None,
        1,
        "test-catalog",
    )
    .expect_err("exhaustion cannot wrap or reuse an ID");
    assert!(error.to_string().contains("exhausted"));
    let page = query_segments_stream_page_backend(&backend, &SegmentScanQuery::default()).unwrap();
    assert!(page.segments.is_empty());
    assert_eq!(page.snapshot.max_segment_id, i64::MAX);
    assert_eq!(page.snapshot.tail_segment_id, 0);
}

#[test]
fn recent_segment_start_counts_retained_rows_in_the_requested_pane() {
    let backend = stream_backend();
    let first = append(&backend, 7, 0, 100);
    append(&backend, 8, 0, 200);
    let second = append(&backend, 7, 1, 60);
    let last = append(&backend, 7, 2, 10);
    let foreign = append(&backend, 8, 1, 100);
    for (pane, count, expected_after, tail) in [
        (7, 1, second.id, last.id),
        (7, 2, first.id, last.id),
        (7, 3, 0, last.id),
        (7, SEGMENT_STREAM_RECENT_MAX, 0, last.id),
        (99, 2, 0, 0),
    ] {
        let (authority, after) =
            query_recent_segment_stream_start_backend(&backend, pane, count).unwrap();
        assert_eq!(after, expected_after);
        assert_eq!(authority.tail_segment_id, tail);
        assert_eq!(authority.max_segment_id, foreign.id);
        assert_eq!(
            authority,
            query_segment_stream_snapshot_backend(&backend, Some(pane)).unwrap()
        );
    }
    for count in [0, SEGMENT_STREAM_RECENT_MAX + 1] {
        assert!(query_recent_segment_stream_start_backend(&backend, 7, count).is_err());
    }
}

#[test]
fn segment_pages_bind_empty_and_scoped_rows_to_one_authority() {
    let backend = stream_backend();
    let first = append(&backend, 7, 0, 100);
    let other_pane = append(&backend, 8, 0, 100);
    let last = append(&backend, 7, 1, 90);
    let page = query_segments_stream_page_backend(
        &backend,
        &SegmentScanQuery {
            after_id: Some(first.id),
            pane_id: Some(7),
            limit: 1,
            ..SegmentScanQuery::default()
        },
    )
    .unwrap();
    assert_eq!(
        page.segments.iter().map(|row| row.id).collect::<Vec<_>>(),
        [last.id]
    );
    assert_eq!(page.snapshot.max_segment_id, last.id);
    assert_eq!(page.snapshot.tail_segment_id, last.id);
    let scoped = query_segment_stream_snapshot_backend(&backend, Some(8)).unwrap();
    assert_eq!(scoped.max_segment_id, last.id);
    assert_eq!(scoped.tail_segment_id, other_pane.id);

    for (pane_id, after_id, tail) in [(Some(7), Some(last.id), last.id), (Some(999), None, 0)] {
        let empty = query_segments_stream_page_backend(
            &backend,
            &SegmentScanQuery {
                after_id,
                pane_id,
                ..SegmentScanQuery::default()
            },
        )
        .unwrap();
        assert!(empty.segments.is_empty());
        assert_eq!(empty.snapshot.cursor_epoch, page.snapshot.cursor_epoch);
        assert_eq!(empty.snapshot.max_segment_id, last.id);
        assert_eq!(empty.snapshot.tail_segment_id, tail);
    }
    for query in [
        SegmentScanQuery {
            after_id: Some(-1),
            ..SegmentScanQuery::default()
        },
        SegmentScanQuery {
            limit: SEGMENT_STREAM_PAGE_MAX + 1,
            ..SegmentScanQuery::default()
        },
    ] {
        assert!(query_segments_stream_page_backend(&backend, &query).is_err());
    }
    let plan = backend
        .query_map_cells(
            "EXPLAIN QUERY PLAN SELECT id FROM output_segments
             WHERE pane_id = ?1 AND id > ?2 ORDER BY id LIMIT 1",
            &[ToSqlValue::Integer(7), ToSqlValue::Integer(0)],
        )
        .unwrap();
    assert!(plan.iter().any(|row| {
        CellRowReader::new(row)
            .string(3)
            .unwrap()
            .contains("idx_segments_pane_id")
    }));
}

#[test]
fn segment_stream_v53_upgrade_seeds_once_and_reopen_does_not_repair_missing_authority() {
    let connection = stream_connection();
    connection
        .execute(
            "INSERT INTO output_segments (id, pane_id, seq, content, content_len, captured_at)
             VALUES (83, 7, 0, 'legacy', 6, 1)",
            [],
        )
        .unwrap();
    connection
        .execute_batch(
            "DROP TRIGGER output_segments_monotonic_id_ai;
             DROP TRIGGER output_segments_id_update_guard;
             DROP TRIGGER segment_stream_state_insert_guard;
             DROP TRIGGER segment_stream_state_delete_guard;
             DROP TRIGGER segment_stream_state_update_guard;
             DROP TABLE segment_stream_state;
             DROP INDEX idx_segments_pane_id;
             PRAGMA user_version = 52;
             UPDATE ft_meta SET schema_version = 52 WHERE id = 1;
             DELETE FROM schema_version WHERE version = 53;",
        )
        .unwrap();
    initialize_schema(&connection).expect("upgrade legacy segment allocator");
    let installed = authority(&connection);
    assert_eq!(installed.1, 83);
    initialize_schema(&connection).expect("validate current authority");
    assert_eq!(authority(&connection), installed);
    connection
        .execute("DELETE FROM output_segments", [])
        .unwrap();
    initialize_schema(&connection).expect("empty retention does not reset authority");
    assert_eq!(authority(&connection), installed);
    let backend = RusqliteBackend::new(connection).unwrap();
    assert_eq!(append(&backend, 7, 0, 2).id, 84);
    let connection = backend.into_connection().unwrap();

    let guard_sql: String = connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = 'segment_stream_state_delete_guard'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    connection
        .execute_batch(
            "DROP TRIGGER segment_stream_state_delete_guard; DELETE FROM segment_stream_state;",
        )
        .unwrap();
    connection.execute_batch(&guard_sql).unwrap();
    assert!(
        initialize_schema(&connection).is_err(),
        "current schema cannot invent an epoch"
    );
    let count: i64 = connection
        .query_row("SELECT COUNT(*) FROM segment_stream_state", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 0);
    let backend = RusqliteBackend::new(connection).unwrap();
    assert!(query_segment_stream_snapshot_backend(&backend, None).is_err());
    assert!(query_segments_stream_page_backend(&backend, &SegmentScanQuery::default()).is_err());
    assert!(
        insert_output_segment_with_seq_backend(
            &backend,
            7,
            1,
            "must fail",
            None,
            None,
            3,
            "test-catalog",
        )
        .is_err()
    );
}

#[test]
fn segment_stream_v53_upgrade_seeds_past_a_secret_scan_checkpoint_of_freed_ids() {
    // Retention freed segments 84..=500 after a scan checkpointed at 500.
    // Seeding from the surviving MAX(id) would reissue 84 and the next
    // incremental scan would resume after 500, skipping it.
    let connection = stream_connection();
    connection
        .execute_batch(
            "INSERT INTO output_segments (id, pane_id, seq, content, content_len, captured_at)
             VALUES (83, 7, 0, 'legacy', 6, 1);
             INSERT INTO secret_scan_reports
                 (scope_hash, scope_json, report_version, last_segment_id, report_json, created_at)
             VALUES ('scope', '{}', 1, 500, '{}', 1), ('other', '{}', 1, NULL, '{}', 2);
             DROP TRIGGER output_segments_monotonic_id_ai;
             DROP TRIGGER output_segments_id_update_guard;
             DROP TRIGGER segment_stream_state_insert_guard;
             DROP TRIGGER segment_stream_state_delete_guard;
             DROP TRIGGER segment_stream_state_update_guard;
             DROP TABLE segment_stream_state;
             DROP INDEX idx_segments_pane_id;
             PRAGMA user_version = 52;
             UPDATE ft_meta SET schema_version = 52 WHERE id = 1;
             DELETE FROM schema_version WHERE version = 53;",
        )
        .unwrap();
    initialize_schema(&connection).expect("upgrade legacy segment allocator");
    assert_eq!(authority(&connection).1, 500);
    let backend = RusqliteBackend::new(connection).unwrap();
    assert_eq!(append(&backend, 7, 1, 2).id, 501);
}

#[cfg(unix)]
#[test]
fn fresh_stream_read_observes_replacement_and_never_creates_a_missing_database() {
    let directory = tempfile::tempdir().unwrap();
    let current = directory.path().join("current.db");
    let replacement = directory.path().join("replacement.db");
    let displaced = directory.path().join("displaced.db");
    let mut epochs = Vec::new();
    for path in [&current, &replacement] {
        let connection = rusqlite::Connection::open(path).unwrap();
        initialize_schema(&connection).unwrap();
        // No live writer is involved. DELETE mode avoids swapping unrelated
        // WAL sidecars while the old read pool deliberately holds its inode.
        connection
            .execute_batch("PRAGMA journal_mode = DELETE")
            .unwrap();
        epochs.push(authority(&connection).0);
    }
    assert_ne!(epochs[0], epochs[1]);
    let provider = RusqliteStorageBackendProvider::new(1);
    let db_path = current.to_string_lossy().to_string();
    let before = with_provider_read_backend(&provider, &db_path, |backend| {
        query_segment_stream_snapshot_backend(backend, None)
    })
    .unwrap();
    assert_eq!(before.cursor_epoch, epochs[0]);
    std::fs::rename(&current, &displaced).unwrap();
    assert!(
        with_provider_fresh_read_backend(&provider, &db_path, |backend| {
            query_segment_stream_snapshot_backend(backend, None)
        })
        .is_err()
    );
    assert!(
        !current.exists(),
        "a read cannot create replacement authority"
    );
    std::fs::rename(&replacement, &current).unwrap();
    let after = with_provider_fresh_read_backend(&provider, &db_path, |backend| {
        query_segments_stream_page_backend(backend, &SegmentScanQuery::default())
    })
    .unwrap();
    assert!(after.segments.is_empty());
    assert_eq!(after.snapshot.cursor_epoch, epochs[1]);
}
