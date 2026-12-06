//! Finite, authenticated captured-output navigation for the browser inspector.
//! Capture addresses are provenance, not live-pane control capabilities. The
//! router's ordinary session middleware admits and rechecks every response.

use super::error::{json_err, json_ok};
use super::extractors::{decode_search_parameter, request_runtime_limits, require_storage};
use crate::policy::Redactor;
use crate::storage::{
    CAPTURE_CONTEXT_MAX_ROWS, CAPTURE_CONTEXT_TOO_LARGE, CaptureContextDirection,
    CaptureContextPage, CaptureContextQuery,
};
use crate::web_framework::{QueryString, Request, Response, StatusCode};
use serde::Serialize;

const CONTEXT_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Serialize)]
struct ContextAnchor {
    segment_id: String,
    pane_id: String,
    pane_uuid: String,
    seq: String,
    captured_at: String,
    content_len: String,
    capture_cursor: String,
}

#[derive(Serialize)]
struct ContextSegment {
    segment_id: String,
    pane_id: String,
    pane_uuid: String,
    seq: String,
    captured_at: String,
    content_len: String,
    content: String,
    truncated: bool,
}

#[derive(Serialize)]
struct ContextResponse {
    anchor: ContextAnchor,
    direction: &'static str,
    before_id: Option<String>,
    after_id: Option<String>,
    boundary_seq: String,
    horizon_id: String,
    horizon_seq: String,
    segments: Vec<ContextSegment>,
    next_before_id: Option<String>,
    next_after_id: Option<String>,
    has_gaps: bool,
    retained_prefix_missing: bool,
}

fn query_number(value: &str) -> Option<i64> {
    if value.is_empty()
        || value.len() > 19
        || !value.bytes().all(|byte| byte.is_ascii_digit())
        || (value.len() > 1 && value.starts_with('0'))
    {
        return None;
    }
    value.parse().ok()
}

fn parse_context_query(query: &QueryString<'_>) -> Option<CaptureContextQuery> {
    if query.raw().len() > 4096
        || query
            .raw()
            .split('&')
            .filter(|pair| !pair.is_empty())
            .take(33)
            .count()
            > 32
    {
        return None;
    }
    let mut values: [Option<String>; 10] = std::array::from_fn(|_| None);
    for (raw_key, raw_value) in query.pairs() {
        if raw_key.len() > 33 {
            continue;
        }
        let key = decode_search_parameter(raw_key, 33).ok()?;
        let (index, max_bytes) = match key.as_str() {
            "cursor" => (0, 128),
            "pane_id" => (1, 19),
            "pane_uuid" => (2, 32),
            "anchor_id" => (3, 19),
            "before_id" => (4, 19),
            "captured_at" => (5, 19),
            "content_len" => (6, 19),
            "limit" => (7, 19),
            "after_id" => (8, 19),
            "horizon_id" => (9, 19),
            _ => continue,
        };
        if values[index].is_some() {
            return None;
        }
        values[index] = Some(decode_search_parameter(raw_value, max_bytes).ok()?);
    }
    let [
        cursor,
        pane_id,
        pane_uuid,
        anchor_id,
        before_id,
        captured_at,
        content_len,
        limit,
        after_id,
        horizon_id,
    ] = values;
    let pane_id = u64::try_from(query_number(pane_id.as_deref()?)?).ok()?;
    let anchor_id = query_number(anchor_id.as_deref()?)?;
    let (direction, boundary_id) = match (before_id, after_id) {
        (Some(before), None) => (CaptureContextDirection::Earlier, query_number(&before)?),
        (None, Some(after)) => (CaptureContextDirection::Later, query_number(&after)?),
        _ => return None,
    };
    let horizon_id = match horizon_id {
        Some(value) => Some(query_number(&value)?),
        None => None,
    };
    let cursor_epoch = super::sse::capture_cursor_epoch(cursor.as_deref()?, pane_id, anchor_id)?;
    let pane_uuid = pane_uuid?;
    let limit = if let Some(limit) = limit {
        usize::try_from(query_number(&limit)?).ok()?
    } else {
        CAPTURE_CONTEXT_MAX_ROWS
    };
    if anchor_id <= 0
        || boundary_id <= 0
        || horizon_id.is_some_and(|id| id < anchor_id || id < boundary_id)
        || !(1..=CAPTURE_CONTEXT_MAX_ROWS).contains(&limit)
        || pane_uuid.len() != 32
        || !pane_uuid
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    Some(CaptureContextQuery {
        cursor_epoch,
        pane_id,
        pane_uuid,
        anchor_id,
        boundary_id,
        direction,
        horizon_id,
        captured_at: query_number(captured_at.as_deref()?)?,
        content_len: usize::try_from(query_number(content_len.as_deref()?)?).ok()?,
        limit,
    })
}

fn context_response(
    query: &CaptureContextQuery,
    page: CaptureContextPage,
    redactor: &Redactor,
) -> ContextResponse {
    let mut segments = Vec::new();
    let mut bytes = 0_usize;
    let mut has_more = page.has_more;
    let mut has_gaps = false;
    let earlier = query.direction == CaptureContextDirection::Earlier;
    let mut next_seq = page.boundary_seq;
    for row in page.rows {
        let segment = row.segment;
        // Redact the complete, storage-bounded row before clipping either end.
        // Truncating first could hide the identifying part of a secret.
        let mut content = redactor.redact(&segment.content);
        if !segments.is_empty() && content.len() > CONTEXT_RESPONSE_BYTES - bytes {
            has_more = true;
            break;
        }
        let truncated = content.len() > CONTEXT_RESPONSE_BYTES;
        if truncated {
            if earlier {
                let mut start = content.len() - CONTEXT_RESPONSE_BYTES;
                while !content.is_char_boundary(start) {
                    start += 1;
                }
                content = content[start..].to_owned();
            } else {
                let mut end = CONTEXT_RESPONSE_BYTES;
                while !content.is_char_boundary(end) {
                    end -= 1;
                }
                content.truncate(end);
            }
        }
        bytes += content.len();
        let contiguous = if earlier {
            segment.seq.checked_add(1) == Some(next_seq)
        } else {
            next_seq.checked_add(1) == Some(segment.seq)
        };
        has_gaps |= row.gap_to_boundary || !contiguous;
        next_seq = segment.seq;
        segments.push(ContextSegment {
            segment_id: segment.id.to_string(),
            pane_id: segment.pane_id.to_string(),
            pane_uuid: query.pane_uuid.clone(),
            seq: segment.seq.to_string(),
            captured_at: segment.captured_at.to_string(),
            content_len: segment.content_len.to_string(),
            content,
            truncated,
        });
    }
    let next_boundary_id = if has_more {
        segments.last().map(|segment| segment.segment_id.clone())
    } else {
        None
    };
    if earlier {
        segments.reverse();
    }
    let (next_before_id, next_after_id) = if earlier {
        (next_boundary_id, None)
    } else {
        (None, next_boundary_id)
    };
    ContextResponse {
        anchor: ContextAnchor {
            segment_id: query.anchor_id.to_string(),
            pane_id: query.pane_id.to_string(),
            pane_uuid: query.pane_uuid.clone(),
            seq: page.anchor_seq.to_string(),
            captured_at: query.captured_at.to_string(),
            content_len: query.content_len.to_string(),
            capture_cursor: format!(
                "delta-v2:{}:pane:{}:{}",
                query.cursor_epoch,
                query.pane_id,
                query.anchor_id - 1
            ),
        },
        direction: if earlier { "earlier" } else { "later" },
        before_id: earlier.then(|| query.boundary_id.to_string()),
        after_id: (!earlier).then(|| query.boundary_id.to_string()),
        boundary_seq: page.boundary_seq.to_string(),
        horizon_id: page.horizon_id.to_string(),
        horizon_seq: page.horizon_seq.to_string(),
        segments,
        next_before_id,
        next_after_id,
        has_gaps,
        // Sequence numbers continue across capture incarnations. Reaching
        // the earliest retained row cannot prove the original prefix exists
        // or was pruned; exhaustion must be presented as unknown completeness.
        retained_prefix_missing: false,
    }
}

pub(super) fn handle_capture_context(
    req: &Request,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>> {
    let storage = require_storage(req);
    let mut query = parse_context_query(&QueryString::parse(req.query().unwrap_or("")));
    if let Some(query) = &mut query {
        query.limit = query
            .limit
            .min(request_runtime_limits(req).max_list_limit.max(1));
    }
    Box::pin(async move {
        let (storage, redactor) = match storage {
            Ok(state) => state,
            Err(response) => return response,
        };
        let Some(query) = query else {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid_capture_context",
                "Provide the exact capture cursor, anchor, pane identity and one before_id or after_id boundary",
            );
        };
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        match storage.capture_context_with_cx(&cx, query.clone()).await {
            Ok(Some(page)) => json_ok(context_response(&query, page, &redactor)),
            Ok(None) => json_err(
                StatusCode::NOT_FOUND,
                "capture_unavailable",
                "The selected capture, context boundary or fixed window is no longer available",
            ),
            Err(crate::Error::Storage(crate::error::StorageError::Database(detail)))
                if detail == CAPTURE_CONTEXT_TOO_LARGE =>
            {
                json_err(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "capture_context_too_large",
                    "The next captured segment exceeds the context read limit",
                )
            }
            Err(_) => json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                "Could not read the selected capture context",
            ),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{CaptureContextRow, Segment, StorageHandle};
    use crate::web_framework::{Method, ResponseBody};
    use std::sync::Arc;

    const EPOCH: &str = "acbd1234acbd1234acbd1234acbd1234";
    const CAPTURE: &str = "0123456789abcdef0123456789abcdef";

    fn query() -> CaptureContextQuery {
        CaptureContextQuery {
            cursor_epoch: EPOCH.to_owned(),
            pane_id: 7,
            pane_uuid: CAPTURE.to_owned(),
            anchor_id: 50,
            captured_at: 1000,
            content_len: 6,
            boundary_id: 50,
            direction: CaptureContextDirection::Earlier,
            horizon_id: None,
            limit: CAPTURE_CONTEXT_MAX_ROWS,
        }
    }

    fn query_string(query: &CaptureContextQuery) -> String {
        let boundary_key = match query.direction {
            CaptureContextDirection::Earlier => "before_id",
            CaptureContextDirection::Later => "after_id",
        };
        let mut result = format!(
            "cursor=delta-v2:{}:pane:{}:{}&pane_id={}&pane_uuid={}&anchor_id={}&captured_at={}&content_len={}&{boundary_key}={}&limit={}",
            query.cursor_epoch,
            query.pane_id,
            query.anchor_id - 1,
            query.pane_id,
            query.pane_uuid,
            query.anchor_id,
            query.captured_at,
            query.content_len,
            query.boundary_id,
            query.limit,
        );
        if let Some(horizon) = query.horizon_id {
            result.push_str(&format!("&horizon_id={horizon}"));
        }
        result
    }

    fn replace_parameter(query: &str, key: &str, value: Option<&str>) -> String {
        query
            .split('&')
            .filter_map(|pair| {
                let (name, _) = pair.split_once('=')?;
                if name == key {
                    value.map(|value| format!("{key}={value}"))
                } else {
                    Some(pair.to_owned())
                }
            })
            .collect::<Vec<_>>()
            .join("&")
    }

    fn row(id: i64, seq: u64, content: impl Into<String>) -> CaptureContextRow {
        let content = content.into();
        CaptureContextRow {
            segment: Segment {
                id,
                pane_id: 7,
                seq,
                content_len: content.len(),
                content,
                content_hash: None,
                captured_at: 900,
            },
            gap_to_boundary: false,
        }
    }

    fn page(rows: Vec<CaptureContextRow>, has_more: bool) -> CaptureContextPage {
        CaptureContextPage {
            anchor_seq: 5,
            boundary_seq: 5,
            horizon_id: 50,
            horizon_seq: 5,
            rows,
            has_more,
        }
    }

    fn ids(response: &ContextResponse) -> Vec<&str> {
        response
            .segments
            .iter()
            .map(|segment| segment.segment_id.as_str())
            .collect()
    }

    #[test]
    fn context_query_accepts_encoded_cursor_and_exact_i64_maximum() {
        let mut expected = query();
        expected.anchor_id = i64::MAX;
        expected.boundary_id = i64::MAX;
        expected.horizon_id = Some(i64::MAX);
        expected.pane_id = i64::MAX as u64;
        expected.captured_at = i64::MAX;
        let encoded = query_string(&expected).replace(':', "%3A");
        let parsed = parse_context_query(&QueryString::parse(&encoded)).unwrap();
        assert_eq!(parsed.cursor_epoch, EPOCH);
        assert_eq!(parsed.anchor_id, i64::MAX);
        assert_eq!(parsed.boundary_id, i64::MAX);
        assert_eq!(parsed.horizon_id, Some(i64::MAX));
        assert_eq!(parsed.direction, CaptureContextDirection::Earlier);
        assert_eq!(parsed.pane_id, i64::MAX as u64);
        assert_eq!(parsed.captured_at, i64::MAX);
        assert_eq!(parsed.pane_uuid, CAPTURE);

        let without_limit = replace_parameter(&encoded, "limit", None);
        assert_eq!(
            parse_context_query(&QueryString::parse(&without_limit))
                .unwrap()
                .limit,
            CAPTURE_CONTEXT_MAX_ROWS
        );
        let first = query_string(&CaptureContextQuery {
            anchor_id: 1,
            boundary_id: 1,
            pane_id: 0,
            captured_at: 0,
            content_len: 0,
            limit: 1,
            ..query()
        });
        assert!(parse_context_query(&QueryString::parse(&first)).is_some());
    }

    #[test]
    fn context_query_rejects_missing_noncanonical_and_overflowing_identity() {
        let valid = query_string(&query());
        for key in [
            "cursor",
            "pane_id",
            "pane_uuid",
            "anchor_id",
            "captured_at",
            "content_len",
            "before_id",
        ] {
            let missing = replace_parameter(&valid, key, None);
            assert!(
                parse_context_query(&QueryString::parse(&missing)).is_none(),
                "missing {key}"
            );
        }
        for key in [
            "pane_id",
            "anchor_id",
            "captured_at",
            "content_len",
            "before_id",
        ] {
            for value in [
                "",
                "-1",
                "+7",
                "01",
                "1.0",
                "1e1",
                " 7",
                "7%00",
                "9223372036854775808",
                "18446744073709551616",
                "１",
            ] {
                let invalid = replace_parameter(&valid, key, Some(value));
                assert!(
                    parse_context_query(&QueryString::parse(&invalid)).is_none(),
                    "{key}={value:?}"
                );
            }
        }
        for (key, value) in [
            ("anchor_id", "0"),
            ("before_id", "0"),
            ("pane_uuid", "0123456789abcdef0123456789abcde"),
            ("pane_uuid", "0123456789ABCDEF0123456789ABCDEF"),
            ("pane_uuid", "0123456789abcdef0123456789abcdeg"),
            ("limit", "0"),
            ("limit", "33"),
            ("limit", ""),
            ("limit", "01"),
            ("limit", "-1"),
        ] {
            let invalid = replace_parameter(&valid, key, Some(value));
            assert!(
                parse_context_query(&QueryString::parse(&invalid)).is_none(),
                "{key}={value:?}"
            );
        }
    }

    #[test]
    fn context_query_requires_the_exact_anchor_cursor_scope_and_epoch_format() {
        let valid = query_string(&query());
        for cursor in [
            format!("delta-v1:{EPOCH}:pane:7:49"),
            format!("delta-v2:{EPOCH}:all:49"),
            format!("delta-v2:{EPOCH}:pane:8:49"),
            format!("delta-v2:{EPOCH}:pane:07:49"),
            format!("delta-v2:{EPOCH}:pane:7:48"),
            format!("delta-v2:{EPOCH}:pane:7:50"),
            format!("delta-v2:{EPOCH}:pane:7:049"),
            format!("delta-v2:{EPOCH}:pane:7:9223372036854775807"),
            format!("delta-v2:{}:pane:7:49", EPOCH.to_uppercase()),
            "delta-v2:short:epoch:pane:7:49".to_owned(),
        ] {
            let invalid = replace_parameter(&valid, "cursor", Some(&cursor));
            assert!(
                parse_context_query(&QueryString::parse(&invalid)).is_none(),
                "{cursor}"
            );
        }
    }

    #[test]
    fn context_query_accepts_both_directions_around_a_fixed_horizon() {
        for (direction, boundary_id) in [
            (CaptureContextDirection::Earlier, 75),
            (CaptureContextDirection::Later, 25),
            (CaptureContextDirection::Later, 75),
        ] {
            let selected = CaptureContextQuery {
                direction,
                boundary_id,
                horizon_id: Some(100),
                ..query()
            };
            let encoded = query_string(&selected).replace(':', "%3A");
            let parsed = parse_context_query(&QueryString::parse(&encoded)).unwrap();
            assert_eq!(parsed.direction, direction);
            assert_eq!(parsed.boundary_id, boundary_id);
            assert_eq!(parsed.horizon_id, Some(100));
            assert_eq!(parsed.anchor_id, 50);
        }
        let first_later = query_string(&CaptureContextQuery {
            direction: CaptureContextDirection::Later,
            ..query()
        });
        assert!(
            parse_context_query(&QueryString::parse(&first_later))
                .unwrap()
                .horizon_id
                .is_none()
        );
    }

    #[test]
    fn context_query_rejects_ambiguous_directions_and_invalid_horizons() {
        let earlier = query_string(&query());
        for extra in ["&after_id=50", "&%61fter_id=50"] {
            let ambiguous = format!("{earlier}{extra}");
            assert!(parse_context_query(&QueryString::parse(&ambiguous)).is_none());
        }
        let later = query_string(&CaptureContextQuery {
            direction: CaptureContextDirection::Later,
            horizon_id: Some(100),
            ..query()
        });
        for extra in [
            "&after_id=50",
            "&%61fter_id=50",
            "&horizon_id=100",
            "&%68orizon_id=100",
        ] {
            let ambiguous = format!("{later}{extra}");
            assert!(parse_context_query(&QueryString::parse(&ambiguous)).is_none());
        }
        for key in ["after_id", "horizon_id"] {
            for invalid in ["0", "-1", "01", "1e2", "", "9223372036854775808"] {
                let bad = replace_parameter(&later, key, Some(invalid));
                assert!(
                    parse_context_query(&QueryString::parse(&bad)).is_none(),
                    "{key}={invalid}"
                );
            }
        }
        for (boundary_id, horizon_id) in [(25, 49), (75, 74)] {
            let bad = query_string(&CaptureContextQuery {
                direction: CaptureContextDirection::Later,
                boundary_id,
                horizon_id: Some(horizon_id),
                ..query()
            });
            assert!(parse_context_query(&QueryString::parse(&bad)).is_none());
        }
    }

    #[test]
    fn context_query_decodes_keys_once_and_rejects_ambiguous_or_unbounded_fields() {
        let valid = query_string(&query());
        let encoded = valid
            .split('&')
            .map(|pair| {
                let (key, value) = pair.split_once('=').unwrap();
                let encoded_key = key
                    .bytes()
                    .map(|byte| format!("%{byte:02X}"))
                    .collect::<String>();
                format!("{encoded_key}={value}")
            })
            .collect::<Vec<_>>()
            .join("&");
        let parsed = parse_context_query(&QueryString::parse(&encoded)).unwrap();
        assert_eq!(parsed.anchor_id, 50);
        assert_eq!(parsed.pane_id, 7);
        assert_eq!(parsed.pane_uuid, CAPTURE);
        for pair in valid.split('&') {
            let (key, value) = pair.split_once('=').unwrap();
            let encoded_key = key
                .bytes()
                .map(|byte| format!("%{byte:02X}"))
                .collect::<String>();
            for alias in [key.to_owned(), encoded_key] {
                let duplicate = format!("{valid}&{alias}={value}");
                assert!(
                    parse_context_query(&QueryString::parse(&duplicate)).is_none(),
                    "duplicate {alias}"
                );
            }
        }
        for malformed in ["%", "%0", "%GG", "%FF", "%00"] {
            let invalid = replace_parameter(&valid, "pane_uuid", Some(malformed));
            assert!(parse_context_query(&QueryString::parse(&invalid)).is_none());
        }
        let too_many = format!("{valid}{}", "&unused=1".repeat(25));
        assert!(parse_context_query(&QueryString::parse(&too_many)).is_none());
        let too_long = format!("{valid}&unused={}", "x".repeat(4096));
        assert!(parse_context_query(&QueryString::parse(&too_long)).is_none());
    }

    #[test]
    fn response_budget_stops_before_a_nonfitting_row_without_skipping_it() {
        let response = context_response(
            &query(),
            page(
                vec![
                    row(40, 4, "n".repeat(40_000)),
                    row(30, 3, "o".repeat(40_000)),
                    row(20, 2, "tiny"),
                ],
                false,
            ),
            &Redactor::new(),
        );
        assert_eq!(ids(&response), ["40"]);
        assert_eq!(response.next_before_id.as_deref(), Some("40"));
        assert_eq!(response.segments[0].content.len(), 40_000);
        assert!(!response.segments[0].truncated);

        let mut next_query = query();
        next_query.boundary_id = 40;
        let mut next_page = page(
            vec![row(30, 3, "o".repeat(40_000)), row(20, 2, "tiny")],
            false,
        );
        next_page.boundary_seq = 4;
        let next = context_response(&next_query, next_page, &Redactor::new());
        assert_eq!(ids(&next), ["20", "30"]);
        assert_eq!(next.before_id.as_deref(), Some("40"));
        assert!(next.after_id.is_none());
        assert!(next.next_before_id.is_none());
        assert!(!next.has_gaps);
    }

    #[test]
    fn response_budget_includes_exact_fit_and_preserves_storage_continuation() {
        let response = context_response(
            &query(),
            page(
                vec![
                    row(40, 4, "n".repeat(32_768)),
                    row(30, 3, "o".repeat(32_768)),
                ],
                true,
            ),
            &Redactor::new(),
        );
        assert_eq!(ids(&response), ["30", "40"]);
        assert_eq!(response.next_before_id.as_deref(), Some("30"));
        assert_eq!(
            response
                .segments
                .iter()
                .map(|segment| segment.content.len())
                .sum::<usize>(),
            CONTEXT_RESPONSE_BYTES
        );
        assert!(response.segments.iter().all(|segment| !segment.truncated));
    }

    #[test]
    fn later_response_keeps_nearest_rows_and_exact_continuation_within_fixed_window() {
        let selected = CaptureContextQuery {
            direction: CaptureContextDirection::Later,
            boundary_id: 20,
            horizon_id: Some(50),
            ..query()
        };
        let mut first_page = page(
            vec![
                row(30, 3, "a".repeat(40_000)),
                row(40, 4, "b".repeat(40_000)),
                row(50, 5, "anchor"),
            ],
            false,
        );
        first_page.boundary_seq = 2;
        let first = context_response(&selected, first_page, &Redactor::new());
        assert_eq!(ids(&first), ["30"]);
        assert_eq!(first.direction, "later");
        assert!(first.before_id.is_none());
        assert_eq!(first.after_id.as_deref(), Some("20"));
        assert_eq!(first.boundary_seq, "2");
        assert_eq!(first.horizon_id, "50");
        assert_eq!(first.horizon_seq, "5");
        assert!(first.next_before_id.is_none());
        assert_eq!(first.next_after_id.as_deref(), Some("30"));
        assert!(!first.has_gaps);

        let mut next_page = page(
            vec![row(40, 4, "b".repeat(40_000)), row(50, 5, "anchor")],
            false,
        );
        next_page.boundary_seq = 3;
        let next = context_response(
            &CaptureContextQuery {
                boundary_id: 30,
                ..selected
            },
            next_page,
            &Redactor::new(),
        );
        assert_eq!(ids(&next), ["40", "50"]);
        assert!(next.next_after_id.is_none());
        assert!(!next.has_gaps);
        assert_eq!(next.anchor.segment_id, "50");
    }

    #[test]
    fn later_response_redacts_the_whole_row_before_selecting_a_utf8_prefix() {
        let selected = CaptureContextQuery {
            direction: CaptureContextDirection::Later,
            ..query()
        };
        let mut oversized = page(vec![row(60, 6, format!("{}z", "€".repeat(21_846)))], false);
        oversized.horizon_id = 70;
        oversized.horizon_seq = 7;
        let response = context_response(&selected, oversized, &Redactor::new());
        assert_eq!(response.segments[0].content, "€".repeat(21_845));
        assert!(response.segments[0].truncated);
        assert!(!response.has_gaps);

        let redactor = Redactor::with_custom_patterns_and_placeholder(
            &[r"[a-z]+_PRIVATE".to_owned()],
            Some("[PRIVATE]"),
        )
        .unwrap();
        let secret = format!("{}_PRIVATE", "x".repeat(CONTEXT_RESPONSE_BYTES + 17));
        let mut redacted = page(vec![row(60, 6, secret)], false);
        redacted.horizon_id = 70;
        redacted.horizon_seq = 7;
        let response = context_response(&selected, redacted, &redactor);
        assert_eq!(response.segments[0].content, "[PRIVATE]");
        assert!(!response.segments[0].truncated);
    }

    #[test]
    fn later_response_reports_recorded_loss_and_nonadjacent_sequences() {
        let selected = CaptureContextQuery {
            direction: CaptureContextDirection::Later,
            ..query()
        };
        let mut recorded = row(60, 6, "following");
        recorded.gap_to_boundary = true;
        let mut explicit_page = page(vec![recorded], false);
        explicit_page.horizon_id = 70;
        explicit_page.horizon_seq = 7;
        let explicit = context_response(&selected, explicit_page, &Redactor::new());
        assert!(explicit.has_gaps);
        let mut gap_page = page(vec![row(70, 7, "after loss")], false);
        gap_page.horizon_id = 70;
        gap_page.horizon_seq = 7;
        let hole = context_response(&selected, gap_page, &Redactor::new());
        assert!(hole.has_gaps);
        let empty = context_response(&selected, page(Vec::new(), false), &Redactor::new());
        assert!(empty.segments.is_empty());
        assert!(empty.next_after_id.is_none());
        assert!(!empty.retained_prefix_missing);
    }

    #[test]
    fn oversized_first_row_uses_a_valid_utf8_suffix_and_reports_truncation() {
        let content = format!("a{}", "€".repeat(21_846));
        let original_len = content.len();
        let response = context_response(
            &query(),
            page(vec![row(40, 4, content)], false),
            &Redactor::new(),
        );
        let segment = &response.segments[0];
        assert!(segment.truncated);
        assert_eq!(segment.content, "€".repeat(21_845));
        assert_eq!(segment.content.len(), CONTEXT_RESPONSE_BYTES - 1);
        assert_eq!(segment.content_len, original_len.to_string());
        assert!(response.next_before_id.is_none());
    }

    #[test]
    fn redaction_sees_the_secret_prefix_before_any_suffix_is_selected() {
        let redactor = Redactor::with_custom_patterns_and_placeholder(
            &[r"PRIVATE_[a-z]+".to_owned()],
            Some("[PRIVATE]"),
        )
        .unwrap();
        let secret = format!("PRIVATE_{}", "x".repeat(CONTEXT_RESPONSE_BYTES + 17));
        assert_eq!(redactor.redact(&secret), "[PRIVATE]");
        let source_len = secret.len();
        let response = context_response(&query(), page(vec![row(40, 4, secret)], false), &redactor);
        assert_eq!(response.segments[0].content, "[PRIVATE]");
        assert_eq!(response.segments[0].content_len, source_len.to_string());
        assert!(!response.segments[0].truncated);
    }

    #[test]
    fn gap_evidence_and_sequence_holes_are_explicit_without_claiming_complete_history() {
        let contiguous = context_response(
            &query(),
            page(vec![row(40, 4, "ok")], false),
            &Redactor::new(),
        );
        assert!(!contiguous.has_gaps);
        assert!(!contiguous.retained_prefix_missing);

        let mut recorded = row(40, 4, "after capture loss");
        recorded.gap_to_boundary = true;
        let explicit = context_response(&query(), page(vec![recorded], false), &Redactor::new());
        assert!(explicit.has_gaps);
        let hole = context_response(
            &query(),
            page(vec![row(30, 3, "before missing row")], false),
            &Redactor::new(),
        );
        assert!(hole.has_gaps);

        let empty = context_response(&query(), page(Vec::new(), false), &Redactor::new());
        assert!(empty.segments.is_empty());
        assert!(empty.next_before_id.is_none());
        assert!(!empty.retained_prefix_missing);
        assert_eq!(empty.anchor.segment_id, "50");
    }

    #[test]
    fn context_json_preserves_identifiers_above_javascript_integer_precision() {
        let mut query = query();
        query.anchor_id = 9_007_199_254_740_995;
        query.boundary_id = query.anchor_id;
        query.pane_id = 9_007_199_254_740_997;
        query.captured_at = i64::MAX;
        let mut previous = row(9_007_199_254_740_994, 9_007_199_254_740_992, "previous");
        previous.segment.pane_id = query.pane_id;
        previous.segment.captured_at = i64::MAX - 1;
        let response = context_response(
            &query,
            CaptureContextPage {
                anchor_seq: 9_007_199_254_740_993,
                boundary_seq: 9_007_199_254_740_993,
                horizon_id: query.anchor_id,
                horizon_seq: 9_007_199_254_740_993,
                rows: vec![previous],
                has_more: true,
            },
            &Redactor::new(),
        );
        let json = serde_json::to_value(response).unwrap();
        assert_eq!(
            json["anchor"]["segment_id"].as_str(),
            Some("9007199254740995")
        );
        assert_eq!(json["anchor"]["pane_id"].as_str(), Some("9007199254740997"));
        assert_eq!(json["anchor"]["seq"].as_str(), Some("9007199254740993"));
        assert_eq!(
            json["anchor"]["captured_at"].as_str(),
            Some("9223372036854775807")
        );
        assert_eq!(json["before_id"].as_str(), Some("9007199254740995"));
        assert_eq!(
            json["segments"][0]["segment_id"].as_str(),
            Some("9007199254740994")
        );
        assert_eq!(
            json["segments"][0]["seq"].as_str(),
            Some("9007199254740992")
        );
        assert_eq!(
            json["segments"][0]["captured_at"].as_str(),
            Some("9223372036854775806")
        );
        assert_eq!(json["next_before_id"].as_str(), Some("9007199254740994"));
        assert_eq!(
            json["anchor"]["capture_cursor"],
            format!("delta-v2:{EPOCH}:pane:9007199254740997:9007199254740994")
        );
    }

    fn run_async_test<F: std::future::Future<Output = ()>>(future: F) {
        use crate::runtime_async::CompatRuntime;
        let runtime = crate::runtime_async::RuntimeBuilder::current_thread()
            .enable_all()
            .build()
            .expect("capture context test runtime");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(future);
        }));
        crate::runtime_async::test_support::finish_test_runtime(runtime, result);
    }

    fn request(query: &str, storage: StorageHandle, max_list_limit: usize) -> Request {
        let mut request = Request::new(Method::Get, "/captures/context");
        request.set_query(Some(query.to_owned()));
        let mut runtime_limits = super::super::resolve_runtime_limits(None);
        runtime_limits.max_list_limit = max_list_limit;
        request.insert_extension(super::super::middleware::AppState {
            storage: Some(storage),
            event_bus: None,
            redactor: Arc::new(Redactor::new()),
            runtime_limits,
        });
        request
    }

    fn response_json(response: Response) -> serde_json::Value {
        match response.into_parts().2 {
            ResponseBody::Bytes(bytes) => serde_json::from_slice(&bytes).unwrap(),
            _ => panic!("expected finite JSON capture context"),
        }
    }

    #[test]
    fn handler_pages_retained_capture_honors_runtime_cap_and_distinguishes_invalid_from_missing() {
        run_async_test(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("context.db");
            let storage = StorageHandle::new(&path.to_string_lossy()).await.unwrap();
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "INSERT INTO panes (pane_id, pane_uuid, domain, first_seen_at, last_seen_at, observed)
                 VALUES (7, '0123456789abcdef0123456789abcdef', 'local', 900, 1000, 1);
                 INSERT INTO pane_capture_bindings (capture_uuid, pane_id, created_at)
                 VALUES ('0123456789abcdef0123456789abcdef', 7, 900);
                 INSERT INTO output_segments (id, pane_id, seq, content, content_len, captured_at)
                 VALUES (10, 7, 0, 'first', 5, 900), (20, 7, 1, 'second', 6, 950),
                        (30, 7, 2, 'anchor', 6, 1000), (40, 7, 3, 'following', 9, 800),
                        (50, 7, 4, 'window end', 10, 1100);
                 INSERT INTO output_segment_captures (segment_id, capture_uuid)
                 VALUES (10, '0123456789abcdef0123456789abcdef'),
                        (20, '0123456789abcdef0123456789abcdef'),
                        (30, '0123456789abcdef0123456789abcdef'),
                        (40, '0123456789abcdef0123456789abcdef'),
                        (50, '0123456789abcdef0123456789abcdef');",
            )
            .unwrap();
            drop(conn);
            let snapshot = storage
                .get_segment_stream_snapshot_with_cx(&crate::cx::for_request(), Some(7))
                .await
                .unwrap();
            let mut selected = CaptureContextQuery {
                cursor_epoch: snapshot.cursor_epoch,
                anchor_id: 30,
                boundary_id: 30,
                ..query()
            };
            let req = request(&query_string(&selected), storage.clone(), 1);
            let response = handle_capture_context(&req).await;
            assert_eq!(response.status(), StatusCode::OK);
            let first = response_json(response);
            assert_eq!(first["data"]["segments"].as_array().unwrap().len(), 1);
            assert_eq!(first["data"]["segments"][0]["segment_id"], "20");
            assert_eq!(first["data"]["segments"][0]["content"], "second");
            assert_eq!(first["data"]["next_before_id"], "20");
            assert_eq!(first["data"]["horizon_id"], "50");
            assert_eq!(first["data"]["horizon_seq"], "4");
            assert_eq!(first["data"]["boundary_seq"], "2");

            selected.boundary_id = 20;
            selected.horizon_id = Some(50);
            let req = request(&query_string(&selected), storage.clone(), 1);
            let next = response_json(handle_capture_context(&req).await);
            assert_eq!(next["data"]["segments"][0]["segment_id"], "10");
            assert_eq!(next["data"]["next_before_id"], serde_json::Value::Null);
            assert_eq!(next["data"]["anchor"], first["data"]["anchor"]);

            selected.direction = CaptureContextDirection::Later;
            let req = request(&query_string(&selected), storage.clone(), 1);
            let next = response_json(handle_capture_context(&req).await);
            assert_eq!(next["data"]["segments"][0]["segment_id"], "30");
            assert_eq!(next["data"]["next_after_id"], "30");
            assert_eq!(next["data"]["anchor"], first["data"]["anchor"]);

            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "INSERT INTO output_segments (id, pane_id, seq, content, content_len, captured_at)
                 VALUES (60, 7, 5, 'appended', 8, 700);
                 INSERT INTO output_segment_captures (segment_id, capture_uuid)
                 VALUES (60, '0123456789abcdef0123456789abcdef');",
            )
            .unwrap();
            drop(conn);
            selected.boundary_id = 30;
            let req = request(&query_string(&selected), storage.clone(), 32);
            let later = response_json(handle_capture_context(&req).await);
            assert_eq!(
                later["data"]["segments"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|row| row["segment_id"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["40", "50"]
            );
            assert_eq!(later["data"]["horizon_id"], "50");
            assert_eq!(later["data"]["next_after_id"], serde_json::Value::Null);

            selected.direction = CaptureContextDirection::Earlier;
            selected.boundary_id = 50;
            let req = request(&query_string(&selected), storage.clone(), 1);
            let backwards = response_json(handle_capture_context(&req).await);
            assert_eq!(backwards["data"]["segments"][0]["segment_id"], "40");
            assert_eq!(backwards["data"]["anchor"], first["data"]["anchor"]);

            let invalid = replace_parameter(&query_string(&selected), "before_id", Some("51"));
            let response = handle_capture_context(&request(&invalid, storage.clone(), 32)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let error = response_json(response);
            assert_eq!(error["error_code"], "invalid_capture_context");
            assert!(error.get("data").is_none());

            selected.content_len += 1;
            let req = request(&query_string(&selected), storage.clone(), 32);
            let response = handle_capture_context(&req).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let missing = response_json(response);
            assert_eq!(missing["error_code"], "capture_unavailable");
            assert!(missing.get("data").is_none());

            selected.content_len -= 1;
            selected.boundary_id = 30;
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute("DELETE FROM output_segments WHERE id = 50", [])
                .unwrap();
            drop(conn);
            let req = request(&query_string(&selected), storage.clone(), 32);
            let missing = handle_capture_context(&req).await;
            assert_eq!(missing.status(), StatusCode::NOT_FOUND);
            assert_eq!(response_json(missing)["error_code"], "capture_unavailable");
            storage.shutdown().await.unwrap();
        });
    }
}
