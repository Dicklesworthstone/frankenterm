//! Portable fixture verification, canonical state diffing, and deterministic
//! `ddmin` byte-stream discrepancy minimization.
//!
//! Runs completely independently of `frankenterm-term`, host windowing, native
//! text shapers, Lua, SSH, and SQLite.

use crate::schema::{
    CaseDisposition, ProfileDependencyAudit, VT_DIFFERENTIAL_FIXTURE_SCHEMA_VERSION,
    VT_PROFILE_AUDIT_SCHEMA_VERSION, VtCanonicalState, VtDifferentialCase, VtFixtureBundle,
    VtInputEvent, sha256_hex,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt::Write as _;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VtFixtureError {
    #[error("failed to parse VT fixture JSON: {0}")]
    InvalidJson(String),
    #[error("unsupported VT fixture schema version '{actual}', expected '{expected}'")]
    UnsupportedSchema { expected: String, actual: String },
    #[error("fixture bundle '{bundle_id}' contains no cases")]
    EmptyBundle { bundle_id: String },
    #[error("invalid hex payload in case '{case_id}': {detail}")]
    InvalidHex { case_id: String, detail: String },
}

/// Verification report for one case inside a fixture bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseVerificationOutcome {
    pub case_id: String,
    pub disposition: CaseDisposition,
    pub passed: bool,
    pub chunk_plan_count: usize,
    pub has_checkpoint_boundary: bool,
    pub expected_state_digest_hex: String,
    pub recomputed_state_digest_hex: String,
    pub has_minimized_discrepancy: bool,
    pub first_divergence: Option<String>,
}

/// Aggregate verification report for a `VtFixtureBundle`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleVerificationReport {
    pub bundle_id: String,
    pub schema_version: String,
    pub bundle_sha256_hex: String,
    pub total_cases: usize,
    pub passed: usize,
    pub failed: usize,
    pub documented_divergences: usize,
    pub unsupported: usize,
    pub unrun: usize,
    pub pinned_public_total: usize,
    pub pinned_public_pass: usize,
    pub pinned_public_xfail: usize,
    pub profile_audits_checked: usize,
    pub first_divergence: Option<String>,
    pub cases: Vec<CaseVerificationOutcome>,
}

/// Deterministic `ddmin` (Zeller 1999) minimizer over a byte sequence.
///
/// Given an initial failing `input` and a deterministic predicate `still_fails`
/// returning `true` when the discrepancy still reproduces, returns a 1-minimal
/// subset of bytes for which `still_fails` remains `true`.
pub fn minimize_discrepancy_bytes<F>(input: &[u8], mut still_fails: F) -> Vec<u8>
where
    F: FnMut(&[u8]) -> bool,
{
    if input.len() <= 1 || !still_fails(input) {
        return input.to_vec();
    }
    let mut current = input.to_vec();
    let mut n = 2_usize;

    while current.len() >= 2 {
        let partitions = n;
        let chunk_len = current.len().div_ceil(partitions);
        let mut reduced = false;

        // First try each individual chunk.
        for chunk_idx in 0..partitions {
            let start = chunk_idx.saturating_mul(chunk_len);
            if start >= current.len() {
                break;
            }
            let end = (start + chunk_len).min(current.len());
            let candidate = &current[start..end];
            if !candidate.is_empty() && candidate.len() < current.len() && still_fails(candidate) {
                current = candidate.to_vec();
                n = 2;
                reduced = true;
                break;
            }
        }
        if reduced {
            continue;
        }

        // Next try each complement (current minus one chunk).
        for chunk_idx in 0..partitions {
            let start = chunk_idx.saturating_mul(chunk_len);
            if start >= current.len() {
                break;
            }
            let end = (start + chunk_len).min(current.len());
            let mut complement = Vec::with_capacity(current.len() - (end - start));
            complement.extend_from_slice(&current[..start]);
            complement.extend_from_slice(&current[end..]);
            if !complement.is_empty() && still_fails(&complement) {
                current = complement;
                n = partitions.saturating_sub(1).max(2);
                reduced = true;
                break;
            }
        }
        if reduced {
            continue;
        }

        if n >= current.len() {
            break;
        }
        n = (n.saturating_mul(2)).min(current.len());
    }

    current
}

/// Compare two canonical terminal states and produce a concise, deterministic
/// human-readable diff when they diverge, or `None` when identical.
#[must_use]
pub fn diff_canonical_states(
    expected: &VtCanonicalState,
    observed: &VtCanonicalState,
) -> Option<String> {
    if expected == observed {
        return None;
    }
    let mut out = String::new();
    if expected.geometry != observed.geometry {
        let _ = writeln!(
            out,
            "geometry mismatch: expected {:?}, observed {:?}",
            expected.geometry, observed.geometry
        );
    }
    if expected.cursor != observed.cursor {
        let _ = writeln!(
            out,
            "cursor mismatch: expected {:?}, observed {:?}",
            expected.cursor, observed.cursor
        );
    }
    if expected.responses != observed.responses {
        let _ = writeln!(
            out,
            "responses mismatch: expected hex='{}' ({}B), observed hex='{}' ({}B)",
            expected.responses.bytes_hex,
            expected.responses.byte_len,
            observed.responses.bytes_hex,
            observed.responses.byte_len
        );
    }
    if expected.selections != observed.selections {
        let _ = writeln!(
            out,
            "selection mismatch: expected {:?}, observed {:?}",
            expected.selections, observed.selections
        );
    }
    if expected.scrollback.retained_total_rows != observed.scrollback.retained_total_rows
        || expected.scrollback.all_scrollback_digest_hex
            != observed.scrollback.all_scrollback_digest_hex
    {
        let _ = writeln!(
            out,
            "scrollback mismatch: expected total={} digest={}, observed total={} digest={}",
            expected.scrollback.retained_total_rows,
            expected.scrollback.all_scrollback_digest_hex,
            observed.scrollback.retained_total_rows,
            observed.scrollback.all_scrollback_digest_hex
        );
    }
    if expected.modes != observed.modes {
        let _ = writeln!(
            out,
            "modes mismatch: expected alt_screen={} title={:?}, observed alt_screen={} title={:?}",
            expected.modes.alt_screen_active,
            expected.modes.title,
            observed.modes.alt_screen_active,
            observed.modes.title
        );
    }
    if expected.visible_rows != observed.visible_rows {
        let max_rows = expected.visible_rows.len().max(observed.visible_rows.len());
        for idx in 0..max_rows {
            if expected.visible_rows.get(idx) != observed.visible_rows.get(idx) {
                let _ = writeln!(
                    out,
                    "visible row {idx} mismatch: expected {:?}, observed {:?}",
                    expected.visible_rows.get(idx).map(|r| r.text.as_str()),
                    observed.visible_rows.get(idx).map(|r| r.text.as_str())
                );
                break;
            }
        }
    }
    if expected.state_digest_hex != observed.state_digest_hex {
        let _ = writeln!(
            out,
            "state_digest_hex mismatch: expected {}, observed {}",
            expected.state_digest_hex, observed.state_digest_hex
        );
    }
    if out.is_empty() {
        let _ = writeln!(out, "canonical state diverged");
    }
    Some(out.trim_end().to_owned())
}

/// Decode and structurally + cryptographically verify a versioned portable VT
/// differential fixture bundle without linking any terminal emulator or host
/// renderer dependencies.
pub fn verify_bundle_json(raw_json: &[u8]) -> Result<BundleVerificationReport, VtFixtureError> {
    let bundle: VtFixtureBundle = serde_json::from_slice(raw_json)
        .map_err(|err| VtFixtureError::InvalidJson(err.to_string()))?;
    verify_bundle(&bundle, raw_json)
}

/// Structurally and cryptographically verify an in-memory `VtFixtureBundle`.
pub fn verify_bundle(
    bundle: &VtFixtureBundle,
    raw_bytes: &[u8],
) -> Result<BundleVerificationReport, VtFixtureError> {
    if bundle.schema_version != VT_DIFFERENTIAL_FIXTURE_SCHEMA_VERSION {
        return Err(VtFixtureError::UnsupportedSchema {
            expected: VT_DIFFERENTIAL_FIXTURE_SCHEMA_VERSION.to_owned(),
            actual: bundle.schema_version.clone(),
        });
    }
    if bundle.cases.is_empty() {
        return Err(VtFixtureError::EmptyBundle {
            bundle_id: bundle.bundle_id.clone(),
        });
    }

    let mut first_divergence: Option<String> = None;
    let mut record_div = |msg: String| {
        if first_divergence.is_none() {
            first_divergence = Some(msg);
        }
    };

    // Verify public denominator arithmetic consistency.
    let d = &bundle.denominator;
    if d.vttest_pass + d.vttest_xfail != d.vttest_total_screens {
        record_div(format!(
            "vttest denominator mismatch: {} + {} != {}",
            d.vttest_pass, d.vttest_xfail, d.vttest_total_screens
        ));
    }
    if d.esctest_pass + d.esctest_xfail != d.esctest_total_cases {
        record_div(format!(
            "esctest denominator mismatch: {} + {} != {}",
            d.esctest_pass, d.esctest_xfail, d.esctest_total_cases
        ));
    }
    if d.vttest_total_screens + d.esctest_total_cases != d.pinned_public_total {
        record_div(format!(
            "pinned public denominator mismatch: {} + {} != {}",
            d.vttest_total_screens, d.esctest_total_cases, d.pinned_public_total
        ));
    }
    if d.vttest_pass + d.esctest_pass != d.pinned_public_pass {
        record_div(format!(
            "pinned public pass mismatch: {} + {} != {}",
            d.vttest_pass, d.esctest_pass, d.pinned_public_pass
        ));
    }
    if d.vttest_xfail + d.esctest_xfail != d.pinned_public_xfail {
        record_div(format!(
            "pinned public xfail mismatch: {} + {} != {}",
            d.vttest_xfail, d.esctest_xfail, d.pinned_public_xfail
        ));
    }

    // Verify profile audit manifests.
    for audit in &bundle.profile_audits {
        if let Some(err) = validate_profile_audit(audit) {
            record_div(err);
        }
    }

    let mut seen_ids = BTreeSet::new();
    let mut case_outcomes = Vec::with_capacity(bundle.cases.len());
    let mut passed = 0_usize;
    let mut failed = 0_usize;
    let mut documented_divergences = 0_usize;
    let mut unsupported = 0_usize;

    for case in &bundle.cases {
        if !seen_ids.insert(case.case_id.clone()) {
            record_div(format!("duplicate case_id '{}'", case.case_id));
        }
        let outcome = verify_case(case)?;
        if let Some(div) = &outcome.first_divergence {
            record_div(format!("case '{}': {div}", case.case_id));
        }
        if outcome.passed {
            passed += 1;
        } else {
            failed += 1;
        }
        match case.disposition {
            CaseDisposition::DefinedMatch => {}
            CaseDisposition::DocumentedDivergence => documented_divergences += 1,
            CaseDisposition::Unsupported => unsupported += 1,
        }
        case_outcomes.push(outcome);
    }

    Ok(BundleVerificationReport {
        bundle_id: bundle.bundle_id.clone(),
        schema_version: bundle.schema_version.clone(),
        bundle_sha256_hex: sha256_hex(raw_bytes),
        total_cases: bundle.cases.len(),
        passed,
        failed,
        documented_divergences,
        unsupported,
        unrun: 0,
        pinned_public_total: d.pinned_public_total,
        pinned_public_pass: d.pinned_public_pass,
        pinned_public_xfail: d.pinned_public_xfail,
        profile_audits_checked: bundle.profile_audits.len(),
        first_divergence,
        cases: case_outcomes,
    })
}

fn validate_profile_audit(audit: &ProfileDependencyAudit) -> Option<String> {
    if audit.schema_version != VT_PROFILE_AUDIT_SCHEMA_VERSION {
        return Some(format!(
            "profile '{}': schema mismatch '{}' != '{}'",
            audit.profile_name, audit.schema_version, VT_PROFILE_AUDIT_SCHEMA_VERSION
        ));
    }
    if audit.profile_name == "portable-consumer" {
        if !audit.forbids_unsafe_code {
            return Some(
                "portable-consumer profile must enforce #![forbid(unsafe_code)]".to_owned(),
            );
        }
        if !audit.native_or_host_dependency_paths.is_empty() {
            return Some(format!(
                "portable-consumer profile must have 0 native/host dependency paths, found {:?}",
                audit.native_or_host_dependency_paths
            ));
        }
        let unsafe_total: usize = audit
            .workspace_unsafe_token_counts
            .iter()
            .map(|(_, count)| *count)
            .sum();
        if unsafe_total != 0 {
            return Some(format!(
                "portable-consumer profile must have 0 workspace unsafe tokens, found {unsafe_total}"
            ));
        }
    }
    None
}

fn verify_case(case: &VtDifferentialCase) -> Result<CaseVerificationOutcome, VtFixtureError> {
    let mut case_div: Option<String> = None;
    let mut record = |msg: String| {
        if case_div.is_none() {
            case_div = Some(msg);
        }
    };

    if case.initial_geometry.rows == 0 || case.initial_geometry.cols == 0 {
        record("initial_geometry must have non-zero rows and cols".to_owned());
    }
    if case.chunk_plans.is_empty() {
        record("case must declare at least one chunk plan".to_owned());
    }

    let mut has_checkpoint_boundary = false;
    for event in &case.events {
        match event {
            VtInputEvent::Bytes {
                hex: payload_hex, ..
            } => {
                hex::decode(payload_hex).map_err(|err| VtFixtureError::InvalidHex {
                    case_id: case.case_id.clone(),
                    detail: err.to_string(),
                })?;
            }
            VtInputEvent::Resize { rows, cols } => {
                if *rows == 0 || *cols == 0 {
                    record("resize event must have non-zero rows and cols".to_owned());
                }
            }
            VtInputEvent::CaptureSelectionAnchor { anchor_id, .. } => {
                if anchor_id.is_empty() {
                    record("capture_selection_anchor must have non-empty anchor_id".to_owned());
                }
            }
            VtInputEvent::CheckpointBoundary { .. } => {
                has_checkpoint_boundary = true;
            }
        }
    }

    if case.checkpoint_recovery_required && !has_checkpoint_boundary {
        record(
            "checkpoint_recovery_required is true, but events contain no CheckpointBoundary"
                .to_owned(),
        );
    }

    // Verify response digest integrity.
    let resp_bytes = hex::decode(&case.expected.responses.bytes_hex).map_err(|err| {
        VtFixtureError::InvalidHex {
            case_id: case.case_id.clone(),
            detail: format!("response bytes: {err}"),
        }
    })?;
    if resp_bytes.len() != case.expected.responses.byte_len {
        record(format!(
            "response byte_len mismatch: header {} != decoded {}",
            case.expected.responses.byte_len,
            resp_bytes.len()
        ));
    }
    let recomputed_resp_sha = sha256_hex(&resp_bytes);
    if recomputed_resp_sha != case.expected.responses.sha256_hex {
        record(format!(
            "response sha256_hex mismatch: expected {}, recomputed {}",
            case.expected.responses.sha256_hex, recomputed_resp_sha
        ));
    }

    // Verify canonical state digest integrity.
    let recomputed_state_digest = case
        .expected
        .compute_digest_hex()
        .map_err(|err| VtFixtureError::InvalidJson(err.to_string()))?;
    if recomputed_state_digest != case.expected.state_digest_hex {
        record(format!(
            "state_digest_hex mismatch: fixture declares {}, recomputed {}",
            case.expected.state_digest_hex, recomputed_state_digest
        ));
    }

    // Verify documented divergence carries a valid minimized reproducer.
    if case.disposition == CaseDisposition::DocumentedDivergence {
        match &case.minimized_discrepancy {
            None => {
                record("documented_divergence case must retain a minimized_discrepancy".to_owned());
            }
            Some(disc) => {
                let min_bytes = hex::decode(&disc.minimized_input_hex).map_err(|err| {
                    VtFixtureError::InvalidHex {
                        case_id: case.case_id.clone(),
                        detail: format!("minimized_input_hex: {err}"),
                    }
                })?;
                if min_bytes.len() != disc.minimized_input_bytes {
                    record(format!(
                        "minimized_input_bytes {} != decoded len {}",
                        disc.minimized_input_bytes,
                        min_bytes.len()
                    ));
                }
                if disc.minimized_input_bytes > disc.original_input_bytes {
                    record(format!(
                        "minimized_input_bytes {} exceeds original_input_bytes {}",
                        disc.minimized_input_bytes, disc.original_input_bytes
                    ));
                }
                if disc.reason.trim().is_empty() {
                    record("minimized_discrepancy must carry a non-empty reason".to_owned());
                }
            }
        }
    }

    Ok(CaseVerificationOutcome {
        case_id: case.case_id.clone(),
        disposition: case.disposition,
        passed: case_div.is_none(),
        chunk_plan_count: case.chunk_plans.len(),
        has_checkpoint_boundary,
        expected_state_digest_hex: case.expected.state_digest_hex.clone(),
        recomputed_state_digest_hex: recomputed_state_digest,
        has_minimized_discrepancy: case.minimized_discrepancy.is_some(),
        first_divergence: case_div,
    })
}
