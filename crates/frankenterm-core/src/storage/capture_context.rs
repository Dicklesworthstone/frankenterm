//! Bounded lookback within one immutable capture lifetime.
//!
//! Anchor, exclusive boundary, provenance, text and gap evidence are read by
//! one statement. Neither today's pane inventory nor timestamps establish
//! continuity: pane numbers are recycled and capture clocks can move backward.

use std::sync::Arc;

use super::{Segment, StorageHandle, storage_backend_error, u64_to_i64, usize_to_i64};
use crate::error::{Result, StorageError};
use crate::storage_backend_row_helpers::CellRowReader;
use crate::storage_backend_trait::{StorageBackend, ToSqlValue};

pub(crate) const CAPTURE_CONTEXT_MAX_ROWS: usize = 32;
/// Bound hydration before the web adapter redacts and applies its tighter
/// response budget. Never truncate a secret before running the redactor.
const CAPTURE_CONTEXT_RAW_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const CAPTURE_CONTEXT_TOO_LARGE: &str = "capture context segment too large";

#[derive(Clone, Debug)]
pub(crate) struct CaptureContextQuery {
    pub cursor_epoch: String,
    pub pane_id: u64,
    pub pane_uuid: String,
    pub anchor_id: i64,
    pub captured_at: i64,
    pub content_len: usize,
    pub before_id: i64,
    pub limit: usize,
}

pub(crate) struct CaptureContextRow {
    pub segment: Segment,
    /// Explicit capture loss between this row and the exclusive boundary,
    /// including gaps that did not consume a segment sequence number.
    pub gap_to_boundary: bool,
}

pub(crate) struct CaptureContextPage {
    pub anchor_seq: u64,
    pub before_seq: u64,
    /// Newest first, so a byte-bounded consumer can stop without skipping rows.
    pub rows: Vec<CaptureContextRow>,
    pub has_more: bool,
}

// The two immutable identities must agree in the same database read. A
// vanished boundary fails instead of quietly jumping over retained history.
// The LIMIT precedes the window and byte materialization; at most limit + 1
// candidates and RAW_BYTES of text reach Rust, even for pathological rows.
// A point gap describes loss immediately before its sequence, so a point at
// the exclusive boundary still lies between the returned row and that boundary.
const CONTEXT_SQL: &str = r"
WITH anchor AS (
    SELECT s.id, s.seq, b.capture_uuid
    FROM output_segments s
    JOIN output_segment_captures c ON c.segment_id = s.id
    JOIN pane_capture_bindings b
        ON b.capture_uuid = c.capture_uuid AND b.pane_id = s.pane_id
    JOIN segment_stream_state authority
        ON authority.singleton = 1 AND authority.cursor_epoch = ?1
        AND s.id <= authority.max_segment_id
    WHERE s.id = ?2 AND s.pane_id = ?3 AND b.capture_uuid = ?4
        AND s.captured_at = ?5 AND s.content_len = ?6
), boundary AS (
    SELECT s.id, s.seq
    FROM output_segments s
    JOIN output_segment_captures c ON c.segment_id = s.id
    JOIN anchor a ON c.capture_uuid = a.capture_uuid
    WHERE s.id = ?7 AND s.pane_id = ?3 AND s.id <= a.id
), candidates AS (
    SELECT s.id, s.pane_id, s.seq, s.content_len, s.captured_at,
           length(CAST(s.content AS BLOB)) AS raw_bytes
    FROM output_segment_captures c
    JOIN anchor a ON a.capture_uuid = c.capture_uuid
    JOIN output_segments s ON s.id = c.segment_id
    JOIN boundary b ON s.id < b.id
    WHERE s.pane_id = ?3
    ORDER BY s.id DESC LIMIT ?8
), bounded AS (
    SELECT *, SUM(raw_bytes) OVER (ORDER BY id DESC ROWS UNBOUNDED PRECEDING) AS total_bytes
    FROM candidates
)
SELECT 0 AS row_kind, r.id, r.pane_id, r.seq,
       CASE WHEN r.total_bytes <= ?9
            THEN (SELECT content FROM output_segments WHERE id = r.id)
            ELSE NULL END AS content,
       r.content_len, r.captured_at,
       EXISTS (SELECT 1 FROM output_gaps g, boundary b
               WHERE g.pane_id = ?3 AND (
                   (g.seq_before < g.seq_after
                    AND g.seq_before < b.seq AND g.seq_after > r.seq)
                   OR (g.seq_before = g.seq_after
                       AND g.seq_after > r.seq AND g.seq_after <= b.seq)
               )) AS recorded_gap,
       NULL AS anchor_seq, NULL AS before_seq
FROM bounded r
UNION ALL
SELECT 1, NULL, NULL, NULL, NULL, NULL, NULL, NULL, a.seq, b.seq
FROM anchor a, boundary b
ORDER BY row_kind ASC, id DESC
";

impl StorageHandle {
    pub(crate) async fn capture_context_with_cx(
        &self,
        cx: &crate::cx::Cx,
        query: CaptureContextQuery,
    ) -> Result<Option<CaptureContextPage>> {
        Self::checkpoint_storage_operation(cx, "capture_context")?;
        validate_query(&query)?;
        let db_path = Arc::clone(&self.db_path);
        let provider = Arc::clone(&self.backend_provider);
        Self::spawn_blocking_storage_with_cx_with_join_error(cx, "Task join error", move || {
            // A pooled connection may still name a replaced database file.
            super::with_provider_fresh_read_backend(
                provider.as_ref(),
                db_path.as_str(),
                |backend| capture_context_backend(backend, &query),
            )
        })
        .await
    }
}

fn validate_query(query: &CaptureContextQuery) -> Result<()> {
    super::capture_identity::validate_capture_uuid(&query.pane_uuid)?;
    super::capture_identity::validate_capture_uuid(&query.cursor_epoch)?;
    u64_to_i64(query.pane_id, "capture context pane")?;
    usize_to_i64(query.content_len, "capture context length")?;
    if query.anchor_id <= 0
        || query.before_id <= 0
        || query.before_id > query.anchor_id
        || query.captured_at < 0
        || !(1..=CAPTURE_CONTEXT_MAX_ROWS).contains(&query.limit)
    {
        return Err(StorageError::Database("invalid capture context bounds".into()).into());
    }
    Ok(())
}

fn capture_context_backend(
    backend: &dyn StorageBackend,
    query: &CaptureContextQuery,
) -> Result<Option<CaptureContextPage>> {
    validate_query(query)?;
    let cells = backend
        .query_map_cells(
            CONTEXT_SQL,
            &[
                ToSqlValue::Text(&query.cursor_epoch),
                ToSqlValue::Integer(query.anchor_id),
                ToSqlValue::Integer(u64_to_i64(query.pane_id, "capture context pane")?),
                ToSqlValue::Text(&query.pane_uuid),
                ToSqlValue::Integer(query.captured_at),
                ToSqlValue::Integer(usize_to_i64(query.content_len, "capture context length")?),
                ToSqlValue::Integer(query.before_id),
                ToSqlValue::Integer(usize_to_i64(query.limit + 1, "capture context limit")?),
                ToSqlValue::Integer(usize_to_i64(
                    CAPTURE_CONTEXT_RAW_BYTES,
                    "capture context bytes",
                )?),
            ],
        )
        .map_err(|error| storage_backend_error("Read capture context", error))?;
    if cells.is_empty() {
        return Ok(None);
    }
    let mut page = CaptureContextPage {
        anchor_seq: 0,
        before_seq: 0,
        rows: Vec::new(),
        has_more: false,
    };
    let mut authority = false;
    let mut previous_id = query.before_id;
    let mut bytes = 0_usize;
    for row in &cells {
        let reader = CellRowReader::new(row);
        let number = |index| {
            reader
                .i64(index)
                .map_err(|error| storage_backend_error("Read capture context metadata", error))
        };
        match number(0)? {
            0 if !authority => {
                let id = number(1)?;
                if id <= 0
                    || id >= previous_id
                    || number(2)? < 0
                    || u64::try_from(number(2)?).ok() != Some(query.pane_id)
                    || number(3)? < 0
                    || number(5)? < 0
                    || number(6)? < 0
                {
                    return Err(StorageError::Database("invalid capture context row".into()).into());
                }
                previous_id = id;
                let content = reader
                    .optional_string(4)
                    .map_err(|error| storage_backend_error("Read capture context text", error))?;
                let Some(content) = content else {
                    if page.rows.is_empty() {
                        return Err(StorageError::Database(CAPTURE_CONTEXT_TOO_LARGE.into()).into());
                    }
                    page.has_more = true;
                    continue;
                };
                if page.has_more || page.rows.len() == query.limit {
                    page.has_more = true;
                    continue;
                }
                bytes = bytes.saturating_add(content.len());
                if bytes > CAPTURE_CONTEXT_RAW_BYTES {
                    return Err(
                        StorageError::Database("oversized capture context page".into()).into(),
                    );
                }
                page.rows.push(CaptureContextRow {
                    segment: Segment {
                        id,
                        pane_id: query.pane_id,
                        seq: u64::try_from(number(3)?).map_err(|_| {
                            StorageError::Database("invalid capture sequence".into())
                        })?,
                        content,
                        content_len: usize::try_from(number(5)?)
                            .map_err(|_| StorageError::Database("invalid capture length".into()))?,
                        content_hash: None,
                        captured_at: number(6)?,
                    },
                    gap_to_boundary: number(7)? != 0,
                });
            }
            1 if !authority => {
                page.anchor_seq = u64::try_from(number(8)?)
                    .map_err(|_| StorageError::Database("invalid anchor sequence".into()))?;
                page.before_seq = u64::try_from(number(9)?)
                    .map_err(|_| StorageError::Database("invalid context boundary".into()))?;
                authority = true;
            }
            _ => {
                return Err(
                    StorageError::Database("invalid capture context authority".into()).into(),
                );
            }
        }
    }
    if !authority || page.before_seq > page.anchor_seq || cells.len() > query.limit + 2 {
        return Err(StorageError::Database("invalid capture context authority".into()).into());
    }
    let mut next_seq = page.before_seq;
    for row in &page.rows {
        if row.segment.seq >= next_seq {
            return Err(
                StorageError::Database("invalid capture context sequence order".into()).into(),
            );
        }
        next_seq = row.segment.seq;
    }
    Ok(Some(page))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage_backend_helpers::execute_typed;
    use crate::storage_backend_trait::RusqliteBackend;

    const CAPTURE_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const CAPTURE_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const CAPTURE_C: &str = "cccccccccccccccccccccccccccccccc";

    fn fixture() -> RusqliteBackend {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::storage::migrations::initialize_schema(&conn).unwrap();
        let backend = RusqliteBackend::new(conn).unwrap();
        backend
            .execute_batch(
                "INSERT INTO panes
                     (pane_id, pane_uuid, domain, first_seen_at, last_seen_at, observed)
                 VALUES (7, 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 'local', 1000, 1000, 1),
                        (8, 'cccccccccccccccccccccccccccccccc', 'local', 1000, 1000, 1);
                 INSERT INTO pane_capture_bindings (capture_uuid, pane_id, created_at)
                 VALUES ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 7, 1000),
                        ('bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 7, 2000),
                        ('cccccccccccccccccccccccccccccccc', 8, 1000);",
            )
            .unwrap();
        backend
    }

    fn append(
        backend: &RusqliteBackend,
        id: i64,
        pane: i64,
        seq: i64,
        capture: Option<&str>,
        content: &str,
        captured_at: i64,
    ) {
        execute_typed(
            backend,
            "INSERT INTO output_segments
                 (id, pane_id, seq, content, content_len, captured_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            &[
                ToSqlValue::Integer(id),
                ToSqlValue::Integer(pane),
                ToSqlValue::Integer(seq),
                ToSqlValue::Text(content),
                ToSqlValue::Integer(i64::try_from(content.len()).unwrap()),
                ToSqlValue::Integer(captured_at),
            ],
        )
        .unwrap();
        if let Some(capture) = capture {
            execute_typed(
                backend,
                "INSERT INTO output_segment_captures (segment_id, capture_uuid) VALUES (?1, ?2)",
                &[ToSqlValue::Integer(id), ToSqlValue::Text(capture)],
            )
            .unwrap();
        }
    }

    fn query(backend: &RusqliteBackend, anchor_id: i64, limit: usize) -> CaptureContextQuery {
        let row = backend
            .query_row_cells(
                "SELECT pane_id, captured_at, content_len FROM output_segments WHERE id = ?1",
                &[ToSqlValue::Integer(anchor_id)],
            )
            .unwrap()
            .unwrap();
        let reader = CellRowReader::new(&row);
        CaptureContextQuery {
            cursor_epoch: backend
                .query_scalar("SELECT cursor_epoch FROM segment_stream_state WHERE singleton = 1")
                .unwrap()
                .unwrap(),
            pane_id: u64::try_from(reader.i64(0).unwrap()).unwrap(),
            pane_uuid: CAPTURE_A.to_string(),
            anchor_id,
            captured_at: reader.i64(1).unwrap(),
            content_len: usize::try_from(reader.i64(2).unwrap()).unwrap(),
            before_id: anchor_id,
            limit,
        }
    }

    fn page(backend: &RusqliteBackend, query: &CaptureContextQuery) -> CaptureContextPage {
        capture_context_backend(backend, query)
            .unwrap()
            .expect("retained anchor and boundary")
    }

    fn ids(page: &CaptureContextPage) -> Vec<i64> {
        page.rows.iter().map(|row| row.segment.id).collect()
    }

    #[test]
    fn context_pages_keep_exact_ids_and_ignore_clock_order_and_later_appends() {
        let backend = fixture();
        let base = 9_007_199_254_740_992_i64;
        for (offset, captured_at) in [(1, 300), (2, 200), (3, 200), (4, 100), (5, 400)] {
            append(
                &backend,
                base + offset,
                7,
                offset - 1,
                Some(CAPTURE_A),
                "captured",
                captured_at,
            );
        }
        let first_query = query(&backend, base + 5, 2);
        let first = page(&backend, &first_query);
        assert_eq!(ids(&first), [base + 4, base + 3]);
        assert_eq!(first.anchor_seq, 4);
        assert_eq!(first.before_seq, 4);
        assert!(first.has_more);

        // A later insertion with an earlier timestamp must not enter this
        // anchor's traversal or change a page that the user revisits.
        append(&backend, base + 6, 7, 5, Some(CAPTURE_A), "later", 0);
        let next_query = CaptureContextQuery {
            before_id: base + 3,
            ..first_query.clone()
        };
        let next = page(&backend, &next_query);
        assert_eq!(ids(&next), [base + 2, base + 1]);
        assert_eq!(next.before_seq, 2);
        assert!(!next.has_more);
        assert_eq!(ids(&page(&backend, &first_query)), ids(&first));

        let exhausted = page(
            &backend,
            &CaptureContextQuery {
                before_id: base + 1,
                ..first_query
            },
        );
        assert!(exhausted.rows.is_empty());
        assert_eq!(exhausted.anchor_seq, 4);
        assert_eq!(exhausted.before_seq, 0);
        assert!(!exhausted.has_more);
    }

    #[test]
    fn context_scope_excludes_other_panes_lifetimes_and_unbound_rows() {
        let backend = fixture();
        append(&backend, 1, 7, 0, Some(CAPTURE_B), "old lifetime", 1000);
        append(&backend, 2, 7, 1, Some(CAPTURE_A), "first retained", 1000);
        append(&backend, 3, 8, 0, Some(CAPTURE_C), "other pane", 1000);
        append(&backend, 4, 7, 2, None, "unbound legacy", 1000);
        append(&backend, 5, 7, 3, Some(CAPTURE_B), "reused pane", 1000);
        append(&backend, 6, 7, 4, Some(CAPTURE_A), "second retained", 1000);
        append(&backend, 7, 7, 5, Some(CAPTURE_A), "anchor", 1000);
        let request = query(&backend, 7, CAPTURE_CONTEXT_MAX_ROWS);
        let result = page(&backend, &request);
        assert_eq!(ids(&result), [6, 2]);
        assert_eq!(result.rows[0].segment.content, "second retained");
        assert_eq!(result.rows[1].segment.content, "first retained");
        assert!(!result.has_more);
        // The fixture's current pane UUID already names CAPTURE_B. Only the
        // immutable associations may authorize history for CAPTURE_A.
        for before_id in [1, 3, 4, 5] {
            let invalid = CaptureContextQuery {
                before_id,
                ..request.clone()
            };
            assert!(capture_context_backend(&backend, &invalid).unwrap().is_none());
        }
    }

    #[test]
    fn context_anchor_metadata_and_database_epoch_must_match() {
        let backend = fixture();
        append(&backend, 1, 7, 0, Some(CAPTURE_A), "before", 1000);
        append(&backend, 2, 7, 1, Some(CAPTURE_A), "anchor", 2000);
        let request = query(&backend, 2, 2);
        assert_eq!(ids(&page(&backend, &request)), [1]);
        for invalid in [
            CaptureContextQuery {
                pane_uuid: CAPTURE_B.to_string(),
                ..request.clone()
            },
            CaptureContextQuery {
                pane_id: 8,
                ..request.clone()
            },
            CaptureContextQuery {
                captured_at: 2001,
                ..request.clone()
            },
            CaptureContextQuery {
                content_len: 7,
                ..request.clone()
            },
            CaptureContextQuery {
                cursor_epoch: "dddddddddddddddddddddddddddddddd".to_string(),
                ..request.clone()
            },
        ] {
            assert!(capture_context_backend(&backend, &invalid).unwrap().is_none());
        }

        // Colliding IDs, timestamps, lengths and capture UUIDs do not bind a
        // different database's output to the original captured address.
        let replacement = fixture();
        append(&replacement, 1, 7, 0, Some(CAPTURE_A), "change", 1000);
        append(&replacement, 2, 7, 1, Some(CAPTURE_A), "other!", 2000);
        let replacement_query = query(&replacement, 2, 2);
        assert_ne!(request.cursor_epoch, replacement_query.cursor_epoch);
        assert!(
            capture_context_backend(&replacement, &request)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            page(&replacement, &replacement_query).rows[0].segment.content,
            "change"
        );
    }

    #[test]
    fn context_retention_distinguishes_empty_history_from_a_vanished_boundary() {
        let backend = fixture();
        for id in 1..=3 {
            append(&backend, id, 7, id - 1, Some(CAPTURE_A), "retained", 1000);
        }
        let request = query(&backend, 3, 1);
        assert_eq!(ids(&page(&backend, &request)), [2]);
        let continuation = CaptureContextQuery {
            before_id: 2,
            ..request.clone()
        };
        backend
            .execute("DELETE FROM output_segments WHERE id = 2")
            .unwrap();
        assert!(
            capture_context_backend(&backend, &continuation)
                .unwrap()
                .is_none()
        );
        let revisited = page(&backend, &request);
        assert_eq!(ids(&revisited), [1]);
        assert_eq!(revisited.before_seq, 2);
        assert_eq!(revisited.rows[0].segment.seq, 0);
        backend
            .execute("DELETE FROM output_segments WHERE id = 1")
            .unwrap();
        let empty = page(&backend, &request);
        assert!(empty.rows.is_empty());
        assert!(!empty.has_more);
        assert_eq!(empty.anchor_seq, 2);
        backend
            .execute("DELETE FROM output_segments WHERE id = 3")
            .unwrap();
        assert!(capture_context_backend(&backend, &request).unwrap().is_none());
    }

    #[test]
    fn context_raw_byte_budget_preserves_utf8_and_resumes_without_skipping() {
        let backend = fixture();
        // Two multibyte rows exactly fill the byte budget. Counting Unicode
        // characters instead of bytes would also hydrate the older row.
        let block = "é".repeat(CAPTURE_CONTEXT_RAW_BYTES / 4);
        append(&backend, 1, 7, 0, Some(CAPTURE_A), "old", 1000);
        append(&backend, 2, 7, 1, Some(CAPTURE_A), &block, 1000);
        append(&backend, 3, 7, 2, Some(CAPTURE_A), &block, 1000);
        append(&backend, 4, 7, 3, Some(CAPTURE_A), "anchor", 1000);
        let request = query(&backend, 4, CAPTURE_CONTEXT_MAX_ROWS);
        let first = page(&backend, &request);
        assert_eq!(ids(&first), [3, 2]);
        assert!(first.has_more);
        assert_eq!(
            first
                .rows
                .iter()
                .map(|row| row.segment.content.len())
                .sum::<usize>(),
            CAPTURE_CONTEXT_RAW_BYTES
        );
        for row in &first.rows {
            assert_eq!(row.segment.content, block);
            assert_eq!(row.segment.content_len, block.len());
        }
        let next = page(
            &backend,
            &CaptureContextQuery {
                before_id: 2,
                ..request
            },
        );
        assert_eq!(ids(&next), [1]);
        assert_eq!(next.rows[0].segment.content, "old");
        assert!(!next.has_more);
    }

    #[test]
    fn context_oversized_lookahead_is_not_hydrated_or_silently_skipped() {
        let backend = fixture();
        let oversized = "x".repeat(CAPTURE_CONTEXT_RAW_BYTES + 1);
        append(&backend, 1, 7, 0, Some(CAPTURE_A), "older", 1000);
        append(&backend, 2, 7, 1, Some(CAPTURE_A), &oversized, 1000);
        append(&backend, 3, 7, 2, Some(CAPTURE_A), "recent", 1000);
        append(&backend, 4, 7, 3, Some(CAPTURE_A), "anchor", 1000);
        let request = query(&backend, 4, 1);
        let first = page(&backend, &request);
        assert_eq!(ids(&first), [3]);
        assert!(first.has_more);

        let continuation = CaptureContextQuery {
            before_id: 3,
            ..request
        };
        // Inspect the SQL result itself: the oversized text must already be
        // absent before Rust's decoder has an opportunity to reject it.
        let hydrated: Option<String> = backend
            .with_connection(|conn| {
                conn.query_row(
                    CONTEXT_SQL,
                    rusqlite::params![
                        &continuation.cursor_epoch,
                        continuation.anchor_id,
                        7_i64,
                        CAPTURE_A,
                        continuation.captured_at,
                        i64::try_from(continuation.content_len).unwrap(),
                        continuation.before_id,
                        2_i64,
                        i64::try_from(CAPTURE_CONTEXT_RAW_BYTES).unwrap(),
                    ],
                    |row| row.get(4),
                )
            })
            .unwrap()
            .unwrap();
        assert!(hydrated.is_none());
        assert!(matches!(
            capture_context_backend(&backend, &continuation),
            Err(crate::Error::Storage(StorageError::Database(message)))
                if message == CAPTURE_CONTEXT_TOO_LARGE
        ));
    }

    #[test]
    fn context_reports_overlapping_interval_and_leading_point_gaps() {
        let backend = fixture();
        for id in 1..=3 {
            append(&backend, id, 7, id + 9, Some(CAPTURE_A), "retained", 1000);
        }
        let request = query(&backend, 3, CAPTURE_CONTEXT_MAX_ROWS);
        // Returned rows are seq 11, 10; the exclusive boundary is seq 12.
        for (pane, before, after, expected) in [
            (7, 11, 12, [true, true]),
            (7, 12, 12, [true, true]),
            (7, 11, 11, [false, true]),
            (7, 10, 11, [false, true]),
            (7, 0, 50, [true, true]),
            (7, 12, 13, [false, false]),
            (7, 13, 13, [false, false]),
            (7, 9, 10, [false, false]),
            (7, 10, 10, [false, false]),
            (8, 11, 12, [false, false]),
        ] {
            backend.execute("DELETE FROM output_gaps").unwrap();
            super::super::record_gap_backend(
                &backend,
                pane,
                "capture_context_test",
                Some((before, after)),
            )
            .unwrap()
            .unwrap();
            let result = page(&backend, &request);
            assert_eq!(
                result
                    .rows
                    .iter()
                    .map(|row| row.gap_to_boundary)
                    .collect::<Vec<_>>(),
                expected,
                "gap ({before}, {after}) for pane {pane}"
            );
        }
    }

    #[test]
    fn context_nonzero_capture_start_does_not_fabricate_gap_evidence() {
        let backend = fixture();
        append(&backend, 1, 7, 40, Some(CAPTURE_A), "capture starts", 1000);
        append(&backend, 2, 7, 41, Some(CAPTURE_A), "anchor", 1000);
        let request = query(&backend, 2, CAPTURE_CONTEXT_MAX_ROWS);
        let retained = page(&backend, &request);
        assert_eq!(ids(&retained), [1]);
        assert_eq!(retained.rows[0].segment.seq, 40);
        assert!(!retained.rows[0].gap_to_boundary);
        assert!(!retained.has_more);
        let exhausted = page(
            &backend,
            &CaptureContextQuery {
                before_id: 1,
                ..request
            },
        );
        assert!(exhausted.rows.is_empty());
        assert_eq!(exhausted.before_seq, 40);
        assert!(!exhausted.has_more);
    }

    #[test]
    fn context_invalid_bounds_and_nonmonotonic_evidence_fail_closed() {
        let backend = fixture();
        append(&backend, 1, 7, 0, Some(CAPTURE_A), "before", 1000);
        append(&backend, 2, 7, 1, Some(CAPTURE_A), "anchor", 1000);
        let request = query(&backend, 2, 1);
        for invalid in [
            CaptureContextQuery {
                limit: 0,
                ..request.clone()
            },
            CaptureContextQuery {
                limit: CAPTURE_CONTEXT_MAX_ROWS + 1,
                ..request.clone()
            },
            CaptureContextQuery {
                anchor_id: 0,
                ..request.clone()
            },
            CaptureContextQuery {
                before_id: 0,
                ..request.clone()
            },
            CaptureContextQuery {
                before_id: 3,
                ..request.clone()
            },
            CaptureContextQuery {
                pane_id: u64::MAX,
                ..request.clone()
            },
            CaptureContextQuery {
                pane_uuid: "unbound".to_string(),
                ..request.clone()
            },
        ] {
            assert!(capture_context_backend(&backend, &invalid).is_err());
        }
        let malformed = fixture();
        append(&malformed, 1, 7, 2, Some(CAPTURE_A), "before", 1000);
        append(&malformed, 2, 7, 1, Some(CAPTURE_A), "anchor", 1000);
        let malformed_query = query(&malformed, 2, 1);
        assert!(matches!(
            capture_context_backend(&malformed, &malformed_query),
            Err(crate::Error::Storage(StorageError::Database(message)))
                if message == "invalid capture context sequence order"
        ));
    }
}
