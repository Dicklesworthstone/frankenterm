//! Explicit, read-only native terminal observation over finite HTTP responses.
//!
//! The operator grants access to at most eight exact native registrations at
//! startup. A viewer session alone grants no raw-screen access. Each response
//! negotiates a fresh browser model against one immutable publication; this is
//! not a WebSocket, an applied-delivery acknowledgment, or controller authority.
//! All viewers share one capture per pane per refresh interval. A publication
//! is reused for at most 500 ms after preparation and always belongs to the
//! original registration. The coherent capture itself has a three-second cap.

use super::auth::RawTerminalReadPermit;
use super::error::{ApiResponse, json_err};
use super::terminal_projection::{TerminalProjectionError, scope_for_identity};
use crate::cx::Cx;
use crate::vendored::{DirectMuxClientConfig, MuxPool, MuxPoolConfig, MuxRecoveryConfig};
use crate::web_framework::{FrameworkRequestBody, Request, Response, StatusCode};
use crate::wezterm::WeztermClient;
use frankenterm_terminal_wire::{
    self as wire, Capabilities, Capability, ClientMessage, Dimensions, FrozenSnapshot, Id,
    PaneIdentity, Scope, ServerMessage, ServerSession, Sha256, Subscribed, WireU64,
};
use rand::{TryRng, rngs::SysRng};
use serde::{Deserialize, Serialize};
use std::future::{Future, poll_fn};
use std::io::{self, Write};
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::{Duration, Instant};

const SCHEMA: &str = "ft.native-observer.v1";
const MAX_CONFIG_BYTES: usize = 64 * 1024;
const MAX_PANES: usize = 8;
const MAX_HELLO_BYTES: usize = 4096;
const MAX_PUBLICATION_BYTES: usize = 2 * 1024 * 1024;
// Nesting canonical JSON frames as strings can double quotes/backslashes.
// Canonical frames contain no unescaped control characters.
const MAX_RESPONSE_BYTES: usize = 2 * MAX_PUBLICATION_BYTES + 16 * 1024;
const MAX_INVENTORY_BYTES: usize = 16 * 1024;
const MAX_RESPONSE_STORAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_CAPTURES: usize = 2;
const REFRESH: Duration = Duration::from_millis(500);
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObserverConfig {
    host_id: String,
    mux_socket: String,
    pane_ids: Vec<u64>,
}

impl ObserverConfig {
    fn parse(bytes: &[u8]) -> crate::Result<Self> {
        let invalid = || startup_error("native_observer_invalid_config");
        if bytes.is_empty() || bytes.len() > MAX_CONFIG_BYTES {
            return Err(invalid());
        }
        let config: Self = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        let host = uuid::Uuid::parse_str(&config.host_id).map_err(|_| invalid())?;
        if host.is_nil()
            || host.to_string() != config.host_id
            || config.mux_socket.len() > 4096
            || config.mux_socket.contains('\0')
            || !Path::new(&config.mux_socket).is_absolute()
            || config.pane_ids.is_empty()
            || config.pane_ids.len() > MAX_PANES
            || config.pane_ids.iter().enumerate().any(|(index, pane)| {
                config.pane_ids[..index].contains(pane) || usize::try_from(*pane).is_err()
            })
        {
            return Err(invalid());
        }
        Ok(config)
    }
}

fn startup_error(code: &'static str) -> crate::Error {
    crate::Error::runtime_backend("native terminal observer startup", code)
}

type CaptureFuture<'a> =
    Pin<Box<dyn Future<Output = Result<FrozenSnapshot, TerminalProjectionError>> + Send + 'a>>;

/// The only backend operation available to the HTTP observer is a pinned read.
/// Keeping the narrow boundary here also lets tests count real handler reads.
trait SnapshotSource: Send + Sync {
    fn capture<'a>(
        &'a self,
        cx: &'a Cx,
        pane_id: u64,
        identity: &'a codec::PaneIdentityV1,
        scope: Scope,
        snapshot_id: WireU64,
    ) -> CaptureFuture<'a>;
}

impl SnapshotSource for WeztermClient {
    fn capture<'a>(
        &'a self,
        cx: &'a Cx,
        pane_id: u64,
        identity: &'a codec::PaneIdentityV1,
        scope: Scope,
        snapshot_id: WireU64,
    ) -> CaptureFuture<'a> {
        Box::pin(self.terminal_snapshot_with_cx(cx, pane_id, identity, scope, snapshot_id))
    }
}

struct PinnedPane {
    pane_id: u64,
    native: codec::PaneIdentityV1,
    identity: PaneIdentity,
    capturing: AtomicBool,
    state: Mutex<PaneState>,
}

#[derive(Default)]
struct PaneState {
    revoked: bool,
    epoch: u64,
    last_started: Option<Instant>,
    cached: Option<Arc<CachedPublication>>,
}

struct CachedPublication {
    prepared_at: Instant,
    session: Id,
    scope: Scope,
    dimensions: Dimensions,
    sequence: WireU64,
    frames: Vec<String>,
}

/// Counts owned storage, not requests that have already returned a response.
/// The response body retains its reservation through slow reads and disposal.
struct Capacity {
    used: AtomicUsize,
    limit: usize,
}

impl Capacity {
    fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            used: AtomicUsize::new(0),
            limit,
        })
    }

    fn reserve(self: &Arc<Self>, amount: usize) -> Option<Reservation> {
        self.used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(amount).filter(|next| *next <= self.limit)
            })
            .ok()?;
        Some(Reservation {
            capacity: Arc::clone(self),
            amount,
        })
    }
}

struct Reservation {
    capacity: Arc<Capacity>,
    amount: usize,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.capacity.used.fetch_sub(self.amount, Ordering::AcqRel);
    }
}

struct CaptureOwner {
    pane: Arc<PinnedPane>,
    _global: Reservation,
}

impl Drop for CaptureOwner {
    fn drop(&mut self) {
        self.pane.capturing.store(false, Ordering::Release);
    }
}

/// One explicitly configured native route, shared by all authenticated viewers.
/// There are no tasks, listeners, process effects or implicit socket discovery.
pub struct NativeTerminalObserver {
    host: Id,
    asset: Sha256,
    source: Arc<dyn SnapshotSource>,
    panes: Vec<Arc<PinnedPane>>,
    captures: Arc<Capacity>,
    response_storage: Arc<Capacity>,
}

impl std::fmt::Debug for NativeTerminalObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeTerminalObserver")
            .field("pane_count", &self.panes.len())
            .finish_non_exhaustive()
    }
}

impl NativeTerminalObserver {
    /// Pin all configured native identities before the HTTP listener opens.
    /// Any unavailable/unsupported pane fails the complete explicit grant.
    pub async fn from_config_with_cx(cx: &Cx, bytes: &[u8], asset: Sha256) -> crate::Result<Self> {
        let config = ObserverConfig::parse(bytes)?;
        let host = Id::new(&config.host_id)
            .map_err(|_| startup_error("native_observer_invalid_config"))?;
        let pool = Arc::new(MuxPool::new(MuxPoolConfig {
            pool: crate::pool::PoolConfig {
                max_size: MAX_CAPTURES,
                idle_timeout: Duration::from_secs(30),
                acquire_timeout: Duration::from_millis(10),
            },
            mux: DirectMuxClientConfig {
                connect_timeout: CAPTURE_TIMEOUT,
                read_timeout: CAPTURE_TIMEOUT,
                write_timeout: CAPTURE_TIMEOUT,
                ..DirectMuxClientConfig::default().with_socket_path(&config.mux_socket)
            },
            recovery: MuxRecoveryConfig {
                enabled: false,
                ..MuxRecoveryConfig::default()
            },
            ..MuxPoolConfig::default()
        }));
        let client = WeztermClient::with_socket(config.mux_socket).with_mux_pool(pool);
        let mut panes = Vec::with_capacity(config.pane_ids.len());
        for pane_id in config.pane_ids {
            cx.checkpoint()
                .map_err(|_| startup_error("native_observer_startup_cancelled"))?;
            let native = crate::runtime_async::timeout_with_cx(
                cx,
                CAPTURE_TIMEOUT,
                Box::pin(client.pane_native_identity_with_cx(cx, pane_id)),
            )
            .await
            .map_err(|_| startup_error("native_observer_identity_unavailable"))?
            .map_err(|_| startup_error("native_observer_identity_unavailable"))?
            .ok_or_else(|| startup_error("native_observer_identity_unavailable"))?;
            let scope = scope_for_identity(host.clone(), &native, WireU64(0))
                .map_err(|_| startup_error("native_observer_identity_unavailable"))?;
            // Two configured numbers must not alias one live registration.
            if panes
                .iter()
                .any(|pane: &Arc<PinnedPane>| pane.identity == scope.identity)
            {
                return Err(startup_error("native_observer_duplicate_identity"));
            }
            panes.push(Arc::new(PinnedPane {
                pane_id,
                native,
                identity: scope.identity,
                capturing: AtomicBool::new(false),
                state: Mutex::new(PaneState::default()),
            }));
        }
        Ok(Self {
            host,
            asset,
            source: Arc::new(client),
            panes,
            captures: Capacity::new(MAX_CAPTURES),
            response_storage: Capacity::new(MAX_RESPONSE_STORAGE_BYTES),
        })
    }

    fn admission(&self, req: &Request) -> Result<SnapshotRequest, ObserverError> {
        let (pane_id, incarnation) = parse_target(req.query().unwrap_or(""))?;
        let pane = self
            .panes
            .iter()
            .find(|pane| {
                pane.pane_id == pane_id && pane.identity.incarnation.as_str() == incarnation
            })
            .cloned()
            .ok_or(ObserverError::Denied)?;
        if req.headers().get("content-type") != Some(b"application/json".as_slice()) {
            return Err(ObserverError::Request);
        }
        let FrameworkRequestBody::Bytes(body) = req.body() else {
            return Err(ObserverError::Request);
        };
        if body.is_empty() || body.len() > MAX_HELLO_BYTES {
            return Err(ObserverError::Request);
        }
        let frame = wire::decode_client(body).map_err(|_| ObserverError::Protocol)?;
        let ClientMessage::Hello(hello) = frame.message else {
            return Err(ObserverError::Protocol);
        };
        if hello.host != self.host
            || hello.asset != self.asset
            || hello.required.len() != 2
            || !hello
                .required
                .as_slice()
                .contains(&Capability::TerminalState)
            || !hello
                .required
                .as_slice()
                .contains(&Capability::ResourceReferences)
            || !hello.optional.is_empty()
        {
            return Err(ObserverError::Protocol);
        }
        // Exercise the canonical negotiation before claiming native work.
        let mut server = self.session(Id::new("http-observer-validation")?)?;
        server.negotiate(body)?;
        Ok(SnapshotRequest {
            pane,
            hello: body.clone(),
            hello_id: hello.hello_id,
        })
    }

    fn session(&self, id: Id) -> Result<ServerSession, ObserverError> {
        let mut capabilities = Capabilities::new();
        capabilities.try_push(Capability::TerminalState)?;
        capabilities.try_push(Capability::ResourceReferences)?;
        Ok(ServerSession::new(
            self.host.clone(),
            id,
            self.asset.clone(),
            capabilities,
        )?)
    }

    async fn publication(
        &self,
        cx: &Cx,
        request: &SnapshotRequest,
    ) -> Result<Arc<CachedPublication>, ObserverError> {
        let now = Instant::now();
        {
            let state = request
                .pane
                .state
                .lock()
                .map_err(|_| ObserverError::Unavailable)?;
            if state.revoked {
                return Err(ObserverError::Gone);
            }
            if let Some(cached) = state.cached.as_ref()
                && now.saturating_duration_since(cached.prepared_at) < REFRESH
            {
                return Ok(Arc::clone(cached));
            }
        }
        // No wait queue, task per viewer, or N-viewer amplification of reads.
        let global = self.captures.reserve(1).ok_or(ObserverError::Busy)?;
        if request
            .pane
            .capturing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(ObserverError::Busy);
        }
        let _owner = CaptureOwner {
            pane: Arc::clone(&request.pane),
            _global: global,
        };
        let epoch = {
            let mut state = request
                .pane
                .state
                .lock()
                .map_err(|_| ObserverError::Unavailable)?;
            if state.revoked {
                return Err(ObserverError::Gone);
            }
            // Another request can finish between our cache check and claim.
            if let Some(cached) = state.cached.as_ref()
                && now.saturating_duration_since(cached.prepared_at) < REFRESH
            {
                return Ok(Arc::clone(cached));
            }
            if state
                .last_started
                .is_some_and(|started| now.saturating_duration_since(started) < REFRESH)
            {
                return Err(ObserverError::Busy);
            }
            state.cached = None;
            state.last_started = Some(now);
            let Some(epoch) = state.epoch.checked_add(1) else {
                state.revoked = true;
                return Err(ObserverError::Gone);
            };
            state.epoch = epoch;
            epoch
        };
        let scope = Scope {
            identity: request.pane.identity.clone(),
            epoch: WireU64(epoch),
        };
        let snapshot = match self
            .source
            .capture(
                cx,
                request.pane.pane_id,
                &request.pane.native,
                scope.clone(),
                WireU64(epoch),
            )
            .await
        {
            Ok(snapshot) => snapshot,
            Err(
                TerminalProjectionError::IdentityChanged
                | TerminalProjectionError::IdentityUnavailable,
            ) => {
                let mut state = request
                    .pane
                    .state
                    .lock()
                    .map_err(|_| ObserverError::Unavailable)?;
                state.revoked = true;
                state.cached = None;
                return Err(ObserverError::Gone);
            }
            Err(
                TerminalProjectionError::LimitExceeded
                | TerminalProjectionError::Unsupported(_)
                | TerminalProjectionError::UnsupportedPane,
            ) => return Err(ObserverError::Unsupported),
            Err(_) => return Err(ObserverError::Unavailable),
        };
        if snapshot.scope != scope || snapshot.snapshot_id != WireU64(epoch) {
            return Err(ObserverError::Unavailable);
        }
        let mut session_bytes = [0_u8; 16];
        SysRng
            .try_fill_bytes(&mut session_bytes)
            .map_err(|_| ObserverError::Unavailable)?;
        let session = Id::new(&hex::encode(session_bytes))?;
        let dimensions = snapshot.dimensions.clone();
        let sequence = snapshot.sequence;
        let mut server = self.session(session.clone())?;
        server.negotiate(&request.hello)?;
        server.bind_scope(scope.clone(), dimensions.clone(), WireU64(0))?;
        let publication = server
            .encode_snapshot(snapshot)
            .map_err(|error| match error {
                wire::WireError::FrameTooLarge | wire::WireError::LimitExceeded => {
                    ObserverError::Unsupported
                }
                _ => ObserverError::Unavailable,
            })?;
        if publication.wire_bytes() > MAX_PUBLICATION_BYTES {
            return Err(ObserverError::Unsupported);
        }
        let frames = publication
            .into_frames()
            .into_iter()
            .map(|bytes| String::from_utf8(bytes).map_err(|_| ObserverError::Unavailable))
            .collect::<Result<Vec<_>, _>>()?;
        let cached = Arc::new(CachedPublication {
            prepared_at: Instant::now(),
            session,
            scope,
            dimensions,
            sequence,
            frames,
        });
        let mut state = request
            .pane
            .state
            .lock()
            .map_err(|_| ObserverError::Unavailable)?;
        if state.revoked {
            return Err(ObserverError::Gone);
        }
        // Eight bounded entries retain at most sixteen MiB of frame bytes.
        state.cached = Some(Arc::clone(&cached));
        Ok(cached)
    }

    fn snapshot_response(
        &self,
        cx: &Cx,
        permit: RawTerminalReadPermit,
        request: &SnapshotRequest,
        publication: &CachedPublication,
    ) -> Result<Response, ObserverError> {
        if !permit.is_valid() {
            return Err(ObserverError::Denied);
        }
        let mut server = self.session(publication.session.clone())?;
        let welcome = String::from_utf8(server.negotiate(&request.hello)?)
            .map_err(|_| ObserverError::Unavailable)?;
        let subscribed = String::from_utf8(server.encode_response(ServerMessage::Subscribed(
            Subscribed {
                scope: publication.scope.clone(),
                request_id: request.hello_id.clone(),
                sequence: publication.sequence,
                dimensions: publication.dimensions.clone(),
            },
        ))?)
        .map_err(|_| ObserverError::Unavailable)?;
        let mut frames = Vec::with_capacity(publication.frames.len() + 2);
        frames.push(welcome.as_str());
        frames.push(subscribed.as_str());
        frames.extend(publication.frames.iter().map(String::as_str));
        self.response(
            cx,
            permit,
            SnapshotResponse {
                schema: SCHEMA,
                frames,
            },
            MAX_RESPONSE_BYTES,
        )
    }

    fn response<T: Serialize>(
        &self,
        cx: &Cx,
        permit: RawTerminalReadPermit,
        value: T,
        max_bytes: usize,
    ) -> Result<Response, ObserverError> {
        let reservation = self
            .response_storage
            .reserve(max_bytes)
            .ok_or(ObserverError::Busy)?;
        let mut writer = ResponseWriter {
            bytes: Vec::with_capacity(max_bytes),
            limit: max_bytes,
        };
        serde_json::to_writer(&mut writer, &ApiResponse::success(value))
            .map_err(|_| ObserverError::Unsupported)?;
        if !permit.is_valid() || cx.checkpoint().is_err() {
            return Err(ObserverError::Denied);
        }
        Ok(permit.into_response(writer.bytes, "application/json", cx, reservation))
    }
}

struct SnapshotRequest {
    pane: Arc<PinnedPane>,
    hello: Vec<u8>,
    hello_id: Id,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ObserverError {
    Request,
    Protocol,
    Denied,
    Gone,
    Busy,
    Unsupported,
    Unavailable,
}

impl From<wire::WireError> for ObserverError {
    fn from(_: wire::WireError) -> Self {
        Self::Protocol
    }
}

impl ObserverError {
    fn response(self) -> Response {
        let (status, code, message) = match self {
            Self::Request => (
                StatusCode::BAD_REQUEST,
                "native_observer_request",
                "Invalid native observer request",
            ),
            Self::Protocol => (
                StatusCode::BAD_REQUEST,
                "native_observer_protocol",
                "Native observer protocol negotiation failed",
            ),
            Self::Denied => (
                StatusCode::FORBIDDEN,
                "native_observer_denied",
                "Native terminal view is not authorized",
            ),
            Self::Gone => (
                StatusCode::from_u16(410),
                "native_observer_registration_ended",
                "The configured native registration has ended; restart the observer to grant a new attachment",
            ),
            Self::Busy => (
                StatusCode::TOO_MANY_REQUESTS,
                "native_observer_busy",
                "Native observer capacity is occupied; retry after the refresh interval",
            ),
            Self::Unsupported => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "native_observer_unrepresentable",
                "This native screen exceeds the observer's supported features or finite limits",
            ),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "native_observer_unavailable",
                "A coherent native terminal snapshot is unavailable",
            ),
        };
        let response = json_err(status, code, message);
        if self == Self::Busy {
            response.header("retry-after", b"1".to_vec())
        } else {
            response
        }
    }
}

/// The accepted query is intentionally exact: no repeated selectors,
/// percent-encoded aliases, implicit host changes, or numeric rounding.
fn parse_target(query: &str) -> Result<(u64, &str), ObserverError> {
    if query.len() > 256 {
        return Err(ObserverError::Request);
    }
    let mut pane_id = None;
    let mut incarnation = None;
    for component in query.split('&') {
        let (key, value) = component.split_once('=').ok_or(ObserverError::Request)?;
        match key {
            "pane_id" if pane_id.is_none() => {
                let parsed = value.parse::<u64>().map_err(|_| ObserverError::Request)?;
                if parsed.to_string() != value {
                    return Err(ObserverError::Request);
                }
                pane_id = Some(parsed);
            }
            "incarnation" if incarnation.is_none() => {
                if value.is_empty()
                    || !value
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit() || byte == b'.')
                {
                    return Err(ObserverError::Request);
                }
                incarnation = Some(value);
            }
            _ => return Err(ObserverError::Request),
        }
    }
    Ok((
        pane_id.ok_or(ObserverError::Request)?,
        incarnation.ok_or(ObserverError::Request)?,
    ))
}

struct ResponseWriter {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for ResponseWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(io::Error::other("native_observer_response_limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Serialize)]
struct InventoryPane<'a> {
    pane_id: String,
    identity: &'a PaneIdentity,
}

#[derive(Serialize)]
struct Inventory<'a> {
    schema: &'static str,
    host: &'a Id,
    asset: &'a Sha256,
    panes: Vec<InventoryPane<'a>>,
    refresh_ms: u64,
    max_response_bytes: usize,
}

#[derive(Serialize)]
struct SnapshotResponse<'a> {
    schema: &'static str,
    frames: Vec<&'a str>,
}

pub(super) fn handle_panes(
    cx: &Cx,
    req: &Request,
    observer: Arc<NativeTerminalObserver>,
) -> Response {
    let permit = match RawTerminalReadPermit::admit(req) {
        Ok(permit) => permit,
        Err(response) => return response,
    };
    if req.query().is_some_and(|query| !query.is_empty()) {
        return ObserverError::Request.response();
    }
    let panes = observer
        .panes
        .iter()
        .filter(|pane| pane.state.lock().is_ok_and(|state| !state.revoked))
        .map(|pane| InventoryPane {
            pane_id: pane.pane_id.to_string(),
            identity: &pane.identity,
        })
        .collect();
    observer
        .response(
            cx,
            permit,
            Inventory {
                schema: SCHEMA,
                host: &observer.host,
                asset: &observer.asset,
                panes,
                refresh_ms: 500,
                max_response_bytes: MAX_RESPONSE_BYTES,
            },
            MAX_INVENTORY_BYTES,
        )
        .unwrap_or_else(ObserverError::response)
}

pub(super) fn handle_snapshot(
    cx: &Cx,
    req: &Request,
    observer: Arc<NativeTerminalObserver>,
) -> Pin<Box<dyn Future<Output = Response> + Send>> {
    // Authentication and complete wire validation precede both cache access
    // and native admission, including when the returned future is never polled.
    let permit = RawTerminalReadPermit::admit(req);
    let request = permit.as_ref().ok().map(|_| observer.admission(req));
    let cx = cx.clone();
    Box::pin(async move {
        let permit = match permit {
            Ok(permit) => permit,
            Err(response) => return response,
        };
        let request = match request {
            Some(Ok(request)) => request,
            Some(Err(error)) => return error.response(),
            None => return ObserverError::Denied.response(),
        };
        if !permit.is_valid() || cx.checkpoint().is_err() {
            return ObserverError::Denied.response();
        }
        let mut ended = permit.shutdown(&cx);
        let mut capture = Box::pin(crate::runtime_async::timeout_with_cx(
            &cx,
            CAPTURE_TIMEOUT,
            observer.publication(&cx, &request),
        ));
        let publication = poll_fn(|task| {
            if ended.as_mut().poll(task).is_ready() {
                return Poll::Ready(Err(ObserverError::Denied));
            }
            match capture.as_mut().poll(task) {
                Poll::Ready(Ok(result)) => Poll::Ready(result),
                Poll::Ready(Err(_)) => Poll::Ready(Err(ObserverError::Unavailable)),
                Poll::Pending => Poll::Pending,
            }
        })
        .await;
        // Release the capture claim before constructing or returning a body.
        drop(capture);
        drop(ended);
        match publication {
            Ok(publication) => observer
                .snapshot_response(&cx, permit, &request, &publication)
                .unwrap_or_else(ObserverError::response),
            Err(error) => error.response(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_async::CompatRuntime;
    use crate::web::auth::{SessionAuthMiddleware, WebSessionAuth, handle_login};
    use crate::web_framework::{ControlFlow, Method, Middleware, RequestContext, ResponseBody};
    use std::task::{Context, Waker};

    const HOST: &str = "e5a0473d-17b2-4370-a110-5d74ddcf21a3";
    const TEST_PANE: u64 = 9_007_199_254_740_993;
    const SECRET: &str = "synthetic-native-observer-bootstrap-token";

    fn run_async_test<F: Future<Output = ()>>(future: F) {
        let runtime = crate::runtime_async::RuntimeBuilder::current_thread()
            .enable_all()
            .build()
            .expect("native observer test runtime");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(future);
        }));
        crate::runtime_async::test_support::finish_test_runtime(runtime, result);
    }

    fn native_identity() -> codec::PaneIdentityV1 {
        codec::PaneIdentityV1 {
            session_incarnation: mux::MuxSessionIncarnation::from_bytes([0x11; 16]),
            durable_pane_id: [0x22; 16],
            pane_registration: codec::ReliablePaneRegistrationIdentityV1::from_bytes([0x33; 16]),
        }
    }

    struct CountedSource {
        captures: AtomicUsize,
        mode: AtomicUsize,
    }

    impl SnapshotSource for CountedSource {
        fn capture<'a>(
            &'a self,
            _cx: &'a Cx,
            pane_id: u64,
            identity: &'a codec::PaneIdentityV1,
            scope: Scope,
            snapshot_id: WireU64,
        ) -> CaptureFuture<'a> {
            Box::pin(async move {
                self.captures.fetch_add(1, Ordering::SeqCst);
                assert_eq!(pane_id, TEST_PANE);
                assert_eq!(*identity, native_identity());
                assert_eq!(scope.identity.host.as_str(), HOST);
                match self.mode.load(Ordering::SeqCst) {
                    1 => return Err(TerminalProjectionError::IdentityChanged),
                    2 => std::future::pending::<()>().await,
                    _ => {}
                }
                Ok(test_snapshot(scope, snapshot_id))
            })
        }
    }

    fn test_snapshot(scope: Scope, snapshot_id: WireU64) -> FrozenSnapshot {
        let cells = ["A", "e\u{301}", "\""]
            .into_iter()
            .enumerate()
            .map(|(column, text)| wire::Cell {
                column: u16::try_from(column).unwrap(),
                text: wire::Text::new(text).unwrap(),
                width: 1,
                style: wire::CellStyle {
                    foreground: wire::Color::Rgb([14, 25, 36]),
                    background: wire::Color::Rgb([1, 2, 3]),
                    underline_color: wire::Color::Rgb([14, 25, 36]),
                    underline: wire::Underline::Curly,
                    attributes: wire::STYLE_BOLD,
                },
                hyperlink: None,
                image: None,
            })
            .collect::<Vec<_>>();
        FrozenSnapshot {
            scope,
            snapshot_id,
            sequence: WireU64(TEST_PANE),
            dimensions: Dimensions {
                columns: 3,
                rows: 1,
                pixel_width: 30,
                pixel_height: 20,
            },
            cursor: wire::Cursor {
                column: 2,
                row: 0,
                visible: true,
                blink: false,
                shape: wire::CursorShape::Bar,
            },
            modes: wire::TerminalModes {
                alternate_screen: true,
                mouse_tracking: false,
                bracketed_paste: true,
            },
            title: wire::Text::new("synthetic native pane").unwrap(),
            cwd: None,
            lines: vec![wire::Line {
                row: 0,
                stable_row: wire::WireI64(-2),
                cells: cells.try_into().unwrap(),
            }]
            .try_into()
            .unwrap(),
            hyperlinks: wire::BoundedVec::new(),
            images: wire::BoundedVec::new(),
        }
    }

    fn observer() -> (Arc<NativeTerminalObserver>, Arc<CountedSource>) {
        let source = Arc::new(CountedSource {
            captures: AtomicUsize::new(0),
            mode: AtomicUsize::new(0),
        });
        let native = native_identity();
        let host = Id::new(HOST).unwrap();
        let identity = scope_for_identity(host.clone(), &native, WireU64(0))
            .unwrap()
            .identity;
        let observer = Arc::new(NativeTerminalObserver {
            host,
            asset: Sha256::new(&"a".repeat(64)).unwrap(),
            source: source.clone(),
            panes: vec![Arc::new(PinnedPane {
                pane_id: TEST_PANE,
                native,
                identity,
                capturing: AtomicBool::new(false),
                state: Mutex::new(PaneState::default()),
            })],
            captures: Capacity::new(MAX_CAPTURES),
            response_storage: Capacity::new(MAX_RESPONSE_STORAGE_BYTES),
        });
        (observer, source)
    }

    fn hello(observer: &NativeTerminalObserver, suffix: &str) -> wire::Hello {
        wire::Hello {
            host: observer.host.clone(),
            hello_id: Id::new(&format!("http-observer-hello-{suffix}")).unwrap(),
            asset: observer.asset.clone(),
            required: vec![Capability::TerminalState, Capability::ResourceReferences]
                .try_into()
                .unwrap(),
            optional: Capabilities::new(),
        }
    }

    fn snapshot_request(observer: &NativeTerminalObserver, hello: wire::Hello) -> Request {
        let mut req = Request::new(Method::Post, "/terminal/snapshot");
        req.set_query(Some(format!(
            "pane_id={TEST_PANE}&incarnation={}",
            observer.panes[0].identity.incarnation.as_str()
        )));
        req.headers_mut()
            .insert("content-type", b"application/json".to_vec());
        req.set_body(FrameworkRequestBody::Bytes(
            wire::encode_client(
                &wire::ClientFrame::new(None, ClientMessage::Hello(hello)).unwrap(),
            )
            .unwrap(),
        ));
        req
    }

    struct AuthenticatedViewer {
        middleware: SessionAuthMiddleware,
        cookie: Vec<u8>,
        epoch: Vec<u8>,
    }

    impl AuthenticatedViewer {
        async fn new(cx: &Cx) -> Self {
            let auth = WebSessionAuth::new(SECRET).unwrap();
            let middleware = SessionAuthMiddleware::new(Some(auth), std::iter::empty());
            middleware.bind_listener("127.0.0.1:4321".parse().unwrap());
            let mut login = Request::new(Method::Post, "/auth/session");
            browser_headers(&mut login);
            login
                .headers_mut()
                .insert("content-type", b"application/json".to_vec());
            login.set_body(FrameworkRequestBody::Bytes(
                serde_json::to_vec(&serde_json::json!({"token": SECRET})).unwrap(),
            ));
            let context = RequestContext::new(cx.clone(), 1);
            assert!(matches!(
                middleware.before(&context, &mut login).await,
                ControlFlow::Continue
            ));
            let response = handle_login(&mut login);
            assert_eq!(response.status(), StatusCode::OK);
            let cookie = response
                .headers()
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("set-cookie"))
                .map(|(_, bytes)| bytes.split(|byte| *byte == b';').next().unwrap().to_vec())
                .unwrap();
            let value = collect_json(response).await;
            let epoch = value["data"]["session_epoch"]
                .as_str()
                .unwrap()
                .as_bytes()
                .to_vec();
            Self {
                middleware,
                cookie,
                epoch,
            }
        }

        async fn admit(&self, cx: &Cx, req: &mut Request) {
            browser_headers(req);
            req.headers_mut().insert("cookie", self.cookie.clone());
            req.headers_mut()
                .insert("x-ft-session-epoch", self.epoch.clone());
            let context = RequestContext::new(cx.clone(), 2);
            assert!(matches!(
                self.middleware.before(&context, req).await,
                ControlFlow::Continue
            ));
        }
    }

    fn browser_headers(req: &mut Request) {
        req.headers_mut().insert("host", b"localhost:4321".to_vec());
        req.headers_mut()
            .insert("origin", b"http://localhost:4321".to_vec());
    }

    async fn collect_json(response: Response) -> serde_json::Value {
        let (_, _, body) = response.into_parts();
        let bytes = match body {
            ResponseBody::Bytes(bytes) => bytes,
            ResponseBody::Stream(mut stream) => {
                let mut bytes = Vec::new();
                while let Some(chunk) = poll_fn(|task| stream.as_mut().poll_next(task)).await {
                    assert!(bytes.len() + chunk.len() <= MAX_RESPONSE_BYTES);
                    bytes.extend(chunk);
                }
                bytes
            }
            ResponseBody::Empty => panic!("observer response must be finite JSON"),
        };
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn explicit_native_config_refuses_ambiguous_or_unbounded_grants() {
        let valid = serde_json::json!({
            "host_id": HOST, "mux_socket": "/tmp/owned-mux.sock", "pane_ids": [0, 7]
        });
        assert!(ObserverConfig::parse(&serde_json::to_vec(&valid).unwrap()).is_ok());
        for change in [
            serde_json::json!({"host_id":"00000000-0000-0000-0000-000000000000"}),
            serde_json::json!({"host_id":"local-hostname"}),
            serde_json::json!({"mux_socket":"relative.sock"}),
            serde_json::json!({"pane_ids":[]}),
            serde_json::json!({"pane_ids":[7,7]}),
            serde_json::json!({"pane_ids":[0,1,2,3,4,5,6,7,8]}),
            serde_json::json!({"all_panes":true}),
        ] {
            let mut candidate = valid.clone();
            for (key, value) in change.as_object().unwrap() {
                candidate[key] = value.clone();
            }
            assert!(ObserverConfig::parse(&serde_json::to_vec(&candidate).unwrap()).is_err());
        }
        assert!(ObserverConfig::parse(&vec![b' '; MAX_CONFIG_BYTES + 1]).is_err());
    }

    #[test]
    fn exact_http_selectors_reject_duplicates_aliases_and_precision_loss() {
        assert_eq!(
            parse_target("incarnation=aa.bb&pane_id=9007199254740993").unwrap(),
            (TEST_PANE, "aa.bb")
        );
        for query in [
            "pane_id=01&incarnation=aa.bb",
            "pane_id=+1&incarnation=aa.bb",
            "pane_id=18446744073709551616&incarnation=aa.bb",
            "pane_id=1&pane_id=2&incarnation=aa.bb",
            "pane_id=1&incarnation=aa.bb&incarnation=cc.dd",
            "pane_id=1&incarnation=aa%2ebb",
            "pane_id=1&incarnation=aa.bb&host=another",
        ] {
            assert!(parse_target(query).is_err(), "{query}");
        }
    }

    #[test]
    fn raw_http_admission_and_protocol_failures_perform_no_native_reads() {
        run_async_test(async {
            let cx = crate::cx::for_request();
            let (observer, source) = observer();
            let req = snapshot_request(&observer, hello(&observer, "anonymous"));
            assert_eq!(
                handle_snapshot(&cx, &req, Arc::clone(&observer))
                    .await
                    .status(),
                StatusCode::UNAUTHORIZED
            );
            let viewer = AuthenticatedViewer::new(&cx).await;
            for variant in 0..3 {
                let mut proposed = hello(&observer, "rejected");
                match variant {
                    0 => proposed.asset = Sha256::new(&"b".repeat(64)).unwrap(),
                    1 => proposed.host = Id::new("different-host").unwrap(),
                    _ => proposed.required.try_push(Capability::Input).unwrap(),
                }
                let mut req = snapshot_request(&observer, proposed);
                viewer.admit(&cx, &mut req).await;
                assert_eq!(
                    handle_snapshot(&cx, &req, Arc::clone(&observer))
                        .await
                        .status(),
                    StatusCode::BAD_REQUEST
                );
            }
            assert_eq!(source.captures.load(Ordering::SeqCst), 0);
            assert_eq!(observer.captures.used.load(Ordering::Acquire), 0);
        });
    }

    #[test]
    fn authenticated_http_observers_share_capture_and_negotiate_independent_hellos() {
        run_async_test(async {
            let cx = crate::cx::for_request();
            let (observer, source) = observer();
            let viewer = AuthenticatedViewer::new(&cx).await;
            let mut prior_snapshot_frames = None;
            for suffix in ["first", "second", "third"] {
                let proposed = hello(&observer, suffix);
                let mut browser = wire::BrowserSession::new(proposed.clone()).unwrap();
                browser.hello_frame().unwrap();
                let mut req = snapshot_request(&observer, proposed.clone());
                viewer.admit(&cx, &mut req).await;
                let response = handle_snapshot(&cx, &req, Arc::clone(&observer)).await;
                assert_eq!(response.status(), StatusCode::OK);
                let value = collect_json(response).await;
                assert_eq!(value["data"]["schema"], SCHEMA);
                let frames = value["data"]["frames"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|value| value.as_str().unwrap().to_owned())
                    .collect::<Vec<_>>();
                browser.accept_welcome(frames[0].as_bytes()).unwrap();
                let ServerMessage::Subscribed(subscribed) = browser
                    .decode_response(frames[1].as_bytes())
                    .unwrap()
                    .message
                else {
                    panic!("subscription must precede the snapshot");
                };
                assert_eq!(subscribed.request_id, proposed.hello_id);
                assert_eq!(subscribed.scope.identity, observer.panes[0].identity);
                assert_eq!(subscribed.sequence, WireU64(TEST_PANE));
                browser
                    .bind_scope(subscribed.scope, subscribed.dimensions, subscribed.sequence)
                    .unwrap();
                let messages = frames[2..]
                    .iter()
                    .map(|frame| browser.decode_response(frame.as_bytes()).unwrap().message)
                    .collect::<Vec<_>>();
                assert!(matches!(
                    messages.first(),
                    Some(ServerMessage::SnapshotStart(_))
                ));
                assert!(matches!(
                    messages.last(),
                    Some(ServerMessage::SnapshotEnd(_))
                ));
                let text = messages
                    .iter()
                    .filter_map(|message| match message {
                        ServerMessage::SnapshotChunk(chunk) => Some(chunk.patch.lines.as_slice()),
                        _ => None,
                    })
                    .flatten()
                    .flat_map(|line| line.cells.as_slice())
                    .map(|cell| cell.text.as_str())
                    .collect::<String>();
                assert_eq!(text, "Ae\u{301}\"");
                if let Some(previous) = prior_snapshot_frames.as_ref() {
                    assert_eq!(&frames[2..], previous);
                }
                prior_snapshot_frames = Some(frames[2..].to_vec());
            }
            assert_eq!(source.captures.load(Ordering::SeqCst), 1);
            assert_eq!(observer.response_storage.used.load(Ordering::Acquire), 0);

            let mut req = Request::new(Method::Get, "/terminal/panes");
            viewer.admit(&cx, &mut req).await;
            let inventory = collect_json(handle_panes(&cx, &req, Arc::clone(&observer))).await;
            assert_eq!(
                inventory["data"]["panes"][0]["pane_id"],
                TEST_PANE.to_string()
            );
            assert_eq!(inventory["data"]["refresh_ms"], 500);
            assert_eq!(source.captures.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn a_replaced_native_registration_is_permanently_revoked_without_retargeting() {
        run_async_test(async {
            let cx = crate::cx::for_request();
            let (observer, source) = observer();
            let req = snapshot_request(&observer, hello(&observer, "replacement"));
            let request = observer.admission(&req).unwrap();
            observer.publication(&cx, &request).await.unwrap();
            {
                let mut state = observer.panes[0].state.lock().unwrap();
                state.cached = None;
                state.last_started = None;
            }
            source.mode.store(1, Ordering::SeqCst);
            assert!(matches!(
                observer.publication(&cx, &request).await,
                Err(ObserverError::Gone)
            ));
            source.mode.store(0, Ordering::SeqCst);
            assert!(matches!(
                observer.publication(&cx, &request).await,
                Err(ObserverError::Gone)
            ));
            assert_eq!(source.captures.load(Ordering::SeqCst), 2);
            assert!(observer.panes[0].state.lock().unwrap().cached.is_none());
        });
    }

    #[test]
    fn unfinished_shared_capture_is_nonwaiting_and_drop_releases_both_claims() {
        let cx = crate::cx::for_request();
        let (observer, source) = observer();
        source.mode.store(2, Ordering::SeqCst);
        let req = snapshot_request(&observer, hello(&observer, "pending"));
        let request = observer.admission(&req).unwrap();
        let mut capture = Box::pin(observer.publication(&cx, &request));
        let mut task = Context::from_waker(Waker::noop());
        assert!(capture.as_mut().poll(&mut task).is_pending());
        let mut competing = Box::pin(observer.publication(&cx, &request));
        assert!(matches!(
            competing.as_mut().poll(&mut task),
            Poll::Ready(Err(ObserverError::Busy))
        ));
        drop(competing);
        assert_eq!(source.captures.load(Ordering::SeqCst), 1);
        assert_eq!(observer.captures.used.load(Ordering::Acquire), 1);
        drop(capture);
        assert_eq!(observer.captures.used.load(Ordering::Acquire), 0);
        assert!(!observer.panes[0].capturing.load(Ordering::Acquire));
        assert!(observer.panes[0].state.lock().unwrap().cached.is_none());
    }

    #[test]
    fn slow_http_body_holds_global_byte_budget_until_disposed() {
        run_async_test(async {
            let cx = crate::cx::for_request();
            let (mut observer, source) = observer();
            Arc::get_mut(&mut observer).unwrap().response_storage =
                Capacity::new(MAX_RESPONSE_BYTES);
            let viewer = AuthenticatedViewer::new(&cx).await;
            let mut req = snapshot_request(&observer, hello(&observer, "slow"));
            viewer.admit(&cx, &mut req).await;
            let held = handle_snapshot(&cx, &req, Arc::clone(&observer)).await;
            assert_eq!(held.status(), StatusCode::OK);
            assert_eq!(
                observer.response_storage.used.load(Ordering::Acquire),
                MAX_RESPONSE_BYTES
            );
            assert_eq!(
                handle_snapshot(&cx, &req, Arc::clone(&observer))
                    .await
                    .status(),
                StatusCode::TOO_MANY_REQUESTS
            );
            assert_eq!(source.captures.load(Ordering::SeqCst), 1);
            drop(held);
            assert_eq!(observer.response_storage.used.load(Ordering::Acquire), 0);
            let recovered = handle_snapshot(&cx, &req, Arc::clone(&observer)).await;
            assert_eq!(recovered.status(), StatusCode::OK);
            collect_json(recovered).await;
            assert_eq!(observer.response_storage.used.load(Ordering::Acquire), 0);
        });
    }

    #[test]
    fn bounded_envelope_writer_refuses_escaped_overflow_before_growth() {
        let mut writer = ResponseWriter {
            bytes: Vec::with_capacity(32),
            limit: 32,
        };
        assert!(serde_json::to_writer(&mut writer, &"\"".repeat(32)).is_err());
        assert!(writer.bytes.len() <= 32);
        assert_eq!(writer.bytes.capacity(), 32);
        let capacity = Capacity::new(10);
        let held = capacity.reserve(7).unwrap();
        assert!(capacity.reserve(4).is_none());
        assert!(capacity.reserve(usize::MAX).is_none());
        drop(held);
        assert!(capacity.reserve(10).is_some());
    }
}
