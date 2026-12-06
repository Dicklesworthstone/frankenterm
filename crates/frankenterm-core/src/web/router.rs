//! Router assembly for the web server.
//!
//! This is the first strangler-fig extraction from `web.rs`, keeping
//! behavior identical while moving route wiring into `web/` modules.

use super::auth::{SessionAuthMiddleware, handle_login, handle_logout, handle_status};
use super::capture_context::handle_capture_context;
use super::handlers::{
    handle_bookmarks, handle_event_capture, handle_events, handle_panes, handle_ruleset_profile,
    handle_saved_searches, handle_search, health_response,
};
use super::middleware::{AppState, BodySizeGuard, RequestSpanLogger, StateInjector};
use super::sse::{handle_stream_deltas, handle_stream_events};
use super::ui_assets::UiAssetSet;
use super::{WebRuntimeLimits, WebSessionAuth};
use crate::events::EventBus;
use crate::policy::Redactor;
use crate::storage::StorageHandle;
use crate::web_framework::{
    App, AppBuilder, AppConfig, Method, Request, RequestContext, Response, ResponseBody,
    StatusCode, WebStreamLifecycle,
};
use std::sync::Arc;

#[cfg(test)]
pub(super) fn build_app(
    storage: Option<StorageHandle>,
    event_bus: Option<Arc<EventBus>>,
    redactor: Arc<Redactor>,
    runtime_limits: WebRuntimeLimits,
    event_source: &'static str,
    ui_assets: Option<Arc<UiAssetSet>>,
    session_auth: Option<WebSessionAuth>,
) -> App {
    build_app_with_native_observer(
        storage,
        event_bus,
        redactor,
        runtime_limits,
        event_source,
        ui_assets,
        session_auth,
        #[cfg(all(feature = "vendored", unix))]
        None,
    )
}

/// Native routes exist only after startup has pinned the explicitly granted
/// registrations. Ordinary capture-viewer configuration grants no raw access.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_app_with_native_observer(
    storage: Option<StorageHandle>,
    event_bus: Option<Arc<EventBus>>,
    redactor: Arc<Redactor>,
    runtime_limits: WebRuntimeLimits,
    event_source: &'static str,
    ui_assets: Option<Arc<UiAssetSet>>,
    session_auth: Option<WebSessionAuth>,
    #[cfg(all(feature = "vendored", unix))] native_observer: Option<
        Arc<super::native_terminal::NativeTerminalObserver>,
    >,
) -> App {
    let streams = WebStreamLifecycle::new();
    let state = AppState {
        storage,
        event_bus,
        redactor,
        runtime_limits,
    };
    let public_assets = ui_assets.as_ref().map_or_else(Vec::new, |ui| {
        let mut paths = ui.paths().map(|path| ui.route(path)).collect::<Vec<_>>();
        paths.extend(["/ui".to_string(), "/ui/".to_string()]);
        paths
    });
    let auth = SessionAuthMiddleware::new(session_auth, public_assets.into_iter());

    let builder = App::builder()
        // The framework's own body cap (and, through it, the server's parser
        // bound) is the advertised limit, not the framework's 1 MiB default.
        .config(AppConfig::new().max_body_size(runtime_limits.max_request_body_bytes))
        .openapi(super::openapi::config())
        .state(streams.clone())
        .state(auth.clone())
        .middleware(streams)
        .middleware(BodySizeGuard::new(runtime_limits.max_request_body_bytes))
        .middleware(auth)
        .middleware(RequestSpanLogger)
        .middleware(StateInjector { state })
        .route(
            "/auth/status",
            Method::Get,
            |_ctx: &RequestContext, req: &mut Request| {
                let response = handle_status(req);
                async move { response }
            },
        )
        .route(
            "/auth/session",
            Method::Post,
            |_ctx: &RequestContext, req: &mut Request| {
                let response = handle_login(req);
                async move { response }
            },
        )
        .route(
            "/auth/session",
            Method::Delete,
            |_ctx: &RequestContext, req: &mut Request| {
                let response = handle_logout(req);
                async move { response }
            },
        )
        .route(
            "/health",
            Method::Get,
            move |_ctx: &RequestContext, _req: &mut Request| async move {
                health_response(event_source)
            },
        )
        .route(
            "/panes",
            Method::Get,
            |ctx: &RequestContext, req: &mut Request| handle_panes(ctx.cx(), req),
        )
        .route(
            "/events",
            Method::Get,
            |_ctx: &RequestContext, req: &mut Request| handle_events(req),
        )
        .route(
            "/events/capture",
            Method::Get,
            |_ctx: &RequestContext, req: &mut Request| handle_event_capture(req),
        )
        .route(
            "/captures/context",
            Method::Get,
            |_ctx: &RequestContext, req: &mut Request| handle_capture_context(req),
        )
        .route(
            "/search",
            Method::Get,
            |_ctx: &RequestContext, req: &mut Request| handle_search(req),
        )
        .route(
            "/bookmarks",
            Method::Get,
            |_ctx: &RequestContext, req: &mut Request| handle_bookmarks(req),
        )
        .route(
            "/ruleset-profile",
            Method::Get,
            |_ctx: &RequestContext, req: &mut Request| handle_ruleset_profile(req),
        )
        .route(
            "/saved-searches",
            Method::Get,
            |_ctx: &RequestContext, req: &mut Request| handle_saved_searches(req),
        )
        .route(
            "/stream/events",
            Method::Get,
            |_ctx: &RequestContext, req: &mut Request| handle_stream_events(req),
        )
        .route(
            "/stream/deltas",
            Method::Get,
            |_ctx: &RequestContext, req: &mut Request| handle_stream_deltas(req),
        );
    #[cfg(all(feature = "vendored", unix))]
    let builder = match native_observer {
        Some(observer) => with_native_observer_routes(builder, observer),
        None => builder,
    };
    match ui_assets {
        Some(ui) => with_ui_routes(builder, &ui).build(),
        None => builder.build(),
    }
}

#[cfg(all(feature = "vendored", unix))]
fn with_native_observer_routes(
    builder: AppBuilder,
    observer: Arc<super::native_terminal::NativeTerminalObserver>,
) -> AppBuilder {
    let discovery = Arc::clone(&observer);
    builder
        .route(
            "/terminal/panes",
            Method::Get,
            move |ctx: &RequestContext, req: &mut Request| {
                let response =
                    super::native_terminal::handle_panes(ctx.cx(), req, Arc::clone(&discovery));
                async move { response }
            },
        )
        .route(
            "/terminal/snapshot",
            Method::Post,
            move |ctx: &RequestContext, req: &mut Request| {
                super::native_terminal::handle_snapshot(ctx.cx(), req, Arc::clone(&observer))
            },
        )
}

/// Serve the stable HTML shell and only this package's exact build-pinned
/// asset URLs. A request from a prior shell must never receive a newer WASM.
fn with_ui_routes(mut builder: AppBuilder, ui: &Arc<UiAssetSet>) -> AppBuilder {
    for path in ui.paths().map(str::to_owned) {
        let set = Arc::clone(ui);
        let route = ui.route(&path);
        builder = builder.route(
            route,
            Method::Get,
            move |_ctx: &RequestContext, _req: &mut Request| {
                let response = set.response(&path);
                async move { response }
            },
        );
    }
    let set = Arc::clone(ui);
    builder.route(
        "/ui/",
        Method::Get,
        move |_ctx: &RequestContext, req: &mut Request| {
            // The router ignores trailing slashes, but the page's relative
            // asset URLs resolve against `/` without one: send `/ui` to `/ui/`.
            let response = if req.path().ends_with('/') {
                set.response("index.html")
            } else {
                Response::with_status(StatusCode::PERMANENT_REDIRECT)
                    .header("location", b"/ui/".to_vec())
                    .header("cache-control", b"no-store".to_vec())
                    .body(ResponseBody::Bytes(Vec::new()))
            };
            async move { response }
        },
    )
}
