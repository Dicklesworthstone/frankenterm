//! Immutable capture provenance, separate from live-pane authorization.
//!
//! A capture UUID identifies recorded output. Native identity records which
//! mux registration supplied that capture; it does not enroll a host, grant
//! remote access, or authorize a live attachment. Historical rows without a
//! binding remain readable and must never be backfilled from a recycled pane
//! number. Segment associations come from the admitted producer, not `panes`.

use super::{
    CellRowReader, PaneRecord, Result, SEGMENT_STREAM_PAGE_MAX, SEGMENT_STREAM_RECENT_MAX, Segment,
    SegmentScanQuery, SegmentStreamPage, SegmentStreamSnapshot, SqlCell, StorageBackend,
    StorageError, StorageHandle, ToSqlValue, WriterTransactionBeginMode, execute_typed, now_ms,
    query_pane_backend, record_gap_backend, run_writer_transaction, segment_from_backend_cells,
    segment_stream_snapshot_from_cells, storage_backend_error, u64_to_i64, upsert_pane_backend,
    usize_to_i64, with_provider_fresh_read_backend,
};
use crate::wezterm::MuxPaneIdentity;
use std::collections::HashMap;
use std::sync::Arc;

pub const CAPTURE_IDENTITY_SCHEMA_SQL: &str = r"
CREATE TABLE IF NOT EXISTS pane_capture_bindings (
    capture_uuid TEXT PRIMARY KEY NOT NULL
        CHECK(typeof(capture_uuid) = 'text' AND length(capture_uuid) = 32
            AND capture_uuid NOT GLOB '*[^0-9a-f]*'),
    pane_id INTEGER NOT NULL CHECK(typeof(pane_id) = 'integer' AND pane_id >= 0),
    native_identity_json TEXT
        CHECK(native_identity_json IS NULL OR
            (typeof(native_identity_json) = 'text'
                AND length(CAST(native_identity_json AS BLOB)) <= 512)),
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS output_segment_captures (
    segment_id INTEGER PRIMARY KEY NOT NULL
        REFERENCES output_segments(id) ON DELETE CASCADE,
    capture_uuid TEXT NOT NULL REFERENCES pane_capture_bindings(capture_uuid)
);
CREATE INDEX IF NOT EXISTS idx_output_segment_capture
    ON output_segment_captures(capture_uuid, segment_id);
";

/// Exact provenance of one independent capture lifetime.
///
/// `None` is an explicitly unidentified backend. Even `Some` is local mux
/// provenance only: there is no enrolled host identity or browser capability
/// here. An effect must still query and compare current native identity.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaneCaptureIdentity {
    pub capture_uuid: String,
    pub pane_id: u64,
    pub native_identity: Option<MuxPaneIdentity>,
}

impl PaneCaptureIdentity {
    pub(crate) fn validate(&self) -> Result<()> {
        validate_capture_uuid(&self.capture_uuid)?;
        u64_to_i64(self.pane_id, "capture pane_id")?;
        if self
            .native_identity
            .is_some_and(|identity| !identity.is_valid())
        {
            return Err(StorageError::Database("invalid native capture identity".into()).into());
        }
        Ok(())
    }

    /// A numeric ID or two missing identities never prove continuity.
    #[must_use]
    pub fn matches_native(&self, pane_id: u64, live: Option<&MuxPaneIdentity>) -> bool {
        self.pane_id == pane_id
            && live
                .is_some_and(|live| live.is_valid() && self.native_identity.as_ref() == Some(live))
    }
}

pub fn validate_capture_uuid(capture_uuid: &str) -> Result<()> {
    if capture_uuid.len() != 32
        || !capture_uuid
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(StorageError::Database("invalid capture UUID".into()).into());
    }
    Ok(())
}

/// Read-only capture identity derived from the sender, full source pane number,
/// and exact source capture. This identity never grants native mux authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DistributedCaptureIdentity(String);

impl DistributedCaptureIdentity {
    pub fn new(sender: &str, source_pane_id: u64, source_capture_uuid: &str) -> Result<Self> {
        use sha2::{Digest, Sha256};

        validate_capture_uuid(source_capture_uuid)?;
        let sender = sender.trim().to_ascii_lowercase();
        if sender.is_empty() {
            return Err(StorageError::Database("empty distributed capture sender".into()).into());
        }
        let mut digest = Sha256::new();
        digest.update(b"frankenterm/distributed-capture/v1\0");
        digest.update((sender.len() as u64).to_be_bytes());
        digest.update(sender.as_bytes());
        digest.update(source_pane_id.to_be_bytes());
        digest.update(source_capture_uuid.as_bytes());
        Ok(Self(hex::encode(&digest.finalize()[..16])))
    }

    /// Decode the aggregator's legacy display key without trusting it as
    /// provenance. Callers must still find an exact persisted binding.
    pub(super) fn from_pane_record(pane: &PaneRecord) -> Option<Self> {
        let qualified = pane.pane_uuid.as_deref()?.strip_prefix("distributed:")?;
        let (prefix, uuid) = qualified.rsplit_once(':')?;
        let (sender, pane_number) = prefix.rsplit_once(':')?;
        let domain = pane.domain.strip_prefix("distributed:")?;
        domain.strip_prefix(sender)?.strip_prefix(':')?;
        Self::new(sender, pane_number.parse().ok()?, uuid).ok()
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

// All scoped reads start at the capture index. A numeric pane can have many
// newer lifetimes, so filtering after selecting its recent rows loses the
// requested capture. The binding's pane must also match the retained segment.
const CAPTURE_STREAM_FROM: &str = "FROM output_segment_captures captured
     CROSS JOIN pane_capture_bindings binding
       ON binding.capture_uuid = captured.capture_uuid
     CROSS JOIN output_segments s ON s.id = captured.segment_id
       AND binding.pane_id = s.pane_id
     WHERE captured.capture_uuid = ?1 AND s.pane_id = ?2";

fn validate_capture_stream_scope(pane_id: Option<u64>, pane_uuid: &str) -> Result<u64> {
    validate_capture_uuid(pane_uuid)?;
    let pane_id = pane_id
        .ok_or_else(|| StorageError::Database("capture stream requires a pane ID".into()))?;
    u64_to_i64(pane_id, "capture pane_id")?;
    Ok(pane_id)
}

fn capture_stream_params(pane_id: u64, pane_uuid: &str) -> Result<Vec<ToSqlValue<'_>>> {
    validate_capture_stream_scope(Some(pane_id), pane_uuid)?;
    Ok(vec![
        ToSqlValue::Text(pane_uuid),
        ToSqlValue::Integer(u64_to_i64(pane_id, "capture pane_id")?),
    ])
}

fn capture_stream_snapshot_select() -> String {
    format!(
        "SELECT cursor_epoch, max_segment_id,
                (SELECT COALESCE(MAX(captured.segment_id), 0)
                 {CAPTURE_STREAM_FROM}) AS tail_segment_id
         FROM segment_stream_state WHERE singleton = 1"
    )
}

fn capture_stream_page_limit(query: &SegmentScanQuery) -> Result<usize> {
    let limit = if query.limit == 0 {
        SEGMENT_STREAM_PAGE_MAX
    } else {
        query.limit
    };
    if limit > SEGMENT_STREAM_PAGE_MAX || query.after_id.is_some_and(|id| id < 0) {
        return Err(StorageError::Database("invalid segment stream page bounds".into()).into());
    }
    Ok(limit)
}

impl StorageHandle {
    /// Read a retained tail for one immutable capture lifetime. With no UUID,
    /// preserve the numeric-pane or fleet behavior of the existing API.
    pub async fn get_segment_stream_snapshot_scoped_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: Option<u64>,
        pane_uuid: Option<&str>,
    ) -> Result<SegmentStreamSnapshot> {
        let Some(pane_uuid) = pane_uuid else {
            return self.get_segment_stream_snapshot_with_cx(cx, pane_id).await;
        };
        Self::checkpoint_storage_operation(cx, "get_segment_stream_snapshot_scoped")?;
        let pane_id = validate_capture_stream_scope(pane_id, pane_uuid)?;
        let pane_uuid = pane_uuid.to_owned();
        let db_path = Arc::clone(&self.db_path);
        let provider = Arc::clone(&self.backend_provider);
        Self::spawn_blocking_storage_with_cx_with_join_error(cx, "Task join error", move || {
            with_provider_fresh_read_backend(provider.as_ref(), db_path.as_str(), |backend| {
                query_capture_stream_snapshot_backend(backend, pane_id, &pane_uuid)
            })
        })
        .await
    }

    /// Select the exclusive boundary before the newest retained segments of
    /// this capture, filtering its association before applying the row count.
    pub async fn get_recent_segment_stream_start_scoped_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        count: usize,
        pane_uuid: Option<&str>,
    ) -> Result<(SegmentStreamSnapshot, i64)> {
        let Some(pane_uuid) = pane_uuid else {
            return self
                .get_recent_segment_stream_start_with_cx(cx, pane_id, count)
                .await;
        };
        Self::checkpoint_storage_operation(cx, "get_recent_segment_stream_start_scoped")?;
        validate_capture_stream_scope(Some(pane_id), pane_uuid)?;
        if !(1..=SEGMENT_STREAM_RECENT_MAX).contains(&count) {
            return Err(StorageError::Database("invalid recent segment count".into()).into());
        }
        let pane_uuid = pane_uuid.to_owned();
        let db_path = Arc::clone(&self.db_path);
        let provider = Arc::clone(&self.backend_provider);
        Self::spawn_blocking_storage_with_cx_with_join_error(cx, "Task join error", move || {
            with_provider_fresh_read_backend(provider.as_ref(), db_path.as_str(), |backend| {
                query_recent_capture_stream_start_backend(backend, pane_id, count, &pane_uuid)
            })
        })
        .await
    }

    /// Read one capture's ordered rows, provenance, and stream authority in a
    /// single statement. Unknown captures return an empty page with authority;
    /// they never fall back to unidentified or replacement-pane output.
    pub async fn get_segments_stream_page_scoped_with_cx(
        &self,
        cx: &crate::cx::Cx,
        query: SegmentScanQuery,
        pane_uuid: Option<&str>,
    ) -> Result<SegmentStreamPage> {
        let Some(pane_uuid) = pane_uuid else {
            return self.get_segments_stream_page_with_cx(cx, query).await;
        };
        Self::checkpoint_storage_operation(cx, "get_segments_stream_page_scoped")?;
        validate_capture_stream_scope(query.pane_id, pane_uuid)?;
        capture_stream_page_limit(&query)?;
        let pane_uuid = pane_uuid.to_owned();
        let db_path = Arc::clone(&self.db_path);
        let provider = Arc::clone(&self.backend_provider);
        Self::spawn_blocking_storage_with_cx_with_join_error(cx, "Task join error", move || {
            with_provider_fresh_read_backend(provider.as_ref(), db_path.as_str(), |backend| {
                query_capture_stream_page_backend(backend, &query, &pane_uuid)
            })
        })
        .await
    }
}

pub(super) fn query_capture_stream_snapshot_backend(
    backend: &dyn StorageBackend,
    pane_id: u64,
    pane_uuid: &str,
) -> Result<SegmentStreamSnapshot> {
    let params = capture_stream_params(pane_id, pane_uuid)?;
    let rows = backend
        .query_map_cells(&capture_stream_snapshot_select(), &params)
        .map_err(|err| storage_backend_error("Query capture stream snapshot", err))?;
    let [row] = rows.as_slice() else {
        return Err(StorageError::Database("missing segment stream authority".into()).into());
    };
    segment_stream_snapshot_from_cells(row, 0)
}

pub(super) fn query_recent_capture_stream_start_backend(
    backend: &dyn StorageBackend,
    pane_id: u64,
    count: usize,
    pane_uuid: &str,
) -> Result<(SegmentStreamSnapshot, i64)> {
    if !(1..=SEGMENT_STREAM_RECENT_MAX).contains(&count) {
        return Err(StorageError::Database("invalid recent segment count".into()).into());
    }
    let mut params = capture_stream_params(pane_id, pane_uuid)?;
    params.push(ToSqlValue::Integer(usize_to_i64(count, "count")?));
    let snapshot_sql = capture_stream_snapshot_select();
    let sql = format!(
        "SELECT authority.*, COALESCE((SELECT captured.segment_id
             {CAPTURE_STREAM_FROM}
             ORDER BY captured.segment_id DESC LIMIT 1 OFFSET ?3), 0)
         FROM ({snapshot_sql}) AS authority"
    );
    let rows = backend
        .query_map_cells(&sql, &params)
        .map_err(|err| storage_backend_error("Query recent capture stream start", err))?;
    let [row] = rows.as_slice() else {
        return Err(StorageError::Database("missing segment stream authority".into()).into());
    };
    let snapshot = segment_stream_snapshot_from_cells(row, 0)?;
    let after_id = CellRowReader::new(row)
        .i64(3)
        .map_err(|err| storage_backend_error("Read recent capture stream start", err))?;
    if after_id < 0 || (after_id != 0 && after_id >= snapshot.tail_segment_id) {
        return Err(StorageError::Database("invalid recent segment boundary".into()).into());
    }
    Ok((snapshot, after_id))
}

pub(super) fn query_capture_stream_page_backend(
    backend: &dyn StorageBackend,
    query: &SegmentScanQuery,
    pane_uuid: &str,
) -> Result<SegmentStreamPage> {
    let pane_id = validate_capture_stream_scope(query.pane_id, pane_uuid)?;
    let limit = capture_stream_page_limit(query)?;
    let mut params = capture_stream_params(pane_id, pane_uuid)?;
    let mut page_sql = format!(
        "SELECT s.id, s.pane_id, s.seq, s.content, s.content_len, s.content_hash,
                s.captured_at, captured.capture_uuid
         {CAPTURE_STREAM_FROM}"
    );
    for (column, relation, value) in [
        ("captured.segment_id", ">", query.after_id),
        ("s.captured_at", ">=", query.since),
        ("s.captured_at", "<=", query.until),
    ] {
        if let Some(value) = value {
            params.push(ToSqlValue::Integer(value));
            page_sql.push_str(&format!(" AND {column} {relation} ?{}", params.len()));
        }
    }
    params.push(ToSqlValue::Integer(usize_to_i64(limit, "limit")?));
    page_sql.push_str(&format!(
        " ORDER BY captured.segment_id ASC LIMIT ?{}",
        params.len()
    ));
    let snapshot_sql = capture_stream_snapshot_select();
    let sql = format!(
        "WITH capture_page AS MATERIALIZED ({page_sql}),
              stream_snapshot AS ({snapshot_sql})
         SELECT 0 AS row_kind, page.id AS id, page.pane_id, page.seq, page.content,
                page.content_len, page.content_hash, page.captured_at,
                NULL AS cursor_epoch, NULL AS max_segment_id, NULL AS tail_segment_id,
                page.capture_uuid AS capture_uuid
         FROM capture_page AS page
         UNION ALL
         SELECT 1 AS row_kind, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
                cursor_epoch, max_segment_id, tail_segment_id, NULL
         FROM stream_snapshot
         ORDER BY row_kind ASC, id ASC"
    );
    let rows = backend
        .query_map_cells(&sql, &params)
        .map_err(|err| storage_backend_error("Query capture stream page", err))?;
    if rows.len() > limit + 1 {
        return Err(StorageError::Database("oversized segment stream page".into()).into());
    }
    let mut segments = Vec::new();
    let mut capture_uuids = HashMap::new();
    let mut snapshot = None;
    for row in &rows {
        let reader = CellRowReader::new(row);
        let kind = reader
            .i64(0)
            .map_err(|err| storage_backend_error("Read capture stream row kind", err))?;
        match kind {
            0 if snapshot.is_none() => {
                let cells = row
                    .get(1..8)
                    .ok_or_else(|| StorageError::Database("invalid segment stream row".into()))?;
                let segment = segment_from_backend_cells(cells)?;
                let capture_uuid = reader
                    .string(11)
                    .map_err(|err| storage_backend_error("Read capture stream UUID", err))?;
                if capture_uuid != pane_uuid {
                    return Err(
                        StorageError::Database("inconsistent capture stream scope".into()).into(),
                    );
                }
                capture_uuids.insert(segment.id, capture_uuid);
                segments.push(segment);
            }
            1 if snapshot.is_none() => {
                snapshot = Some(segment_stream_snapshot_from_cells(row, 8)?);
            }
            _ => {
                return Err(StorageError::Database("invalid segment stream page".into()).into());
            }
        }
    }
    let snapshot = snapshot
        .ok_or_else(|| StorageError::Database("missing segment stream authority".into()))?;
    let mut previous_id = query.after_id.unwrap_or(0);
    for segment in &segments {
        if segment.id <= previous_id
            || segment.id > snapshot.max_segment_id
            || segment.id > snapshot.tail_segment_id
            || segment.pane_id != pane_id
            || query.since.is_some_and(|since| segment.captured_at < since)
            || query.until.is_some_and(|until| segment.captured_at > until)
        {
            return Err(StorageError::Database("inconsistent segment stream page".into()).into());
        }
        previous_id = segment.id;
    }
    Ok(SegmentStreamPage {
        segments,
        snapshot,
        capture_uuids,
    })
}

pub(super) fn from_row(row: &[SqlCell]) -> Result<PaneCaptureIdentity> {
    let reader = CellRowReader::new(row);
    let pane_id = reader
        .i64(1)
        .map_err(|error| storage_backend_error("Capture identity pane", error))?;
    let native_json = reader
        .optional_string(2)
        .map_err(|error| storage_backend_error("Capture native identity", error))?;
    let native_identity = native_json
        .as_deref()
        .map(|json| {
            serde_json::from_str::<MuxPaneIdentity>(json).map_err(|_| {
                StorageError::Database("invalid stored native capture identity".into())
            })
        })
        .transpose()?;
    let identity = PaneCaptureIdentity {
        capture_uuid: reader
            .string(0)
            .map_err(|error| storage_backend_error("Capture UUID", error))?,
        pane_id: u64::try_from(pane_id)
            .map_err(|_| StorageError::Database("invalid stored capture pane".into()))?,
        native_identity,
    };
    identity.validate()?;
    Ok(identity)
}

pub fn query_capture_identity_backend(
    backend: &dyn StorageBackend,
    capture_uuid: &str,
) -> Result<Option<PaneCaptureIdentity>> {
    let row = backend
        .query_row_cells(
            "SELECT capture_uuid, pane_id, native_identity_json
             FROM pane_capture_bindings WHERE capture_uuid = ?1",
            &[ToSqlValue::Text(capture_uuid)],
        )
        .map_err(|error| storage_backend_error("Read capture identity", error))?;
    row.as_deref().map(from_row).transpose()
}

pub fn query_segment_capture_identity_backend(
    backend: &dyn StorageBackend,
    segment_id: i64,
) -> Result<Option<PaneCaptureIdentity>> {
    let row = backend
        .query_row_cells(
            "SELECT binding.capture_uuid, binding.pane_id, binding.native_identity_json,
                    segment.pane_id
             FROM output_segment_captures AS captured
             JOIN pane_capture_bindings AS binding ON binding.capture_uuid = captured.capture_uuid
             JOIN output_segments AS segment ON segment.id = captured.segment_id
             WHERE captured.segment_id = ?1",
            &[ToSqlValue::Integer(segment_id)],
        )
        .map_err(|error| storage_backend_error("Read segment capture identity", error))?;
    row.as_deref()
        .map(|row| {
            let identity = from_row(row)?;
            let segment_pane = CellRowReader::new(row)
                .i64(3)
                .map_err(|error| storage_backend_error("Segment capture pane", error))?;
            if u64::try_from(segment_pane).ok() != Some(identity.pane_id) {
                return Err(
                    StorageError::Database("segment capture identity mismatch".into()).into(),
                );
            }
            Ok(identity)
        })
        .transpose()
}

fn insert_binding_backend(
    backend: &dyn StorageBackend,
    identity: &PaneCaptureIdentity,
) -> Result<()> {
    identity.validate()?;
    let native_json = identity
        .native_identity
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| StorageError::Database("cannot encode native capture identity".into()))?;
    execute_typed(
        backend,
        "INSERT INTO pane_capture_bindings
             (capture_uuid, pane_id, native_identity_json, created_at)
         VALUES (?1, ?2, ?3, ?4) ON CONFLICT(capture_uuid) DO NOTHING",
        &[
            ToSqlValue::Text(&identity.capture_uuid),
            ToSqlValue::Integer(u64_to_i64(identity.pane_id, "capture pane_id")?),
            ToSqlValue::optional_text(native_json.as_deref()),
            ToSqlValue::Integer(now_ms()),
        ],
    )
    .map_err(|error| storage_backend_error("Persist capture identity", error))?;
    // Never promote an unidentified capture or rebind an existing UUID to a
    // replacement. This comparison runs under the same writer transaction.
    if query_capture_identity_backend(backend, &identity.capture_uuid)?.as_ref() != Some(identity) {
        return Err(
            StorageError::Database("capture UUID already has different provenance".into()).into(),
        );
    }
    Ok(())
}

/// A restart must supply a fresh proposed UUID; only an exact native match
/// can recover a previous UUID. With resume_previous=false, the caller owns
/// the proposed in-process lifetime and must already have checked continuity.
/// That mode also allows an idempotent retry of the same prepared lifetime.
pub fn prepare_pane_capture_backend(
    backend: &dyn StorageBackend,
    mut pane: PaneRecord,
    native_identity: Option<MuxPaneIdentity>,
    resume_previous: bool,
) -> Result<PaneCaptureIdentity> {
    let candidate_uuid = pane
        .pane_uuid
        .as_deref()
        .ok_or_else(|| StorageError::Database("capture setup requires a UUID".into()))?;
    validate_capture_uuid(candidate_uuid)?;
    if native_identity.is_some_and(|identity| !identity.is_valid()) {
        return Err(StorageError::Database("invalid native capture identity".into()).into());
    }
    run_writer_transaction(
        backend,
        WriterTransactionBeginMode::Immediate,
        "prepare pane capture identity",
        || {
            let previous = query_pane_backend(backend, pane.pane_id)?;
            let previous_uuid = previous.as_ref().and_then(|row| row.pane_uuid.as_deref());
            let recovered_native = if resume_previous
                && let Some(previous_uuid) = previous_uuid
                && let Some(previous_identity) =
                    query_capture_identity_backend(backend, previous_uuid)?
                && previous_identity.matches_native(pane.pane_id, native_identity.as_ref())
            {
                pane.pane_uuid = Some(previous_identity.capture_uuid);
                true
            } else {
                false
            };
            if resume_previous && !recovered_native {
                let candidate_uuid = pane
                    .pane_uuid
                    .as_deref()
                    .ok_or_else(|| StorageError::Database("capture setup lost its UUID".into()))?;
                if previous_uuid == Some(candidate_uuid)
                    || query_capture_identity_backend(backend, candidate_uuid)?.is_some()
                {
                    return Err(StorageError::Database(
                        "capture restart requires a fresh UUID or exact native identity".into(),
                    )
                    .into());
                }
            }
            let identity = PaneCaptureIdentity {
                capture_uuid: pane
                    .pane_uuid
                    .clone()
                    .ok_or_else(|| StorageError::Database("capture setup lost its UUID".into()))?,
                pane_id: pane.pane_id,
                native_identity,
            };
            insert_binding_backend(backend, &identity)?;
            upsert_pane_backend(backend, &pane)?;
            if previous.is_some() && previous_uuid != Some(identity.capture_uuid.as_str()) {
                record_gap_backend(backend, pane.pane_id, "capture_identity_changed", None)?;
            }
            Ok(identity)
        },
    )
}

/// Prepare only the incoming segment. Never infer an identity for retained
/// output from this segment or a mutable pane metadata update.
pub(super) fn prepare_distributed_segment_backend(
    backend: &dyn StorageBackend,
    pane_id: u64,
    uuid: Option<&str>,
) -> Result<bool> {
    let latest = backend
        .query_row_cells(
            "SELECT c.capture_uuid FROM output_segments s
             LEFT JOIN output_segment_captures c ON c.segment_id = s.id
             WHERE s.pane_id = ?1 ORDER BY s.seq DESC LIMIT 1",
            &[ToSqlValue::Integer(u64_to_i64(
                pane_id,
                "distributed pane_id",
            )?)],
        )
        .map_err(|error| storage_backend_error("Read previous distributed capture", error))?;
    let previous = latest
        .as_ref()
        .map(|row| CellRowReader::new(row).optional_string(0))
        .transpose()
        .map_err(|error| storage_backend_error("Read previous distributed capture UUID", error))?;
    if let Some(uuid) = uuid {
        insert_binding_backend(
            backend,
            &PaneCaptureIdentity {
                capture_uuid: uuid.to_owned(),
                pane_id,
                native_identity: None,
            },
        )?;
    }
    let changed = previous.is_some_and(|value| value.as_deref() != uuid);
    if changed {
        record_gap_backend(backend, pane_id, "capture_identity_changed", None)?;
    }
    Ok(changed)
}

/// Called inside the segment's owning append transaction, before its reply.
pub fn record_segment_capture_backend(
    backend: &dyn StorageBackend,
    segment: &Segment,
    capture_uuid: Option<&str>,
) -> Result<()> {
    let Some(capture_uuid) = capture_uuid else {
        return Ok(());
    };
    validate_capture_uuid(capture_uuid)?;
    // One indexed statement binds the admitted producer and rejects a UUID
    // prepared for another numeric pane, without consulting mutable metadata.
    let inserted = backend
        .query_row_cells(
            "INSERT INTO output_segment_captures (segment_id, capture_uuid)
             SELECT ?1, capture_uuid FROM pane_capture_bindings
             WHERE capture_uuid = ?2 AND pane_id = ?3
             RETURNING segment_id",
            &[
                ToSqlValue::Integer(segment.id),
                ToSqlValue::Text(capture_uuid),
                ToSqlValue::Integer(u64_to_i64(segment.pane_id, "capture pane_id")?),
            ],
        )
        .map_err(|error| storage_backend_error("Persist segment capture identity", error))?;
    if inserted.is_none() {
        return Err(StorageError::Database(
            "segment capture identity was not prepared for its producer".into(),
        )
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{
        PendingAppendSegmentWrite, RusqliteBackend, SegmentCapture, SegmentRedactionState,
        WriterResultResponder, append_segment_commit_with_capture_backend,
        append_segment_group_commit_backend, initialize_schema,
        pending_append_segment_from_command,
    };
    use super::*;
    use crate::runtime_async::oneshot;

    const CAPTURE_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const CAPTURE_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const CAPTURE_C: &str = "cccccccccccccccccccccccccccccccc";

    fn backend() -> RusqliteBackend {
        let conn = rusqlite::Connection::open_in_memory().expect("open capture identity fixture");
        initialize_schema(&conn).expect("initialize capture identity fixture");
        RusqliteBackend::new(conn).expect("install writer authorizer")
    }

    fn pane(pane_id: u64, capture_uuid: &str) -> PaneRecord {
        PaneRecord {
            pane_id,
            pane_uuid: Some(capture_uuid.to_string()),
            domain: "local".to_string(),
            window_id: Some(1),
            tab_id: Some(1),
            title: None,
            cwd: None,
            tty_name: None,
            first_seen_at: 1,
            last_seen_at: 2,
            observed: true,
            ignore_reason: None,
            last_decision_at: Some(2),
        }
    }

    fn native() -> MuxPaneIdentity {
        MuxPaneIdentity {
            session_incarnation: [1; 16],
            durable_pane_id: [2; 16],
            pane_registration: [3; 16],
        }
    }

    fn append(
        backend: &dyn StorageBackend,
        pane_id: u64,
        capture_uuid: Option<&str>,
    ) -> Result<Segment> {
        append_segment_commit_with_capture_backend(
            backend,
            pane_id,
            "captured output\n",
            None,
            None,
            None,
            &mut SegmentRedactionState::default(),
            capture_uuid
                .map(|uuid| SegmentCapture::Local(uuid.to_owned()))
                .as_ref(),
        )
        .map(|committed| committed.segment)
    }

    fn pending(pane_id: u64, capture_uuid: &str) -> PendingAppendSegmentWrite {
        let (send, _receive) = oneshot::channel();
        PendingAppendSegmentWrite {
            pane_id,
            content: "queued output\n".to_string(),
            content_hash: None,
            zone_type: None,
            capture_uuid: Some(SegmentCapture::Local(capture_uuid.to_string())),
            recorder_delivery: None,
            capture_hold: None,
            respond: WriterResultResponder::new(send),
        }
    }

    #[test]
    fn remote_replay_binds_only_attested_segments_even_after_replacement() {
        let backend = backend();
        let id = 7;
        upsert_pane_backend(&backend, &pane(id, CAPTURE_C)).unwrap();
        let old = DistributedCaptureIdentity::new("HOST-A", id, CAPTURE_A).unwrap();
        let new = DistributedCaptureIdentity::new("host-a", id, CAPTURE_B).unwrap();
        assert_eq!(
            old,
            DistributedCaptureIdentity::new("host-a", id, CAPTURE_A).unwrap()
        );
        assert_ne!(
            old,
            DistributedCaptureIdentity::new("host-b", id, CAPTURE_A).unwrap()
        );
        assert_ne!(
            old,
            DistributedCaptureIdentity::new("host-a", id + (1 << 32), CAPTURE_A).unwrap()
        );
        assert!(DistributedCaptureIdentity::new("host-a", id, "unknown").is_err());

        let mut writes: Vec<_> = [
            None,
            Some(old.clone()),
            Some(new.clone()),
            Some(old.clone()),
            None,
        ]
        .into_iter()
        .map(|source| {
            let mut write = pending(id, CAPTURE_C);
            write.capture_uuid = Some(SegmentCapture::Distributed {
                source,
                delivery: None,
            });
            write
        })
        .collect();
        let mut state = SegmentRedactionState::default();
        let last = writes.pop().unwrap();
        let mut segments =
            append_segment_group_commit_backend(&backend, &writes, &mut state).unwrap();
        segments.push(
            append_segment_commit_with_capture_backend(
                &backend,
                id,
                "legacy",
                None,
                None,
                None,
                &mut state,
                last.capture_uuid.as_ref(),
            )
            .unwrap(),
        );
        for (entry, expected) in
            segments
                .iter()
                .zip([None, Some(&old), Some(&new), Some(&old), None])
        {
            let actual =
                query_segment_capture_identity_backend(&backend, entry.segment.id).unwrap();
            assert_eq!(
                actual.as_ref().map(|row| row.capture_uuid.as_str()),
                expected.map(DistributedCaptureIdentity::as_str)
            );
        }
        assert_eq!(
            query_pane_backend(&backend, id)
                .unwrap()
                .unwrap()
                .pane_uuid
                .as_deref(),
            Some(CAPTURE_C)
        );
        let gaps = backend.query_map_cells(
            "SELECT reason FROM output_gaps WHERE pane_id = 7 AND reason = 'capture_identity_changed'", &[],
        ).unwrap();
        assert_eq!(gaps.len(), 4);
    }

    fn segment_count(backend: &dyn StorageBackend) -> i64 {
        let row = backend
            .query_row_cells("SELECT count(*) FROM output_segments", &[])
            .expect("count segments")
            .expect("count row");
        CellRowReader::new(&row).i64(0).expect("segment count")
    }

    #[test]
    fn exact_native_identity_resumes_the_independent_capture_uuid() {
        let backend = backend();
        let first =
            prepare_pane_capture_backend(&backend, pane(7, CAPTURE_A), Some(native()), true)
                .expect("prepare first capture");
        let resumed =
            prepare_pane_capture_backend(&backend, pane(7, CAPTURE_B), Some(native()), true)
                .expect("resume authenticated registration");
        assert_eq!(resumed, first);
        assert_eq!(resumed.capture_uuid, CAPTURE_A);
        assert_eq!(resumed.native_identity, Some(native()));
        assert!(
            query_capture_identity_backend(&backend, CAPTURE_B)
                .unwrap()
                .is_none()
        );
        assert!(!resumed.matches_native(8, Some(&native())));
        assert!(!resumed.matches_native(7, None));
    }

    #[test]
    fn any_native_lifetime_change_refuses_numeric_pane_id_reuse() {
        for replacement in [
            MuxPaneIdentity {
                session_incarnation: [4; 16],
                ..native()
            },
            MuxPaneIdentity {
                durable_pane_id: [4; 16],
                ..native()
            },
            MuxPaneIdentity {
                pane_registration: [4; 16],
                ..native()
            },
        ] {
            let backend = backend();
            prepare_pane_capture_backend(&backend, pane(7, CAPTURE_A), Some(native()), true)
                .unwrap();
            append(&backend, 7, Some(CAPTURE_A)).unwrap();
            let replacement =
                prepare_pane_capture_backend(&backend, pane(7, CAPTURE_B), Some(replacement), true)
                    .expect("start replacement capture");
            assert_eq!(replacement.capture_uuid, CAPTURE_B);
            let row = backend
                .query_row_cells("SELECT reason FROM output_gaps WHERE pane_id = 7", &[])
                .unwrap()
                .expect("capture lifetime discontinuity");
            assert_eq!(
                CellRowReader::new(&row).string(0).unwrap(),
                "capture_identity_changed"
            );
            assert_eq!(
                query_capture_identity_backend(&backend, CAPTURE_A)
                    .unwrap()
                    .unwrap()
                    .native_identity,
                Some(native())
            );
        }
    }

    #[test]
    fn legacy_and_unidentified_captures_never_gain_invented_continuity() {
        let backend = backend();
        upsert_pane_backend(&backend, &pane(7, CAPTURE_A)).unwrap();
        let historical = append(&backend, 7, None).unwrap();
        let first = prepare_pane_capture_backend(&backend, pane(7, CAPTURE_B), None, true)
            .expect("begin unidentified capture");
        assert_eq!(first.capture_uuid, CAPTURE_B);
        assert_eq!(first.native_identity, None);
        assert!(!first.matches_native(7, None));
        assert!(
            query_segment_capture_identity_backend(&backend, historical.id)
                .unwrap()
                .is_none()
        );
        assert!(
            query_capture_identity_backend(&backend, CAPTURE_A)
                .unwrap()
                .is_none()
        );
        let restarted =
            prepare_pane_capture_backend(&backend, pane(7, CAPTURE_C), None, true).unwrap();
        assert_eq!(restarted.capture_uuid, CAPTURE_C);
    }

    #[test]
    fn restart_cannot_reuse_an_unidentified_candidate_uuid() {
        let backend = backend();
        prepare_pane_capture_backend(&backend, pane(7, CAPTURE_A), None, true).unwrap();
        assert!(prepare_pane_capture_backend(&backend, pane(7, CAPTURE_A), None, true).is_err());
        // A caller that still owns the same in-process lifetime may retry.
        prepare_pane_capture_backend(&backend, pane(7, CAPTURE_A), None, false).unwrap();
        prepare_pane_capture_backend(&backend, pane(7, CAPTURE_B), None, true).unwrap();
        assert!(prepare_pane_capture_backend(&backend, pane(7, CAPTURE_A), None, true).is_err());
    }

    #[test]
    fn existing_capture_uuid_cannot_be_rebound_or_promoted() {
        let backend = backend();
        let original =
            prepare_pane_capture_backend(&backend, pane(7, CAPTURE_A), None, false).unwrap();
        assert!(
            prepare_pane_capture_backend(&backend, pane(7, CAPTURE_A), Some(native()), false)
                .is_err()
        );
        assert!(prepare_pane_capture_backend(&backend, pane(8, CAPTURE_A), None, false).is_err());
        assert_eq!(
            query_capture_identity_backend(&backend, CAPTURE_A).unwrap(),
            Some(original)
        );
        assert!(query_pane_backend(&backend, 8).unwrap().is_none());
        assert_eq!(
            query_pane_backend(&backend, 7)
                .unwrap()
                .unwrap()
                .pane_uuid
                .as_deref(),
            Some(CAPTURE_A)
        );
    }

    #[test]
    fn queued_singleton_and_group_writes_keep_their_producer_identity() {
        let backend = backend();
        prepare_pane_capture_backend(&backend, pane(7, CAPTURE_A), Some(native()), false).unwrap();
        let queued = pending(7, CAPTURE_A).into_write_command();
        let queued = pending_append_segment_from_command(queued)
            .unwrap_or_else(|_| panic!("round-trip capture append command"));
        let replacement = MuxPaneIdentity {
            pane_registration: [9; 16],
            ..native()
        };
        prepare_pane_capture_backend(&backend, pane(7, CAPTURE_B), Some(replacement), false)
            .unwrap();

        let singleton = append(&backend, 7, Some(CAPTURE_A)).unwrap();
        let writes = [queued, pending(7, CAPTURE_B)];
        let grouped = append_segment_group_commit_backend(
            &backend,
            &writes,
            &mut SegmentRedactionState::default(),
        )
        .unwrap_or_else(|error| panic!("commit queued captures: {error}"));

        for (segment, expected) in [
            (&singleton, CAPTURE_A),
            (&grouped[0].segment, CAPTURE_A),
            (&grouped[1].segment, CAPTURE_B),
        ] {
            assert_eq!(
                query_segment_capture_identity_backend(&backend, segment.id)
                    .unwrap()
                    .unwrap()
                    .capture_uuid,
                expected
            );
        }
        assert_eq!(
            query_pane_backend(&backend, 7)
                .unwrap()
                .unwrap()
                .pane_uuid
                .as_deref(),
            Some(CAPTURE_B)
        );
    }

    #[test]
    fn missing_or_mismatched_capture_binding_rolls_back_the_append() {
        let backend = backend();
        prepare_pane_capture_backend(&backend, pane(7, CAPTURE_A), Some(native()), false).unwrap();
        prepare_pane_capture_backend(&backend, pane(8, CAPTURE_B), None, false).unwrap();
        for invalid in [CAPTURE_B, CAPTURE_C] {
            assert!(append(&backend, 7, Some(invalid)).is_err());
            assert_eq!(segment_count(&backend), 0);
        }
        let writes = [pending(7, CAPTURE_A), pending(7, CAPTURE_C)];
        assert!(
            append_segment_group_commit_backend(
                &backend,
                &writes,
                &mut SegmentRedactionState::default(),
            )
            .is_err()
        );
        assert_eq!(segment_count(&backend), 0);
        let valid = append(&backend, 7, Some(CAPTURE_A)).unwrap();
        assert_eq!(
            valid.seq, 0,
            "rejected provenance consumes no output sequence"
        );
    }

    #[test]
    fn nil_native_identity_is_rejected_before_metadata_publication() {
        let backend = backend();
        let invalid = MuxPaneIdentity {
            pane_registration: [0; 16],
            ..native()
        };
        assert!(
            prepare_pane_capture_backend(&backend, pane(7, CAPTURE_A), Some(invalid), false)
                .is_err()
        );
        assert!(query_pane_backend(&backend, 7).unwrap().is_none());
        assert!(
            query_capture_identity_backend(&backend, CAPTURE_A)
                .unwrap()
                .is_none()
        );
    }
}
