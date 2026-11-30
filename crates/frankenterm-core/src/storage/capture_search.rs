//! Search results with capture provenance from the same SQL read as their text.
//!
//! Ranking may precede hydration, as in the existing lexical search. The epoch
//! is read with the returned segment and snippet, never by a later query that
//! could label an older row with a replacement database's identity.

use std::collections::HashMap;
use std::sync::Arc;

use super::types::CaptureSearchResult;
use super::{
    SearchOptions, SearchResult, StorageHandle, append_search_filter_backend_params,
    ensure_fts_search_ready_backend, search_fts_rank_stage_backend,
    search_result_from_backend_cells, segment_from_backend_cells, storage_backend_error,
    usize_to_i64, validate_fts_query_backend,
};
use crate::error::{Result, StorageError};
use crate::storage_backend_row_helpers::CellRowReader;
use crate::storage_backend_trait::{SqlCell, StorageBackend, ToSqlValue};

/// The most results one capture search returns. A larger limit is an error
/// here, so callers that take a limit from a request clamp it to this.
pub const CAPTURE_SEARCH_MAX_RESULTS: usize = 1_000;
/// Stable storage error detail for a cursor whose capture authority changed.
pub const CAPTURE_SEARCH_CURSOR_EXPIRED: &str = "capture search cursor expired";
/// Stable storage error detail for a structurally invalid page cursor.
pub const CAPTURE_SEARCH_CURSOR_INVALID: &str = "invalid capture search cursor";
const CAPTURE_AUTHORITY_COLUMNS: &str =
    "(SELECT cursor_epoch FROM segment_stream_state WHERE singleton = 1),
     (SELECT max_segment_id FROM segment_stream_state WHERE singleton = 1)";
const CAPTURE_PANE_UUID_COLUMN: &str = "(SELECT c.capture_uuid FROM output_segment_captures c
      JOIN pane_capture_bindings b ON b.capture_uuid = c.capture_uuid
      WHERE c.segment_id = s.id AND b.pane_id = s.pane_id)";
const CAPTURE_SCOPE_JOINS: &str =
    "JOIN output_segment_captures search_capture ON search_capture.segment_id = s.id
     JOIN pane_capture_bindings search_binding
       ON search_binding.capture_uuid = search_capture.capture_uuid
      AND search_binding.pane_id = s.pane_id";

/// Exclusive position in newest-first captured history. Segment IDs break
/// timestamp ties without relying on a mutable BM25 score or an offset.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureSearchPosition {
    pub captured_at: i64,
    pub segment_id: i64,
}

/// One captured-history traversal, including its initial insertion horizon.
///
/// This is storage state, not an authorization credential. Remote adapters
/// must authenticate it and bind it to the query and effective pane scope.
/// Retention and redaction may change retained rows between page requests.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureSearchCursor {
    pub cursor_epoch: String,
    pub max_segment_id: i64,
    pub before: Option<CaptureSearchPosition>,
}

/// A bounded newest-first page. Saving `page_cursor` allows revisiting the
/// page with the same insertion horizon, including the first page.
/// Results are unranked: their score is zero instead of a corpus-wide BM25
/// value that could reveal changes outside the authorized pane scope.
#[derive(Debug, Clone)]
pub struct CaptureSearchPage {
    pub results: Vec<CaptureSearchResult>,
    pub page_cursor: CaptureSearchCursor,
    pub next_cursor: Option<CaptureSearchCursor>,
}

/// Exact address of a detection's retained output. Decimal strings preserve
/// all SQLite integer bits in browser clients.
#[cfg(feature = "web")]
#[derive(serde::Serialize)]
pub(crate) struct DetectionCapture {
    event_id: String,
    event_epoch: String,
    pane_id: String,
    pane_uuid: String,
    segment_id: String,
    captured_at: String,
    content_len: String,
    capture_cursor: String,
}

#[cfg(feature = "web")]
pub(crate) struct CaptureDetectionRow {
    pub event: super::StoredEvent,
    pub event_cursor: Option<String>,
    pub pane_uuid: Option<String>,
}

#[cfg(feature = "web")]
impl StorageHandle {
    /// Read the detection and its immutable capture identity in one statement.
    /// A recycled numeric pane ID cannot relabel historical detections.
    pub(crate) async fn capture_detections_with_cx(
        &self,
        cx: &crate::cx::Cx,
        query: super::EventQuery,
    ) -> Result<Vec<CaptureDetectionRow>> {
        Self::checkpoint_storage_operation(cx, "capture_detections")?;
        let provider = Arc::clone(&self.backend_provider);
        let db_path = Arc::clone(&self.db_path);
        Self::spawn_blocking_storage_with_cx_with_join_error(cx, "Task join error", move || {
            super::with_provider_fresh_read_backend(provider.as_ref(), db_path.as_str(), |backend| {
                let (suffix, params) = super::build_event_query_suffix(&query)?;
                let columns = super::EVENT_STREAM_COLUMNS;
                let sql = format!(
                    "WITH page AS (SELECT {columns} FROM events{suffix})
                     SELECT p.*, ev.cursor_epoch, b.capture_uuid, b.pane_id, b.native_identity_json
                     FROM page p
                     LEFT JOIN event_retention_state ev ON ev.singleton = 1 AND p.id <= ev.max_event_id
                     LEFT JOIN output_segments s ON s.id = p.segment_id AND s.pane_id = p.pane_id
                     LEFT JOIN output_segment_captures c ON c.segment_id = s.id
                     LEFT JOIN pane_capture_bindings b ON b.capture_uuid = c.capture_uuid AND b.pane_id = p.pane_id
                     ORDER BY p.detected_at DESC, p.id DESC"
                );
                let scope = query
                    .pane_id
                    .map_or_else(|| "all".to_owned(), |id| format!("pane:{id}"));
                let rows = backend
                    .query_map_cells(&sql, &params)
                    .map_err(|err| storage_backend_error("Query detection captures", err))?;
                rows.iter()
                    .map(|row| {
                        let event = super::stored_event_from_backend_cells(row)?;
                        let epoch = CellRowReader::new(row)
                            .optional_string(15)
                            .map_err(|err| storage_backend_error("Read event epoch", err))?;
                        let event_cursor = epoch
                            .filter(|epoch| {
                                event.id > 0
                                    && super::validate_event_retention_cursor_epoch(
                                        epoch,
                                        "web event cursor",
                                    )
                                    .is_ok()
                            })
                            .map(|epoch| format!("event-v1:{epoch}:{scope}:{}", event.id));
                        let pane_uuid = row
                            .get(16..19)
                            .and_then(|cells| super::capture_identity::from_row(cells).ok())
                            .map(|binding| binding.capture_uuid);
                        Ok(CaptureDetectionRow {
                            event,
                            event_cursor,
                            pane_uuid,
                        })
                    })
                    .collect()
            })
        })
        .await
    }

    pub(crate) async fn detection_capture_with_cx(
        &self,
        cx: &crate::cx::Cx,
        epoch: String,
        event_id: i64,
        pane_id: u64,
        pane_uuid: String,
    ) -> Result<Option<DetectionCapture>> {
        Self::checkpoint_storage_operation(cx, "detection_capture")?;
        let db_path = Arc::clone(&self.db_path);
        let provider = Arc::clone(&self.backend_provider);
        Self::spawn_blocking_storage_with_cx_with_join_error(cx, "Task join error", move || {
            super::with_provider_fresh_read_backend(
                provider.as_ref(),
                db_path.as_str(),
                |backend| detection_capture_backend(backend, &epoch, event_id, pane_id, &pane_uuid),
            )
        })
        .await
    }
}

#[cfg(feature = "web")]
fn detection_capture_backend(
    backend: &dyn StorageBackend,
    epoch: &str,
    event_id: i64,
    pane_id: u64,
    pane_uuid: &str,
) -> Result<Option<DetectionCapture>> {
    let Ok(sql_pane) = i64::try_from(pane_id) else {
        return Ok(None);
    };
    // Bind both independent epochs, the event and its source in a single
    // read. The current panes table may already describe another terminal.
    let row = backend
        .query_row_cells(
            "SELECT s.id, s.captured_at, s.content_len, stream.cursor_epoch
         FROM events e
         JOIN output_segments s ON s.id = e.segment_id AND s.pane_id = e.pane_id
         JOIN output_segment_captures c ON c.segment_id = s.id
         JOIN pane_capture_bindings b ON b.capture_uuid = c.capture_uuid AND b.pane_id = s.pane_id
         JOIN event_retention_state ev ON ev.singleton = 1 AND ev.cursor_epoch = ?1
             AND e.id <= ev.max_event_id
         JOIN segment_stream_state stream ON stream.singleton = 1 AND s.id <= stream.max_segment_id
         WHERE e.id = ?2 AND e.pane_id = ?3 AND b.capture_uuid = ?4",
            &[
                ToSqlValue::Text(epoch),
                ToSqlValue::Integer(event_id),
                ToSqlValue::Integer(sql_pane),
                ToSqlValue::Text(pane_uuid),
            ],
        )
        .map_err(|err| storage_backend_error("Resolve detection capture", err))?;
    let Some(row) = row else { return Ok(None) };
    let reader = CellRowReader::new(&row);
    let number = |index| {
        reader
            .i64(index)
            .map_err(|err| storage_backend_error("Read detection capture", err))
    };
    let id = number(0)?;
    let captured_at = number(1)?;
    let content_len = number(2)?;
    let stream_epoch = reader
        .string(3)
        .map_err(|err| storage_backend_error("Read capture epoch", err))?;
    if id <= 0
        || captured_at < 0
        || content_len < 0
        || stream_epoch.len() != 32
        || !stream_epoch
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err(StorageError::Database("invalid detection capture metadata".into()).into());
    }
    Ok(Some(DetectionCapture {
        event_id: event_id.to_string(),
        event_epoch: epoch.to_owned(),
        pane_id: pane_id.to_string(),
        pane_uuid: pane_uuid.to_owned(),
        segment_id: id.to_string(),
        captured_at: captured_at.to_string(),
        content_len: content_len.to_string(),
        capture_cursor: format!("delta-v2:{stream_epoch}:pane:{pane_id}:{}", id - 1),
    }))
}

impl StorageHandle {
    /// Search retained output with each hit bound to its database epoch.
    ///
    /// The result limit is at most 1,000. Each epoch is read in the same SQL
    /// statement as the returned segment and snippet. This identifies retained
    /// capture lineage, not immutable original bytes or complete history.
    /// An optional capture UUID requires `options.pane_id` and restricts every
    /// search stage to that recorded lifetime, never the current pane registry.
    pub async fn search_captures_with_cx(
        &self,
        cx: &crate::cx::Cx,
        query: &str,
        options: SearchOptions,
        pane_uuid: Option<&str>,
    ) -> Result<Vec<CaptureSearchResult>> {
        Self::checkpoint_storage_operation(cx, "search_captures")?;
        validate_capture_search_scope(&options, pane_uuid)?;
        let db_path = Arc::clone(&self.db_path);
        let provider = Arc::clone(&self.backend_provider);
        let query = query.to_string();
        let pane_uuid = pane_uuid.map(str::to_owned);
        Self::spawn_blocking_storage_with_cx_with_join_error(cx, "Task join error", move || {
            super::with_provider_fresh_read_backend(
                provider.as_ref(),
                db_path.as_str(),
                |backend| search_captures_backend(backend, &query, &options, pane_uuid.as_deref()),
            )
        })
        .await
    }

    /// Page retained matches by `(captured_at DESC, id DESC)` rather than by
    /// relevance. New appends cannot move the insertion horizon established
    /// by the first page. Every request applies its pane/zone/time scope
    /// before selecting the page, and reads capture authority and text in
    /// one SQL statement. A replaced database invalidates the cursor even
    /// when the replacement contains no matching rows.
    pub async fn search_captures_page_with_cx(
        &self,
        cx: &crate::cx::Cx,
        query: &str,
        options: SearchOptions,
        pane_uuid: Option<&str>,
        cursor: Option<CaptureSearchCursor>,
    ) -> Result<CaptureSearchPage> {
        Self::checkpoint_storage_operation(cx, "search_captures_page")?;
        validate_capture_search_scope(&options, pane_uuid)?;
        validate_capture_search_page(&options, cursor.as_ref())?;
        let db_path = Arc::clone(&self.db_path);
        let provider = Arc::clone(&self.backend_provider);
        let query = query.to_string();
        let pane_uuid = pane_uuid.map(str::to_owned);
        let read_cx = cx.clone();
        Self::spawn_blocking_storage_with_cx_with_join_error(cx, "Task join error", move || {
            Self::checkpoint_storage_operation(&read_cx, "search_captures_page")?;
            let page = super::with_provider_fresh_read_backend(
                provider.as_ref(),
                db_path.as_str(),
                |backend| {
                    search_captures_page_backend(
                        backend,
                        &query,
                        &options,
                        pane_uuid.as_deref(),
                        cursor.as_ref(),
                    )
                },
            )?;
            Self::checkpoint_storage_operation(&read_cx, "search_captures_page")?;
            Ok(page)
        })
        .await
    }
}

fn canonical_capture_search_epoch(epoch: &str) -> bool {
    epoch.len() == 32
        && epoch
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn validate_capture_search_scope(options: &SearchOptions, pane_uuid: Option<&str>) -> Result<()> {
    options.validate_pane_scope()?;
    if pane_uuid
        .is_some_and(|uuid| options.pane_id.is_none() || !canonical_capture_search_epoch(uuid))
    {
        return Err(StorageError::FtsQueryError(
            "capture UUID must be 32 lowercase hexadecimal digits paired with a pane ID"
                .to_string(),
        )
        .into());
    }
    Ok(())
}

fn capture_scope_joins(pane_uuid: Option<&str>) -> &'static str {
    if pane_uuid.is_some() {
        CAPTURE_SCOPE_JOINS
    } else {
        ""
    }
}

fn append_capture_search_filters(
    sql: &mut String,
    params: &mut Vec<ToSqlValue<'_>>,
    options: &SearchOptions,
    pane_uuid: Option<&str>,
) -> Result<()> {
    append_search_filter_backend_params(sql, params, options)?;
    if let Some(uuid) = pane_uuid {
        sql.push_str(" AND search_capture.capture_uuid = ?");
        params.push(ToSqlValue::OwnedText(uuid.to_owned()));
    }
    Ok(())
}

fn read_capture_pane_uuid(row: &[SqlCell], column: usize) -> Result<Option<String>> {
    let uuid = CellRowReader::new(row)
        .optional_string(column)
        .map_err(|err| storage_backend_error("Read capture search pane UUID", err))?;
    if uuid
        .as_deref()
        .is_some_and(|uuid| !canonical_capture_search_epoch(uuid))
    {
        return Err(StorageError::Database("invalid capture search pane UUID".to_string()).into());
    }
    Ok(uuid)
}

fn validate_capture_search_page(
    options: &SearchOptions,
    cursor: Option<&CaptureSearchCursor>,
) -> Result<usize> {
    options.validate_pane_scope()?;
    let limit = options.limit.unwrap_or(100);
    if !(1..=CAPTURE_SEARCH_MAX_RESULTS).contains(&limit) {
        return Err(StorageError::FtsQueryError(
            "capture search page limit must be between 1 and 1000".to_string(),
        )
        .into());
    }
    if cursor.is_some_and(|cursor| {
        !canonical_capture_search_epoch(&cursor.cursor_epoch)
            || cursor.max_segment_id < 0
            || cursor.before.as_ref().is_some_and(|before| {
                before.captured_at < 0
                    || before.segment_id <= 0
                    || before.segment_id > cursor.max_segment_id
            })
    }) {
        return Err(StorageError::Database(CAPTURE_SEARCH_CURSOR_INVALID.to_string()).into());
    }
    Ok(limit)
}

fn search_captures_page_backend(
    backend: &dyn StorageBackend,
    query: &str,
    options: &SearchOptions,
    pane_uuid: Option<&str>,
    cursor: Option<&CaptureSearchCursor>,
) -> Result<CaptureSearchPage> {
    validate_capture_search_scope(options, pane_uuid)?;
    let limit = validate_capture_search_page(options, cursor)?;
    ensure_fts_search_ready_backend(backend)?;

    // Scope the initial horizon as well as the returned rows. In particular,
    // an inaccessible pane cannot affect the continuation's metadata.
    // Start a scoped horizon from the indexed capture associations. SQLite
    // may otherwise choose the reusable pane ID first and scan every newer
    // lifetime before finding this capture's last segment.
    let capture_joins = capture_scope_joins(pane_uuid);
    let mut scope_sql = if pane_uuid.is_some() {
        String::from(
            "SELECT COALESCE(MAX(search_capture.segment_id), 0)
             FROM output_segment_captures search_capture
             CROSS JOIN pane_capture_bindings search_binding
               ON search_binding.capture_uuid = search_capture.capture_uuid
             CROSS JOIN output_segments s ON s.id = search_capture.segment_id
               AND search_binding.pane_id = s.pane_id
             WHERE 1=1",
        )
    } else {
        String::from("SELECT COALESCE(MAX(s.id), 0) FROM output_segments s WHERE 1=1")
    };
    let mut params = Vec::new();
    append_capture_search_filters(&mut scope_sql, &mut params, options, pane_uuid)?;
    params.push(match cursor {
        Some(cursor) => ToSqlValue::Integer(cursor.max_segment_id),
        None => ToSqlValue::Null,
    });
    let horizon_param = params.len();
    params.push(ToSqlValue::Text(query));
    let query_param = params.len();
    let mut page_sql = format!(
        "SELECT s.id, s.captured_at
         FROM output_segments s
         JOIN output_segments_fts ON s.id = output_segments_fts.rowid
         {capture_joins}
         WHERE output_segments_fts MATCH ?{query_param}
           AND s.id <= COALESCE(?{horizon_param}, (SELECT scoped_max FROM search_snapshot))"
    );
    append_capture_search_filters(&mut page_sql, &mut params, options, pane_uuid)?;
    if let Some(cursor) = cursor {
        params.push(ToSqlValue::Text(&cursor.cursor_epoch));
        let epoch_param = params.len();
        // Refuse a stale source before hydrating any of its text. The
        // authority sentinel still lets the decoder report explicit expiry.
        page_sql.push_str(&format!(
            " AND (SELECT cursor_epoch FROM search_snapshot) = ?{epoch_param}
              AND (SELECT max_segment_id FROM search_snapshot) >= ?{horizon_param}"
        ));
    }
    if let Some(before) = cursor.and_then(|cursor| cursor.before.as_ref()) {
        params.push(ToSqlValue::Integer(before.captured_at));
        let time_param = params.len();
        params.push(ToSqlValue::Integer(before.segment_id));
        let id_param = params.len();
        page_sql.push_str(&format!(
            " AND (s.captured_at < ?{time_param}
                    OR (s.captured_at = ?{time_param} AND s.id < ?{id_param}))"
        ));
    }
    params.push(ToSqlValue::Integer(usize_to_i64(limit + 1, "limit")?));
    let limit_param = params.len();
    page_sql.push_str(&format!(
        " ORDER BY s.captured_at DESC, s.id DESC LIMIT ?{limit_param}"
    ));

    let include_snippets = options.include_snippets.unwrap_or(true);
    let include_highlights = include_snippets && options.include_highlights.unwrap_or(true);
    let (snippet_column, highlight_column) = if include_snippets {
        params.push(ToSqlValue::Text(
            options.highlight_prefix.as_deref().unwrap_or(">>>"),
        ));
        let prefix_param = params.len();
        params.push(ToSqlValue::Text(
            options.highlight_suffix.as_deref().unwrap_or("<<<"),
        ));
        let suffix_param = params.len();
        params.push(ToSqlValue::Integer(usize_to_i64(
            options.snippet_max_tokens.unwrap_or(64),
            "max_tokens",
        )?));
        let tokens_param = params.len();
        (
            format!(
                "snippet(output_segments_fts, 0, ?{prefix_param}, ?{suffix_param}, '...', ?{tokens_param})"
            ),
            if include_highlights {
                format!("highlight(output_segments_fts, 0, ?{prefix_param}, ?{suffix_param})")
            } else {
                "NULL".to_string()
            },
        )
    } else {
        ("NULL".to_string(), "NULL".to_string())
    };

    // MATERIALIZED bounds snippet/highlight work to limit + 1 hits. The
    // sentinel reads authority even on an empty page, and UNION ALL keeps
    // authority, ordering, and text on the same SQLite snapshot. No unscoped
    // FTS syntax-probe query runs before the authorized search.
    let sql = format!(
        "WITH search_snapshot AS MATERIALIZED (
             SELECT cursor_epoch, max_segment_id, ({scope_sql}) AS scoped_max
             FROM segment_stream_state WHERE singleton = 1
         ), search_page AS MATERIALIZED ({page_sql})
         SELECT 0 AS row_kind, s.id AS id, s.pane_id, s.seq, s.content,
                s.content_len, s.content_hash, s.captured_at AS captured_at,
                {snippet_column} AS snippet, {highlight_column} AS highlight,
                0.0 AS score,
                NULL AS cursor_epoch, NULL AS max_segment_id, NULL AS scoped_max,
                {CAPTURE_PANE_UUID_COLUMN} AS pane_uuid
         FROM search_page AS page
         CROSS JOIN output_segments AS s ON s.id = page.id
         CROSS JOIN output_segments_fts ON output_segments_fts.rowid = s.id
         WHERE output_segments_fts MATCH ?{query_param}
         UNION ALL
         SELECT 1 AS row_kind, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
                NULL, NULL, NULL, cursor_epoch, max_segment_id, scoped_max, NULL
         FROM search_snapshot
         ORDER BY row_kind ASC, captured_at DESC, id DESC"
    );
    let rows = backend
        .query_map_cells(&sql, &params)
        .map_err(|err| StorageError::FtsQueryError(format!("Capture search page failed: {err}")))?;
    decode_capture_search_page(rows, options, pane_uuid, cursor, limit)
}

fn decode_capture_search_page(
    rows: Vec<Vec<SqlCell>>,
    options: &SearchOptions,
    pane_uuid: Option<&str>,
    cursor: Option<&CaptureSearchCursor>,
    limit: usize,
) -> Result<CaptureSearchPage> {
    if rows.len() > limit + 2 {
        return Err(StorageError::Database("oversized capture search page".to_string()).into());
    }
    let mut results = Vec::with_capacity(rows.len().min(limit + 1));
    let mut authority = None;
    for row in &rows {
        let reader = CellRowReader::new(row);
        let kind = reader
            .i64(0)
            .map_err(|err| storage_backend_error("Read capture search row kind", err))?;
        match kind {
            0 if authority.is_none() => {
                let cells = row.get(1..11).ok_or_else(|| {
                    StorageError::Database("invalid capture search row".to_string())
                })?;
                results.push((
                    search_result_from_backend_cells(cells)?,
                    read_capture_pane_uuid(row, 14)?,
                ));
            }
            1 if authority.is_none() => {
                authority = Some((
                    reader
                        .string(11)
                        .map_err(|err| storage_backend_error("Read capture search epoch", err))?,
                    reader.i64(12).map_err(|err| {
                        storage_backend_error("Read capture search high-water mark", err)
                    })?,
                    reader.i64(13).map_err(|err| {
                        storage_backend_error("Read capture search scoped high-water mark", err)
                    })?,
                ));
            }
            _ => {
                return Err(
                    StorageError::Database("invalid capture search page".to_string()).into(),
                );
            }
        }
    }
    let (epoch, high_water, scoped_high_water) = authority
        .ok_or_else(|| StorageError::Database("missing capture search authority".to_string()))?;
    if !canonical_capture_search_epoch(&epoch)
        || high_water < 0
        || scoped_high_water < 0
        || scoped_high_water > high_water
    {
        return Err(StorageError::Database("invalid capture search authority".to_string()).into());
    }
    if cursor
        .is_some_and(|cursor| cursor.cursor_epoch != epoch || cursor.max_segment_id > high_water)
    {
        return Err(StorageError::Database(CAPTURE_SEARCH_CURSOR_EXPIRED.to_string()).into());
    }
    let page_cursor = cursor.cloned().unwrap_or_else(|| CaptureSearchCursor {
        cursor_epoch: epoch,
        max_segment_id: scoped_high_water,
        before: None,
    });
    let mut previous = page_cursor.before.clone();
    for (result, capture_uuid) in &results {
        let segment = &result.segment;
        if segment.id <= 0
            || segment.id > page_cursor.max_segment_id
            || segment.captured_at < 0
            || !result.score.is_finite()
            || pane_uuid.is_some_and(|uuid| capture_uuid.as_deref() != Some(uuid))
            || options
                .pane_id
                .is_some_and(|pane_id| pane_id != segment.pane_id)
            || options
                .pane_ids
                .as_ref()
                .is_some_and(|panes| !panes.contains(segment.pane_id))
            || options
                .since
                .is_some_and(|since| segment.captured_at < since)
            || options
                .until
                .is_some_and(|until| segment.captured_at > until)
            || previous.as_ref().is_some_and(|previous| {
                (segment.captured_at, segment.id) >= (previous.captured_at, previous.segment_id)
            })
        {
            return Err(
                StorageError::Database("inconsistent capture search page".to_string()).into(),
            );
        }
        previous = Some(CaptureSearchPosition {
            captured_at: segment.captured_at,
            segment_id: segment.id,
        });
    }
    let has_more = results.len() > limit;
    results.truncate(limit);
    let next_cursor = if has_more {
        let (last, _) = results.last().ok_or_else(|| {
            StorageError::Database("missing capture search continuation boundary".to_string())
        })?;
        Some(CaptureSearchCursor {
            before: Some(CaptureSearchPosition {
                captured_at: last.segment.captured_at,
                segment_id: last.segment.id,
            }),
            ..page_cursor.clone()
        })
    } else {
        None
    };
    Ok(CaptureSearchPage {
        results: results
            .into_iter()
            .map(|(result, pane_uuid)| CaptureSearchResult {
                result,
                cursor_epoch: page_cursor.cursor_epoch.clone(),
                pane_uuid,
            })
            .collect(),
        page_cursor,
        next_cursor,
    })
}

fn search_captures_backend(
    backend: &dyn StorageBackend,
    query: &str,
    options: &SearchOptions,
    pane_uuid: Option<&str>,
) -> Result<Vec<CaptureSearchResult>> {
    validate_capture_search_scope(options, pane_uuid)?;
    let limit = options.limit.unwrap_or(100);
    if limit > CAPTURE_SEARCH_MAX_RESULTS {
        return Err(StorageError::FtsQueryError(
            "capture search result limit exceeds 1000".to_string(),
        )
        .into());
    }
    ensure_fts_search_ready_backend(backend)?;
    validate_fts_query_backend(backend, query)?;

    if !options.include_snippets.unwrap_or(true) {
        return search_captures_rank_only_backend(backend, query, options, pane_uuid, limit);
    }
    let ranked = rank_captures_backend(backend, query, options, pane_uuid, limit)?;
    if ranked.is_empty() {
        return Ok(Vec::new());
    }
    if ranked.len() > limit
        || ranked
            .iter()
            .any(|(id, score)| *id <= 0 || !score.is_finite())
    {
        return Err(StorageError::Database("invalid capture search rank page".to_string()).into());
    }
    let mut hydrated = hydrate_captures_backend(backend, query, options, pane_uuid, &ranked)?;
    let mut results = Vec::with_capacity(ranked.len());
    for (id, score) in ranked {
        if let Some(mut hit) = hydrated.remove(&id) {
            hit.result.score = score;
            results.push(hit);
        }
    }
    if !hydrated.is_empty() {
        return Err(StorageError::Database("unranked capture search row".to_string()).into());
    }
    Ok(results)
}

fn rank_captures_backend(
    backend: &dyn StorageBackend,
    query: &str,
    options: &SearchOptions,
    pane_uuid: Option<&str>,
    limit: usize,
) -> Result<Vec<(i64, f64)>> {
    if pane_uuid.is_none() {
        return search_fts_rank_stage_backend(backend, query, options, limit);
    }
    let mut sql = format!(
        "SELECT s.id, bm25(output_segments_fts) AS score, s.captured_at
         FROM output_segments s
         JOIN output_segments_fts fts ON s.id = fts.rowid
         {CAPTURE_SCOPE_JOINS}
         WHERE output_segments_fts MATCH ?1"
    );
    let mut params = vec![ToSqlValue::Text(query)];
    append_capture_search_filters(&mut sql, &mut params, options, pane_uuid)?;
    sql.push_str(" ORDER BY score ASC, s.captured_at ASC, s.id ASC LIMIT ?");
    params.push(ToSqlValue::Integer(usize_to_i64(limit, "limit")?));
    backend
        .query_map_cells(&sql, &params)
        .map_err(|err| StorageError::FtsQueryError(format!("Capture rank query failed: {err}")))?
        .into_iter()
        .map(|row| {
            let reader = CellRowReader::new(&row);
            Ok((
                reader
                    .i64(0)
                    .map_err(|err| storage_backend_error("Capture rank row id", err))?,
                reader
                    .f64(1)
                    .map_err(|err| storage_backend_error("Capture rank row score", err))?,
            ))
        })
        .collect()
}

fn hydrate_captures_backend(
    backend: &dyn StorageBackend,
    query: &str,
    options: &SearchOptions,
    pane_uuid: Option<&str>,
    ranked: &[(i64, f64)],
) -> Result<HashMap<i64, CaptureSearchResult>> {
    let placeholders = std::iter::repeat_n("?", ranked.len())
        .collect::<Vec<_>>()
        .join(",");
    let prefix = options.highlight_prefix.as_deref().unwrap_or(">>>");
    let suffix = options.highlight_suffix.as_deref().unwrap_or("<<<");
    let include_highlights = options.include_highlights.unwrap_or(true);
    let highlight_column = if include_highlights {
        "highlight(output_segments_fts, 0, ?, ?) AS highlight"
    } else {
        "NULL AS highlight"
    };
    let capture_joins = capture_scope_joins(pane_uuid);
    let mut sql = format!(
        "SELECT s.id, s.pane_id, s.seq, s.content, s.content_len, s.content_hash, s.captured_at,
                snippet(output_segments_fts, 0, ?, ?, '...', ?) AS snippet,
                {highlight_column}, {CAPTURE_AUTHORITY_COLUMNS}, {CAPTURE_PANE_UUID_COLUMN}
         FROM output_segments s
         JOIN output_segments_fts fts ON s.id = fts.rowid
         {capture_joins}
         WHERE output_segments_fts MATCH ? AND s.id IN ({placeholders})"
    );
    let mut params = vec![
        ToSqlValue::Text(prefix),
        ToSqlValue::Text(suffix),
        ToSqlValue::Integer(usize_to_i64(
            options.snippet_max_tokens.unwrap_or(64),
            "max_tokens",
        )?),
    ];
    if include_highlights {
        params.push(ToSqlValue::Text(prefix));
        params.push(ToSqlValue::Text(suffix));
    }
    params.push(ToSqlValue::Text(query));
    for (id, _) in ranked {
        params.push(ToSqlValue::Integer(*id));
    }
    // Ranking and hydration are distinct reads. Recheck the requested scope
    // against the actual row returned with its epoch, including mutable zones.
    append_capture_search_filters(&mut sql, &mut params, options, pane_uuid)?;
    let rows = backend
        .query_map_cells(&sql, &params)
        .map_err(|err| storage_backend_error("Hydrate capture search rows", err))?;
    let mut results = HashMap::with_capacity(ranked.len());
    for row in rows {
        let reader = CellRowReader::new(&row);
        let result = SearchResult {
            segment: segment_from_backend_cells(&row)?,
            snippet: reader
                .optional_string(7)
                .map_err(|err| storage_backend_error("Read capture search snippet", err))?,
            highlight: reader
                .optional_string(8)
                .map_err(|err| storage_backend_error("Read capture search highlight", err))?,
            score: 0.0,
        };
        let hit = bind_capture_result(result, &row, 9)?;
        if results.insert(hit.result.segment.id, hit).is_some() {
            return Err(StorageError::Database("duplicate capture search row".to_string()).into());
        }
    }
    Ok(results)
}

fn search_captures_rank_only_backend(
    backend: &dyn StorageBackend,
    query: &str,
    options: &SearchOptions,
    pane_uuid: Option<&str>,
    limit: usize,
) -> Result<Vec<CaptureSearchResult>> {
    let capture_joins = capture_scope_joins(pane_uuid);
    let mut sql = format!(
        "SELECT s.id, s.pane_id, s.seq, s.content, s.content_len, s.content_hash, s.captured_at,
                NULL AS snippet, NULL AS highlight, bm25(output_segments_fts) AS score,
                {CAPTURE_AUTHORITY_COLUMNS}, {CAPTURE_PANE_UUID_COLUMN}
         FROM output_segments s
         JOIN output_segments_fts fts ON s.id = fts.rowid
         {capture_joins}
         WHERE output_segments_fts MATCH ?1"
    );
    let mut params = vec![ToSqlValue::Text(query)];
    append_capture_search_filters(&mut sql, &mut params, options, pane_uuid)?;
    sql.push_str(" ORDER BY score ASC, s.captured_at ASC, s.id ASC LIMIT ?");
    params.push(ToSqlValue::Integer(usize_to_i64(limit, "limit")?));
    let rows = backend
        .query_map_cells(&sql, &params)
        .map_err(|err| storage_backend_error("Query capture search rows", err))?;
    if rows.len() > limit {
        return Err(StorageError::Database("oversized capture search page".to_string()).into());
    }
    rows.into_iter()
        .map(|row| {
            let result = search_result_from_backend_cells(&row)?;
            bind_capture_result(result, &row, 10)
        })
        .collect()
}

fn bind_capture_result(
    result: SearchResult,
    row: &[SqlCell],
    authority_start: usize,
) -> Result<CaptureSearchResult> {
    let reader = CellRowReader::new(row);
    // Scalar authority columns stay NULL if the singleton is absent. A cross
    // join would instead hide otherwise matching rows as an empty search.
    let cursor_epoch = reader
        .string(authority_start)
        .map_err(|err| storage_backend_error("Read capture search epoch", err))?;
    let high_water = reader
        .i64(authority_start + 1)
        .map_err(|err| storage_backend_error("Read capture search high-water mark", err))?;
    if cursor_epoch.len() != 32
        || !cursor_epoch
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        || result.segment.id <= 0
        || result.segment.id > high_water
        || !result.score.is_finite()
    {
        return Err(StorageError::Database("invalid capture search authority".to_string()).into());
    }
    Ok(CaptureSearchResult {
        result,
        cursor_epoch,
        pane_uuid: read_capture_pane_uuid(row, authority_start + 2)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage_backend_helpers::execute_typed;
    use crate::storage_backend_trait::RusqliteBackend;

    fn fixture(content: &str) -> RusqliteBackend {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::storage::migrations::initialize_schema(&conn).unwrap();
        let backend = RusqliteBackend::new(conn).unwrap();
        backend
            .execute_batch(
                "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed)
                 VALUES (7, 'local', 1000, 1000, 1);",
            )
            .unwrap();
        execute_typed(
            &backend,
            "INSERT INTO output_segments (pane_id, seq, content, content_len, captured_at)
             VALUES (7, 0, ?1, ?2, 1000)",
            &[
                ToSqlValue::Text(content),
                ToSqlValue::Integer(i64::try_from(content.len()).unwrap()),
            ],
        )
        .unwrap();
        backend
    }

    fn append_history_fixture(
        backend: &RusqliteBackend,
        id: i64,
        pane_id: i64,
        captured_at: i64,
        zone_type: &str,
    ) {
        execute_typed(
            backend,
            "INSERT OR IGNORE INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed)
             VALUES (?1, 'local', 1000, 1000, 1)",
            &[ToSqlValue::Integer(pane_id)],
        )
        .unwrap();
        execute_typed(
            backend,
            "INSERT INTO output_segments
             (id, pane_id, seq, content, content_len, captured_at, zone_type)
             VALUES (?1, ?2, ?1, 'needle retained', 15, ?3, ?4)",
            &[
                ToSqlValue::Integer(id),
                ToSqlValue::Integer(pane_id),
                ToSqlValue::Integer(captured_at),
                ToSqlValue::Text(zone_type),
            ],
        )
        .unwrap();
    }

    fn page_ids(page: &CaptureSearchPage) -> Vec<i64> {
        page.results
            .iter()
            .map(|hit| hit.result.segment.id)
            .collect()
    }

    const ORIGINAL_CAPTURE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const REPLACEMENT_CAPTURE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn reused_pane_fixture() -> RusqliteBackend {
        // The replacement wins the unscoped rank and newest-first queries.
        // Filtering only after LIMIT would wrongly return an empty page.
        let backend = fixture("needle");
        append_history_fixture(&backend, 2, 7, 2000, "output");
        append_history_fixture(&backend, 3, 7, 3000, "output");
        append_history_fixture(&backend, 4, 7, 4000, "output");
        append_history_fixture(&backend, 5, 8, 5000, "output");
        backend
            .execute_batch(
                "INSERT INTO pane_capture_bindings (capture_uuid, pane_id, created_at)
                 VALUES ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 7, 1000),
                        ('bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 7, 2000),
                        ('cccccccccccccccccccccccccccccccc', 8, 1000);
                 INSERT INTO output_segment_captures (segment_id, capture_uuid)
                 VALUES (1, 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'),
                        (2, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'),
                        (3, 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'),
                        (5, 'cccccccccccccccccccccccccccccccc');
                 UPDATE panes SET pane_uuid = 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'
                 WHERE pane_id = 7;",
            )
            .unwrap();
        backend
    }

    #[test]
    fn exact_capture_scope_precedes_rank_limit_with_and_without_snippets() {
        let backend = reused_pane_fixture();
        for snippets in [false, true] {
            let options = SearchOptions {
                pane_id: Some(7),
                limit: Some(1),
                include_snippets: Some(snippets),
                ..SearchOptions::default()
            };
            let hits =
                search_captures_backend(&backend, "needle", &options, Some(ORIGINAL_CAPTURE))
                    .unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].result.segment.id, 2);
            assert_eq!(hits[0].pane_uuid.as_deref(), Some(ORIGINAL_CAPTURE));
            assert_eq!(hits[0].result.snippet.is_some(), snippets);
            let replacement =
                search_captures_backend(&backend, "needle", &options, Some(REPLACEMENT_CAPTURE))
                    .unwrap();
            assert_eq!(replacement.len(), 1);
            assert_eq!(replacement[0].result.segment.id, 1);
            assert_eq!(
                replacement[0].pane_uuid.as_deref(),
                Some(REPLACEMENT_CAPTURE)
            );

            let all = search_captures_backend(
                &backend,
                "needle",
                &SearchOptions {
                    limit: Some(10),
                    ..options
                },
                None,
            )
            .unwrap();
            assert_eq!(all.len(), 4);
            assert!(
                all.iter()
                    .any(|hit| hit.result.segment.id == 4 && hit.pane_uuid.is_none())
            );
            assert!(all.iter().any(|hit| {
                hit.result.segment.id == 2 && hit.pane_uuid.as_deref() == Some(ORIGINAL_CAPTURE)
            }));
        }
    }

    #[test]
    fn exact_capture_pages_keep_their_own_horizon_across_pane_reuse_and_appends() {
        let backend = reused_pane_fixture();
        append_history_fixture(&backend, 6, 7, 2000, "output");
        append_history_fixture(&backend, 7, 7, 6000, "output");
        backend
            .execute_batch(
                "INSERT INTO output_segment_captures (segment_id, capture_uuid)
                 VALUES (6, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'),
                        (7, 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb');",
            )
            .unwrap();
        let options = SearchOptions {
            pane_id: Some(7),
            limit: Some(1),
            ..SearchOptions::default()
        };
        let first = search_captures_page_backend(
            &backend,
            "needle",
            &options,
            Some(ORIGINAL_CAPTURE),
            None,
        )
        .unwrap();
        assert_eq!(page_ids(&first), [6]);
        assert_eq!(first.page_cursor.max_segment_id, 6);
        assert_eq!(
            first.results[0].pane_uuid.as_deref(),
            Some(ORIGINAL_CAPTURE)
        );

        append_history_fixture(&backend, 8, 7, 1000, "output");
        backend
            .execute(
                "INSERT INTO output_segment_captures (segment_id, capture_uuid)
                 VALUES (8, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa')",
            )
            .unwrap();
        let second = search_captures_page_backend(
            &backend,
            "needle",
            &options,
            Some(ORIGINAL_CAPTURE),
            first.next_cursor.as_ref(),
        )
        .unwrap();
        assert_eq!(page_ids(&second), [2]);
        assert!(second.next_cursor.is_none());
        assert_eq!(second.page_cursor.max_segment_id, 6);
        assert_eq!(
            second.results[0].pane_uuid.as_deref(),
            Some(ORIGINAL_CAPTURE)
        );
        let fresh = search_captures_page_backend(
            &backend,
            "needle",
            &options,
            Some(ORIGINAL_CAPTURE),
            None,
        )
        .unwrap();
        assert_eq!(fresh.page_cursor.max_segment_id, 8);
    }

    #[test]
    fn exact_capture_scope_never_falls_back_to_numeric_or_unidentified_history() {
        let backend = reused_pane_fixture();
        let options = SearchOptions {
            pane_id: Some(7),
            ..SearchOptions::default()
        };
        for (options, uuid) in [
            (options.clone(), "dddddddddddddddddddddddddddddddd"),
            (
                SearchOptions {
                    pane_id: Some(8),
                    ..options.clone()
                },
                ORIGINAL_CAPTURE,
            ),
            (
                SearchOptions {
                    pane_ids: Some(crate::storage_pane_id_set::PaneIdSet::from_iter([8])),
                    ..options.clone()
                },
                ORIGINAL_CAPTURE,
            ),
            (
                SearchOptions {
                    since: Some(2500),
                    ..options.clone()
                },
                ORIGINAL_CAPTURE,
            ),
            (
                SearchOptions {
                    until: Some(1500),
                    ..options.clone()
                },
                ORIGINAL_CAPTURE,
            ),
            (
                SearchOptions {
                    zone_type: Some("prompt".into()),
                    ..options.clone()
                },
                ORIGINAL_CAPTURE,
            ),
        ] {
            let hits = search_captures_backend(&backend, "needle", &options, Some(uuid)).unwrap();
            assert!(hits.is_empty());
            let page = search_captures_page_backend(&backend, "needle", &options, Some(uuid), None)
                .unwrap();
            assert!(page.results.is_empty());
            assert_eq!(page.page_cursor.max_segment_id, 0);
            assert!(page.next_cursor.is_none());
        }
        for invalid in ["", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", "not-a-capture", "é"] {
            assert!(search_captures_backend(&backend, "needle", &options, Some(invalid)).is_err());
            assert!(
                search_captures_page_backend(&backend, "needle", &options, Some(invalid), None)
                    .is_err()
            );
        }
        assert!(
            search_captures_backend(
                &backend,
                "needle",
                &SearchOptions::default(),
                Some(ORIGINAL_CAPTURE)
            )
            .is_err()
        );
    }

    #[test]
    fn capture_hydration_rechecks_association_and_rejects_cross_pane_bindings() {
        let backend = reused_pane_fixture();
        let options = SearchOptions {
            pane_id: Some(7),
            ..SearchOptions::default()
        };
        let ranked =
            rank_captures_backend(&backend, "needle", &options, Some(ORIGINAL_CAPTURE), 10)
                .unwrap();
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].0, 2);
        backend
            .execute_batch(
                "UPDATE output_segment_captures
             SET capture_uuid = 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb' WHERE segment_id = 2;
             UPDATE output_segment_captures
             SET capture_uuid = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' WHERE segment_id = 5;",
            )
            .unwrap();
        let hydrated = hydrate_captures_backend(
            &backend,
            "needle",
            &options,
            Some(ORIGINAL_CAPTURE),
            &ranked,
        )
        .unwrap();
        assert!(hydrated.is_empty());
        let crossed = SearchOptions {
            pane_id: Some(8),
            ..options
        };
        assert!(
            search_captures_backend(&backend, "needle", &crossed, Some(ORIGINAL_CAPTURE))
                .unwrap()
                .is_empty()
        );
        let page = search_captures_page_backend(
            &backend,
            "needle",
            &crossed,
            Some(ORIGINAL_CAPTURE),
            None,
        )
        .unwrap();
        assert!(page.results.is_empty());
        assert_eq!(page.page_cursor.max_segment_id, 0);
    }

    #[test]
    fn history_pages_preserve_timestamp_ties_and_exclude_concurrent_appends() {
        let backend = fixture("needle original");
        append_history_fixture(&backend, 2, 7, 2000, "output");
        append_history_fixture(&backend, 3, 7, 2000, "output");
        append_history_fixture(&backend, 4, 7, 3000, "output");
        let options = SearchOptions {
            limit: Some(2),
            pane_id: Some(7),
            include_highlights: Some(false),
            ..SearchOptions::default()
        };
        let first = search_captures_page_backend(&backend, "needle", &options, None, None).unwrap();
        assert_eq!(page_ids(&first), [4, 3]);
        assert_eq!(first.page_cursor.max_segment_id, 4);
        assert!(first.page_cursor.before.is_none());
        assert!(first.results.iter().all(|hit| {
            hit.cursor_epoch == first.page_cursor.cursor_epoch
                && hit
                    .result
                    .snippet
                    .as_ref()
                    .is_some_and(|text| text.contains(">>>needle<<<"))
                && hit.result.highlight.is_none()
                && hit.result.score == 0.0
        }));

        // Both a backdated append and a newly captured row must wait until
        // the next search, despite sorting on different sides of the cursor.
        append_history_fixture(&backend, 5, 7, 1500, "output");
        append_history_fixture(&backend, 6, 7, 4000, "output");
        let second = search_captures_page_backend(
            &backend,
            "needle",
            &options,
            None,
            first.next_cursor.as_ref(),
        )
        .unwrap();
        assert_eq!(page_ids(&second), [2, 1]);
        assert_eq!(second.page_cursor.max_segment_id, 4);
        assert!(second.next_cursor.is_none());
        let previous = search_captures_page_backend(
            &backend,
            "needle",
            &options,
            None,
            Some(&first.page_cursor),
        )
        .unwrap();
        assert_eq!(page_ids(&previous), [4, 3]);
        assert_eq!(previous.page_cursor, first.page_cursor);
        let fresh = search_captures_page_backend(&backend, "needle", &options, None, None).unwrap();
        assert_eq!(page_ids(&fresh), [6, 4]);
        assert_eq!(fresh.page_cursor.max_segment_id, 6);
    }

    #[test]
    fn history_page_scope_precedes_horizon_lookahead_and_snippets() {
        let backend = fixture("needle original");
        append_history_fixture(&backend, 2, 7, 2000, "output");
        append_history_fixture(&backend, 3, 8, 3000, "output");
        append_history_fixture(&backend, 4, 7, 2000, "prompt");
        append_history_fixture(&backend, 5, 7, 2500, "output");
        append_history_fixture(&backend, 6, 8, 4000, "output");
        for snippets in [false, true] {
            let options = SearchOptions {
                limit: Some(1),
                pane_id: Some(7),
                pane_ids: Some(crate::storage_pane_id_set::PaneIdSet::from_iter([7])),
                since: Some(1500),
                until: Some(3000),
                zone_type: Some("output".to_string()),
                include_snippets: Some(snippets),
                highlight_prefix: Some("[[".to_string()),
                highlight_suffix: Some("]]".to_string()),
                ..SearchOptions::default()
            };
            let first =
                search_captures_page_backend(&backend, "needle", &options, None, None).unwrap();
            assert_eq!(page_ids(&first), [5]);
            assert_eq!(first.page_cursor.max_segment_id, 5);
            assert_eq!(first.results[0].result.snippet.is_some(), snippets);
            assert_eq!(first.results[0].result.highlight.is_some(), snippets);
            if snippets {
                assert_eq!(
                    first.results[0].result.snippet.as_deref(),
                    Some("[[needle]] retained")
                );
            }
            let second = search_captures_page_backend(
                &backend,
                "needle",
                &options,
                None,
                first.next_cursor.as_ref(),
            )
            .unwrap();
            assert_eq!(page_ids(&second), [2]);
            assert!(second.next_cursor.is_none());
            let denied = SearchOptions {
                pane_ids: Some(crate::storage_pane_id_set::PaneIdSet::from_iter([8])),
                ..options
            };
            let empty =
                search_captures_page_backend(&backend, "needle", &denied, None, None).unwrap();
            assert!(empty.results.is_empty());
            assert!(empty.next_cursor.is_none());
            assert_eq!(empty.page_cursor.max_segment_id, 0);
        }
    }

    #[test]
    fn history_page_authority_survives_empty_results_and_rejects_replacement() {
        let backend = fixture("needle original");
        let options = SearchOptions::default();
        let empty = search_captures_page_backend(&backend, "absent", &options, None, None).unwrap();
        assert!(empty.results.is_empty());
        assert!(empty.next_cursor.is_none());
        assert_eq!(empty.page_cursor.max_segment_id, 1);
        let replacement = fixture("different retained output");
        let error = search_captures_page_backend(
            &replacement,
            "absent",
            &options,
            None,
            Some(&empty.page_cursor),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            crate::Error::Storage(StorageError::Database(message))
                if message == CAPTURE_SEARCH_CURSOR_EXPIRED
        ));

        // Retention may remove the anchor. Its exclusive ordering key still
        // names a safe continuation; no recycled ID is inferred as live.
        append_history_fixture(&backend, 2, 7, 2000, "output");
        let limited = SearchOptions {
            limit: Some(1),
            ..SearchOptions::default()
        };
        let first = search_captures_page_backend(&backend, "needle", &limited, None, None).unwrap();
        backend
            .execute("DELETE FROM output_segments WHERE id = 2")
            .unwrap();
        let after_retention = search_captures_page_backend(
            &backend,
            "needle",
            &limited,
            None,
            first.next_cursor.as_ref(),
        )
        .unwrap();
        assert_eq!(page_ids(&after_retention), [1]);
        assert!(after_retention.next_cursor.is_none());

        backend.execute("DELETE FROM output_segments").unwrap();
        let drained = search_captures_page_backend(
            &backend,
            "needle",
            &limited,
            None,
            Some(&first.page_cursor),
        )
        .unwrap();
        assert!(drained.results.is_empty());
        assert_eq!(drained.page_cursor.max_segment_id, 2);
    }

    #[test]
    fn history_page_bounds_and_cursor_shapes_fail_closed() {
        let backend = fixture("needle original");
        let options = SearchOptions::default();
        let first = search_captures_page_backend(&backend, "needle", &options, None, None).unwrap();
        for limit in [0, CAPTURE_SEARCH_MAX_RESULTS + 1, usize::MAX] {
            let options = SearchOptions {
                limit: Some(limit),
                ..SearchOptions::default()
            };
            assert!(
                search_captures_page_backend(&backend, "needle", &options, None, None).is_err()
            );
        }
        for invalid in [
            CaptureSearchCursor {
                cursor_epoch: "not-an-epoch".to_string(),
                ..first.page_cursor.clone()
            },
            CaptureSearchCursor {
                max_segment_id: -1,
                ..first.page_cursor.clone()
            },
            CaptureSearchCursor {
                before: Some(CaptureSearchPosition {
                    captured_at: -1,
                    segment_id: 1,
                }),
                ..first.page_cursor.clone()
            },
            CaptureSearchCursor {
                before: Some(CaptureSearchPosition {
                    captured_at: 1000,
                    segment_id: 0,
                }),
                ..first.page_cursor.clone()
            },
            CaptureSearchCursor {
                before: Some(CaptureSearchPosition {
                    captured_at: 1000,
                    segment_id: 2,
                }),
                ..first.page_cursor.clone()
            },
        ] {
            let error =
                search_captures_page_backend(&backend, "needle", &options, None, Some(&invalid))
                    .unwrap_err();
            assert!(matches!(
                error,
                crate::Error::Storage(StorageError::Database(message))
                    if message == CAPTURE_SEARCH_CURSOR_INVALID
            ));
        }
        let ahead = CaptureSearchCursor {
            max_segment_id: 2,
            ..first.page_cursor
        };
        assert!(matches!(
            search_captures_page_backend(&backend, "needle", &options, None, Some(&ahead)),
            Err(crate::Error::Storage(StorageError::Database(message)))
                if message == CAPTURE_SEARCH_CURSOR_EXPIRED
        ));
        assert!(matches!(
            search_captures_page_backend(&backend, "\"unterminated", &options, None, None),
            Err(crate::Error::Storage(StorageError::FtsQueryError(_)))
        ));
    }

    #[test]
    fn history_page_keeps_large_segment_ids_exact_and_requires_empty_page_authority() {
        let backend = fixture("needle original");
        append_history_fixture(&backend, i64::MAX, 7, 2000, "output");
        let options = SearchOptions {
            limit: Some(1),
            include_snippets: Some(false),
            ..SearchOptions::default()
        };
        let first = search_captures_page_backend(&backend, "needle", &options, None, None).unwrap();
        assert_eq!(page_ids(&first), [i64::MAX]);
        assert_eq!(first.page_cursor.max_segment_id, i64::MAX);
        let next = first.next_cursor.unwrap();
        assert_eq!(next.before.as_ref().unwrap().segment_id, i64::MAX);
        assert_eq!(
            serde_json::from_str::<CaptureSearchCursor>(&serde_json::to_string(&next).unwrap())
                .unwrap(),
            next
        );
        let second =
            search_captures_page_backend(&backend, "needle", &options, None, Some(&next)).unwrap();
        assert_eq!(page_ids(&second), [1]);
        backend
            .execute_batch(
                "DROP TRIGGER segment_stream_state_delete_guard;
                 DELETE FROM segment_stream_state;",
            )
            .unwrap();
        assert!(search_captures_page_backend(&backend, "absent", &options, None, None).is_err());
    }

    #[test]
    fn colliding_segment_metadata_is_bound_to_distinct_database_epochs() {
        let original = fixture("needle original A");
        let replacement = fixture("needle replaced B");
        for snippets in [false, true] {
            let options = SearchOptions {
                include_snippets: Some(snippets),
                include_highlights: Some(false),
                ..SearchOptions::default()
            };
            let first = search_captures_backend(&original, "needle", &options, None).unwrap();
            let second = search_captures_backend(&replacement, "needle", &options, None).unwrap();
            assert_eq!(first.len(), 1);
            assert_eq!(second.len(), 1);
            assert_eq!(first[0].result.segment.id, second[0].result.segment.id);
            assert_eq!(
                first[0].result.segment.pane_id,
                second[0].result.segment.pane_id
            );
            assert_eq!(
                first[0].result.segment.captured_at,
                second[0].result.segment.captured_at
            );
            assert_eq!(
                first[0].result.segment.content_len,
                second[0].result.segment.content_len
            );
            assert_ne!(first[0].cursor_epoch, second[0].cursor_epoch);
            assert_eq!(first[0].result.segment.content, "needle original A");
            assert_eq!(second[0].result.segment.content, "needle replaced B");
            assert_eq!(first[0].result.snippet.is_some(), snippets);
            assert!(first[0].result.highlight.is_none());
        }
    }

    #[cfg(feature = "web")]
    #[test]
    fn detection_resolves_only_its_retained_capture_after_pane_reuse() {
        let backend = fixture("needle retained");
        let original = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let replacement = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        backend
            .execute_batch(
                "INSERT INTO pane_capture_bindings (capture_uuid, pane_id, created_at)
                 VALUES ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 7, 1000),
                        ('bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 7, 2000);
                 INSERT INTO output_segment_captures (segment_id, capture_uuid)
                 VALUES (1, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa');
                 INSERT INTO events (id, pane_id, rule_id, agent_type, event_type,
                                     severity, confidence, segment_id, detected_at)
                 VALUES (10, 7, 'demo', 'codex', 'match', 'info', 1.0, 1, 1000);
                 UPDATE panes SET pane_uuid = 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb' WHERE pane_id = 7;",
            )
            .unwrap();
        let epoch = crate::storage::event_retention_snapshot_backend(&backend)
            .unwrap()
            .cursor_epoch;
        let stream_epoch = crate::storage::query_segment_stream_snapshot_backend(&backend, Some(7))
            .unwrap()
            .cursor_epoch;
        let lookup = |epoch: &str, pane, uuid: &str| {
            detection_capture_backend(&backend, epoch, 10, pane, uuid).unwrap()
        };
        let target = lookup(&epoch, 7, original).expect("retained original capture");
        assert_eq!(target.pane_uuid, original);
        assert_eq!(target.segment_id, "1");
        assert_eq!(
            target.capture_cursor,
            format!("delta-v2:{stream_epoch}:pane:7:0")
        );
        assert!(lookup(&epoch, 7, replacement).is_none());
        assert!(lookup(&epoch, 8, original).is_none());
        let other = fixture("different database");
        let other_epoch = crate::storage::event_retention_snapshot_backend(&other)
            .unwrap()
            .cursor_epoch;
        assert!(lookup(&other_epoch, 7, original).is_none());

        // A regressed allocation watermark cannot authorize an otherwise
        // exact event and retained segment in the same database epoch.
        backend
            .execute_batch(
                "SAVEPOINT bad_event_watermark;
                 DROP TRIGGER event_retention_state_monotonic_guard;
                 UPDATE event_retention_state SET max_event_id = 9 WHERE singleton = 1;",
            )
            .unwrap();
        assert!(lookup(&epoch, 7, original).is_none());
        backend
            .execute_batch("ROLLBACK TO bad_event_watermark; RELEASE bad_event_watermark;")
            .unwrap();

        backend
            .execute("UPDATE events SET segment_id = NULL WHERE id = 10")
            .unwrap();
        backend
            .execute("DELETE FROM output_segments WHERE id = 1")
            .unwrap();
        assert!(lookup(&epoch, 7, original).is_none());
    }

    #[test]
    fn capture_search_preserves_lexical_filters_order_and_large_ids() {
        let backend = fixture("needle first");
        execute_typed(
            &backend,
            "INSERT INTO output_segments (id, pane_id, seq, content, content_len, captured_at)
             VALUES (?1, 7, 1, 'needle second', 13, 2000)",
            &[ToSqlValue::Integer(i64::MAX)],
        )
        .unwrap();
        for snippets in [false, true] {
            let options = SearchOptions {
                pane_id: Some(7),
                since: Some(1500),
                until: Some(2500),
                limit: Some(1),
                include_snippets: Some(snippets),
                ..SearchOptions::default()
            };
            let hits = search_captures_backend(&backend, "needle", &options, None).unwrap();
            let legacy =
                crate::storage::search_fts_with_snippets_backend(&backend, "needle", &options)
                    .unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].result.segment.id, i64::MAX);
            assert_eq!(
                serde_json::to_value(&hits[0].result).unwrap(),
                serde_json::to_value(&legacy[0]).unwrap()
            );
            let empty = SearchOptions {
                pane_id: Some(8),
                ..options
            };
            assert!(
                search_captures_backend(&backend, "needle", &empty, None)
                    .unwrap()
                    .is_empty()
            );
        }
        let oversized = SearchOptions {
            limit: Some(CAPTURE_SEARCH_MAX_RESULTS + 1),
            ..SearchOptions::default()
        };
        assert!(search_captures_backend(&backend, "needle", &oversized, None).is_err());
    }

    #[test]
    fn hydration_rechecks_zone_scope_after_ranking() {
        let backend = fixture("needle changes zone");
        backend
            .execute("UPDATE output_segments SET zone_type = 'output'")
            .unwrap();
        let options = SearchOptions {
            zone_type: Some("output".to_string()),
            ..SearchOptions::default()
        };
        let ranked =
            crate::storage::search_fts_rank_stage_backend(&backend, "needle", &options, 10)
                .unwrap();
        assert_eq!(ranked.len(), 1);
        backend
            .execute("UPDATE output_segments SET zone_type = 'prompt'")
            .unwrap();
        let hydrated =
            hydrate_captures_backend(&backend, "needle", &options, None, &ranked).unwrap();
        assert!(
            hydrated.is_empty(),
            "a ranked row that left the scope cannot become a hit"
        );
    }

    #[test]
    fn missing_or_invalid_authority_never_returns_an_actionable_capture() {
        for fault in [
            "DROP TRIGGER segment_stream_state_delete_guard;
             DELETE FROM segment_stream_state;",
            "DROP TRIGGER segment_stream_state_update_guard;
             PRAGMA ignore_check_constraints = ON;
             UPDATE segment_stream_state SET cursor_epoch = 'invalid';",
            "DROP TRIGGER segment_stream_state_update_guard;
             UPDATE segment_stream_state SET max_segment_id = 0;",
        ] {
            for snippets in [false, true] {
                let backend = fixture("needle retained");
                backend.execute_batch(fault).unwrap();
                let options = SearchOptions {
                    include_snippets: Some(snippets),
                    ..SearchOptions::default()
                };
                assert!(search_captures_backend(&backend, "needle", &options, None).is_err());
            }
        }
    }
}
