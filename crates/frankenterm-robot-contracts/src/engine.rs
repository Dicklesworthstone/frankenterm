//! Portable, deterministic `ft robot` execution engine over injected OS ports.
//!
//! All timestamps come strictly from [`ClockPort`], all state/transcripts come
//! strictly from [`JournalPort`], and all authorization/redaction decisions come
//! strictly from [`PolicyPort`]. Zero host session discovery or ambient I/O.

use crate::envelope::{
    CONTRACT_VERSION, GetTextData, PaneStateData, RobotResponseEnvelope, SearchData, SearchHitData,
    SendData, SendWaitSummary, WaitEvidence, WaitForData, error_codes,
};
use crate::ports::{
    CallerIdentity, ClockPort, JournalPort, JournalRecord, PolicyDecision, PolicyPort,
    SensitivityTier,
};
use crate::wait_predicates::{RedactionFilter, WaitRequest};

/// Portable `ft robot` contract engine parameterized over injected OS ports.
#[derive(Debug)]
pub struct PortableRobotEngine<J, P, C> {
    journal: J,
    policy: P,
    clock: C,
    redaction: RedactionFilter,
    version: String,
}

impl<J, P, C> PortableRobotEngine<J, P, C>
where
    J: JournalPort,
    P: PolicyPort,
    C: ClockPort,
{
    /// Construct a new portable engine bound strictly to caller-supplied ports.
    #[must_use]
    pub fn new(journal: J, policy: P, clock: C) -> Self {
        Self {
            journal,
            policy,
            clock,
            redaction: RedactionFilter::new(),
            version: CONTRACT_VERSION.to_owned(),
        }
    }

    /// Override the `version` string stamped into envelopes (useful for exact
    /// byte-for-byte parity comparisons with a specific pinned binary version).
    #[must_use]
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = version.into();
        self
    }

    #[must_use]
    pub const fn journal(&self) -> &J {
        &self.journal
    }

    #[must_use]
    pub const fn policy(&self) -> &P {
        &self.policy
    }

    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }

    /// Execute `ft robot state` strictly against the injected journal and policy.
    pub fn execute_state(
        &self,
        caller: &CallerIdentity,
    ) -> RobotResponseEnvelope<Vec<PaneStateData>> {
        let start = self.clock.now_ms();
        match self.policy.evaluate_state(caller) {
            PolicyDecision::Deny { reason } => {
                return RobotResponseEnvelope::err(
                    error_codes::POLICY_DENIED,
                    self.redaction.scrub_text(&reason),
                    Some("Request policy access for state inspection.".to_owned()),
                    None,
                    self.clock.now_ms().saturating_sub(start),
                    self.clock.now_ms(),
                    &self.version,
                );
            }
            PolicyDecision::RequireApproval { reason } => {
                return RobotResponseEnvelope::err(
                    error_codes::REQUIRE_APPROVAL,
                    self.redaction.scrub_text(&reason),
                    Some("Obtain operator approval before retrying.".to_owned()),
                    None,
                    self.clock.now_ms().saturating_sub(start),
                    self.clock.now_ms(),
                    &self.version,
                );
            }
            PolicyDecision::Allow { .. } => {}
        }

        let panes = match self.journal.list_panes() {
            Ok(p) => p,
            Err(err) => {
                return RobotResponseEnvelope::err(
                    error_codes::STORAGE_ERROR,
                    self.redaction.scrub_text(&err.to_string()),
                    None,
                    None,
                    self.clock.now_ms().saturating_sub(start),
                    self.clock.now_ms(),
                    &self.version,
                );
            }
        };

        let now = self.clock.now_ms();
        let mut visible_panes = Vec::new();
        for pane in panes {
            let decision = self.policy.evaluate_read(caller, pane.pane_id);
            if !matches!(decision, PolicyDecision::Allow { .. }) {
                continue;
            }
            let last_activity = self
                .journal
                .read_pane_records_as_of(pane.pane_id, now)
                .ok()
                .and_then(|recs| {
                    recs.into_iter()
                        .filter(|r| self.redaction.filter_record(r, &decision).is_some())
                        .map(|r| r.occurred_at_ms)
                        .max()
                });
            visible_panes.push(pane.to_pane_state(last_activity));
        }
        RobotResponseEnvelope::ok(
            visible_panes,
            self.clock.now_ms().saturating_sub(start),
            now,
            &self.version,
        )
    }

    /// Execute `ft robot get-text` returning only policy-visible, redacted output.
    pub fn execute_get_text(
        &self,
        caller: &CallerIdentity,
        pane_id: u64,
        tail_lines: usize,
        escapes_included: bool,
    ) -> RobotResponseEnvelope<GetTextData> {
        let start = self.clock.now_ms();
        let decision = self.policy.evaluate_read(caller, pane_id);
        match &decision {
            PolicyDecision::Deny { reason } => {
                return RobotResponseEnvelope::err(
                    error_codes::POLICY_DENIED,
                    self.redaction.scrub_text(reason),
                    Some("Verify caller pane scope and sensitivity grant.".to_owned()),
                    None,
                    self.clock.now_ms().saturating_sub(start),
                    self.clock.now_ms(),
                    &self.version,
                );
            }
            PolicyDecision::RequireApproval { reason } => {
                return RobotResponseEnvelope::err(
                    error_codes::REQUIRE_APPROVAL,
                    self.redaction.scrub_text(reason),
                    Some("Obtain operator approval for pane read.".to_owned()),
                    None,
                    self.clock.now_ms().saturating_sub(start),
                    self.clock.now_ms(),
                    &self.version,
                );
            }
            PolicyDecision::Allow { .. } => {}
        }

        match self.journal.get_pane(pane_id) {
            Ok(Some(_)) => {}
            Ok(None) => {
                return RobotResponseEnvelope::err(
                    error_codes::PANE_NOT_FOUND,
                    format!("pane {pane_id} not found"),
                    Some("Call `ft robot state` to list available panes.".to_owned()),
                    None,
                    self.clock.now_ms().saturating_sub(start),
                    self.clock.now_ms(),
                    &self.version,
                );
            }
            Err(err) => {
                return RobotResponseEnvelope::err(
                    error_codes::STORAGE_ERROR,
                    self.redaction.scrub_text(&err.to_string()),
                    None,
                    None,
                    self.clock.now_ms().saturating_sub(start),
                    self.clock.now_ms(),
                    &self.version,
                );
            }
        }

        let now = self.clock.now_ms();
        let records = match self.journal.read_pane_records_as_of(pane_id, now) {
            Ok(r) => r,
            Err(err) => {
                return RobotResponseEnvelope::err(
                    error_codes::STORAGE_ERROR,
                    self.redaction.scrub_text(&err.to_string()),
                    None,
                    None,
                    self.clock.now_ms().saturating_sub(start),
                    self.clock.now_ms(),
                    &self.version,
                );
            }
        };

        let filtered = self.redaction.filter_records(&records, &decision);
        let all_lines: Vec<&str> = filtered
            .visible_texts
            .iter()
            .flat_map(|(_, text)| text.lines())
            .collect();
        let truncated = all_lines.len() > tail_lines && tail_lines > 0;
        let selected: Vec<&str> = if tail_lines == 0 {
            Vec::new()
        } else if all_lines.len() > tail_lines {
            all_lines[all_lines.len() - tail_lines..].to_vec()
        } else {
            all_lines
        };
        let text = selected.join("\n");
        let data = GetTextData {
            pane_id,
            text,
            tail_lines,
            escapes_included,
            truncated: truncated.then_some(true),
        };
        RobotResponseEnvelope::ok(
            data,
            self.clock.now_ms().saturating_sub(start),
            now,
            &self.version,
        )
    }

    /// Execute `ft robot wait-for` deterministically over the injected journal,
    /// policy, and virtual clock.
    ///
    /// Guarantees:
    /// - Hidden, restricted, or redacted output NEVER satisfies the predicate.
    /// - Hidden or redacted output NEVER appears in error messages or hints.
    /// - Policy is re-evaluated on every poll so mid-stream policy revocations
    ///   immediately fail closed with `robot.policy_denied`.
    /// - Timeout boundaries are exact against [`ClockPort`].
    pub fn execute_wait_for(
        &self,
        caller: &CallerIdentity,
        req: &WaitRequest,
    ) -> RobotResponseEnvelope<WaitForData> {
        let start = self.clock.now_ms();
        if req.poll_interval_ms == 0 {
            return RobotResponseEnvelope::err(
                error_codes::INVALID_ARGS,
                "poll_interval_ms must be >= 1",
                Some("Provide a positive poll_interval_ms.".to_owned()),
                None,
                0,
                start,
                &self.version,
            );
        }

        let compiled = match req.predicate.compile() {
            Ok(c) => c,
            Err(err) => {
                return RobotResponseEnvelope::err(
                    error_codes::INVALID_ARGS,
                    self.redaction.scrub_text(&err),
                    Some("Check wait-for pattern syntax.".to_owned()),
                    None,
                    0,
                    start,
                    &self.version,
                );
            }
        };

        // Scrub the echoed pattern string so secrets supplied in a wait pattern
        // cannot be echoed verbatim in responses or error envelopes.
        let safe_pattern = self.redaction.scrub_text(req.predicate.pattern_str());
        let deadline = start.saturating_add(req.timeout_ms);
        let mut polls = 0usize;

        loop {
            let now = self.clock.now_ms();
            let decision = self.policy.evaluate_wait(caller, req.pane_id);
            match &decision {
                PolicyDecision::Deny { reason } => {
                    return RobotResponseEnvelope::err(
                        error_codes::POLICY_DENIED,
                        self.redaction.scrub_text(reason),
                        Some("Wait aborted because caller policy denied pane access.".to_owned()),
                        Some(serde_json::json!({
                            "pane_id": req.pane_id,
                            "polls": polls,
                            "elapsed_ms": now.saturating_sub(start),
                        })),
                        now.saturating_sub(start),
                        now,
                        &self.version,
                    );
                }
                PolicyDecision::RequireApproval { reason } => {
                    return RobotResponseEnvelope::err(
                        error_codes::REQUIRE_APPROVAL,
                        self.redaction.scrub_text(reason),
                        Some("Obtain operator approval before waiting on this pane.".to_owned()),
                        None,
                        now.saturating_sub(start),
                        now,
                        &self.version,
                    );
                }
                PolicyDecision::Allow { .. } => {}
            }

            match self.journal.get_pane(req.pane_id) {
                Ok(Some(_)) => {}
                Ok(None) => {
                    return RobotResponseEnvelope::err(
                        error_codes::PANE_NOT_FOUND,
                        format!("pane {} not found", req.pane_id),
                        Some("Call `ft robot state` to inspect registered panes.".to_owned()),
                        None,
                        now.saturating_sub(start),
                        now,
                        &self.version,
                    );
                }
                Err(err) => {
                    return RobotResponseEnvelope::err(
                        error_codes::STORAGE_ERROR,
                        self.redaction.scrub_text(&err.to_string()),
                        None,
                        None,
                        now.saturating_sub(start),
                        now,
                        &self.version,
                    );
                }
            }

            polls = polls.saturating_add(1);
            let records = match self.journal.read_pane_records_as_of(req.pane_id, now) {
                Ok(r) => r,
                Err(err) => {
                    return RobotResponseEnvelope::err(
                        error_codes::STORAGE_ERROR,
                        self.redaction.scrub_text(&err.to_string()),
                        None,
                        None,
                        now.saturating_sub(start),
                        now,
                        &self.version,
                    );
                }
            };

            let filtered = self.redaction.filter_records(&records, &decision);
            let visible_records_scanned = filtered.visible_texts.len();
            let hidden_records_excluded = filtered.hidden_count;
            let redaction_applied = filtered.redaction_applied;

            for (ordinal, visible_text) in &filtered.visible_texts {
                if compiled.matches_visible_text(visible_text) {
                    let elapsed = now.saturating_sub(start);
                    let data = WaitForData {
                        pane_id: req.pane_id,
                        pattern: safe_pattern,
                        matched: true,
                        elapsed_ms: elapsed,
                        polls,
                        is_regex: Some(req.predicate.is_regex()),
                        evidence: Some(WaitEvidence {
                            disposition: "matched".to_owned(),
                            authority: "injected_journal".to_owned(),
                            matched_ordinal: Some(*ordinal),
                            visible_records_scanned,
                            hidden_records_excluded,
                            redaction_applied,
                        }),
                    };
                    return RobotResponseEnvelope::ok(data, elapsed, now, &self.version);
                }
            }

            if now >= deadline {
                let elapsed = now.saturating_sub(start);
                let data = WaitForData {
                    pane_id: req.pane_id,
                    pattern: safe_pattern,
                    matched: false,
                    elapsed_ms: elapsed,
                    polls,
                    is_regex: Some(req.predicate.is_regex()),
                    evidence: Some(WaitEvidence {
                        disposition: "timed_out".to_owned(),
                        authority: "injected_journal".to_owned(),
                        matched_ordinal: None,
                        visible_records_scanned,
                        hidden_records_excluded,
                        redaction_applied,
                    }),
                };
                return RobotResponseEnvelope::ok(data, elapsed, now, &self.version);
            }

            let remaining = deadline.saturating_sub(now);
            let step = remaining.min(req.poll_interval_ms);
            let _ = self.clock.advance_ms(step);
        }
    }

    /// Execute `ft robot send` with policy enforcement, redacted journal
    /// recording, and optional chained wait-for verification.
    pub fn execute_send(
        &self,
        caller: &CallerIdentity,
        pane_id: u64,
        text: &str,
        wait_req: Option<&WaitRequest>,
    ) -> RobotResponseEnvelope<SendData> {
        let start = self.clock.now_ms();
        match self.policy.evaluate_send(caller, pane_id, text) {
            PolicyDecision::Deny { reason } => {
                return RobotResponseEnvelope::err(
                    error_codes::POLICY_DENIED,
                    self.redaction.scrub_text(&reason),
                    Some("Send blocked by injected OS policy.".to_owned()),
                    None,
                    self.clock.now_ms().saturating_sub(start),
                    self.clock.now_ms(),
                    &self.version,
                );
            }
            PolicyDecision::RequireApproval { reason } => {
                return RobotResponseEnvelope::err(
                    error_codes::REQUIRE_APPROVAL,
                    self.redaction.scrub_text(&reason),
                    Some("Approve the send request before retrying.".to_owned()),
                    None,
                    self.clock.now_ms().saturating_sub(start),
                    self.clock.now_ms(),
                    &self.version,
                );
            }
            PolicyDecision::Allow { .. } => {}
        }

        match self.journal.get_pane(pane_id) {
            Ok(Some(_)) => {}
            Ok(None) => {
                return RobotResponseEnvelope::err(
                    error_codes::PANE_NOT_FOUND,
                    format!("pane {pane_id} not found"),
                    None,
                    None,
                    self.clock.now_ms().saturating_sub(start),
                    self.clock.now_ms(),
                    &self.version,
                );
            }
            Err(err) => {
                return RobotResponseEnvelope::err(
                    error_codes::STORAGE_ERROR,
                    self.redaction.scrub_text(&err.to_string()),
                    None,
                    None,
                    self.clock.now_ms().saturating_sub(start),
                    self.clock.now_ms(),
                    &self.version,
                );
            }
        }

        let now = self.clock.now_ms();
        let scrubbed_input = self.redaction.scrub_text(text);
        let rec = JournalRecord {
            ordinal: 0,
            event_id: format!("send-{pane_id}-{now}"),
            pane_id,
            sequence: now,
            occurred_at_ms: now,
            visible_at_ms: now,
            sensitivity: SensitivityTier::T1Standard,
            hidden: false,
            text: scrubbed_input,
        };
        if let Err(err) = self.journal.append_record(rec) {
            return RobotResponseEnvelope::err(
                error_codes::STORAGE_ERROR,
                self.redaction.scrub_text(&err.to_string()),
                None,
                None,
                self.clock.now_ms().saturating_sub(start),
                self.clock.now_ms(),
                &self.version,
            );
        }

        let (wait_for, verification_error) = if let Some(wr) = wait_req {
            let wait_env = self.execute_wait_for(caller, wr);
            if wait_env.ok
                && let Some(wd) = wait_env.data
            {
                let err = if wd.matched {
                    None
                } else {
                    Some(format!(
                        "wait-for timed out after {}ms ({} polls)",
                        wd.elapsed_ms, wd.polls
                    ))
                };
                (
                    Some(SendWaitSummary {
                        pane_id: wd.pane_id,
                        pattern: wd.pattern,
                        matched: wd.matched,
                        elapsed_ms: wd.elapsed_ms,
                        polls: wd.polls,
                        is_regex: wd.is_regex,
                    }),
                    err,
                )
            } else {
                (
                    None,
                    Some(
                        wait_env
                            .error
                            .unwrap_or_else(|| "wait-for failed".to_owned()),
                    ),
                )
            }
        } else {
            (None, None)
        };

        let end = self.clock.now_ms();
        let data = SendData {
            pane_id,
            injection: serde_json::json!({
                "status": "allowed",
                "pane_id": pane_id,
                "redacted": self.redaction.contains_secret(text),
            }),
            wait_for,
            verification_error,
            dry_run: None,
        };
        RobotResponseEnvelope::ok(data, end.saturating_sub(start), end, &self.version)
    }

    /// Execute `ft robot search` strictly over policy-visible, redacted journal text.
    pub fn execute_search(
        &self,
        caller: &CallerIdentity,
        query: &str,
        pane_filter: Option<u64>,
        limit: usize,
    ) -> RobotResponseEnvelope<SearchData> {
        let start = self.clock.now_ms();
        if query.trim().is_empty() || limit == 0 {
            return RobotResponseEnvelope::err(
                error_codes::FTS_QUERY_ERROR,
                "search query must be non-empty and limit >= 1",
                None,
                None,
                0,
                start,
                &self.version,
            );
        }
        let scrubbed_query = self.redaction.scrub_text(query);
        let needle = scrubbed_query.to_ascii_lowercase();
        let now = self.clock.now_ms();
        let records = match self.journal.read_all_records_as_of(now) {
            Ok(r) => r,
            Err(err) => {
                return RobotResponseEnvelope::err(
                    error_codes::STORAGE_ERROR,
                    self.redaction.scrub_text(&err.to_string()),
                    None,
                    None,
                    self.clock.now_ms().saturating_sub(start),
                    self.clock.now_ms(),
                    &self.version,
                );
            }
        };

        let mut hits = Vec::new();
        for rec in &records {
            if let Some(pid) = pane_filter
                && rec.pane_id != pid
            {
                continue;
            }
            let decision = self.policy.evaluate_read(caller, rec.pane_id);
            let Some((visible_text, _)) = self.redaction.filter_record(rec, &decision) else {
                continue;
            };
            if visible_text.to_ascii_lowercase().contains(&needle) {
                hits.push(SearchHitData {
                    segment_id: rec.ordinal.saturating_add(1),
                    pane_id: rec.pane_id,
                    seq: rec.sequence,
                    captured_at: rec.occurred_at_ms,
                    score: 1.0,
                    snippet: Some(visible_text),
                });
            }
        }
        let total_hits = hits.len();
        hits.truncate(limit);
        let data = SearchData {
            query: scrubbed_query,
            results: hits,
            total_hits,
            limit,
            pane_filter,
            mode: Some("lexical".to_owned()),
        };
        RobotResponseEnvelope::ok(
            data,
            self.clock.now_ms().saturating_sub(start),
            now,
            &self.version,
        )
    }
}
