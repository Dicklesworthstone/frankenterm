//! Server lifecycle: start, run, shutdown, and signal handling.
//!
//! Extracted from `web.rs` as part of Wave 4B migration (ft-1zej2).

use super::{StorageEventTail, WebServerConfig, WebServerHandle};
use crate::events::{Event, EventBus};
use crate::patterns::{AgentType, Detection, Severity};
use crate::runtime_async::signal;
use crate::storage::{EventQuery, EventStreamQuery, SegmentScanQuery, StorageHandle, StoredEvent};
use crate::web_framework::{FrameworkWebRuntime, web_cx_error};
use crate::{Error, Result};
use std::io::Write;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

/// How often the storage tail polls for new events when it is caught up.
const STORAGE_TAIL_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// Rows fetched per poll; a full batch means "poll again immediately".
const STORAGE_TAIL_BATCH: usize = 256;

/// Rebuild the bus event the watcher would have published for a stored
/// detection. Unknown agent/severity labels fall back to the least-privileged
/// variants instead of dropping the event, so a malformed row is still
/// visible to stream consumers.
pub(super) fn stored_event_to_bus_event(stored: StoredEvent) -> Event {
    let agent_type = serde_json::from_value(serde_json::Value::String(stored.agent_type.clone()))
        .unwrap_or(AgentType::Unknown);
    let severity = serde_json::from_value(serde_json::Value::String(stored.severity.clone()))
        .unwrap_or(Severity::Info);
    let detection = Detection {
        rule_id: stored.rule_id,
        agent_type,
        event_type: stored.event_type,
        severity,
        confidence: stored.confidence,
        extracted: stored.extracted.unwrap_or(serde_json::Value::Null),
        matched_text: stored.matched_text.unwrap_or_default(),
        span: (0, 0),
    };
    Event::PatternDetected {
        pane_id: stored.pane_id,
        pane_uuid: None,
        detection: crate::runtime::redact_detection(&detection),
        event_id: Some(stored.id),
    }
}

/// Follow newly persisted detection events from `storage` and republish them
/// on `bus`, so a standalone `ft web` streams live detections without running
/// a capture pipeline of its own (ft-zeo5o).
///
/// Starts after the newest persisted event so a server restart never replays
/// history through the bus. Rows are delivered in ascending id order; the
/// cursor only moves forward, so a retention sweep that removes old rows
/// cannot cause redelivery.
pub(super) async fn spawn_storage_event_tail(
    cx: &crate::cx::Cx,
    storage: StorageHandle,
    bus: Arc<EventBus>,
    poll_interval: Duration,
    batch: usize,
) -> StorageEventTail {
    let (stop, stop_rx) = crate::runtime_async::watch::channel(false);
    let mut cursor = storage
        .get_events(EventQuery {
            limit: Some(1),
            ..EventQuery::default()
        })
        .await
        .ok()
        .and_then(|events| events.first().map(|event| event.id))
        .unwrap_or(0);
    let batch = batch.max(1);
    // Segments captured after the tail starts are announced as
    // SegmentCaptured so /stream/deltas drains within one poll instead of
    // waiting for its keepalive tick; no capture history is replayed.
    let segments_since_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX);
    let mut segment_cursor: Option<i64> = None;

    let task = crate::runtime_async::task::spawn_with_cx(cx, move |child_cx| async move {
        info!(target: "wa.web", start_after_event_id = cursor, "storage event tail started");
        loop {
            if *stop_rx.borrow() || child_cx.checkpoint().is_err() {
                break;
            }
            let segment_query = SegmentScanQuery {
                after_id: segment_cursor,
                pane_id: None,
                since: Some(segments_since_ms),
                until: None,
                limit: batch,
            };
            let segments_drained = match storage
                .scan_segments_with_cx(&child_cx, segment_query)
                .await
            {
                Ok(segments) => {
                    let drained = segments.len();
                    for segment in segments {
                        segment_cursor =
                            Some(segment_cursor.map_or(segment.id, |c| c.max(segment.id)));
                        let _ = bus.publish(Event::SegmentCaptured {
                            pane_id: segment.pane_id,
                            seq: segment.seq,
                            content_len: segment.content_len,
                        });
                    }
                    drained
                }
                Err(error) => {
                    warn!(
                        target: "wa.web",
                        error = %error,
                        "storage segment tail query failed; retrying after the poll interval"
                    );
                    0
                }
            };
            let query = EventStreamQuery {
                after_id: Some(cursor),
                limit: Some(batch),
                ..EventStreamQuery::default()
            };
            let drained = match storage.get_events_stream(query).await {
                Ok(events) => {
                    let drained = events.len();
                    for stored in events {
                        cursor = cursor.max(stored.id);
                        // A zero-subscriber publish is normal here (no SSE
                        // client connected yet); the cursor still advances so
                        // late subscribers do not receive stale history.
                        let _ = bus.publish(stored_event_to_bus_event(stored));
                    }
                    drained
                }
                Err(error) => {
                    warn!(
                        target: "wa.web",
                        error = %error,
                        "storage event tail query failed; retrying after the poll interval"
                    );
                    0
                }
            };
            if drained >= batch || segments_drained >= batch {
                // More rows may be waiting; yield and poll again immediately.
                crate::runtime_async::task::yield_now().await;
                continue;
            }
            if crate::runtime_async::sleep_with_cx(&child_cx, poll_interval)
                .await
                .is_err()
            {
                break;
            }
        }
        info!(target: "wa.web", last_event_id = cursor, "storage event tail stopped");
    });

    StorageEventTail::new(stop, task)
}

/// Start the web server and return a handle for shutdown.
///
/// The listener stays on loopback. An operator may opt into authenticated
/// access through an HTTPS reverse proxy with `FT_WEB_HTTPS_ORIGIN`.
pub async fn start_web_server(config: WebServerConfig) -> Result<WebServerHandle> {
    let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
    start_web_server_with_cx(&cx, config).await
}

/// ft-xbnl0.2.3 Cx-first sibling of [`start_web_server`].
///
/// Threads the caller's cx through to
/// `FrameworkWebRuntime::start_with_cx` so the accept loop
/// inherits the caller's capability context (not a fresh
/// per-request one). The framework receives that context for accepted
/// connections; complete per-connection task ownership and settlement remain
/// separately tracked by the web-lifecycle campaign.
///
/// Tick 101 upgraded this from a simple pre-flight delegate to
/// a true cx-threading entry point.
pub async fn start_web_server_with_cx(
    cx: &crate::cx::Cx,
    config: WebServerConfig,
) -> Result<WebServerHandle> {
    cx.checkpoint()
        .map_err(|err| web_cx_error(cx, "start_web_server", &err))?;

    let config = apply_https_origin_setting(config, std::env::var("FT_WEB_HTTPS_ORIGIN"))?;
    validate_bind_config(&config)?;
    // Both `ft web` and `ft watch --web` enter here. Resolve explicit raw-view
    // grants once, before any listener or background task can expose data.
    let native_config =
        read_native_observer_setting(&config, std::env::var("FT_WEB_NATIVE_OBSERVER_CONFIG"))?;
    #[cfg(all(feature = "vendored", unix))]
    let native_observer = match native_config {
        Some(bytes) => {
            let asset = config.ui_assets.as_ref().ok_or_else(|| {
                native_observer_config_error("a verified browser UI package is required")
            })?;
            let asset =
                frankenterm_terminal_wire::Sha256::new(asset.manifest_sha256()).map_err(|_| {
                    native_observer_config_error("the browser asset identity is invalid")
                })?;
            // Keep the optional mux identity lookup out of every listener's startup future.
            let observer = super::native_terminal::NativeTerminalObserver::from_config_with_cx(
                cx, &bytes, asset,
            );
            Some(Arc::new(Box::pin(observer).await?))
        }
        None => None,
    };
    #[cfg(not(all(feature = "vendored", unix)))]
    if native_config.is_some() {
        return Err(native_observer_config_error(
            "native observation requires a Unix build with the vendored feature",
        ));
    }
    let https_origin = config
        .session_auth
        .as_ref()
        .and_then(|auth| auth.https_origin().map(str::to_owned));
    let bind_addr = config.bind_addr();
    let runtime_limits = config.runtime_limits;
    let tail_inputs = if config.storage_event_tail_enabled() {
        config.storage.clone().zip(config.event_bus.clone())
    } else {
        None
    };
    let event_source = if tail_inputs.is_some() {
        "storage_tail"
    } else if config.event_bus.is_some() {
        "bus"
    } else {
        "none"
    };
    let app = super::router::build_app_with_native_observer(
        config.storage,
        config.event_bus,
        config.redactor,
        runtime_limits,
        event_source,
        config.ui_assets,
        config.session_auth,
        #[cfg(all(feature = "vendored", unix))]
        native_observer,
    );
    // Keep the one-time framework startup state out of the caller's future.
    let (local_addr, runtime) =
        Box::pin(FrameworkWebRuntime::start_with_cx(cx, bind_addr, app)).await?;

    let storage_tail = match tail_inputs {
        Some((storage, bus)) => Some(
            spawn_storage_event_tail(
                cx,
                storage,
                bus,
                STORAGE_TAIL_POLL_INTERVAL,
                STORAGE_TAIL_BATCH,
            )
            .await,
        ),
        None => None,
    };

    info!(
        target: "wa.web",
        bound_addr = %local_addr,
        event_source = if storage_tail.is_some() { "storage_tail" } else { "bus_only" },
        "web server listening"
    );

    Ok(WebServerHandle {
        bound_addr: local_addr,
        https_origin,
        runtime,
        storage_tail,
    })
}

/// Run the web server until Ctrl+C, then shut down gracefully.
pub async fn run_web_server(config: WebServerConfig) -> Result<()> {
    let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
    run_web_server_with_cx(&cx, config).await
}

#[cfg(all(feature = "vendored", unix))]
const MAX_NATIVE_OBSERVER_CONFIG_BYTES: u64 = 64 * 1024;

fn native_observer_config_error(message: &'static str) -> Error {
    Error::runtime_backend("FT_WEB_NATIVE_OBSERVER_CONFIG", message)
}

/// A path setting is an explicit raw-view grant, independent of the existing
/// redacted viewer credential. Never consult a config file without both the
/// operator session authority and the verified browser asset identity.
fn read_native_observer_setting(
    config: &WebServerConfig,
    setting: std::result::Result<String, std::env::VarError>,
) -> Result<Option<Vec<u8>>> {
    let path = match setting {
        Ok(path) => path,
        Err(std::env::VarError::NotPresent) => return Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(native_observer_config_error(
                "the setting must be an absolute configuration file path",
            ));
        }
    };
    if config.session_auth.is_none() {
        return Err(native_observer_config_error(
            "raw native observation requires --auth-token-env (ft web) or --web-auth-token-env (ft watch --web)",
        ));
    }
    if config.ui_assets.is_none() {
        return Err(native_observer_config_error(
            "raw native observation requires a verified --ui-dir or --web-ui-dir package",
        ));
    }
    let path = std::path::Path::new(&path);
    if !path.is_absolute() || path.as_os_str().len() > 4096 {
        return Err(native_observer_config_error(
            "the setting must be an absolute configuration file path",
        ));
    }
    #[cfg(not(all(feature = "vendored", unix)))]
    return Err(native_observer_config_error(
        "native observation requires a Unix build with the vendored feature",
    ));

    #[cfg(all(feature = "vendored", unix))]
    {
        use std::io::Read as _;
        use std::os::unix::fs::OpenOptionsExt as _;

        let metadata = std::fs::metadata(path).map_err(|_| {
            native_observer_config_error("the configuration file could not be opened")
        })?;
        if !metadata.is_file() || metadata.len() > MAX_NATIVE_OBSERVER_CONFIG_BYTES {
            return Err(native_observer_config_error(
                "the configuration must be a regular file of at most 64 KiB",
            ));
        }
        // A path replaced by a FIFO after the first metadata check must not
        // block startup before we can validate the opened descriptor.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| {
                native_observer_config_error("the configuration file could not be opened")
            })?;
        if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
            return Err(native_observer_config_error(
                "the configuration must be a regular file of at most 64 KiB",
            ));
        }
        let mut bytes = Vec::new();
        file.take(MAX_NATIVE_OBSERVER_CONFIG_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| {
                native_observer_config_error("the configuration file could not be read")
            })?;
        if bytes.is_empty() || bytes.len() as u64 > MAX_NATIVE_OBSERVER_CONFIG_BYTES {
            return Err(native_observer_config_error(
                "the configuration must be a nonempty file of at most 64 KiB",
            ));
        }
        Ok(Some(bytes))
    }
}

/// Resolve the explicit proxy origin before binding or starting background
/// tasks. Accept the environment result as an input so tests never mutate the
/// process environment while other web servers are running.
fn apply_https_origin_setting(
    mut config: WebServerConfig,
    setting: std::result::Result<String, std::env::VarError>,
) -> Result<WebServerConfig> {
    let origin = match setting {
        Ok(origin) => origin,
        Err(std::env::VarError::NotPresent) => return Ok(config),
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(Error::runtime_backend(
                "web HTTPS origin configuration",
                "FT_WEB_HTTPS_ORIGIN must be a canonical ASCII HTTPS origin",
            ));
        }
    };
    let auth = config.session_auth.take().ok_or_else(|| {
        Error::runtime_backend(
            "web HTTPS origin configuration",
            "FT_WEB_HTTPS_ORIGIN requires operator session authentication; configure --auth-token-env (ft web) or --web-auth-token-env (ft watch --web) before enabling HTTPS proxy access",
        )
    })?;
    config.session_auth = Some(auth.with_https_origin(&origin).map_err(|_| {
        Error::runtime_backend(
            "web HTTPS origin configuration",
            "FT_WEB_HTTPS_ORIGIN must be a canonical HTTPS origin with no path, query, fragment, or credentials",
        )
    })?);
    Ok(config)
}

fn validate_bind_config(config: &WebServerConfig) -> Result<()> {
    if config.is_localhost() {
        return Ok(());
    }

    let override_note = if config.allow_public_bind {
        " even with dangerous public-bind opt-in"
    } else {
        ""
    };
    Err(Error::runtime_backend(
        "web bind validation",
        format!(
            "refusing to bind web server on non-localhost address '{}'{}: the web API has no authentication boundary for public listeners; bind to 127.0.0.1, ::1, or localhost and use an authenticated HTTPS proxy",
            config.host, override_note
        ),
    ))
}

fn write_listening_announcement(
    mut writer: impl Write,
    bound_addr: SocketAddr,
    https_origin: Option<&str>,
) -> std::io::Result<()> {
    match https_origin {
        Some(origin) => writeln!(
            writer,
            "ft web listening on {origin} (proxy upstream http://{bound_addr})"
        ),
        None => writeln!(writer, "ft web listening on http://{bound_addr}"),
    }
}

/// ft-xbnl0.2.3 Cx-first sibling of [`run_web_server`].
///
/// Routes the initial bind through [`start_web_server_with_cx`] so startup
/// honors caller cancellation. After startup succeeds, every normally awaited
/// exit path retains the server until it has joined, attempted its bounded
/// drain, and run framework shutdown hooks.
/// Caller cancellation triggers graceful shutdown, but is surfaced only after
/// the cleanup attempt. The cleanup path reuses the caller's runtime drivers
/// and capabilities; a pre-cancelled or exhausted context can make its timer
/// wait fail, which is reported rather than replaced with freshly minted
/// authority. A server-join or cleanup failure takes precedence over the
/// shutdown-wait or caller-cancellation error.
/// Dropping the run future invokes the runtime's synchronous signal-and-wake
/// fallback; full drain and async hooks require awaiting this function.
pub async fn run_web_server_with_cx(cx: &crate::cx::Cx, config: WebServerConfig) -> Result<()> {
    let WebServerHandle {
        bound_addr,
        https_origin,
        mut runtime,
        storage_tail,
    } = start_web_server_with_cx(cx, config).await?;

    if let Err(error) = write_listening_announcement(
        std::io::stdout().lock(),
        bound_addr,
        https_origin.as_deref(),
    ) {
        warn!(
            target: "wa.web",
            error = %error,
            "unable to write web-listener announcement to stdout; server remains active"
        );
    }

    let (join_result, shutdown_result) = crate::runtime_async::select! {
        result = runtime.join_handle_mut() => {
            (result, None)
        }
        shutdown = wait_for_shutdown_signal_with_cx(cx) => {
            runtime.signal_shutdown();
            let result = runtime.join_handle_mut().await;
            (result, Some(shutdown))
        }
    };
    if let Some(tail) = storage_tail {
        tail.stop();
    }

    // Once start succeeds, cleanup is mandatory. `finish_with_cx` always runs
    // shutdown hooks after its drain attempt. A cancelled or exhausted caller
    // can make the drain timer fail, but cannot skip the hook invocation and is
    // never replaced with freshly minted authority.
    runtime.finish_with_cx(cx, join_result).await?;

    if let Some(result) = shutdown_result {
        result?;
    }

    Ok(())
}

/// Poll until caller cancellation or budget exhaustion is observed.
async fn wait_for_cx_cancellation(cx: &crate::cx::Cx) -> Result<()> {
    loop {
        cx.checkpoint()
            .map_err(|err| web_cx_error(cx, "web shutdown wait", &err))?;
        if crate::runtime_async::sleep_with_cx(cx, std::time::Duration::from_millis(100))
            .await
            .is_err()
        {
            if let Err(cancel_error) = cx.checkpoint() {
                return Err(web_cx_error(cx, "web shutdown wait", &cancel_error));
            }
            // Runtime timer detail is intentionally discarded: the caller gets
            // a finite class, and the unused raw string cannot leak capability
            // or backend data through this control-plane boundary.
            return Err(Error::runtime_backend(
                "web shutdown wait sleep",
                "web_shutdown_wait_sleep_failed",
            ));
        }
    }
}

/// Wait for an OS shutdown signal or caller cancellation under an explicit Cx.
///
/// Races the OS signal futures against `cx` cancellation. OS signals return
/// `Ok(())`; caller cancellation returns a typed runtime-cancellation error.
/// The caller retains that result while it completes mandatory cleanup, then
/// surfaces it to its caller.
#[cfg(unix)]
async fn wait_for_shutdown_signal_with_cx(cx: &crate::cx::Cx) -> Result<()> {
    use crate::runtime_async::signal::unix::SignalKind;
    use futures::future::{Either, select};
    use futures::pin_mut;

    cx.checkpoint()
        .map_err(|err| web_cx_error(cx, "web shutdown wait", &err))?;

    let mut term = signal::unix::signal(SignalKind::terminate())
        .map_err(|e| Error::runtime_backend("web sigterm handler", e.to_string()))?;

    let cancel_fut = wait_for_cx_cancellation(cx);
    let ctrl_c = signal::ctrl_c();
    let term_recv = term.recv();
    pin_mut!(ctrl_c, term_recv, cancel_fut);

    match select(select(ctrl_c, term_recv), cancel_fut).await {
        Either::Left((Either::Left((result, _)), _)) => {
            result.map_err(|e| Error::runtime_backend("web ctrl_c handler", e.to_string()))?;
        }
        Either::Left((Either::Right((term, _)), _)) => {
            if term.is_none() {
                return Err(Error::runtime_backend(
                    "web sigterm handler",
                    "signal stream closed without a termination signal",
                ));
            }
        }
        Either::Right((result, _)) => return result,
    }
    Ok(())
}

/// Non-Unix shutdown-signal race; see the Unix sibling for semantics.
#[cfg(not(unix))]
async fn wait_for_shutdown_signal_with_cx(cx: &crate::cx::Cx) -> Result<()> {
    use futures::future::{Either, select};
    use futures::pin_mut;

    cx.checkpoint()
        .map_err(|err| web_cx_error(cx, "web shutdown wait", &err))?;

    let cancel_fut = wait_for_cx_cancellation(cx);
    let ctrl_c = signal::ctrl_c();
    pin_mut!(ctrl_c, cancel_fut);

    match select(ctrl_c, cancel_fut).await {
        Either::Left((result, _)) => {
            result.map_err(|e| Error::runtime_backend("web ctrl_c handler", e.to_string()))?;
        }
        Either::Right((result, _)) => return result,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        apply_https_origin_setting, read_native_observer_setting, validate_bind_config,
        write_listening_announcement,
    };
    use crate::web::{WebServerConfig, WebSessionAuth};
    use std::io::{self, Write};
    use std::net::SocketAddr;

    struct BrokenPipeWriter;

    impl Write for BrokenPipeWriter {
        fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stdout-closed-sentinel",
            ))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn stored_detection(pane_id: u64, rule_id: &str) -> crate::storage::StoredEvent {
        crate::storage::StoredEvent {
            id: 0,
            pane_id,
            rule_id: rule_id.to_string(),
            agent_type: "codex".to_string(),
            event_type: "usage_limit".to_string(),
            severity: "warning".to_string(),
            confidence: 0.95,
            extracted: None,
            matched_text: Some("Usage limit reached".to_string()),
            segment_id: None,
            detected_at: 1_700_000_000_000,
            dedupe_key: None,
            handled_at: None,
            handled_by_workflow_id: None,
            handled_status: None,
        }
    }

    /// ft-zeo5o: a detection persisted by another process (here: written
    /// straight to storage) must reach the web server's bus, while history
    /// Standalone `ft web` has no live capture publisher, so the tail
    /// announces newly captured segments for /stream/deltas; segments that
    /// predate the tail are never announced.
    #[test]
    fn storage_tail_announces_new_segments_but_not_history() {
        use crate::events::{Event, EventBus};
        use crate::runtime_async::CompatRuntime as _;
        use std::sync::Arc;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("segment-tail.db");
        let runtime = crate::runtime_async::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let storage = crate::storage::StorageHandle::new(&db_path.to_string_lossy())
                .await
                .unwrap();
            storage
                .upsert_pane(crate::storage::PaneRecord {
                    pane_id: 9,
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
                .unwrap();
            let history = storage
                .append_segment(9, "old output\n", None)
                .await
                .unwrap();
            crate::runtime_async::sleep(Duration::from_millis(5)).await;

            let bus = Arc::new(EventBus::new(16));
            let mut deltas = bus.subscribe_deltas();
            let cx = crate::cx::for_testing();
            let tail = super::spawn_storage_event_tail(
                &cx,
                storage.clone(),
                Arc::clone(&bus),
                Duration::from_millis(20),
                8,
            )
            .await;
            crate::runtime_async::sleep(Duration::from_millis(5)).await;
            let live = storage
                .append_segment(9, "new output\n", None)
                .await
                .unwrap();

            let event = crate::runtime_async::timeout(Duration::from_secs(10), deltas.recv())
                .await
                .expect("the tail must announce a newly captured segment")
                .expect("bus delivers the event");
            match event {
                Event::SegmentCaptured { pane_id, seq, .. } => {
                    assert_eq!(pane_id, 9);
                    assert_eq!(
                        seq, live.seq,
                        "history (seq {}) must not be announced",
                        history.seq
                    );
                }
                other => panic!("expected SegmentCaptured, got {other:?}"),
            }

            let _ = tail.into_task().await;
            storage.shutdown().await.unwrap();
        });
    }

    /// that predates the tail is never replayed.
    #[test]
    fn storage_event_tail_republishes_new_rows_but_not_history() {
        use crate::events::{Event, EventBus};
        use crate::runtime_async::CompatRuntime as _;
        use std::sync::Arc;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("tail.db");
        let runtime = crate::runtime_async::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let storage = crate::storage::StorageHandle::new(&db_path.to_string_lossy())
                .await
                .unwrap();
            storage
                .upsert_pane(crate::storage::PaneRecord {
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
                .unwrap();
            let history_id = storage
                .record_event(stored_detection(7, "codex.usage.history"))
                .await
                .unwrap();

            let bus = Arc::new(EventBus::new(16));
            let mut subscriber = bus.subscribe();
            let cx = crate::cx::for_testing();
            let tail = super::spawn_storage_event_tail(
                &cx,
                storage.clone(),
                Arc::clone(&bus),
                Duration::from_millis(20),
                8,
            )
            .await;

            let live_id = storage
                .record_event(stored_detection(7, "codex.usage.reached"))
                .await
                .unwrap();
            assert!(live_id > history_id);

            let event = crate::runtime_async::timeout(Duration::from_secs(10), subscriber.recv())
                .await
                .expect("the tail must republish a newly persisted row")
                .expect("bus delivers the event");
            match event {
                Event::PatternDetected {
                    pane_id, event_id, ..
                } => {
                    assert_eq!(pane_id, 7);
                    assert_eq!(
                        event_id,
                        Some(live_id),
                        "history (id {history_id}) must never be replayed"
                    );
                }
                other => panic!("expected PatternDetected, got {other:?}"),
            }

            let _ = tail.into_task().await;
            storage.shutdown().await.unwrap();
        });
    }

    #[test]
    fn validate_bind_config_allows_localhost() {
        let config = WebServerConfig::default();
        assert!(validate_bind_config(&config).is_ok());
    }

    #[test]
    fn validate_bind_config_allows_noncanonical_ipv4_loopback() {
        let config = WebServerConfig::new(8080).with_host("127.0.0.2");
        assert!(validate_bind_config(&config).is_ok());
    }

    fn authenticated_config() -> WebServerConfig {
        WebServerConfig::new(8080).with_session_auth(
            WebSessionAuth::new("https-viewer-test-credential-at-least-32-characters")
                .expect("valid test credential"),
        )
    }

    #[test]
    fn native_observer_opt_in_requires_auth_and_assets_before_reading_a_file() {
        let absent = read_native_observer_setting(
            &WebServerConfig::default(),
            Err(std::env::VarError::NotPresent),
        )
        .unwrap();
        assert!(absent.is_none());

        let setting = || Ok("/not-a-real-file/private-sentinel.json".to_string());
        let unauthenticated = read_native_observer_setting(&WebServerConfig::default(), setting())
            .unwrap_err()
            .to_string();
        assert!(unauthenticated.contains("--auth-token-env"));
        assert!(!unauthenticated.contains("private-sentinel"));

        let without_assets = read_native_observer_setting(&authenticated_config(), setting())
            .unwrap_err()
            .to_string();
        assert!(without_assets.contains("verified --ui-dir"));
        assert!(!without_assets.contains("private-sentinel"));

        let invalid = read_native_observer_setting(
            &authenticated_config(),
            Err(std::env::VarError::NotUnicode(std::ffi::OsString::from(
                "private-sentinel",
            ))),
        )
        .unwrap_err()
        .to_string();
        assert!(invalid.contains("absolute configuration file path"));
        assert!(!invalid.contains("private-sentinel"));
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn native_observer_config_read_is_bounded_and_requires_a_regular_file() {
        use sha2::{Digest, Sha256};
        use std::sync::Arc;

        let package = tempfile::tempdir().unwrap();
        let shell = b"<!doctype html><title>__FT_UI_BUILD_SHA256__</title>";
        std::fs::write(package.path().join("index.html"), shell).unwrap();
        let manifest = serde_json::json!({
            "schema": crate::web::UI_PACKAGE_SCHEMA,
            "files": { "index.html": hex::encode(Sha256::digest(shell)) },
        });
        std::fs::write(
            package.path().join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let config = authenticated_config().with_ui_assets(Arc::new(
            crate::web::UiAssetSet::load(package.path()).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("observer.json");
        let setting = || Ok(path.to_string_lossy().into_owned());
        let bytes = br#"{"host_id":"owned-host","mux_socket":"/owned/mux","pane_ids":[7]}"#;
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(
            read_native_observer_setting(&config, setting()).unwrap(),
            Some(bytes.to_vec()),
        );
        // This reader only bounds the file. The native constructor separately
        // validates the schema and pins the allowed registrations before bind.
        std::fs::write(&path, vec![b'x'; 64 * 1024 + 1]).unwrap();
        assert!(
            read_native_observer_setting(&config, setting())
                .unwrap_err()
                .to_string()
                .contains("64 KiB")
        );
        assert!(
            read_native_observer_setting(&config, Ok(dir.path().to_string_lossy().into_owned()))
                .is_err()
        );
        assert!(read_native_observer_setting(&config, Ok("relative.json".to_string())).is_err());
        std::fs::write(&path, []).unwrap();
        assert!(read_native_observer_setting(&config, setting()).is_err());
    }

    #[test]
    fn https_origin_setting_requires_existing_operator_authentication() {
        let error = apply_https_origin_setting(
            WebServerConfig::default(),
            Ok("https://terminal.example".to_string()),
        )
        .expect_err("an origin must never opt an unauthenticated server into remote access")
        .to_string();
        assert!(error.contains("--auth-token-env (ft web)"), "{error}");
        assert!(
            error.contains("--web-auth-token-env (ft watch --web)"),
            "{error}"
        );
    }

    #[test]
    fn https_origin_setting_configures_auth_without_changing_loopback_bind() {
        let config = apply_https_origin_setting(
            authenticated_config(),
            Ok("https://terminal.example:8443".to_string()),
        )
        .expect("explicit authenticated HTTPS origin");
        assert_eq!(config.bind_addr(), "127.0.0.1:8080");
        assert_eq!(
            config.session_auth.as_ref().unwrap().https_origin(),
            Some("https://terminal.example:8443")
        );
        assert!(validate_bind_config(&config).is_ok());

        let public = config.with_host("0.0.0.0").with_dangerous_public_bind();
        assert!(validate_bind_config(&public).is_err());
    }

    #[test]
    fn absent_https_origin_setting_preserves_explicit_auth_configuration() {
        let unauthenticated = apply_https_origin_setting(
            WebServerConfig::default(),
            Err(std::env::VarError::NotPresent),
        )
        .unwrap();
        assert!(unauthenticated.session_auth.is_none());

        let auth = WebSessionAuth::new("https-viewer-test-credential-at-least-32-characters")
            .unwrap()
            .with_https_origin("https://terminal.example")
            .unwrap();
        let configured = apply_https_origin_setting(
            WebServerConfig::default().with_session_auth(auth),
            Err(std::env::VarError::NotPresent),
        )
        .unwrap();
        assert_eq!(
            configured.session_auth.as_ref().unwrap().https_origin(),
            Some("https://terminal.example")
        );
    }

    #[test]
    fn invalid_https_origin_setting_fails_without_disclosing_its_value() {
        for origin in [
            "",
            "http://terminal.example",
            "https://terminal.example/",
            "https://secret-sentinel@terminal.example",
            "https://terminal.example?token=secret-sentinel",
        ] {
            let error = apply_https_origin_setting(authenticated_config(), Ok(origin.to_string()))
                .expect_err("invalid configured origins must fail closed")
                .to_string();
            assert!(error.contains("FT_WEB_HTTPS_ORIGIN"));
            assert!(!error.contains("secret-sentinel"));
        }
        let error = apply_https_origin_setting(
            authenticated_config(),
            Err(std::env::VarError::NotUnicode(std::ffi::OsString::from(
                "secret-sentinel",
            ))),
        )
        .expect_err("a non-Unicode environment value must fail closed")
        .to_string();
        assert!(error.contains("FT_WEB_HTTPS_ORIGIN"));
        assert!(!error.contains("secret-sentinel"));
    }

    #[test]
    fn https_listener_announcement_names_the_browser_origin_and_proxy_upstream() {
        let addr = "127.0.0.1:8080".parse().unwrap();
        let mut output = Vec::new();
        write_listening_announcement(&mut output, addr, Some("https://terminal.example")).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "ft web listening on https://terminal.example (proxy upstream http://127.0.0.1:8080)\n"
        );
        let mut output = Vec::new();
        write_listening_announcement(&mut output, addr, None).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "ft web listening on http://127.0.0.1:8080\n"
        );
    }

    #[test]
    fn listener_announcement_write_failure_is_returned_without_panicking() {
        let bound_addr: SocketAddr = "127.0.0.1:8000".parse().expect("valid loopback address");
        let error = write_listening_announcement(BrokenPipeWriter, bound_addr, None)
            .expect_err("closed stdout must be reported as an ordinary I/O error");

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn validate_bind_config_rejects_public_bind_without_auth_boundary() {
        let config = WebServerConfig::new(8080)
            .with_host("0.0.0.0")
            .with_dangerous_public_bind();
        let err = validate_bind_config(&config)
            .expect_err("public web bind must fail closed without auth")
            .to_string();
        assert!(err.contains("0.0.0.0"));
        assert!(err.contains("no authentication boundary"));
        assert!(err.contains("dangerous public-bind opt-in"));
    }

    #[test]
    fn validate_bind_config_rejects_public_ipv6_without_auth_boundary() {
        let config = WebServerConfig::new(8080).with_host("2001:db8::1");
        let err = validate_bind_config(&config)
            .expect_err("public IPv6 bind must fail closed until web auth lands")
            .to_string();
        assert!(err.contains("2001:db8::1"));
        assert!(err.contains("no authentication boundary"));
    }
}
