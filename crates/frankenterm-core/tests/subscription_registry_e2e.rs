//! Real-service IPC and portable robot API E2E acceptance tests for
//! authoritative `SubscriptionRegistry` wiring (FrankenOS audit / #168).

#![cfg(unix)]
#![recursion_limit = "256"]

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use frankenterm_core::config::{IpcAuthToken, IpcScope};
use frankenterm_core::event_stream::{
    DurableStreamCursor, SUBSCRIPTION_QUERY_VERSION, SubscriptionQueryRequest,
    SubscriptionRegistry, SubscriptionRegistryStatus, SubscriptionState,
    SubscriptionTerminationReason,
};
use frankenterm_core::events::{Event, EventBus};
use frankenterm_core::ipc::{IpcAuth, IpcClient, IpcHandlerContext, IpcServer};
use frankenterm_core::robot_types::{
    EventSubscriptionsData, RobotResponse, query_robot_subscriptions,
    robot_subscriptions_from_ipc_response,
};
use frankenterm_core::runtime_async::mpsc;
use frankenterm_core::runtime_async::{CompatRuntime, RuntimeBuilder};
use frankenterm_core::storage::{PaneRecord, StorageHandle, StoredEvent};

fn run_async<F>(future: F)
where
    F: std::future::Future<Output = ()>,
{
    let runtime = RuntimeBuilder::current_thread()
        .enable_all()
        .build()
        .expect("build compat runtime");
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runtime.block_on(future);
    }));
    frankenterm_core::runtime_async::test_support::finish_test_runtime(runtime, result);
}

fn make_token(token: &str, scopes: Vec<IpcScope>, visibility_scope: Option<&str>) -> IpcAuthToken {
    IpcAuthToken {
        token: token.to_string(),
        scopes,
        expires_at_ms: None,
        visibility_scope: visibility_scope.map(str::to_string),
    }
}

async fn setup_storage(dir: &Path) -> (Arc<StorageHandle>, DurableStreamCursor) {
    let db_path = dir.join("events.db");
    let storage = Arc::new(
        StorageHandle::new(&db_path.to_string_lossy())
            .await
            .expect("open storage"),
    );
    storage
        .upsert_pane(PaneRecord {
            pane_id: 7,
            pane_uuid: None,
            domain: "local".to_string(),
            window_id: None,
            tab_id: None,
            title: None,
            cwd: None,
            tty_name: None,
            first_seen_at: 1_700_000_000_000,
            last_seen_at: 1_700_000_000_000,
            observed: true,
            ignore_reason: None,
            last_decision_at: None,
        })
        .await
        .expect("upsert fixture pane");
    let snap = storage
        .get_event_retention_snapshot()
        .await
        .expect("retention snapshot");
    let cursor = DurableStreamCursor {
        after_id: snap.max_event_id,
        epoch: snap.cursor_epoch,
    };
    (storage, cursor)
}

fn stored_event(seq: i64, payload_len: usize) -> StoredEvent {
    StoredEvent {
        id: 0,
        pane_id: 7,
        rule_id: format!("codex.subreg.{seq}"),
        agent_type: "codex".to_string(),
        event_type: "usage.reached".to_string(),
        severity: "warning".to_string(),
        confidence: 0.95,
        extracted: Some(serde_json::json!({ "seq": seq })),
        matched_text: Some("x".repeat(payload_len)),
        segment_id: None,
        detected_at: 1_700_000_000_000 + seq,
        dedupe_key: None,
        handled_at: None,
        handled_by_workflow_id: None,
        handled_status: None,
    }
}

async fn query_subscriptions(
    client: &IpcClient,
    cx: &frankenterm_core::cx::Cx,
    req: SubscriptionQueryRequest,
) -> EventSubscriptionsData {
    let resp = client
        .list_subscriptions_with_cx(cx, req)
        .await
        .expect("IPC list_subscriptions transport");
    assert!(resp.ok, "expected ok IPC response, got: {resp:?}");
    serde_json::from_value(resp.data.expect("response data")).expect("decode subscriptions data")
}

async fn wait_for_value<T, F, Fut>(timeout: Duration, mut check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(val) = check().await {
            return val;
        }
        assert!(
            Instant::now() < deadline,
            "condition did not yield a value within {timeout:?}"
        );
        frankenterm_core::runtime_async::sleep(Duration::from_millis(15)).await;
    }
}

async fn wait_until<F, Fut>(timeout: Duration, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + timeout;
    loop {
        if check().await {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "condition did not become true within {timeout:?}"
        );
        frankenterm_core::runtime_async::sleep(Duration::from_millis(15)).await;
    }
}

#[test]
fn acceptance_1_catchup_active_delivery_and_forced_gap_verify_ids_and_positions() {
    run_async(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let cx = frankenterm_core::cx::Cx::current().expect("runtime cx");

        // 1. Differentiate an unavailable registry from a verified empty result.
        let unavail_sock = dir.path().join("unavail.sock");
        let unavail_server = IpcServer::bind_with_cx(&cx, &unavail_sock)
            .await
            .expect("bind unavailable-registry server");
        let (unavail_tx, unavail_rx) = mpsc::channel(1);
        let unavail_ctx =
            IpcHandlerContext::new(Arc::new(EventBus::new(8))).without_subscription_registry();
        let unavail_server_cx = cx.clone();
        let unavail_handle = frankenterm_core::runtime_async::task::spawn(async move {
            unavail_server
                .run_with_handler_context_with_cx(&unavail_server_cx, unavail_ctx, unavail_rx)
                .await;
        });

        let unavail_client = IpcClient::new(&unavail_sock);
        let req = SubscriptionQueryRequest::default();
        let unavail_ipc = unavail_client
            .list_subscriptions_with_cx(&cx, req.clone())
            .await
            .expect("query unavailable registry");
        assert!(!unavail_ipc.ok);
        assert_eq!(
            unavail_ipc.error_code.as_deref(),
            Some("robot.subscriptions.unavailable")
        );
        let unavail_robot = robot_subscriptions_from_ipc_response(&req, Ok(unavail_ipc), 1);
        assert!(!unavail_robot.ok);
        assert_eq!(
            unavail_robot.error_code.as_deref(),
            Some("robot.subscriptions.unavailable")
        );
        assert_eq!(
            unavail_robot
                .error_data
                .as_ref()
                .and_then(|d| d.get("registry_status"))
                .and_then(serde_json::Value::as_str),
            Some("unavailable")
        );
        let _ = unavail_tx.reserve(&cx).await.map(|p| p.send(()));
        let _ = unavail_handle.await;

        // 2. Start live service with storage + small EventBus (for deterministic gap) + auth.
        let (storage, start_cursor) = setup_storage(dir.path()).await;
        let sock = dir.path().join("live.sock");
        let server = IpcServer::bind_with_cx(&cx, &sock)
            .await
            .expect("bind live server");
        let event_bus = Arc::new(EventBus::new(2));
        let registry = Arc::new(SubscriptionRegistry::new());
        let auth = IpcAuth::new(vec![
            make_token("tok-alpha-sub", vec![IpcScope::Read], Some("alpha")),
            make_token("tok-alpha-obs", vec![IpcScope::Read], Some("alpha")),
        ]);
        let ctx = IpcHandlerContext::with_auth(Arc::clone(&event_bus), None, Some(auth))
            .with_event_storage(Arc::clone(&storage))
            .with_subscription_registry(Arc::clone(&registry));
        let (shutdown_tx, shutdown_rx) = mpsc::channel(1);
        let srv_cx = cx.clone();
        let srv_handle = frankenterm_core::runtime_async::task::spawn(async move {
            server
                .run_with_handler_context_with_cx(&srv_cx, ctx, shutdown_rx)
                .await;
        });

        let observer = IpcClient::with_token(&sock, "tok-alpha-obs");
        // Verified empty registry (available, 0 active).
        let empty = query_subscriptions(&observer, &cx, SubscriptionQueryRequest::default()).await;
        assert_eq!(empty.registry_status, SubscriptionRegistryStatus::Available);
        assert_eq!(empty.active_count, 0);
        assert!(empty.subscriptions.is_empty());
        assert_eq!(
            empty.registry_instance_id.as_deref(),
            Some(registry.instance_id())
        );

        // Version and bound validation fail closed.
        let bad_ver = observer
            .list_subscriptions_with_cx(
                &cx,
                SubscriptionQueryRequest {
                    version: SUBSCRIPTION_QUERY_VERSION + 1,
                    ..Default::default()
                },
            )
            .await
            .expect("bad version request");
        assert!(!bad_ver.ok);
        assert_eq!(
            bad_ver.error_code.as_deref(),
            Some("robot.subscriptions.unsupported_version")
        );
        let bad_limit = observer
            .list_subscriptions_with_cx(
                &cx,
                SubscriptionQueryRequest {
                    limit: Some(0),
                    ..Default::default()
                },
            )
            .await
            .expect("zero limit request");
        assert!(!bad_limit.ok);
        assert_eq!(
            bad_limit.error_code.as_deref(),
            Some("robot.subscriptions.invalid_limit")
        );

        // Seed 68 stored events with 16 KiB matched_text (~1.1 MiB total) so the
        // server hits real socket backpressure mid-catch-up (>1 page and >socket buffer).
        let mut stored_ids = Vec::with_capacity(68);
        for seq in 1..=68 {
            let id = storage
                .record_event(stored_event(seq, 16 * 1024))
                .await
                .expect("record backlog event");
            stored_ids.push(id);
        }

        // Subscribe through public client from start_cursor (behind all 68 events).
        let subscriber_client = IpcClient::with_token(&sock, "tok-alpha-sub");
        let mut stream = subscriber_client
            .subscribe_events_from_cursor_with_cx(
                &cx,
                Some(start_cursor.clone()),
                Some(7),
                Some("warning".to_string()),
                None,
                0,
            )
            .await
            .expect("open durable subscription");

        // Phase A: Initial catch-up observed from another authorized client.
        let catchup_sub = wait_for_value(Duration::from_secs(5), || async {
            let snap =
                query_subscriptions(&observer, &cx, SubscriptionQueryRequest::default()).await;
            snap.subscriptions
                .into_iter()
                .find(|sub| sub.state == SubscriptionState::CatchingUp)
        })
        .await;
        let sub_id = catchup_sub.id;
        let sub_key = catchup_sub.subscription_key.clone();
        assert_eq!(catchup_sub.state, SubscriptionState::CatchingUp);
        assert_eq!(
            catchup_sub.cursor_epoch.as_deref(),
            Some(start_cursor.epoch.as_str())
        );
        assert!(
            catchup_sub.cursor.after_id < *stored_ids.last().unwrap(),
            "during catch-up cursor {} must trail tail {}",
            catchup_sub.cursor.after_id,
            stored_ids.last().unwrap()
        );
        assert_eq!(catchup_sub.filter.pane_ids, vec![7]);

        // Phase B: Drain backlog + verify transition to Active with exact event position.
        let mut received_ids = Vec::with_capacity(68);
        while received_ids.len() < stored_ids.len() {
            let line = stream
                .next_line_with_cx(&cx)
                .await
                .expect("read backlog line")
                .expect("expected backlog record");
            let val: serde_json::Value = serde_json::from_str(&line).expect("json record");
            if val["type"] == "event" {
                received_ids.push(val["id"].as_i64().expect("stored event id"));
            }
        }
        assert_eq!(received_ids, stored_ids);

        let active_sub = wait_for_value(Duration::from_secs(5), || async {
            let snap = query_subscriptions(
                &observer,
                &cx,
                SubscriptionQueryRequest {
                    subscription_id: Some(sub_id),
                    ..Default::default()
                },
            )
            .await;
            snap.subscriptions.into_iter().find(|sub| {
                sub.state == SubscriptionState::Active
                    && sub.cursor.after_id == *stored_ids.last().unwrap()
                    && sub.events_delivered == stored_ids.len() as u64
            })
        })
        .await;
        assert_eq!(active_sub.id, sub_id);
        assert_eq!(active_sub.subscription_key, sub_key);
        assert_eq!(active_sub.lag_events, 0);

        // Live event after catch-up advances authoritative cursor & count.
        let live_id = storage
            .record_event(stored_event(69, 64))
            .await
            .expect("record live event");
        loop {
            let line = stream
                .next_line_with_cx(&cx)
                .await
                .expect("read live event")
                .expect("expected live event line");
            let val: serde_json::Value = serde_json::from_str(&line).expect("parse live record");
            if val["type"] == "event" && val["id"].as_i64() == Some(live_id) {
                break;
            }
        }
        wait_until(Duration::from_secs(5), || async {
            let snap = query_subscriptions(
                &observer,
                &cx,
                SubscriptionQueryRequest {
                    subscription_id: Some(sub_id),
                    ..Default::default()
                },
            )
            .await;
            snap.subscriptions
                .first()
                .is_some_and(|s| s.cursor.after_id == live_id && s.events_delivered == 69)
        })
        .await;

        // Phase C: Force broadcast lag gap and verify Behind + gap counters.
        for burst in 0..8 {
            let _ = event_bus.publish(Event::PaneDisappeared {
                pane_id: 100 + burst,
            });
        }
        let mut saw_gap_missed = None;
        for _ in 0..16 {
            let line = stream
                .next_line_with_cx(&cx)
                .await
                .expect("read gap line")
                .expect("expected gap record");
            let val: serde_json::Value = serde_json::from_str(&line).expect("parse record");
            if val["type"] == "gap" {
                saw_gap_missed = val["missed_count"].as_u64();
                break;
            }
        }
        let missed = saw_gap_missed.expect("subscriber received forced gap record");
        assert!(missed > 0);

        let gap_snap = query_subscriptions(
            &observer,
            &cx,
            SubscriptionQueryRequest {
                subscription_id: Some(sub_id),
                ..Default::default()
            },
        )
        .await;
        let behind_sub = &gap_snap.subscriptions[0];
        assert_eq!(behind_sub.id, sub_id);
        assert_eq!(behind_sub.subscription_key, sub_key);
        assert_eq!(behind_sub.state, SubscriptionState::Behind);
        assert!(behind_sub.gap_count >= 1);
        assert!(behind_sub.missed_events_total >= missed);
        assert_eq!(behind_sub.last_gap_missed, Some(missed));
        assert!(behind_sub.last_gap_at_ms.is_some());

        drop(stream);
        let _ = shutdown_tx.reserve(&cx).await.map(|p| p.send(()));
        let _ = srv_handle.await;
        storage.shutdown().await.expect("shutdown storage");
    });
}

#[test]
fn acceptance_2_cancellation_disconnect_failed_registration_restart_reconnect_and_no_lost_gap() {
    run_async(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let cx = frankenterm_core::cx::Cx::current().expect("runtime cx");
        let (storage, start_cursor) = setup_storage(dir.path()).await;
        let sock = dir.path().join("lifecycle.sock");

        // Worker 1 with max_active = 1 so we exercise failed registration cleanly.
        let server1 = IpcServer::bind_with_cx(&cx, &sock)
            .await
            .expect("bind worker 1");
        let bus1 = Arc::new(EventBus::new(2));
        let reg1 = Arc::new(SubscriptionRegistry::with_limits(1, 32));
        let ctx1 = IpcHandlerContext::new(Arc::clone(&bus1))
            .with_event_storage(Arc::clone(&storage))
            .with_subscription_registry(Arc::clone(&reg1));
        let (shutdown1_tx, shutdown1_rx) = mpsc::channel(1);
        let srv1_cx = cx.clone();
        let srv1_handle = frankenterm_core::runtime_async::task::spawn(async move {
            server1
                .run_with_handler_context_with_cx(&srv1_cx, ctx1, shutdown1_rx)
                .await;
        });

        let client = IpcClient::new(&sock);

        // 1. Abrupt disconnect on an idle subscription (heartbeat = 0):
        //    must be removed promptly with zero ghost subscriptions.
        let mut sub_abrupt = client
            .subscribe_events_with_cx(&cx, None, None, None, 0)
            .await
            .expect("open abrupt-disconnect stream");
        let _baseline = sub_abrupt
            .next_line_with_cx(&cx)
            .await
            .expect("baseline line")
            .expect("baseline json");
        let snap = query_subscriptions(&client, &cx, SubscriptionQueryRequest::default()).await;
        assert_eq!(snap.active_count, 1);
        let abrupt_id = snap.subscriptions[0].id;

        // Drop client stream abruptly with no events or heartbeats.
        drop(sub_abrupt);
        wait_until(Duration::from_secs(5), || async {
            let snap = query_subscriptions(&client, &cx, SubscriptionQueryRequest::default()).await;
            snap.active_count == 0
        })
        .await;
        let ended = query_subscriptions(
            &client,
            &cx,
            SubscriptionQueryRequest {
                subscription_id: Some(abrupt_id),
                include_ended: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(ended.active_count, 0);
        assert_eq!(ended.subscriptions[0].id, abrupt_id);
        assert_eq!(
            ended.subscriptions[0].state,
            SubscriptionState::Disconnected
        );
        assert_eq!(
            ended.subscriptions[0].termination_reason,
            Some(SubscriptionTerminationReason::ClientDisconnected)
        );
        assert!(ended.subscriptions[0].ended_at_ms.is_some());

        // 2. Cancelled subscription client leaves no ghost entry.
        let cancel_cx = frankenterm_core::cx::for_testing();
        let mut sub_cancel = client
            .subscribe_events_with_cx(&cancel_cx, None, None, None, 0)
            .await
            .expect("open cancel stream");
        let _baseline = sub_cancel
            .next_line_with_cx(&cancel_cx)
            .await
            .expect("cancel baseline")
            .expect("cancel baseline json");
        cancel_cx.cancel_with(
            frankenterm_core::outcome::CancelKind::User,
            Some("test cancel"),
        );
        let read_err = sub_cancel.next_line_with_cx(&cancel_cx).await;
        assert!(read_err.is_err(), "cancelled read must abort");
        drop(sub_cancel);
        wait_until(Duration::from_secs(5), || async {
            query_subscriptions(&client, &cx, SubscriptionQueryRequest::default())
                .await
                .active_count
                == 0
        })
        .await;

        // 3. Failed registration (capacity = 1) fails closed with typed error and no ghost entry.
        let mut sub_primary = client
            .subscribe_events_from_cursor_with_cx(
                &cx,
                Some(start_cursor.clone()),
                None,
                None,
                None,
                0,
            )
            .await
            .expect("open primary stream");
        wait_until(Duration::from_secs(5), || async {
            query_subscriptions(&client, &cx, SubscriptionQueryRequest::default())
                .await
                .active_count
                == 1
        })
        .await;
        let before_snap =
            query_subscriptions(&client, &cx, SubscriptionQueryRequest::default()).await;
        let id_before = before_snap.subscriptions[0].id;
        let key_before = before_snap.subscriptions[0].subscription_key.clone();
        let inst_before = before_snap
            .registry_instance_id
            .clone()
            .expect("worker 1 instance id");

        let mut sub_rejected = client
            .subscribe_events_with_cx(&cx, None, None, None, 0)
            .await
            .expect("connect second stream");
        let err_line = sub_rejected
            .next_line_with_cx(&cx)
            .await
            .expect("read registration error line")
            .expect("registration error json");
        let err_json: serde_json::Value = serde_json::from_str(&err_line).expect("parse error");
        assert_eq!(err_json["type"], "error");
        assert_eq!(err_json["code"], "ipc.subscribe_events.registration_failed");
        assert_eq!(err_json["terminal"], true);
        assert_eq!(
            sub_rejected
                .next_line_with_cx(&cx)
                .await
                .expect("read eof after terminal error"),
            None
        );
        drop(sub_rejected);

        let after_reject =
            query_subscriptions(&client, &cx, SubscriptionQueryRequest::default()).await;
        assert_eq!(after_reject.active_count, 1);
        assert_eq!(after_reject.subscriptions[0].id, id_before);

        // Force a gap on primary before worker restart; confirm gap is preserved on shutdown.
        let ev1 = storage
            .record_event(stored_event(1, 32))
            .await
            .expect("record event 1");
        let mut last_flushed = start_cursor.clone();
        loop {
            let line = sub_primary
                .next_line_with_cx(&cx)
                .await
                .expect("read event 1")
                .expect("event 1 json");
            let val: serde_json::Value = serde_json::from_str(&line).expect("parse event 1");
            if val["type"] == "event" && val["id"].as_i64() == Some(ev1) {
                last_flushed.after_id = ev1;
                break;
            }
        }
        for burst in 0..8 {
            let _ = bus1.publish(Event::PaneDisappeared {
                pane_id: 200 + burst,
            });
        }
        let mut observed_gap = false;
        for _ in 0..16 {
            let line = sub_primary
                .next_line_with_cx(&cx)
                .await
                .expect("read gap before restart")
                .expect("gap json");
            let val: serde_json::Value = serde_json::from_str(&line).expect("parse gap");
            if val["type"] == "gap" {
                observed_gap = true;
                break;
            }
        }
        assert!(observed_gap, "must observe gap prior to worker restart");

        // 4. Worker restart: shut down Worker 1 cleanly and inspect its ended record.
        let _ = shutdown1_tx.reserve(&cx).await.map(|p| p.send(()));
        let _ = srv1_handle.await;
        assert_eq!(
            reg1.count(),
            0,
            "worker 1 shutdown must leave zero active ghost subscriptions"
        );
        let reg1_ended = reg1
            .query_scoped(
                &SubscriptionQueryRequest {
                    subscription_id: Some(id_before),
                    include_ended: true,
                    ..Default::default()
                },
                None,
            )
            .expect("query worker 1 ended record");
        let ended_primary = &reg1_ended.subscriptions[0];
        assert_eq!(ended_primary.state, SubscriptionState::Disconnected);
        assert_eq!(
            ended_primary.termination_reason,
            Some(SubscriptionTerminationReason::ServerShutdown)
        );
        assert!(
            ended_primary.gap_count >= 1 && ended_primary.missed_events_total > 0,
            "gap observed before shutdown must not be silently lost: {ended_primary:?}"
        );
        drop(sub_primary);

        // Persist an event while the worker is down; start Worker 2 and reconnect.
        let ev2 = storage
            .record_event(stored_event(2, 32))
            .await
            .expect("record offline event 2");
        let server2 = IpcServer::bind_with_cx(&cx, &sock)
            .await
            .expect("bind worker 2");
        let bus2 = Arc::new(EventBus::new(16));
        let reg2 = Arc::new(SubscriptionRegistry::new());
        let ctx2 = IpcHandlerContext::new(Arc::clone(&bus2))
            .with_event_storage(Arc::clone(&storage))
            .with_subscription_registry(Arc::clone(&reg2));
        let (shutdown2_tx, shutdown2_rx) = mpsc::channel(1);
        let srv2_cx = cx.clone();
        let srv2_handle = frankenterm_core::runtime_async::task::spawn(async move {
            server2
                .run_with_handler_context_with_cx(&srv2_cx, ctx2, shutdown2_rx)
                .await;
        });

        let mut reconnected = client
            .subscribe_events_from_cursor_with_cx(&cx, Some(last_flushed), None, None, None, 0)
            .await
            .expect("reconnect after worker restart");
        let mut saw_ev2 = false;
        for _ in 0..8 {
            let line = reconnected
                .next_line_with_cx(&cx)
                .await
                .expect("read reconnected line")
                .expect("reconnected json");
            let val: serde_json::Value = serde_json::from_str(&line).expect("parse ev2");
            if val["type"] == "event" && val["id"].as_i64() == Some(ev2) {
                saw_ev2 = true;
                break;
            }
        }
        assert!(
            saw_ev2,
            "reconnect must deliver event persisted across restart"
        );

        let after_snap =
            query_subscriptions(&client, &cx, SubscriptionQueryRequest::default()).await;
        assert_eq!(after_snap.active_count, 1);
        let sub_after = &after_snap.subscriptions[0];
        let inst_after = after_snap
            .registry_instance_id
            .as_deref()
            .expect("worker 2 instance id");
        assert_ne!(
            inst_after, inst_before,
            "worker restart must establish a new registry instance identity"
        );
        assert_ne!(
            sub_after.id, id_before,
            "reconnected subscription must never reuse a stale identifier"
        );
        assert_ne!(sub_after.subscription_key, key_before);
        assert_eq!(sub_after.cursor.after_id, ev2);

        drop(reconnected);
        let _ = shutdown2_tx.reserve(&cx).await.map(|p| p.send(()));
        let _ = srv2_handle.await;
        storage.shutdown().await.expect("shutdown storage");
    });
}

#[test]
fn acceptance_3_second_scope_isolation_and_portable_robot_api() {
    run_async(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let cx = frankenterm_core::cx::Cx::current().expect("runtime cx");
        let (storage, _start_cursor) = setup_storage(dir.path()).await;
        let sock = dir.path().join("scoped.sock");

        let server = IpcServer::bind_with_cx(&cx, &sock)
            .await
            .expect("bind scoped server");
        let event_bus = Arc::new(EventBus::new(16));
        let registry = Arc::new(SubscriptionRegistry::new());
        let auth = IpcAuth::new(vec![
            make_token("tok-alpha", vec![IpcScope::Read], Some("scope-alpha")),
            make_token("tok-beta", vec![IpcScope::Read], Some("scope-beta")),
            make_token("tok-admin", vec![IpcScope::Read], None),
        ]);
        let ctx = IpcHandlerContext::with_auth(Arc::clone(&event_bus), None, Some(auth))
            .with_event_storage(Arc::clone(&storage))
            .with_subscription_registry(Arc::clone(&registry));
        let (shutdown_tx, shutdown_rx) = mpsc::channel(1);
        let srv_cx = cx.clone();
        let srv_handle = frankenterm_core::runtime_async::task::spawn(async move {
            server
                .run_with_handler_context_with_cx(&srv_cx, ctx, shutdown_rx)
                .await;
        });

        let alpha = IpcClient::with_token(&sock, "tok-alpha");
        let beta = IpcClient::with_token(&sock, "tok-beta");
        let admin = IpcClient::with_token(&sock, "tok-admin");

        // Open 3 subscriptions under scope-alpha and 1 under scope-beta.
        let mut alpha_s1 = alpha
            .subscribe_events_with_cx(&cx, Some(7), None, None, 0)
            .await
            .expect("alpha s1");
        let mut alpha_s2 = alpha
            .subscribe_events_with_cx(&cx, Some(7), None, None, 0)
            .await
            .expect("alpha s2");
        let mut alpha_s3 = alpha
            .subscribe_events_with_cx(&cx, Some(7), None, None, 0)
            .await
            .expect("alpha s3");
        let mut beta_s1 = beta
            .subscribe_events_with_cx(&cx, Some(7), None, None, 0)
            .await
            .expect("beta s1");

        // Consume initial tail baseline on each so all 4 are registered and live.
        for s in [&mut alpha_s1, &mut alpha_s2, &mut alpha_s3, &mut beta_s1] {
            let _ = s
                .next_line_with_cx(&cx)
                .await
                .expect("baseline")
                .expect("baseline line");
        }

        // Disconnect alpha_s3 so scope-alpha also has a hidden ended entry.
        drop(alpha_s3);
        wait_until(Duration::from_secs(5), || async {
            let snap = query_subscriptions(
                &admin,
                &cx,
                SubscriptionQueryRequest {
                    include_ended: true,
                    ..Default::default()
                },
            )
            .await;
            snap.active_count == 3 && snap.ended_count == 1
        })
        .await;

        let alpha_snap = query_subscriptions(
            &alpha,
            &cx,
            SubscriptionQueryRequest {
                include_ended: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(alpha_snap.active_count, 2);
        assert_eq!(alpha_snap.ended_count, 1);
        let hidden_alpha_id = alpha_snap.subscriptions[0].id;

        // Scope-beta sees ONLY its own subscription: hidden alpha active & ended
        // entries affect NEITHER counts NOR truncation NOR errors.
        let beta_req = SubscriptionQueryRequest {
            limit: Some(1),
            include_ended: true,
            ..Default::default()
        };
        let beta_ipc_raw = beta
            .list_subscriptions_with_cx(&cx, beta_req.clone())
            .await
            .expect("beta list");
        let beta_robot_ipc = robot_subscriptions_from_ipc_response(&beta_req, Ok(beta_ipc_raw), 2);
        let beta_robot_direct =
            query_robot_subscriptions(Some(registry.as_ref()), &beta_req, Some("scope-beta"), 2);

        // Round-trip both through canonical RobotResponse JSON wire encoding.
        let beta_ipc_wire: RobotResponse<EventSubscriptionsData> =
            RobotResponse::from_json(&serde_json::to_string(&beta_robot_ipc).unwrap()).unwrap();
        let beta_direct_wire: RobotResponse<EventSubscriptionsData> =
            RobotResponse::from_json(&serde_json::to_string(&beta_robot_direct).unwrap()).unwrap();

        for resp in [&beta_ipc_wire, &beta_direct_wire] {
            assert!(resp.ok);
            let data = resp.data.as_ref().expect("beta data");
            assert_eq!(data.registry_status, SubscriptionRegistryStatus::Available);
            assert_eq!(data.active_count, 1);
            assert_eq!(data.ended_count, 0);
            assert_eq!(data.total_matching, 1);
            assert_eq!(data.returned_count, 1);
            assert!(!data.truncated);
            assert_eq!(data.subscriptions.len(), 1);
            assert_ne!(data.subscriptions[0].id, hidden_alpha_id);
        }

        // Looking up a hidden alpha subscription ID under scope-beta must produce
        // the EXACT same error code and message as looking up a nonexistent ID —
        // both over IPC and through the portable robot API.
        let nonexistent_id = u64::MAX - 42;
        let hidden_lookup_req = SubscriptionQueryRequest {
            subscription_id: Some(hidden_alpha_id),
            include_ended: true,
            ..Default::default()
        };
        let missing_lookup_req = SubscriptionQueryRequest {
            subscription_id: Some(nonexistent_id),
            include_ended: true,
            ..Default::default()
        };

        let ipc_hidden = beta
            .list_subscriptions_with_cx(&cx, hidden_lookup_req.clone())
            .await
            .expect("ipc hidden lookup");
        let ipc_missing = beta
            .list_subscriptions_with_cx(&cx, missing_lookup_req.clone())
            .await
            .expect("ipc missing lookup");
        assert!(!ipc_hidden.ok);
        assert!(!ipc_missing.ok);
        assert_eq!(ipc_hidden.error_code, ipc_missing.error_code);
        assert_eq!(ipc_hidden.error, ipc_missing.error);
        assert_eq!(
            ipc_hidden.error_code.as_deref(),
            Some("robot.subscriptions.not_found")
        );

        let robot_hidden_from_ipc =
            robot_subscriptions_from_ipc_response(&hidden_lookup_req, Ok(ipc_hidden), 1);
        let robot_missing_from_ipc =
            robot_subscriptions_from_ipc_response(&missing_lookup_req, Ok(ipc_missing), 1);
        let robot_hidden_direct = query_robot_subscriptions(
            Some(registry.as_ref()),
            &hidden_lookup_req,
            Some("scope-beta"),
            1,
        );
        let robot_missing_direct = query_robot_subscriptions(
            Some(registry.as_ref()),
            &missing_lookup_req,
            Some("scope-beta"),
            1,
        );

        for (lhs, rhs) in [
            (&robot_hidden_from_ipc, &robot_missing_from_ipc),
            (&robot_hidden_direct, &robot_missing_direct),
            (&robot_hidden_from_ipc, &robot_hidden_direct),
        ] {
            assert!(!lhs.ok && !rhs.ok);
            assert_eq!(lhs.error_code, rhs.error_code);
            assert_eq!(lhs.error, rhs.error);
            assert_eq!(lhs.error_data, rhs.error_data);
        }

        // Verify portable robot API also preserves unavailable vs verified-empty distinction.
        let unavail_direct = query_robot_subscriptions(None, &beta_req, Some("scope-beta"), 1);
        assert!(!unavail_direct.ok);
        assert_eq!(
            unavail_direct.error_code.as_deref(),
            Some("robot.subscriptions.unavailable")
        );
        assert_eq!(
            unavail_direct
                .error_data
                .as_ref()
                .and_then(|d| d.get("registry_status"))
                .and_then(serde_json::Value::as_str),
            Some("unavailable")
        );

        // Drop beta_s1 so scope-beta becomes verified empty while scope-alpha still has 2 active!
        drop(beta_s1);
        wait_until(Duration::from_secs(5), || async {
            let snap = query_subscriptions(&beta, &cx, SubscriptionQueryRequest::default()).await;
            snap.active_count == 0
        })
        .await;
        let beta_empty_direct = query_robot_subscriptions(
            Some(registry.as_ref()),
            &SubscriptionQueryRequest::default(),
            Some("scope-beta"),
            1,
        );
        assert!(beta_empty_direct.ok);
        let empty_data = beta_empty_direct.data.expect("verified empty data");
        assert_eq!(
            empty_data.registry_status,
            SubscriptionRegistryStatus::Available
        );
        assert_eq!(empty_data.active_count, 0);
        assert!(empty_data.subscriptions.is_empty());

        drop(alpha_s1);
        drop(alpha_s2);
        let _ = shutdown_tx.reserve(&cx).await.map(|p| p.send(()));
        let _ = srv_handle.await;
        storage.shutdown().await.expect("shutdown storage");
    });
}
