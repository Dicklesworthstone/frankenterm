//! Allow-once approval tokens for RequireApproval policy decisions.

use rand::RngExt;
use rand::distr::Alphanumeric;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::ApprovalConfig;
use crate::error::{Error, Result, RuntimeOperationSource};
use crate::policy::{ApprovalRequest, DecisionContext, PolicyDecision, PolicyInput};
use crate::storage::{ApprovalTokenRecord, AuditActionRecord, StorageHandle};

const DEFAULT_CODE_LEN: usize = 8;

fn approval_cancelled_error(operation: &'static str, detail: impl Into<String>) -> Error {
    Error::RuntimeOperation {
        operation,
        source: RuntimeOperationSource::Cancelled(detail.into()),
    }
}

/// Workspace- and action-scoped approval context.
///
/// [`Self::from_input`] derives the base fingerprint from the canonical
/// `PolicyInput`. [`crate::plan::mission_tx_approval_scope`] additionally binds
/// it to the complete immutable transaction, selected step, action and phase.
/// Transaction grants use the validated [`crate::plan::TxPreparedApproval`]
/// produced by [`crate::plan::mission_tx_prepare_approval`].
///
/// Fields remain `pub(crate)` so external callers can read these bindings
/// through accessors but cannot replace their derived fingerprints.
#[derive(Debug, Clone)]
pub struct ApprovalScope {
    /// Workspace identifier
    pub(crate) workspace_id: String,
    /// Action kind (send_text, workflow_run, etc.)
    pub(crate) action_kind: String,
    /// Target pane ID (if applicable)
    pub(crate) pane_id: Option<u64>,
    /// Normalized action fingerprint
    pub(crate) action_fingerprint: String,
}

/// Optional audit context for approval consumption.
///
/// Fields are `pub(crate)` for consistency. Construct via
/// `Default::default()` + the integration's audit emitter
/// fills in via [`Self::with_correlation_id`] etc.
#[derive(Debug, Clone, Default)]
pub struct ApprovalAuditContext {
    /// Correlation identifier to attach to the audit record
    pub(crate) correlation_id: Option<String>,
    /// Decision context JSON to attach to the audit record
    pub(crate) decision_context: Option<String>,
}

/// Speaker identity for a pre-approval cross-examination transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreApprovalCrossExaminationSpeaker {
    /// The human/operator asking for justification before approval.
    Operator,
    /// The paused agent answering while the approval gate remains closed.
    Agent,
}

impl PreApprovalCrossExaminationSpeaker {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::Agent => "agent",
        }
    }
}

/// One audited message in a pre-approval cross-examination exchange.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreApprovalCrossExaminationTurn {
    speaker: PreApprovalCrossExaminationSpeaker,
    message: String,
    created_at_ms: i64,
}

impl PreApprovalCrossExaminationTurn {
    #[must_use]
    pub fn new(
        speaker: PreApprovalCrossExaminationSpeaker,
        message: impl Into<String>,
        created_at_ms: i64,
    ) -> Self {
        Self {
            speaker,
            message: message.into(),
            created_at_ms,
        }
    }

    #[must_use]
    pub fn operator_question(message: impl Into<String>, created_at_ms: i64) -> Self {
        Self::new(
            PreApprovalCrossExaminationSpeaker::Operator,
            message,
            created_at_ms,
        )
    }

    #[must_use]
    pub fn agent_response(message: impl Into<String>, created_at_ms: i64) -> Self {
        Self::new(
            PreApprovalCrossExaminationSpeaker::Agent,
            message,
            created_at_ms,
        )
    }

    #[must_use]
    pub const fn speaker(&self) -> PreApprovalCrossExaminationSpeaker {
        self.speaker
    }

    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    #[must_use]
    pub const fn created_at_ms(&self) -> i64 {
        self.created_at_ms
    }
}

/// Transcript captured while an action is paused on RequireApproval.
///
/// Recording this transcript is audit-only. It never consumes or grants an
/// allow-once token; the existing approval consume path remains the only gate
/// that can authorize the underlying action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreApprovalCrossExamination {
    transcript_id: String,
    turns: Vec<PreApprovalCrossExaminationTurn>,
}

impl PreApprovalCrossExamination {
    #[must_use]
    pub fn new(transcript_id: impl Into<String>) -> Self {
        Self {
            transcript_id: transcript_id.into(),
            turns: Vec::new(),
        }
    }

    pub fn push_turn(&mut self, turn: PreApprovalCrossExaminationTurn) -> &mut Self {
        self.turns.push(turn);
        self
    }

    pub fn push_operator_question(
        &mut self,
        message: impl Into<String>,
        created_at_ms: i64,
    ) -> &mut Self {
        self.push_turn(PreApprovalCrossExaminationTurn::operator_question(
            message,
            created_at_ms,
        ))
    }

    pub fn push_agent_response(
        &mut self,
        message: impl Into<String>,
        created_at_ms: i64,
    ) -> &mut Self {
        self.push_turn(PreApprovalCrossExaminationTurn::agent_response(
            message,
            created_at_ms,
        ))
    }

    #[must_use]
    pub fn transcript_id(&self) -> &str {
        &self.transcript_id
    }

    #[must_use]
    pub fn turns(&self) -> &[PreApprovalCrossExaminationTurn] {
        &self.turns
    }

    #[must_use]
    pub fn turn_count(&self) -> usize {
        self.turns.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.turns.is_empty()
    }

    #[must_use]
    pub fn transcript_hash(&self) -> String {
        use std::fmt::Write as _;

        let mut canonical = String::new();
        canonical.push_str("transcript_id=");
        canonical.push_str(&self.transcript_id);
        for turn in &self.turns {
            canonical.push('|');
            let _ = write!(
                canonical,
                "{}@{}:",
                turn.speaker.as_str(),
                turn.created_at_ms
            );
            canonical.push_str(&turn.message);
        }
        format!("sha256:{}", sha256_hex(&canonical))
    }
}

impl ApprovalScope {
    /// Build a scope from policy input
    #[must_use]
    pub fn from_input(workspace_id: impl Into<String>, input: &PolicyInput) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            action_kind: input.action.as_str().to_string(),
            pane_id: input.pane_id,
            action_fingerprint: fingerprint_for_input(input),
        }
    }

    // ----- Read-only accessors -----

    #[must_use]
    pub fn workspace_id(&self) -> &str {
        &self.workspace_id
    }

    #[must_use]
    pub fn action_kind(&self) -> &str {
        &self.action_kind
    }

    #[must_use]
    pub const fn pane_id(&self) -> Option<u64> {
        self.pane_id
    }

    #[must_use]
    pub fn action_fingerprint(&self) -> &str {
        &self.action_fingerprint
    }
}

impl ApprovalAuditContext {
    /// Builder: set the correlation id.
    #[must_use]
    pub fn with_correlation_id(mut self, id: impl Into<String>) -> Self {
        self.correlation_id = Some(id.into());
        self
    }

    /// Builder: set the decision-context JSON.
    #[must_use]
    pub fn with_decision_context(mut self, ctx: impl Into<String>) -> Self {
        self.decision_context = Some(ctx.into());
        self
    }

    // ----- Read-only accessors -----

    #[must_use]
    pub fn correlation_id(&self) -> Option<&str> {
        self.correlation_id.as_deref()
    }

    #[must_use]
    pub fn decision_context(&self) -> Option<&str> {
        self.decision_context.as_deref()
    }
}

/// Store and validate allow-once approvals
pub struct ApprovalStore<'a> {
    storage: &'a StorageHandle,
    config: ApprovalConfig,
    workspace_id: String,
}

impl<'a> ApprovalStore<'a> {
    /// Create a new approval store for a workspace
    #[must_use]
    pub fn new(
        storage: &'a StorageHandle,
        config: ApprovalConfig,
        workspace_id: impl Into<String>,
    ) -> Self {
        Self {
            storage,
            config,
            workspace_id: workspace_id.into(),
        }
    }

    /// Tokens are scoped to a `panes` row (and consumed by pane id), so a
    /// pane the watcher never recorded cannot hold one. Say so instead of
    /// surfacing the foreign-key failure.
    async fn require_registered_pane(
        &self,
        cx: &crate::cx::Cx,
        pane_id: Option<u64>,
    ) -> Result<()> {
        let Some(pane_id) = pane_id else {
            return Ok(());
        };
        if self.storage.get_pane_with_cx(cx, pane_id).await?.is_some() {
            return Ok(());
        }
        Err(Error::Policy(format!(
            "pane {pane_id} is not recorded in this workspace yet, so no approval code can be \
             scoped to it; start `ft watch` in this workspace, wait for it to observe the pane, \
             then retry"
        )))
    }

    /// Issue a new allow-once approval for the given policy input
    pub async fn issue(
        &self,
        input: &PolicyInput,
        summary: Option<String>,
    ) -> Result<ApprovalRequest> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.issue_with_cx(&cx, input, summary).await
    }

    /// Cx-first [`Self::issue`] with atomic workspace capacity admission.
    ///
    /// The writer reserves capacity and inserts the token in one transaction.
    /// Cancellation is checked before admission; cancellation after enqueue
    /// may leave a committed token, as with other durable storage writes.
    ///
    /// Semantics identical to [`Self::issue`] for uncancelled cx.
    pub async fn issue_with_cx(
        &self,
        cx: &crate::cx::Cx,
        input: &PolicyInput,
        summary: Option<String>,
    ) -> Result<ApprovalRequest> {
        cx.checkpoint().map_err(|err| {
            approval_cancelled_error("approval.issue", format!("pre-start: {err}"))
        })?;
        self.require_registered_pane(cx, input.pane_id).await?;

        let now = now_ms();
        let code = generate_allow_once_code(DEFAULT_CODE_LEN);
        let code_hash = hash_allow_once_code(&code);
        let fingerprint = fingerprint_for_input(input);
        let expires_at = now.saturating_add(expiry_ms(self.config.token_expiry_secs));

        let approval_record = ApprovalTokenRecord {
            id: 0,
            code_hash: code_hash.clone(),
            created_at: now,
            expires_at,
            used_at: None,
            workspace_id: self.workspace_id.clone(),
            action_kind: input.action.as_str().to_string(),
            pane_id: input.pane_id,
            action_fingerprint: fingerprint,
            plan_hash: None,
            plan_version: None,
            risk_summary: None,
        };
        self.storage
            .issue_approval_token_with_cx(cx, approval_record, self.config.max_active_tokens)
            .await?;

        let summary = summary.unwrap_or_else(|| summary_for_input(input));
        Ok(ApprovalRequest {
            allow_once_code: code.clone(),
            allow_once_full_hash: code_hash,
            expires_at,
            summary,
            command: format!("ft approve {code}"),
        })
    }

    /// Issue a plan-bound allow-once approval for a specific ActionPlan.
    ///
    /// The token will only be consumable when the caller presents the same
    /// `plan_hash`. This prevents TOCTOU attacks where the plan changes
    /// between approval and execution.
    pub async fn issue_for_plan(
        &self,
        input: &PolicyInput,
        plan_hash: &str,
        plan_version: Option<i32>,
        risk_summary: Option<String>,
    ) -> Result<ApprovalRequest> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.issue_for_plan_with_cx(&cx, input, plan_hash, plan_version, risk_summary)
            .await
    }

    /// Cx-first [`Self::issue_for_plan`]. Plain and plan-bound tokens share
    /// the same atomically enforced workspace capacity. Plan binding and
    /// cancellation semantics match [`Self::issue_with_cx`].
    pub async fn issue_for_plan_with_cx(
        &self,
        cx: &crate::cx::Cx,
        input: &PolicyInput,
        plan_hash: &str,
        plan_version: Option<i32>,
        risk_summary: Option<String>,
    ) -> Result<ApprovalRequest> {
        cx.checkpoint().map_err(|err| {
            approval_cancelled_error("approval.issue_for_plan", format!("pre-start: {err}"))
        })?;
        self.require_registered_pane(cx, input.pane_id).await?;

        let now = now_ms();
        let code = generate_allow_once_code(DEFAULT_CODE_LEN);
        let code_hash = hash_allow_once_code(&code);
        let fingerprint = fingerprint_for_input(input);
        let expires_at = now.saturating_add(expiry_ms(self.config.token_expiry_secs));

        let summary_text = risk_summary
            .clone()
            .unwrap_or_else(|| summary_for_input(input));

        let approval_record = ApprovalTokenRecord {
            id: 0,
            code_hash: code_hash.clone(),
            created_at: now,
            expires_at,
            used_at: None,
            workspace_id: self.workspace_id.clone(),
            action_kind: input.action.as_str().to_string(),
            pane_id: input.pane_id,
            action_fingerprint: fingerprint,
            plan_hash: Some(plan_hash.to_string()),
            plan_version,
            risk_summary: risk_summary.clone(),
        };
        self.storage
            .issue_approval_token_with_cx(cx, approval_record, self.config.max_active_tokens)
            .await?;

        Ok(ApprovalRequest {
            allow_once_code: code.clone(),
            allow_once_full_hash: code_hash,
            expires_at,
            summary: summary_text,
            command: format!("ft approve {code}"),
        })
    }

    /// Grant one transaction effect using a validated, live prepare decision.
    ///
    /// The prepared value binds the complete immutable contract, exact step,
    /// execution phase and policy input. Its scope cannot be supplied as an
    /// arbitrary fingerprint. This method is for an explicit operator grant;
    /// a failed transaction or dry-run must never call it automatically because
    /// the matching executor can claim the token as soon as it is issued.
    ///
    /// Admission shares the existing atomic workspace token limit. A cancelled
    /// caller cannot enqueue a token before its initial checkpoint; as with the
    /// other issuers, cancellation after enqueue may leave a committed token.
    pub async fn issue_for_tx_with_cx(
        &self,
        cx: &crate::cx::Cx,
        prepared: &crate::plan::TxPreparedApproval,
    ) -> Result<ApprovalRequest> {
        cx.checkpoint().map_err(|err| {
            approval_cancelled_error("approval.issue_for_tx", format!("pre-start: {err}"))
        })?;
        let scope = prepared.scope();
        if scope.workspace_id() != self.workspace_id.as_str() {
            return Err(Error::Policy(
                "transaction approval was prepared for another workspace".to_string(),
            ));
        }
        let plan_version = i32::try_from(prepared.contract_version()).map_err(|_| {
            Error::Policy("transaction approval version exceeds storage range".to_string())
        })?;
        self.require_registered_pane(cx, scope.pane_id()).await?;

        let now = now_ms();
        let code = generate_allow_once_code(DEFAULT_CODE_LEN);
        let code_hash = hash_allow_once_code(&code);
        let expires_at = now.saturating_add(expiry_ms(self.config.token_expiry_secs));
        let summary = prepared.summary().to_string();
        let approval_record = ApprovalTokenRecord {
            id: 0,
            code_hash: code_hash.clone(),
            created_at: now,
            expires_at,
            used_at: None,
            workspace_id: self.workspace_id.clone(),
            action_kind: scope.action_kind().to_string(),
            pane_id: scope.pane_id(),
            action_fingerprint: scope.action_fingerprint().to_string(),
            plan_hash: Some(prepared.contract_hash().to_string()),
            plan_version: Some(plan_version),
            risk_summary: Some(summary.clone()),
        };
        self.storage
            .issue_approval_token_with_cx(cx, approval_record, self.config.max_active_tokens)
            .await?;

        Ok(ApprovalRequest {
            allow_once_code: code.clone(),
            allow_once_full_hash: code_hash,
            expires_at,
            summary,
            command: format!("ft approve {code}"),
        })
    }

    /// Consume a plan-bound approval, validating that the plan_hash matches.
    ///
    /// Returns `None` if the token doesn't exist, has expired, was already
    /// consumed, or the plan_hash doesn't match.
    pub async fn consume_for_plan(
        &self,
        allow_once_code: &str,
        input: &PolicyInput,
        plan_hash: &str,
    ) -> Result<Option<ApprovalTokenRecord>> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.consume_for_plan_with_cx(&cx, allow_once_code, input, plan_hash)
            .await
    }

    /// Consume a plan-bound approval with optional audit context.
    ///
    /// The presented `plan_hash` MUST match the token's stored
    /// `plan_hash`. Tokens issued without a `plan_hash` (i.e. via
    /// the plain [`Self::issue`] path, not [`Self::issue_for_plan`])
    /// are rejected — a non-plan-bound approval cannot authorize a
    /// plan execution. A mismatch (or missing) still consumes the
    /// token to invalidate a potential TOCTOU reuse.
    ///
    /// **Bead:** ft-trdku. Closes a plan-hash binding bypass where
    /// a token with `plan_hash: None` was silently accepted by
    /// `consume_for_plan` because `Option::is_some_and` returns
    /// `false` on `None`. The corrected check rejects all three
    /// cases: `None`, `Some(stored)` mismatch, and matches only
    /// `Some(stored) == Some(plan_hash)`.
    pub async fn consume_for_plan_with_context(
        &self,
        allow_once_code: &str,
        input: &PolicyInput,
        plan_hash: &str,
        audit_context: Option<ApprovalAuditContext>,
    ) -> Result<Option<ApprovalTokenRecord>> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.consume_for_plan_with_context_with_cx(
            &cx,
            allow_once_code,
            input,
            plan_hash,
            audit_context,
        )
        .await
    }

    /// Cx-first [`Self::consume_for_plan`] (ft-xbnl0.2.3). Pure
    /// delegate to [`Self::consume_for_plan_with_context_with_cx`]
    /// with `None` audit context, mirroring the legacy delegation.
    pub async fn consume_for_plan_with_cx(
        &self,
        cx: &crate::cx::Cx,
        allow_once_code: &str,
        input: &PolicyInput,
        plan_hash: &str,
    ) -> Result<Option<ApprovalTokenRecord>> {
        self.consume_for_plan_with_context_with_cx(cx, allow_once_code, input, plan_hash, None)
            .await
    }

    /// Cx-first [`Self::consume_for_plan_with_context`]
    /// (ft-xbnl0.2.3). Parallel of tick-61's
    /// `consume_with_context_with_cx` for the plan-bound consume
    /// path. Same checkpoint seams:
    ///   - pre-flight before `storage.consume_approval_token`,
    ///   - between consume and audit, conditional on the token
    ///     being valid (`Some` record) AND the plan_hash matching.
    ///
    /// TOCTOU contract preserved: if the stored `plan_hash`
    /// doesn't match the presented `plan_hash`, the token is
    /// still CONSUMED by the storage call (used_at set) but
    /// returns `None` and no audit is recorded. This matches the
    /// legacy semantic and prevents plan-hash-mismatch reuse.
    /// The audit checkpoint fires only on the Some+match branch,
    /// so the Cx-first variant is narrower than the legacy
    /// version in one respect: a cancel during the checkpoint
    /// window on a MISMATCHED-hash token would happen AFTER the
    /// storage consume but before the `return Ok(None)` — which
    /// is fine because no audit is attempted on that branch.
    pub async fn consume_for_plan_with_context_with_cx(
        &self,
        cx: &crate::cx::Cx,
        allow_once_code: &str,
        input: &PolicyInput,
        plan_hash: &str,
        audit_context: Option<ApprovalAuditContext>,
    ) -> Result<Option<ApprovalTokenRecord>> {
        cx.checkpoint().map_err(|err| {
            approval_cancelled_error("approval.consume_for_plan", format!("pre-start: {err}"))
        })?;

        let code_hash = hash_allow_once_code(allow_once_code);
        let fingerprint = fingerprint_for_input(input);
        let record = self
            .storage
            .consume_approval_token_with_cx(
                cx,
                &code_hash,
                &self.workspace_id,
                input.action.as_str(),
                input.pane_id,
                &fingerprint,
            )
            .await?;

        match record {
            Some(token) => {
                // ft-trdku: require plan-hash binding. Tokens with
                // `plan_hash: None` (plain `issue`) and mismatched
                // `Some(stored)` both reject; only an exact match
                // passes through. Mirrors the legacy fix in
                // `consume_for_plan_with_context`.
                if token.plan_hash.as_deref() != Some(plan_hash) {
                    return Ok(None);
                }

                cx.checkpoint().map_err(|err| {
                    approval_cancelled_error(
                        "approval.consume_for_plan",
                        format!("after plan-match, before audit: {err}"),
                    )
                })?;

                self.audit_approval_grant_with_cx(
                    cx,
                    input,
                    &code_hash,
                    &fingerprint,
                    audit_context.as_ref(),
                )
                .await?;
                Ok(Some(token))
            }
            None => Ok(None),
        }
    }

    /// Attach an allow-once approval payload to a RequireApproval decision
    pub async fn attach_to_decision(
        &self,
        decision: PolicyDecision,
        input: &PolicyInput,
        summary: Option<String>,
    ) -> Result<PolicyDecision> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.attach_to_decision_with_cx(&cx, decision, input, summary)
            .await
    }

    /// Cx-first [`Self::attach_to_decision`] (ft-xbnl0.2.3).
    /// Pure delegate: when the decision requires approval, routes
    /// through [`Self::issue_with_cx`] so the underlying token
    /// issue honors caller cancellation. When the decision doesn't
    /// require approval, returns the decision unchanged without
    /// touching storage — no checkpoint needed on that branch
    /// because it's a pure decision transformation.
    pub async fn attach_to_decision_with_cx(
        &self,
        cx: &crate::cx::Cx,
        decision: PolicyDecision,
        input: &PolicyInput,
        summary: Option<String>,
    ) -> Result<PolicyDecision> {
        if decision.requires_approval() {
            let approval = self.issue_with_cx(cx, input, summary).await?;
            Ok(decision.with_approval(approval))
        } else {
            Ok(decision)
        }
    }

    /// Consume a previously issued allow-once approval
    pub async fn consume(
        &self,
        allow_once_code: &str,
        input: &PolicyInput,
    ) -> Result<Option<ApprovalTokenRecord>> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.consume_with_cx(&cx, allow_once_code, input).await
    }

    /// Consume a previously issued allow-once approval with optional audit context
    pub async fn consume_with_context(
        &self,
        allow_once_code: &str,
        input: &PolicyInput,
        audit_context: Option<ApprovalAuditContext>,
    ) -> Result<Option<ApprovalTokenRecord>> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.consume_with_context_with_cx(&cx, allow_once_code, input, audit_context)
            .await
    }

    /// Cx-first [`Self::consume`] (ft-xbnl0.2.3). Pure delegate
    /// to [`Self::consume_with_context_with_cx`] with `None`
    /// audit context, mirroring the legacy `consume` → `consume_with_context`
    /// delegation.
    pub async fn consume_with_cx(
        &self,
        cx: &crate::cx::Cx,
        allow_once_code: &str,
        input: &PolicyInput,
    ) -> Result<Option<ApprovalTokenRecord>> {
        self.consume_with_context_with_cx(cx, allow_once_code, input, None)
            .await
    }

    /// Cx-first [`Self::consume_with_context`] (ft-xbnl0.2.3).
    /// Threads caller `&Cx` through the two storage calls
    /// (`consume_approval_token` + optional `audit_approval_grant`
    /// → `insert_audit_action`) via checkpoint seams: pre-flight
    /// (short-circuits before touching storage), and between the
    /// consume and the audit write (a late-cancelled caller can
    /// abort before the audit trail is recorded). The audit write
    /// only fires when the consume returned `Some` (the token was
    /// valid), matching legacy semantics.
    ///
    /// Cancellation-safety contract: a cancel between the consume
    /// and the audit checkpoint still leaves the token consumed
    /// (storage `consume_approval_token` returns Some with the
    /// used_at timestamp set), but the audit trail is not
    /// recorded. This is DIFFERENT from the legacy where the
    /// audit always fires after a successful consume. Callers
    /// that need audit-guaranteed consumption should not cancel
    /// mid-flight — the checkpoint window here is narrow (between
    /// two storage calls). The error wraps the reason so the
    /// caller can distinguish cancellation from other failures.
    pub async fn consume_with_context_with_cx(
        &self,
        cx: &crate::cx::Cx,
        allow_once_code: &str,
        input: &PolicyInput,
        audit_context: Option<ApprovalAuditContext>,
    ) -> Result<Option<ApprovalTokenRecord>> {
        cx.checkpoint().map_err(|err| {
            approval_cancelled_error("approval.consume", format!("pre-start: {err}"))
        })?;

        let code_hash = hash_allow_once_code(allow_once_code);
        let fingerprint = fingerprint_for_input(input);
        let record = self
            .storage
            .consume_approval_token_with_cx(
                cx,
                &code_hash,
                &self.workspace_id,
                input.action.as_str(),
                input.pane_id,
                &fingerprint,
            )
            .await?;

        if record.is_some() {
            cx.checkpoint().map_err(|err| {
                approval_cancelled_error(
                    "approval.consume",
                    format!("after token consumed, before audit: {err}"),
                )
            })?;

            self.audit_approval_grant_with_cx(
                cx,
                input,
                &code_hash,
                &fingerprint,
                audit_context.as_ref(),
            )
            .await?;
        }

        Ok(record)
    }

    /// Record the operator/agent exchange that happened before an approval
    /// decision was made.
    ///
    /// This is deliberately audit-only: it does not issue, consume, or mutate
    /// any allow-once approval token. The underlying action still requires the
    /// normal approval consume path to run later.
    pub async fn record_pre_approval_cross_examination(
        &self,
        cx: &crate::cx::Cx,
        input: &PolicyInput,
        transcript: &PreApprovalCrossExamination,
        correlation_id: Option<String>,
    ) -> Result<i64> {
        if transcript.is_empty() {
            return Err(Error::Policy(
                "pre-approval cross-examination requires at least one transcript turn".to_string(),
            ));
        }

        let ts = now_ms();
        let fingerprint = fingerprint_for_input(input);
        let transcript_hash = transcript.transcript_hash();
        let decision_context = build_pre_approval_cross_examination_decision_context(
            &self.workspace_id,
            input,
            transcript,
            &transcript_hash,
            ts,
        );
        let audit = AuditActionRecord {
            id: 0,
            ts,
            actor_kind: input.actor.as_str().to_string(),
            actor_id: None,
            correlation_id,
            pane_id: input.pane_id,
            domain: input.domain.clone(),
            action_kind: "pre_approval_cross_examination".to_string(),
            policy_decision: "require_approval".to_string(),
            decision_reason: Some("paused agent questioned before approval decision".to_string()),
            rule_id: Some("approval.cross_examination.record".to_string()),
            input_summary: Some(format!(
                "pre-approval cross-examination for {}",
                input.action.as_str()
            )),
            verification_summary: Some(format!(
                "workspace={}, fingerprint={}, transcript_id={}, transcript_hash={}, turns={}",
                self.workspace_id,
                fingerprint,
                transcript.transcript_id(),
                transcript_hash,
                transcript.turn_count()
            )),
            decision_context,
            result: "recorded".to_string(),
        };

        self.storage
            .record_audit_action_redacted_with_cx(cx, audit)
            .await
    }

    /// Record an approval grant through the cx-first storage surface.
    async fn audit_approval_grant_with_cx(
        &self,
        cx: &crate::cx::Cx,
        input: &PolicyInput,
        code_hash: &str,
        fingerprint: &str,
        audit_context: Option<&ApprovalAuditContext>,
    ) -> Result<()> {
        let ts = now_ms();
        let verification = format!(
            "workspace={}, fingerprint={}, hash={}",
            self.workspace_id, fingerprint, code_hash
        );
        let decision_context = audit_context
            .and_then(|ctx| ctx.decision_context.clone())
            .or_else(|| build_approval_grant_decision_context(&self.workspace_id, input, ts));

        let audit = AuditActionRecord {
            id: 0,
            ts,
            actor_kind: input.actor.as_str().to_string(),
            actor_id: None,
            correlation_id: audit_context.and_then(|ctx| ctx.correlation_id.clone()),
            pane_id: input.pane_id,
            domain: input.domain.clone(),
            action_kind: "approve_allow_once".to_string(),
            policy_decision: "allow".to_string(),
            decision_reason: Some("allow_once approval granted".to_string()),
            rule_id: None,
            input_summary: Some(format!("allow_once approval for {}", input.action.as_str())),
            verification_summary: Some(verification),
            decision_context,
            result: "success".to_string(),
        };

        self.storage
            .record_audit_action_redacted_with_cx(cx, audit)
            .await?;
        Ok(())
    }
}

fn build_approval_grant_decision_context(
    workspace_id: &str,
    input: &PolicyInput,
    timestamp_ms: i64,
) -> Option<String> {
    let mut context = DecisionContext::new_audit(
        timestamp_ms,
        input.action,
        input.actor,
        input.surface,
        input.pane_id,
        input.domain.clone(),
        input
            .text_summary
            .clone()
            .or_else(|| Some(format!("approval consume for {}", input.action.as_str()))),
        input.workflow_id.clone(),
    );
    context.capabilities = input.capabilities.clone();
    context.record_rule(
        "approval.allow_once.consume",
        true,
        Some("allow"),
        Some("approval code validated and consumed".to_string()),
    );
    context.set_determining_rule("approval.allow_once.consume");
    context.add_evidence("stage", "approval");
    context.add_evidence("workspace_id", workspace_id);
    context.add_evidence("approval_actor", input.actor.as_str());
    context.add_evidence("approval_surface", input.surface.as_str());
    context.add_evidence("approval_action_kind", input.action.as_str());
    if let Some(pane_id) = input.pane_id {
        context.add_evidence("approval_pane_id", pane_id.to_string());
    }
    if let Some(domain) = input.domain.as_deref() {
        context.add_evidence("approval_domain", domain);
    }
    serde_json::to_string(&context).ok()
}

fn build_pre_approval_cross_examination_decision_context(
    workspace_id: &str,
    input: &PolicyInput,
    transcript: &PreApprovalCrossExamination,
    transcript_hash: &str,
    timestamp_ms: i64,
) -> Option<String> {
    let transcript_json = serde_json::to_string(transcript).ok()?;
    let mut context = DecisionContext::new_audit(
        timestamp_ms,
        input.action,
        input.actor,
        input.surface,
        input.pane_id,
        input.domain.clone(),
        input.text_summary.clone().or_else(|| {
            Some(format!(
                "pre-approval cross-examination for {}",
                input.action.as_str()
            ))
        }),
        input.workflow_id.clone(),
    );
    context.capabilities = input.capabilities.clone();
    context.record_rule(
        "approval.cross_examination.record",
        true,
        Some("require_approval"),
        Some("operator questioned paused agent before approval decision".to_string()),
    );
    context.set_determining_rule("approval.cross_examination.record");
    context.add_evidence("stage", "pre_approval_cross_examination");
    context.add_evidence("workspace_id", workspace_id);
    context.add_evidence("approval_action_kind", input.action.as_str());
    context.add_evidence("approval_actor", input.actor.as_str());
    context.add_evidence("approval_surface", input.surface.as_str());
    context.add_evidence("transcript_id", transcript.transcript_id());
    context.add_evidence("transcript_turn_count", transcript.turn_count().to_string());
    context.add_evidence("transcript_hash", transcript_hash);
    context.add_evidence("transcript", transcript_json);
    if let Some(pane_id) = input.pane_id {
        context.add_evidence("approval_pane_id", pane_id.to_string());
    }
    if let Some(domain) = input.domain.as_deref() {
        context.add_evidence("approval_domain", domain);
    }
    serde_json::to_string(&context).ok()
}

/// Compute a stable fingerprint for a policy input
#[must_use]
pub fn fingerprint_for_input(input: &PolicyInput) -> String {
    let mut canonical = String::new();
    canonical.push_str("action_kind=");
    canonical.push_str(input.action.as_str());
    canonical.push('|');
    canonical.push_str("surface=");
    canonical.push_str(input.surface.as_str());
    canonical.push('|');
    canonical.push_str("pane_id=");
    if let Some(pane_id) = input.pane_id {
        canonical.push_str(&pane_id.to_string());
    }
    canonical.push('|');
    canonical.push_str("domain=");
    if let Some(domain) = &input.domain {
        canonical.push_str(domain);
    }
    canonical.push('|');
    canonical.push_str("text_summary=");
    if let Some(summary) = &input.text_summary {
        canonical.push_str(summary);
    }
    canonical.push('|');
    canonical.push_str("workflow_id=");
    if let Some(workflow_id) = &input.workflow_id {
        canonical.push_str(workflow_id);
    }
    canonical.push('|');
    canonical.push_str("command_text=");
    if let Some(cmd) = &input.command_text {
        canonical.push_str(cmd);
    }
    canonical.push('|');
    canonical.push_str("agent_type=");
    if let Some(agent) = &input.agent_type {
        canonical.push_str(agent);
    }
    canonical.push('|');
    canonical.push_str("pane_title=");
    if let Some(title) = &input.pane_title {
        canonical.push_str(title);
    }
    canonical.push('|');
    canonical.push_str("pane_cwd=");
    if let Some(cwd) = &input.pane_cwd {
        canonical.push_str(cwd);
    }

    format!("sha256:{}", sha256_hex(&canonical))
}

/// Hash an allow-once code using sha256
#[must_use]
pub fn hash_allow_once_code(code: &str) -> String {
    format!("sha256:{}", sha256_hex(code))
}

fn summary_for_input(input: &PolicyInput) -> String {
    use std::fmt::Write;

    let mut summary = input.action.as_str().to_string();
    if let Some(pane_id) = input.pane_id {
        let _ = write!(summary, " pane {pane_id}");
    }
    if let Some(domain) = &input.domain {
        let _ = write!(summary, " ({domain})");
    }
    if let Some(summary_text) = &input.text_summary {
        summary.push_str(": ");
        summary.push_str(summary_text);
    }
    summary
}

fn generate_allow_once_code(len: usize) -> String {
    rand::rng()
        .sample_iter(&Alphanumeric)
        .take(len)
        .map(|b: u8| char::from(b).to_ascii_uppercase())
        .collect()
}

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn expiry_ms(expiry_secs: u64) -> i64 {
    let expiry_ms = expiry_secs.saturating_mul(1000);
    i64::try_from(expiry_ms).unwrap_or(i64::MAX)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{ActionKind, ActorKind, PaneCapabilities, PolicyInput, PolicySurface};
    use crate::storage::{AuditQuery, PaneRecord, StorageHandle};

    fn run_async_test<F>(future: F)
    where
        F: std::future::Future<Output = ()>,
    {
        use crate::runtime_async::CompatRuntime;
        let runtime = crate::runtime_async::RuntimeBuilder::current_thread()
            .enable_all()
            .build()
            .expect("failed to build approval test runtime");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(future);
        }));
        crate::runtime_async::test_support::finish_test_runtime(runtime, result);
    }

    fn wait_until_after_ms(timestamp_ms: i64) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while now_ms() <= timestamp_ms {
            assert!(
                std::time::Instant::now() < deadline,
                "test clock did not advance beyond issued approval expiry"
            );
            std::hint::spin_loop();
        }
    }

    fn base_input() -> PolicyInput {
        PolicyInput::new(ActionKind::SendText, ActorKind::Robot)
            .with_pane(1)
            .with_domain("local")
            .with_text_summary("echo hi")
            .with_capabilities(PaneCapabilities {
                is_reserved: Some(false),
                ..PaneCapabilities::prompt()
            })
    }

    fn tx_approval_contract() -> crate::plan::MissionTxContract {
        use crate::plan::{
            MissionActorRole, MissionTxContract, MissionTxState, StepAction, TxCompensation,
            TxId, TxIntent, TxOutcome, TxPlan, TxStep, TxStepId,
        };
        use crate::tx_plan_compiler::{
            CompensatingAction, CompensationKind, Precondition, PreconditionKind, StepRisk,
            TxPlan as CheckedPlan, TxStep as CheckedStep,
        };

        let checked = CheckedPlan::from_steps(
            "plan:approval",
            ["step-a", "step-b"]
                .into_iter()
                .map(|id| CheckedStep {
                    id: id.to_string(),
                    bead_id: format!("bead-{id}"),
                    agent_id: format!("agent-{id}"),
                    description: "Send the reviewed text".to_string(),
                    depends_on: if id == "step-b" {
                        vec!["step-a".to_string()]
                    } else {
                        Vec::new()
                    },
                    preconditions: vec![Precondition {
                        kind: PreconditionKind::PolicyApproved,
                        description: "Require current policy approval".to_string(),
                        required: true,
                    }],
                    compensations: vec![CompensatingAction {
                        step_id: id.to_string(),
                        description: "Restore the reviewed value".to_string(),
                        action_type: CompensationKind::Rollback,
                    }],
                    risk: StepRisk::High,
                    score: 1.0,
                })
                .collect(),
        )
        .unwrap();
        let steps = checked
            .steps
            .iter()
            .map(|step| TxStep {
                step_id: TxStepId(step.id.clone()),
                ordinal: 0,
                action: StepAction::SendText {
                    pane_id: 1,
                    text: "same reviewed text".to_string(),
                    paste_mode: Some(false),
                },
                description: step.description.clone(),
            })
            .collect::<Vec<_>>();
        // Identical text isolates the step and phase bindings in the tests.
        let compensations = steps
            .iter()
            .map(|step| TxCompensation {
                for_step_id: step.step_id.clone(),
                action: step.action.clone(),
            })
            .collect();
        let tx_id = TxId("tx:approval".to_string());
        MissionTxContract {
            tx_version: crate::plan::MISSION_TX_SCHEMA_VERSION,
            intent: TxIntent {
                tx_id: tx_id.clone(),
                requested_by: MissionActorRole::Operator,
                summary: "Review the complete assignment plan".to_string(),
                correlation_id: "approval-test".to_string(),
                created_at_ms: 1_700_000_000_000,
            },
            plan: TxPlan::from_compiled(tx_id, checked, steps, Vec::new(), compensations)
                .unwrap(),
            lifecycle_state: MissionTxState::Planned,
            outcome: TxOutcome::Pending,
            receipts: Vec::new(),
        }
    }

    struct TxApprovalPolicy;

    impl crate::plan::TxPreparePolicyAuthorizer for TxApprovalPolicy {
        fn authorize_prepare(&self, _input: &PolicyInput) -> PolicyDecision {
            PolicyDecision::require_approval("Review this transaction effect")
        }
    }

    struct TxApprovalTargets {
        observed_at_ms: i64,
    }

    impl crate::plan::TxPrepareTargetLookup for TxApprovalTargets {
        fn lookup_target(
            &self,
            pane_id: u64,
        ) -> std::result::Result<Option<crate::plan::TxPrepareTargetSnapshot>, String> {
            Ok(Some(crate::plan::TxPrepareTargetSnapshot {
                pane_id,
                capabilities: PaneCapabilities::prompt(),
                last_seen_at_ms: Some(self.observed_at_ms),
                observed: true,
                known_dead: false,
                domain: Some("local".to_string()),
                pane_title: None,
                pane_cwd: None,
                reserved_by: None,
                reservation_lookup_error: None,
            }))
        }
    }

    fn prepare_tx_approval(
        contract: &crate::plan::MissionTxContract,
        step_id: &str,
        phase: crate::plan::TxApprovalPhase,
    ) -> crate::plan::TxPreparedApproval {
        let now = now_ms();
        let context = crate::plan::TxPrepareEvaluationContext::new("ws")
            .with_actor(ActorKind::Robot)
            .with_surface(PolicySurface::Robot);
        crate::plan::mission_tx_prepare_approval(
            contract,
            &contract.compute_hash(),
            &crate::plan::TxStepId(step_id.to_string()),
            phase,
            &TxApprovalPolicy,
            &TxApprovalTargets {
                observed_at_ms: now,
            },
            &context,
            now,
        )
        .unwrap()
    }

    async fn register_tx_approval_pane(storage: &StorageHandle) {
        let now = now_ms();
        storage
            .upsert_pane(PaneRecord {
                pane_id: 1,
                pane_uuid: None,
                domain: "local".to_string(),
                window_id: None,
                tab_id: None,
                title: None,
                cwd: None,
                tty_name: None,
                first_seen_at: now,
                last_seen_at: now,
                observed: true,
                ignore_reason: None,
                last_decision_at: None,
            })
            .await
            .unwrap();
    }

    fn parse_decision_context(serialized: Option<&str>) -> crate::policy::DecisionContext {
        serde_json::from_str(serialized.expect("decision context should be present"))
            .expect("decision context should parse")
    }

    fn evidence<'a>(context: &'a crate::policy::DecisionContext, key: &str) -> Option<&'a str> {
        context
            .evidence
            .iter()
            .find(|entry| entry.key == key)
            .map(|entry| entry.value.as_str())
    }

    // -----------------------------------------------------------------------
    // Pure helper function tests
    // -----------------------------------------------------------------------

    #[test]
    fn hash_allow_once_code_is_deterministic() {
        let hash1 = hash_allow_once_code("ABC123");
        let hash2 = hash_allow_once_code("ABC123");
        assert_eq!(hash1, hash2);
        assert!(hash1.starts_with("sha256:"));
    }

    #[test]
    fn hash_allow_once_code_different_inputs_differ() {
        let hash1 = hash_allow_once_code("ABC123");
        let hash2 = hash_allow_once_code("XYZ789");
        assert_ne!(hash1, hash2);
    }

    #[test]
    fn sha256_hex_known_value() {
        // SHA256 of empty string is well-known.
        let hash = sha256_hex("");
        assert_eq!(
            hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn sha256_hex_is_64_hex_chars() {
        let hash = sha256_hex("hello");
        assert_eq!(hash.len(), 64);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn generate_allow_once_code_correct_length() {
        let code = generate_allow_once_code(8);
        assert_eq!(code.len(), 8);
        let code16 = generate_allow_once_code(16);
        assert_eq!(code16.len(), 16);
    }

    #[test]
    fn generate_allow_once_code_all_uppercase_alphanumeric() {
        let code = generate_allow_once_code(100);
        assert!(
            code.chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        );
    }

    #[test]
    fn generate_allow_once_code_different_each_time() {
        let a = generate_allow_once_code(16);
        let b = generate_allow_once_code(16);
        // Extremely unlikely to be equal.
        assert_ne!(a, b);
    }

    #[test]
    fn summary_for_input_basic() {
        let input = base_input();
        let s = summary_for_input(&input);
        assert!(s.contains("send_text"));
        assert!(s.contains("pane 1"));
        assert!(s.contains("(local)"));
        assert!(s.contains("echo hi"));
    }

    #[test]
    fn summary_for_input_minimal() {
        let input = PolicyInput::new(ActionKind::SendText, ActorKind::Robot);
        let s = summary_for_input(&input);
        assert!(s.contains("send_text"));
        // No pane, no domain, no summary.
        assert!(!s.contains("pane"));
        assert!(!s.contains('('));
    }

    #[test]
    fn expiry_ms_normal_value() {
        assert_eq!(expiry_ms(300), 300_000);
    }

    #[test]
    fn expiry_ms_zero() {
        assert_eq!(expiry_ms(0), 0);
    }

    #[test]
    fn expiry_ms_large_value_saturates() {
        // u64::MAX seconds → should saturate to i64::MAX.
        let result = expiry_ms(u64::MAX);
        assert_eq!(result, i64::MAX);
    }

    #[test]
    fn now_ms_returns_positive() {
        let ms = now_ms();
        assert!(ms > 0);
    }

    #[test]
    fn approval_scope_from_input_sets_fields() {
        let input = base_input();
        let scope = ApprovalScope::from_input("my-ws", &input);
        assert_eq!(scope.workspace_id, "my-ws");
        assert_eq!(scope.action_kind, "send_text");
        assert_eq!(scope.pane_id, Some(1));
        assert!(scope.action_fingerprint.starts_with("sha256:"));
    }

    #[test]
    fn approval_audit_context_default_is_none() {
        let ctx = ApprovalAuditContext::default();
        assert!(ctx.correlation_id.is_none());
        assert!(ctx.decision_context.is_none());
    }

    #[test]
    fn approval_scope_accessors_round_trip() {
        // Pin: pub(crate) fields read via accessors only.
        // External code cannot write scope.action_fingerprint
        // directly to bypass scope-matching at consume site.
        let input = base_input();
        let scope = ApprovalScope::from_input("ws-1", &input);
        assert_eq!(scope.workspace_id(), "ws-1");
        assert_eq!(scope.action_kind(), input.action.as_str());
        assert_eq!(scope.pane_id(), input.pane_id);
        assert!(scope.action_fingerprint().starts_with("sha256:"));
        // Same fingerprint as fingerprint_for_input.
        assert_eq!(scope.action_fingerprint(), fingerprint_for_input(&input));
    }

    #[test]
    fn approval_audit_context_builder_round_trip() {
        let ctx = ApprovalAuditContext::default()
            .with_correlation_id("trace-abc")
            .with_decision_context(r#"{"k":"v"}"#);
        assert_eq!(ctx.correlation_id(), Some("trace-abc"));
        assert_eq!(ctx.decision_context(), Some(r#"{"k":"v"}"#));
    }

    #[test]
    fn pre_approval_cross_examination_context_carries_transcript_evidence() {
        let input = base_input();
        let mut transcript = PreApprovalCrossExamination::new("cross-exam-1");
        transcript
            .push_operator_question("Why is this safe?", 1_700_000_000_001)
            .push_agent_response("It only explains the pending plan.", 1_700_000_000_002);
        let transcript_hash = transcript.transcript_hash();

        let serialized = build_pre_approval_cross_examination_decision_context(
            "ws",
            &input,
            &transcript,
            &transcript_hash,
            1_700_000_000_003,
        );
        let context = parse_decision_context(serialized.as_deref());

        assert_eq!(
            context.determining_rule.as_deref(),
            Some("approval.cross_examination.record")
        );
        assert_eq!(
            evidence(&context, "stage"),
            Some("pre_approval_cross_examination")
        );
        assert_eq!(evidence(&context, "transcript_id"), Some("cross-exam-1"));
        assert_eq!(evidence(&context, "transcript_turn_count"), Some("2"));
        assert_eq!(
            evidence(&context, "transcript_hash"),
            Some(transcript_hash.as_str())
        );
        assert!(
            evidence(&context, "transcript")
                .expect("transcript evidence")
                .contains("Why is this safe?"),
            "transcript evidence should carry the operator question for the redacted audit path"
        );
    }

    #[test]
    fn fingerprint_for_input_includes_all_fields() {
        let input = base_input()
            .with_command_text("rm -rf /")
            .with_workflow("wf-123");
        let fp = fingerprint_for_input(&input);
        assert!(fp.starts_with("sha256:"));

        // Changing any field should change fingerprint.
        let input2 = base_input()
            .with_command_text("rm -rf /")
            .with_workflow("wf-456");
        let fp2 = fingerprint_for_input(&input2);
        assert_ne!(fp, fp2);
    }

    #[test]
    fn fingerprint_is_deterministic() {
        let input = base_input();
        let first = fingerprint_for_input(&input);
        let second = fingerprint_for_input(&input);
        assert_eq!(first, second);

        let different = PolicyInput::new(ActionKind::SendText, ActorKind::Robot)
            .with_pane(1)
            .with_domain("local")
            .with_text_summary("echo bye");
        assert_ne!(first, fingerprint_for_input(&different));
    }

    #[test]
    fn command_text_changes_fingerprint() {
        let input1 = base_input().with_command_text("echo A");
        let input2 = base_input().with_command_text("echo B");

        let fp1 = fingerprint_for_input(&input1);
        let fp2 = fingerprint_for_input(&input2);

        assert_ne!(
            fp1, fp2,
            "Fingerprint should differ when command_text changes"
        );
    }

    // -----------------------------------------------------------------------
    // NEW: Additional pure helper tests
    // -----------------------------------------------------------------------

    #[test]
    fn sha256_hex_known_value_hello() {
        // Known SHA-256 of "hello"
        let hash = sha256_hex("hello");
        assert_eq!(
            hash,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }

    #[test]
    fn sha256_hex_all_lowercase() {
        let hash = sha256_hex("test");
        // All hex chars should be lowercase
        assert!(hash.chars().all(|c| !c.is_ascii_uppercase()));
    }

    #[test]
    fn hash_allow_once_code_empty_string() {
        let hash = hash_allow_once_code("");
        assert!(hash.starts_with("sha256:"));
        // SHA-256 of empty string is well-known
        assert_eq!(
            hash,
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn hash_allow_once_code_length_is_consistent() {
        // "sha256:" (7 chars) + 64 hex chars = 71 chars total
        let hash = hash_allow_once_code("ABCDEFGH");
        assert_eq!(hash.len(), 71);
    }

    #[test]
    fn hash_allow_once_code_case_sensitive() {
        let lower = hash_allow_once_code("abc");
        let upper = hash_allow_once_code("ABC");
        assert_ne!(lower, upper, "Hash should be case-sensitive");
    }

    #[test]
    fn generate_allow_once_code_zero_length() {
        let code = generate_allow_once_code(0);
        assert_eq!(code, "");
    }

    #[test]
    fn generate_allow_once_code_length_one() {
        let code = generate_allow_once_code(1);
        assert_eq!(code.len(), 1);
        assert!(
            code.chars().next().unwrap().is_ascii_uppercase()
                || code.chars().next().unwrap().is_ascii_digit()
        );
    }

    #[test]
    fn generate_allow_once_code_large_length() {
        let code = generate_allow_once_code(1000);
        assert_eq!(code.len(), 1000);
        assert!(
            code.chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        );
    }

    #[test]
    fn expiry_ms_one_second() {
        assert_eq!(expiry_ms(1), 1000);
    }

    #[test]
    fn expiry_ms_one_day() {
        assert_eq!(expiry_ms(86400), 86_400_000);
    }

    #[test]
    fn expiry_ms_boundary_near_i64_max() {
        // i64::MAX / 1000 should still fit in i64 after multiply
        let secs = (i64::MAX / 1000) as u64;
        let result = expiry_ms(secs);
        assert!(result > 0);
        // result is i64, so result <= i64::MAX is always true — just verify it's positive
    }

    #[test]
    fn expiry_ms_just_over_i64_max_saturates() {
        // Just barely overflowing u64 multiply should saturate to i64::MAX
        let secs = (i64::MAX as u64) / 1000 + 2;
        let result = expiry_ms(secs);
        // The result should still be representable
        assert!(result > 0);
    }

    #[test]
    fn now_ms_reasonable_range() {
        // Should be after 2020-01-01 and before 2100-01-01
        let ms = now_ms();
        let year_2020_ms: i64 = 1_577_836_800_000;
        let year_2100_ms: i64 = 4_102_444_800_000;
        assert!(ms > year_2020_ms, "now_ms should be after 2020");
        assert!(ms < year_2100_ms, "now_ms should be before 2100");
    }

    #[test]
    fn now_ms_monotonic() {
        let a = now_ms();
        let b = now_ms();
        assert!(b >= a, "now_ms should be non-decreasing");
    }

    // -----------------------------------------------------------------------
    // NEW: ApprovalScope tests
    // -----------------------------------------------------------------------

    #[test]
    fn approval_scope_from_input_no_pane() {
        let input = PolicyInput::new(ActionKind::Spawn, ActorKind::Human);
        let scope = ApprovalScope::from_input("ws-1", &input);
        assert_eq!(scope.workspace_id, "ws-1");
        assert_eq!(scope.action_kind, "spawn");
        assert_eq!(scope.pane_id, None);
        assert!(scope.action_fingerprint.starts_with("sha256:"));
    }

    #[test]
    fn approval_scope_from_input_workflow_action() {
        let input = PolicyInput::new(ActionKind::WorkflowRun, ActorKind::Workflow)
            .with_workflow("deploy-v2")
            .with_pane(42);
        let scope = ApprovalScope::from_input("production", &input);
        assert_eq!(scope.action_kind, "workflow_run");
        assert_eq!(scope.pane_id, Some(42));
    }

    #[test]
    fn approval_scope_clone_is_independent() {
        let input = base_input();
        let scope = ApprovalScope::from_input("ws", &input);
        let cloned = scope.clone();
        assert_eq!(scope.workspace_id, cloned.workspace_id);
        assert_eq!(scope.action_kind, cloned.action_kind);
        assert_eq!(scope.pane_id, cloned.pane_id);
        assert_eq!(scope.action_fingerprint, cloned.action_fingerprint);
    }

    #[test]
    fn approval_scope_debug_impl() {
        let input = base_input();
        let scope = ApprovalScope::from_input("ws", &input);
        let debug_str = format!("{:?}", scope);
        assert!(debug_str.contains("ApprovalScope"));
        assert!(debug_str.contains("ws"));
        assert!(debug_str.contains("send_text"));
    }

    #[test]
    fn approval_scope_empty_workspace_id() {
        let input = base_input();
        let scope = ApprovalScope::from_input("", &input);
        assert_eq!(scope.workspace_id, "");
    }

    #[test]
    fn approval_scope_string_workspace_id() {
        // Test that Into<String> works with owned String
        let ws = String::from("my-workspace");
        let input = base_input();
        let scope = ApprovalScope::from_input(ws, &input);
        assert_eq!(scope.workspace_id, "my-workspace");
    }

    // -----------------------------------------------------------------------
    // NEW: ApprovalAuditContext tests
    // -----------------------------------------------------------------------

    #[test]
    fn approval_audit_context_with_both_fields() {
        let ctx = ApprovalAuditContext {
            correlation_id: Some("corr-123".to_string()),
            decision_context: Some("{\"key\":\"value\"}".to_string()),
        };
        assert_eq!(ctx.correlation_id.as_deref(), Some("corr-123"));
        assert_eq!(ctx.decision_context.as_deref(), Some("{\"key\":\"value\"}"));
    }

    #[test]
    fn approval_audit_context_clone_is_independent() {
        let ctx = ApprovalAuditContext {
            correlation_id: Some("abc".to_string()),
            decision_context: Some("def".to_string()),
        };
        let cloned = ctx.clone();
        assert_eq!(ctx.correlation_id, cloned.correlation_id);
        assert_eq!(ctx.decision_context, cloned.decision_context);
    }

    #[test]
    fn approval_audit_context_debug_impl() {
        let ctx = ApprovalAuditContext {
            correlation_id: Some("test-id".to_string()),
            decision_context: None,
        };
        let debug_str = format!("{:?}", ctx);
        assert!(debug_str.contains("ApprovalAuditContext"));
        assert!(debug_str.contains("test-id"));
    }

    #[test]
    fn approval_audit_context_only_correlation() {
        let ctx = ApprovalAuditContext {
            correlation_id: Some("only-corr".to_string()),
            decision_context: None,
        };
        assert!(ctx.correlation_id.is_some());
        assert!(ctx.decision_context.is_none());
    }

    #[test]
    fn approval_audit_context_only_decision_context() {
        let ctx = ApprovalAuditContext {
            correlation_id: None,
            decision_context: Some("{}".to_string()),
        };
        assert!(ctx.correlation_id.is_none());
        assert!(ctx.decision_context.is_some());
    }

    // -----------------------------------------------------------------------
    // NEW: Fingerprint edge case tests
    // -----------------------------------------------------------------------

    #[test]
    fn fingerprint_no_optional_fields() {
        let input = PolicyInput::new(ActionKind::SendText, ActorKind::Robot);
        let fp = fingerprint_for_input(&input);
        assert!(fp.starts_with("sha256:"));
        assert_eq!(fp.len(), 71); // "sha256:" + 64 hex
    }

    #[test]
    fn fingerprint_all_optional_fields_set() {
        let input = PolicyInput::new(ActionKind::SendText, ActorKind::Robot)
            .with_pane(42)
            .with_domain("remote")
            .with_text_summary("ls -la")
            .with_workflow("wf-abc")
            .with_command_text("ls -la")
            .with_agent_type("claude")
            .with_pane_title("bash")
            .with_pane_cwd("/home/user");
        let fp = fingerprint_for_input(&input);
        assert!(fp.starts_with("sha256:"));
        assert_eq!(fp.len(), 71);
    }

    #[test]
    fn fingerprint_different_action_kinds() {
        let send = PolicyInput::new(ActionKind::SendText, ActorKind::Robot);
        let spawn = PolicyInput::new(ActionKind::Spawn, ActorKind::Robot);
        let close = PolicyInput::new(ActionKind::Close, ActorKind::Robot);

        let fp_send = fingerprint_for_input(&send);
        let fp_spawn = fingerprint_for_input(&spawn);
        let fp_close = fingerprint_for_input(&close);

        assert_ne!(fp_send, fp_spawn);
        assert_ne!(fp_send, fp_close);
        assert_ne!(fp_spawn, fp_close);
    }

    #[test]
    fn fingerprint_pane_id_changes_hash() {
        let input1 = PolicyInput::new(ActionKind::SendText, ActorKind::Robot).with_pane(1);
        let input2 = PolicyInput::new(ActionKind::SendText, ActorKind::Robot).with_pane(2);
        let input_none = PolicyInput::new(ActionKind::SendText, ActorKind::Robot);

        assert_ne!(
            fingerprint_for_input(&input1),
            fingerprint_for_input(&input2)
        );
        assert_ne!(
            fingerprint_for_input(&input1),
            fingerprint_for_input(&input_none)
        );
    }

    #[test]
    fn fingerprint_domain_changes_hash() {
        let a = PolicyInput::new(ActionKind::SendText, ActorKind::Robot).with_domain("local");
        let b = PolicyInput::new(ActionKind::SendText, ActorKind::Robot).with_domain("remote");

        assert_ne!(fingerprint_for_input(&a), fingerprint_for_input(&b));
    }

    #[test]
    fn fingerprint_agent_type_changes_hash() {
        let a = PolicyInput::new(ActionKind::SendText, ActorKind::Robot).with_agent_type("claude");
        let b = PolicyInput::new(ActionKind::SendText, ActorKind::Robot).with_agent_type("cursor");

        assert_ne!(fingerprint_for_input(&a), fingerprint_for_input(&b));
    }

    #[test]
    fn fingerprint_pane_title_changes_hash() {
        let a = PolicyInput::new(ActionKind::SendText, ActorKind::Robot).with_pane_title("bash");
        let b = PolicyInput::new(ActionKind::SendText, ActorKind::Robot).with_pane_title("zsh");

        assert_ne!(fingerprint_for_input(&a), fingerprint_for_input(&b));
    }

    #[test]
    fn fingerprint_pane_cwd_changes_hash() {
        let a = PolicyInput::new(ActionKind::SendText, ActorKind::Robot).with_pane_cwd("/home");
        let b = PolicyInput::new(ActionKind::SendText, ActorKind::Robot).with_pane_cwd("/tmp");

        assert_ne!(fingerprint_for_input(&a), fingerprint_for_input(&b));
    }

    #[test]
    fn fingerprint_actor_kind_does_not_change_hash() {
        // Actor kind is NOT part of the fingerprint canonical string when surface is fixed.
        let robot = PolicyInput::new(ActionKind::SendText, ActorKind::Robot)
            .with_pane(1)
            .with_surface(PolicySurface::Mux);
        let human = PolicyInput::new(ActionKind::SendText, ActorKind::Human)
            .with_pane(1)
            .with_surface(PolicySurface::Mux);

        assert_eq!(
            fingerprint_for_input(&robot),
            fingerprint_for_input(&human),
            "Actor kind should not affect fingerprint"
        );
    }

    #[test]
    fn fingerprint_surface_changes_hash() {
        let robot_surface = PolicyInput::new(ActionKind::SendText, ActorKind::Robot)
            .with_pane(1)
            .with_surface(PolicySurface::Robot);
        let mcp_surface = PolicyInput::new(ActionKind::SendText, ActorKind::Robot)
            .with_pane(1)
            .with_surface(PolicySurface::Mcp);

        assert_ne!(
            fingerprint_for_input(&robot_surface),
            fingerprint_for_input(&mcp_surface),
            "Policy surface should affect fingerprint"
        );
    }

    // -----------------------------------------------------------------------
    // NEW: summary_for_input edge case tests
    // -----------------------------------------------------------------------

    #[test]
    fn summary_for_input_with_domain_only() {
        let input = PolicyInput::new(ActionKind::Close, ActorKind::Robot).with_domain("remote");
        let s = summary_for_input(&input);
        assert_eq!(s, "close (remote)");
    }

    #[test]
    fn summary_for_input_with_pane_only() {
        let input = PolicyInput::new(ActionKind::Spawn, ActorKind::Robot).with_pane(99);
        let s = summary_for_input(&input);
        assert_eq!(s, "spawn pane 99");
    }

    #[test]
    fn summary_for_input_with_text_summary_only() {
        let input =
            PolicyInput::new(ActionKind::SendText, ActorKind::Robot).with_text_summary("git push");
        let s = summary_for_input(&input);
        assert_eq!(s, "send_text: git push");
    }

    #[test]
    fn summary_for_input_all_action_kinds() {
        // Exercise summary generation for many different action kinds
        let actions = [
            (ActionKind::SendText, "send_text"),
            (ActionKind::SendCtrlC, "send_ctrl_c"),
            (ActionKind::Spawn, "spawn"),
            (ActionKind::Close, "close"),
            (ActionKind::WorkflowRun, "workflow_run"),
            (ActionKind::BrowserAuth, "browser_auth"),
        ];
        for (kind, expected_str) in &actions {
            let input = PolicyInput::new(*kind, ActorKind::Robot);
            let s = summary_for_input(&input);
            assert!(
                s.starts_with(expected_str),
                "Expected summary to start with '{}', got '{}'",
                expected_str,
                s
            );
        }
    }

    #[test]
    fn summary_for_input_full_fields_ordering() {
        // pane appears before domain, domain before text_summary
        let input = PolicyInput::new(ActionKind::SendText, ActorKind::Robot)
            .with_pane(5)
            .with_domain("staging")
            .with_text_summary("deploy");
        let s = summary_for_input(&input);
        let pane_pos = s.find("pane 5").unwrap();
        let domain_pos = s.find("(staging)").unwrap();
        let text_pos = s.find("deploy").unwrap();
        assert!(pane_pos < domain_pos, "pane should appear before domain");
        assert!(
            domain_pos < text_pos,
            "domain should appear before text_summary"
        );
    }

    // -----------------------------------------------------------------------
    // NEW: DEFAULT_CODE_LEN constant test
    // -----------------------------------------------------------------------

    #[test]
    fn default_code_len_is_eight() {
        assert_eq!(DEFAULT_CODE_LEN, 8);
    }

    // -----------------------------------------------------------------------
    // Async integration tests (existing)
    // -----------------------------------------------------------------------

    /// ft-xbnl0.2.3 Cx-first: `consume_for_plan_with_cx` +
    /// `attach_to_decision_with_cx` complete the approval.rs
    /// Cx-first surface. Consolidated parity test covering:
    ///   1. `consume_for_plan_with_cx` succeeds on a matching
    ///      plan_hash.
    ///   2. `consume_for_plan_with_context_with_cx` exercises
    ///      the audit-context branch.
    ///   3. `attach_to_decision_with_cx` with `requires_approval`
    ///      routes through `issue_with_cx` and produces a
    ///      decision with the approval attached.
    ///   4. `attach_to_decision_with_cx` with a decision that
    ///      doesn't require approval is a pure pass-through (no
    ///      storage calls, no checkpoint).
    #[test]
    fn tx_prepare_claims_a_scoped_approval_exactly_once_under_contention() {
        use crate::plan::{StorageBackedPrepareApprovalChecker, TxPrepareApprovalChecker};
        run_async_test(async {
            let dir = tempfile::tempdir().unwrap();
            let storage = StorageHandle::new(&dir.path().join("ft.db").to_string_lossy())
                .await
                .unwrap();
            storage
                .upsert_pane(PaneRecord {
                    pane_id: 5,
                    pane_uuid: None,
                    domain: "local".to_string(),
                    window_id: None,
                    tab_id: None,
                    title: None,
                    cwd: None,
                    tty_name: None,
                    first_seen_at: 1_700_000_000_000,
                    last_seen_at: 1_700_000_000_000,
                    observed: true,
                    ignore_reason: None,
                    last_decision_at: None,
                })
                .await
                .unwrap();
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = PolicyInput::new(ActionKind::SendText, ActorKind::Robot)
                .with_pane(5)
                .with_text_summary("deploy");
            let scope = ApprovalScope::from_input("ws", &input);
            let checker = StorageBackedPrepareApprovalChecker::new(Some(&storage));
            let now = now_ms();

            // One token: the first claim wins, a replay finds nothing left.
            store.issue(&input, None).await.unwrap();
            assert!(checker.has_active_approval(&scope, now).unwrap());
            assert!(checker.claim_approval(&scope, now).unwrap());
            assert!(!checker.claim_approval(&scope, now).unwrap());
            assert!(!checker.has_active_approval(&scope, now).unwrap());

            // A different pane's scope never matches this pane's token.
            store.issue(&input, None).await.unwrap();
            let other = PolicyInput::new(ActionKind::SendText, ActorKind::Robot)
                .with_pane(6)
                .with_text_summary("deploy");
            let other_scope = ApprovalScope::from_input("ws", &other);
            assert!(!checker.claim_approval(&other_scope, now).unwrap());

            // Concurrent prepares racing for that one token: exactly one wins.
            let winners = std::sync::atomic::AtomicUsize::new(0);
            std::thread::scope(|threads| {
                for _ in 0..8 {
                    threads.spawn(|| {
                        let checker = StorageBackedPrepareApprovalChecker::new(Some(&storage));
                        if checker.claim_approval(&scope, now).unwrap() {
                            winners.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                    });
                }
            });
            assert_eq!(winners.load(std::sync::atomic::Ordering::SeqCst), 1);
            storage.shutdown().await.unwrap();
        });
    }

    #[test]
    fn tx_approval_issuer_persists_exact_scope_and_claims_once() {
        use crate::plan::{
            StorageBackedPrepareApprovalChecker, TxApprovalPhase, TxPrepareApprovalChecker,
        };

        run_async_test(async {
            let dir = tempfile::tempdir().unwrap();
            let storage = StorageHandle::new(&dir.path().join("ft.db").to_string_lossy())
                .await
                .unwrap();
            register_tx_approval_pane(&storage).await;
            let contract = tx_approval_contract();
            let prepared = prepare_tx_approval(&contract, "step-a", TxApprovalPhase::Commit);
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let cx = crate::cx::for_testing();
            let request = store.issue_for_tx_with_cx(&cx, &prepared).await.unwrap();
            let record = storage
                .get_approval_token_with_cx(&cx, &request.allow_once_full_hash)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(request.allow_once_code.len(), DEFAULT_CODE_LEN);
            assert_eq!(
                hash_allow_once_code(&request.allow_once_code),
                request.allow_once_full_hash
            );
            assert_eq!(record.workspace_id, prepared.scope().workspace_id());
            assert_eq!(record.action_kind, prepared.scope().action_kind());
            assert_eq!(record.pane_id, prepared.scope().pane_id());
            assert_eq!(
                record.action_fingerprint,
                prepared.scope().action_fingerprint()
            );
            assert_eq!(record.plan_hash.as_deref(), Some(prepared.contract_hash()));
            assert_eq!(
                record.plan_version,
                Some(i32::try_from(prepared.contract_version()).unwrap())
            );
            assert_eq!(record.risk_summary.as_deref(), Some(prepared.summary()));
            assert_eq!(request.summary, prepared.summary());
            assert_eq!(record.expires_at, request.expires_at);
            assert!(record.expires_at > record.created_at);
            assert!(record.used_at.is_none());

            let checker = StorageBackedPrepareApprovalChecker::new(Some(&storage));
            let now = now_ms();
            assert!(checker.has_active_approval(prepared.scope(), now).unwrap());
            assert!(checker.claim_approval(prepared.scope(), now).unwrap());
            assert!(!checker.claim_approval(prepared.scope(), now).unwrap());
            assert!(!checker.has_active_approval(prepared.scope(), now).unwrap());
            assert!(
                storage
                    .get_approval_token_with_cx(&cx, &request.allow_once_full_hash)
                    .await
                    .unwrap()
                    .unwrap()
                    .used_at
                    .is_some()
            );
            storage.shutdown().await.unwrap();
        });
    }

    #[test]
    fn tx_approval_issuer_cannot_authorize_another_step_phase_or_graph() {
        use crate::plan::{
            StorageBackedPrepareApprovalChecker, TxApprovalPhase, TxPrepareApprovalChecker,
        };
        use crate::tx_plan_compiler::{Precondition, PreconditionKind, TxPlan as CheckedPlan};

        run_async_test(async {
            let dir = tempfile::tempdir().unwrap();
            let storage = StorageHandle::new(&dir.path().join("ft.db").to_string_lossy())
                .await
                .unwrap();
            register_tx_approval_pane(&storage).await;
            let contract = tx_approval_contract();
            let prepared = prepare_tx_approval(&contract, "step-a", TxApprovalPhase::Commit);
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            store
                .issue_for_tx_with_cx(&crate::cx::for_testing(), &prepared)
                .await
                .unwrap();

            let other_step = prepare_tx_approval(&contract, "step-b", TxApprovalPhase::Commit);
            let other_phase =
                prepare_tx_approval(&contract, "step-a", TxApprovalPhase::Compensate);
            let mut changed_edge = contract.clone();
            let mut checked = changed_edge.plan.compiled_plan.take().unwrap();
            checked.steps[1].depends_on.clear();
            changed_edge.plan.compiled_plan =
                Some(CheckedPlan::from_steps(&checked.plan_id, checked.steps).unwrap());
            let changed_edge =
                prepare_tx_approval(&changed_edge, "step-a", TxApprovalPhase::Commit);

            let mut changed_requirement = contract.clone();
            let mut checked = changed_requirement.plan.compiled_plan.take().unwrap();
            checked.steps[1].preconditions.push(Precondition {
                kind: PreconditionKind::TargetReachable {
                    target_id: "pane:1".to_string(),
                },
                description: "Check this successor's live pane".to_string(),
                required: true,
            });
            changed_requirement.plan.compiled_plan =
                Some(CheckedPlan::from_steps(&checked.plan_id, checked.steps).unwrap());
            let changed_requirement =
                prepare_tx_approval(&changed_requirement, "step-a", TxApprovalPhase::Commit);

            let checker = StorageBackedPrepareApprovalChecker::new(Some(&storage));
            let now = now_ms();
            for other in [&other_step, &other_phase, &changed_edge, &changed_requirement] {
                assert_ne!(
                    other.scope().action_fingerprint(),
                    prepared.scope().action_fingerprint()
                );
                assert!(!checker.has_active_approval(other.scope(), now).unwrap());
                assert!(!checker.claim_approval(other.scope(), now).unwrap());
            }
            // Refusing a different scope does not spend the reviewed grant.
            assert!(checker.claim_approval(prepared.scope(), now).unwrap());
            storage.shutdown().await.unwrap();
        });
    }

    #[test]
    fn tx_approval_issuer_rejects_wrong_workspace_missing_pane_and_cancellation() {
        run_async_test(async {
            let dir = tempfile::tempdir().unwrap();
            let storage = StorageHandle::new(&dir.path().join("ft.db").to_string_lossy())
                .await
                .unwrap();
            let contract = tx_approval_contract();
            let prepared =
                prepare_tx_approval(&contract, "step-a", crate::plan::TxApprovalPhase::Commit);
            let cx = crate::cx::for_testing();
            let wrong_workspace = ApprovalStore::new(&storage, ApprovalConfig::default(), "other");
            let error = wrong_workspace
                .issue_for_tx_with_cx(&cx, &prepared)
                .await
                .unwrap_err();
            assert!(matches!(error, Error::Policy(_)));
            assert!(error.to_string().contains("another workspace"));

            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let error = store.issue_for_tx_with_cx(&cx, &prepared).await.unwrap_err();
            assert!(error.to_string().contains("pane 1 is not recorded"));
            assert!(error.to_string().contains("ft watch"));
            register_tx_approval_pane(&storage).await;
            let cancelled = crate::cx::for_testing();
            cancelled.cancel_with(
                crate::outcome::CancelKind::User,
                Some("cancel transaction approval before admission"),
            );
            let error = store
                .issue_for_tx_with_cx(&cancelled, &prepared)
                .await
                .unwrap_err();
            assert!(matches!(
                error,
                Error::RuntimeOperation {
                    operation: "approval.issue_for_tx",
                    source: RuntimeOperationSource::Cancelled(_),
                }
            ));
            for workspace in ["ws", "other"] {
                assert_eq!(
                    storage
                        .count_active_approvals_with_cx(&cx, workspace, now_ms())
                        .await
                        .unwrap(),
                    0
                );
            }
            storage.shutdown().await.unwrap();
        });
    }

    #[test]
    fn tx_approval_issuer_shares_capacity_and_refuses_expired_claims() {
        use crate::plan::{
            StorageBackedPrepareApprovalChecker, TxApprovalPhase, TxPrepareApprovalChecker,
        };

        run_async_test(async {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("ft.db");
            let storage = StorageHandle::new(&db_path.to_string_lossy()).await.unwrap();
            let second = StorageHandle::new(&db_path.to_string_lossy()).await.unwrap();
            register_tx_approval_pane(&storage).await;
            let config = ApprovalConfig {
                max_active_tokens: 1,
                ..ApprovalConfig::default()
            };
            let plain = ApprovalStore::new(&storage, config.clone(), "ws");
            let planned = ApprovalStore::new(&second, config, "ws");
            let cx = crate::cx::for_testing();
            let contract = tx_approval_contract();
            let prepared = prepare_tx_approval(&contract, "step-a", TxApprovalPhase::Commit);
            let input = PolicyInput::new(ActionKind::Spawn, ActorKind::Robot);

            let plain_request = plain.issue_with_cx(&cx, &input, None).await.unwrap();
            assert!(matches!(
                planned.issue_for_tx_with_cx(&cx, &prepared).await,
                Err(Error::Policy(_))
            ));
            assert!(
                plain
                    .consume_with_cx(&cx, &plain_request.allow_once_code, &input)
                    .await
                    .unwrap()
                    .is_some()
            );
            let request = planned.issue_for_tx_with_cx(&cx, &prepared).await.unwrap();
            assert!(matches!(
                plain.issue_with_cx(&cx, &input, None).await,
                Err(Error::Policy(_))
            ));
            let checker = StorageBackedPrepareApprovalChecker::new(Some(&storage));
            let expired_at = request.expires_at.saturating_add(1);
            assert!(
                !checker
                    .has_active_approval(prepared.scope(), expired_at)
                    .unwrap()
            );
            assert!(!checker.claim_approval(prepared.scope(), expired_at).unwrap());
            assert!(
                storage
                    .get_approval_token_with_cx(&cx, &request.allow_once_full_hash)
                    .await
                    .unwrap()
                    .unwrap()
                    .used_at
                    .is_none()
            );
            storage.shutdown().await.unwrap();
            second.shutdown().await.unwrap();
        });
    }

    #[test]
    fn issuing_for_an_unrecorded_pane_names_the_fix_not_the_foreign_key() {
        run_async_test(async {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("ft.db");
            let storage = StorageHandle::new(&db_path.to_string_lossy())
                .await
                .unwrap();
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = PolicyInput::new(ActionKind::SendText, ActorKind::Robot).with_pane(77);

            for result in [
                store.issue(&input, None).await,
                store
                    .issue_for_plan(&input, "sha256:unrecorded", Some(1), None)
                    .await,
            ] {
                let message = result.expect_err("unrecorded pane").to_string();
                assert!(message.contains("pane 77 is not recorded"), "{message}");
                assert!(message.contains("ft watch"), "{message}");
                assert!(!message.contains("FOREIGN KEY"), "{message}");
            }

            // Pane-less actions are unaffected.
            let paneless = PolicyInput::new(ActionKind::SendText, ActorKind::Robot);
            store.issue(&paneless, None).await.unwrap();
            storage.shutdown().await.unwrap();
        });
    }

    #[test]
    fn approval_rs_cx_first_trail_complete() {
        run_async_test(async {
            let temp_dir = std::env::temp_dir();
            let db_path = temp_dir.join(format!(
                "wa_test_approval_trail_complete_{}.db",
                std::process::id()
            ));
            let db_path_str = db_path.to_string_lossy().to_string();

            let storage = StorageHandle::new(&db_path_str).await.unwrap();
            let pane = PaneRecord {
                pane_id: 1,
                pane_uuid: None,
                domain: "local".to_string(),
                window_id: None,
                tab_id: None,
                title: Some("test".to_string()),
                cwd: None,
                tty_name: None,
                first_seen_at: 1_700_000_000_000,
                last_seen_at: 1_700_000_000_000,
                observed: true,
                ignore_reason: None,
                last_decision_at: None,
            };
            storage.upsert_pane(pane).await.unwrap();

            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();
            let cx = crate::cx::for_request();
            let plan_hash = "sha256:tick62-trail-complete";

            // Path 1: consume_for_plan_with_cx (shorthand)
            let req1 = store
                .issue_for_plan_with_cx(&cx, &input, plan_hash, Some(11), None)
                .await
                .unwrap();
            let consumed1 = store
                .consume_for_plan_with_cx(&cx, &req1.allow_once_code, &input, plan_hash)
                .await
                .unwrap();
            assert!(
                consumed1.is_some(),
                "consume_for_plan_with_cx must succeed on matching plan_hash"
            );

            // Path 2: consume_for_plan_with_context_with_cx with audit
            let req2 = store
                .issue_for_plan_with_cx(&cx, &input, plan_hash, Some(22), None)
                .await
                .unwrap();
            let audit_ctx = ApprovalAuditContext {
                correlation_id: Some("corr-cx-62".to_string()),
                decision_context: None,
            };
            let consumed2 = store
                .consume_for_plan_with_context_with_cx(
                    &cx,
                    &req2.allow_once_code,
                    &input,
                    plan_hash,
                    Some(audit_ctx),
                )
                .await
                .unwrap();
            assert!(
                consumed2.is_some(),
                "consume_for_plan_with_context_with_cx must succeed"
            );

            // Path 3: attach_to_decision_with_cx with RequireApproval
            let require_decision = PolicyDecision::require_approval("needs review");
            assert!(require_decision.requires_approval());
            let with_approval = store
                .attach_to_decision_with_cx(
                    &cx,
                    require_decision,
                    &input,
                    Some("Cx-first attach".to_string()),
                )
                .await
                .unwrap();
            let PolicyDecision::RequireApproval { approval, .. } = &with_approval else {
                assert!(
                    false,
                    "attach_to_decision_with_cx must preserve RequireApproval decisions"
                );
                return;
            };
            let attached_code = {
                assert!(
                    approval.is_some(),
                    "attach_to_decision_with_cx must attach approval when required"
                );
                approval.as_ref().unwrap().allow_once_code.clone()
            };

            // Verify the attached token is consumable (round-trip).
            let consumed3 = store
                .consume_with_cx(&cx, &attached_code, &input)
                .await
                .unwrap();
            assert!(
                consumed3.is_some(),
                "token attached via attach_to_decision_with_cx must be consumable"
            );

            // Path 4: attach_to_decision_with_cx on a decision
            // that does NOT require approval — pure pass-through.
            let allow_decision = PolicyDecision::allow();
            assert!(!allow_decision.requires_approval());
            let unchanged = store
                .attach_to_decision_with_cx(&cx, allow_decision, &input, None)
                .await
                .unwrap();
            assert!(
                !unchanged.requires_approval(),
                "attach_to_decision_with_cx must pass through non-approval decision"
            );
            assert!(
                matches!(unchanged, PolicyDecision::Allow { .. }),
                "pass-through must preserve the Allow variant"
            );

            storage.shutdown().await.unwrap();
            let _ = std::fs::remove_file(&db_path);
            let _ = std::fs::remove_file(format!("{db_path_str}-wal"));
            let _ = std::fs::remove_file(format!("{db_path_str}-shm"));
        });
    }

    /// ft-xbnl0.2.3 Cx-first: `consume_with_cx` must match the
    /// legacy `consume` for an uncancelled cx. Issues a token
    /// via the legacy path, then consumes via the Cx-first path,
    /// verifying:
    ///   * first consume returns Some (token valid + consumed).
    ///   * second consume returns None (token exhausted).
    ///   * same consumed-token fields as the legacy consume would
    ///     produce (proven indirectly by the round-trip working).
    ///
    /// Also exercises `consume_with_context_with_cx` by passing
    /// an explicit audit_context to verify the delegation hop
    /// (`consume_with_cx` → `consume_with_context_with_cx`) works.
    #[test]
    fn consume_with_cx_matches_legacy_and_exhausts_token() {
        run_async_test(async {
            let temp_dir = std::env::temp_dir();
            let db_path = temp_dir.join(format!(
                "wa_test_approval_consume_cx_{}.db",
                std::process::id()
            ));
            let db_path_str = db_path.to_string_lossy().to_string();

            let storage = StorageHandle::new(&db_path_str).await.unwrap();
            let pane = PaneRecord {
                pane_id: 1,
                pane_uuid: None,
                domain: "local".to_string(),
                window_id: None,
                tab_id: None,
                title: Some("test".to_string()),
                cwd: None,
                tty_name: None,
                first_seen_at: 1_700_000_000_000,
                last_seen_at: 1_700_000_000_000,
                observed: true,
                ignore_reason: None,
                last_decision_at: None,
            };
            storage.upsert_pane(pane).await.unwrap();

            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();
            let cx = crate::cx::for_request();

            // Path 1: legacy issue, Cx-first consume.
            let req = store.issue(&input, None).await.unwrap();
            let consumed = store
                .consume_with_cx(&cx, &req.allow_once_code, &input)
                .await
                .unwrap();
            assert!(
                consumed.is_some(),
                "Cx-first consume must succeed on legacy-issued token"
            );
            let retry = store
                .consume_with_cx(&cx, &req.allow_once_code, &input)
                .await
                .unwrap();
            assert!(
                retry.is_none(),
                "second consume_with_cx must find exhausted token"
            );

            // Path 2: Cx-first issue, Cx-first consume_with_context
            // with an explicit audit_context. Exercises the
            // audit-fire path (record.is_some() branch).
            let req2 = store
                .issue_with_cx(&cx, &input, Some("second token".to_string()))
                .await
                .unwrap();
            let audit_ctx = ApprovalAuditContext {
                correlation_id: Some("corr-cx-61".to_string()),
                decision_context: None,
            };
            let consumed2 = store
                .consume_with_context_with_cx(&cx, &req2.allow_once_code, &input, Some(audit_ctx))
                .await
                .unwrap();
            assert!(
                consumed2.is_some(),
                "consume_with_context_with_cx must succeed on Cx-issued token"
            );

            storage.shutdown().await.unwrap();
            let _ = std::fs::remove_file(&db_path);
            let _ = std::fs::remove_file(format!("{db_path_str}-wal"));
            let _ = std::fs::remove_file(format!("{db_path_str}-shm"));
        });
    }

    /// ft-xbnl0.2.3 Cx-first: `issue_for_plan_with_cx` must match
    /// the legacy `issue_for_plan` for an uncancelled cx.
    /// Parallel to tick-59's `issue_with_cx` test with the
    /// additional plan_hash binding check: the Cx-first-issued
    /// plan-bound token must be consumable via the legacy
    /// `consume_for_plan` only when the SAME plan_hash is
    /// presented (TOCTOU protection preserved), and a mismatched
    /// plan_hash must still fail even though the token itself is
    /// valid.
    #[test]
    fn issue_for_plan_with_cx_preserves_plan_binding() {
        run_async_test(async {
            let temp_dir = std::env::temp_dir();
            let db_path = temp_dir.join(format!(
                "wa_test_approval_issue_plan_cx_{}.db",
                std::process::id()
            ));
            let db_path_str = db_path.to_string_lossy().to_string();

            let storage = StorageHandle::new(&db_path_str).await.unwrap();
            let pane = PaneRecord {
                pane_id: 1,
                pane_uuid: None,
                domain: "local".to_string(),
                window_id: None,
                tab_id: None,
                title: Some("test".to_string()),
                cwd: None,
                tty_name: None,
                first_seen_at: 1_700_000_000_000,
                last_seen_at: 1_700_000_000_000,
                observed: true,
                ignore_reason: None,
                last_decision_at: None,
            };
            storage.upsert_pane(pane).await.unwrap();

            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();
            let cx = crate::cx::for_request();
            let plan_hash = "sha256:plan-cx-binding-test";

            // Token 1: test matching plan_hash consumes successfully.
            let request_match = store
                .issue_for_plan_with_cx(
                    &cx,
                    &input,
                    plan_hash,
                    Some(7),
                    Some("Cx-first plan binding".to_string()),
                )
                .await
                .unwrap();
            assert!(request_match.allow_once_full_hash.starts_with("sha256:"));
            assert_eq!(request_match.summary, "Cx-first plan binding");

            let matched = store
                .consume_for_plan(&request_match.allow_once_code, &input, plan_hash)
                .await
                .unwrap();
            assert!(
                matched.is_some(),
                "matching plan_hash must consume Cx-issued plan-bound token"
            );
            let approval_record = matched.unwrap();
            assert_eq!(approval_record.plan_hash.as_deref(), Some(plan_hash));
            assert_eq!(approval_record.plan_version, Some(7));
            assert_eq!(
                approval_record.risk_summary.as_deref(),
                Some("Cx-first plan binding")
            );

            // Token 2: test mismatched plan_hash rejects.
            // The legacy semantic is TOCTOU-safe — a mismatched
            // plan_hash returns None but also consumes the token
            // so it cannot be reused with the correct hash.
            let request_mismatch = store
                .issue_for_plan_with_cx(&cx, &input, plan_hash, Some(7), None)
                .await
                .unwrap();
            let rejected = store
                .consume_for_plan(
                    &request_mismatch.allow_once_code,
                    &input,
                    "sha256:wrong-plan",
                )
                .await
                .unwrap();
            assert!(
                rejected.is_none(),
                "mismatched plan_hash must reject consumption"
            );
            // Double-check: even re-trying with the correct hash
            // fails because the token was already consumed (TOCTOU
            // protection — a mismatched presentation invalidates
            // the token).
            let retry = store
                .consume_for_plan(&request_mismatch.allow_once_code, &input, plan_hash)
                .await
                .unwrap();
            assert!(
                retry.is_none(),
                "TOCTOU protection: mismatched plan_hash must have consumed the token"
            );

            storage.shutdown().await.unwrap();
            let _ = std::fs::remove_file(&db_path);
            let _ = std::fs::remove_file(format!("{db_path_str}-wal"));
            let _ = std::fs::remove_file(format!("{db_path_str}-shm"));
        });
    }

    /// ft-xbnl0.2.3 Cx-first: `issue_with_cx` must match the
    /// legacy `issue` for an uncancelled cx. Exercises the full
    /// token-issue flow (count_active_approvals + insert_approval_token)
    /// and asserts the returned ApprovalRequest has the same
    /// structural shape as the legacy path. Also verifies the
    /// Cx-first-issued token is consumable by the legacy
    /// `consume` — proving the checkpoint seams don't corrupt any
    /// token state.
    #[test]
    fn issue_with_cx_matches_legacy_and_is_consumable() {
        run_async_test(async {
            let temp_dir = std::env::temp_dir();
            let db_path = temp_dir.join(format!(
                "wa_test_approval_issue_cx_{}.db",
                std::process::id()
            ));
            let db_path_str = db_path.to_string_lossy().to_string();

            let storage = StorageHandle::new(&db_path_str).await.unwrap();
            let pane = PaneRecord {
                pane_id: 1,
                pane_uuid: None,
                domain: "local".to_string(),
                window_id: None,
                tab_id: None,
                title: Some("test".to_string()),
                cwd: None,
                tty_name: None,
                first_seen_at: 1_700_000_000_000,
                last_seen_at: 1_700_000_000_000,
                observed: true,
                ignore_reason: None,
                last_decision_at: None,
            };
            storage.upsert_pane(pane).await.unwrap();

            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();
            let cx = crate::cx::for_request();

            // Cx-first issue
            let request = store.issue_with_cx(&cx, &input, None).await.unwrap();

            // Structural checks mirror the legacy `issue_and_consume_allow_once` test.
            assert!(request.allow_once_full_hash.starts_with("sha256:"));
            assert_eq!(
                request.command,
                format!("ft approve {}", request.allow_once_code)
            );

            // The Cx-first-issued token must be consumable by the
            // legacy consume path. This proves the token was
            // written to storage with the same schema/fingerprint
            // the legacy consumer expects.
            let consumed = store
                .consume(&request.allow_once_code, &input)
                .await
                .unwrap();
            assert!(
                consumed.is_some(),
                "Cx-first-issued token must be consumable by legacy consume"
            );

            // Double-consume should fail (token exhausted) —
            // same invariant as legacy.
            let second = store
                .consume(&request.allow_once_code, &input)
                .await
                .unwrap();
            assert!(second.is_none(), "token should be exhausted after consume");

            storage.shutdown().await.unwrap();
            let _ = std::fs::remove_file(&db_path);
            let _ = std::fs::remove_file(format!("{db_path_str}-wal"));
            let _ = std::fs::remove_file(format!("{db_path_str}-shm"));
        });
    }

    #[test]
    fn issue_and_consume_allow_once() {
        run_async_test(async {
            let temp_dir = std::env::temp_dir();
            let db_path = temp_dir.join(format!("wa_test_approval_{}.db", std::process::id()));
            let db_path_str = db_path.to_string_lossy().to_string();

            let storage = StorageHandle::new(&db_path_str).await.unwrap();
            let pane = PaneRecord {
                pane_id: 1,
                pane_uuid: None,
                domain: "local".to_string(),
                window_id: None,
                tab_id: None,
                title: Some("test".to_string()),
                cwd: None,
                tty_name: None,
                first_seen_at: 1_700_000_000_000,
                last_seen_at: 1_700_000_000_000,
                observed: true,
                ignore_reason: None,
                last_decision_at: None,
            };
            storage.upsert_pane(pane).await.unwrap();

            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();
            let request = store.issue(&input, None).await.unwrap();

            assert!(request.allow_once_full_hash.starts_with("sha256:"));
            assert_eq!(
                request.command,
                format!("ft approve {}", request.allow_once_code)
            );

            let consumed = store
                .consume(&request.allow_once_code, &input)
                .await
                .unwrap();
            assert!(consumed.is_some());

            let second = store
                .consume(&request.allow_once_code, &input)
                .await
                .unwrap();
            assert!(second.is_none());

            storage.shutdown().await.unwrap();
            let _ = std::fs::remove_file(&db_path);
            let _ = std::fs::remove_file(format!("{db_path_str}-wal"));
            let _ = std::fs::remove_file(format!("{db_path_str}-shm"));
        });
    }

    #[test]
    fn scope_mismatch_does_not_consume() {
        run_async_test(async {
            let temp_dir = std::env::temp_dir();
            let db_path =
                temp_dir.join(format!("wa_test_approval_scope_{}.db", std::process::id()));
            let db_path_str = db_path.to_string_lossy().to_string();

            let storage = StorageHandle::new(&db_path_str).await.unwrap();
            let pane = PaneRecord {
                pane_id: 1,
                pane_uuid: None,
                domain: "local".to_string(),
                window_id: None,
                tab_id: None,
                title: Some("test".to_string()),
                cwd: None,
                tty_name: None,
                first_seen_at: 1_700_000_000_000,
                last_seen_at: 1_700_000_000_000,
                observed: true,
                ignore_reason: None,
                last_decision_at: None,
            };
            storage.upsert_pane(pane).await.unwrap();

            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();
            let request = store.issue(&input, None).await.unwrap();

            let wrong_pane = PolicyInput::new(ActionKind::SendText, ActorKind::Robot)
                .with_pane(2)
                .with_domain("local")
                .with_text_summary("echo hi");
            let consumed = store
                .consume(&request.allow_once_code, &wrong_pane)
                .await
                .unwrap();
            assert!(consumed.is_none());

            storage.shutdown().await.unwrap();
            let _ = std::fs::remove_file(&db_path);
            let _ = std::fs::remove_file(format!("{db_path_str}-wal"));
            let _ = std::fs::remove_file(format!("{db_path_str}-shm"));
        });
    }

    #[test]
    fn max_active_tokens_enforced() {
        run_async_test(async {
            let temp_dir = std::env::temp_dir();
            let db_path =
                temp_dir.join(format!("wa_test_approval_limit_{}.db", std::process::id()));
            let db_path_str = db_path.to_string_lossy().to_string();

            let storage = StorageHandle::new(&db_path_str).await.unwrap();
            let pane = PaneRecord {
                pane_id: 1,
                pane_uuid: None,
                domain: "local".to_string(),
                window_id: None,
                tab_id: None,
                title: Some("test".to_string()),
                cwd: None,
                tty_name: None,
                first_seen_at: 1_700_000_000_000,
                last_seen_at: 1_700_000_000_000,
                observed: true,
                ignore_reason: None,
                last_decision_at: None,
            };
            storage.upsert_pane(pane).await.unwrap();

            let config = ApprovalConfig {
                max_active_tokens: 1,
                ..ApprovalConfig::default()
            };
            let store = ApprovalStore::new(&storage, config, "ws");
            let input = base_input();
            store.issue(&input, None).await.unwrap();

            let second = store.issue(&input, None).await;
            assert!(matches!(second, Err(Error::Policy(_))));

            storage.shutdown().await.unwrap();
            let _ = std::fs::remove_file(&db_path);
            let _ = std::fs::remove_file(format!("{db_path_str}-wal"));
            let _ = std::fs::remove_file(format!("{db_path_str}-shm"));
        });
    }

    #[test]
    fn plain_and_plan_issuance_share_capacity_across_storage_handles() {
        run_async_test(async {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("approval-capacity.db");
            let first = StorageHandle::new(&db_path.to_string_lossy())
                .await
                .unwrap();
            let second = StorageHandle::new(&db_path.to_string_lossy())
                .await
                .unwrap();
            let config = ApprovalConfig {
                max_active_tokens: 1,
                ..ApprovalConfig::default()
            };
            let plain = ApprovalStore::new(&first, config.clone(), "shared");
            let planned = ApprovalStore::new(&second, config, "shared");
            let input = PolicyInput::new(ActionKind::Spawn, ActorKind::Robot);
            let cx = crate::cx::for_testing();

            let plain_token = plain.issue_with_cx(&cx, &input, None).await.unwrap();
            let refused = planned
                .issue_for_plan_with_cx(&cx, &input, "plan-hash", Some(1), None)
                .await
                .unwrap_err();
            assert!(matches!(refused, Error::Policy(_)));
            assert!(
                plain
                    .consume_with_cx(&cx, &plain_token.allow_once_code, &input)
                    .await
                    .unwrap()
                    .is_some()
            );

            let plan_bound_token = planned
                .issue_for_plan_with_cx(&cx, &input, "plan-hash", Some(1), None)
                .await
                .unwrap();
            let refused = plain.issue_with_cx(&cx, &input, None).await.unwrap_err();
            assert!(matches!(refused, Error::Policy(_)));
            assert!(
                planned
                    .consume_for_plan_with_cx(
                        &cx,
                        &plan_bound_token.allow_once_code,
                        &input,
                        "plan-hash",
                    )
                    .await
                    .unwrap()
                    .is_some()
            );
            plain.issue_with_cx(&cx, &input, None).await.unwrap();
            assert_eq!(
                first
                    .count_active_approvals_with_cx(&cx, "shared", now_ms())
                    .await
                    .unwrap(),
                1
            );

            first.shutdown().await.unwrap();
            second.shutdown().await.unwrap();
        });
    }

    #[test]
    fn expired_token_cannot_be_consumed() {
        run_async_test(async {
            let temp_dir = std::env::temp_dir();
            let db_path =
                temp_dir.join(format!("wa_test_approval_expiry_{}.db", std::process::id()));
            let db_path_str = db_path.to_string_lossy().to_string();

            let storage = StorageHandle::new(&db_path_str).await.unwrap();
            let pane = PaneRecord {
                pane_id: 1,
                pane_uuid: None,
                domain: "local".to_string(),
                window_id: None,
                tab_id: None,
                title: Some("test".to_string()),
                cwd: None,
                tty_name: None,
                first_seen_at: 1_700_000_000_000,
                last_seen_at: 1_700_000_000_000,
                observed: true,
                ignore_reason: None,
                last_decision_at: None,
            };
            storage.upsert_pane(pane).await.unwrap();

            // Create store with 0 second expiry (tokens expire immediately)
            let config = ApprovalConfig {
                token_expiry_secs: 0,
                ..ApprovalConfig::default()
            };
            let store = ApprovalStore::new(&storage, config, "ws");
            let input = base_input();

            // Issue a token (will have expires_at = now)
            let request = store.issue(&input, None).await.unwrap();

            wait_until_after_ms(request.expires_at);

            // Try to consume - should fail because token has expired
            let consumed = store
                .consume(&request.allow_once_code, &input)
                .await
                .unwrap();
            assert!(consumed.is_none(), "Expired token should not be consumable");

            storage.shutdown().await.unwrap();
            let _ = std::fs::remove_file(&db_path);
            let _ = std::fs::remove_file(format!("{db_path_str}-wal"));
            let _ = std::fs::remove_file(format!("{db_path_str}-shm"));
        });
    }

    #[test]
    fn consume_with_context_records_correlation() {
        run_async_test(async {
            let temp_dir = std::env::temp_dir();
            let db_path = temp_dir.join(format!(
                "wa_test_approval_context_{}.db",
                std::process::id()
            ));
            let db_path_str = db_path.to_string_lossy().to_string();

            let storage = StorageHandle::new(&db_path_str).await.unwrap();
            let pane = PaneRecord {
                pane_id: 1,
                pane_uuid: None,
                domain: "local".to_string(),
                window_id: None,
                tab_id: None,
                title: Some("test".to_string()),
                cwd: None,
                tty_name: None,
                first_seen_at: 1_700_000_000_000,
                last_seen_at: 1_700_000_000_000,
                observed: true,
                ignore_reason: None,
                last_decision_at: None,
            };
            storage.upsert_pane(pane).await.unwrap();

            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();
            let request = store.issue(&input, None).await.unwrap();

            let audit_context = ApprovalAuditContext {
                correlation_id: Some("sha256:testcorr".to_string()),
                decision_context: Some("{\"stage\":\"approval\"}".to_string()),
            };
            let consumed = store
                .consume_with_context(&request.allow_once_code, &input, Some(audit_context))
                .await
                .unwrap();
            assert!(consumed.is_some());

            let query = AuditQuery {
                correlation_id: Some("sha256:testcorr".to_string()),
                ..Default::default()
            };
            let audits = storage.get_audit_actions(query).await.unwrap();
            assert_eq!(audits.len(), 1);
            assert_eq!(audits[0].actor_kind, "robot");
            assert_eq!(audits[0].correlation_id.as_deref(), Some("sha256:testcorr"));
            assert_eq!(
                audits[0].decision_context.as_deref(),
                Some("{\"stage\":\"approval\"}")
            );

            storage.shutdown().await.unwrap();
            let _ = std::fs::remove_file(&db_path);
            let _ = std::fs::remove_file(format!("{db_path_str}-wal"));
            let _ = std::fs::remove_file(format!("{db_path_str}-shm"));
        });
    }

    #[test]
    fn different_action_fingerprint_prevents_consumption() {
        run_async_test(async {
            let temp_dir = std::env::temp_dir();
            let db_path = temp_dir.join(format!(
                "wa_test_approval_fingerprint_{}.db",
                std::process::id()
            ));
            let db_path_str = db_path.to_string_lossy().to_string();

            let storage = StorageHandle::new(&db_path_str).await.unwrap();
            let pane = PaneRecord {
                pane_id: 1,
                pane_uuid: None,
                domain: "local".to_string(),
                window_id: None,
                tab_id: None,
                title: Some("test".to_string()),
                cwd: None,
                tty_name: None,
                first_seen_at: 1_700_000_000_000,
                last_seen_at: 1_700_000_000_000,
                observed: true,
                ignore_reason: None,
                last_decision_at: None,
            };
            storage.upsert_pane(pane).await.unwrap();

            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();
            let request = store.issue(&input, None).await.unwrap();

            // Try to consume with same pane but different text summary (different fingerprint)
            let different_text = PolicyInput::new(ActionKind::SendText, ActorKind::Robot)
                .with_pane(1)
                .with_domain("local")
                .with_text_summary("echo different") // Different text
                .with_capabilities(PaneCapabilities {
                    is_reserved: Some(false),
                    ..PaneCapabilities::prompt()
                });

            let consumed = store
                .consume(&request.allow_once_code, &different_text)
                .await
                .unwrap();
            assert!(
                consumed.is_none(),
                "Token should only work with matching fingerprint"
            );

            // Original input should still work
            let consumed = store
                .consume(&request.allow_once_code, &input)
                .await
                .unwrap();
            assert!(consumed.is_some(), "Token should work with matching input");

            storage.shutdown().await.unwrap();
            let _ = std::fs::remove_file(&db_path);
            let _ = std::fs::remove_file(format!("{db_path_str}-wal"));
            let _ = std::fs::remove_file(format!("{db_path_str}-shm"));
        });
    }

    /// Helper to create a test storage handle with a pane registered
    async fn setup_test_storage(suffix: &str) -> (StorageHandle, std::path::PathBuf) {
        let temp_dir = std::env::temp_dir();
        let db_path = temp_dir.join(format!(
            "wa_test_plan_hash_{suffix}_{}.db",
            std::process::id()
        ));
        let storage = StorageHandle::new(&db_path.to_string_lossy())
            .await
            .unwrap();
        let pane = PaneRecord {
            pane_id: 1,
            pane_uuid: None,
            domain: "local".to_string(),
            window_id: None,
            tab_id: None,
            title: Some("test".to_string()),
            cwd: None,
            tty_name: None,
            first_seen_at: 1_700_000_000_000,
            last_seen_at: 1_700_000_000_000,
            observed: true,
            ignore_reason: None,
            last_decision_at: None,
        };
        storage.upsert_pane(pane).await.unwrap();
        (storage, db_path)
    }

    fn remove_storage_files(paths: Vec<std::path::PathBuf>) {
        for path in paths {
            let _ = std::fs::remove_file(path);
        }
    }

    async fn cleanup_storage(storage: StorageHandle, db_path: &std::path::Path) {
        storage.shutdown().await.unwrap();
        let db_path_str = db_path.to_string_lossy();
        let paths = vec![
            db_path.to_path_buf(),
            std::path::PathBuf::from(format!("{db_path_str}-wal")),
            std::path::PathBuf::from(format!("{db_path_str}-shm")),
        ];
        crate::runtime_async::spawn_blocking(move || remove_storage_files(paths))
            .await
            .unwrap();
    }

    #[test]
    fn pre_approval_cross_examination_audit_does_not_consume_token() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("pre_approval_cross_exam").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();
            let plan_hash = "sha256:pre-approval-plan";
            let request = store
                .issue_for_plan(
                    &input,
                    plan_hash,
                    Some(1),
                    Some("needs operator review".to_string()),
                )
                .await
                .unwrap();

            let mut transcript = PreApprovalCrossExamination::new("cross-exam-audit-1");
            transcript
                .push_operator_question("Justify this mutation before approval.", 1_700_000_001_000)
                .push_agent_response(
                    "The pending action is still gated by the approval token.",
                    1_700_000_001_001,
                );

            let audit_id = store
                .record_pre_approval_cross_examination(
                    &crate::cx::for_request(),
                    &input,
                    &transcript,
                    Some("corr-pre-approval-cross-exam".to_string()),
                )
                .await
                .unwrap();
            assert!(audit_id > 0);

            let audits = storage
                .get_audit_actions(AuditQuery {
                    correlation_id: Some("corr-pre-approval-cross-exam".to_string()),
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(audits.len(), 1);
            let Some(audit) = audits.into_iter().next() else {
                return;
            };
            assert_eq!(audit.action_kind, "pre_approval_cross_examination");
            assert_eq!(audit.policy_decision, "require_approval");
            assert_eq!(audit.result, "recorded");

            let context = parse_decision_context(audit.decision_context.as_deref());
            assert_eq!(
                evidence(&context, "stage"),
                Some("pre_approval_cross_examination")
            );
            assert_eq!(
                evidence(&context, "transcript_hash"),
                Some(transcript.transcript_hash().as_str())
            );

            let consumed = store
                .consume_for_plan(&request.allow_once_code, &input, plan_hash)
                .await
                .unwrap();
            assert!(
                consumed.is_some(),
                "recording cross-examination must not consume or grant the approval token"
            );

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn issue_and_consume_plan_bound_approval() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("issue_consume").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();
            let plan_hash = "sha256:plan123abc";

            let request = store
                .issue_for_plan(&input, plan_hash, Some(1), Some("Low risk".to_string()))
                .await
                .unwrap();

            assert!(request.allow_once_full_hash.starts_with("sha256:"));

            // Consume with matching plan_hash succeeds
            let consumed = store
                .consume_for_plan(&request.allow_once_code, &input, plan_hash)
                .await
                .unwrap();
            assert!(consumed.is_some(), "Matching plan_hash should succeed");

            let approval_record = consumed.unwrap();
            assert_eq!(approval_record.plan_hash.as_deref(), Some(plan_hash));
            assert_eq!(approval_record.plan_version, Some(1));
            assert_eq!(approval_record.risk_summary.as_deref(), Some("Low risk"));

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn plan_hash_mismatch_rejects_consumption() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("mismatch").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();
            let plan_hash = "sha256:originalplan";

            let request = store
                .issue_for_plan(&input, plan_hash, Some(1), None)
                .await
                .unwrap();

            // Consume with different plan_hash is rejected
            let consumed = store
                .consume_for_plan(&request.allow_once_code, &input, "sha256:differentplan")
                .await
                .unwrap();
            assert!(consumed.is_none(), "Mismatched plan_hash must be rejected");

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn consume_for_plan_with_context_records_audit_for_matching_hash() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("plan_ctx_match").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();
            let plan_hash = "sha256:planctxmatch";
            let correlation_id = "sha256:planctxmatchcorr".to_string();

            let request = store
                .issue_for_plan(&input, plan_hash, Some(7), Some("Plan-bound".to_string()))
                .await
                .unwrap();

            let consumed = store
                .consume_for_plan_with_context(
                    &request.allow_once_code,
                    &input,
                    plan_hash,
                    Some(ApprovalAuditContext {
                        correlation_id: Some(correlation_id.clone()),
                        decision_context: Some("{\"stage\":\"approval\"}".to_string()),
                    }),
                )
                .await
                .unwrap();
            assert!(consumed.is_some(), "matching plan_hash should succeed");

            let audits = storage
                .get_audit_actions(AuditQuery {
                    correlation_id: Some(correlation_id),
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(audits.len(), 1);
            assert_eq!(
                audits[0].decision_context.as_deref(),
                Some("{\"stage\":\"approval\"}")
            );

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn consume_for_plan_with_context_skips_grant_audit_on_plan_hash_mismatch() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("plan_ctx_mismatch").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();
            let correlation_id = "sha256:planctxmismatchcorr".to_string();

            let request = store
                .issue_for_plan(&input, "sha256:originalplanctx", Some(3), None)
                .await
                .unwrap();

            let consumed = store
                .consume_for_plan_with_context(
                    &request.allow_once_code,
                    &input,
                    "sha256:differentplanctx",
                    Some(ApprovalAuditContext {
                        correlation_id: Some(correlation_id.clone()),
                        decision_context: Some("{\"stage\":\"approval\"}".to_string()),
                    }),
                )
                .await
                .unwrap();
            assert!(consumed.is_none(), "mismatched plan_hash must be rejected");

            let audits = storage
                .get_audit_actions(AuditQuery {
                    correlation_id: Some(correlation_id),
                    ..Default::default()
                })
                .await
                .unwrap();
            assert!(
                audits.is_empty(),
                "rejected mismatches must not emit grant audits"
            );

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn plan_bound_token_expired_cannot_consume() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("expired").await;
            let config = ApprovalConfig {
                token_expiry_secs: 0, // Expire immediately
                ..ApprovalConfig::default()
            };
            let store = ApprovalStore::new(&storage, config, "ws");
            let input = base_input();
            let plan_hash = "sha256:expiredplan";

            let request = store
                .issue_for_plan(&input, plan_hash, Some(1), None)
                .await
                .unwrap();

            wait_until_after_ms(request.expires_at);

            let consumed = store
                .consume_for_plan(&request.allow_once_code, &input, plan_hash)
                .await
                .unwrap();
            assert!(
                consumed.is_none(),
                "Expired plan-bound token should not be consumable"
            );

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn plan_bound_scope_violation_rejected() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("scope").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();
            let plan_hash = "sha256:scopedplan";

            let request = store
                .issue_for_plan(&input, plan_hash, Some(1), None)
                .await
                .unwrap();

            // Wrong pane = scope violation
            let wrong_pane = PolicyInput::new(ActionKind::SendText, ActorKind::Robot)
                .with_pane(99)
                .with_domain("local")
                .with_text_summary("echo hi")
                .with_capabilities(PaneCapabilities {
                    is_reserved: Some(false),
                    ..PaneCapabilities::prompt()
                });

            let consumed = store
                .consume_for_plan(&request.allow_once_code, &wrong_pane, plan_hash)
                .await
                .unwrap();
            assert!(
                consumed.is_none(),
                "Wrong pane scope should reject even with correct plan_hash"
            );

            cleanup_storage(storage, &db_path).await;
        });
    }

    /// ft-trdku: a token issued via plain `issue` (no plan
    /// binding) MUST NOT be accepted by `consume_for_plan`. The
    /// pre-fix behavior — `Option::is_some_and` returning `false`
    /// on `None` and silently passing the binding check — let an
    /// operator's plain approval authorize an arbitrary plan that
    /// happened to share the same fingerprint. The corrected
    /// check rejects `plan_hash: None` outright.
    #[test]
    fn non_plan_bound_token_rejected_by_consume_for_plan() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("noplan").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();

            // Issue without plan binding (plan_hash: None).
            let request = store.issue(&input, None).await.unwrap();

            // consume_for_plan must reject — the binding contract
            // requires a stored plan_hash to compare against.
            let consumed = store
                .consume_for_plan(&request.allow_once_code, &input, "sha256:anyplan")
                .await
                .unwrap();
            assert!(
                consumed.is_none(),
                "ft-trdku: non-plan-bound token must NOT authorize a plan execution"
            );

            cleanup_storage(storage, &db_path).await;
        });
    }

    /// ft-trdku: bypass repro — operator approves a plain action
    /// (token with `plan_hash: None`); attacker presents the
    /// allow-once code to `consume_for_plan` with a *different*
    /// (attacker-chosen) plan_hash. Pre-fix this returned
    /// `Some(token)` with an audited grant. Post-fix it returns
    /// `None` and the storage consume still drops the token so
    /// the bypass attempt cannot be retried with another hash.
    #[test]
    fn plan_hash_binding_bypass_repro_is_rejected() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("trdku_repro").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();

            // Step 1: operator approves a plain action.
            let request = store.issue(&input, None).await.unwrap();

            // Step 2: attacker presents EVIL plan_hash.
            let evil_plan_hash = "sha256:attackerchosenplan";
            let bypass_attempt = store
                .consume_for_plan(&request.allow_once_code, &input, evil_plan_hash)
                .await
                .unwrap();
            assert!(
                bypass_attempt.is_none(),
                "ft-trdku: bypass must be rejected"
            );

            // Step 3: token was consumed by the storage call —
            // a retry with any other plan_hash also fails.
            let retry = store
                .consume_for_plan(&request.allow_once_code, &input, "sha256:anything")
                .await
                .unwrap();
            assert!(
                retry.is_none(),
                "ft-trdku: a rejected bypass must not leave the token re-usable"
            );

            cleanup_storage(storage, &db_path).await;
        });
    }

    // -----------------------------------------------------------------------
    // NEW: Async integration tests
    // -----------------------------------------------------------------------

    #[test]
    fn issue_with_custom_summary() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("custom_summary").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();

            let request = store
                .issue(&input, Some("Custom approval summary".to_string()))
                .await
                .unwrap();

            assert_eq!(request.summary, "Custom approval summary");
            assert_eq!(request.allow_once_code.len(), DEFAULT_CODE_LEN);

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn issue_generates_default_summary() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("default_summary").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();

            let request = store.issue(&input, None).await.unwrap();

            // Default summary should match summary_for_input
            let expected = summary_for_input(&input);
            assert_eq!(request.summary, expected);

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn issue_code_format_is_correct() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("code_format").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();

            let request = store.issue(&input, None).await.unwrap();

            // Code should be uppercase alphanumeric, length DEFAULT_CODE_LEN
            assert_eq!(request.allow_once_code.len(), DEFAULT_CODE_LEN);
            assert!(
                request
                    .allow_once_code
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            );

            // Hash should be sha256 of the code
            let expected_hash = hash_allow_once_code(&request.allow_once_code);
            assert_eq!(request.allow_once_full_hash, expected_hash);

            // Command format
            assert_eq!(
                request.command,
                format!("ft approve {}", request.allow_once_code)
            );

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn issue_expires_at_in_future() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("expires_future").await;
            let config = ApprovalConfig {
                token_expiry_secs: 3600, // 1 hour
                ..ApprovalConfig::default()
            };
            let store = ApprovalStore::new(&storage, config, "ws");
            let input = base_input();

            let before = now_ms();
            let request = store.issue(&input, None).await.unwrap();
            let after = now_ms();

            // expires_at should be approximately now + 3600*1000
            let expected_min = before + 3_600_000;
            let expected_max = after + 3_600_000;
            assert!(
                request.expires_at >= expected_min,
                "expires_at should be at least now + 1h"
            );
            assert!(
                request.expires_at <= expected_max,
                "expires_at should be at most now + 1h"
            );

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn consume_wrong_code_returns_none() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("wrong_code").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();

            let _request = store.issue(&input, None).await.unwrap();

            // Try a completely wrong code
            let consumed = store.consume("ZZZZZZZZ", &input).await.unwrap();
            assert!(
                consumed.is_none(),
                "Wrong code should not consume any token"
            );

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn consume_empty_code_returns_none() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("empty_code").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();

            let _request = store.issue(&input, None).await.unwrap();

            let consumed = store.consume("", &input).await.unwrap();
            assert!(
                consumed.is_none(),
                "Empty code should not consume any token"
            );

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn consume_without_context_has_no_correlation() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("no_ctx").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input().with_surface(PolicySurface::Mux);

            let request = store.issue(&input, None).await.unwrap();
            let consumed = store
                .consume(&request.allow_once_code, &input)
                .await
                .unwrap();
            assert!(consumed.is_some());

            // Audit should exist but without correlation_id
            let query = AuditQuery {
                action_kind: Some("approve_allow_once".to_string()),
                ..Default::default()
            };
            let audits = storage.get_audit_actions(query).await.unwrap();
            assert!(!audits.is_empty());
            // The audit from consume (no context) should have no correlation_id
            let last = audits.last().unwrap();
            assert!(last.correlation_id.is_none());
            let context = parse_decision_context(last.decision_context.as_deref());
            assert_eq!(context.action, ActionKind::SendText);
            assert_eq!(context.actor, ActorKind::Robot);
            assert_eq!(context.surface, PolicySurface::Mux);
            assert_eq!(context.text_summary.as_deref(), Some("echo hi"));
            assert_eq!(
                context.capabilities,
                PaneCapabilities {
                    is_reserved: Some(false),
                    ..PaneCapabilities::prompt()
                }
            );
            assert_eq!(
                context.determining_rule.as_deref(),
                Some("approval.allow_once.consume")
            );
            assert_eq!(evidence(&context, "stage"), Some("approval"));
            assert_eq!(evidence(&context, "workspace_id"), Some("ws"));
            assert_eq!(evidence(&context, "approval_surface"), Some("mux"));

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn consume_with_none_context_same_as_without() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("none_ctx").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();

            let request = store.issue(&input, None).await.unwrap();
            let consumed = store
                .consume_with_context(&request.allow_once_code, &input, None)
                .await
                .unwrap();
            assert!(consumed.is_some());

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn consume_with_context_preserves_non_human_actor_kind_in_audit() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("actor_kind_parity").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");

            let cases = [
                (
                    ActorKind::Robot,
                    "echo robot",
                    "sha256:actor-robot".to_string(),
                    "sha256:actor-robot".to_string(),
                ),
                (
                    ActorKind::Mcp,
                    "echo mcp",
                    "sha256:actor-mcp".to_string(),
                    "sha256:actor-mcp".to_string(),
                ),
                (
                    ActorKind::Workflow,
                    "echo workflow",
                    "sha256:actor-workflow".to_string(),
                    "sha256:actor-workflow".to_string(),
                ),
            ];

            for (actor, text_summary, audit_correlation_id, query_correlation_id) in cases {
                let input = PolicyInput::new(ActionKind::SendText, actor)
                    .with_pane(1)
                    .with_domain("local")
                    .with_text_summary(text_summary)
                    .with_capabilities(PaneCapabilities {
                        is_reserved: Some(false),
                        ..PaneCapabilities::prompt()
                    });
                let request = store.issue(&input, None).await.unwrap();
                let audit_context = ApprovalAuditContext {
                    correlation_id: Some(audit_correlation_id),
                    decision_context: None,
                };

                let consumed = store
                    .consume_with_context(&request.allow_once_code, &input, Some(audit_context))
                    .await
                    .unwrap();
                assert!(consumed.is_some());

                let audits = storage
                    .get_audit_actions(AuditQuery {
                        correlation_id: Some(query_correlation_id),
                        ..Default::default()
                    })
                    .await
                    .unwrap();
                assert_eq!(audits.len(), 1);
                let audit = audits
                    .first()
                    .expect("actor audit query must return one record");
                assert_eq!(audit.actor_kind, actor.as_str());
                let context = parse_decision_context(audit.decision_context.as_deref());
                assert_eq!(context.actor, actor);
                assert_eq!(context.surface, PolicySurface::default_for_actor(actor));
                assert_eq!(evidence(&context, "approval_actor"), Some(actor.as_str()));
            }

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn max_active_tokens_zero_blocks_all() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("zero_limit").await;
            let config = ApprovalConfig {
                max_active_tokens: 0,
                ..ApprovalConfig::default()
            };
            let store = ApprovalStore::new(&storage, config, "ws");
            let input = base_input();

            let result = store.issue(&input, None).await;
            assert!(
                matches!(result, Err(Error::Policy(_))),
                "max_active_tokens=0 should block all issuance"
            );

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn max_active_tokens_for_plan_also_enforced() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("plan_limit").await;
            let config = ApprovalConfig {
                max_active_tokens: 1,
                ..ApprovalConfig::default()
            };
            let store = ApprovalStore::new(&storage, config, "ws");
            let input = base_input();

            // First plan-bound issue succeeds
            store
                .issue_for_plan(&input, "sha256:plan1", Some(1), None)
                .await
                .unwrap();

            // Second should fail due to limit
            let result = store
                .issue_for_plan(&input, "sha256:plan2", Some(2), None)
                .await;
            assert!(
                matches!(result, Err(Error::Policy(_))),
                "Plan-bound issue should also respect max_active_tokens"
            );

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn issue_for_plan_without_risk_summary_uses_default() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("plan_no_risk").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();

            let request = store
                .issue_for_plan(&input, "sha256:plan", None, None)
                .await
                .unwrap();

            // Summary should be the default from summary_for_input
            let expected = summary_for_input(&input);
            assert_eq!(request.summary, expected);

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn issue_for_plan_with_risk_summary() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("plan_risk").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();

            let request = store
                .issue_for_plan(
                    &input,
                    "sha256:plan",
                    Some(5),
                    Some("HIGH RISK: deletes data".to_string()),
                )
                .await
                .unwrap();

            assert_eq!(request.summary, "HIGH RISK: deletes data");

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn attach_to_decision_require_approval() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("attach_require").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();

            let decision = PolicyDecision::require_approval("needs human review");
            let result = store
                .attach_to_decision(decision, &input, None)
                .await
                .unwrap();

            assert!(result.requires_approval());
            let PolicyDecision::RequireApproval { approval, .. } = &result else {
                assert!(
                    false,
                    "attach_to_decision must preserve RequireApproval decisions"
                );
                return;
            };
            assert!(approval.is_some(), "Approval payload should be attached");
            let ap = approval.as_ref().unwrap();
            assert!(ap.allow_once_full_hash.starts_with("sha256:"));
            assert_eq!(ap.allow_once_code.len(), DEFAULT_CODE_LEN);

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn attach_to_decision_allow_is_passthrough() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("attach_allow").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();

            let decision = PolicyDecision::allow();
            let result = store
                .attach_to_decision(decision, &input, None)
                .await
                .unwrap();

            assert!(result.is_allowed());

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn attach_to_decision_deny_is_passthrough() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("attach_deny").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();

            let decision = PolicyDecision::deny("not allowed");
            let result = store
                .attach_to_decision(decision, &input, None)
                .await
                .unwrap();

            assert!(result.is_denied());

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn attach_to_decision_with_custom_summary() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("attach_summary").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();

            let decision = PolicyDecision::require_approval("risky");
            let result = store
                .attach_to_decision(
                    decision,
                    &input,
                    Some("Please review this action".to_string()),
                )
                .await
                .unwrap();

            let PolicyDecision::RequireApproval { approval, .. } = &result else {
                assert!(
                    false,
                    "attach_to_decision must preserve RequireApproval decisions"
                );
                return;
            };
            let ap = approval.as_ref().unwrap();
            assert_eq!(ap.summary, "Please review this action");

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn consume_for_plan_already_consumed_returns_none() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("double_consume_plan").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();
            let plan_hash = "sha256:planX";

            let request = store
                .issue_for_plan(&input, plan_hash, Some(1), None)
                .await
                .unwrap();

            // First consumption succeeds
            let first = store
                .consume_for_plan(&request.allow_once_code, &input, plan_hash)
                .await
                .unwrap();
            assert!(first.is_some());

            // Second consumption fails (already consumed)
            let second = store
                .consume_for_plan(&request.allow_once_code, &input, plan_hash)
                .await
                .unwrap();
            assert!(
                second.is_none(),
                "Already-consumed token should not be consumable again"
            );

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn multiple_tokens_independent() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("multi_token").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();

            let request1 = store.issue(&input, None).await.unwrap();
            let request2 = store.issue(&input, None).await.unwrap();

            // Codes should be different
            assert_ne!(request1.allow_once_code, request2.allow_once_code);

            // Consuming one should not affect the other
            let consumed1 = store
                .consume(&request1.allow_once_code, &input)
                .await
                .unwrap();
            assert!(consumed1.is_some());

            let consumed2 = store
                .consume(&request2.allow_once_code, &input)
                .await
                .unwrap();
            assert!(consumed2.is_some());

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn issue_for_plan_no_version() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("plan_no_version").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();

            let request = store
                .issue_for_plan(&input, "sha256:abc", None, None)
                .await
                .unwrap();

            let consumed = store
                .consume_for_plan(&request.allow_once_code, &input, "sha256:abc")
                .await
                .unwrap();
            assert!(consumed.is_some());

            let approval_record = consumed.unwrap();
            assert_eq!(approval_record.plan_version, None);
            assert_eq!(approval_record.risk_summary, None);

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn audit_record_fields_populated() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("audit_fields").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input();

            let request = store.issue(&input, None).await.unwrap();
            store
                .consume(&request.allow_once_code, &input)
                .await
                .unwrap();

            let query = AuditQuery {
                action_kind: Some("approve_allow_once".to_string()),
                ..Default::default()
            };
            let audits = storage.get_audit_actions(query).await.unwrap();
            assert_eq!(audits.len(), 1);

            let audit = audits
                .first()
                .expect("approval audit query returns one row");
            assert_eq!(audit.actor_kind, "robot");
            assert_eq!(audit.action_kind, "approve_allow_once");
            assert_eq!(audit.policy_decision, "allow");
            assert_eq!(audit.result, "success");
            assert!(
                audit
                    .decision_reason
                    .as_deref()
                    .unwrap()
                    .contains("allow_once")
            );
            assert!(
                audit
                    .input_summary
                    .as_deref()
                    .unwrap()
                    .contains("send_text")
            );
            assert!(
                audit
                    .verification_summary
                    .as_deref()
                    .unwrap()
                    .contains("workspace=ws")
            );
            assert!(
                audit
                    .verification_summary
                    .as_deref()
                    .unwrap()
                    .contains("fingerprint=sha256:")
            );
            assert!(
                audit
                    .verification_summary
                    .as_deref()
                    .unwrap()
                    .contains("hash=sha256:")
            );
            assert_eq!(audit.pane_id, Some(1));
            assert_eq!(audit.domain.as_deref(), Some("local"));
            let context = parse_decision_context(audit.decision_context.as_deref());
            assert_eq!(context.action, ActionKind::SendText);
            assert_eq!(context.actor, ActorKind::Robot);
            assert_eq!(context.surface, PolicySurface::Robot);
            assert_eq!(
                context.determining_rule.as_deref(),
                Some("approval.allow_once.consume")
            );
            assert_eq!(evidence(&context, "workspace_id"), Some("ws"));
            assert_eq!(
                evidence(&context, "approval_action_kind"),
                Some("send_text")
            );
            assert_eq!(evidence(&context, "approval_domain"), Some("local"));

            cleanup_storage(storage, &db_path).await;
        });
    }

    #[test]
    fn wrong_action_kind_prevents_consumption() {
        run_async_test(async {
            let (storage, db_path) = setup_test_storage("wrong_action").await;
            let store = ApprovalStore::new(&storage, ApprovalConfig::default(), "ws");
            let input = base_input(); // SendText

            let request = store.issue(&input, None).await.unwrap();

            // Try consuming with a different action kind
            let wrong_action = PolicyInput::new(ActionKind::Close, ActorKind::Robot)
                .with_pane(1)
                .with_domain("local")
                .with_text_summary("echo hi")
                .with_capabilities(PaneCapabilities {
                    is_reserved: Some(false),
                    ..PaneCapabilities::prompt()
                });

            let consumed = store
                .consume(&request.allow_once_code, &wrong_action)
                .await
                .unwrap();
            assert!(
                consumed.is_none(),
                "Wrong action kind should prevent consumption"
            );

            cleanup_storage(storage, &db_path).await;
        });
    }
}
