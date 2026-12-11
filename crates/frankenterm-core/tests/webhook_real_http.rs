//! Production webhook dispatch and HTTP framing over loopback TCP.
//!
//! These tests use the same transport as `ft watch` and `ft notify test`.
//! The local peer records requests and drives controlled response and
//! connection behavior (ft-geg03).

#![cfg(feature = "asupersync-runtime")]

mod common;

use common::fixtures::RuntimeFixture;
use common::local_http_server::{CannedResponse, LocalHttpServer};

use frankenterm_core::event_templates::{RenderedEvent, Suggestion};
use frankenterm_core::patterns::{AgentType, Detection, Severity};
use frankenterm_core::webhook::{
    AsupersyncWebhookTransport, DeliveryFailureClass, WebhookDispatcher, WebhookEndpointConfig,
    WebhookTemplate,
};
use std::collections::HashMap;

/// Structured trace for the server- and dispatcher-side results.
fn log(test: &str, phase: &str, body: serde_json::Value) {
    let line = serde_json::json!({
        "ts": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        "suite": "webhook_real_http",
        "test": test,
        "phase": phase,
        "data": body,
    });
    eprintln!("{line}");
}

// ── Test fixtures (mirrored from webhook_labruntime.rs) ──────────────────────

fn test_detection() -> Detection {
    Detection {
        rule_id: "core.codex:usage_reached".to_string(),
        agent_type: AgentType::Codex,
        event_type: "usage_reached".to_string(),
        severity: Severity::Warning,
        confidence: 0.95,
        extracted: serde_json::json!({}),
        matched_text: "Rate limit exceeded".to_string(),
        span: (0, 19),
    }
}

fn test_rendered() -> RenderedEvent {
    RenderedEvent {
        summary: "Codex hit usage limit on Pane 3".to_string(),
        description: "The Codex CLI reported a usage limit.".to_string(),
        suggestions: vec![Suggestion::with_command(
            "Run ft workflow",
            "ft workflow run handle_usage_limits --pane 3",
        )],
        severity: Severity::Warning,
    }
}

fn test_endpoint(name: &str, url: &str, template: WebhookTemplate) -> WebhookEndpointConfig {
    WebhookEndpointConfig {
        name: name.to_string(),
        url: url.to_string(),
        template,
        events: Vec::new(),
        headers: HashMap::new(),
        enabled: true,
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[test]
fn real_http_dispatch_succeeds_against_local_server() {
    let server = LocalHttpServer::start_with_responses(vec![CannedResponse::Status(200, "OK")])
        .expect("bind local HTTP server");
    log("succ", "started", serde_json::json!({"url": server.url()}));

    let url = server.url_path("/hooks/test");
    let endpoints = vec![test_endpoint(
        "test-endpoint",
        &url,
        WebhookTemplate::Generic,
    )];
    let dispatcher =
        WebhookDispatcher::new(endpoints, Box::new(AsupersyncWebhookTransport::default()));

    let records = RuntimeFixture::current_thread().block_on(async {
        dispatcher
            .dispatch(&test_detection(), 3, &test_rendered(), 0)
            .await
    });

    log(
        "succ",
        "dispatched",
        serde_json::json!({
            "n_records": records.len(),
            "all_accepted": records.iter().all(|r| r.accepted),
        }),
    );
    assert_eq!(records.len(), 1);
    assert!(records[0].accepted, "200 OK must mark accepted=true");

    // Server captured the request shape that the dispatcher actually
    // emitted — proves we exercise the real HTTP framing path.
    let captured = server.captured();
    assert_eq!(captured.len(), 1, "server received exactly one request");
    let req = &captured[0];
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, "/hooks/test");
    let body_str = String::from_utf8_lossy(&req.body);
    assert!(
        body_str.contains("Codex hit usage limit"),
        "body should contain rendered summary; got: {body_str}"
    );
    assert!(
        req.headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("Content-Type") && v.contains("application/json")),
        "Content-Type header must be application/json"
    );
}

#[test]
fn real_http_dispatch_records_failure_on_500() {
    let server = LocalHttpServer::start_with_responses(vec![CannedResponse::Status(
        500,
        "Internal Server Error",
    )])
    .expect("bind local HTTP server");

    let url = server.url_path("/hooks/error");
    let endpoints = vec![test_endpoint("err", &url, WebhookTemplate::Generic)];
    let dispatcher =
        WebhookDispatcher::new(endpoints, Box::new(AsupersyncWebhookTransport::default()));

    let records = RuntimeFixture::current_thread().block_on(async {
        dispatcher
            .dispatch(&test_detection(), 1, &test_rendered(), 0)
            .await
    });

    log(
        "fail_500",
        "dispatched",
        serde_json::json!({
            "accepted": records[0].accepted,
            "status_code": records[0].status_code,
        }),
    );
    assert_eq!(records.len(), 1);
    assert!(!records[0].accepted, "500 must mark accepted=false");
    assert_eq!(records[0].status_code, 500);
    // Even on failure, the request body landed on the server — proves
    // the transport actually sent it (vs. a mock that just returns
    // failure without ever writing bytes to the wire).
    assert_eq!(server.captured().len(), 1);
}

#[test]
fn real_http_dispatch_keeps_post_at_its_configured_endpoint() {
    let other = LocalHttpServer::start_with_responses(vec![CannedResponse::Status(200, "OK")])
        .expect("bind potential redirect destination");
    let origin = LocalHttpServer::start_with_responses(vec![CannedResponse::Redirect {
        location: other.url_path("/other"),
    }])
    .expect("bind configured endpoint");
    let url = origin.url_path("/hooks/redirect");
    let dispatcher = WebhookDispatcher::new(
        vec![test_endpoint("redirect", &url, WebhookTemplate::Generic)],
        Box::new(AsupersyncWebhookTransport::default()),
    );
    let records = RuntimeFixture::current_thread().block_on(async {
        dispatcher
            .dispatch(&test_detection(), 1, &test_rendered(), 0)
            .await
    });

    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status_code, 307);
    assert!(!records[0].accepted);
    assert_eq!(origin.captured().len(), 1);
    assert!(other.captured().is_empty());
    log(
        "redirect",
        "dispatched",
        serde_json::json!({"status_code": 307, "forwarded": false}),
    );
}

#[test]
fn real_http_dispatch_records_failure_on_connection_drop() {
    let server = LocalHttpServer::start_with_responses(vec![CannedResponse::DropConnection])
        .expect("bind local HTTP server");

    let url = server.url_path("/hooks/drop");
    let endpoints = vec![test_endpoint("drop", &url, WebhookTemplate::Generic)];
    let dispatcher =
        WebhookDispatcher::new(endpoints, Box::new(AsupersyncWebhookTransport::default()));

    let records = RuntimeFixture::current_thread().block_on(async {
        dispatcher
            .dispatch(&test_detection(), 1, &test_rendered(), 0)
            .await
    });

    log(
        "drop",
        "dispatched",
        serde_json::json!({
            "accepted": records[0].accepted,
            "status_code": records[0].status_code,
        }),
    );
    // A reset connection causes parse_status to fail (empty / truncated
    // response). The transport returns a finite transport failure with
    // status_code=0; the dispatcher must record accepted=false.
    assert_eq!(records.len(), 1);
    assert!(
        !records[0].accepted,
        "dropped connection must mark accepted=false"
    );
    assert_eq!(records[0].status_code, 0);
    assert_eq!(
        records[0].error.as_deref(),
        Some(DeliveryFailureClass::Transport.code())
    );
    assert_eq!(server.captured().len(), 1);
}

#[test]
fn real_http_dispatch_records_failure_on_unreachable_port() {
    // Bind a listener, capture its port, then drop the listener so the
    // port is unbound. The dispatcher attempts to connect to a known-
    // dead port — connect() returns ECONNREFUSED and the transport
    // surfaces it as a finite transport failure.
    let dead_port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("temporary bind");
        listener.local_addr().expect("local_addr").port()
    };
    let url = format!("http://127.0.0.1:{dead_port}/hooks/dead");
    let endpoints = vec![test_endpoint("dead", &url, WebhookTemplate::Generic)];
    let dispatcher =
        WebhookDispatcher::new(endpoints, Box::new(AsupersyncWebhookTransport::default()));

    let records = RuntimeFixture::current_thread().block_on(async {
        dispatcher
            .dispatch(&test_detection(), 1, &test_rendered(), 0)
            .await
    });

    log(
        "unreachable",
        "dispatched",
        serde_json::json!({
            "accepted": records[0].accepted,
            "url": url,
        }),
    );
    assert_eq!(records.len(), 1);
    assert!(
        !records[0].accepted,
        "unreachable port must mark accepted=false"
    );
    assert_eq!(records[0].status_code, 0);
    assert_eq!(
        records[0].error.as_deref(),
        Some(DeliveryFailureClass::Transport.code())
    );
}
