//! Deterministic wait predicates and mandatory redaction / visibility filtering.
//!
//! Structural invariant (`Dicklesworthstone/frankenterm#162` / UCR-17):
//! **Hidden output must neither satisfy a wait predicate nor appear in an error.**

use crate::ports::{JournalRecord, PolicyDecision, SensitivityTier};
use frankenterm_redactor::Redactor;
use regex::Regex;
use serde::{Deserialize, Serialize};

/// Wait predicate specification matching `ft robot wait-for` semantics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WaitPredicateSpec {
    /// Exact substring match over visible, redacted pane output.
    Substring { needle: String },
    /// Regular expression match over visible, redacted pane output.
    Regex { pattern: String },
}

impl WaitPredicateSpec {
    #[must_use]
    pub fn pattern_str(&self) -> &str {
        match self {
            Self::Substring { needle } => needle.as_str(),
            Self::Regex { pattern } => pattern.as_str(),
        }
    }

    #[must_use]
    pub const fn is_regex(&self) -> bool {
        matches!(self, Self::Regex { .. })
    }

    /// Compile this predicate into an executable matcher.
    pub fn compile(&self) -> Result<CompiledWaitPredicate, String> {
        match self {
            Self::Substring { needle } => {
                if needle.is_empty() {
                    return Err("wait-for substring needle must not be empty".to_owned());
                }
                Ok(CompiledWaitPredicate::Substring(needle.clone()))
            }
            Self::Regex { pattern } => {
                if pattern.is_empty() {
                    return Err("wait-for regex pattern must not be empty".to_owned());
                }
                let regex = Regex::new(pattern)
                    .map_err(|err| format!("invalid wait-for regex pattern: {err}"))?;
                Ok(CompiledWaitPredicate::Regex(regex))
            }
        }
    }
}

/// Compiled wait predicate evaluated exclusively against policy-visible, redacted text.
#[derive(Debug)]
pub enum CompiledWaitPredicate {
    Substring(String),
    Regex(Regex),
}

impl CompiledWaitPredicate {
    #[must_use]
    pub fn matches_visible_text(&self, visible_text: &str) -> bool {
        match self {
            Self::Substring(needle) => visible_text.contains(needle.as_str()),
            Self::Regex(re) => re.is_match(visible_text),
        }
    }
}

/// Parameters for a deterministic `ft robot wait-for` operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitRequest {
    pub pane_id: u64,
    pub predicate: WaitPredicateSpec,
    pub timeout_ms: u64,
    pub poll_interval_ms: u64,
}

/// Visibility + redaction outcome for a batch of journal records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilteredRecords {
    pub visible_texts: Vec<(u64, String)>,
    pub hidden_count: usize,
    pub redaction_applied: bool,
}

/// Mandatory visibility and secret redaction gate wrapping `frankenterm-redactor`.
#[derive(Debug)]
pub struct RedactionFilter {
    redactor: Redactor,
}

impl Default for RedactionFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl RedactionFilter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            redactor: Redactor::new(),
        }
    }

    /// Filter a single record under an already-authorized [`PolicyDecision`].
    ///
    /// Returns `None` if the record is explicitly hidden (`record.hidden`),
    /// exceeds `max_sensitivity`, or if policy did not allow reading.
    #[must_use]
    pub fn filter_record(
        &self,
        record: &JournalRecord,
        decision: &PolicyDecision,
    ) -> Option<(String, bool)> {
        let PolicyDecision::Allow {
            max_sensitivity,
            redact_output,
        } = decision
        else {
            return None;
        };
        if record.hidden || record.sensitivity > *max_sensitivity {
            return None;
        }
        if *redact_output {
            let scrubbed = self.redactor.redact(&record.text);
            let changed = scrubbed != record.text || scrubbed.contains("[REDACTED]");
            Some((scrubbed, changed))
        } else {
            Some((record.text.clone(), false))
        }
    }

    /// Filter an ordered slice of records, counting excluded hidden records so
    /// wait/search diagnostics never reveal hidden content.
    #[must_use]
    pub fn filter_records(
        &self,
        records: &[JournalRecord],
        decision: &PolicyDecision,
    ) -> FilteredRecords {
        let mut visible_texts = Vec::new();
        let mut hidden_count = 0usize;
        let mut redaction_applied = false;
        for rec in records {
            if let Some((text, changed)) = self.filter_record(rec, decision) {
                if changed {
                    redaction_applied = true;
                }
                visible_texts.push((rec.ordinal, text));
            } else {
                hidden_count = hidden_count.saturating_add(1);
            }
        }
        FilteredRecords {
            visible_texts,
            hidden_count,
            redaction_applied,
        }
    }

    /// Scrub any error message, query echo, or hint so raw secrets or sensitive
    /// pattern tokens can never leak into error envelopes.
    #[must_use]
    pub fn scrub_text(&self, text: &str) -> String {
        self.redactor.redact(text)
    }

    /// True if `text` contains any unredacted secret matched by `frankenterm-redactor`.
    #[must_use]
    pub fn contains_secret(&self, text: &str) -> bool {
        !self.redactor.detect(text).is_empty()
    }
}

/// Pinned redaction test vector exported for downstream FrankenOS contract suites.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactionFixtureVector {
    pub fixture_id: String,
    pub sensitivity: SensitivityTier,
    pub hidden: bool,
    pub raw_input: String,
    pub forbidden_substrings: Vec<String>,
    pub expected_wait_match_on_secret: bool,
    pub expected_safe_marker: Option<String>,
}

/// Export canonical redaction & hidden-output vectors for downstream embedders.
#[must_use]
pub fn pinned_redaction_vectors() -> Vec<RedactionFixtureVector> {
    let anthropic_probe = [
        "sk-",
        "ant-",
        "api03-",
        "ucr17fixture0123456789abcdef0123456789ab",
    ]
    .concat();
    let github_probe = ["ghp_", "ucr17fixture0123456789abcdefghijkl01"].concat();
    let hidden_sentinel = "HIDDEN_PRIVILEGED_READY_MARKER_999";

    vec![
        RedactionFixtureVector {
            fixture_id: "redact-anthropic-key-v1".to_owned(),
            sensitivity: SensitivityTier::T1Standard,
            hidden: false,
            raw_input: format!("deploy key={anthropic_probe} safe_marker_alpha"),
            forbidden_substrings: vec![anthropic_probe],
            expected_wait_match_on_secret: false,
            expected_safe_marker: Some("safe_marker_alpha".to_owned()),
        },
        RedactionFixtureVector {
            fixture_id: "redact-github-pat-v1".to_owned(),
            sensitivity: SensitivityTier::T1Standard,
            hidden: false,
            raw_input: format!("git auth={github_probe} safe_marker_beta"),
            forbidden_substrings: vec![github_probe],
            expected_wait_match_on_secret: false,
            expected_safe_marker: Some("safe_marker_beta".to_owned()),
        },
        RedactionFixtureVector {
            fixture_id: "hidden-stream-non-satisfaction-v1".to_owned(),
            sensitivity: SensitivityTier::T1Standard,
            hidden: true,
            raw_input: format!("private stream {hidden_sentinel}"),
            forbidden_substrings: vec![hidden_sentinel.to_owned()],
            expected_wait_match_on_secret: false,
            expected_safe_marker: None,
        },
        RedactionFixtureVector {
            fixture_id: "restricted-tier-non-satisfaction-v1".to_owned(),
            sensitivity: SensitivityTier::T3Restricted,
            hidden: false,
            raw_input: "restricted vault T3_SECRET_PHRASE_777".to_owned(),
            forbidden_substrings: vec!["T3_SECRET_PHRASE_777".to_owned()],
            expected_wait_match_on_secret: false,
            expected_safe_marker: None,
        },
    ]
}
