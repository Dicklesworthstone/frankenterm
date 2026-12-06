//! Shared `fastmcp` alias surface for MCP server/client modules.
//!
//! This centralizes framework-type seams so migration away from `fastmcp`
//! can be done in one place. Re-exports consumed by mcp.rs, mcp_bridge.rs,
//! mcp_tools.rs, and mcp_client.rs during strangler-fig migration.

#[cfg(feature = "mcp-client")]
use crate::config::McpClientConfig;
#[cfg(feature = "mcp-client")]
use crate::mcp_client::{
    ExternalServerConfig, McpClientContentItem, McpClientError, McpClientToolDefinition,
};

#[cfg(any(feature = "mcp", feature = "mcp-client"))]
#[allow(unused_imports)]
pub use fastmcp::legacy_2024::LegacyContent as FrameworkLegacyContent;
#[cfg(any(feature = "mcp", feature = "mcp-client"))]
#[allow(unused_imports)]
pub use fastmcp::memory::create_memory_transport_pair as framework_create_memory_transport_pair;
#[cfg(any(feature = "mcp", feature = "mcp-client"))]
#[allow(unused_imports)]
pub use fastmcp::testing::lab::TestClient as FrameworkTestClient;
#[cfg(any(feature = "mcp", feature = "mcp-client"))]
#[allow(unused_imports)]
pub use fastmcp::{
    Budget as FrameworkBudget, Content as FrameworkContent, Cx as FrameworkCx,
    McpContext as FrameworkMcpContext, McpError as FrameworkMcpError,
    McpResult as FrameworkMcpResult, ProtocolPolicy as FrameworkProtocolPolicy,
    Tool as FrameworkTool, ToolAnnotations as FrameworkToolAnnotations,
};

#[cfg(feature = "mcp-client")]
#[allow(unused_imports)]
pub use fastmcp::mcp_config::{
    ConfigLoader as FrameworkConfigLoader, ServerConfig as FrameworkServerConfig,
};

#[cfg(feature = "mcp-client")]
#[allow(unused_imports)]
pub use fastmcp::{
    Client as FrameworkClient, ClientBuilder as FrameworkClientBuilder,
    ClientProtocolPlan as FrameworkClientProtocolPlan, McpErrorCode as FrameworkMcpErrorCode,
    RequestTimeoutPolicy as FrameworkRequestTimeoutPolicy,
};

#[cfg(feature = "mcp")]
#[allow(unused_imports)]
pub use fastmcp::{
    JsonRpcMessage as FrameworkJsonRpcMessage, Prompt as FrameworkPrompt,
    Resource as FrameworkResource, ResourceContent as FrameworkResourceContent,
    ResourceHandler as FrameworkResourceHandler, ResourceTemplate as FrameworkResourceTemplate,
    ServerCapabilities as FrameworkServerCapabilities, ServerInfo as FrameworkServerInfo,
    StdioTransport as FrameworkStdioTransport, ToolHandler as FrameworkToolHandler,
    Transport as FrameworkTransport, TransportError as FrameworkTransportError,
};

#[cfg(feature = "mcp")]
#[allow(unused_imports)]
pub use fastmcp_server::{Server as FrameworkServer, ServerBuilder as FrameworkServerBuilder};

#[cfg(feature = "mcp")]
use std::sync::{Arc, Mutex};

/// Outcome at the concrete MCP response-transport boundary.
///
/// `DeliveryAcknowledged` means the complete response crossed the transport's
/// sender-side ownership boundary: production stdio wrote and flushed it, or
/// an in-memory transport atomically handed it to the peer queue. It
/// deliberately does **not** mean that the client process parsed, acknowledged,
/// or acted on the response.
#[cfg(feature = "mcp")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameworkResponseDeliveryOutcome {
    DeliveryAcknowledged,
    Failed,
}

#[cfg(feature = "mcp")]
pub(crate) type FrameworkResponseDeliveryAction =
    Box<dyn FnOnce(FrameworkResponseDeliveryOutcome) + Send + 'static>;

#[cfg(feature = "mcp")]
#[derive(Default)]
enum FrameworkResponseDeliveryState {
    #[default]
    Idle,
    /// The tool's canonical JSON envelope exists, but outer requested-format
    /// serialization has not completed yet.
    Prepared(FrameworkResponseDeliveryAction),
    /// Final requested-format serialization succeeded; the next outgoing
    /// response owns this completion action.
    Armed(FrameworkResponseDeliveryAction),
}

#[cfg(feature = "mcp")]
struct FrameworkResponseDeliveryRequest {
    id: Option<fastmcp::RequestId>,
    cancellation: fastmcp::McpRequestCancellation,
    #[cfg(any(unix, test))]
    cx: crate::cx::Cx,
}

#[cfg(feature = "mcp")]
#[derive(Default)]
struct FrameworkResponseDeliverySlot {
    action: FrameworkResponseDeliveryState,
    request: Option<FrameworkResponseDeliveryRequest>,
    require_request: bool,
    closed: bool,
}

/// Single-flight handoff between an MCP tool and its response writer.
///
/// FastMCP's handler result does not carry a post-write callback and its
/// `Middleware::on_response` hook runs before transport serialization.
/// Legacy tools remain serialized, but the independent reader can emit control
/// errors while a tool is running. Bind its action to the exact wire request
/// ID and cancellation domain; an unrelated response must not complete it.
#[cfg(feature = "mcp")]
#[derive(Default)]
pub(crate) struct FrameworkResponseDeliveryCoordinator {
    state: Mutex<FrameworkResponseDeliverySlot>,
}

#[cfg(feature = "mcp")]
impl FrameworkResponseDeliveryCoordinator {
    pub(crate) fn middleware(self: &Arc<Self>) -> FrameworkResponseDeliveryMiddleware {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .require_request = true;
        FrameworkResponseDeliveryMiddleware(Arc::clone(self))
    }

    /// Prepare an action after the tool's canonical JSON envelope exists.
    ///
    /// On collision the caller receives its action back and is responsible for
    /// invoking it with `Failed` so any durable leases are released.
    pub(crate) fn try_prepare(
        &self,
        action: FrameworkResponseDeliveryAction,
    ) -> Result<(), FrameworkResponseDeliveryAction> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed
            || state.require_request
                && state.request.as_ref().is_none_or(|request| {
                    request.id.is_none() || request.cancellation.is_cancel_requested()
                })
        {
            return Err(action);
        }
        match &state.action {
            FrameworkResponseDeliveryState::Idle => {
                state.action = FrameworkResponseDeliveryState::Prepared(action);
                Ok(())
            }
            FrameworkResponseDeliveryState::Prepared(_)
            | FrameworkResponseDeliveryState::Armed(_) => Err(action),
        }
    }

    /// Arm a prepared action only after final requested-format serialization.
    /// Returns `false` when this call had no claimed delivery to arm.
    #[must_use]
    pub(crate) fn activate_prepared(&self) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = std::mem::take(&mut state.action);
        match previous {
            FrameworkResponseDeliveryState::Prepared(action) => {
                state.action = FrameworkResponseDeliveryState::Armed(action);
                true
            }
            other => {
                state.action = other;
                false
            }
        }
    }

    /// Release a prepared action when final-format serialization cannot
    /// faithfully produce the tool payload.
    pub(crate) fn fail_prepared(&self) {
        let action = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let previous = std::mem::take(&mut state.action);
            match previous {
                FrameworkResponseDeliveryState::Prepared(action) => Some(action),
                other => {
                    state.action = other;
                    None
                }
            }
        };
        if let Some(action) = action {
            action(FrameworkResponseDeliveryOutcome::Failed);
        }
    }

    /// Fail whichever single-flight action is present. This is used only when
    /// an invariant violation makes response/action association unknowable.
    pub(crate) fn fail_all(&self) {
        self.complete_next(FrameworkResponseDeliveryOutcome::Failed);
    }

    #[cfg(unix)]
    fn fail_transport(&self) {
        let (previous, request) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.closed = true;
            (std::mem::take(&mut state.action), state.request.take())
        };
        if let Some(request) = request {
            let _ = request.cancellation.cancel();
            // A failed control write can close stdout while a tool is still
            // waiting. Wake its services before clearing the reader's sweep
            // authority, without canceling the connection's parent context.
            if request.id.is_some() {
                request.cx.cancel_with(
                    crate::outcome::CancelKind::Shutdown,
                    Some("MCP response transport closed"),
                );
            }
        }
        Self::complete_action(previous, FrameworkResponseDeliveryOutcome::Failed);
    }

    fn begin_request(&self, ctx: &FrameworkMcpContext, request: &fastmcp::JsonRpcRequest) {
        let previous = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.request = Some(FrameworkResponseDeliveryRequest {
                id: request.id.clone(),
                cancellation: ctx.request_cancellation(),
                #[cfg(any(unix, test))]
                cx: ctx.cx().clone(),
            });
            // The dispatch worker is serial. A preceding action still here
            // belongs to a suppressed or failed response, never to this call.
            std::mem::take(&mut state.action)
        };
        Self::complete_action(previous, FrameworkResponseDeliveryOutcome::Failed);
    }

    #[cfg(any(unix, test))]
    fn fail_cancelled(&self) {
        let (previous, request_cx) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(request) = state.request.as_ref() else {
                return;
            };
            if request.id.is_none() || !request.cancellation.is_cancel_requested() {
                return;
            }
            let request_cx = request.cx.clone();
            // Retain the canceled request so a late handler result cannot
            // prepare another claim after cancellation won.
            (std::mem::take(&mut state.action), request_cx)
        };
        // FrankenTerm's async tools pass this exact Cx into their services.
        // FastMCP's wire token alone does not wake those Cx checkpoints. The
        // exact-2024 adapter creates a child region per request, so this never
        // cancels the receive pump or the next request on the connection.
        request_cx.cancel_with(
            crate::outcome::CancelKind::User,
            Some("MCP request cancellation"),
        );
        Self::complete_action(previous, FrameworkResponseDeliveryOutcome::Failed);
    }

    fn fail_request(&self, request: &fastmcp::JsonRpcRequest) {
        let previous = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !state
                .request
                .as_ref()
                .is_some_and(|active| active.id == request.id)
            {
                return;
            }
            std::mem::take(&mut state.action)
        };
        Self::complete_action(previous, FrameworkResponseDeliveryOutcome::Failed);
    }

    #[cfg(any(unix, test))]
    fn complete_response(
        &self,
        response: &fastmcp::JsonRpcResponse,
        outcome: FrameworkResponseDeliveryOutcome,
    ) {
        let (previous, outcome) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(request) = state.request.as_ref() else {
                return;
            };
            if request.id.is_none() || request.id != response.id {
                return;
            }
            // FastMCP serializes its reader-control responses with its dispatch
            // commit fence. A duplicate-ID error while the tool is ACTIVE does
            // not own its claim. A matching error after terminal arbitration
            // does: the final liveness check can replace a successful payload
            // after middleware has returned, without running its error hooks.
            if response.error.is_some() && !request.cancellation.is_terminal() {
                return;
            }
            let outcome = if response.error.is_some() || request.cancellation.is_cancel_requested()
            {
                FrameworkResponseDeliveryOutcome::Failed
            } else {
                outcome
            };
            state.request = None;
            (std::mem::take(&mut state.action), outcome)
        };
        Self::complete_action(previous, outcome);
    }

    fn complete_next(&self, outcome: FrameworkResponseDeliveryOutcome) {
        let previous = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut state.action)
        };
        Self::complete_action(previous, outcome);
    }

    fn complete_action(
        action: FrameworkResponseDeliveryState,
        outcome: FrameworkResponseDeliveryOutcome,
    ) {
        match action {
            FrameworkResponseDeliveryState::Idle => {}
            // A payload that never reached final-format serialization cannot
            // acknowledge a durable delivery, even if some response was sent.
            FrameworkResponseDeliveryState::Prepared(action) => {
                action(FrameworkResponseDeliveryOutcome::Failed);
            }
            FrameworkResponseDeliveryState::Armed(action) => action(outcome),
        }
    }
}

#[cfg(feature = "mcp")]
pub(crate) struct FrameworkResponseDeliveryMiddleware(Arc<FrameworkResponseDeliveryCoordinator>);

#[cfg(feature = "mcp")]
impl fastmcp_server::Middleware for FrameworkResponseDeliveryMiddleware {
    fn on_request(
        &self,
        ctx: &FrameworkMcpContext,
        request: &fastmcp::JsonRpcRequest,
    ) -> FrameworkMcpResult<fastmcp_server::MiddlewareDecision> {
        self.0.begin_request(ctx, request);
        Ok(fastmcp_server::MiddlewareDecision::Continue)
    }

    fn on_error(
        &self,
        _ctx: &FrameworkMcpContext,
        request: &fastmcp::JsonRpcRequest,
        error: FrameworkMcpError,
    ) -> FrameworkMcpError {
        self.0.fail_request(request);
        error
    }
}

/// Transport adapter that acknowledges the next armed tool delivery only
/// after the concrete transport crosses its sender-side delivery boundary.
#[cfg(feature = "mcp")]
struct FrameworkDeliveryAwareTransport<T> {
    inner: T,
    coordinator: Arc<FrameworkResponseDeliveryCoordinator>,
}

/// Select the protocol this server already advertised before FastMCP's
/// dual-era dispatcher. The initialize version is an offer: MCP 2024 permits
/// the server to reply with another supported version, which the peer can
/// accept or disconnect from. Malformed offers remain malformed.
#[cfg(feature = "mcp")]
fn preserve_legacy_request_negotiation(message: &mut FrameworkJsonRpcMessage) {
    let FrameworkJsonRpcMessage::Request(request) = message else {
        return;
    };
    if request.method == "initialized" {
        // The previous server explicitly accepted this legacy alias.
        "notifications/initialized".clone_into(&mut request.method);
    }
    let Some(params) = request
        .params
        .as_mut()
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    if request.method == "initialize"
        && params
            .get("protocolVersion")
            .is_some_and(serde_json::Value::is_string)
    {
        params.insert(
            "protocolVersion".to_owned(),
            serde_json::Value::String("2024-11-05".to_owned()),
        );
    }
    // These six final-era fields were ignored extensions in the pinned
    // 2024-only server. Do not let newly recognized reserved names change
    // the request era or reject an otherwise accepted legacy request. Retain
    // other metadata, arguments, top-level capabilities/client information,
    // and the request ID.
    if let Some(metadata) = params
        .get_mut("_meta")
        .and_then(serde_json::Value::as_object_mut)
    {
        for key in [
            "io.modelcontextprotocol/protocolVersion",
            "io.modelcontextprotocol/clientCapabilities",
            "io.modelcontextprotocol/clientInfo",
            "io.modelcontextprotocol/logLevel",
            "io.modelcontextprotocol/serverInfo",
            "io.modelcontextprotocol/subscriptionId",
        ] {
            metadata.remove(key);
        }
    }
}

#[cfg(feature = "mcp")]
impl<T> FrameworkDeliveryAwareTransport<T> {
    fn new(inner: T, coordinator: Arc<FrameworkResponseDeliveryCoordinator>) -> Self {
        Self { inner, coordinator }
    }
}

#[cfg(feature = "mcp")]
enum FrameworkIngressMessage {
    Dispatch(FrameworkJsonRpcMessage),
    Ignore,
    Reject(FrameworkJsonRpcMessage),
}

#[cfg(feature = "mcp")]
fn prepare_framework_ingress(mut message: FrameworkJsonRpcMessage) -> FrameworkIngressMessage {
    if matches!(
        &message,
        FrameworkJsonRpcMessage::Request(request)
            if request.id.is_none() && request.method == "tools/call"
    ) {
        tracing::warn!(
            method = "tools/call",
            "Ignoring id-less MCP tool invocation without a response boundary"
        );
        return FrameworkIngressMessage::Ignore;
    }
    if let FrameworkJsonRpcMessage::Request(request) = &message
        && request.method == "initialize"
        && request.validate().is_ok()
        && request
            .params
            .as_ref()
            .and_then(|params| params.get("protocolVersion"))
            .is_none_or(|version| !version.is_string())
    {
        // Preserve the legacy invalid-params response and keep reading. An
        // invalid notification still has no response boundary.
        return if request.id.is_some() {
            FrameworkIngressMessage::Reject(FrameworkJsonRpcMessage::Response(
                fastmcp::JsonRpcResponse::error(
                    request.id.clone(),
                    fastmcp::JsonRpcError {
                        code: (-32602).into(),
                        message: "initialize requires a string protocolVersion".to_owned(),
                        data: None,
                    },
                ),
            ))
        } else {
            FrameworkIngressMessage::Ignore
        };
    }
    preserve_legacy_request_negotiation(&mut message);
    FrameworkIngressMessage::Dispatch(message)
}

/// Transport contract required by claim-capable MCP server entrypoints.
///
/// A successful return from [`Self::send_with_delivery_ack`] must mean that
/// the sender no longer owns buffered message bytes: they were either flushed
/// to the concrete transport or atomically accepted by an in-memory receiving
/// endpoint. The base FastMCP [`FrameworkTransport`] trait does not make this
/// guarantee, so accepting arbitrary implementations would allow durable event
/// claims to finalize while a response was still sitting in a sender-side
/// buffer.
///
/// Custom transports must implement this trait explicitly and provide the
/// stronger acknowledgment boundary. Merely implementing
/// [`FrameworkTransport`] is intentionally insufficient.
#[cfg(feature = "mcp")]
pub trait FrameworkDeliveryAcknowledgingTransport: FrameworkTransport {
    /// Send one message and return only after its delivery boundary is durable
    /// from the sender's perspective.
    ///
    /// # Errors
    ///
    /// Returns a transport error when the complete message cannot cross the
    /// implementation's documented sender-side ownership boundary.
    fn send_with_delivery_ack(
        &mut self,
        cx: &crate::cx::Cx,
        message: &FrameworkJsonRpcMessage,
    ) -> Result<(), FrameworkTransportError>;
}

#[cfg(feature = "mcp")]
impl<R, W> FrameworkDeliveryAcknowledgingTransport for fastmcp::StdioTransport<R, W>
where
    R: std::io::Read,
    W: std::io::Write,
{
    fn send_with_delivery_ack(
        &mut self,
        cx: &crate::cx::Cx,
        message: &FrameworkJsonRpcMessage,
    ) -> Result<(), FrameworkTransportError> {
        // FastMCP's StdioTransport::send writes the complete NDJSON record and
        // explicitly flushes its writer before returning Ok.
        FrameworkTransport::send(self, cx, message)
    }
}

/// Native Unix stdio with cancellation-aware ingress and bounded frame commits.
///
/// FastMCP's generic `Read`/`Write` transport cannot interrupt a silent stdin or
/// a peer that stops reading stdout. Its descriptor-aware methods retain the
/// same codec and partial-frame ownership while polling input readiness and
/// bounding an admitted output commit. The writer must be exclusively owned
/// and unbuffered: all protocol output, including notifications, goes through
/// this adapter, never through a second stdout writer.
#[cfg(all(feature = "mcp", unix))]
struct FrameworkUnixStdioTransport<R, W> {
    inner: fastmcp::StdioTransport<R, W>,
    write_timeout: std::time::Duration,
}

#[cfg(all(feature = "mcp", unix))]
impl<R: std::io::Read, W: std::io::Write> FrameworkUnixStdioTransport<R, W> {
    fn new(inner: fastmcp::StdioTransport<R, W>) -> Self {
        Self {
            inner,
            write_timeout: std::time::Duration::from_secs(5),
        }
    }
}

#[cfg(all(feature = "mcp", unix))]
impl<R, W> FrameworkTransport for FrameworkUnixStdioTransport<R, W>
where
    R: std::io::Read + std::os::fd::AsFd,
    W: std::io::Write + std::os::fd::AsFd,
{
    fn send(
        &mut self,
        cx: &crate::cx::Cx,
        message: &FrameworkJsonRpcMessage,
    ) -> Result<(), FrameworkTransportError> {
        // Admission checks the caller's context. Once any bytes are committed,
        // finish this one frame within a finite bound; abandoning a prefix
        // would make later frames ambiguous. FastMCP latches the transport
        // closed on a partial write, deadline, or descriptor-restoration error.
        self.inner
            .send_until(cx, message, std::time::Instant::now() + self.write_timeout)
    }

    fn recv(
        &mut self,
        cx: &crate::cx::Cx,
    ) -> Result<FrameworkJsonRpcMessage, FrameworkTransportError> {
        // Idle connections have no artificial expiry. The exact caller's
        // cancellation, deadline and quota remain observable while the peer
        // is silent or has supplied only a prefix of its next NDJSON frame.
        self.inner.recv_until(cx, None)
    }

    fn close(&mut self, cx: &crate::cx::Cx) -> Result<(), FrameworkTransportError> {
        FrameworkTransport::close(&mut self.inner, cx)
    }
}

#[cfg(all(feature = "mcp", unix))]
impl<R, W> FrameworkDeliveryAcknowledgingTransport for FrameworkUnixStdioTransport<R, W>
where
    R: std::io::Read + std::os::fd::AsFd,
    W: std::io::Write + std::os::fd::AsFd,
{
    fn send_with_delivery_ack(
        &mut self,
        cx: &crate::cx::Cx,
        message: &FrameworkJsonRpcMessage,
    ) -> Result<(), FrameworkTransportError> {
        // send_until writes every encoded byte directly to the owned native
        // descriptor. Ok retains no sender-side buffer; a partial frame never
        // acknowledges the durable event claims attached to this response.
        FrameworkTransport::send(self, cx, message)
    }
}

#[cfg(feature = "mcp")]
impl FrameworkDeliveryAcknowledgingTransport for fastmcp::memory::MemoryTransport {
    fn send_with_delivery_ack(
        &mut self,
        cx: &crate::cx::Cx,
        message: &FrameworkJsonRpcMessage,
    ) -> Result<(), FrameworkTransportError> {
        // Channel send atomically transfers ownership to the peer's queue; the
        // sender retains no private buffer after Ok.
        FrameworkTransport::send(self, cx, message)
    }
}

#[cfg(feature = "mcp")]
impl<T: FrameworkDeliveryAcknowledgingTransport> FrameworkTransport
    for FrameworkDeliveryAwareTransport<T>
{
    fn send(
        &mut self,
        cx: &crate::cx::Cx,
        message: &FrameworkJsonRpcMessage,
    ) -> Result<(), FrameworkTransportError> {
        let response_is_error = matches!(
            message,
            FrameworkJsonRpcMessage::Response(response) if response.error.is_some()
        );
        let is_response = matches!(message, FrameworkJsonRpcMessage::Response(_));
        let result = self.inner.send_with_delivery_ack(cx, message);

        // Notifications and server-initiated requests are represented as
        // JsonRpcMessage::Request and must not consume the staged action. In the
        // sequential server loop, the next Response is the response produced by
        // the tool that staged it.
        if is_response {
            let outcome = if result.is_ok() && !response_is_error {
                FrameworkResponseDeliveryOutcome::DeliveryAcknowledged
            } else {
                FrameworkResponseDeliveryOutcome::Failed
            };
            self.coordinator.complete_next(outcome);
        }

        result
    }

    fn recv(
        &mut self,
        cx: &crate::cx::Cx,
    ) -> Result<FrameworkJsonRpcMessage, FrameworkTransportError> {
        loop {
            // FastMCP dispatches JSON-RPC notifications but correctly emits no
            // response for them. Fail any unresolved action before accepting
            // the next inbound message so a later unrelated response can never
            // consume an undelivered action.
            self.coordinator
                .complete_next(FrameworkResponseDeliveryOutcome::Failed);
            match prepare_framework_ingress(self.inner.recv(cx)?) {
                FrameworkIngressMessage::Dispatch(message) => return Ok(message),
                FrameworkIngressMessage::Ignore => {}
                FrameworkIngressMessage::Reject(response) => {
                    self.inner.send_with_delivery_ack(cx, &response)?;
                }
            }
        }
    }

    fn close(&mut self, cx: &crate::cx::Cx) -> Result<(), FrameworkTransportError> {
        // A graceful close with an unsent response is a known delivery failure.
        // A hard process death cannot run this path; the durable lease expiry is
        // the recovery authority in that case.
        self.coordinator
            .complete_next(FrameworkResponseDeliveryOutcome::Failed);
        self.inner.close(cx)
    }
}

#[cfg(feature = "mcp")]
impl<T> Drop for FrameworkDeliveryAwareTransport<T> {
    fn drop(&mut self) {
        // FastMCP's returning loop exits directly when `recv` observes a closed
        // transport and does not call `Transport::close`. Releasing from Drop
        // covers that orderly unwind/drop path. An abrupt process death still
        // relies on the durable lease expiry.
        self.coordinator
            .complete_next(FrameworkResponseDeliveryOutcome::Failed);
    }
}

#[cfg(all(feature = "mcp", unix))]
struct FrameworkSplitWriter<S, F> {
    inner: S,
    write: F,
    coordinator: Arc<FrameworkResponseDeliveryCoordinator>,
}

#[cfg(all(feature = "mcp", unix))]
impl<S, F> Drop for FrameworkSplitWriter<S, F> {
    fn drop(&mut self) {
        // The receive and send owners have both settled before this shared
        // writer disappears. This also covers EOF and unwinding paths.
        self.coordinator.fail_transport();
    }
}

#[cfg(all(feature = "mcp", unix))]
struct FrameworkSplitSendHalf<S, F>(Arc<Mutex<FrameworkSplitWriter<S, F>>>);

#[cfg(all(feature = "mcp", unix))]
impl<S, F> Clone for FrameworkSplitSendHalf<S, F> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

#[cfg(all(feature = "mcp", unix))]
impl<S, F> FrameworkSplitSendHalf<S, F>
where
    S: fastmcp::TransportSendHalf,
    F: FnMut(
            &mut S,
            &crate::cx::Cx,
            &FrameworkJsonRpcMessage,
        ) -> Result<(), FrameworkTransportError>
        + Send,
{
    fn send_message(
        &mut self,
        cx: &crate::cx::Cx,
        message: &FrameworkJsonRpcMessage,
        framework_commit_fence: bool,
    ) -> Result<(), FrameworkTransportError> {
        let mut writer = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let FrameworkSplitWriter {
            inner,
            write,
            coordinator,
        } = &mut *writer;
        let result = write(inner, cx, message);
        if result.is_err() {
            coordinator.fail_transport();
            // An encoding/preflight failure need not close the native half.
            // Latch it here too so the independent reader observes terminal
            // state instead of waiting forever after the dispatch worker exits.
            let _ = inner.close(cx);
        } else if framework_commit_fence
            && let FrameworkJsonRpcMessage::Response(response) = message
        {
            coordinator.complete_response(
                response,
                FrameworkResponseDeliveryOutcome::DeliveryAcknowledged,
            );
        }
        result
    }
}

#[cfg(all(feature = "mcp", unix))]
impl<S, F> fastmcp::TransportSendHalf for FrameworkSplitSendHalf<S, F>
where
    S: fastmcp::TransportSendHalf,
    F: FnMut(
            &mut S,
            &crate::cx::Cx,
            &FrameworkJsonRpcMessage,
        ) -> Result<(), FrameworkTransportError>
        + Send,
{
    fn send(
        &mut self,
        cx: &crate::cx::Cx,
        message: &FrameworkJsonRpcMessage,
    ) -> Result<(), FrameworkTransportError> {
        self.send_message(cx, message, true)
    }

    fn close(&mut self, cx: &crate::cx::Cx) -> Result<(), FrameworkTransportError> {
        let mut writer = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        writer.coordinator.fail_transport();
        writer.inner.close(cx)
    }
}

#[cfg(all(feature = "mcp", unix))]
struct FrameworkSplitRecvHalf<R, F, S, W> {
    inner: R,
    receive: F,
    writer: FrameworkSplitSendHalf<S, W>,
    coordinator: Arc<FrameworkResponseDeliveryCoordinator>,
}

#[cfg(all(feature = "mcp", unix))]
impl<R, F, S, W> fastmcp::TransportRecvHalf for FrameworkSplitRecvHalf<R, F, S, W>
where
    R: fastmcp::TransportRecvHalf,
    F: FnMut(&mut R, &crate::cx::Cx) -> Result<FrameworkJsonRpcMessage, FrameworkTransportError>,
    S: fastmcp::TransportSendHalf,
    W: FnMut(
            &mut S,
            &crate::cx::Cx,
            &FrameworkJsonRpcMessage,
        ) -> Result<(), FrameworkTransportError>
        + Send,
{
    fn recv(
        &mut self,
        cx: &crate::cx::Cx,
    ) -> Result<FrameworkJsonRpcMessage, FrameworkTransportError> {
        loop {
            // The pump processes cancellation before asking for another frame.
            // Sweep only canceled work: a live tool can be preparing its result
            // while this independent reader waits for input.
            self.coordinator.fail_cancelled();
            match prepare_framework_ingress((self.receive)(&mut self.inner, cx)?) {
                FrameworkIngressMessage::Dispatch(message) => return Ok(message),
                FrameworkIngressMessage::Ignore => {}
                FrameworkIngressMessage::Reject(response) => {
                    // This compatibility reply bypasses the framework's
                    // dispatch commit fence and can share a live request ID.
                    // It owns no staged tool delivery, even if that tool has
                    // already selected its final response.
                    self.writer.send_message(cx, &response, false)?;
                }
            }
        }
    }

    fn close(&mut self, cx: &crate::cx::Cx) -> Result<(), FrameworkTransportError> {
        self.inner.close(cx)
    }
}

/// FrankenTerm's FastMCP server plus its response-delivery coordinator.
///
/// Only read-only catalog inspection is forwarded. In particular, this type
/// deliberately does not expose FastMCP's `dispatch_request`: direct dispatch
/// has no concrete write/flush boundary and therefore cannot safely complete a
/// `wa.await_event --claim` delivery. Consuming transport entrypoints always
/// install the acknowledgment-aware adapter.
#[cfg(feature = "mcp")]
pub struct FrameworkDeliveryServer {
    inner: FrameworkServer,
    coordinator: Arc<FrameworkResponseDeliveryCoordinator>,
}

#[cfg(feature = "mcp")]
impl FrameworkDeliveryServer {
    pub(crate) fn new(
        inner: FrameworkServer,
        coordinator: Arc<FrameworkResponseDeliveryCoordinator>,
    ) -> Self {
        Self { inner, coordinator }
    }

    /// Returns the immutable server identity advertised during initialization.
    #[must_use]
    pub fn info(&self) -> &FrameworkServerInfo {
        self.inner.info()
    }

    /// Returns the immutable server capabilities advertised during initialization.
    #[must_use]
    pub fn capabilities(&self) -> &FrameworkServerCapabilities {
        self.inner.capabilities()
    }

    /// Lists registered tool definitions without exposing handler dispatch.
    #[must_use]
    pub fn tools(&self) -> Vec<FrameworkTool> {
        self.inner.tools()
    }

    /// Lists registered static resources without exposing resource dispatch.
    #[must_use]
    pub fn resources(&self) -> Vec<FrameworkResource> {
        self.inner.resources()
    }

    /// Lists registered resource templates without exposing resource dispatch.
    #[must_use]
    pub fn resource_templates(&self) -> Vec<FrameworkResourceTemplate> {
        self.inner.resource_templates()
    }

    /// Lists registered prompt definitions without exposing prompt dispatch.
    #[must_use]
    pub fn prompts(&self) -> Vec<FrameworkPrompt> {
        self.inner.prompts()
    }

    /// Run forever on an acknowledgment-capable transport with an explicit context.
    pub fn run_transport_with_cx<T>(self, cx: &crate::cx::Cx, transport: T) -> !
    where
        T: FrameworkDeliveryAcknowledgingTransport + Send + 'static,
    {
        self.inner.run_transport_with_cx(
            cx,
            FrameworkDeliveryAwareTransport::new(transport, self.coordinator),
        )
    }

    /// Run with an explicit context until the transport closes, then return.
    pub fn run_transport_returning_with_cx<T>(
        self,
        cx: &crate::cx::Cx,
        transport: T,
    ) -> FrameworkMcpResult<()>
    where
        T: FrameworkDeliveryAcknowledgingTransport + Send + 'static,
    {
        self.inner.run_transport_returning_with_cx(
            cx,
            FrameworkDeliveryAwareTransport::new(transport, self.coordinator),
        )
    }

    /// The supplied writer must commit the complete frame before returning.
    /// Kept private so arbitrary buffered send halves cannot acknowledge claims.
    #[cfg(unix)]
    fn run_split_transport_with_io<R, S, F, W>(
        self,
        pump_cx: &crate::cx::Cx,
        dispatch_cx: &crate::cx::Cx,
        receiver: R,
        sender: S,
        receive: F,
        write: W,
    ) -> FrameworkMcpResult<()>
    where
        R: fastmcp::TransportRecvHalf + Send + 'static,
        S: fastmcp::TransportSendHalf + 'static,
        F: FnMut(
                &mut R,
                &crate::cx::Cx,
            ) -> Result<FrameworkJsonRpcMessage, FrameworkTransportError>
            + Send
            + 'static,
        W: FnMut(
                &mut S,
                &crate::cx::Cx,
                &FrameworkJsonRpcMessage,
            ) -> Result<(), FrameworkTransportError>
            + Send
            + 'static,
    {
        let writer = FrameworkSplitSendHalf(Arc::new(Mutex::new(FrameworkSplitWriter {
            inner: sender,
            write,
            coordinator: Arc::clone(&self.coordinator),
        })));
        let receiver = FrameworkSplitRecvHalf {
            inner: receiver,
            receive,
            writer: writer.clone(),
            coordinator: self.coordinator,
        };
        // The exact-2024 pump owns a serial dispatch worker and a bounded
        // admission queue. Its reader handles notifications/cancelled while
        // that worker is inside a long poll, and shutdown joins both owners.
        self.inner.run_split_transport_returning_with_dispatch_cx(
            pump_cx,
            dispatch_cx,
            receiver,
            writer,
        )
    }

    #[cfg(unix)]
    fn run_native_stdio_transport<R, W>(
        self,
        cx: &crate::cx::Cx,
        transport: fastmcp::StdioTransport<R, W>,
    ) -> FrameworkMcpResult<()>
    where
        R: std::io::Read + std::os::fd::AsFd + Send + 'static,
        W: std::io::Write + std::os::fd::AsFd + Send + 'static,
    {
        let request_bound = self
            .coordinator
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .require_request;
        if !request_bound {
            // A caller without the middleware still has single-flight claim
            // actions. Preserve their original bounded transport contract;
            // the split writer needs exact request ownership to acknowledge
            // those actions safely while reader-control responses interleave.
            return self
                .run_transport_returning_with_cx(cx, FrameworkUnixStdioTransport::new(transport));
        }
        let (receiver, sender) = transport.into_split();
        let coordinator = Arc::clone(&self.coordinator);
        self.run_split_transport_with_io(
            cx,
            cx,
            receiver,
            sender,
            move |receiver, cx| loop {
                coordinator.fail_cancelled();
                // A polling slice retains an incomplete NDJSON frame. It is
                // not an idle connection deadline and cannot discard a prefix.
                if let Some(message) = receiver.recv_slice_or_closed(
                    cx,
                    std::time::Instant::now() + std::time::Duration::from_millis(50),
                    None,
                )? {
                    return Ok(message);
                }
            },
            |sender, cx, message| {
                sender.send_until(
                    cx,
                    message,
                    std::time::Instant::now() + std::time::Duration::from_secs(5),
                )
            },
        )
    }
}

#[cfg(feature = "mcp")]
#[allow(unused_imports)]
pub(crate) fn framework_server_builder(name: &str, version: &str) -> FrameworkServerBuilder {
    FrameworkServer::new(name, version)
        .protocol_policy(fastmcp::protocol_policy::ProtocolPolicy::LegacyOnly)
        .expect("the FastMCP legacy-2024-11-05 feature is enabled")
        .legacy_application_tool_content(true)
}

#[cfg(feature = "mcp")]
#[allow(unused_imports)]
pub(crate) async fn run_framework_stdio_server(
    cx: &crate::cx::Cx,
    server: FrameworkDeliveryServer,
) -> FrameworkMcpResult<()> {
    cx.checkpoint()
        .map_err(|_| FrameworkMcpError::request_cancelled())?;
    let transport_cx = cx.clone();
    // Await transport settlement even after cancellation: response delivery
    // and shutdown must finish before the process runtime can be torn down.
    crate::runtime_async::spawn_blocking(move || {
        let transport = FrameworkStdioTransport::stdio();
        #[cfg(unix)]
        {
            server.run_native_stdio_transport(&transport_cx, transport)
        }
        #[cfg(not(unix))]
        {
            server.run_transport_returning_with_cx(&transport_cx, transport)
        }
    })
    .await
    .map_err(|_| FrameworkMcpError::internal_error("MCP transport worker failed"))?
}

#[cfg(feature = "mcp-client")]
#[derive(Debug)]
pub(crate) struct DiscoveredFrameworkServers {
    pub(crate) search_paths: Vec<String>,
    pub(crate) servers: Vec<ExternalServerConfig>,
}

#[cfg(feature = "mcp-client")]
pub(crate) struct OutboundFrameworkClient {
    inner: FrameworkClient,
    /// Configured FastMCP response-timeout value, cached for forensic
    /// visibility. [ft-bd3vr]
    ///
    /// This records the application's millisecond value before it becomes a
    /// framework response-timeout policy, so:
    ///
    ///   1. Operators inspecting an `OutboundFrameworkClient` instance
    ///      can see the timeout the wrapper is enforcing without
    ///      cross-referencing the originating `McpClientConfig`.
    ///   2. Future upstream support for caller-specific deadline propagation
    ///      (tracked under ft-bd3vr) has a stable wrapper-side field to bind
    ///      against.
    ///   3. Diagnostics do not mistake configuration for a proven wall-clock
    ///      bound across every supported platform and synchronous transport.
    configured_response_timeout_ms: u64,
    connection_cx: crate::cx::Cx,
    /// Whether this wrapper has asked FastMCP to close the connection, so
    /// that its `Drop` does not close it a second time.
    closed: bool,
}

/// Closes a connection its owner dropped without [`OutboundFrameworkClient::shutdown`]
/// the way MCP stdio shutdown asks: the server's stdin first, then FastMCP's
/// bounded wait for it to exit on its own, and a signal only after that.
/// FastMCP's own `Drop` for its client closes stdin and signals a server that
/// is still running at once, so a server with work left to do on EOF is killed
/// before it can do it. `ft mcp serve` drops its proxy's upstream clients this
/// way when its own stdin closes; their upstream servers were killed instead
/// of seeing EOF.
#[cfg(feature = "mcp-client")]
impl Drop for OutboundFrameworkClient {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        if let Err(err) = self.close_connection() {
            tracing::warn!(
                target: "ft::mcp_framework",
                event = "mcp_framework_client_drop_close_failed",
                error = %err,
                "Closing a dropped outbound MCP client did not verify subprocess cleanup"
            );
        }
    }
}

#[cfg(feature = "mcp-client")]
pub(crate) enum OutboundFrameworkError {
    Transport(FrameworkMcpError),
    Mapping(McpClientError),
}

// Retain the application's previous tool-result vocabulary. FastMCP's exact
// 2024 convenience decoder excludes audio and resources without a payload,
// both of which the previously pinned client accepted. These private shapes
// keep its serde field/optional/unknown-member behavior without changing the
// public DTO or the framework's connection/JSON-RPC admission machinery.
#[cfg(feature = "mcp-client")]
#[derive(serde::Deserialize)]
struct LegacyClientToolResult {
    content: Vec<serde_json::Value>,
    #[serde(rename = "isError", default)]
    is_error: bool,
}

#[cfg(feature = "mcp-client")]
#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum LegacyClientContent {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    Audio {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    Resource {
        resource: LegacyClientResourceContent,
    },
}

#[cfg(feature = "mcp-client")]
#[derive(serde::Deserialize)]
struct LegacyClientResourceContent {
    uri: String,
    #[serde(rename = "mimeType")]
    mime_type: Option<String>,
    text: Option<String>,
    blob: Option<String>,
}

#[cfg(feature = "mcp-client")]
fn map_legacy_client_content(content: LegacyClientContent) -> FrameworkContent {
    match content {
        LegacyClientContent::Text { text } => FrameworkContent::Text { text },
        LegacyClientContent::Image { data, mime_type } => {
            FrameworkContent::Image { data, mime_type }
        }
        LegacyClientContent::Audio { data, mime_type } => {
            FrameworkContent::Audio { data, mime_type }
        }
        LegacyClientContent::Resource { resource } => FrameworkContent::Resource {
            resource: fastmcp::ResourceContent {
                uri: resource.uri,
                mime_type: resource.mime_type,
                text: resource.text,
                blob: resource.blob,
            },
        },
    }
}

#[cfg(feature = "mcp-client")]
fn map_legacy_tool_result(
    result: serde_json::Value,
) -> Result<Vec<McpClientContentItem>, OutboundFrameworkError> {
    let invalid_result = || {
        OutboundFrameworkError::Transport(FrameworkMcpError::internal_error(
            "Invalid remote tool result payload",
        ))
    };
    let result: LegacyClientToolResult =
        serde_json::from_value(result).map_err(|_| invalid_result())?;
    // Validate supported payload fields without projecting away annotations
    // and extensions from the direct client's neutral DTO.
    for content in &result.content {
        let _: LegacyClientContent =
            serde::Deserialize::deserialize(content).map_err(|_| invalid_result())?;
    }
    if result.is_error {
        let message = result
            .content
            .first()
            .and_then(|content| {
                if content.get("type")?.as_str()? == "text" {
                    content.get("text")?.as_str().map(str::to_owned)
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "Tool execution failed".to_owned());
        return Err(OutboundFrameworkError::Transport(
            FrameworkMcpError::tool_error(message),
        ));
    }
    Ok(result
        .content
        .into_iter()
        .map(McpClientContentItem)
        .collect())
}

#[cfg(feature = "mcp-client")]
fn map_legacy_tool_response(
    response: fastmcp::JsonRpcResponse,
) -> Result<Vec<McpClientContentItem>, OutboundFrameworkError> {
    map_legacy_tool_result(map_legacy_response_result(response)?)
}

#[cfg(feature = "mcp-client")]
fn map_legacy_response_result(
    response: fastmcp::JsonRpcResponse,
) -> Result<serde_json::Value, OutboundFrameworkError> {
    if let Some(error) = response.error {
        // FastMCP's raw multiplexed response preserves the error envelope.
        // Its private convenience converter maps canonical i32 codes directly
        // and retains wider/noncanonical integers as diagnostic data. Apply
        // that same boundary here without losing peer data or classification.
        let peer_code = error.code;
        let local_code = peer_code.as_i32();
        let code = local_code
            .map(FrameworkMcpErrorCode::from)
            .unwrap_or(FrameworkMcpErrorCode::InternalError);
        let data = if local_code.is_none_or(|local| peer_code.as_str() != local.to_string()) {
            Some(serde_json::json!({
                "jsonrpcErrorCode": peer_code.to_number(),
                "jsonrpcErrorData": error.data,
            }))
        } else {
            error.data
        };
        return Err(OutboundFrameworkError::Transport(FrameworkMcpError {
            code,
            message: error.message,
            data,
        }));
    }
    response.result.ok_or_else(|| {
        OutboundFrameworkError::Transport(FrameworkMcpError::internal_error(
            "No result in response",
        ))
    })
}

/// Measure retained catalog bytes without allocating another copy of a page.
#[cfg(feature = "mcp-client")]
struct CatalogByteBudget(usize);

#[cfg(feature = "mcp-client")]
impl std::io::Write for CatalogByteBudget {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.checked_sub(bytes.len()).ok_or_else(|| {
            std::io::Error::other("Automatic pagination serialized-byte limit exceeded")
        })?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(feature = "mcp-client")]
impl OutboundFrameworkClient {
    pub(crate) async fn connect_stdio(
        cx: &crate::cx::Cx,
        server: &ExternalServerConfig,
        settings: &McpClientConfig,
    ) -> Result<Self, FrameworkMcpError> {
        let mut builder = FrameworkClientBuilder::new()
            .protocol_plan(FrameworkClientProtocolPlan::stdio(
                FrameworkProtocolPolicy::LegacyOnly,
            ))
            .client_info("frankenterm-mcp-client", env!("CARGO_PKG_VERSION"))
            .request_timeout_policy(fastmcp::RequestTimeoutPolicy::from_application_timeout_ms(
                settings.timeout_ms,
            )?)
            .application_retry_config(settings.max_retries, settings.retry_delay_ms);

        if let Some(cwd) = server.cwd.as_ref() {
            builder = builder.working_dir(cwd);
        }
        if !server.env.is_empty() {
            builder = builder.envs(server.env.clone());
        }

        let args_ref: Vec<&str> = server.args.iter().map(String::as_str).collect();
        let client = builder
            .connect_stdio_with_cx(cx, &server.command, &args_ref)
            .await?;
        Ok(Self {
            inner: client,
            configured_response_timeout_ms: settings.timeout_ms,
            connection_cx: cx.clone(),
            closed: false,
        })
    }

    /// Response-timeout value configured on the wrapped `FrameworkClient`.
    /// [ft-bd3vr]
    ///
    /// **CONTRACT**: this is diagnostic configuration, not a proven wall-clock
    /// upper bound. FastMCP's synchronous pipe-read deadline support differs
    /// by platform. This wrapper retains its synchronous list/call APIs and
    /// connection context; it does not yet pass each caller's budget through
    /// FastMCP's separate Cx-aware request methods.
    ///
    /// Forensic / diagnostic tooling can read this to verify which
    /// timeout an operator-configured config actually settled on
    /// after defaults / merges.
    #[must_use]
    pub(crate) fn configured_response_timeout_ms(&self) -> u64 {
        self.configured_response_timeout_ms
    }

    /// List tools from the connected server.
    ///
    /// FastMCP receives [`Self::configured_response_timeout_ms`] as its
    /// request-timeout setting. Per-call deadline propagation from a caller's
    /// `Cx` budget is not enforced at this layer (ft-bd3vr). The proxy layer at
    /// `mcp_proxy::RemoteProxyToolHandler::call` performs a Cx
    /// pre-flight checkpoint (br-ft-xhj38) so PRE-EXPIRED callers
    /// short-circuit before reaching this point. Wiring later cancellation
    /// requires a separate change to the application's synchronous boundary.
    pub(crate) fn list_tool_definitions(
        &mut self,
    ) -> std::result::Result<Vec<McpClientToolDefinition>, OutboundFrameworkError> {
        use sha2::{Digest, Sha256};

        // Use the same prefix-retaining ingress as tools/call. FastMCP 180a's
        // sequential list adapter applies a strict read deadline to each 10ms
        // scheduling slice, closing a healthy pipe when a frame is fragmented.
        // Retain its exact legacy page type and automatic pagination bounds.
        let invalid =
            |message| OutboundFrameworkError::Transport(FrameworkMcpError::internal_error(message));
        let mut tools = Vec::new();
        let mut cursor = None;
        let mut seen_cursors = std::collections::HashSet::new();
        let mut bytes = CatalogByteBudget(64 * 1_024 * 1_024);
        for _ in 0..1_024 {
            let mut execution = self
                .inner
                .start_yielding_stdio_request(
                    "tools/list",
                    Some(cursor.as_ref().map_or_else(
                        || serde_json::json!({}),
                        |cursor| serde_json::json!({"cursor": cursor}),
                    )),
                )
                .map_err(OutboundFrameworkError::Transport)?;
            let response = self
                .inner
                .wait_multiplexed_request(&self.connection_cx, &mut execution)
                .map_err(OutboundFrameworkError::Transport)?;
            let result = map_legacy_response_result(response)?;
            let result_source = serde_json::to_string(&result)
                .map_err(|_| invalid("Invalid remote tools/list result payload"))?;
            let request = fastmcp::CoreRequest::Legacy(fastmcp::LegacyCoreRequest::ToolsList(
                fastmcp::ListToolsParams::default(),
            ));
            let page = match request.decode_result(&result_source) {
                Ok(fastmcp::CoreResult::Legacy(fastmcp::LegacyCoreResult::ToolsList(page))) => page,
                _ => {
                    // A result contradicting its negotiated core method is
                    // terminal, just as in the framework's typed adapter.
                    self.close_connection()
                        .map_err(OutboundFrameworkError::Transport)?;
                    return Err(invalid("Invalid remote tools/list result payload"));
                }
            };
            if page.tools.len() > 100_000 - tools.len() {
                return Err(invalid("Automatic pagination item limit exceeded"));
            }
            serde_json::to_writer(&mut bytes, &page.tools)
                .map_err(|_| invalid("Automatic pagination serialized-byte limit exceeded"))?;
            for tool in page.tools {
                tools.push(
                    McpClientToolDefinition::from_framework(tool)
                        .map_err(OutboundFrameworkError::Mapping)?,
                );
            }
            let Some(next_cursor) = page.next_cursor else {
                return Ok(tools);
            };
            if next_cursor.len() > 4 * 1_024 {
                return Err(invalid("Automatic pagination cursor byte limit exceeded"));
            }
            // Retain only fixed-size digests of opaque peer cursors. Never
            // include their potentially sensitive contents in diagnostics.
            if !seen_cursors.insert(Sha256::digest(next_cursor.as_bytes())) {
                return Err(invalid("Automatic pagination cursor repeated"));
            }
            cursor = Some(next_cursor);
        }
        Err(invalid("Automatic pagination page limit exceeded"))
    }

    /// Call a remote tool.
    ///
    /// Uses the connection's owner context and configured response timers.
    /// See [`Self::configured_response_timeout_ms`] for platform limitations.
    pub(crate) fn call_tool_content(
        &mut self,
        name: &str,
        arguments: serde_json::Value,
    ) -> std::result::Result<Vec<McpClientContentItem>, OutboundFrameworkError> {
        // Keep the negotiated client as the sole ingress/correlation owner.
        // Only the application content decoder differs from the framework's
        // exact-2024 convenience method; initialization, timeout, cancellation,
        // JSON-RPC validation, and transport cleanup remain connection-owned.
        let mut execution = self
            .inner
            .start_yielding_stdio_request(
                "tools/call",
                Some(serde_json::json!({"name": name, "arguments": arguments})),
            )
            .map_err(OutboundFrameworkError::Transport)?;
        let response = self
            .inner
            .wait_multiplexed_request(&self.connection_cx, &mut execution)
            .map_err(OutboundFrameworkError::Transport)?;
        map_legacy_tool_response(response)
    }

    /// Call a remote tool under the caller's context as well as the
    /// connection's configured response timers.
    ///
    /// `caller_cx` bounds only this call: once it is cancelled or its budget
    /// is exhausted, the request is cancelled through the connection-owned
    /// executor (the connection stays usable) and the call fails with
    /// `request_cancelled`. The connection stays the sole ingress driver; each
    /// turn is one bounded receive slice so the caller's context is observed
    /// between turns.
    pub(crate) fn call_tool_content_with_cx(
        &mut self,
        caller_cx: &crate::cx::Cx,
        name: &str,
        arguments: serde_json::Value,
    ) -> std::result::Result<Vec<McpClientContentItem>, OutboundFrameworkError> {
        if caller_cx.checkpoint().is_err() {
            return Err(OutboundFrameworkError::Transport(
                FrameworkMcpError::request_cancelled(),
            ));
        }
        let mut execution = self
            .inner
            .start_yielding_stdio_request(
                "tools/call",
                Some(serde_json::json!({"name": name, "arguments": arguments})),
            )
            .map_err(OutboundFrameworkError::Transport)?;
        loop {
            if let Some((response, _raw_result)) = self
                .inner
                .try_take_yielding_stdio_response(&mut execution)
                .map_err(OutboundFrameworkError::Transport)?
            {
                return map_legacy_tool_response(response);
            }
            if caller_cx.checkpoint().is_err() {
                self.inner
                    .cancel_yielding_stdio_request(&mut execution)
                    .map_err(OutboundFrameworkError::Transport)?;
                return Err(OutboundFrameworkError::Transport(
                    FrameworkMcpError::request_cancelled(),
                ));
            }
            self.inner
                .drive_yielding_stdio_slice()
                .map_err(OutboundFrameworkError::Transport)?;
        }
    }

    /// Close the connection and report whether owned subprocess cleanup succeeded.
    pub(crate) fn shutdown(mut self) -> FrameworkMcpResult<()> {
        self.close_connection()
    }

    /// The one close this wrapper makes. FastMCP's close shuts the server's
    /// stdin, gives an initialized server a bounded grace to exit on EOF, then
    /// signals and reaps it; a close it reports as failed is not retried here,
    /// and FastMCP's own `Drop` still stops a child it retained.
    fn close_connection(&mut self) -> FrameworkMcpResult<()> {
        self.closed = true;
        self.inner.close()
    }
}

#[cfg(feature = "mcp-client")]
pub(crate) fn project_legacy_proxy_content(
    content: McpClientContentItem,
) -> Result<FrameworkContent, McpClientError> {
    // This application's ToolHandler vocabulary includes audio and optional
    // resource payloads. Validate all supported fields with the same schema
    // as the direct client, then project only at this narrower return boundary.
    // Annotations and extensions remain intact in the direct client's DTO.
    let content: LegacyClientContent = serde_json::from_value(content.0).map_err(|_| {
        McpClientError::new("mcp_client.protocol", "Invalid remote legacy tool content")
    })?;
    Ok(map_legacy_client_content(content))
}

#[cfg(feature = "mcp-client")]
pub(crate) fn discover_server_configs(
    settings: &McpClientConfig,
) -> Result<DiscoveredFrameworkServers, McpClientError> {
    let Some(loader) = build_loader(settings) else {
        tracing::warn!(
            target: "ft::mcp_framework",
            event = "mcp_framework_loader_unconfigured",
            "mcp_client.include_default_paths=false with empty discovery_paths; \
             no MCP configuration sources are enabled. Set discovery_paths or \
             enable include_default_paths to discover remote MCP servers."
        );
        return Ok(DiscoveredFrameworkServers {
            search_paths: Vec::new(),
            servers: Vec::new(),
        });
    };
    let search_paths = loader
        .search_paths()
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    // The previous loader ignored unreadable or malformed sources and kept
    // merging later valid files. Preserve that application contract instead
    // of discarding every server when the new fallible load_all encounters
    // one bad source.
    let mut merged = fastmcp::mcp_config::McpConfig::new();
    let mut loaded_source = false;
    let mut failed_source = false;
    for path in loader.search_paths() {
        match fastmcp::mcp_config::McpConfig::from_file(path) {
            Ok(config) => {
                merged.merge(config);
                loaded_source = true;
            }
            Err(fastmcp::mcp_config::ConfigError::NotFound(_)) => {}
            Err(_) => {
                failed_source = true;
                tracing::warn!(
                    target: "ft::mcp_framework",
                    event = "mcp_framework_discovery_source_skipped",
                    "MCP discovery skipped an unreadable or malformed configuration source"
                );
            }
        }
    }
    if failed_source && !loaded_source {
        return Err(McpClientError::new(
            "mcp_client.discovery_failed",
            "No enabled MCP discovery configuration could be read and parsed",
        )
        .with_hint("Check the syntax and permissions of configured MCP discovery files."));
    }

    let mut servers: Vec<ExternalServerConfig> = merged
        .mcp_servers
        .into_iter()
        .map(|(name, cfg)| ExternalServerConfig {
            name,
            command: cfg.command,
            args: cfg.args,
            env: cfg.env,
            cwd: cfg.cwd,
            disabled: cfg.disabled,
        })
        .collect();
    servers.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
    });

    Ok(DiscoveredFrameworkServers {
        search_paths,
        servers,
    })
}

#[cfg(feature = "mcp-client")]
fn build_loader(settings: &McpClientConfig) -> Option<FrameworkConfigLoader> {
    let mut loader = if settings.include_default_paths {
        FrameworkConfigLoader::new()
    } else {
        let mut paths = settings.discovery_paths.iter();
        let first = paths.next()?;
        let mut loader = FrameworkConfigLoader::from_path(first.clone());
        for path in paths {
            loader = loader.with_path(path.clone());
        }
        return Some(loader);
    };

    for path in settings.discovery_paths.iter().rev() {
        loader = loader.with_priority_path(path.clone());
    }

    Some(loader)
}

#[cfg(all(test, feature = "mcp", unix))]
mod unix_stdio_tests {
    use super::*;
    use std::io::{BufRead, Read, Write};
    use std::net::Shutdown;
    use std::os::fd::{AsFd, BorrowedFd};
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;
    use std::time::Duration;

    struct ObservedReader {
        socket: UnixStream,
        entered: mpsc::SyncSender<()>,
        consumed: mpsc::SyncSender<usize>,
        observe_wait: bool,
    }

    impl Read for ObservedReader {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.observe_wait {
                let _ = self.entered.try_send(());
            }
            let result = self.socket.read(buffer);
            if let Ok(bytes) = &result {
                self.observe_wait |= *bytes > 0;
                let _ = self.consumed.try_send(*bytes);
            }
            result
        }
    }

    impl AsFd for ObservedReader {
        fn as_fd(&self) -> BorrowedFd<'_> {
            if self.observe_wait {
                let _ = self.entered.try_send(());
            }
            self.socket.as_fd()
        }
    }

    fn assert_receive_observes_cancellation(prefix: &[u8]) {
        let (mut peer, reader) = UnixStream::pair().expect("input socket pair");
        let (writer, _output_peer) = UnixStream::pair().expect("output socket pair");
        peer.write_all(prefix).expect("supply the input prefix");
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (consumed_tx, consumed_rx) = mpsc::sync_channel(1);
        let reader = ObservedReader {
            socket: reader,
            entered: entered_tx,
            consumed: consumed_tx,
            observe_wait: prefix.is_empty(),
        };
        let cx = crate::cx::for_testing();
        let receive_cx = cx.clone();
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            let mut transport =
                FrameworkUnixStdioTransport::new(FrameworkStdioTransport::new(reader, writer));
            let result = transport.recv(&receive_cx);
            done_tx
                .send((result, transport.inner.is_closed()))
                .expect("receive result observer");
        });

        // This is an actual descriptor/read witness, not a scheduling sleep.
        // For the partial-frame case, the witness is armed only after an
        // actual read and fires when the transport waits for its next bytes.
        // Cancellation therefore exercises an incomplete frame's blocked
        // receive, rather than racing the first read's completion checkpoint.
        let observed = entered_rx.recv_timeout(Duration::from_secs(5));
        cx.set_cancel_requested(true);
        let result = done_rx.recv_timeout(Duration::from_secs(2));
        if observed.is_err() || result.is_err() {
            // A regression to blocking Read must fail without leaving its
            // test worker stuck forever or depending on the client to close.
            let _ = peer.shutdown(Shutdown::Both);
        }
        worker.join().expect("receive worker settles");
        observed.expect("input readiness was observed");
        let (result, closed) = result.expect("cancellation wakes a silent peer");
        assert!(matches!(result, Err(FrameworkTransportError::Cancelled)));
        if !prefix.is_empty() {
            let consumed = consumed_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("partial frame bytes were consumed");
            assert!(consumed > 0 && consumed <= prefix.len());
            assert!(closed, "a cancelled consumed prefix cannot be reused");
        }
    }

    #[test]
    fn unix_stdio_cancellation_wakes_a_silent_peer_without_eof() {
        assert_receive_observes_cancellation(b"");
    }

    #[test]
    fn unix_stdio_cancellation_retires_a_partial_frame_without_eof() {
        assert_receive_observes_cancellation(b"{");
    }

    fn response(data: &str) -> FrameworkJsonRpcMessage {
        serde_json::from_value(serde_json::json!({
            "jsonrpc": "2.0",
            "id": "owned-response",
            "result": {"data": data}
        }))
        .expect("valid response fixture")
    }

    fn armed_delivery() -> (
        Arc<FrameworkResponseDeliveryCoordinator>,
        mpsc::Receiver<FrameworkResponseDeliveryOutcome>,
    ) {
        let coordinator = Arc::new(FrameworkResponseDeliveryCoordinator::default());
        let (outcome_tx, outcome_rx) = mpsc::channel();
        let action: FrameworkResponseDeliveryAction = Box::new(move |outcome| {
            outcome_tx.send(outcome).expect("delivery outcome observer");
        });
        assert!(coordinator.try_prepare(action).is_ok());
        assert!(coordinator.activate_prepared());
        (coordinator, outcome_rx)
    }

    #[test]
    fn unix_stdio_acknowledges_only_a_complete_response() {
        let (_input_peer, reader) = UnixStream::pair().expect("input socket pair");
        let (writer, peer) = UnixStream::pair().expect("output socket pair");
        peer.set_read_timeout(Some(Duration::from_secs(2)))
            .expect("bound test observation");
        let inner = FrameworkUnixStdioTransport::new(FrameworkStdioTransport::new(reader, writer));
        let (coordinator, outcome_rx) = armed_delivery();
        let mut transport = FrameworkDeliveryAwareTransport::new(inner, coordinator);
        let message = response("complete response");
        transport
            .send(&crate::cx::for_testing(), &message)
            .expect("complete native write");
        assert_eq!(
            outcome_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("delivery acknowledged"),
            FrameworkResponseDeliveryOutcome::DeliveryAcknowledged
        );
        let mut line = String::new();
        std::io::BufReader::new(peer)
            .read_line(&mut line)
            .expect("observe the actual NDJSON response");
        assert!(line.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line).expect("response JSON"),
            serde_json::to_value(message).expect("expected response")
        );
        drop(transport);
        assert!(outcome_rx.try_recv().is_err(), "delivery completes once");
    }

    #[test]
    fn unix_stdio_cancel_before_output_fails_delivery_without_writing() {
        let (_input_peer, reader) = UnixStream::pair().expect("input socket pair");
        let (writer, mut peer) = UnixStream::pair().expect("output socket pair");
        peer.set_nonblocking(true)
            .expect("nonblocking byte observation");
        let inner = FrameworkUnixStdioTransport::new(FrameworkStdioTransport::new(reader, writer));
        let (coordinator, outcome_rx) = armed_delivery();
        let mut transport = FrameworkDeliveryAwareTransport::new(inner, coordinator);
        let cx = crate::cx::for_testing();
        cx.set_cancel_requested(true);
        assert!(matches!(
            transport.send(&cx, &response("must not be delivered")),
            Err(FrameworkTransportError::Cancelled)
        ));
        assert_eq!(
            outcome_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("delivery failed"),
            FrameworkResponseDeliveryOutcome::Failed
        );
        let mut byte = [0];
        assert_eq!(
            peer.read(&mut byte)
                .expect_err("no bytes were admitted")
                .kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(transport);
        assert!(outcome_rx.try_recv().is_err(), "failure completes once");
    }

    #[test]
    fn unix_stdio_blocked_output_fails_claim_and_closes_partial_frame() {
        let (_input_peer, reader) = UnixStream::pair().expect("input socket pair");
        let (writer, mut peer) = UnixStream::pair().expect("output socket pair");
        rustix::net::sockopt::set_socket_send_buffer_size(&writer, 4096)
            .expect("bound native socket capacity");
        peer.set_read_timeout(Some(Duration::from_secs(2)))
            .expect("bound observation after the writer settles");
        let mut inner =
            FrameworkUnixStdioTransport::new(FrameworkStdioTransport::new(reader, writer));
        inner.write_timeout = Duration::from_millis(250);
        let (coordinator, outcome_rx) = armed_delivery();
        let mut transport = FrameworkDeliveryAwareTransport::new(inner, coordinator);
        let message = response(&"x".repeat(1024 * 1024));
        let expected_bytes = serde_json::to_vec(&message).expect("frame size").len() + 1;
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            let cx = crate::cx::for_testing();
            let first = transport.send(&cx, &message);
            let retry = transport.send(&cx, &response("must not follow a partial frame"));
            done_tx.send((first, retry)).expect("write result observer");
        });
        // Keep the peer open and unread until the production commit bound
        // fires. On an unbounded-write regression, close it only to join the
        // worker before reporting the failed assertion.
        let result = done_rx.recv_timeout(Duration::from_secs(3));
        if result.is_err() {
            let _ = peer.shutdown(Shutdown::Both);
        }
        worker.join().expect("writer worker settles");
        let (first, retry) = result.expect("a blocked write has a finite commit bound");
        assert!(matches!(first, Err(FrameworkTransportError::Timeout)));
        assert!(matches!(retry, Err(FrameworkTransportError::Closed)));
        assert_eq!(
            outcome_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("partial delivery failed"),
            FrameworkResponseDeliveryOutcome::Failed
        );
        assert!(
            outcome_rx.try_recv().is_err(),
            "failed claim completes once"
        );
        let mut received = Vec::new();
        peer.read_to_end(&mut received)
            .expect("read the committed prefix");
        assert!(!received.is_empty(), "the test exercised a partial write");
        assert!(received.len() < expected_bytes);
        assert!(
            !received.contains(&b'\n'),
            "no complete frame was acknowledged"
        );
    }
}

#[cfg(all(test, feature = "mcp"))]
mod split_delivery_tests {
    use super::*;
    use serde_json::json;
    #[cfg(unix)]
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;
    use std::time::Duration;

    fn prepare_delivery(
        coordinator: &FrameworkResponseDeliveryCoordinator,
    ) -> mpsc::Receiver<FrameworkResponseDeliveryOutcome> {
        let (tx, rx) = mpsc::channel();
        assert!(
            coordinator
                .try_prepare(Box::new(move |outcome| {
                    tx.send(outcome).expect("delivery observer");
                }))
                .is_ok()
        );
        assert!(coordinator.activate_prepared());
        rx
    }

    #[test]
    fn split_delivery_ignores_control_errors_and_distinguishes_wire_id_types() {
        let coordinator = Arc::new(FrameworkResponseDeliveryCoordinator::default());
        let _middleware = coordinator.middleware();
        let ctx = FrameworkMcpContext::new(crate::cx::for_testing(), 7);
        let request = fastmcp::JsonRpcRequest::new("tools/call", None, "7");
        coordinator.begin_request(&ctx, &request);
        let delivery = prepare_delivery(&coordinator);

        // A reader-side duplicate-ID error has the same ID as the still-live
        // tool. It cannot fail or acknowledge that tool's durable claim.
        coordinator.complete_response(
            &fastmcp::JsonRpcResponse::error(
                request.id.clone(),
                fastmcp::JsonRpcError {
                    code: (-32600).into(),
                    message: "Request id is already active".to_owned(),
                    data: None,
                },
            ),
            FrameworkResponseDeliveryOutcome::DeliveryAcknowledged,
        );
        coordinator.complete_response(
            &fastmcp::JsonRpcResponse::success(fastmcp::RequestId::Number(7), json!({})),
            FrameworkResponseDeliveryOutcome::DeliveryAcknowledged,
        );
        assert!(delivery.try_recv().is_err());

        coordinator.complete_response(
            &fastmcp::JsonRpcResponse::success(
                fastmcp::RequestId::String("7".to_owned()),
                json!({}),
            ),
            FrameworkResponseDeliveryOutcome::DeliveryAcknowledged,
        );
        assert_eq!(
            delivery.recv_timeout(Duration::from_secs(1)).unwrap(),
            FrameworkResponseDeliveryOutcome::DeliveryAcknowledged
        );
        coordinator.fail_all();
        assert!(delivery.try_recv().is_err(), "complete the claim once");
    }

    #[test]
    fn split_cancellation_releases_claim_and_cannot_poison_reused_id() {
        let coordinator = Arc::new(FrameworkResponseDeliveryCoordinator::default());
        let _middleware = coordinator.middleware();
        let cancellation = fastmcp::McpRequestCancellation::new();
        let ctx = FrameworkMcpContext::new(crate::cx::for_testing(), 1)
            .with_request_cancellation(cancellation.clone());
        let request = fastmcp::JsonRpcRequest::new("tools/call", None, "reused");
        coordinator.begin_request(&ctx, &request);
        let first = prepare_delivery(&coordinator);
        assert!(cancellation.cancel_by_peer());
        coordinator.fail_cancelled();
        assert_eq!(
            first.recv_timeout(Duration::from_secs(1)).unwrap(),
            FrameworkResponseDeliveryOutcome::Failed
        );
        assert!(ctx.cx().checkpoint().is_err(), "propagate to async tool Cx");
        let late_action: FrameworkResponseDeliveryAction = Box::new(|_| {});
        assert!(coordinator.try_prepare(late_action).is_err());

        let next_ctx = FrameworkMcpContext::new(crate::cx::for_testing(), 1);
        coordinator.begin_request(&next_ctx, &request);
        let next = prepare_delivery(&coordinator);
        coordinator.fail_cancelled();
        assert!(next.try_recv().is_err());
        assert!(
            next_ctx.cx().checkpoint().is_ok(),
            "isolate the next request"
        );
        coordinator.complete_response(
            &fastmcp::JsonRpcResponse::success(
                fastmcp::RequestId::String("reused".to_owned()),
                json!({}),
            ),
            FrameworkResponseDeliveryOutcome::DeliveryAcknowledged,
        );
        assert_eq!(
            next.recv_timeout(Duration::from_secs(1)).unwrap(),
            FrameworkResponseDeliveryOutcome::DeliveryAcknowledged
        );
    }

    #[test]
    fn split_terminal_error_releases_claim_after_successful_middleware() {
        let coordinator = Arc::new(FrameworkResponseDeliveryCoordinator::default());
        let _middleware = coordinator.middleware();
        let cancellation = fastmcp::McpRequestCancellation::new();
        let ctx = FrameworkMcpContext::new(crate::cx::for_testing(), 1)
            .with_request_cancellation(cancellation.clone());
        let request = fastmcp::JsonRpcRequest::new("tools/call", None, "late-timeout");
        coordinator.begin_request(&ctx, &request);
        let delivery = prepare_delivery(&coordinator);
        // The framework owns its writer fence before the final cancellation
        // CAS. A subsequent deadline check may still select an error response.
        assert!(cancellation.begin_finalization());
        coordinator.complete_response(
            &fastmcp::JsonRpcResponse::error(
                request.id.clone(),
                fastmcp::JsonRpcError {
                    code: (-32603).into(),
                    message: "request deadline elapsed before response commit".to_owned(),
                    data: None,
                },
            ),
            FrameworkResponseDeliveryOutcome::DeliveryAcknowledged,
        );
        assert_eq!(
            delivery.recv_timeout(Duration::from_secs(1)).unwrap(),
            FrameworkResponseDeliveryOutcome::Failed
        );
    }

    #[cfg(unix)]
    struct CancellationWaitTool {
        coordinator: Arc<FrameworkResponseDeliveryCoordinator>,
        entered: mpsc::SyncSender<()>,
        cancelled: mpsc::SyncSender<()>,
        delivered: mpsc::SyncSender<FrameworkResponseDeliveryOutcome>,
    }

    #[cfg(unix)]
    impl FrameworkToolHandler for CancellationWaitTool {
        fn definition(&self) -> FrameworkTool {
            FrameworkTool {
                name: "test.wait_for_cancellation".to_owned(),
                description: None,
                input_schema: json!({"type": "object"}),
                output_schema: None,
                icon: None,
                version: None,
                tags: Vec::new(),
                annotations: None,
            }
        }

        fn call(
            &self,
            ctx: &FrameworkMcpContext,
            _arguments: serde_json::Value,
        ) -> FrameworkMcpResult<Vec<FrameworkContent>> {
            let delivered = self.delivered.clone();
            if let Err(action) = self.coordinator.try_prepare(Box::new(move |outcome| {
                let _ = delivered.send(outcome);
            })) {
                action(FrameworkResponseDeliveryOutcome::Failed);
                return Err(FrameworkMcpError::internal_error("claim staging failed"));
            }
            assert!(self.coordinator.activate_prepared());
            self.entered.send(()).expect("handler entry observer");
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            // Real wa.await_event services receive ctx.cx(), not McpContext.
            // Prove in-band cancellation reaches that downstream authority.
            while ctx.cx().checkpoint().is_ok() {
                if std::time::Instant::now() >= deadline {
                    return Err(FrameworkMcpError::internal_error(
                        "peer cancellation did not reach the active tool",
                    ));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            self.cancelled.send(()).expect("cancellation observer");
            Err(FrameworkMcpError::request_cancelled())
        }
    }

    #[cfg(unix)]
    type NativeTestClient = FrameworkStdioTransport<UnixStream, UnixStream>;

    #[cfg(unix)]
    fn with_native_stdio_server(
        server: FrameworkDeliveryServer,
        exercise: impl FnOnce(&mut NativeTestClient, &crate::cx::Cx) -> Result<(), String>,
    ) -> Result<(), String> {
        use crate::runtime_async::CompatRuntime;

        let (client_writer, server_reader) = UnixStream::pair().expect("stdin socket pair");
        let (server_writer, client_reader) = UnixStream::pair().expect("stdout socket pair");
        client_reader
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut client = FrameworkStdioTransport::new(client_reader, client_writer);
        let transport = FrameworkStdioTransport::new(server_reader, server_writer);
        let (owner_tx, owner_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let runtime = crate::runtime_async::RuntimeBuilder::current_thread()
                .build()
                .expect("test runtime");
            runtime.block_on(async {
                let cx = crate::cx::Cx::current().expect("runtime owner");
                owner_tx.send(cx.clone()).unwrap();
                crate::runtime_async::spawn_blocking(move || {
                    server.run_native_stdio_transport(&cx, transport)
                })
                .await
                .expect("join transport")
            })
        });
        let cx = owner_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let result = (|| -> Result<(), String> {
            let initialize = fastmcp::JsonRpcRequest::new(
                "initialize",
                Some(json!({
                    "protocolVersion": "2024-11-05",
                    "clientInfo": {"name": "native-test-client", "version": "1"},
                    "capabilities": {}
                })),
                1,
            );
            client
                .send(&cx, &FrameworkJsonRpcMessage::Request(initialize))
                .map_err(|error| error.to_string())?;
            client.recv(&cx).map_err(|error| error.to_string())?;
            client
                .send(
                    &cx,
                    &FrameworkJsonRpcMessage::Request(
                        fastmcp::JsonRpcRequest::initialized_notification(),
                    ),
                )
                .map_err(|error| error.to_string())?;
            exercise(&mut client, &cx)
        })();
        // Always settle the worker, including assertion/error paths. Closing
        // both socket owners exposes EOF to the native receive loop.
        drop(client);
        if result.is_err() {
            cx.set_cancel_requested(true);
        }
        let settled = worker.join().expect("transport thread completes");
        result?;
        settled.map_err(|error| error.to_string())
    }

    #[cfg(unix)]
    #[test]
    fn native_split_stdio_cancels_active_tool_and_serves_next_request() {
        let coordinator = Arc::new(FrameworkResponseDeliveryCoordinator::default());
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (cancelled_tx, cancelled_rx) = mpsc::sync_channel(1);
        let (delivered_tx, delivered_rx) = mpsc::sync_channel(1);
        let inner = framework_server_builder("cancel-test", "1")
            .middleware(coordinator.middleware())
            .request_timeout(30)
            .tool(CancellationWaitTool {
                coordinator: Arc::clone(&coordinator),
                entered: entered_tx,
                cancelled: cancelled_tx,
                delivered: delivered_tx,
            })
            .build();
        let server = FrameworkDeliveryServer::new(inner, coordinator);
        with_native_stdio_server(server, |client, cx| {
            client
                .send(
                    cx,
                    &FrameworkJsonRpcMessage::Request(fastmcp::JsonRpcRequest::new(
                        "tools/call",
                        Some(json!({"name": "test.wait_for_cancellation", "arguments": {}})),
                        "waiting",
                    )),
                )
                .map_err(|error| error.to_string())?;
            entered_rx
                .recv_timeout(Duration::from_secs(3))
                .map_err(|error| error.to_string())?;
            let mut cancel = fastmcp::JsonRpcRequest::new(
                "notifications/cancelled",
                Some(json!({"requestId": "waiting"})),
                0,
            );
            cancel.id = None;
            client
                .send(cx, &FrameworkJsonRpcMessage::Request(cancel))
                .map_err(|error| error.to_string())?;
            client
                .send(
                    cx,
                    &FrameworkJsonRpcMessage::Request(fastmcp::JsonRpcRequest::new(
                        "ping",
                        None,
                        "after-cancel",
                    )),
                )
                .map_err(|error| error.to_string())?;
            cancelled_rx
                .recv_timeout(Duration::from_secs(3))
                .map_err(|error| error.to_string())?;
            let response = client.recv(cx).map_err(|error| error.to_string())?;
            let response = serde_json::to_value(response).map_err(|error| error.to_string())?;
            if response["id"] != "after-cancel"
                || response.get("error").is_some_and(|error| !error.is_null())
            {
                return Err(format!(
                    "unexpected response after cancellation: {response}"
                ));
            }
            let delivery = delivered_rx
                .recv_timeout(Duration::from_secs(3))
                .map_err(|error| error.to_string())?;
            if delivery != FrameworkResponseDeliveryOutcome::Failed {
                return Err("a canceled result acknowledged its claim".to_owned());
            }
            Ok(())
        })
        .expect("in-band cancellation reaches the active tool and preserves the connection");
    }

    #[cfg(unix)]
    struct ImmediateClaimTool {
        coordinator: Arc<FrameworkResponseDeliveryCoordinator>,
        delivered: mpsc::SyncSender<FrameworkResponseDeliveryOutcome>,
    }

    #[cfg(unix)]
    impl FrameworkToolHandler for ImmediateClaimTool {
        fn definition(&self) -> FrameworkTool {
            FrameworkTool {
                name: "test.claimed_response".to_owned(),
                description: None,
                input_schema: json!({"type": "object"}),
                output_schema: None,
                icon: None,
                version: None,
                tags: Vec::new(),
                annotations: None,
            }
        }

        fn call(
            &self,
            _ctx: &FrameworkMcpContext,
            _arguments: serde_json::Value,
        ) -> FrameworkMcpResult<Vec<FrameworkContent>> {
            let delivered = self.delivered.clone();
            if let Err(action) = self.coordinator.try_prepare(Box::new(move |outcome| {
                let _ = delivered.send(outcome);
            })) {
                action(FrameworkResponseDeliveryOutcome::Failed);
                return Err(FrameworkMcpError::internal_error("claim staging failed"));
            }
            assert!(self.coordinator.activate_prepared());
            Ok(vec![FrameworkContent::Text {
                text: "claimed response".to_owned(),
            }])
        }
    }

    #[cfg(unix)]
    #[test]
    fn native_stdio_without_request_middleware_acknowledges_each_claimed_response() {
        let coordinator = Arc::new(FrameworkResponseDeliveryCoordinator::default());
        let (delivered_tx, delivered_rx) = mpsc::sync_channel(1);
        let inner = framework_server_builder("unbound-claim-test", "1")
            .tool(ImmediateClaimTool {
                coordinator: Arc::clone(&coordinator),
                delivered: delivered_tx,
            })
            .build();
        let server = FrameworkDeliveryServer::new(inner, coordinator);
        with_native_stdio_server(server, |client, cx| {
            for id in ["first-claim", "second-claim"] {
                client
                    .send(
                        cx,
                        &FrameworkJsonRpcMessage::Request(fastmcp::JsonRpcRequest::new(
                            "tools/call",
                            Some(json!({"name": "test.claimed_response", "arguments": {}})),
                            id,
                        )),
                    )
                    .map_err(|error| error.to_string())?;
                let response = client.recv(cx).map_err(|error| error.to_string())?;
                let response = serde_json::to_value(response).map_err(|error| error.to_string())?;
                if response["id"] != id
                    || response["result"]["content"][0]["text"] != "claimed response"
                    || response.get("error").is_some_and(|error| !error.is_null())
                {
                    return Err(format!("unexpected claimed response: {response}"));
                }
                let delivery = delivered_rx
                    .recv_timeout(Duration::from_secs(3))
                    .map_err(|error| error.to_string())?;
                if delivery != FrameworkResponseDeliveryOutcome::DeliveryAcknowledged {
                    return Err(format!("claim delivery was not acknowledged: {delivery:?}"));
                }
            }
            if delivered_rx.try_recv().is_ok() {
                return Err("a claimed response completed more than once".to_owned());
            }
            Ok(())
        })
        .expect("callers without request middleware retain native claim delivery");
    }
}

#[cfg(all(test, feature = "mcp"))]
mod server_compat_tests {
    use super::*;
    use serde_json::{Value, json};

    fn initialize_message(version: Value) -> FrameworkJsonRpcMessage {
        FrameworkJsonRpcMessage::Request(fastmcp::JsonRpcRequest::new(
            "initialize",
            Some(json!({
                "protocolVersion": version,
                "clientInfo": {"name": "legacy-offer-client", "version": "1", "extra": "kept"},
                "capabilities": {"roots": {"listChanged": true}},
                "_meta": {
                    "caller-note": "kept",
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                    "io.modelcontextprotocol/clientInfo": {"name": "ignored"},
                    "io.modelcontextprotocol/logLevel": "debug",
                    "io.modelcontextprotocol/serverInfo": {},
                    "io.modelcontextprotocol/subscriptionId": "ignored"
                },
                "unknown-option": true
            })),
            "initialize-id",
        ))
    }

    #[test]
    fn legacy_offer_selection_preserves_request_identity_and_extensions() {
        for version in ["2024-11-05", "2025-03-26", "2023-01-01"] {
            let mut message = initialize_message(json!(version));
            let original = serde_json::to_value(&message).expect("original request");
            preserve_legacy_request_negotiation(&mut message);
            let selected = serde_json::to_value(&message).expect("selected request");
            assert_eq!(selected["params"]["protocolVersion"], "2024-11-05");
            for field in ["id", "method", "jsonrpc"] {
                assert_eq!(selected[field], original[field]);
            }
            for field in ["clientInfo", "capabilities", "unknown-option"] {
                assert_eq!(selected["params"][field], original["params"][field]);
            }
            assert_eq!(selected["params"]["_meta"], json!({"caller-note": "kept"}));
        }
    }

    #[test]
    fn malformed_initialize_offers_are_not_repaired() {
        for version in [Value::Null, json!(42), json!({}), json!([])] {
            let mut message = initialize_message(version.clone());
            preserve_legacy_request_negotiation(&mut message);
            let selected = serde_json::to_value(message).expect("malformed request");
            assert_eq!(selected["params"]["protocolVersion"], version);
        }
        let mut no_params =
            FrameworkJsonRpcMessage::Request(fastmcp::JsonRpcRequest::new("initialize", None, 3));
        let original = serde_json::to_value(&no_params).expect("request without params");
        preserve_legacy_request_negotiation(&mut no_params);
        assert_eq!(serde_json::to_value(no_params).unwrap(), original);
    }

    fn with_bounded_server(
        exercise: impl FnOnce(&mut fastmcp::memory::MemoryTransport, &crate::cx::Cx) + Send + 'static,
    ) {
        let coordinator = Arc::new(FrameworkResponseDeliveryCoordinator::default());
        let inner = framework_server_builder("term-compat", "1")
            .middleware(coordinator.middleware())
            .build();
        assert_eq!(
            inner.protocol_policy(),
            fastmcp::protocol_policy::ProtocolPolicy::LegacyOnly
        );
        let server = FrameworkDeliveryServer::new(inner, coordinator);
        let (mut client, transport) = framework_create_memory_transport_pair();
        let (owner_tx, owner_rx) = std::sync::mpsc::channel();
        let server_worker = std::thread::spawn(move || {
            use crate::runtime_async::CompatRuntime;
            let runtime = crate::runtime_async::RuntimeBuilder::current_thread()
                .build()
                .expect("server test runtime");
            runtime.block_on(async {
                let cx = crate::cx::Cx::current().expect("runtime-owned server context");
                owner_tx.send(cx.clone()).expect("test owner receiver");
                crate::runtime_async::spawn_blocking(move || {
                    server.run_transport_returning_with_cx(&cx, transport)
                })
                .await
                .expect("join server transport worker")
            })
        });
        let cx = owner_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("server publishes its runtime owner");
        let operation_cx = cx.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let operation = std::thread::spawn(move || {
            exercise(&mut client, &operation_cx);
            client.close(&operation_cx).expect("close client transport");
            server_worker
                .join()
                .expect("server loop returns on EOF")
                .expect("server transport settlement succeeds");
            done_tx.send(()).expect("completion observer is present");
        });
        match done_rx.recv_timeout(std::time::Duration::from_secs(15)) {
            Ok(()) => operation.join().expect("operation completes"),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                operation.join().expect("operation must not panic");
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                cx.set_cancel_requested(true);
                panic!("MCP operation/transport cleanup exceeded 15 seconds");
            }
        }
    }

    #[test]
    fn malformed_initialize_keeps_invalid_params_and_connection_recovery() {
        with_bounded_server(|client, cx| {
            for version in [Value::Null, json!(42), json!({}), json!([])] {
                client.send(cx, &initialize_message(version)).unwrap();
                let response = serde_json::to_value(client.recv(cx).expect("parse-error response"))
                    .expect("response JSON");
                assert_eq!(response["id"], "initialize-id");
                assert_eq!(response["error"]["code"], -32602);
                assert!(response.get("result").is_none_or(Value::is_null));
            }
            let missing_params = FrameworkJsonRpcMessage::Request(fastmcp::JsonRpcRequest::new(
                "initialize",
                None,
                9,
            ));
            client.send(cx, &missing_params).unwrap();
            let response = serde_json::to_value(client.recv(cx).expect("missing-params response"))
                .expect("response JSON");
            assert_eq!(response["id"], 9);
            assert_eq!(response["error"]["code"], -32602);

            let mut notification = initialize_message(Value::Null);
            if let FrameworkJsonRpcMessage::Request(request) = &mut notification {
                request.id = None;
            }
            client.send(cx, &notification).unwrap();
            client
                .send(cx, &initialize_message(json!("2025-03-26")))
                .unwrap();
            // No notification reply may precede the correlated valid response.
            let response = serde_json::to_value(client.recv(cx).expect("recovered initialization"))
                .expect("response JSON");
            assert_eq!(response["id"], "initialize-id");
            assert!(response.get("error").is_none_or(Value::is_null));
            assert_eq!(response["result"]["protocolVersion"], "2024-11-05");

            let mut initialized = fastmcp::JsonRpcRequest::initialized_notification();
            initialized.method = "initialized".to_owned();
            client
                .send(cx, &FrameworkJsonRpcMessage::Request(initialized))
                .unwrap();
            client
                .send(
                    cx,
                    &FrameworkJsonRpcMessage::Request(fastmcp::JsonRpcRequest::new(
                        "ping", None, 10,
                    )),
                )
                .unwrap();
            let response = serde_json::to_value(client.recv(cx).expect("ping after legacy alias"))
                .expect("response JSON");
            assert_eq!(response["id"], 10);
            assert!(response.get("error").is_none_or(Value::is_null));
            assert_eq!(response["result"], json!({}));
        });
    }

    #[test]
    fn server_negotiates_old_and_new_offers_and_processes_legacy_requests_in_order() {
        for version in ["2024-11-05", "2025-03-26", "2023-01-01"] {
            with_bounded_server(move |client, cx| {
                client
                    .send(cx, &initialize_message(json!(version)))
                    .unwrap();
                let response = serde_json::to_value(client.recv(cx).expect("initialize response"))
                    .expect("response JSON");
                assert_eq!(response["id"], "initialize-id");
                assert!(
                    response.get("error").is_none_or(Value::is_null),
                    "{response}"
                );
                assert_eq!(response["result"]["protocolVersion"], "2024-11-05");
                client
                    .send(
                        cx,
                        &FrameworkJsonRpcMessage::Request(
                            fastmcp::JsonRpcRequest::initialized_notification(),
                        ),
                    )
                    .unwrap();
                for id in [11, 12] {
                    client
                        .send(
                            cx,
                            &FrameworkJsonRpcMessage::Request(fastmcp::JsonRpcRequest::new(
                                "ping",
                                Some(json!({"_meta": {
                                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                                    "caller-note": "kept"
                                }})),
                                id,
                            )),
                        )
                        .unwrap();
                }
                for id in [11, 12] {
                    let response = serde_json::to_value(client.recv(cx).expect("ping response"))
                        .expect("response JSON");
                    assert_eq!(response["id"], id);
                    assert!(
                        response.get("error").is_none_or(Value::is_null),
                        "{response}"
                    );
                    assert_eq!(response["result"], json!({}));
                }
            });
        }
    }
}

#[cfg(all(test, feature = "mcp-client"))]
mod tests {
    use super::{
        McpClientContentItem, McpClientToolDefinition, discover_server_configs,
        map_legacy_client_content, map_legacy_tool_result,
    };
    use crate::config::McpClientConfig;
    use proptest::prelude::*;

    #[test]
    fn raw_tool_response_preserves_remote_error_classification_and_data() {
        for code in [
            super::FrameworkMcpErrorCode::InvalidParams,
            super::FrameworkMcpErrorCode::ResourceForbidden,
            super::FrameworkMcpErrorCode::Custom(-32_099),
        ] {
            let data = serde_json::json!(["peer diagnostic", {"retry": false}]);
            let response = fastmcp::JsonRpcResponse::error(
                Some(7.into()),
                fastmcp::JsonRpcError {
                    code: i32::from(code).into(),
                    message: "remote rejected request".to_owned(),
                    data: Some(data.clone()),
                },
            );
            assert!(matches!(
                super::map_legacy_tool_response(response),
                Err(super::OutboundFrameworkError::Transport(error))
                    if error.code == code
                        && error.message == "remote rejected request"
                        && error.data == Some(data)
            ));
        }
        let response = serde_json::from_value(serde_json::json!({
            "jsonrpc": "2.0", "id": 7,
            "error": {"code": 2_147_483_648_u64, "message": "wide code", "data": [1, 2]}
        }))
        .expect("valid wide JSON-RPC error code");
        assert!(matches!(
            super::map_legacy_tool_response(response),
            Err(super::OutboundFrameworkError::Transport(error))
                if error.code == super::FrameworkMcpErrorCode::InternalError
                    && error.message == "wide code"
                    && error.data == Some(serde_json::json!({
                        "jsonrpcErrorCode": 2_147_483_648_u64,
                        "jsonrpcErrorData": [1, 2],
                    }))
        ));
    }

    #[test]
    fn legacy_content_preserves_existing_client_and_proxy_projection() {
        use serde_json::json;

        for expected in [
            json!({"type": "text", "text": "tool result"}),
            json!({"type": "image", "data": "aW1hZ2U=", "mimeType": "image/png"}),
            json!({"type": "audio", "data": "YXVkaW8=", "mimeType": "audio/wav"}),
            json!({"type": "resource", "resource": {
                "uri": "file:///text", "text": "resource text", "mimeType": "text/plain"
            }}),
            json!({"type": "resource", "resource": {
                "uri": "file:///bytes", "blob": "Ynl0ZXM=", "mimeType": "application/octet-stream"
            }}),
            json!({"type": "resource", "resource": {
                "uri": "file:///both", "text": "resource text", "blob": "Ynl0ZXM="
            }}),
            json!({"type": "resource", "resource": {"uri": "file:///empty"}}),
        ] {
            let mut legacy_wire = expected.clone();
            legacy_wire["annotations"] = json!({"audience": ["user"], "priority": 0.3});
            legacy_wire["_meta"] = json!({"previously-ignored": true});
            if let Some(resource) = legacy_wire.get_mut("resource") {
                resource["_meta"] = json!({"previously-ignored-resource": true});
            }
            let result = map_legacy_tool_result(json!({
                "content": [legacy_wire], "previously-ignored-result": true
            }))
            .unwrap_or_else(|_| panic!("previously accepted tool-result shape"));
            let neutral = result.into_iter().next().expect("one content item");
            assert_eq!(neutral.0, legacy_wire);
            let proxy =
                super::project_legacy_proxy_content(neutral).expect("application proxy conversion");
            assert_eq!(serde_json::to_value(proxy).unwrap(), expected);
        }
    }

    #[test]
    fn previous_content_shapes_survive_framework_result_admission() {
        use fastmcp::Transport;
        use serde_json::json;

        // Exercise the same source-frame/result admission used by the live
        // Client's sole ingress reader. This preselected in-memory fixture
        // covers result bodies; the CLI test covers the real stdio handshake.
        let (transport, mut peer) = fastmcp::memory::create_memory_transport_pair();
        let executor = fastmcp::RequestExecutor::with_protocol_era(
            transport,
            fastmcp::ProtocolEra::Legacy2024,
        );
        let cx = crate::cx::for_testing();
        let mut execution = executor
            .execute(
                &cx,
                fastmcp::JsonRpcRequest::new(
                    "tools/call",
                    Some(json!({"name": "content", "arguments": {}})),
                    7,
                ),
            )
            .expect("commit owned request");
        let request = serde_json::to_value(peer.recv(&cx).expect("committed request")).unwrap();
        assert_eq!(request["id"], 7);
        assert_eq!(request["method"], "tools/call");
        let content = json!([
            {"type": "audio", "data": "YXVkaW8=", "mimeType": "audio/wav"},
            {"type": "resource", "resource": {"uri": "file:///empty"}},
            {"type": "resource", "resource": {
                "uri": "file:///both", "text": "text", "blob": "Ynl0ZXM="
            }}
        ]);
        let frame = fastmcp::ReceivedTransportFrame::admit(
            serde_json::to_vec(&json!({
                "jsonrpc": "2.0", "id": request["id"], "result": {"content": content}
            }))
            .unwrap(),
        )
        .expect("admit source frame");
        executor
            .drive_frame(&cx, frame)
            .expect("route owned result");
        let response = executor
            .try_take_response(&mut execution)
            .expect("response admission")
            .expect("committed response completes immediately");
        let mapped = map_legacy_tool_result(response.result.expect("result body"))
            .unwrap_or_else(|_| panic!("previously accepted content survives ingress"));
        assert_eq!(
            mapped.into_iter().map(|item| item.0).collect::<Vec<_>>(),
            content.as_array().unwrap().clone()
        );
        peer.close(&cx).expect("close peer");
    }

    #[test]
    fn legacy_resource_projection_keeps_optional_payload_validation() {
        use serde_json::json;

        for (field, ordinary) in [
            ("blob", json!({"uri": "file:///text", "text": "text"})),
            ("text", json!({"uri": "file:///blob", "blob": "Ynl0ZXM="})),
        ] {
            for invalid in [json!(42), json!({}), json!([])] {
                let mut resource = ordinary.clone();
                resource[field] = invalid;
                assert!(matches!(
                    map_legacy_tool_result(json!({"content": [{
                        "type": "resource", "resource": resource
                    }]})),
                    Err(super::OutboundFrameworkError::Transport(error))
                        if error.code == super::FrameworkMcpErrorCode::InternalError
                ));
            }
            let mut resource = ordinary.clone();
            resource[field] = serde_json::Value::Null;
            let legacy = serde_json::from_value(json!({
                "type": "resource", "resource": resource
            }))
            .expect("legacy optional null field");
            let mapped = map_legacy_client_content(legacy);
            assert_eq!(
                serde_json::to_value(mapped).expect("encode projection"),
                json!({"type": "resource", "resource": ordinary})
            );
        }
    }

    #[test]
    fn legacy_tool_result_preserves_required_fields_and_tool_errors() {
        use serde_json::json;

        for result in [
            json!({}),
            json!({"content": null}),
            json!({"content": [], "isError": null}),
            json!({"content": [{"type": "text", "text": 42}]}),
            json!({"content": [{"type": "image", "data": "aW1hZ2U="}]}),
            json!({"content": [{"type": "audio", "data": "YXVkaW8=", "mimeType": 42}]}),
            json!({"content": [{"type": "resource", "resource": {"text": "missing URI"}}]}),
            json!({"content": [{"type": "new-unknown-content"}]}),
        ] {
            assert!(matches!(
                map_legacy_tool_result(result),
                Err(super::OutboundFrameworkError::Transport(error))
                    if error.code == super::FrameworkMcpErrorCode::InternalError
            ));
        }
        for (content, expected) in [
            (
                json!([{ "type": "text", "text": "tool failed" }]),
                "tool failed",
            ),
            (json!([]), "Tool execution failed"),
            (
                json!([{ "type": "audio", "data": "YXVkaW8=", "mimeType": "audio/wav" }]),
                "Tool execution failed",
            ),
        ] {
            assert!(matches!(
                map_legacy_tool_result(json!({"content": content, "isError": true})),
                Err(super::OutboundFrameworkError::Transport(error))
                    if error.code == super::FrameworkMcpErrorCode::ToolExecutionError
                        && error.message == expected
            ));
        }
    }

    /// [ft-zfbqo] When mcp_client.include_default_paths=false AND
    /// discovery_paths is empty, discovery must:
    ///   1. Return zero discovered servers (no panic, no error).
    ///   2. Return zero search paths without consulting a placeholder.
    ///
    /// A predictable fake pathname is not equivalent to an empty source set:
    /// another local process could create that pathname between construction
    /// and loading and inject a server into explicitly disabled discovery.
    #[test]
    fn ft_zfbqo_unconfigured_loader_has_no_sources_on_any_platform() {
        let mut settings = McpClientConfig {
            include_default_paths: false,
            ..Default::default()
        };
        settings.discovery_paths.clear();

        let discovered = discover_server_configs(&settings).expect("unconfigured discovery");

        assert!(
            discovered.servers.is_empty(),
            "unconfigured loader must discover zero servers, got {:?}",
            discovered.servers
        );
        assert!(
            discovered.search_paths.is_empty(),
            "disabled discovery with no configured paths must expose no \
             filesystem source, got {:?}",
            discovered.search_paths
        );
    }

    #[test]
    fn discovery_keeps_valid_sources_and_later_file_precedence() {
        let root = tempfile::tempdir()
            .expect("discovery fixture directory")
            .keep();
        eprintln!("retained MCP discovery fixture: {}", root.display());
        let first = root.join("first.json");
        let malformed = root.join("malformed.json");
        let missing = root.join("missing.json");
        let last = root.join("last.json");
        std::fs::write(
            &first,
            r#"{"mcpServers":{"shared":{"command":"first"},"unique":{"command":"keep"}}}"#,
        )
        .expect("first valid source");
        std::fs::write(&malformed, "{invalid JSON").expect("malformed source");
        std::fs::write(
            &last,
            r#"{"mcpServers":{"shared":{"command":"last","disabled":true},"added":{"command":"new"}}}"#,
        )
        .expect("later valid source");
        let paths = [first, malformed, missing, last];
        let settings = McpClientConfig {
            include_default_paths: false,
            discovery_paths: paths
                .iter()
                .map(|path| path.display().to_string())
                .collect(),
            ..Default::default()
        };

        let discovered = discover_server_configs(&settings).expect("valid discovery sources");
        assert_eq!(
            discovered.search_paths,
            paths
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            discovered
                .servers
                .iter()
                .map(|server| server.name.as_str())
                .collect::<Vec<_>>(),
            ["added", "shared", "unique"]
        );
        let shared = discovered
            .servers
            .iter()
            .find(|server| server.name == "shared")
            .expect("shared server retained");
        assert_eq!(shared.command, "last");
        assert!(shared.disabled);
        let unique = discovered
            .servers
            .iter()
            .find(|server| server.name == "unique")
            .expect("earlier unique server retained");
        assert_eq!(unique.command, "keep");
    }

    #[test]
    fn tool_definition_roundtrips_across_framework_seam() {
        let definition = McpClientToolDefinition {
            name: "echo".to_string(),
            description: Some("Echo input text".to_string()),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string"}
                },
                "required": ["text"]
            }),
            output_schema: Some(serde_json::json!({
                "type": "object",
                "properties": {
                    "content": {"type": "array"}
                }
            })),
            icon: Some(serde_json::json!({
                "src": "https://example.com/icon.png",
                "mimeType": "image/png",
                "sizes": "32x32"
            })),
            version: Some("1.2.3".to_string()),
            tags: vec!["utility".to_string(), "safe".to_string()],
            // MCP-spec annotation shape: the framework boundary is typed to
            // the spec (`*Hint` keys, boolean `openWorldHint`), so the seam
            // guarantees lossless roundtrips for spec-conforming payloads
            // only. Non-spec payloads fail closed — see
            // tool_definition_rejects_non_spec_annotation_types.
            annotations: Some(serde_json::json!({
                "destructiveHint": true,
                "idempotentHint": false,
                "readOnlyHint": false,
                "openWorldHint": true
            })),
        };

        let framework = definition
            .clone()
            .into_framework()
            .expect("map tool definition into framework type");
        let recovered = McpClientToolDefinition::from_framework(framework)
            .expect("map tool definition back out of framework type");

        assert_eq!(recovered, definition);
        assert!(recovered.is_destructive());
    }

    #[test]
    fn tool_definition_rejects_non_spec_annotation_types() {
        // Per the MCP spec `openWorldHint` is a boolean. The framework seam
        // must not forward spec-violating annotation payloads to downstream
        // MCP participants; it fails closed with a typed protocol error.
        let err = McpClientToolDefinition {
            name: "echo".to_string(),
            description: None,
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: None,
            icon: None,
            version: None,
            tags: Vec::new(),
            annotations: Some(serde_json::json!({
                "openWorldHint": "accepts arbitrary text"
            })),
        }
        .into_framework()
        .expect_err("non-spec annotation types should fail framework mapping");

        assert_eq!(err.code, "mcp_client.protocol");
        assert!(err.message.contains("remote tool annotations"));
    }

    #[test]
    fn tool_definition_rejects_invalid_icon_payload() {
        let err = McpClientToolDefinition {
            name: "echo".to_string(),
            description: None,
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: None,
            icon: Some(serde_json::json!("not-a-valid-framework-icon")),
            version: None,
            tags: Vec::new(),
            annotations: None,
        }
        .into_framework()
        .expect_err("invalid icon payload should fail framework mapping");

        assert_eq!(err.code, "mcp_client.protocol");
        assert!(err.message.contains("remote tool icon"));
    }

    #[test]
    fn content_item_roundtrips_across_framework_seam() {
        let content = McpClientContentItem(serde_json::json!({
            "type": "text",
            "text": "hello from seam test"
        }));

        let framework = content
            .clone()
            .into_framework()
            .expect("map content into framework type");
        let recovered = McpClientContentItem::from_framework(framework)
            .expect("map content back out of framework type");

        assert_eq!(recovered, content);
        assert_eq!(recovered.as_text(), Some("hello from seam test"));
    }

    #[test]
    fn proxy_projects_valid_legacy_metadata_without_rejecting_payloads() {
        for payload in [
            serde_json::json!({"type": "text", "text": "hello"}),
            serde_json::json!({"type": "image", "data": "YQ==", "mimeType": "image/png"}),
            serde_json::json!({"type": "resource", "resource": {"uri": "file:///a", "text": "hello"}}),
            serde_json::json!({"type": "resource", "resource": {"uri": "file:///a", "blob": "YQ=="}}),
            serde_json::json!({"type": "resource", "resource": {"uri": "file:///a", "text": "hello", "blob": "YQ=="}}),
        ] {
            let mut annotated = payload.clone();
            annotated["annotations"] = serde_json::json!({"audience": ["user"]});
            annotated["_meta"] = serde_json::json!({"origin": "remote"});
            annotated["extension"] = serde_json::json!(42);
            if let Some(resource) = annotated.get_mut("resource") {
                resource["_meta"] = serde_json::json!({"nested": true});
            }
            let neutral = McpClientContentItem(annotated.clone());
            let projected = super::project_legacy_proxy_content(neutral.clone())
                .expect("valid legacy extensions must not reject a proxy response");
            assert_eq!(serde_json::to_value(projected).expect("encode"), payload);
            assert_eq!(neutral.0, annotated, "direct-client DTO retains metadata");
        }
    }

    #[test]
    fn proxy_rejects_invalid_legacy_payload_without_echoing_remote_content() {
        let error = super::project_legacy_proxy_content(McpClientContentItem(
            serde_json::json!({"type": "image", "url": "private-remote-content"}),
        ))
        .expect_err("an extension cannot substitute for required image data");
        assert_eq!(error.code, "mcp_client.protocol");
        assert!(!error.message.contains("private-remote-content"));
        for resource in [
            serde_json::json!({"uri": "file:///a", "text": "hello", "blob": 42}),
            serde_json::json!({"uri": "file:///a", "blob": "YQ==", "text": 42}),
        ] {
            assert!(
                super::project_legacy_proxy_content(McpClientContentItem(
                    serde_json::json!({"type": "resource", "resource": resource}),
                ))
                .is_err(),
                "open legacy members must still satisfy supported payload field types"
            );
        }
    }

    #[test]
    fn content_item_rejects_non_spec_image_shape() {
        // MCP-spec image content carries base64 `data` + `mimeType`; a
        // URL-style image is not a spec shape and must fail closed at the
        // framework boundary rather than being silently dropped or mis-mapped.
        let err = McpClientContentItem(serde_json::json!({
            "type": "image",
            "url": "https://example.com/picture.png",
        }))
        .into_framework()
        .expect_err("non-spec image content should fail framework mapping");

        assert_eq!(err.code, "mcp_client.protocol");
        assert!(err.message.contains("remote tool content"));
    }

    fn arb_opt_string() -> impl Strategy<Value = Option<String>> {
        prop::option::of("[A-Za-z0-9 _.:/-]{1,32}")
    }

    fn arb_tags() -> impl Strategy<Value = Vec<String>> {
        prop::collection::vec("[A-Za-z0-9_.-]{1,16}", 0..4)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn prop_tool_definition_roundtrips_across_framework_seam(
            name in "[A-Za-z0-9_.-]{1,24}",
            description in arb_opt_string(),
            version in arb_opt_string(),
            tags in arb_tags(),
            destructive in any::<bool>(),
            has_icon in any::<bool>(),
        ) {
            let definition = McpClientToolDefinition {
                name: name.clone(),
                description: description.clone(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": { "text": { "type": "string" } },
                }),
                output_schema: Some(serde_json::json!({
                    "type": "object",
                    "properties": { "content": { "type": "array" } },
                })),
                icon: has_icon.then(|| serde_json::json!({
                    "src": "https://example.com/icon.png",
                    "mimeType": "image/png",
                    "sizes": "32x32"
                })),
                version: version.clone(),
                tags: tags.clone(),
                annotations: Some(serde_json::json!({
                    "destructiveHint": destructive,
                    "idempotentHint": !destructive,
                })),
            };

            let framework = definition.clone().into_framework().expect("into framework");
            let recovered = McpClientToolDefinition::from_framework(framework).expect("from framework");

            prop_assert_eq!(&recovered, &definition);
            prop_assert_eq!(recovered.is_destructive(), destructive);
        }

        #[test]
        fn prop_content_item_text_roundtrips_and_as_text(
            text in "[A-Za-z0-9 _.,:/-]{1,64}",
        ) {
            let content = McpClientContentItem(serde_json::json!({
                "type": "text",
                "text": text.clone(),
            }));

            let framework = content.clone().into_framework().expect("into framework");
            let recovered = McpClientContentItem::from_framework(framework).expect("from framework");

            prop_assert_eq!(&recovered, &content);
            prop_assert_eq!(recovered.as_text(), Some(text.as_str()));
        }

        #[test]
        fn prop_content_item_non_text_has_no_as_text(
            payload in "[A-Za-z0-9+/=]{1,32}",
        ) {
            let content = McpClientContentItem(serde_json::json!({
                "type": "image",
                "data": payload.clone(),
                "mimeType": "image/png",
            }));

            let framework = content.clone().into_framework().expect("into framework");
            let recovered = McpClientContentItem::from_framework(framework).expect("from framework");

            prop_assert_eq!(&recovered, &content);
            prop_assert_eq!(recovered.as_text(), None);
        }
    }
}
