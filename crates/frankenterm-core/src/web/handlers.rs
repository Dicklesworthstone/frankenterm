//! HTTP handler extraction surface for Wave 4B migration.
//!
//! These handlers are extracted from `web.rs` in a strangler-fig migration to
//! keep behavior stable while reducing monolith size.

use super::error::{ApiResponse, json_err, json_ok};
use super::extractors::{
    SearchOrder, SearchRequestQuery, parse_bool, parse_i64, parse_limit, parse_pane_filter,
    parse_search_request, query_text, redact_json_value, request_runtime_limits, require_storage,
};
use super::middleware::AppState;
use crate::VERSION;
use crate::policy::Redactor;
use crate::storage::{
    CAPTURE_SEARCH_CURSOR_EXPIRED, CAPTURE_SEARCH_CURSOR_INVALID, CaptureSearchCursor,
    CaptureSearchResult, EventQuery, PANE_INVENTORY_MAX_ROWS, PaneInventory, PaneRecord,
    SearchOptions,
};
use crate::ui_query;
use crate::web_framework::{QueryString, Request, Response, StatusCode};
use hmac::{Hmac, KeyInit, Mac};
use rand::{TryRng, rngs::SysRng};
use serde::Serialize;
use sha2::Sha256;
use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

// =============================================================================
// /health
// =============================================================================

#[derive(Serialize)]
pub(super) struct HealthResponse {
    pub(super) ok: bool,
    pub(super) version: &'static str,
    /// What feeds `/stream/events`: `bus` (the watcher's live EventBus, `ft
    /// watch --web`), `storage_tail` (a standalone `ft web` following persisted
    /// events), or `none` (no event stream).
    pub(super) event_source: &'static str,
}

pub(super) fn health_response(event_source: &'static str) -> Response {
    let payload = HealthResponse {
        ok: true,
        version: VERSION,
        event_source,
    };
    Response::json(&payload).unwrap_or_else(|_| Response::internal_error())
}

// =============================================================================
// /panes
// =============================================================================

const PANE_INVENTORY_MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Serialize)]
pub(super) struct PanesResponse {
    pub(super) panes: Vec<PaneView>,
    pub(super) total: usize,
    pub(super) returned: usize,
    pub(super) omitted: usize,
    pub(super) truncated: bool,
    pub(super) limit: usize,
    pub(super) max_response_bytes: usize,
    pub(super) order: &'static str,
    pub(super) source: &'static str,
}

#[derive(Serialize)]
pub(super) struct PaneView {
    pub(super) pane_id: u64,
    /// Segment-backed browser identity for a distributed pane registration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) capture_uuid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) pane_uuid: Option<String>,
    pub(super) domain: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) window_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tab_id: Option<u64>,
    pub(super) first_seen_at: i64,
    pub(super) last_seen_at: i64,
}

impl PaneView {
    pub(super) fn from_record(r: PaneRecord, redactor: &Redactor) -> Self {
        Self {
            pane_id: r.pane_id,
            capture_uuid: None,
            pane_uuid: r.pane_uuid,
            domain: r.domain,
            title: r.title.map(|t| redactor.redact(&t)),
            cwd: r.cwd.map(|c| redactor.redact(&c)),
            window_id: r.window_id,
            tab_id: r.tab_id,
            first_seen_at: r.first_seen_at,
            last_seen_at: r.last_seen_at,
        }
    }
}

/// A serialization sink that counts escaped JSON without allocating a second
/// copy of every candidate row or repeatedly serializing the growing response.
#[derive(Default)]
struct JsonByteCounter(usize);

impl std::io::Write for JsonByteCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn pane_inventory_cancelled() -> Response {
    json_err(
        StatusCode::SERVICE_UNAVAILABLE,
        "request_cancelled",
        "Pane inventory request was cancelled",
    )
}

fn pane_inventory_response(
    cx: &crate::cx::Cx,
    mut inventory: PaneInventory,
    redactor: &Redactor,
) -> Response {
    let mut response = PanesResponse {
        panes: Vec::new(),
        total: inventory.total,
        // Reserve enough digits for every possible admitted row/count, and
        // the longer boolean spelling. These temporary counts are never sent.
        returned: PANE_INVENTORY_MAX_ROWS,
        omitted: inventory.total,
        truncated: false,
        limit: PANE_INVENTORY_MAX_ROWS,
        max_response_bytes: PANE_INVENTORY_MAX_RESPONSE_BYTES,
        order: "last_seen_desc_pane_id_desc",
        source: "capture_inventory",
    };
    let mut envelope_bytes = JsonByteCounter::default();
    if serde_json::to_writer(&mut envelope_bytes, &ApiResponse::success(&response)).is_err() {
        return Response::internal_error();
    }

    for record in inventory.panes {
        if cx.checkpoint().is_err() {
            return pane_inventory_cancelled();
        }
        // Redact complete fields before measuring. Truncating before
        // redaction could turn a recognizable secret into a leaking prefix.
        let mut view = PaneView::from_record(record, redactor);
        view.capture_uuid = inventory.distributed_capture_uuids.remove(&view.pane_id);
        let mut row_bytes = JsonByteCounter::default();
        if serde_json::to_writer(&mut row_bytes, &view).is_err() {
            return Response::internal_error();
        }
        let next_bytes = envelope_bytes
            .0
            .saturating_add(row_bytes.0)
            .saturating_add(usize::from(!response.panes.is_empty()));
        if next_bytes <= PANE_INVENTORY_MAX_RESPONSE_BYTES {
            envelope_bytes.0 = next_bytes;
            response.panes.push(view);
        }
    }
    response.returned = response.panes.len();
    response.omitted = response.total.saturating_sub(response.returned);
    response.truncated = response.omitted > 0;
    if cx.checkpoint().is_err() {
        return pane_inventory_cancelled();
    }
    let response = json_ok(response);
    if cx.checkpoint().is_err() {
        return pane_inventory_cancelled();
    }
    response
}

pub(super) fn handle_panes(
    cx: &crate::cx::Cx,
    req: &Request,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>> {
    let result = require_storage(req);
    let cx = cx.clone();
    Box::pin(async move {
        let (storage, redactor) = match result {
            Ok(s) => s,
            Err(resp) => return resp,
        };
        match storage.get_pane_inventory_with_cx(&cx).await {
            Ok(inventory) => pane_inventory_response(&cx, inventory, &redactor),
            Err(_) if cx.checkpoint().is_err() => pane_inventory_cancelled(),
            Err(e) => json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                format!("Failed to query panes: {e}"),
            ),
        }
    })
}

// =============================================================================
// /events
// =============================================================================

#[derive(Serialize)]
pub(super) struct EventsResponse {
    pub(super) observed_at: i64,
    pub(super) events: Vec<EventView>,
    pub(super) total: usize,
}

#[derive(Serialize)]
pub(super) struct EventView {
    pub(super) id: i64,
    /// Selection identity bound to this event's database epoch and feed scope.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) event_cursor: Option<String>,
    pub(super) pane_id: u64,
    /// The capture UUID the pane had when the event was detected, from the
    /// segment it was detected in, as stream frames carry it
    /// (`sse::detection_pane_uuids`). Absent without segment provenance. The
    /// browser binds an event selection to it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) pane_uuid: Option<String>,
    pub(super) rule_id: String,
    pub(super) event_type: String,
    pub(super) severity: String,
    pub(super) confidence: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) extracted: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) matched_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) annotations: Option<EventAnnotationsView>,
    pub(super) detected_at: i64,
}

#[derive(Serialize)]
pub(super) struct EventAnnotationsView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) triage_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) note: Option<String>,
    pub(super) labels: Vec<String>,
}

impl EventAnnotationsView {
    pub(super) fn from_stored(
        annotations: crate::storage::EventAnnotations,
        redactor: &Redactor,
    ) -> Self {
        Self {
            triage_state: annotations.triage_state.map(|v| redactor.redact(&v)),
            note: annotations.note.map(|v| redactor.redact(&v)),
            labels: annotations
                .labels
                .into_iter()
                .map(|label| redactor.redact(&label))
                .collect(),
        }
    }
}

impl EventView {
    pub(super) fn from_stored(
        e: crate::storage::StoredEvent,
        redactor: &Redactor,
        annotations: Option<EventAnnotationsView>,
    ) -> Self {
        let extracted = e.extracted.map(|mut value| {
            redact_json_value(&mut value, redactor);
            value
        });
        Self {
            id: e.id,
            event_cursor: None,
            pane_id: e.pane_id,
            pane_uuid: None,
            rule_id: e.rule_id,
            event_type: e.event_type,
            severity: e.severity,
            confidence: e.confidence,
            extracted,
            matched_text: e.matched_text.map(|t| redactor.redact(&t)),
            annotations,
            detected_at: e.detected_at,
        }
    }
}

pub(super) fn handle_event_capture(
    req: &Request,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>> {
    let storage = require_storage(req);
    let qs = QueryString::parse(req.query().unwrap_or(""));
    let pane = parse_pane_filter(&qs);
    let cursor = query_text(&qs, "cursor").map(Cow::into_owned);
    let uuid = query_text(&qs, "pane_uuid").map(Cow::into_owned);
    Box::pin(async move {
        let (storage, _) = match storage {
            Ok(state) => state,
            Err(response) => return response,
        };
        let pane = match pane {
            Ok(pane) => pane,
            Err(response) => return response,
        };
        let identity = pane.and_then(|pane| {
            let (epoch, id) = super::sse::detection_cursor(cursor.as_deref()?, pane)?;
            let uuid = uuid.filter(|s| {
                s.len() == 32
                    && s.bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            })?;
            Some((epoch, id, pane, uuid))
        });
        let Some((epoch, id, pane, uuid)) = identity else {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid_event_capture",
                "Provide an event cursor, pane_id and capture pane_uuid",
            );
        };
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        match storage
            .detection_capture_with_cx(&cx, epoch, id, pane, uuid)
            .await
        {
            Ok(Some(capture)) => json_ok(capture),
            Ok(None) => json_err(
                StatusCode::NOT_FOUND,
                "capture_unavailable",
                "The original event capture is unavailable",
            ),
            Err(_) => json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                "Could not read the event capture",
            ),
        }
    })
}

pub(super) fn handle_events(
    req: &Request,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>> {
    let result = require_storage(req);
    let qs_raw = req.query().unwrap_or("").to_string();
    let qs = QueryString::parse(&qs_raw);
    let runtime_limits = request_runtime_limits(req);

    let pane_id = match parse_pane_filter(&qs) {
        Ok(pane_id) => pane_id,
        Err(response) => return Box::pin(async move { response }),
    };
    let query = EventQuery {
        limit: Some(parse_limit(&qs, runtime_limits)),
        pane_id,
        rule_id: query_text(&qs, "rule_id").map(Cow::into_owned),
        event_type: query_text(&qs, "event_type").map(Cow::into_owned),
        triage_state: query_text(&qs, "triage_state").map(Cow::into_owned),
        label: query_text(&qs, "label").map(Cow::into_owned),
        unhandled_only: parse_bool(&qs, "unhandled"),
        since: parse_i64(&qs, "since"),
        until: parse_i64(&qs, "until"),
    };

    Box::pin(async move {
        let (storage, redactor) = match result {
            Ok(s) => s,
            Err(resp) => return resp,
        };
        // ft-xbnl0.2.3 tick 257: cx-first web events handler.
        let events_cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        match storage.capture_detections_with_cx(&events_cx, query).await {
            Ok(events) => {
                let total = events.len();
                let ids: Vec<_> = events.iter().map(|row| row.event.id).collect();
                let mut annotations_by_id = std::collections::HashMap::new();
                for batch in ids.chunks(crate::storage::STORAGE_BULK_ID_INPUT_MAX) {
                    match storage
                        .get_event_annotations_bulk_with_cx(&events_cx, batch)
                        .await
                    {
                        Ok(annotations) => annotations_by_id.extend(annotations),
                        Err(err) => tracing::warn!(
                            target: "wa.web",
                            error = %err,
                            count = batch.len(),
                            "failed to load event annotations"
                        ),
                    }
                }
                let mut views: Vec<EventView> = Vec::with_capacity(total);
                for row in events {
                    let annotations = annotations_by_id.remove(&row.event.id).map(|annotations| {
                        EventAnnotationsView::from_stored(annotations, &redactor)
                    });
                    let mut view = EventView::from_stored(row.event, &redactor, annotations);
                    view.event_cursor = row.event_cursor;
                    view.pane_uuid = row.pane_uuid;
                    views.push(view);
                }
                json_ok(EventsResponse {
                    observed_at: crate::storage::now_ms(),
                    events: views,
                    total,
                })
            }
            Err(e) => json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                format!("Failed to query events: {e}"),
            ),
        }
    })
}

// =============================================================================
// /search
// =============================================================================

#[derive(Serialize)]
pub(super) struct SearchResponse {
    pub(super) results: Vec<SearchHit>,
    pub(super) total: usize,
}

/// A bounded page of retained matches, ordered by capture time and segment ID.
/// The horizon excludes new appends; retention and redaction may still change
/// retained history. This is not an immutable snapshot of original bytes.
#[derive(Serialize)]
struct PagedSearchResponse {
    results: Vec<SearchHit>,
    total: usize,
    order: &'static str,
    limit: usize,
    page_cursor: String,
    next_cursor: Option<String>,
}

const SEARCH_CURSOR_PREFIX: &str = "search-v1";
const SEARCH_CURSOR_MAX_BYTES: usize = 1024;
static SEARCH_CURSOR_KEY: OnceLock<Option<[u8; 32]>> = OnceLock::new();

/// The token authenticates its position AND the exact effective request. It
/// contains neither the query nor a publicly testable digest of a secret query.
/// It is a pagination receipt, not authorization: the normal web middleware
/// still admits every request. Restarting this process expires old receipts.
fn search_cursor_key() -> Option<&'static [u8; 32]> {
    SEARCH_CURSOR_KEY
        .get_or_init(|| {
            let mut key = [0_u8; 32];
            SysRng.try_fill_bytes(&mut key).ok().map(|()| key)
        })
        .as_ref()
}

fn search_cursor_mac(
    key: &[u8; 32],
    request: &SearchRequestQuery,
    payload: &[u8],
) -> std::result::Result<Hmac<Sha256>, ()> {
    let binding = serde_json::to_vec(&(
        "newest",
        &request.query,
        request.pane_id,
        &request.pane_uuid,
        request.since,
        request.until,
        request.limit,
    ))
    .map_err(|_| ())?;
    let mut mac = Hmac::<Sha256>::new_from_slice(key).map_err(|_| ())?;
    mac.update(b"frankenterm.capture-search.cursor.v1\0");
    mac.update(&(binding.len() as u64).to_be_bytes());
    mac.update(&binding);
    mac.update(payload);
    Ok(mac)
}

fn encode_search_cursor(
    key: &[u8; 32],
    request: &SearchRequestQuery,
    cursor: &CaptureSearchCursor,
) -> std::result::Result<String, ()> {
    let payload = serde_json::to_vec(cursor).map_err(|_| ())?;
    let tag = search_cursor_mac(key, request, &payload)?
        .finalize()
        .into_bytes();
    let token = format!(
        "{SEARCH_CURSOR_PREFIX}:{}:{}",
        hex::encode(payload),
        hex::encode(tag)
    );
    if token.len() > SEARCH_CURSOR_MAX_BYTES {
        return Err(());
    }
    Ok(token)
}

fn decode_search_cursor(
    key: &[u8; 32],
    request: &SearchRequestQuery,
    token: &str,
) -> std::result::Result<CaptureSearchCursor, ()> {
    if token.len() > SEARCH_CURSOR_MAX_BYTES {
        return Err(());
    }
    let mut parts = token.split(':');
    if parts.next() != Some(SEARCH_CURSOR_PREFIX) {
        return Err(());
    }
    let payload = parts.next().ok_or(())?;
    let tag = parts.next().ok_or(())?;
    if payload.is_empty() || tag.len() != 64 || parts.next().is_some() {
        return Err(());
    }
    let payload = hex::decode(payload).map_err(|_| ())?;
    let tag = hex::decode(tag).map_err(|_| ())?;
    search_cursor_mac(key, request, &payload)?
        .verify_slice(&tag)
        .map_err(|_| ())?;
    serde_json::from_slice(&payload).map_err(|_| ())
}

fn invalid_search_cursor() -> Response {
    json_err(
        StatusCode::BAD_REQUEST,
        "invalid_search_cursor",
        "Search cursor is invalid for this request or the server restarted. Run the search again.",
    )
}

fn search_failure(error: crate::error::Error) -> Response {
    use crate::error::{Error, StorageError};
    match error {
        Error::Storage(StorageError::Database(message))
            if message == CAPTURE_SEARCH_CURSOR_EXPIRED =>
        {
            json_err(
                // 409 Conflict. The pinned fastapi revision has no CONFLICT constant.
                StatusCode::from_u16(409),
                "search_cursor_expired",
                "The capture database changed. Run the search again.",
            )
        }
        Error::Storage(StorageError::Database(message))
            if message == CAPTURE_SEARCH_CURSOR_INVALID =>
        {
            invalid_search_cursor()
        }
        Error::Storage(StorageError::FtsQueryError(_)) => json_err(
            StatusCode::BAD_REQUEST,
            "invalid_search_query",
            "The search query or options are invalid. Check the FTS query and try again.",
        ),
        _ => json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            "Search could not read retained capture. Retry the search or check storage health.",
        ),
    }
}

#[derive(Serialize)]
pub(super) struct SearchHit {
    pub(super) segment_id: i64,
    pub(super) pane_id: u64,
    /// Immutable capture provenance; absent for legacy unbound segments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) pane_uuid: Option<String>,
    pub(super) score: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) snippet: Option<String>,
    pub(super) captured_at: i64,
    pub(super) content_len: usize,
    pub(super) capture_cursor: String,
}

impl SearchHit {
    pub(super) fn from_result(
        hit: CaptureSearchResult,
        redactor: &Redactor,
    ) -> crate::error::Result<Self> {
        let CaptureSearchResult {
            result: r,
            cursor_epoch,
            pane_uuid,
        } = hit;
        if r.segment.id <= 0
            || cursor_epoch.len() != 32
            || !cursor_epoch
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || pane_uuid.as_deref().is_some_and(|uuid| {
                uuid.len() != 32
                    || !uuid
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
        {
            return Err(crate::error::StorageError::Database(
                "invalid capture search identity".to_string(),
            )
            .into());
        }
        let capture_cursor = format!(
            "delta-v2:{cursor_epoch}:pane:{}:{}",
            r.segment.pane_id,
            r.segment.id - 1
        );
        Ok(Self {
            segment_id: r.segment.id,
            pane_id: r.segment.pane_id,
            pane_uuid,
            score: r.score,
            snippet: r.snippet.map(|s| redactor.redact(&s)),
            captured_at: r.segment.captured_at,
            content_len: r.segment.content_len,
            capture_cursor,
        })
    }
}

pub(super) fn handle_search(
    req: &Request,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>> {
    let result = require_storage(req);
    let qs_raw = req.query().unwrap_or("").to_string();
    let qs = QueryString::parse(&qs_raw);
    let runtime_limits = request_runtime_limits(req);

    let request = match parse_search_request(&qs, runtime_limits) {
        Ok(request) => request,
        Err(response) => return Box::pin(async move { response }),
    };
    let options = SearchOptions {
        limit: Some(request.limit),
        pane_id: request.pane_id,
        pane_ids: None,
        zone_type: None,
        since: request.since,
        until: request.until,
        include_snippets: Some(true),
        include_highlights: Some(false),
        snippet_max_tokens: Some(64),
        highlight_prefix: None,
        highlight_suffix: None,
    };

    Box::pin(async move {
        let (storage, redactor) = match result {
            Ok(s) => s,
            Err(resp) => return resp,
        };
        // ft-xbnl0.2.3 tick 257: cx-first web search handler.
        let search_cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        if request.order == SearchOrder::Newest {
            let Some(key) = search_cursor_key() else {
                return json_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "search_cursor_unavailable",
                    "Search pagination is unavailable. Try relevance search or restart the server.",
                );
            };
            let cursor = match request.cursor.as_deref() {
                Some(token) => match decode_search_cursor(key, &request, token) {
                    Ok(cursor) => Some(cursor),
                    Err(()) => return invalid_search_cursor(),
                },
                None => None,
            };
            let page = match storage
                .search_captures_page_with_cx(
                    &search_cx,
                    &request.query,
                    options,
                    request.pane_uuid.as_deref(),
                    cursor,
                )
                .await
            {
                Ok(page) => page,
                Err(error) => return search_failure(error),
            };
            let page_cursor = match &request.cursor {
                // Echo the exact authenticated token for deterministic back
                // navigation, including a page shortened by retention.
                Some(token) => token.clone(),
                None => match encode_search_cursor(key, &request, &page.page_cursor) {
                    Ok(token) => token,
                    Err(()) => return Response::internal_error(),
                },
            };
            let next_cursor = match page
                .next_cursor
                .as_ref()
                .map(|cursor| encode_search_cursor(key, &request, cursor))
                .transpose()
            {
                Ok(cursor) => cursor,
                Err(()) => return Response::internal_error(),
            };
            let hits = match page
                .results
                .into_iter()
                .map(|hit| SearchHit::from_result(hit, &redactor))
                .collect::<crate::error::Result<Vec<_>>>()
            {
                Ok(hits) => hits,
                Err(error) => return search_failure(error),
            };
            return json_ok(PagedSearchResponse {
                total: hits.len(),
                results: hits,
                order: "newest",
                limit: request.limit,
                page_cursor,
                next_cursor,
            });
        }
        let hits = storage
            .search_captures_with_cx(
                &search_cx,
                &request.query,
                options,
                request.pane_uuid.as_deref(),
            )
            .await
            .and_then(|results| {
                results
                    .into_iter()
                    .map(|hit| SearchHit::from_result(hit, &redactor))
                    .collect::<crate::error::Result<Vec<_>>>()
            });
        match hits {
            Ok(hits) => {
                let total = hits.len();
                json_ok(SearchResponse {
                    results: hits,
                    total,
                })
            }
            Err(error) => search_failure(error),
        }
    })
}

// =============================================================================
// /bookmarks
// =============================================================================

#[derive(Serialize)]
pub(super) struct BookmarksResponse {
    pub(super) bookmarks: Vec<BookmarkView>,
    pub(super) total: usize,
}

#[derive(Serialize)]
pub(super) struct BookmarkView {
    pub(super) pane_id: u64,
    pub(super) alias: String,
    pub(super) tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) description: Option<String>,
    pub(super) created_at: i64,
    pub(super) updated_at: i64,
}

impl BookmarkView {
    pub(super) fn from_query(bookmark: ui_query::PaneBookmarkView, redactor: &Redactor) -> Self {
        Self {
            pane_id: bookmark.pane_id,
            alias: redactor.redact(&bookmark.alias),
            tags: bookmark
                .tags
                .iter()
                .map(|tag| redactor.redact(tag))
                .collect(),
            description: bookmark.description.map(|desc| redactor.redact(&desc)),
            created_at: bookmark.created_at,
            updated_at: bookmark.updated_at,
        }
    }
}

pub(super) fn handle_bookmarks(
    req: &Request,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>> {
    let result = require_storage(req);
    Box::pin(async move {
        let (storage, redactor) = match result {
            Ok(s) => s,
            Err(resp) => return resp,
        };
        match ui_query::list_pane_bookmarks(&storage).await {
            Ok(bookmarks) => {
                let total = bookmarks.len();
                let views: Vec<BookmarkView> = bookmarks
                    .into_iter()
                    .map(|bookmark| BookmarkView::from_query(bookmark, &redactor))
                    .collect();
                json_ok(BookmarksResponse {
                    bookmarks: views,
                    total,
                })
            }
            Err(e) => json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                format!("Failed to query bookmarks: {e}"),
            ),
        }
    })
}

// =============================================================================
// /ruleset-profile
// =============================================================================

#[derive(Serialize)]
pub(super) struct RulesetProfileResponse {
    pub(super) active_profile: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) active_last_applied_at: Option<u64>,
    pub(super) profiles: Vec<RulesetProfileView>,
    pub(super) total: usize,
}

#[derive(Serialize)]
pub(super) struct RulesetProfileView {
    pub(super) name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) last_applied_at: Option<u64>,
    pub(super) implicit: bool,
}

impl RulesetProfileView {
    pub(super) fn from_summary(
        summary: crate::rulesets::RulesetProfileSummary,
        redactor: &Redactor,
    ) -> Self {
        Self {
            name: summary.name,
            description: summary.description.map(|d| redactor.redact(&d)),
            path: summary.path.map(|p| redactor.redact(&p)),
            last_applied_at: summary.last_applied_at,
            implicit: summary.implicit,
        }
    }
}

pub(super) fn handle_ruleset_profile(
    req: &Request,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>> {
    let redactor = req
        .get_extension::<AppState>()
        .map(|s| Arc::clone(&s.redactor))
        .unwrap_or_else(|| Arc::new(Redactor::new()));
    Box::pin(async move {
        let config_path = crate::config::resolve_config_path(None);
        match ui_query::resolve_ruleset_profile_state(config_path.as_deref()) {
            Ok(state) => {
                let total = state.profiles.len();
                let profiles = state
                    .profiles
                    .into_iter()
                    .map(|profile| RulesetProfileView::from_summary(profile, &redactor))
                    .collect();
                json_ok(RulesetProfileResponse {
                    active_profile: state.active_profile,
                    active_last_applied_at: state.active_last_applied_at,
                    profiles,
                    total,
                })
            }
            Err(e) => json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "ruleset_profile_error",
                format!("Failed to resolve ruleset profile state: {e}"),
            ),
        }
    })
}

// =============================================================================
// /saved-searches
// =============================================================================

#[derive(Serialize)]
pub(super) struct SavedSearchesResponse {
    pub(super) saved_searches: Vec<SavedSearchView>,
    pub(super) total: usize,
}

#[derive(Serialize)]
pub(super) struct SavedSearchView {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) pane_id: Option<u64>,
    pub(super) limit: i64,
    pub(super) since_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) since_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) schedule_interval_ms: Option<i64>,
    pub(super) enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) last_run_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) last_result_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) last_error: Option<String>,
    pub(super) created_at: i64,
    pub(super) updated_at: i64,
}

impl SavedSearchView {
    pub(super) fn from_query(saved: ui_query::SavedSearchView, redactor: &Redactor) -> Self {
        Self {
            id: saved.id,
            name: redactor.redact(&saved.name),
            query: redactor.redact(&saved.query),
            pane_id: saved.pane_id,
            limit: saved.limit,
            since_mode: saved.since_mode,
            since_ms: saved.since_ms,
            schedule_interval_ms: saved.schedule_interval_ms,
            enabled: saved.enabled,
            last_run_at: saved.last_run_at,
            last_result_count: saved.last_result_count,
            last_error: saved.last_error.map(|e| redactor.redact(&e)),
            created_at: saved.created_at,
            updated_at: saved.updated_at,
        }
    }
}

pub(super) fn handle_saved_searches(
    req: &Request,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>> {
    let result = require_storage(req);
    Box::pin(async move {
        let (storage, redactor) = match result {
            Ok(s) => s,
            Err(resp) => return resp,
        };
        match ui_query::list_saved_searches(&storage).await {
            Ok(saved_searches) => {
                let total = saved_searches.len();
                let views = saved_searches
                    .into_iter()
                    .map(|saved| SavedSearchView::from_query(saved, &redactor))
                    .collect();
                json_ok(SavedSearchesResponse {
                    saved_searches: views,
                    total,
                })
            }
            Err(e) => json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                format!("Failed to query saved searches: {e}"),
            ),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rulesets::RulesetProfileSummary;
    use crate::storage::{
        EventAnnotations, PaneBookmarkRecord, SavedSearchRecord, SearchResult, Segment,
        StorageHandle, StoredEvent,
    };
    use crate::web_framework::{Method, ResponseBody};
    use serde_json::Value;
    use std::sync::Arc;

    fn run_async_test<F>(future: F)
    where
        F: std::future::Future<Output = ()>,
    {
        use crate::runtime_async::CompatRuntime;
        let runtime = crate::runtime_async::RuntimeBuilder::current_thread()
            .enable_all()
            .build()
            .expect("failed to build web handlers test runtime");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(future);
        }));
        crate::runtime_async::test_support::finish_test_runtime(runtime, result);
    }

    async fn temp_storage() -> (tempfile::TempDir, StorageHandle) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("ft.db");
        let storage = StorageHandle::new(&db_path.to_string_lossy())
            .await
            .expect("storage handle");
        (dir, storage)
    }

    fn make_request(path: &str, query: Option<&str>, storage: Option<StorageHandle>) -> Request {
        let mut req = Request::new(Method::Get, path);
        if let Some(query) = query {
            req.set_query(Some(query.to_string()));
        }
        req.insert_extension(super::super::middleware::AppState {
            storage,
            event_bus: None,
            redactor: Arc::new(Redactor::new()),
            runtime_limits: super::super::resolve_runtime_limits(None),
        });
        req
    }

    fn response_json(response: Response) -> Value {
        let (_, _, body) = response.into_parts();
        match body {
            ResponseBody::Bytes(bytes) => serde_json::from_slice(&bytes).expect("json body"),
            ResponseBody::Empty => panic!("expected JSON response body"),
            ResponseBody::Stream(_) => panic!("expected non-streaming response body"),
        }
    }

    fn sample_pane(pane_id: u64) -> PaneRecord {
        PaneRecord {
            pane_id,
            pane_uuid: Some(format!("pane-{pane_id}-uuid")),
            domain: "local".to_string(),
            window_id: Some(7),
            tab_id: Some(3),
            title: Some(format!("pane-{pane_id}")),
            cwd: Some(format!("/tmp/pane-{pane_id}")),
            tty_name: None,
            first_seen_at: 1_700_000_000_000,
            last_seen_at: 1_700_000_000_123,
            observed: true,
            ignore_reason: None,
            last_decision_at: Some(1_700_000_000_100),
        }
    }

    fn sample_event(pane_id: u64) -> StoredEvent {
        StoredEvent {
            id: 0,
            pane_id,
            rule_id: "claude_code.usage.reached".to_string(),
            agent_type: "claude_code".to_string(),
            event_type: "usage".to_string(),
            severity: "warning".to_string(),
            confidence: 0.91,
            extracted: Some(serde_json::json!({"remaining": 1})),
            matched_text: Some("usage warning".to_string()),
            segment_id: None,
            detected_at: 1_700_000_000_500,
            dedupe_key: Some("dedupe-1".to_string()),
            handled_at: None,
            handled_by_workflow_id: None,
            handled_status: None,
        }
    }

    fn sample_secret_event(pane_id: u64) -> StoredEvent {
        let mut event = sample_event(pane_id);
        let anthropic_key = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz12345678901234567890abcdef";
        event.extracted = Some(serde_json::json!({
            "context": {
                "api_key": format!("ANTHROPIC_API_KEY={anthropic_key}"),
                "nested": [
                    "benign",
                    format!("Authorization: Bearer {anthropic_key}")
                ]
            }
        }));
        event.matched_text = Some(format!("matched secret {anthropic_key}"));
        event
    }

    #[test]
    fn health_response_serializes_ok_and_version() {
        let response = health_response("storage_tail");
        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response);
        assert_eq!(json["ok"], true);
        assert_eq!(json["version"], VERSION);
        assert_eq!(json["event_source"], "storage_tail");
    }

    #[test]
    fn pane_view_from_record_maps_optional_fields() {
        let pane = PaneView::from_record(sample_pane(42), &Redactor::new());
        assert_eq!(pane.pane_id, 42);
        assert_eq!(pane.pane_uuid.as_deref(), Some("pane-42-uuid"));
        assert_eq!(pane.domain, "local");
        assert_eq!(pane.title.as_deref(), Some("pane-42"));
        assert_eq!(pane.cwd.as_deref(), Some("/tmp/pane-42"));
        assert_eq!(pane.window_id, Some(7));
        assert_eq!(pane.tab_id, Some(3));
    }

    #[test]
    fn event_annotations_view_from_stored_maps_labels_and_note() {
        let annotations = EventAnnotationsView::from_stored(
            EventAnnotations {
                triage_state: Some("needs_review".to_string()),
                triage_updated_at: Some(10),
                triage_updated_by: Some("agent".to_string()),
                note: Some("operator note".to_string()),
                note_updated_at: Some(20),
                note_updated_by: Some("agent".to_string()),
                labels: vec!["alpha".to_string(), "beta".to_string()],
            },
            &Redactor::new(),
        );
        assert_eq!(annotations.triage_state.as_deref(), Some("needs_review"));
        assert_eq!(annotations.note.as_deref(), Some("operator note"));
        assert_eq!(annotations.labels, vec!["alpha", "beta"]);
    }

    #[test]
    fn event_view_from_stored_carries_annotations_and_text() {
        let view = EventView::from_stored(
            sample_event(7),
            &Redactor::new(),
            Some(EventAnnotationsView {
                triage_state: Some("open".to_string()),
                note: None,
                labels: vec!["triage".to_string()],
            }),
        );
        assert_eq!(view.pane_id, 7);
        assert_eq!(view.rule_id, "claude_code.usage.reached");
        assert_eq!(view.matched_text.as_deref(), Some("usage warning"));
        assert_eq!(
            view.annotations.as_ref().map(|a| a.labels.clone()),
            Some(vec!["triage".to_string()])
        );
    }

    #[test]
    fn search_hit_from_result_uses_segment_metadata() {
        let hit = SearchHit::from_result(
            CaptureSearchResult {
                cursor_epoch: "0123456789abcdef0123456789abcdef".to_string(),
                pane_uuid: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
                result: SearchResult {
                    segment: Segment {
                        id: 9,
                        pane_id: 4,
                        seq: 2,
                        content: "needle in haystack".to_string(),
                        content_len: 18,
                        content_hash: None,
                        captured_at: 1_700_000_000_777,
                    },
                    snippet: Some("needle".to_string()),
                    highlight: None,
                    score: 0.42,
                },
            },
            &Redactor::new(),
        )
        .unwrap();
        assert_eq!(hit.segment_id, 9);
        assert_eq!(hit.pane_id, 4);
        assert_eq!(
            hit.pane_uuid.as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(hit.snippet.as_deref(), Some("needle"));
        assert_eq!(hit.content_len, 18);
        assert_eq!(
            hit.capture_cursor,
            "delta-v2:0123456789abcdef0123456789abcdef:pane:4:8"
        );
        assert!((hit.score - 0.42).abs() <= f64::EPSILON);
    }

    #[test]
    fn search_hit_refuses_unbound_or_nonpositive_capture_identity() {
        for (id, epoch, pane_uuid) in [
            (i64::MIN, "0123456789abcdef0123456789abcdef", None),
            (0, "0123456789abcdef0123456789abcdef", None),
            (1, "", None),
            (1, "0123456789ABCDEF0123456789ABCDEF", None),
            (1, "0123456789abcdef0123456789abcdef\0", None),
            (1, "0123456789abcdef0123456789abcdef", Some("")),
            (
                1,
                "0123456789abcdef0123456789abcdef",
                Some("0123456789ABCDEF0123456789ABCDEF"),
            ),
        ] {
            let hit = CaptureSearchResult {
                cursor_epoch: epoch.to_string(),
                pane_uuid: pane_uuid.map(str::to_string),
                result: SearchResult {
                    segment: Segment {
                        id,
                        pane_id: 7,
                        seq: 0,
                        content: String::new(),
                        content_len: 0,
                        content_hash: None,
                        captured_at: 1000,
                    },
                    snippet: None,
                    highlight: None,
                    score: 0.0,
                },
            };
            assert!(SearchHit::from_result(hit, &Redactor::new()).is_err());
        }
    }

    #[test]
    fn bookmark_view_from_query_maps_fields() {
        let view = BookmarkView::from_query(
            crate::ui_query::PaneBookmarkView {
                pane_id: 11,
                alias: "ops".to_string(),
                tags: vec!["prod".to_string(), "ssh".to_string()],
                description: Some("primary pane".to_string()),
                created_at: 100,
                updated_at: 200,
            },
            &Redactor::new(),
        );
        assert_eq!(view.pane_id, 11);
        assert_eq!(view.alias, "ops");
        assert_eq!(view.tags, vec!["prod", "ssh"]);
        assert_eq!(view.description.as_deref(), Some("primary pane"));
        assert_eq!(view.created_at, 100);
        assert_eq!(view.updated_at, 200);
    }

    #[test]
    fn ruleset_profile_view_from_summary_maps_fields() {
        let view = RulesetProfileView::from_summary(
            RulesetProfileSummary {
                name: "default".to_string(),
                description: Some("Default profile".to_string()),
                path: Some("/tmp/rulesets/default.toml".to_string()),
                last_applied_at: Some(123),
                implicit: false,
            },
            &Redactor::new(),
        );
        assert_eq!(view.name, "default");
        assert_eq!(view.description.as_deref(), Some("Default profile"));
        assert_eq!(view.path.as_deref(), Some("/tmp/rulesets/default.toml"));
        assert_eq!(view.last_applied_at, Some(123));
        assert!(!view.implicit);
    }

    #[test]
    fn saved_search_view_from_query_maps_fields() {
        let view = SavedSearchView::from_query(
            crate::ui_query::SavedSearchView {
                id: "ss-1".to_string(),
                name: "Failures".to_string(),
                query: "error".to_string(),
                pane_id: Some(5),
                limit: 25,
                since_mode: "last_run".to_string(),
                since_ms: None,
                schedule_interval_ms: Some(60_000),
                enabled: true,
                last_run_at: Some(200),
                last_result_count: Some(3),
                last_error: Some("boom".to_string()),
                created_at: 100,
                updated_at: 200,
            },
            &Redactor::new(),
        );
        assert_eq!(view.id, "ss-1");
        assert_eq!(view.name, "Failures");
        assert_eq!(view.query, "error");
        assert_eq!(view.pane_id, Some(5));
        assert_eq!(view.schedule_interval_ms, Some(60_000));
        assert_eq!(view.last_error.as_deref(), Some("boom"));
    }

    #[test]
    fn handle_panes_without_state_returns_internal_error() {
        run_async_test(async {
            let req = Request::new(Method::Get, "/panes");
            let cx = crate::cx::for_testing();
            let response = handle_panes(&cx, &req).await;
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let json = response_json(response);
            assert_eq!(json["ok"], false);
            assert_eq!(json["error_code"], "internal_error");
        });
    }

    #[test]
    fn handle_search_without_query_returns_bad_request() {
        run_async_test(async {
            let req = Request::new(Method::Get, "/search");
            let response = handle_search(&req).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let json = response_json(response);
            assert_eq!(json["ok"], false);
            assert_eq!(json["error_code"], "missing_query");
        });
    }

    #[test]
    fn handle_panes_with_storage_returns_serialized_panes() {
        run_async_test(async {
            let (_dir, storage) = temp_storage().await;
            storage
                .upsert_pane(sample_pane(21))
                .await
                .expect("upsert pane");

            let req = make_request("/panes", None, Some(storage.clone()));
            let cx = crate::cx::for_testing();
            let response = handle_panes(&cx, &req).await;
            assert_eq!(response.status(), StatusCode::OK);

            let json = response_json(response);
            assert_eq!(json["ok"], true);
            assert_eq!(json["data"]["total"], 1);
            assert_eq!(json["data"]["returned"], 1);
            assert_eq!(json["data"]["omitted"], 0);
            assert_eq!(json["data"]["truncated"], false);
            assert_eq!(json["data"]["limit"], PANE_INVENTORY_MAX_ROWS);
            assert_eq!(
                json["data"]["max_response_bytes"],
                PANE_INVENTORY_MAX_RESPONSE_BYTES
            );
            assert_eq!(json["data"]["order"], "last_seen_desc_pane_id_desc");
            assert_eq!(json["data"]["source"], "capture_inventory");
            assert_eq!(json["data"]["panes"][0]["pane_id"], 21);
            assert_eq!(json["data"]["panes"][0]["cwd"], "/tmp/pane-21");

            storage.shutdown().await.expect("shutdown storage");
        });
    }

    #[test]
    fn handle_panes_reports_omitted_records_instead_of_an_empty_inventory() {
        run_async_test(async {
            let (_dir, storage) = temp_storage().await;
            let mut pane = sample_pane(1);
            pane.title = Some("x".repeat(crate::storage::PANE_INVENTORY_MAX_ROW_BYTES + 1));
            storage
                .upsert_pane(pane)
                .await
                .expect("upsert oversized pane");
            let req = make_request("/panes", None, Some(storage.clone()));
            let cx = crate::cx::for_testing();
            let response = handle_panes(&cx, &req).await;
            assert_eq!(response.status(), StatusCode::OK);
            let json = response_json(response);
            assert_eq!(json["data"]["total"], 1);
            assert_eq!(json["data"]["returned"], 0);
            assert_eq!(json["data"]["omitted"], 1);
            assert_eq!(json["data"]["truncated"], true);
            assert_eq!(json["data"]["panes"], serde_json::json!([]));
            storage.shutdown().await.expect("shutdown storage");
        });
    }

    #[test]
    fn remote_inventory_requires_a_binding_for_the_advertised_lifetime() {
        run_async_test(async {
            use crate::storage::DistributedCaptureIdentity;

            let (_dir, storage) = temp_storage().await;
            let cx = crate::cx::for_testing();
            let id = (1_u64 << 62) + 7;
            let raw_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
            let raw_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
            let mut pane = sample_pane(id);
            pane.domain = "distributed:build:local".to_string();
            pane.pane_uuid = Some(format!("distributed:build:7:{raw_b}"));
            storage.upsert_pane(pane).await.unwrap();
            let a = DistributedCaptureIdentity::new("build", 7, raw_a).unwrap();
            let b = DistributedCaptureIdentity::new("build", 7, raw_b).unwrap();
            let req = make_request("/panes", None, Some(storage.clone()));

            for (source, expected) in [
                (None, None),
                (Some(a.clone()), None),
                (Some(b.clone()), Some(b.as_str())),
                (Some(a), Some(b.as_str())),
            ] {
                storage
                    .append_distributed_segment_with_cx(&cx, id, "output", None, source)
                    .await
                    .unwrap();
                let json = response_json(handle_panes(&cx, &req).await);
                let row = &json["data"]["panes"][0];
                assert_eq!(row["pane_id"].as_u64(), Some(id));
                assert_eq!(row["capture_uuid"].as_str(), expected);
                assert_eq!(row["pane_uuid"], format!("distributed:build:7:{raw_b}"));
            }
            storage.shutdown().await.unwrap();
        });
    }

    #[test]
    fn pane_inventory_bounds_escaped_json_including_the_success_envelope() {
        let count = crate::storage::PANE_INVENTORY_MAX_METADATA_BYTES
            / crate::storage::PANE_INVENTORY_MAX_ROW_BYTES;
        let title = "\u{0001}".repeat(crate::storage::PANE_INVENTORY_MAX_ROW_BYTES - 5);
        let panes = (0..count)
            .map(|id| PaneRecord {
                pane_id: id as u64,
                pane_uuid: None,
                domain: "local".to_string(),
                window_id: None,
                tab_id: None,
                title: Some(title.clone()),
                cwd: None,
                tty_name: None,
                first_seen_at: 1,
                last_seen_at: 1,
                observed: false,
                ignore_reason: None,
                last_decision_at: None,
            })
            .collect();
        let response = pane_inventory_response(
            &crate::cx::for_testing(),
            PaneInventory {
                distributed_capture_uuids: Default::default(),
                panes,
                total: count,
            },
            &Redactor::new(),
        );
        assert_eq!(response.status(), StatusCode::OK);
        let (_, _, ResponseBody::Bytes(body)) = response.into_parts() else {
            panic!("expected bounded JSON bytes");
        };
        assert!(body.len() <= PANE_INVENTORY_MAX_RESPONSE_BYTES);
        let json: Value = serde_json::from_slice(&body).expect("valid response JSON");
        let rows = json["data"]["panes"].as_array().expect("pane array");
        assert!(!rows.is_empty());
        assert!(
            rows.len() < count,
            "JSON escaping must consume the byte budget"
        );
        assert_eq!(json["data"]["total"], count);
        assert_eq!(json["data"]["returned"], rows.len());
        assert_eq!(json["data"]["omitted"], count - rows.len());
        assert_eq!(json["data"]["truncated"], true);
        assert!(
            rows.iter()
                .all(|row| row["title"].as_str() == Some(title.as_str()))
        );
    }

    #[test]
    fn handle_panes_propagates_request_cancellation() {
        run_async_test(async {
            let (_dir, storage) = temp_storage().await;
            storage
                .upsert_pane(sample_pane(1))
                .await
                .expect("upsert pane");
            let req = make_request("/panes", None, Some(storage.clone()));
            let cx = crate::cx::for_testing();
            cx.cancel_with(crate::outcome::CancelKind::User, Some("inventory test"));
            let response = handle_panes(&cx, &req).await;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let json = response_json(response);
            assert_eq!(json["ok"], false);
            assert_eq!(json["error_code"], "request_cancelled");
            assert!(json.get("data").is_none());
            storage.shutdown().await.expect("shutdown storage");
        });
    }

    #[test]
    fn handle_events_with_storage_returns_annotations() {
        run_async_test(async {
            let (_dir, storage) = temp_storage().await;
            storage
                .upsert_pane(sample_pane(8))
                .await
                .expect("upsert pane");
            let event_id = storage
                .record_event(sample_event(8))
                .await
                .expect("record event");
            storage
                .set_event_triage_state(
                    event_id,
                    Some("needs_review".to_string()),
                    Some("tester".to_string()),
                )
                .await
                .expect("triage state");
            storage
                .set_event_note(
                    event_id,
                    Some("operator note".to_string()),
                    Some("tester".to_string()),
                )
                .await
                .expect("event note");
            storage
                .add_event_label(event_id, "urgent".to_string(), Some("tester".to_string()))
                .await
                .expect("event label");

            let mut older = sample_event(8);
            older.dedupe_key = Some("second-detection".to_string());
            older.detected_at -= 1;
            let older_id = storage
                .record_event(older)
                .await
                .expect("record older event");
            storage
                .set_event_note(older_id, Some("earlier note".into()), None)
                .await
                .expect("annotate older event");

            let req = make_request(
                "/events",
                Some("pane_id=8&since=oops&until=nah&unhandled=yes"),
                Some(storage.clone()),
            );
            let response = handle_events(&req).await;
            assert_eq!(response.status(), StatusCode::OK);

            let json = response_json(response);
            assert_eq!(json["data"]["total"], 2);
            assert!(
                json["data"]["observed_at"]
                    .as_i64()
                    .is_some_and(|ms| ms > 0)
            );
            let epoch = storage
                .get_event_retention_snapshot()
                .await
                .expect("event cursor authority")
                .cursor_epoch;
            for (row, id) in json["data"]["events"]
                .as_array()
                .unwrap()
                .iter()
                .zip([event_id, older_id])
            {
                assert_eq!(row["event_cursor"], format!("event-v1:{epoch}:pane:8:{id}"));
                assert!(row.get("pane_uuid").is_none());
            }
            assert_eq!(json["data"]["events"][1]["id"], older_id);
            assert_eq!(
                json["data"]["events"][1]["annotations"]["note"],
                "earlier note"
            );
            assert_eq!(
                json["data"]["events"][1]["annotations"]["labels"],
                serde_json::json!([])
            );
            assert_eq!(json["data"]["events"][0]["pane_id"], 8);
            assert_eq!(
                json["data"]["events"][0]["annotations"]["triage_state"],
                "needs_review"
            );
            assert_eq!(
                json["data"]["events"][0]["annotations"]["note"],
                "operator note"
            );
            assert_eq!(
                json["data"]["events"][0]["annotations"]["labels"][0],
                "urgent"
            );

            storage.shutdown().await.expect("shutdown storage");
        });
    }

    #[test]
    fn event_and_search_reads_keep_exact_pane_scope() {
        run_async_test(async {
            let (_dir, storage) = temp_storage().await;
            for pane_id in [7, 8] {
                storage
                    .upsert_pane(sample_pane(pane_id))
                    .await
                    .expect("upsert pane");
                // Event dedupe keys are unique across panes, so each pane's
                // event needs its own key or the second is deduplicated away.
                let mut event = sample_event(pane_id);
                event.dedupe_key = Some(format!("dedupe-pane-{pane_id}"));
                let outcome = storage
                    .record_event_outcome(event)
                    .await
                    .expect("record event");
                assert!(
                    outcome.was_inserted(),
                    "pane {pane_id} event must be stored"
                );
                storage
                    .append_segment(pane_id, "needle in both panes", None)
                    .await
                    .expect("append segment");
            }

            for (scope, expected) in [
                ("", vec![7, 8]),
                ("&pane_id=7", vec![7]),
                ("&%70ane_id=%37", vec![7]),
                ("&pane%5Fid=%38", vec![8]),
            ] {
                let query = format!("q=needle{scope}");
                let events_req = make_request("/events", Some(&query), Some(storage.clone()));
                let search_req = make_request("/search", Some(&query), Some(storage.clone()));
                for (response, key) in [
                    (handle_events(&events_req).await, "events"),
                    (handle_search(&search_req).await, "results"),
                ] {
                    assert_eq!(response.status(), StatusCode::OK);
                    let json = response_json(response);
                    let mut panes: Vec<u64> = json["data"][key]
                        .as_array()
                        .expect("result array")
                        .iter()
                        .map(|row| row["pane_id"].as_u64().expect("pane id"))
                        .collect();
                    panes.sort_unstable();
                    assert_eq!(panes, expected, "{key}: {scope:?}");
                }
            }

            for (query, search_error) in [
                ("pane_id=oops", "invalid_pane_id"),
                ("pane_id=7&pane_id=8", "duplicate_search_parameter"),
            ] {
                let query = format!("q=needle&{query}");
                let events_req = make_request("/events", Some(&query), Some(storage.clone()));
                let search_req = make_request("/search", Some(&query), Some(storage.clone()));
                for (response, code) in [
                    (handle_events(&events_req).await, "invalid_pane_id"),
                    (handle_search(&search_req).await, search_error),
                ] {
                    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                    let json = response_json(response);
                    assert_eq!(json["error_code"], code);
                    assert!(json.get("data").is_none());
                }
            }
            storage.shutdown().await.expect("shutdown storage");
        });
    }

    #[test]
    fn event_capture_requires_the_selected_cursor_scope_and_capture_identity() {
        run_async_test(async {
            let (_dir, storage) = temp_storage().await;
            let epoch = "acbd1234acbd1234acbd1234acbd1234";
            let uuid = "0123456789abcdef0123456789abcdef";
            for query in [
                format!("pane_id=7&pane_uuid={uuid}"),
                format!("cursor=event-v1:{epoch}:all:1&pane_uuid={uuid}"),
                format!("cursor=event-v1:{epoch}:pane:8:1&pane_id=7&pane_uuid={uuid}"),
                format!("cursor=event-v1:{epoch}:all:0&pane_id=7&pane_uuid={uuid}"),
                format!("cursor=event-v1:{epoch}:all:1&pane_id=7&pane_uuid=missing"),
            ] {
                let request = make_request("/events/capture", Some(&query), Some(storage.clone()));
                let response = handle_event_capture(&request).await;
                assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
                assert_eq!(
                    response_json(response)["error_code"],
                    "invalid_event_capture"
                );
            }

            // Both event feed scopes are valid selections. An unavailable
            // capture is a lookup miss, including URLSearchParams-encoded cursors.
            for scope in ["all", "pane%3A7"] {
                let query =
                    format!("cursor=event-v1%3A{epoch}%3A{scope}%3A1&pane_id=7&pane_uuid={uuid}");
                let request = make_request("/events/capture", Some(&query), Some(storage.clone()));
                let response = handle_event_capture(&request).await;
                assert_eq!(response.status(), StatusCode::NOT_FOUND, "{query}");
                let body = response_json(response);
                assert_eq!(body["error_code"], "capture_unavailable");
                assert!(body.get("data").is_none());
            }
            storage.shutdown().await.expect("shutdown storage");
        });
    }

    #[test]
    fn handle_events_redacts_extracted_json_and_matched_text_ft_u2h8z() {
        run_async_test(async {
            let (_dir, storage) = temp_storage().await;
            storage
                .upsert_pane(sample_pane(9))
                .await
                .expect("upsert pane");
            storage
                .record_event(sample_secret_event(9))
                .await
                .expect("record event");

            let req = make_request("/events", Some("pane_id=9"), Some(storage.clone()));
            let response = handle_events(&req).await;
            assert_eq!(response.status(), StatusCode::OK);

            let json = response_json(response);
            let event = &json["data"]["events"][0];
            let rendered_extracted =
                serde_json::to_string(&event["extracted"]).expect("serialize extracted");
            assert!(
                !rendered_extracted.contains("sk-ant-api03-"),
                "extracted JSON leaked secret: {rendered_extracted}"
            );
            assert!(
                rendered_extracted.contains("[REDACTED]"),
                "extracted JSON should contain redaction marker: {rendered_extracted}"
            );

            let matched_text = event["matched_text"]
                .as_str()
                .expect("matched_text should serialize as string");
            assert!(
                !matched_text.contains("sk-ant-api03-"),
                "matched_text leaked secret: {matched_text}"
            );
            assert!(matched_text.contains("[REDACTED]"));

            storage.shutdown().await.expect("shutdown storage");
        });
    }

    #[test]
    fn handle_search_with_storage_returns_search_hits() {
        run_async_test(async {
            let (_dir, storage) = temp_storage().await;
            storage
                .upsert_pane(sample_pane(5))
                .await
                .expect("upsert pane");
            storage
                .append_segment(5, "needle in haystack", None)
                .await
                .expect("append segment");

            let req = make_request("/search", Some("q=needle"), Some(storage.clone()));
            let response = handle_search(&req).await;
            assert_eq!(response.status(), StatusCode::OK);

            let json = response_json(response);
            assert_eq!(json["data"]["total"], 1);
            assert_eq!(json["data"]["results"][0]["pane_id"], 5);
            assert_eq!(json["data"]["results"][0]["content_len"], 18);
            assert!(json["data"]["results"][0].get("pane_uuid").is_none());

            storage.shutdown().await.expect("shutdown storage");
        });
    }

    #[test]
    fn handle_search_rejects_invalid_capture_scope_before_accessing_storage() {
        run_async_test(async {
            for query in [
                "q=needle&pane_uuid=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "q=needle&pane_id=5&pane_uuid=",
                "q=needle&pane_id=5&pane_uuid=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                "q=needle&pane_id=5&pane_uuid=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&%70%61%6e%65%5f%75%75%69%64=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            ] {
                let response = handle_search(&make_request("/search", Some(query), None)).await;
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                assert_eq!(response_json(response)["ok"], false);
            }
        });
    }

    #[test]
    fn handle_search_preserves_capture_lifetimes_when_pane_numbers_are_recycled() {
        run_async_test(async {
            let (_dir, storage) = temp_storage().await;
            let old_uuid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
            let new_uuid = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
            let unknown_uuid = "cccccccccccccccccccccccccccccccc";
            let mut pane = sample_pane(5);
            pane.pane_uuid = Some(old_uuid.to_string());
            storage.upsert_pane(pane.clone()).await.unwrap();
            let mut old_segments = Vec::new();
            for index in 0..3 {
                old_segments.push(
                    storage
                        .append_segment(5, &format!("needle original lifetime {index}"), None)
                        .await
                        .unwrap(),
                );
            }
            pane.pane_uuid = Some(new_uuid.to_string());
            storage.upsert_pane(pane).await.unwrap();
            let replacement = storage
                .append_segment(5, "needle replacement lifetime", None)
                .await
                .unwrap();
            let legacy = storage
                .append_segment(5, "needle legacy without capture provenance", None)
                .await
                .unwrap();

            // Retained provenance is immutable and independent of the live
            // pane row, which now describes only the replacement producer.
            let db = rusqlite::Connection::open(storage.db_path()).unwrap();
            for uuid in [old_uuid, new_uuid] {
                db.execute(
                    "INSERT INTO pane_capture_bindings (capture_uuid, pane_id, created_at)
                     VALUES (?1, 5, 1000)",
                    rusqlite::params![uuid],
                )
                .unwrap();
            }
            for (id, uuid) in old_segments
                .iter()
                .map(|segment| (segment.id, old_uuid))
                .chain(std::iter::once((replacement.id, new_uuid)))
            {
                db.execute(
                    "INSERT INTO output_segment_captures (segment_id, capture_uuid)
                     VALUES (?1, ?2)",
                    rusqlite::params![id, uuid],
                )
                .unwrap();
            }
            drop(db);

            for order in ["relevance", "newest"] {
                for (uuid, mut expected) in [
                    (
                        old_uuid,
                        old_segments
                            .iter()
                            .map(|segment| segment.id)
                            .collect::<Vec<_>>(),
                    ),
                    (new_uuid, vec![replacement.id]),
                    (unknown_uuid, Vec::new()),
                ] {
                    let query = format!("q=needle&pane_id=5&pane_uuid={uuid}&order={order}");
                    let response = handle_search(&make_request(
                        "/search",
                        Some(&query),
                        Some(storage.clone()),
                    ))
                    .await;
                    assert_eq!(response.status(), StatusCode::OK);
                    let body = response_json(response);
                    let hits = body["data"]["results"].as_array().unwrap();
                    let mut actual = Vec::new();
                    for hit in hits {
                        assert_eq!(hit["pane_id"], 5);
                        assert_eq!(hit["pane_uuid"], uuid);
                        actual.push(hit["segment_id"].as_i64().unwrap());
                    }
                    actual.sort_unstable();
                    expected.sort_unstable();
                    assert_eq!(actual, expected);
                }

                let query = format!("q=needle&pane_id=5&order={order}");
                let unscoped = response_json(
                    handle_search(&make_request(
                        "/search",
                        Some(&query),
                        Some(storage.clone()),
                    ))
                    .await,
                );
                let hits = unscoped["data"]["results"].as_array().unwrap();
                assert_eq!(hits.len(), 5);
                for hit in hits {
                    let id = hit["segment_id"].as_i64().unwrap();
                    if id == legacy.id {
                        assert!(hit.get("pane_uuid").is_none());
                    } else if id == replacement.id {
                        assert_eq!(hit["pane_uuid"], new_uuid);
                    } else {
                        assert!(old_segments.iter().any(|segment| segment.id == id));
                        assert_eq!(hit["pane_uuid"], old_uuid);
                    }
                }
            }

            let base = format!("q=needle&pane_id=5&pane_uuid={old_uuid}&order=newest&limit=1");
            let first = response_json(
                handle_search(&make_request("/search", Some(&base), Some(storage.clone()))).await,
            );
            assert_eq!(first["ok"], true);
            let cursor = first["data"]["next_cursor"].as_str().unwrap();
            for switched in [
                format!(
                    "q=needle&pane_id=5&pane_uuid={new_uuid}&order=newest&limit=1&cursor={cursor}"
                ),
                format!("q=needle&pane_id=5&order=newest&limit=1&cursor={cursor}"),
            ] {
                let response = handle_search(&make_request(
                    "/search",
                    Some(&switched),
                    Some(storage.clone()),
                ))
                .await;
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                assert_eq!(
                    response_json(response)["error_code"],
                    "invalid_search_cursor"
                );
            }
            let query = format!("{base}&cursor={cursor}");
            let continued = response_json(
                handle_search(&make_request(
                    "/search",
                    Some(&query),
                    Some(storage.clone()),
                ))
                .await,
            );
            assert_eq!(continued["ok"], true);
            assert_eq!(continued["data"]["results"][0]["pane_uuid"], old_uuid);
            assert_ne!(
                continued["data"]["results"][0]["segment_id"],
                first["data"]["results"][0]["segment_id"]
            );
            storage.shutdown().await.unwrap();
        });
    }

    fn paging_request_for_test(query: &str) -> SearchRequestQuery {
        parse_search_request(
            &QueryString::parse(query),
            super::super::resolve_runtime_limits(None),
        )
        .unwrap_or_else(|_| panic!("valid search request"))
    }

    #[test]
    fn search_cursor_authenticates_position_and_every_effective_filter() {
        let key = [7_u8; 32];
        let request = paging_request_for_test(
            "q=private-needle&order=newest&pane_id=5&since=10&until=99&limit=2",
        );
        let cursor = CaptureSearchCursor {
            cursor_epoch: "0123456789abcdef0123456789abcdef".to_string(),
            max_segment_id: i64::MAX,
            before: Some(crate::storage::CaptureSearchPosition {
                captured_at: 88,
                segment_id: i64::MAX - 1,
            }),
        };
        let token = encode_search_cursor(&key, &request, &cursor).unwrap();
        assert!(token.len() <= SEARCH_CURSOR_MAX_BYTES);
        assert_eq!(decode_search_cursor(&key, &request, &token), Ok(cursor));
        let payload = hex::decode(token.split(':').nth(1).unwrap()).unwrap();
        assert!(
            !String::from_utf8(payload)
                .unwrap()
                .contains("private-needle")
        );
        for changed in [
            "q=other&order=newest&pane_id=5&since=10&until=99&limit=2",
            "q=private-needle&order=newest&pane_id=6&since=10&until=99&limit=2",
            "q=private-needle&order=newest&since=10&until=99&limit=2",
            "q=private-needle&order=newest&pane_id=5&since=11&until=99&limit=2",
            "q=private-needle&order=newest&pane_id=5&since=10&until=98&limit=2",
            "q=private-needle&order=newest&pane_id=5&since=10&until=99&limit=3",
            "q=private-needle&order=newest&pane_id=5&pane_uuid=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&since=10&until=99&limit=2",
        ] {
            assert!(
                decode_search_cursor(&key, &paging_request_for_test(changed), &token).is_err(),
                "cursor must be bound to every effective query option"
            );
        }
        assert!(decode_search_cursor(&[8_u8; 32], &request, &token).is_err());
        let mut tampered = token.clone();
        let last = if token.ends_with('0') { "1" } else { "0" };
        tampered.replace_range(tampered.len() - 1.., last);
        for invalid in [
            String::new(),
            tampered,
            format!("{token}:extra"),
            "x".repeat(SEARCH_CURSOR_MAX_BYTES + 1),
            format!("search-v1:gg:{}", "0".repeat(64)),
        ] {
            assert!(decode_search_cursor(&key, &request, &invalid).is_err());
        }
    }

    #[test]
    fn paged_search_errors_never_disclose_storage_or_query_text() {
        use crate::error::{Error, StorageError};
        for error in [
            StorageError::Database("private-query-marker".to_string()),
            StorageError::FtsQueryError("private-query-marker".to_string()),
        ] {
            let response = response_json(search_failure(Error::Storage(error)));
            assert_eq!(response["ok"], false);
            assert!(!response.to_string().contains("private-query-marker"));
        }
    }

    #[test]
    fn handle_newest_search_pages_retained_history_without_admitting_later_appends() {
        run_async_test(async {
            let (_dir, storage) = temp_storage().await;
            storage.upsert_pane(sample_pane(5)).await.unwrap();
            storage.upsert_pane(sample_pane(6)).await.unwrap();
            let mut original = Vec::new();
            for index in 0..5 {
                original.push(
                    storage
                        .append_segment(5, &format!("needle match {index}"), None)
                        .await
                        .unwrap(),
                );
            }
            storage
                .append_segment(6, "needle outside the requested pane", None)
                .await
                .unwrap();
            original.sort_by_key(|segment| std::cmp::Reverse((segment.captured_at, segment.id)));
            let expected: Vec<i64> = original.iter().map(|segment| segment.id).collect();
            let base = "q=needle&pane_id=5&order=newest&limit=2";
            let first = response_json(
                handle_search(&make_request("/search", Some(base), Some(storage.clone()))).await,
            );
            assert_eq!(first["ok"], true);
            assert_eq!(first["data"]["order"], "newest");
            assert_eq!(first["data"]["limit"], 2);
            assert_eq!(first["data"]["total"], 2);
            let first_cursor = first["data"]["page_cursor"].as_str().unwrap().to_string();
            let late = storage
                .append_segment(5, "needle arrived after the search began", None)
                .await
                .unwrap();
            let mut page = first;
            let mut found = Vec::new();
            let mut page_count = 0;
            loop {
                page_count += 1;
                assert!(page_count <= 3, "pagination must make progress");
                for hit in page["data"]["results"].as_array().unwrap() {
                    assert_eq!(hit["pane_id"], 5);
                    found.push(hit["segment_id"].as_i64().unwrap());
                }
                let Some(cursor) = page["data"]["next_cursor"].as_str() else {
                    break;
                };
                let query = format!("{base}&cursor={cursor}");
                let next = response_json(
                    handle_search(&make_request(
                        "/search",
                        Some(&query),
                        Some(storage.clone()),
                    ))
                    .await,
                );
                assert_eq!(next["ok"], true);
                assert_eq!(next["data"]["page_cursor"], cursor);
                page = next;
            }
            assert_eq!(found, expected);
            assert!(!found.contains(&late.id));

            // Going back uses the original horizon even after a new capture.
            let back_query = format!("{base}&cursor={first_cursor}");
            let back = response_json(
                handle_search(&make_request(
                    "/search",
                    Some(&back_query),
                    Some(storage.clone()),
                ))
                .await,
            );
            assert_eq!(back["data"]["results"][0]["segment_id"], expected[0]);
            assert_eq!(back["data"]["page_cursor"], first_cursor);

            let wrong_scope =
                format!("q=needle&pane_id=6&order=newest&limit=2&cursor={first_cursor}");
            let denied = handle_search(&make_request(
                "/search",
                Some(&wrong_scope),
                Some(storage.clone()),
            ))
            .await;
            assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
            assert_eq!(response_json(denied)["error_code"], "invalid_search_cursor");
            storage.shutdown().await.unwrap();
        });
    }

    #[test]
    fn handle_newest_search_binds_empty_pages_to_the_database_epoch() {
        run_async_test(async {
            let (_first_dir, storage) = temp_storage().await;
            let (_second_dir, replacement) = temp_storage().await;
            let base = "q=absent&order=newest&limit=2";
            let first = response_json(
                handle_search(&make_request("/search", Some(base), Some(storage.clone()))).await,
            );
            assert_eq!(first["ok"], true);
            assert_eq!(first["data"]["total"], 0);
            assert!(first["data"]["next_cursor"].is_null());
            let cursor = first["data"]["page_cursor"].as_str().unwrap();
            let query = format!("{base}&cursor={cursor}");
            let replay = handle_search(&make_request(
                "/search",
                Some(&query),
                Some(replacement.clone()),
            ))
            .await;
            assert_eq!(replay.status(), StatusCode::from_u16(409));
            assert_eq!(response_json(replay)["error_code"], "search_cursor_expired");
            storage.shutdown().await.unwrap();
            replacement.shutdown().await.unwrap();
        });
    }

    #[test]
    fn handle_bookmarks_with_storage_returns_serialized_bookmarks() {
        run_async_test(async {
            let (_dir, storage) = temp_storage().await;
            storage
                .upsert_pane(sample_pane(3))
                .await
                .expect("upsert pane");
            storage
                .insert_pane_bookmark(PaneBookmarkRecord {
                    id: 0,
                    pane_id: 3,
                    alias: "ops".to_string(),
                    tags: Some(vec!["prod".to_string(), "ssh".to_string()]),
                    description: Some("primary".to_string()),
                    created_at: 10,
                    updated_at: 20,
                })
                .await
                .expect("insert bookmark");

            let req = make_request("/bookmarks", None, Some(storage.clone()));
            let response = handle_bookmarks(&req).await;
            assert_eq!(response.status(), StatusCode::OK);

            let json = response_json(response);
            assert_eq!(json["data"]["total"], 1);
            assert_eq!(json["data"]["bookmarks"][0]["alias"], "ops");
            assert_eq!(json["data"]["bookmarks"][0]["tags"][0], "prod");
            assert_eq!(json["data"]["bookmarks"][0]["description"], "primary");

            storage.shutdown().await.expect("shutdown storage");
        });
    }

    #[test]
    fn handle_saved_searches_with_storage_returns_serialized_saved_searches() {
        run_async_test(async {
            let (_dir, storage) = temp_storage().await;
            storage
                .insert_saved_search(SavedSearchRecord::new(
                    "Failures".to_string(),
                    "error".to_string(),
                    Some(9),
                    25,
                    "last_run".to_string(),
                    None,
                ))
                .await
                .expect("insert saved search");

            let req = make_request("/saved-searches", None, Some(storage.clone()));
            let response = handle_saved_searches(&req).await;
            assert_eq!(response.status(), StatusCode::OK);

            let json = response_json(response);
            assert_eq!(json["data"]["total"], 1);
            assert_eq!(json["data"]["saved_searches"][0]["name"], "Failures");
            assert_eq!(json["data"]["saved_searches"][0]["query"], "error");
            assert_eq!(json["data"]["saved_searches"][0]["pane_id"], 9);

            storage.shutdown().await.expect("shutdown storage");
        });
    }
}
