//! Read-only activity evidence for exact, currently observed native panes.
//!
//! Numeric pane IDs and `panes.first_seen_at` can survive replacement. The
//! watcher supplies the current registry lifetime; output and agent detection
//! additionally need immutable capture provenance. Legacy unbound evidence is
//! deliberately omitted rather than inherited by a replacement pane.

use super::{
    CellRowReader, PaneAgentActivity, Result, StorageBackend, StorageError, StorageHandle,
    ToSqlValue, capture_identity, storage_backend_error, u64_to_i64,
    with_provider_fresh_read_backend,
};
use std::collections::HashMap;
use std::sync::Arc;

pub(crate) const MAX_ACTIVITY_TARGETS: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PaneActivityScope {
    pub pane_id: u64,
    pub capture_uuid: String,
    pub first_seen_at: i64,
}

// Every scalar subquery examines a bounded indexed tail. The output tail
// starts at the immutable capture index, so newer reused-ID output cannot
// crowd out the requested lifetime. Existing input audits have no immutable
// capture identity. Even an audit written after first_seen_at may settle an
// old in-flight send, so this exact-lifetime surface must omit that evidence.
// Event ownership comes from its retained source segment's immutable capture,
// never from terminal-controlled extracted JSON or a reused numeric pane ID.
// The discovery millisecond is inclusive; exact capture ownership separates
// concurrent retired evidence without dropping the first current detection.
// The event predicates exactly match the canonical partial index, so LIMIT 64
// bounds provenance checks without scanning unrelated/unknown event types.
const QUERY_ACTIVITY_SQL: &str = r"
WITH requested(pane_id, capture_uuid, first_seen_at) AS (
    SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]'),
           json_extract(value, '$[2]') FROM json_each(?1)
)
SELECT requested.pane_id,
    (SELECT MAX(s.captured_at)
     FROM (SELECT segment_id FROM output_segment_captures
           WHERE capture_uuid = requested.capture_uuid
           ORDER BY segment_id DESC LIMIT 32) captured
     CROSS JOIN pane_capture_bindings binding
       ON binding.capture_uuid = requested.capture_uuid
     CROSS JOIN output_segments s ON s.id = captured.segment_id
       AND binding.pane_id = s.pane_id
     WHERE s.pane_id = requested.pane_id
       AND s.captured_at >= requested.first_seen_at),
    NULL,
    (SELECT candidate.agent_type FROM (
        SELECT agent_type, segment_id, detected_at, id
        FROM events INDEXED BY idx_events_snapshot_agent_latest
        WHERE pane_id = requested.pane_id AND detected_at >= requested.first_seen_at
          AND typeof(pane_id) = 'integer' AND typeof(detected_at) = 'integer'
          AND typeof(rule_id) = 'text'
          AND length(CAST(rule_id AS BLOB)) BETWEEN 1 AND 1024
          AND typeof(agent_type) = 'text'
          AND agent_type IN ('codex', 'claude_code', 'gemini')
        ORDER BY detected_at DESC, id DESC LIMIT 64
     ) candidate
     WHERE EXISTS (
            SELECT 1 FROM output_segment_captures captured
            JOIN pane_capture_bindings binding ON binding.capture_uuid = captured.capture_uuid
            JOIN output_segments s ON s.id = captured.segment_id AND s.pane_id = binding.pane_id
            WHERE captured.segment_id = candidate.segment_id
              AND captured.capture_uuid = requested.capture_uuid
              AND binding.pane_id = requested.pane_id
              AND s.captured_at >= requested.first_seen_at
        )
     ORDER BY candidate.detected_at DESC, candidate.id DESC LIMIT 1)
FROM requested
CROSS JOIN panes ON panes.pane_id = requested.pane_id
          AND panes.pane_uuid = requested.capture_uuid AND panes.observed = 1
";

fn validate_scopes(scopes: &[PaneActivityScope]) -> Result<Vec<PaneActivityScope>> {
    if scopes.len() > MAX_ACTIVITY_TARGETS {
        return Err(StorageError::Database("too many native activity targets".into()).into());
    }
    let mut scopes = scopes.to_vec();
    for scope in &scopes {
        u64_to_i64(scope.pane_id, "activity pane_id")?;
        capture_identity::validate_capture_uuid(&scope.capture_uuid)?;
        if scope.first_seen_at < 0 {
            return Err(
                StorageError::Database("negative activity lifetime timestamp".into()).into(),
            );
        }
    }
    scopes.sort_unstable_by_key(|scope| scope.pane_id);
    if scopes
        .windows(2)
        .any(|pair| pair[0].pane_id == pair[1].pane_id)
    {
        return Err(StorageError::Database("duplicate native activity target".into()).into());
    }
    Ok(scopes)
}

impl StorageHandle {
    /// Read only the current registry lifetimes in one storage snapshot.
    pub(crate) async fn pane_agent_activity_scoped_with_cx(
        &self,
        cx: &crate::cx::Cx,
        scopes: &[PaneActivityScope],
    ) -> Result<HashMap<u64, PaneAgentActivity>> {
        Self::checkpoint_storage_operation(cx, "pane_agent_activity_scoped")?;
        let scopes = validate_scopes(scopes)?;
        if scopes.is_empty() {
            return Ok(HashMap::new());
        }
        let db_path = Arc::clone(&self.db_path);
        let provider = Arc::clone(&self.backend_provider);
        Self::spawn_blocking_storage_with_cx(cx, move || {
            with_provider_fresh_read_backend(provider.as_ref(), db_path.as_str(), |backend| {
                query_activity(backend, &scopes)
            })
        })
        .await
    }
}

fn query_activity(
    backend: &dyn StorageBackend,
    scopes: &[PaneActivityScope],
) -> Result<HashMap<u64, PaneAgentActivity>> {
    let requested = scopes
        .iter()
        .map(|scope| (scope.pane_id, &scope.capture_uuid, scope.first_seen_at))
        .collect::<Vec<_>>();
    let encoded = serde_json::to_string(&requested)
        .map_err(|error| StorageError::Database(format!("encode activity scopes: {error}")))?;
    let rows = backend
        .query_map_cells(QUERY_ACTIVITY_SQL, &[ToSqlValue::Text(&encoded)])
        .map_err(|error| storage_backend_error("Read native pane activity", error))?;
    let mut activity = HashMap::with_capacity(rows.len());
    for row in &rows {
        let read = CellRowReader::new(row);
        if read.column_count() != 4 {
            return Err(StorageError::Database("invalid native activity row width".into()).into());
        }
        let pane_id = read
            .i64(0)
            .map_err(|error| storage_backend_error("Read activity pane ID", error))?;
        let pane_id = u64::try_from(pane_id)
            .map_err(|_| StorageError::Database("negative activity pane ID".into()))?;
        if scopes
            .binary_search_by_key(&pane_id, |scope| scope.pane_id)
            .is_err()
        {
            return Err(StorageError::Database("unrequested native activity pane".into()).into());
        }
        let last_output_at = read
            .optional_i64(1)
            .map_err(|error| storage_backend_error("Read output activity", error))?;
        let last_input_at = read
            .optional_i64(2)
            .map_err(|error| storage_backend_error("Read input activity", error))?;
        let detected_agent_type = read
            .optional_string(3)
            .map_err(|error| storage_backend_error("Read agent type", error))?;
        if last_output_at
            .into_iter()
            .chain(last_input_at)
            .any(|at| at < 0)
        {
            return Err(StorageError::Database("negative native activity timestamp".into()).into());
        }
        if activity
            .insert(
                pane_id,
                PaneAgentActivity {
                    last_output_at,
                    last_input_at,
                    detected_agent_type,
                },
            )
            .is_some()
        {
            return Err(StorageError::Database("duplicate native activity row".into()).into());
        }
    }
    Ok(activity)
}

#[cfg(test)]
mod tests {
    use super::super::{RusqliteBackend, execute_typed, initialize_schema};
    use super::*;

    fn memory_backend() -> RusqliteBackend {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        RusqliteBackend::new(conn).unwrap()
    }

    fn seed_pane_backend(backend: &dyn StorageBackend, pane_id: i64, now: i64) {
        execute_typed(
            backend,
            "INSERT INTO panes (pane_id, first_seen_at, last_seen_at, observed)
             VALUES (?1, ?2, ?2, 1)",
            &[ToSqlValue::Integer(pane_id), ToSqlValue::Integer(now)],
        )
        .unwrap();
    }

    #[test]
    fn scopes_reject_ambiguous_or_unbounded_lifetimes() {
        let scope = PaneActivityScope {
            pane_id: 1,
            capture_uuid: "a".repeat(32),
            first_seen_at: 10,
        };
        assert!(validate_scopes(&[scope.clone(), scope.clone()]).is_err());
        assert!(validate_scopes(&vec![scope.clone(); MAX_ACTIVITY_TARGETS + 1]).is_err());
        for invalid in [
            PaneActivityScope {
                pane_id: u64::MAX,
                ..scope.clone()
            },
            PaneActivityScope {
                first_seen_at: -1,
                ..scope.clone()
            },
            PaneActivityScope {
                capture_uuid: "legacy".into(),
                ..scope.clone()
            },
        ] {
            assert!(validate_scopes(&[invalid]).is_err());
        }
    }

    #[test]
    fn reused_pane_does_not_inherit_old_or_unbound_activity() {
        let backend = memory_backend();
        seed_pane_backend(&backend, 1, 1);
        let current = "a".repeat(32);
        let previous = "b".repeat(32);
        let sql = |sql: &str| execute_typed(&backend, sql, &[]).unwrap();
        sql(&format!(
            "UPDATE panes SET pane_uuid = '{current}', observed = 1 WHERE pane_id = 1"
        ));
        for uuid in [&current, &previous] {
            sql(&format!(
                "INSERT INTO pane_capture_bindings (capture_uuid, pane_id, created_at) VALUES ('{uuid}', 1, 1)"
            ));
        }
        for (id, seq, at, uuid) in [
            (1, 0, 50, Some(&previous)),
            (2, 1, 200, Some(&current)),
            (3, 2, 900, Some(&previous)),
            (4, 3, 1000, None),
        ] {
            sql(&format!(
                "INSERT INTO output_segments (id, pane_id, seq, content, content_len, captured_at) VALUES ({id}, 1, {seq}, 'x', 1, {at})"
            ));
            if let Some(uuid) = uuid {
                sql(&format!(
                    "INSERT INTO output_segment_captures (segment_id, capture_uuid) VALUES ({id}, '{uuid}')"
                ));
            }
        }
        for (at, kind, result) in [
            (50, "send_text", "success"),
            (100, "send_text", "success"),
            (250, "send_text", "success"),
            (300, "send_text", "denied"),
        ] {
            sql(&format!(
                "INSERT INTO audit_actions (ts, actor_kind, pane_id, action_kind, policy_decision, result) VALUES ({at}, 'robot', 1, '{kind}', 'allow', '{result}')"
            ));
        }
        for (id, at, segment_id, agent) in [
            (1, 80, 1, "codex"),
            (2, 210, 2, "claude_code"),
            (3, 950, 3, "gemini"),
        ] {
            sql(&format!(
                "INSERT INTO events (id, pane_id, rule_id, agent_type, event_type, severity, confidence, detected_at, segment_id) VALUES ({id}, 1, 'rule', '{agent}', 'session.start', 'info', 1.0, {at}, {segment_id})"
            ));
        }
        let scope = PaneActivityScope {
            pane_id: 1,
            capture_uuid: current,
            first_seen_at: 100,
        };
        let result = query_activity(&backend, &[scope.clone()]).unwrap();
        assert_eq!(
            result[&1],
            PaneAgentActivity {
                last_output_at: Some(200),
                last_input_at: None,
                detected_agent_type: Some("claude_code".into()),
            }
        );
        let result = query_activity(
            &backend,
            &[PaneActivityScope {
                first_seen_at: 1100,
                ..scope.clone()
            }],
        )
        .unwrap();
        assert_eq!(result[&1], PaneAgentActivity::default());
        let result = query_activity(
            &backend,
            &[PaneActivityScope {
                capture_uuid: previous,
                ..scope
            }],
        )
        .unwrap();
        assert!(
            result.is_empty(),
            "retired UUID cannot read a reused numeric pane"
        );
    }

    #[test]
    fn output_tail_is_bounded_before_lifetime_filtering() {
        let backend = memory_backend();
        seed_pane_backend(&backend, 1, 1);
        let uuid = "a".repeat(32);
        let sql = |sql: &str| execute_typed(&backend, sql, &[]).unwrap();
        sql(&format!(
            "UPDATE panes SET pane_uuid = '{uuid}', observed = 1 WHERE pane_id = 1"
        ));
        sql(&format!(
            "INSERT INTO pane_capture_bindings (capture_uuid, pane_id, created_at) VALUES ('{uuid}', 1, 1)"
        ));
        for id in 1..=34 {
            // A clock rollback must not turn a GUI refresh into a full capture
            // scan looking for the one old valid timestamp.
            let at = if id == 1 { 200 } else { 50 };
            sql(&format!(
                "INSERT INTO output_segments (id, pane_id, seq, content, content_len, captured_at) VALUES ({id}, 1, {id}, 'x', 1, {at})"
            ));
            sql(&format!(
                "INSERT INTO output_segment_captures (segment_id, capture_uuid) VALUES ({id}, '{uuid}')"
            ));
        }
        let scope = PaneActivityScope {
            pane_id: 1,
            capture_uuid: uuid,
            first_seen_at: 100,
        };
        assert_eq!(
            query_activity(&backend, &[scope]).unwrap()[&1].last_output_at,
            None
        );
    }

    fn capture_fixture() -> (RusqliteBackend, PaneActivityScope) {
        let backend = memory_backend();
        seed_pane_backend(&backend, 1, 1);
        let uuid = "a".repeat(32);
        execute_typed(
            &backend,
            "UPDATE panes SET pane_uuid = ?1 WHERE pane_id = 1",
            &[ToSqlValue::Text(&uuid)],
        )
        .unwrap();
        execute_typed(
            &backend,
            "INSERT INTO pane_capture_bindings (capture_uuid, pane_id, created_at) VALUES (?1, 1, 1)",
            &[ToSqlValue::Text(&uuid)],
        )
        .unwrap();
        backend
            .execute_batch(
                "INSERT INTO output_segments (id, pane_id, seq, content, content_len, captured_at)
                 VALUES (1, 1, 0, 'bound', 5, 200), (2, 1, 1, 'unbound', 7, 250);",
            )
            .unwrap();
        execute_typed(
            &backend,
            "INSERT INTO output_segment_captures (segment_id, capture_uuid) VALUES (1, ?1)",
            &[ToSqlValue::Text(&uuid)],
        )
        .unwrap();
        (
            backend,
            PaneActivityScope {
                pane_id: 1,
                capture_uuid: uuid,
                first_seen_at: 100,
            },
        )
    }

    #[test]
    fn first_discovery_millisecond_requires_exact_capture_provenance() {
        let (backend, mut scope) = capture_fixture();
        scope.first_seen_at = 200;
        let previous = "b".repeat(32);
        execute_typed(
            &backend,
            "INSERT INTO pane_capture_bindings (capture_uuid, pane_id, created_at) VALUES (?1, 1, 1)",
            &[ToSqlValue::Text(&previous)],
        )
        .unwrap();
        backend
            .execute_batch(
                "INSERT INTO output_segments (id, pane_id, seq, content, content_len, captured_at)
                 VALUES (3, 1, 2, 'retired', 7, 200);",
            )
            .unwrap();
        execute_typed(
            &backend,
            "INSERT INTO output_segment_captures (segment_id, capture_uuid) VALUES (3, ?1)",
            &[ToSqlValue::Text(&previous)],
        )
        .unwrap();
        backend
            .execute_batch(
                "INSERT INTO events (id, pane_id, rule_id, agent_type, event_type, severity, confidence, detected_at, segment_id)
                 VALUES (1, 1, 'rule', 'gemini', 'session.start', 'info', 1.0, 300, 3),
                        (2, 1, 'rule', 'claude_code', 'session.start', 'info', 1.0, 400, 2),
                        (3, 1, 'rule', 'gemini', 'session.start', 'info', 1.0, 500, NULL);",
            )
            .unwrap();
        assert_eq!(
            query_activity(&backend, std::slice::from_ref(&scope)).unwrap()[&1].detected_agent_type,
            None,
            "newer retired or unbound events cannot establish current identity"
        );
        backend
            .execute_batch(
                "INSERT INTO events (id, pane_id, rule_id, agent_type, event_type, severity, confidence, detected_at, segment_id)
                 VALUES (4, 1, 'rule', 'codex', 'session.start', 'info', 1.0, 200, 1);",
            )
            .unwrap();
        assert_eq!(
            query_activity(&backend, std::slice::from_ref(&scope)).unwrap()[&1],
            PaneAgentActivity {
                last_output_at: Some(200),
                last_input_at: None,
                detected_agent_type: Some("codex".into()),
            }
        );
        scope.first_seen_at = 201;
        assert_eq!(
            query_activity(&backend, &[scope]).unwrap()[&1],
            PaneAgentActivity::default()
        );
    }

    #[test]
    fn extracted_json_cannot_substitute_for_capture_provenance() {
        let claimed = serde_json::json!({
            "source_pane_uuid": "a".repeat(32),
            "padding": "x".repeat(128 * 1024),
        })
        .to_string();
        for (segment, extracted, expected) in [
            (None, claimed.as_str(), None),
            (Some(2), claimed.as_str(), None),
            (Some(1), "not JSON", Some("codex")),
        ] {
            let (backend, scope) = capture_fixture();
            execute_typed(
                &backend,
                "INSERT INTO events (id, pane_id, rule_id, agent_type, event_type, severity, confidence, detected_at, segment_id, extracted)
                 VALUES (1, 1, 'rule', 'codex', 'session.start', 'info', 1.0, 300, ?1, ?2)",
                &[ToSqlValue::optional_i64(segment), ToSqlValue::Text(extracted)],
            )
            .unwrap();
            assert_eq!(
                query_activity(&backend, &[scope]).unwrap()[&1]
                    .detected_agent_type
                    .as_deref(),
                expected
            );
        }
    }

    #[test]
    fn event_provenance_is_checked_only_within_the_bounded_indexed_tail() {
        let (backend, scope) = capture_fixture();
        backend
            .execute_batch(
                "INSERT INTO events (id, pane_id, rule_id, agent_type, event_type, severity, confidence, detected_at, segment_id)
                 VALUES (1, 1, 'rule', 'codex', 'session.start', 'info', 1.0, 300, 1);
             WITH RECURSIVE ids(id) AS (VALUES(2) UNION ALL SELECT id + 1 FROM ids WHERE id < 1001)
             INSERT INTO events (id, pane_id, rule_id, agent_type, event_type, severity, confidence, detected_at)
                 SELECT id, 1, 'rule', 'unknown', 'unrelated', 'info', 1.0, id + 300 FROM ids;",
            )
            .unwrap();
        assert_eq!(
            query_activity(&backend, std::slice::from_ref(&scope)).unwrap()[&1]
                .detected_agent_type
                .as_deref(),
            Some("codex")
        );
        backend
            .execute_batch(
                "WITH RECURSIVE ids(id) AS (VALUES(1002) UNION ALL SELECT id + 1 FROM ids WHERE id < 1065)
             INSERT INTO events (id, pane_id, rule_id, agent_type, event_type, severity, confidence, detected_at)
                 SELECT id, 1, 'rule', 'codex', 'unbound', 'info', 1.0, id + 300 FROM ids;",
            )
            .unwrap();
        assert_eq!(
            query_activity(&backend, std::slice::from_ref(&scope)).unwrap()[&1].detected_agent_type,
            None
        );
        let requested = serde_json::to_string(&[(1, &scope.capture_uuid, 100)]).unwrap();
        let plan = backend
            .query_map_cells(
                &format!("EXPLAIN QUERY PLAN {QUERY_ACTIVITY_SQL}"),
                &[ToSqlValue::Text(&requested)],
            )
            .unwrap();
        let plan = plan
            .iter()
            .map(|row| CellRowReader::new(row).string(3).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            plan.contains("idx_events_snapshot_agent_latest (pane_id=? AND detected_at>?)"),
            "{plan}"
        );
        assert!(
            plan.contains("idx_output_segment_capture (capture_uuid=?)"),
            "{plan}"
        );
        assert!(
            plan.contains("SEARCH panes USING INTEGER PRIMARY KEY (rowid=?)"),
            "{plan}"
        );
        assert!(!plan.contains("SCAN events"), "{plan}");
    }
}
