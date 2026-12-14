use super::*;

const ROUTE_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const ROUTE_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn delivery_backend() -> RusqliteBackend {
    let connection = rusqlite::Connection::open_in_memory().expect("open delivery fixture");
    initialize_schema(&connection).expect("initialize delivery fixture");
    connection
        .execute_batch(
            "PRAGMA foreign_keys = ON;
             INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed)
             VALUES (7, 'local', 1, 1, 1);",
        )
        .expect("seed delivery pane");
    RusqliteBackend::new(connection).expect("install backend authority")
}

fn append_event(backend: &dyn StorageBackend, at: i64) -> i64 {
    record_event_backend(
        backend,
        &StoredEvent {
            id: 0,
            pane_id: 7,
            rule_id: "delivery.fixture".to_string(),
            agent_type: "codex".to_string(),
            event_type: "notification".to_string(),
            severity: "warning".to_string(),
            confidence: 1.0,
            extracted: None,
            matched_text: None,
            segment_id: None,
            detected_at: at,
            dedupe_key: None,
            handled_at: None,
            handled_by_workflow_id: None,
            handled_status: None,
        },
    )
    .expect("append event")
    .event_id()
}

fn history(event_id: i64) -> NotificationHistoryRecord {
    NotificationHistoryRecord {
        id: 0,
        timestamp: 1,
        event_id: Some(event_id),
        channel: "webhook".to_string(),
        title: "Agent needs attention".to_string(),
        body: "redacted notification".to_string(),
        severity: "warning".to_string(),
        status: NotificationStatus::Pending,
        error_message: None,
        acknowledged_at: None,
        acknowledged_by: None,
        action_taken: None,
        retry_count: 0,
        metadata: None,
        created_at: 1,
    }
}

fn next_cursor(
    current: &NotificationDeliveryCursor,
    event_id: i64,
) -> crate::event_stream::DurableStreamCursor {
    crate::event_stream::DurableStreamCursor {
        after_id: event_id,
        epoch: current.cursor.epoch.clone(),
    }
}

fn admit(
    backend: &dyn StorageBackend,
    current: &NotificationDeliveryCursor,
    event_id: i64,
) -> NotificationDeliveryAdmission {
    admit_notification_delivery_backend(
        backend,
        current,
        &next_cursor(current, event_id),
        Some(history(event_id)),
    )
    .expect("commit delivery admission")
    .expect("win cursor compare-and-set")
}

#[test]
fn new_route_starts_at_highwater_and_reopen_preserves_catchup() {
    let backend = delivery_backend();
    let first_id = append_event(&backend, 10);
    let original = prepare_notification_delivery_cursor_backend(&backend, ROUTE_A).unwrap();
    assert_eq!(original.cursor.after_id, first_id);
    assert_eq!(original.revision, 0);

    let second_id = append_event(&backend, 20);
    assert_eq!(
        prepare_notification_delivery_cursor_backend(&backend, ROUTE_A).unwrap(),
        original,
        "reopening must not skip events persisted while the notifier was absent"
    );
    assert_eq!(
        prepare_notification_delivery_cursor_backend(&backend, ROUTE_B)
            .unwrap()
            .cursor
            .after_id,
        second_id,
        "a different configured route must not receive historical events"
    );
}

#[test]
fn lost_admission_acknowledgement_cannot_recreate_send_permission() {
    let backend = delivery_backend();
    let before = prepare_notification_delivery_cursor_backend(&backend, ROUTE_A).unwrap();
    let event_id = append_event(&backend, 10);
    let admitted = admit(&backend, &before, event_id);
    let claim = admitted.claim.expect("new claim");
    let stored = get_notification_backend(&backend, claim.history_id()).unwrap();
    assert_eq!(stored.status, NotificationStatus::Indeterminate);
    assert_eq!(stored.retry_count, 0);
    assert!(stored.error_message.unwrap().contains("not confirmed"));
    assert!(!format!("{claim:?}").contains(&claim.attempt_token));
    drop(claim); // Crash or cancellation before the caller sees the commit.

    assert!(
        admit_notification_delivery_backend(
            &backend,
            &before,
            &next_cursor(&before, event_id),
            Some(history(event_id)),
        )
        .unwrap()
        .is_none(),
        "a stale contender cannot receive the existing claim"
    );
    let reopened = prepare_notification_delivery_cursor_backend(&backend, ROUTE_A).unwrap();
    assert_eq!(reopened.cursor.after_id, event_id);
    assert_eq!(reopened.revision, 1);
    let error = admit_notification_delivery_backend(
        &backend,
        &reopened,
        &reopened.cursor,
        Some(history(event_id)),
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("notification_delivery_already_scanned")
    );
    assert_eq!(
        count_table_where(&backend, "notification_delivery_attempts", "1=1", &[]).unwrap(),
        1
    );
}

#[test]
fn filtered_progress_is_durable_without_an_external_effect_claim() {
    let backend = delivery_backend();
    let before = prepare_notification_delivery_cursor_backend(&backend, ROUTE_A).unwrap();
    let event_id = append_event(&backend, 10);
    let advanced = admit_notification_delivery_backend(
        &backend,
        &before,
        &next_cursor(&before, event_id),
        None,
    )
    .unwrap()
    .unwrap();
    assert!(advanced.claim.is_none());
    assert_eq!(advanced.cursor.revision, 1);
    let unchanged = admit_notification_delivery_backend(
        &backend,
        &advanced.cursor,
        &advanced.cursor.cursor,
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(unchanged.cursor, advanced.cursor);
    assert!(unchanged.claim.is_none());
    assert_eq!(
        count_table_where(&backend, "notification_history", "1=1", &[]).unwrap(),
        0
    );
    assert_eq!(
        count_table_where(&backend, "notification_delivery_attempts", "1=1", &[]).unwrap(),
        0
    );
}

#[test]
fn attempt_insert_failure_rolls_back_cursor_and_history_together() {
    let backend = delivery_backend();
    let before = prepare_notification_delivery_cursor_backend(&backend, ROUTE_A).unwrap();
    let event_id = append_event(&backend, 10);
    backend
        .execute_batch(
            "CREATE TRIGGER reject_delivery_attempt
             BEFORE INSERT ON notification_delivery_attempts
             BEGIN SELECT RAISE(ABORT, 'injected attempt failure'); END;",
        )
        .unwrap();
    assert!(
        admit_notification_delivery_backend(
            &backend,
            &before,
            &next_cursor(&before, event_id),
            Some(history(event_id)),
        )
        .is_err()
    );
    assert_eq!(
        prepare_notification_delivery_cursor_backend(&backend, ROUTE_A).unwrap(),
        before
    );
    assert_eq!(
        count_table_where(&backend, "notification_history", "1=1", &[]).unwrap(),
        0
    );
    assert_eq!(
        count_table_where(&backend, "notification_delivery_attempts", "1=1", &[]).unwrap(),
        0
    );
    assert!(
        admit_notification_delivery_backend(
            &backend,
            &before,
            &next_cursor(&before, event_id),
            None,
        )
        .unwrap()
        .unwrap()
        .claim
        .is_none(),
        "a proven rollback must leave the writer usable"
    );
}

#[test]
fn terminal_settlement_requires_the_new_claim_and_cannot_be_reopened() {
    let backend = delivery_backend();
    let before = prepare_notification_delivery_cursor_backend(&backend, ROUTE_A).unwrap();
    let event_id = append_event(&backend, 10);
    let admitted = admit(&backend, &before, event_id);
    let claim = admitted.claim.unwrap();
    let wrong = NotificationDeliveryClaim {
        route_key: claim.route_key.clone(),
        cursor_epoch: claim.cursor_epoch.clone(),
        event_id: claim.event_id,
        attempt_token: "0".repeat(64),
        history_id: claim.history_id,
    };
    assert!(
        !settle_notification_delivery_backend(&backend, &wrong, NotificationStatus::Sent, None)
            .unwrap()
    );
    assert!(
        settle_notification_delivery_backend(&backend, &claim, NotificationStatus::Pending, None)
            .is_err()
    );
    assert!(
        settle_notification_delivery_backend(
            &backend,
            &claim,
            NotificationStatus::Failed,
            Some("transport_rejected"),
        )
        .unwrap()
    );
    assert_eq!(
        get_notification_backend(&backend, claim.history_id())
            .unwrap()
            .status,
        NotificationStatus::Failed
    );
    increment_notification_retry_backend(&backend, claim.history_id()).unwrap();
    assert!(
        !settle_notification_delivery_backend(&backend, &claim, NotificationStatus::Sent, None)
            .unwrap(),
        "mutable advisory history must not reopen a terminal attempt"
    );
    assert!(
        admit_notification_delivery_backend(
            &backend,
            &before,
            &next_cursor(&before, event_id),
            Some(history(event_id)),
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn history_purge_and_numeric_id_reuse_do_not_retarget_late_settlement() {
    let backend = delivery_backend();
    let before = prepare_notification_delivery_cursor_backend(&backend, ROUTE_A).unwrap();
    let event_id = append_event(&backend, 10);
    let claim = admit(&backend, &before, event_id).claim.unwrap();
    assert_eq!(purge_notification_history_backend(&backend, 2, 10).unwrap(), 1);
    let replacement_id = record_notification_backend(&backend, &history(event_id)).unwrap();
    assert_eq!(
        replacement_id,
        claim.history_id(),
        "exercise SQLite row-id reuse"
    );

    assert_eq!(delete_events_before_backend(&backend, 20, 10).unwrap(), 1);
    assert!(
        settle_notification_delivery_backend(&backend, &claim, NotificationStatus::Sent, None)
            .unwrap()
    );
    assert_eq!(
        get_notification_backend(&backend, replacement_id)
            .unwrap()
            .status,
        NotificationStatus::Pending,
        "late settlement must not update a new history record with a recycled ID"
    );
    assert_eq!(
        backend
            .query_map_typed(
                "SELECT state, history_id IS NULL FROM notification_delivery_attempts",
                &[],
            )
            .unwrap(),
        vec![vec!["sent".to_string(), "1".to_string()]]
    );
    assert_eq!(
        prepare_notification_delivery_cursor_backend(&backend, ROUTE_A)
            .unwrap()
            .cursor
            .after_id,
        event_id
    );
}

#[test]
fn retention_between_stream_read_and_admission_blocks_both_send_and_checkpoint() {
    let backend = delivery_backend();
    let before = prepare_notification_delivery_cursor_backend(&backend, ROUTE_A).unwrap();
    let first_id = append_event(&backend, 10);
    let held_id = append_event(&backend, 100);
    assert_eq!(delete_events_before_backend(&backend, 50, 10).unwrap(), 1);
    for record in [Some(history(first_id)), None] {
        let error = admit_notification_delivery_backend(
            &backend,
            &before,
            &next_cursor(&before, first_id),
            record,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("notification_delivery_retention_expired")
        );
    }
    let error = admit_notification_delivery_backend(
        &backend,
        &before,
        &next_cursor(&before, held_id),
        Some(history(held_id)),
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("notification_delivery_retention_expired")
    );
    assert_eq!(
        prepare_notification_delivery_cursor_backend(&backend, ROUTE_A).unwrap(),
        before,
        "a retained held row cannot conceal an intervening pruned event"
    );
    assert_eq!(
        count_table_where(&backend, "notification_history", "1=1", &[]).unwrap(),
        0
    );
}

#[test]
fn epoch_rotation_never_silently_resets_an_existing_route() {
    let backend = delivery_backend();
    append_event(&backend, 10);
    let before = prepare_notification_delivery_cursor_backend(&backend, ROUTE_A).unwrap();
    backend
        .execute_batch(
            "BEGIN IMMEDIATE;
             INSERT INTO event_retention_rotation_authorizations (singleton) VALUES (1);
             UPDATE event_retention_state
             SET cursor_epoch = lower(hex(randomblob(16))),
                 legacy_history_complete = 0, evidence_from_event_id = max_event_id + 1
             WHERE singleton = 1;
             DELETE FROM event_retention_rotation_authorizations;
             COMMIT;",
        )
        .unwrap();
    let live = prepare_notification_delivery_cursor_backend(&backend, ROUTE_B).unwrap();
    assert_ne!(live.cursor.epoch, before.cursor.epoch);
    for next in [&before.cursor, &live.cursor] {
        let error =
            admit_notification_delivery_backend(&backend, &before, next, None).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("notification_delivery_epoch_changed")
        );
    }
    assert_eq!(
        prepare_notification_delivery_cursor_backend(&backend, ROUTE_A).unwrap(),
        before
    );
}

#[test]
fn invalid_payload_and_future_cursor_never_advance_admission() {
    let backend = delivery_backend();
    assert!(prepare_notification_delivery_cursor_backend(&backend, "not-a-route").is_err());
    let before = prepare_notification_delivery_cursor_backend(&backend, ROUTE_A).unwrap();
    let event_id = append_event(&backend, 10);
    let mut oversized = history(event_id);
    oversized.body = "x".repeat(64 * 1024 + 1);
    assert!(
        admit_notification_delivery_backend(
            &backend,
            &before,
            &next_cursor(&before, event_id),
            Some(oversized),
        )
        .is_err()
    );
    assert!(
        admit_notification_delivery_backend(
            &backend,
            &before,
            &next_cursor(&before, event_id + 1),
            None,
        )
        .unwrap_err()
        .to_string()
        .contains("notification_delivery_cursor_changed")
    );
    assert_eq!(
        prepare_notification_delivery_cursor_backend(&backend, ROUTE_A).unwrap(),
        before
    );
}

#[test]
fn unknown_historical_status_is_not_reported_as_safe_to_retry() {
    let backend = delivery_backend();
    let history_id = record_notification_backend(&backend, &history(1)).unwrap();
    backend
        .execute("UPDATE notification_history SET status = 'future_delivery_state'")
        .unwrap();
    assert_eq!(
        get_notification_backend(&backend, history_id)
            .unwrap()
            .status,
        NotificationStatus::Indeterminate
    );
}

#[test]
fn migration_56_matches_fresh_schema_and_rejects_unsettled_terminal_states() {
    let migration = MIGRATIONS
        .iter()
        .find(|migration| migration.version == 56)
        .unwrap();
    assert!(migration.down_sql.is_none(), "no replay-authority rollback");
    let fresh = rusqlite::Connection::open_in_memory().unwrap();
    initialize_schema(&fresh).unwrap();
    let upgraded = rusqlite::Connection::open_in_memory().unwrap();
    upgraded
        .execute_batch("CREATE TABLE notification_history (id INTEGER PRIMARY KEY);")
        .unwrap();
    upgraded.execute_batch(migration.up_sql).unwrap();
    for name in [
        "notification_delivery_cursors",
        "notification_delivery_attempts",
        "idx_notification_delivery_history",
    ] {
        let definition = |connection: &rusqlite::Connection| -> String {
            connection
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE name = ?1",
                    [name],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(definition(&fresh), definition(&upgraded), "{name}");
    }
    upgraded
        .execute(
            "INSERT INTO notification_delivery_cursors
             VALUES (?1, ?2, 0, 0, 1)",
            rusqlite::params![ROUTE_A, "a".repeat(32)],
        )
        .unwrap();
    assert!(
        upgraded
            .execute(
                "INSERT INTO notification_delivery_attempts
                 (route_key, cursor_epoch, event_id, attempt_token, state, started_at, settled_at)
                 VALUES (?1, ?2, 1, ?3, 'sent', 1, NULL)",
                rusqlite::params![ROUTE_A, "a".repeat(32), "c".repeat(64)],
            )
            .is_err(),
        "SQLite NULL checks must not permit a terminal state without settlement"
    );
}
