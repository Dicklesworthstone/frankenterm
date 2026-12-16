//! Counterfactual override package format, loader, applicator, and isolated
//! decision replay engine (ft-og6q6.4.1 / ft-l4nnf).
//!
//! Provides:
//! - [`OverridePackage`] — Declarative what-if experiment manifest (.ftoverride format).
//! - [`OverridePackageLoader`] — Validates and loads override packages from TOML.
//! - [`OverrideApplicator`] — Matches rule IDs to overrides at decision time.
//! - [`OverrideManifest`] — Hash-pair list for diff detection.
//! - [`CounterfactualDecisionReplay`] — Isolated replay of a pinned baseline
//!   [`DecisionEvent`] stream applying `.ftoverride` packages through
//!   [`OverrideApplicator`], [`SimulationGuard`], [`SideEffectBarrier`], and
//!   [`ResourceTracker`] to produce a per-decision diff and [`DecisionDiff`].
//!
//! # Integration status (ft-l4nnf)
//!
//! Wired into the decision-replay path via [`CounterfactualDecisionReplay`],
//! [`crate::replay_cli::DiffRunner::run_counterfactual`], and
//! `ft replay diff --baseline <trace> --override <pkg.ftoverride>`. Rehearsals
//! verify source identity and original rule hashes, retain the unmodified
//! baseline, enforce zero external side effects via [`SimulationGuard`] and a
//! non-live [`SideEffectBarrier`], and surface per-decision statuses including
//! matched overrides, downstream changes, unchanged decisions, budget-skipped
//! entries, and indeterminate/truncated records.

use crate::replay_decision_diff::{DecisionDiff, DiffConfig, RootCause};
use crate::replay_guardrails::{CheckResult, LimitViolation, ResourceLimits, ResourceTracker};
use crate::replay_side_effect_barrier::{
    EffectRequest, EffectType, SideEffectBarrier, SideEffectEntry,
};
use frankenterm_core::policy::ActionKind;
use frankenterm_core::recording::{RecorderControlMarkerType, RecorderEvent, RecorderEventPayload};
use frankenterm_core_replay_types::replay_decision_graph::{
    DecisionEvent, DecisionGraph, DecisionType,
};
use frankenterm_core_replay_types::simulation_guard::SimulationGuard;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::sync::{Mutex, MutexGuard};

// ============================================================================
// Override action
// ============================================================================

/// What to do with the matched rule/workflow/policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverrideAction {
    /// Replace the original definition with this override.
    Replace,
    /// Disable the rule entirely (no decision produced).
    Disable,
    /// Add a new rule that didn't exist in baseline.
    Add,
}

impl std::fmt::Display for OverrideAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Replace => write!(f, "replace"),
            Self::Disable => write!(f, "disable"),
            Self::Add => write!(f, "add"),
        }
    }
}

// ============================================================================
// Override entries
// ============================================================================

/// A single pattern-rule override.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatternOverride {
    /// Rule ID or wildcard pattern (e.g. "rate_limit_*").
    pub rule_id: String,
    /// What to do with matching rules.
    pub action: OverrideAction,
    /// New definition (inline TOML string or file path).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_definition: Option<String>,
    /// Computed hash of the new definition (FNV-1a hex).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub definition_hash: Option<String>,
    /// Optional pinned hash of the baseline rule definition verified before applying.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_original_hash: Option<String>,
}

/// A single workflow override.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowOverride {
    /// Workflow ID or wildcard pattern.
    pub workflow_id: String,
    /// What to do with matching workflows.
    pub action: OverrideAction,
    /// New workflow steps (inline TOML or file path).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_steps: Option<String>,
    /// Computed hash.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub definition_hash: Option<String>,
    /// Optional pinned hash of the baseline workflow definition verified before applying.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_original_hash: Option<String>,
}

/// A single policy override.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyOverride {
    /// Policy ID or wildcard pattern.
    pub policy_id: String,
    /// What to do with matching policies.
    pub action: OverrideAction,
    /// New policy rules (inline TOML or file path).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_rules: Option<String>,
    /// Computed hash.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub definition_hash: Option<String>,
    /// Optional pinned hash of the baseline policy definition verified before applying.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_original_hash: Option<String>,
}

// ============================================================================
// OverridePackage — the .ftoverride format
// ============================================================================

/// Metadata section of the override package.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverrideMeta {
    /// Human-readable name of this experiment.
    pub name: String,
    /// Description of what this override tests.
    #[serde(default)]
    pub description: String,
    /// Path to the baseline .ftreplay artifact.
    #[serde(default)]
    pub base_artifact: String,
    /// Optional pinned canonical SHA-256 digest of the baseline decision stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_stream_hash: Option<String>,
    /// ISO-8601 timestamp of creation.
    #[serde(default)]
    pub created_at: String,
    /// Author identifier.
    #[serde(default)]
    pub author: String,
}

/// A complete override package (deserializable from TOML).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverridePackage {
    /// Package metadata.
    pub meta: OverrideMeta,
    /// Pattern-rule overrides.
    #[serde(default)]
    pub pattern_overrides: Vec<PatternOverride>,
    /// Workflow overrides.
    #[serde(default)]
    pub workflow_overrides: Vec<WorkflowOverride>,
    /// Policy overrides.
    #[serde(default)]
    pub policy_overrides: Vec<PolicyOverride>,
}

impl OverridePackage {
    /// Total number of overrides.
    #[must_use]
    pub fn override_count(&self) -> usize {
        self.pattern_overrides.len() + self.workflow_overrides.len() + self.policy_overrides.len()
    }

    /// Whether this is an empty override package (baseline replay).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.override_count() == 0
    }

    /// Collect all rule/workflow/policy IDs referenced by overrides.
    #[must_use]
    pub fn all_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        for o in &self.pattern_overrides {
            ids.push(o.rule_id.clone());
        }
        for o in &self.workflow_overrides {
            ids.push(o.workflow_id.clone());
        }
        for o in &self.policy_overrides {
            ids.push(o.policy_id.clone());
        }
        ids
    }
}

// ============================================================================
// Definition hashing — FNV-1a
// ============================================================================

/// Compute FNV-1a hash of a definition string, returned as hex.
#[must_use]
pub fn definition_hash(definition: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for byte in definition.as_bytes() {
        h ^= *byte as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

// ============================================================================
// Wildcard matching
// ============================================================================

/// Simple wildcard matching: supports `*` at start, end, or both.
///
/// Examples:
/// - `"rate_limit_*"` matches `"rate_limit_foo"`, `"rate_limit_bar"`
/// - `"*_timeout"` matches `"api_timeout"`, `"db_timeout"`
/// - `"*error*"` matches `"my_error_handler"`, `"error"`
/// - `"exact_match"` matches only `"exact_match"`
#[must_use]
pub fn wildcard_matches(pattern: &str, target: &str) -> bool {
    if pattern == target {
        return true;
    }
    if pattern == "*" {
        return true;
    }

    let star_count = pattern.chars().filter(|c| *c == '*').count();
    if star_count == 0 {
        return pattern == target;
    }

    // Split on '*' and match segments in order.
    let parts: Vec<&str> = pattern.split('*').collect();
    let starts_star = pattern.starts_with('*');
    let ends_star = pattern.ends_with('*');

    // Single star cases
    if star_count == 1 {
        if starts_star {
            // "*suffix"
            return target.ends_with(parts[1]);
        }
        if ends_star {
            // "prefix*"
            return target.starts_with(parts[0]);
        }
        // "prefix*suffix"
        let prefix = parts[0];
        let suffix = parts[1];
        return target.len() >= prefix.len() + suffix.len()
            && target.starts_with(prefix)
            && target.ends_with(suffix);
    }

    // General multi-star: greedy left-to-right segment matching.
    let mut pos = 0usize;
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if i == 0 && !starts_star {
            // First segment must be a prefix.
            if !target[pos..].starts_with(part) {
                return false;
            }
            pos += part.len();
        } else if i == parts.len() - 1 && !ends_star {
            // Last segment must be a suffix.
            if !target[pos..].ends_with(part) {
                return false;
            }
            pos = target.len();
        } else {
            // Middle segment: find anywhere in remainder.
            if let Some(idx) = target[pos..].find(part) {
                pos += idx + part.len();
            } else {
                return false;
            }
        }
    }
    true
}

// ============================================================================
// Validation errors
// ============================================================================

/// Error from loading or validating an override package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OverrideError {
    /// TOML parse error.
    ParseError(String),
    /// Conflicting overrides for the same rule ID.
    ConflictingOverrides {
        rule_id: String,
        actions: Vec<String>,
    },
    /// Referenced rule ID does not exist in baseline artifact.
    UnknownRuleId(String),
    /// Missing required metadata field.
    MissingMeta(String),
    /// Definition hash mismatch.
    HashMismatch {
        rule_id: String,
        expected: String,
        actual: String,
    },
}

impl std::fmt::Display for OverrideError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ParseError(e) => write!(f, "TOML parse error: {e}"),
            Self::ConflictingOverrides { rule_id, actions } => {
                write!(f, "conflicting overrides for '{rule_id}': {actions:?}")
            }
            Self::UnknownRuleId(id) => write!(f, "unknown rule ID: {id}"),
            Self::MissingMeta(field) => write!(f, "missing metadata field: {field}"),
            Self::HashMismatch {
                rule_id,
                expected,
                actual,
            } => write!(
                f,
                "hash mismatch for '{rule_id}': expected {expected}, got {actual}"
            ),
        }
    }
}

impl std::error::Error for OverrideError {}

// ============================================================================
// OverridePackageLoader
// ============================================================================

/// Loads and validates .ftoverride packages from TOML strings.
pub struct OverridePackageLoader;

impl OverridePackageLoader {
    /// Parse and validate an override package from TOML.
    ///
    /// Checks for:
    /// - Valid TOML syntax
    /// - No conflicting overrides (same ID with different actions)
    /// - Computes definition hashes for entries with definitions
    pub fn load(toml_str: &str) -> Result<OverridePackage, OverrideError> {
        let mut pkg: OverridePackage =
            toml::from_str(toml_str).map_err(|e| OverrideError::ParseError(e.to_string()))?;

        // Validate: no conflicting overrides (same rule_id with different actions).
        Self::check_pattern_conflicts(&pkg.pattern_overrides)?;
        Self::check_workflow_conflicts(&pkg.workflow_overrides)?;
        Self::check_policy_conflicts(&pkg.policy_overrides)?;

        // Compute definition hashes where definitions are provided.
        for o in &mut pkg.pattern_overrides {
            if let Some(ref def) = o.new_definition {
                let hash = definition_hash(def);
                if let Some(ref declared) = o.definition_hash {
                    if *declared != hash {
                        return Err(OverrideError::HashMismatch {
                            rule_id: o.rule_id.clone(),
                            expected: declared.clone(),
                            actual: hash,
                        });
                    }
                }
                o.definition_hash = Some(hash);
            }
        }
        for o in &mut pkg.workflow_overrides {
            if let Some(ref def) = o.new_steps {
                let hash = definition_hash(def);
                if let Some(ref declared) = o.definition_hash {
                    if *declared != hash {
                        return Err(OverrideError::HashMismatch {
                            rule_id: o.workflow_id.clone(),
                            expected: declared.clone(),
                            actual: hash,
                        });
                    }
                }
                o.definition_hash = Some(hash);
            }
        }
        for o in &mut pkg.policy_overrides {
            if let Some(ref def) = o.new_rules {
                let hash = definition_hash(def);
                if let Some(ref declared) = o.definition_hash {
                    if *declared != hash {
                        return Err(OverrideError::HashMismatch {
                            rule_id: o.policy_id.clone(),
                            expected: declared.clone(),
                            actual: hash,
                        });
                    }
                }
                o.definition_hash = Some(hash);
            }
        }

        Ok(pkg)
    }

    /// Validate rule IDs against a known set of baseline IDs.
    ///
    /// Non-wildcard IDs that don't exist and aren't `Add` actions are rejected.
    pub fn validate_against_baseline(
        pkg: &OverridePackage,
        known_ids: &[String],
    ) -> Result<(), OverrideError> {
        for o in &pkg.pattern_overrides {
            if o.action != OverrideAction::Add && !Self::id_exists(&o.rule_id, known_ids) {
                return Err(OverrideError::UnknownRuleId(o.rule_id.clone()));
            }
        }
        for o in &pkg.workflow_overrides {
            if o.action != OverrideAction::Add && !Self::id_exists(&o.workflow_id, known_ids) {
                return Err(OverrideError::UnknownRuleId(o.workflow_id.clone()));
            }
        }
        for o in &pkg.policy_overrides {
            if o.action != OverrideAction::Add && !Self::id_exists(&o.policy_id, known_ids) {
                return Err(OverrideError::UnknownRuleId(o.policy_id.clone()));
            }
        }
        Ok(())
    }

    fn id_exists(pattern: &str, known_ids: &[String]) -> bool {
        if pattern.contains('*') {
            // Wildcard: at least one known ID must match.
            known_ids.iter().any(|id| wildcard_matches(pattern, id))
        } else {
            known_ids.iter().any(|id| id == pattern)
        }
    }

    fn check_pattern_conflicts(overrides: &[PatternOverride]) -> Result<(), OverrideError> {
        let mut seen: HashMap<String, OverrideAction> = HashMap::new();
        for o in overrides {
            if let Some(prev_action) = seen.get(&o.rule_id) {
                if *prev_action != o.action {
                    return Err(OverrideError::ConflictingOverrides {
                        rule_id: o.rule_id.clone(),
                        actions: vec![prev_action.to_string(), o.action.to_string()],
                    });
                }
            }
            seen.insert(o.rule_id.clone(), o.action);
        }
        Ok(())
    }

    fn check_workflow_conflicts(overrides: &[WorkflowOverride]) -> Result<(), OverrideError> {
        let mut seen: HashMap<String, OverrideAction> = HashMap::new();
        for o in overrides {
            if let Some(prev_action) = seen.get(&o.workflow_id) {
                if *prev_action != o.action {
                    return Err(OverrideError::ConflictingOverrides {
                        rule_id: o.workflow_id.clone(),
                        actions: vec![prev_action.to_string(), o.action.to_string()],
                    });
                }
            }
            seen.insert(o.workflow_id.clone(), o.action);
        }
        Ok(())
    }

    fn check_policy_conflicts(overrides: &[PolicyOverride]) -> Result<(), OverrideError> {
        let mut seen: HashMap<String, OverrideAction> = HashMap::new();
        for o in overrides {
            if let Some(prev_action) = seen.get(&o.policy_id) {
                if *prev_action != o.action {
                    return Err(OverrideError::ConflictingOverrides {
                        rule_id: o.policy_id.clone(),
                        actions: vec![prev_action.to_string(), o.action.to_string()],
                    });
                }
            }
            seen.insert(o.policy_id.clone(), o.action);
        }
        Ok(())
    }
}

// ============================================================================
// OverrideManifest — hash-pair list for diff detection
// ============================================================================

/// A single entry in the override manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    /// Identifier of the overridden item.
    pub item_id: String,
    /// Category: "pattern", "workflow", or "policy".
    pub category: String,
    /// Action taken.
    pub action: OverrideAction,
    /// Hash of the original definition (from baseline).
    pub original_hash: Option<String>,
    /// Hash of the override definition.
    pub override_hash: Option<String>,
}

/// Manifest listing all (original, override) hash pairs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverrideManifest {
    /// Package name.
    pub package_name: String,
    /// Entries.
    pub entries: Vec<ManifestEntry>,
}

impl OverrideManifest {
    /// Build a manifest from a package and optional baseline hash lookup.
    #[must_use]
    pub fn build(pkg: &OverridePackage, baseline_hashes: &BTreeMap<String, String>) -> Self {
        let mut entries = Vec::new();

        for o in &pkg.pattern_overrides {
            let matching_ids = Self::resolve_ids(&o.rule_id, baseline_hashes);
            for mid in matching_ids {
                entries.push(ManifestEntry {
                    item_id: mid.clone(),
                    category: "pattern".to_string(),
                    action: o.action,
                    original_hash: baseline_hashes.get(&mid).cloned(),
                    override_hash: o.definition_hash.clone(),
                });
            }
            // If no matches and it's an Add, create entry for the new ID.
            if o.action == OverrideAction::Add
                && !o.rule_id.contains('*')
                && !baseline_hashes.contains_key(&o.rule_id)
            {
                entries.push(ManifestEntry {
                    item_id: o.rule_id.clone(),
                    category: "pattern".to_string(),
                    action: o.action,
                    original_hash: None,
                    override_hash: o.definition_hash.clone(),
                });
            }
        }

        for o in &pkg.workflow_overrides {
            let matching_ids = Self::resolve_ids(&o.workflow_id, baseline_hashes);
            for mid in matching_ids {
                entries.push(ManifestEntry {
                    item_id: mid.clone(),
                    category: "workflow".to_string(),
                    action: o.action,
                    original_hash: baseline_hashes.get(&mid).cloned(),
                    override_hash: o.definition_hash.clone(),
                });
            }
            if o.action == OverrideAction::Add
                && !o.workflow_id.contains('*')
                && !baseline_hashes.contains_key(&o.workflow_id)
            {
                entries.push(ManifestEntry {
                    item_id: o.workflow_id.clone(),
                    category: "workflow".to_string(),
                    action: o.action,
                    original_hash: None,
                    override_hash: o.definition_hash.clone(),
                });
            }
        }

        for o in &pkg.policy_overrides {
            let matching_ids = Self::resolve_ids(&o.policy_id, baseline_hashes);
            for mid in matching_ids {
                entries.push(ManifestEntry {
                    item_id: mid.clone(),
                    category: "policy".to_string(),
                    action: o.action,
                    original_hash: baseline_hashes.get(&mid).cloned(),
                    override_hash: o.definition_hash.clone(),
                });
            }
            if o.action == OverrideAction::Add
                && !o.policy_id.contains('*')
                && !baseline_hashes.contains_key(&o.policy_id)
            {
                entries.push(ManifestEntry {
                    item_id: o.policy_id.clone(),
                    category: "policy".to_string(),
                    action: o.action,
                    original_hash: None,
                    override_hash: o.definition_hash.clone(),
                });
            }
        }

        Self {
            package_name: pkg.meta.name.clone(),
            entries,
        }
    }

    fn resolve_ids(pattern: &str, baseline: &BTreeMap<String, String>) -> Vec<String> {
        if pattern.contains('*') {
            baseline
                .keys()
                .filter(|k| wildcard_matches(pattern, k))
                .cloned()
                .collect()
        } else if baseline.contains_key(pattern) {
            vec![pattern.to_string()]
        } else {
            Vec::new()
        }
    }
}

// ============================================================================
// Resource-control override packages
// ============================================================================

/// Versioned schema for replay-backed resource-control what-if packages.
pub const RESOURCE_CONTROL_OVERRIDE_SCHEMA_VERSION: &str = "ft.resource_control_override.v1";

const MAX_RESOURCE_KNOB_ID_LEN: usize = 128;

fn default_resource_override_schema_version() -> String {
    RESOURCE_CONTROL_OVERRIDE_SCHEMA_VERSION.to_string()
}

fn default_resource_override_action() -> ResourceOverrideAction {
    ResourceOverrideAction::Set
}

/// Resource-control domain targeted by a what-if override.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceOverrideDomain {
    /// Global admission/defer/degrade/shed thresholds.
    Admission,
    /// Lane and pane priority weights.
    Qos,
    /// Topology or locality-placement policy.
    Topology,
    /// Hot/warm/cold/search memory tier budgets.
    MemoryTier,
    /// Safe auto-tuning controls.
    AutoTune,
}

impl ResourceOverrideDomain {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Admission => "admission",
            Self::Qos => "qos",
            Self::Topology => "topology",
            Self::MemoryTier => "memory_tier",
            Self::AutoTune => "auto_tune",
        }
    }
}

/// Primitive value shape accepted by a safe resource-control knob.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKnobValueKind {
    Bool,
    Integer,
    Float,
    Text,
}

/// Action to take for a resource-control knob in a what-if run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceOverrideAction {
    /// Set the knob to a candidate value.
    Set,
    /// Disable the knob or policy, when explicitly allowed by the registry.
    Disable,
    /// Reset the knob to its baseline/default value.
    ResetToDefault,
}

impl ResourceOverrideAction {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Set => "set",
            Self::Disable => "disable",
            Self::ResetToDefault => "reset_to_default",
        }
    }
}

/// Static safe-knob registry entry for resource-control what-if packages.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResourceKnobSpec {
    pub knob_id: &'static str,
    pub domain: ResourceOverrideDomain,
    pub value_kind: ResourceKnobValueKind,
    pub min_value: Option<f64>,
    pub max_value: Option<f64>,
    pub allow_disable: bool,
    pub description: &'static str,
}

impl ResourceKnobSpec {
    pub fn validates_value(self, raw: &str) -> Result<(), ResourceOverrideError> {
        match self.value_kind {
            ResourceKnobValueKind::Bool => match raw {
                "true" | "false" => Ok(()),
                _ => Err(ResourceOverrideError::ValueTypeMismatch {
                    knob_id: self.knob_id.to_string(),
                    expected: self.value_kind,
                    value: raw.to_string(),
                }),
            },
            ResourceKnobValueKind::Integer => {
                let value =
                    raw.parse::<i64>()
                        .map_err(|_| ResourceOverrideError::ValueTypeMismatch {
                            knob_id: self.knob_id.to_string(),
                            expected: self.value_kind,
                            value: raw.to_string(),
                        })?;
                self.validate_numeric(value as f64, raw)
            }
            ResourceKnobValueKind::Float => {
                let value =
                    raw.parse::<f64>()
                        .map_err(|_| ResourceOverrideError::ValueTypeMismatch {
                            knob_id: self.knob_id.to_string(),
                            expected: self.value_kind,
                            value: raw.to_string(),
                        })?;
                if !value.is_finite() {
                    return Err(ResourceOverrideError::ValueTypeMismatch {
                        knob_id: self.knob_id.to_string(),
                        expected: self.value_kind,
                        value: raw.to_string(),
                    });
                }
                self.validate_numeric(value, raw)
            }
            ResourceKnobValueKind::Text => {
                if raw.trim().is_empty() {
                    return Err(ResourceOverrideError::ValueTypeMismatch {
                        knob_id: self.knob_id.to_string(),
                        expected: self.value_kind,
                        value: raw.to_string(),
                    });
                }
                Ok(())
            }
        }
    }

    fn validate_numeric(self, value: f64, raw: &str) -> Result<(), ResourceOverrideError> {
        let below_min = self.min_value.is_some_and(|min| value < min);
        let above_max = self.max_value.is_some_and(|max| value > max);
        if below_min || above_max {
            return Err(ResourceOverrideError::ValueOutOfRange {
                knob_id: self.knob_id.to_string(),
                min: self.min_value,
                max: self.max_value,
                value: raw.to_string(),
            });
        }
        Ok(())
    }
}

/// Metadata for a resource-control what-if package.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceControlOverrideMeta {
    /// Schema version. Defaults to [`RESOURCE_CONTROL_OVERRIDE_SCHEMA_VERSION`].
    #[serde(default = "default_resource_override_schema_version")]
    pub schema_version: String,
    /// Human-readable experiment name.
    pub name: String,
    /// Description of what the candidate resource policy tests.
    #[serde(default)]
    pub description: String,
    /// Path or label of the baseline trace artifact.
    #[serde(default)]
    pub base_trace: String,
    /// ISO-8601 creation timestamp.
    #[serde(default)]
    pub created_at: String,
    /// Author or agent identifier.
    #[serde(default)]
    pub author: String,
}

/// One safe resource-control knob override for a what-if run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceControlOverride {
    /// Stable knob identifier from the safe-knob registry.
    pub knob_id: String,
    /// Expected domain for the knob. Must match the registry entry.
    pub domain: ResourceOverrideDomain,
    /// What to do with this knob.
    #[serde(default = "default_resource_override_action")]
    pub action: ResourceOverrideAction,
    /// Candidate value, encoded as a stable string to avoid float/TOML drift.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Operator-facing reason for this override.
    #[serde(default)]
    pub reason: String,
    /// Optional declared hash. The loader computes and verifies it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_hash: Option<String>,
}

/// Complete resource-control what-if package.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceControlOverridePackage {
    pub meta: ResourceControlOverrideMeta,
    /// Backward-compatible flat override list for compact packages.
    #[serde(default)]
    pub overrides: Vec<ResourceControlOverride>,
    /// Admission threshold and pressure-control overrides.
    #[serde(default)]
    pub admission: Vec<ResourceControlOverride>,
    /// QoS class and scheduling-weight overrides.
    #[serde(default)]
    pub qos: Vec<ResourceControlOverride>,
    /// Topology placement and rebalance overrides.
    #[serde(default)]
    pub topology: Vec<ResourceControlOverride>,
    /// Hot/warm/cold/search memory-tier budget overrides.
    #[serde(default)]
    pub memory_tier: Vec<ResourceControlOverride>,
    /// Replay-only auto-tune candidate knob overrides.
    #[serde(default)]
    pub auto_tune: Vec<ResourceControlOverride>,
}

impl ResourceControlOverridePackage {
    #[must_use]
    pub fn override_count(&self) -> usize {
        self.all_overrides().len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.override_count() == 0
    }

    #[must_use]
    pub fn knob_ids(&self) -> Vec<String> {
        let mut ids = self
            .all_overrides()
            .into_iter()
            .map(|override_| override_.knob_id.clone())
            .collect::<Vec<_>>();
        ids.sort();
        ids
    }

    #[must_use]
    pub fn all_overrides(&self) -> Vec<&ResourceControlOverride> {
        self.overrides
            .iter()
            .chain(self.admission.iter())
            .chain(self.qos.iter())
            .chain(self.topology.iter())
            .chain(self.memory_tier.iter())
            .chain(self.auto_tune.iter())
            .collect()
    }
}

/// Error from loading or validating a resource-control what-if package.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ResourceOverrideError {
    ParseError(String),
    UnsupportedSchemaVersion {
        expected: String,
        actual: String,
    },
    MissingMeta(String),
    UnknownKnob(String),
    UnsafeWildcard(String),
    DomainMismatch {
        knob_id: String,
        expected: ResourceOverrideDomain,
        actual: ResourceOverrideDomain,
    },
    ConflictingKnobOverrides(String),
    MissingValue(String),
    DisableNotAllowed(String),
    ValueTypeMismatch {
        knob_id: String,
        expected: ResourceKnobValueKind,
        value: String,
    },
    ValueOutOfRange {
        knob_id: String,
        min: Option<f64>,
        max: Option<f64>,
        value: String,
    },
    HashMismatch {
        knob_id: String,
        expected: String,
        actual: String,
    },
}

impl std::fmt::Display for ResourceOverrideError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ParseError(error) => write!(f, "TOML parse error: {error}"),
            Self::UnsupportedSchemaVersion { expected, actual } => {
                write!(
                    f,
                    "unsupported resource override schema {actual}; expected {expected}"
                )
            }
            Self::MissingMeta(field) => write!(f, "missing resource override metadata: {field}"),
            Self::UnknownKnob(knob_id) => write!(f, "unknown resource-control knob: {knob_id}"),
            Self::UnsafeWildcard(knob_id) => {
                write!(f, "resource-control knob wildcards are unsafe: {knob_id}")
            }
            Self::DomainMismatch {
                knob_id,
                expected,
                actual,
            } => write!(
                f,
                "domain mismatch for {knob_id}: expected {}, got {}",
                expected.as_str(),
                actual.as_str()
            ),
            Self::ConflictingKnobOverrides(knob_id) => {
                write!(f, "conflicting resource-control override for {knob_id}")
            }
            Self::MissingValue(knob_id) => write!(f, "missing value for resource knob {knob_id}"),
            Self::DisableNotAllowed(knob_id) => {
                write!(f, "disable is not allowed for resource knob {knob_id}")
            }
            Self::ValueTypeMismatch {
                knob_id,
                expected,
                value,
            } => write!(
                f,
                "value {value:?} does not match {expected:?} for resource knob {knob_id}"
            ),
            Self::ValueOutOfRange {
                knob_id,
                min,
                max,
                value,
            } => write!(
                f,
                "value {value:?} is outside range {min:?}..={max:?} for resource knob {knob_id}"
            ),
            Self::HashMismatch {
                knob_id,
                expected,
                actual,
            } => write!(
                f,
                "hash mismatch for resource knob {knob_id}: expected {expected}, got {actual}"
            ),
        }
    }
}

impl std::error::Error for ResourceOverrideError {}

/// Loader and validator for resource-control what-if packages.
pub struct ResourceControlOverrideLoader;

impl ResourceControlOverrideLoader {
    /// Parse and validate a resource-control what-if package.
    pub fn load(toml_str: &str) -> Result<ResourceControlOverridePackage, ResourceOverrideError> {
        let mut pkg: ResourceControlOverridePackage = toml::from_str(toml_str)
            .map_err(|error| ResourceOverrideError::ParseError(error.to_string()))?;
        Self::validate_meta(&pkg.meta)?;
        Self::validate_package_overrides(&mut pkg, &Self::safe_knob_map())?;
        Ok(pkg)
    }

    /// Built-in safe-knob registry for replay-only resource-control experiments.
    #[must_use]
    pub fn builtin_safe_knobs() -> Vec<ResourceKnobSpec> {
        vec![
            ResourceKnobSpec {
                knob_id: "admission.max_queue_utilization",
                domain: ResourceOverrideDomain::Admission,
                value_kind: ResourceKnobValueKind::Float,
                min_value: Some(0.0),
                max_value: Some(1.0),
                allow_disable: false,
                description: "maximum ready-queue utilization before degradation",
            },
            ResourceKnobSpec {
                knob_id: "admission.max_pending_items",
                domain: ResourceOverrideDomain::Admission,
                value_kind: ResourceKnobValueKind::Integer,
                min_value: Some(1.0),
                max_value: Some(1_000_000.0),
                allow_disable: false,
                description: "maximum pending work items before shedding is considered",
            },
            ResourceKnobSpec {
                knob_id: "qos.interactive_weight",
                domain: ResourceOverrideDomain::Qos,
                value_kind: ResourceKnobValueKind::Float,
                min_value: Some(0.1),
                max_value: Some(10.0),
                allow_disable: false,
                description: "relative weight for interactive pane work",
            },
            ResourceKnobSpec {
                knob_id: "qos.bulk_search_weight",
                domain: ResourceOverrideDomain::Qos,
                value_kind: ResourceKnobValueKind::Float,
                min_value: Some(0.1),
                max_value: Some(10.0),
                allow_disable: false,
                description: "relative weight for bulk search/index work",
            },
            ResourceKnobSpec {
                knob_id: "topology.max_migrations_per_epoch",
                domain: ResourceOverrideDomain::Topology,
                value_kind: ResourceKnobValueKind::Integer,
                min_value: Some(0.0),
                max_value: Some(10_000.0),
                allow_disable: false,
                description: "maximum topology rebalance moves per simulation epoch",
            },
            ResourceKnobSpec {
                knob_id: "topology.locality_spread_factor",
                domain: ResourceOverrideDomain::Topology,
                value_kind: ResourceKnobValueKind::Float,
                min_value: Some(0.0),
                max_value: Some(1.0),
                allow_disable: false,
                description: "fractional preference for spreading work across locality groups",
            },
            ResourceKnobSpec {
                knob_id: "memory.hot_resident_budget_bytes",
                domain: ResourceOverrideDomain::MemoryTier,
                value_kind: ResourceKnobValueKind::Integer,
                min_value: Some(1_048_576.0),
                max_value: Some(1_099_511_627_776.0),
                allow_disable: false,
                description: "hot resident memory budget in bytes",
            },
            ResourceKnobSpec {
                knob_id: "memory.search_cache_budget_bytes",
                domain: ResourceOverrideDomain::MemoryTier,
                value_kind: ResourceKnobValueKind::Integer,
                min_value: Some(1_048_576.0),
                max_value: Some(1_099_511_627_776.0),
                allow_disable: false,
                description: "search/index cache memory budget in bytes",
            },
            ResourceKnobSpec {
                knob_id: "autotune.enabled",
                domain: ResourceOverrideDomain::AutoTune,
                value_kind: ResourceKnobValueKind::Bool,
                min_value: None,
                max_value: None,
                allow_disable: true,
                description: "whether replay-only auto-tune candidates are considered",
            },
            ResourceKnobSpec {
                knob_id: "autotune.exploration_budget_percent",
                domain: ResourceOverrideDomain::AutoTune,
                value_kind: ResourceKnobValueKind::Float,
                min_value: Some(0.0),
                max_value: Some(20.0),
                allow_disable: false,
                description: "maximum percent of budget spent on candidate exploration",
            },
        ]
    }

    fn safe_knob_map() -> BTreeMap<&'static str, ResourceKnobSpec> {
        Self::builtin_safe_knobs()
            .into_iter()
            .map(|spec| (spec.knob_id, spec))
            .collect()
    }

    fn validate_meta(meta: &ResourceControlOverrideMeta) -> Result<(), ResourceOverrideError> {
        if meta.schema_version != RESOURCE_CONTROL_OVERRIDE_SCHEMA_VERSION {
            return Err(ResourceOverrideError::UnsupportedSchemaVersion {
                expected: RESOURCE_CONTROL_OVERRIDE_SCHEMA_VERSION.to_string(),
                actual: meta.schema_version.clone(),
            });
        }
        if meta.name.trim().is_empty() {
            return Err(ResourceOverrideError::MissingMeta("name".to_string()));
        }
        Ok(())
    }

    fn validate_package_overrides(
        pkg: &mut ResourceControlOverridePackage,
        registry: &BTreeMap<&'static str, ResourceKnobSpec>,
    ) -> Result<(), ResourceOverrideError> {
        let mut seen = BTreeSet::<String>::new();
        Self::validate_override_group(&mut pkg.overrides, None, registry, &mut seen)?;
        Self::validate_override_group(
            &mut pkg.admission,
            Some(ResourceOverrideDomain::Admission),
            registry,
            &mut seen,
        )?;
        Self::validate_override_group(
            &mut pkg.qos,
            Some(ResourceOverrideDomain::Qos),
            registry,
            &mut seen,
        )?;
        Self::validate_override_group(
            &mut pkg.topology,
            Some(ResourceOverrideDomain::Topology),
            registry,
            &mut seen,
        )?;
        Self::validate_override_group(
            &mut pkg.memory_tier,
            Some(ResourceOverrideDomain::MemoryTier),
            registry,
            &mut seen,
        )?;
        Self::validate_override_group(
            &mut pkg.auto_tune,
            Some(ResourceOverrideDomain::AutoTune),
            registry,
            &mut seen,
        )
    }

    fn validate_override_group(
        overrides: &mut [ResourceControlOverride],
        section_domain: Option<ResourceOverrideDomain>,
        registry: &BTreeMap<&'static str, ResourceKnobSpec>,
        seen: &mut BTreeSet<String>,
    ) -> Result<(), ResourceOverrideError> {
        for override_ in &mut *overrides {
            Self::validate_knob_id(&override_.knob_id)?;
            if !seen.insert(override_.knob_id.clone()) {
                return Err(ResourceOverrideError::ConflictingKnobOverrides(
                    override_.knob_id.clone(),
                ));
            }
            if let Some(expected) = section_domain {
                if override_.domain != expected {
                    return Err(ResourceOverrideError::DomainMismatch {
                        knob_id: override_.knob_id.clone(),
                        expected,
                        actual: override_.domain,
                    });
                }
            }
            let spec = registry
                .get(override_.knob_id.as_str())
                .copied()
                .ok_or_else(|| ResourceOverrideError::UnknownKnob(override_.knob_id.clone()))?;
            if override_.domain != spec.domain {
                return Err(ResourceOverrideError::DomainMismatch {
                    knob_id: override_.knob_id.clone(),
                    expected: spec.domain,
                    actual: override_.domain,
                });
            }
            Self::validate_override_value(override_, spec)?;
            let hash = resource_override_hash(override_);
            if let Some(declared) = &override_.value_hash {
                if *declared != hash {
                    return Err(ResourceOverrideError::HashMismatch {
                        knob_id: override_.knob_id.clone(),
                        expected: declared.clone(),
                        actual: hash,
                    });
                }
            }
            override_.value_hash = Some(hash);
        }
        overrides.sort_by(|left, right| left.knob_id.cmp(&right.knob_id));
        Ok(())
    }

    fn validate_knob_id(knob_id: &str) -> Result<(), ResourceOverrideError> {
        if knob_id.trim().is_empty() || knob_id.len() > MAX_RESOURCE_KNOB_ID_LEN {
            return Err(ResourceOverrideError::UnknownKnob(knob_id.to_string()));
        }
        if knob_id.contains('*') {
            return Err(ResourceOverrideError::UnsafeWildcard(knob_id.to_string()));
        }
        Ok(())
    }

    fn validate_override_value(
        override_: &ResourceControlOverride,
        spec: ResourceKnobSpec,
    ) -> Result<(), ResourceOverrideError> {
        match override_.action {
            ResourceOverrideAction::Set => {
                let value = override_.value.as_deref().ok_or_else(|| {
                    ResourceOverrideError::MissingValue(override_.knob_id.clone())
                })?;
                spec.validates_value(value)
            }
            ResourceOverrideAction::Disable => {
                if !spec.allow_disable {
                    return Err(ResourceOverrideError::DisableNotAllowed(
                        override_.knob_id.clone(),
                    ));
                }
                Ok(())
            }
            ResourceOverrideAction::ResetToDefault => Ok(()),
        }
    }
}

/// Stable hash for a resource-control knob override.
#[must_use]
pub fn resource_override_hash(override_: &ResourceControlOverride) -> String {
    let value = override_.value.as_deref().unwrap_or("");
    definition_hash(&format!(
        "{}|{}|{}|{}",
        override_.domain.as_str(),
        override_.knob_id,
        override_.action.as_str(),
        value
    ))
}

/// Manifest entry for a resource-control what-if package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceManifestEntry {
    pub knob_id: String,
    pub domain: ResourceOverrideDomain,
    pub action: ResourceOverrideAction,
    pub baseline_hash: Option<String>,
    pub override_hash: Option<String>,
    pub reason: String,
}

/// Deterministic manifest for resource-control what-if package diffs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceControlOverrideManifest {
    pub schema_version: String,
    pub package_name: String,
    pub entries: Vec<ResourceManifestEntry>,
}

impl ResourceControlOverrideManifest {
    #[must_use]
    pub fn build(
        pkg: &ResourceControlOverridePackage,
        baseline_hashes: &BTreeMap<String, String>,
    ) -> Self {
        let mut entries = pkg
            .all_overrides()
            .into_iter()
            .map(|override_| ResourceManifestEntry {
                knob_id: override_.knob_id.clone(),
                domain: override_.domain,
                action: override_.action,
                baseline_hash: baseline_hashes.get(&override_.knob_id).cloned(),
                override_hash: override_.value_hash.clone(),
                reason: override_.reason.clone(),
            })
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| left.knob_id.cmp(&right.knob_id));
        Self {
            schema_version: RESOURCE_CONTROL_OVERRIDE_SCHEMA_VERSION.to_string(),
            package_name: pkg.meta.name.clone(),
            entries,
        }
    }
}

// ============================================================================
// OverrideApplicator — runtime lookup
// ============================================================================

/// A substitution record emitted when an override is applied.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubstitutionRecord {
    /// Which rule/workflow/policy was overridden.
    pub item_id: String,
    /// Category.
    pub category: String,
    /// Action taken.
    pub action: OverrideAction,
    /// Hash of the original definition.
    pub original_hash: Option<String>,
    /// Hash of the override definition.
    pub override_hash: Option<String>,
}

/// Matches rule IDs to overrides at decision time and records substitutions.
///
/// Invoked during isolated counterfactual decision replay by
/// [`CounterfactualDecisionReplay`].
pub struct OverrideApplicator {
    /// Pattern overrides indexed by exact rule_id; wildcards stored separately.
    exact_patterns: HashMap<String, PatternOverride>,
    wildcard_patterns: Vec<PatternOverride>,
    /// Workflow overrides.
    exact_workflows: HashMap<String, WorkflowOverride>,
    wildcard_workflows: Vec<WorkflowOverride>,
    /// Policy overrides.
    exact_policies: HashMap<String, PolicyOverride>,
    wildcard_policies: Vec<PolicyOverride>,
    /// Substitution log.
    inner: Mutex<ApplicatorInner>,
}

struct ApplicatorInner {
    substitutions: Vec<SubstitutionRecord>,
}

fn lock_or_recover<'a, T>(
    mutex: &'a Mutex<T>,
    lock_name: &'static str,
    context: &'static str,
) -> MutexGuard<'a, T> {
    mutex.lock().unwrap_or_else(|poisoned| {
        tracing::warn!(
            lock_name = lock_name,
            context = context,
            "recovering poisoned replay counterfactual mutex"
        );
        poisoned.into_inner()
    })
}

/// The result of looking up an override for a rule ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LookupResult {
    /// No override; use baseline definition.
    NoOverride,
    /// Rule is disabled; produce no decision.
    Disabled,
    /// Replace with this definition.
    Replace(String),
    /// Add this new definition.
    Add(String),
}

impl OverrideApplicator {
    /// Create from an override package.
    #[must_use]
    pub fn new(pkg: &OverridePackage) -> Self {
        let mut exact_patterns = HashMap::new();
        let mut wildcard_patterns = Vec::new();
        for o in &pkg.pattern_overrides {
            if o.rule_id.contains('*') {
                wildcard_patterns.push(o.clone());
            } else {
                exact_patterns.insert(o.rule_id.clone(), o.clone());
            }
        }
        let mut exact_workflows = HashMap::new();
        let mut wildcard_workflows = Vec::new();
        for o in &pkg.workflow_overrides {
            if o.workflow_id.contains('*') {
                wildcard_workflows.push(o.clone());
            } else {
                exact_workflows.insert(o.workflow_id.clone(), o.clone());
            }
        }
        let mut exact_policies = HashMap::new();
        let mut wildcard_policies = Vec::new();
        for o in &pkg.policy_overrides {
            if o.policy_id.contains('*') {
                wildcard_policies.push(o.clone());
            } else {
                exact_policies.insert(o.policy_id.clone(), o.clone());
            }
        }
        Self {
            exact_patterns,
            wildcard_patterns,
            exact_workflows,
            wildcard_workflows,
            exact_policies,
            wildcard_policies,
            inner: Mutex::new(ApplicatorInner {
                substitutions: Vec::new(),
            }),
        }
    }

    /// Look up override for a pattern rule.
    pub fn lookup_pattern(&self, rule_id: &str, original_hash: Option<&str>) -> LookupResult {
        if let Some(o) = self.exact_patterns.get(rule_id) {
            return self.apply_pattern_override(o, rule_id, original_hash);
        }
        for o in &self.wildcard_patterns {
            if wildcard_matches(&o.rule_id, rule_id) {
                return self.apply_pattern_override(o, rule_id, original_hash);
            }
        }
        LookupResult::NoOverride
    }

    /// Look up override for a workflow.
    pub fn lookup_workflow(&self, workflow_id: &str, original_hash: Option<&str>) -> LookupResult {
        if let Some(o) = self.exact_workflows.get(workflow_id) {
            return self.apply_workflow_override(o, workflow_id, original_hash);
        }
        for o in &self.wildcard_workflows {
            if wildcard_matches(&o.workflow_id, workflow_id) {
                return self.apply_workflow_override(o, workflow_id, original_hash);
            }
        }
        LookupResult::NoOverride
    }

    /// Look up override for a policy.
    pub fn lookup_policy(&self, policy_id: &str, original_hash: Option<&str>) -> LookupResult {
        if let Some(o) = self.exact_policies.get(policy_id) {
            return self.apply_policy_override(o, policy_id, original_hash);
        }
        for o in &self.wildcard_policies {
            if wildcard_matches(&o.policy_id, policy_id) {
                return self.apply_policy_override(o, policy_id, original_hash);
            }
        }
        LookupResult::NoOverride
    }

    /// Get all substitution records.
    #[must_use]
    pub fn substitutions(&self) -> Vec<SubstitutionRecord> {
        self.lock_inner("substitutions").substitutions.clone()
    }

    /// Number of substitutions applied.
    #[must_use]
    pub fn substitution_count(&self) -> usize {
        self.lock_inner("substitution_count").substitutions.len()
    }

    fn record_substitution(
        &self,
        item_id: &str,
        category: &str,
        action: OverrideAction,
        original_hash: Option<&str>,
        override_hash: Option<&str>,
    ) {
        let mut inner = self.lock_inner("record_substitution");
        inner.substitutions.push(SubstitutionRecord {
            item_id: item_id.to_string(),
            category: category.to_string(),
            action,
            original_hash: original_hash.map(String::from),
            override_hash: override_hash.map(String::from),
        });
    }

    fn lock_inner(&self, context: &'static str) -> MutexGuard<'_, ApplicatorInner> {
        lock_or_recover(&self.inner, "override_applicator", context)
    }

    fn apply_pattern_override(
        &self,
        o: &PatternOverride,
        rule_id: &str,
        original_hash: Option<&str>,
    ) -> LookupResult {
        self.record_substitution(
            rule_id,
            "pattern",
            o.action,
            original_hash,
            o.definition_hash.as_deref(),
        );
        match o.action {
            OverrideAction::Disable => LookupResult::Disabled,
            OverrideAction::Replace => {
                LookupResult::Replace(o.new_definition.clone().unwrap_or_default())
            }
            OverrideAction::Add => LookupResult::Add(o.new_definition.clone().unwrap_or_default()),
        }
    }

    fn apply_workflow_override(
        &self,
        o: &WorkflowOverride,
        workflow_id: &str,
        original_hash: Option<&str>,
    ) -> LookupResult {
        self.record_substitution(
            workflow_id,
            "workflow",
            o.action,
            original_hash,
            o.definition_hash.as_deref(),
        );
        match o.action {
            OverrideAction::Disable => LookupResult::Disabled,
            OverrideAction::Replace => {
                LookupResult::Replace(o.new_steps.clone().unwrap_or_default())
            }
            OverrideAction::Add => LookupResult::Add(o.new_steps.clone().unwrap_or_default()),
        }
    }

    fn apply_policy_override(
        &self,
        o: &PolicyOverride,
        policy_id: &str,
        original_hash: Option<&str>,
    ) -> LookupResult {
        self.record_substitution(
            policy_id,
            "policy",
            o.action,
            original_hash,
            o.definition_hash.as_deref(),
        );
        match o.action {
            OverrideAction::Disable => LookupResult::Disabled,
            OverrideAction::Replace => {
                LookupResult::Replace(o.new_rules.clone().unwrap_or_default())
            }
            OverrideAction::Add => LookupResult::Add(o.new_rules.clone().unwrap_or_default()),
        }
    }

    fn peek_pattern_override(&self, rule_id: &str) -> Option<&PatternOverride> {
        if let Some(o) = self.exact_patterns.get(rule_id) {
            return Some(o);
        }
        self.wildcard_patterns
            .iter()
            .find(|o| wildcard_matches(&o.rule_id, rule_id))
    }

    fn peek_workflow_override(&self, workflow_id: &str) -> Option<&WorkflowOverride> {
        if let Some(o) = self.exact_workflows.get(workflow_id) {
            return Some(o);
        }
        self.wildcard_workflows
            .iter()
            .find(|o| wildcard_matches(&o.workflow_id, workflow_id))
    }

    fn peek_policy_override(&self, policy_id: &str) -> Option<&PolicyOverride> {
        if let Some(o) = self.exact_policies.get(policy_id) {
            return Some(o);
        }
        self.wildcard_policies
            .iter()
            .find(|o| wildcard_matches(&o.policy_id, policy_id))
    }
}

// ============================================================================
// CounterfactualDecisionReplay — isolated decision-stream replay (ft-l4nnf)
// ============================================================================

/// Schema version for counterfactual decision-replay reports.
pub const COUNTERFACTUAL_DECISION_REPLAY_SCHEMA_VERSION: &str =
    "ft.counterfactual_decision_replay.v1";

/// Compute a deterministic SHA-256 hex digest of a decision stream.
///
/// Ignores transient fields (`wall_clock_ms`, `replay_run_id`) so identical
/// decision histories captured across different runs hash identically.
#[must_use]
pub fn canonical_decision_stream_hash(decisions: &[DecisionEvent]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"ft.decision_stream.v1\n");
    for (idx, ev) in decisions.iter().enumerate() {
        let mut line = String::new();
        let _ = writeln!(
            &mut line,
            "{idx}|{:?}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
            ev.decision_type,
            ev.pane_id,
            ev.timestamp_ms,
            ev.rule_id,
            ev.definition_hash,
            ev.input_hash,
            ev.output_hash,
            ev.parent_event_id.as_deref().unwrap_or(""),
            ev.triggered_by.map(|v| v.to_string()).unwrap_or_default(),
            ev.overrides.map(|v| v.to_string()).unwrap_or_default(),
        );
        hasher.update(line.as_bytes());
    }
    sha256_hex_from_hasher(hasher)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    sha256_hex_from_hasher(hasher)
}

fn sha256_hex_from_hasher(hasher: Sha256) -> String {
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Extracted decision stream plus any truncation or indeterminacy diagnostics
/// observed while reading captured recorder events or serialized traces.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtractedDecisionStream {
    /// Extracted decisions in replay order.
    pub decisions: Vec<DecisionEvent>,
    /// Distinct session IDs seen in recorder metadata (if extracted from recorder events).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_session_ids: Vec<String>,
    /// Reasons the stream appears truncated or corrupt (e.g. sequence gaps or torn lines).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub truncation_reasons: Vec<String>,
    /// Decision indices whose causal or payload completeness could not be proven.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub indeterminate_indices: BTreeMap<usize, String>,
    /// Expected decision count if known by the caller/container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_event_count: Option<usize>,
}

/// Extract a baseline [`DecisionEvent`] stream from captured [`RecorderEvent`]s
/// (such as output from `CaptureAdapter::capture_decision`), checking per-pane
/// sequence continuity and payload integrity for truncation.
#[must_use]
pub fn extract_decisions_from_recorder_events(events: &[RecorderEvent]) -> ExtractedDecisionStream {
    let mut out = ExtractedDecisionStream::default();
    let mut sessions = BTreeSet::new();
    let mut next_expected_seq: HashMap<u64, u64> = HashMap::new();
    let mut pane_had_gap: HashMap<u64, String> = HashMap::new();
    let mut event_id_to_decision_idx: HashMap<String, usize> = HashMap::new();

    for ev in events {
        if let Some(ref sid) = ev.session_id {
            sessions.insert(sid.clone());
        }
        let expected_seq = next_expected_seq.get(&ev.pane_id).copied();
        match expected_seq {
            None => {
                if ev.sequence > 0 {
                    let reason = format!(
                        "pane {} stream starts at sequence {} (missing earlier prefix 0..{})",
                        ev.pane_id, ev.sequence, ev.sequence
                    );
                    out.truncation_reasons.push(reason.clone());
                    pane_had_gap.insert(ev.pane_id, reason);
                }
            }
            Some(expected) if ev.sequence > expected => {
                let reason = format!(
                    "pane {} sequence gap: expected {}, observed {}",
                    ev.pane_id, expected, ev.sequence
                );
                out.truncation_reasons.push(reason.clone());
                pane_had_gap.insert(ev.pane_id, reason);
            }
            Some(_) => {}
        }
        next_expected_seq.insert(ev.pane_id, ev.sequence.saturating_add(1));

        if let RecorderEventPayload::ControlMarker {
            control_marker_type: RecorderControlMarkerType::PolicyDecision,
            details,
        } = &ev.payload
        {
            if details.is_null() {
                out.truncation_reasons.push(format!(
                    "pane {} seq {} has null PolicyDecision payload (serialization drop)",
                    ev.pane_id, ev.sequence
                ));
                continue;
            }
            match serde_json::from_value::<DecisionEvent>(details.clone()) {
                Ok(mut decision) => {
                    if decision.triggered_by.is_none() {
                        if let Some(ref parent_id) = decision.parent_event_id {
                            if let Some(&parent_idx) = event_id_to_decision_idx.get(parent_id) {
                                decision.triggered_by = Some(parent_idx as u64);
                            }
                        } else if let Some(ref trigger_id) = ev.causality.trigger_event_id {
                            if let Some(&parent_idx) = event_id_to_decision_idx.get(trigger_id) {
                                decision.triggered_by = Some(parent_idx as u64);
                            }
                        }
                    }
                    let idx = out.decisions.len();
                    if let Some(gap_reason) = pane_had_gap.get(&ev.pane_id) {
                        if decision.triggered_by.is_none() && decision.parent_event_id.is_some() {
                            out.indeterminate_indices.insert(
                                idx,
                                format!("missing parent after truncation ({gap_reason})"),
                            );
                        }
                    }
                    if !ev.event_id.is_empty() {
                        event_id_to_decision_idx.insert(ev.event_id.clone(), idx);
                    }
                    out.decisions.push(decision);
                }
                Err(err) => {
                    out.truncation_reasons.push(format!(
                        "pane {} seq {} malformed PolicyDecision payload: {err}",
                        ev.pane_id, ev.sequence
                    ));
                }
            }
        }
    }

    out.source_session_ids = sessions.into_iter().collect();
    out
}

/// Parse a baseline trace string in JSON array or JSONL form, accepting either
/// [`DecisionEvent`] records or captured [`RecorderEvent`] records.
///
/// When `allow_truncated_jsonl` is `true`, a truncated trailing JSONL line is
/// recorded in `truncation_reasons` instead of returning an error, allowing
/// callers to observe explicit incomplete coverage.
pub fn parse_baseline_decision_stream(
    raw: &str,
    allow_truncated_jsonl: bool,
) -> Result<ExtractedDecisionStream, CounterfactualReplayError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(ExtractedDecisionStream::default());
    }
    if trimmed.starts_with('[') {
        if let Ok(decisions) = serde_json::from_str::<Vec<DecisionEvent>>(trimmed) {
            return Ok(ExtractedDecisionStream {
                decisions,
                ..Default::default()
            });
        }
        if let Ok(recorder_events) = serde_json::from_str::<Vec<RecorderEvent>>(trimmed) {
            return Ok(extract_decisions_from_recorder_events(&recorder_events));
        }
        return Err(CounterfactualReplayError::InvalidInput(
            "failed to parse JSON array as DecisionEvent or RecorderEvent list".to_string(),
        ));
    }

    let mut decisions = Vec::new();
    let mut recorder_events = Vec::new();
    let mut truncation_reasons = Vec::new();
    let lines: Vec<(usize, &str)> = raw
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .collect();

    for (pos, (line_no, line)) in lines.iter().enumerate() {
        if let Ok(ev) = serde_json::from_str::<DecisionEvent>(line) {
            decisions.push(ev);
        } else if let Ok(rec) = serde_json::from_str::<RecorderEvent>(line) {
            recorder_events.push(rec);
        } else if allow_truncated_jsonl && pos + 1 == lines.len() {
            truncation_reasons.push(format!(
                "truncated trailing JSONL record at line {}",
                line_no + 1
            ));
        } else {
            return Err(CounterfactualReplayError::InvalidInput(format!(
                "failed to parse baseline JSONL line {} as DecisionEvent or RecorderEvent",
                line_no + 1
            )));
        }
    }

    if !recorder_events.is_empty() && decisions.is_empty() {
        let mut extracted = extract_decisions_from_recorder_events(&recorder_events);
        extracted.truncation_reasons.extend(truncation_reasons);
        return Ok(extracted);
    }

    if !recorder_events.is_empty() {
        let extracted = extract_decisions_from_recorder_events(&recorder_events);
        decisions.extend(extracted.decisions);
        truncation_reasons.extend(extracted.truncation_reasons);
    }

    Ok(ExtractedDecisionStream {
        decisions,
        truncation_reasons,
        ..Default::default()
    })
}

/// An override entry in a `.ftoverride` package that matched zero baseline decisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnmatchedOverride {
    /// Category: `"pattern"`, `"workflow"`, or `"policy"`.
    pub category: String,
    /// Rule/workflow/policy ID or wildcard pattern from the package.
    pub pattern: String,
    /// Configured action for this override.
    pub action: OverrideAction,
}

/// Recorded mismatch between a pinned original rule hash and the baseline stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleHashMismatchRecord {
    /// Index of the baseline decision where the mismatch occurred.
    pub baseline_index: usize,
    /// Rule/workflow/policy identifier.
    pub rule_id: String,
    /// Category (`"pattern"`, `"workflow"`, `"policy"`, or `"baseline_map"`).
    pub category: String,
    /// Expected original definition hash.
    pub expected_hash: String,
    /// Actual definition hash observed in the baseline decision.
    pub actual_hash: String,
}

/// Per-decision replay status identifying matches, unchanged decisions,
/// downstream propagation, budget skips, and indeterminate records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DecisionReplayStatus {
    /// Baseline decision replayed identically with no override or upstream divergence.
    Unchanged,
    /// Matched an override (`replace` or `add`) directly at this decision point.
    OverriddenReplaced {
        category: String,
        override_pattern: String,
    },
    /// Matched a `disable` override directly at this decision point; omitted from candidate.
    OverriddenDisabled {
        category: String,
        override_pattern: String,
    },
    /// No direct override, but an upstream causal trigger diverged, altering this decision.
    DownstreamModified {
        upstream_index: usize,
        upstream_rule_id: String,
    },
    /// Upstream causal trigger was disabled/suppressed, so this downstream decision did not fire.
    DownstreamSuppressed {
        upstream_index: usize,
        upstream_rule_id: String,
    },
    /// Decision was not replayed because the replay resource/decision budget was exhausted.
    SkippedBudgetExhausted,
    /// Decision could not be deterministically replayed (e.g. broken causality, truncation, or hash mismatch).
    Indeterminate { reason: String },
}

/// Per-decision diff record aligned with a single baseline decision slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionReplayRecord {
    /// Index in the pinned baseline decision stream.
    pub baseline_index: usize,
    /// Corresponding index in `candidate_decisions` (None if disabled, suppressed, skipped, or indeterminate).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_index: Option<usize>,
    /// Virtual timestamp (ms) of the original decision.
    pub timestamp_ms: u64,
    /// Pane ID of the original decision.
    pub pane_id: u64,
    /// Decision kind.
    pub decision_type: DecisionType,
    /// Rule/workflow/policy identifier.
    pub rule_id: String,
    /// Outcome status for this decision slot.
    pub status: DecisionReplayStatus,
    /// Original baseline definition hash.
    pub baseline_definition_hash: String,
    /// Candidate definition hash (if emitted).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_definition_hash: Option<String>,
    /// Original baseline output hash.
    pub baseline_output_hash: String,
    /// Candidate output hash (if emitted).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_output_hash: Option<String>,
    /// Baseline index of the upstream decision that caused a downstream change (if any).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_cause_index: Option<usize>,
}

/// Aggregate summary of a counterfactual decision-replay run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CounterfactualReplaySummary {
    /// Total decisions in the pinned baseline stream.
    pub total_baseline: usize,
    /// Total decisions emitted in the counterfactual candidate stream.
    pub total_candidate: usize,
    /// Baseline decisions actually evaluated before any budget halt.
    pub evaluated: usize,
    /// Decisions replayed identically to baseline.
    pub unchanged: usize,
    /// Decisions directly replaced by a matching override.
    pub overridden_replaced: usize,
    /// Decisions directly disabled by a matching override.
    pub overridden_disabled: usize,
    /// Decisions changed due to an upstream overridden decision.
    pub downstream_modified: usize,
    /// Decisions suppressed because an upstream trigger was disabled.
    pub downstream_suppressed: usize,
    /// Decisions skipped due to budget exhaustion.
    pub skipped: usize,
    /// Decisions marked indeterminate (e.g. dangling causality, truncation, or hash mismatch).
    pub indeterminate: usize,
    /// Overrides in the package that matched zero baseline decisions.
    pub unmatched_override_count: usize,
    /// Original rule definition hash mismatches encountered.
    pub hash_mismatch_count: usize,
    /// `true` iff every baseline decision was deterministically evaluated with no
    /// truncation, budget exhaustion, hash mismatch, or unmatched override.
    pub coverage_complete: bool,
    /// Whether baseline stream truncation or broken causal history was detected.
    pub truncated_history: bool,
    /// Whether the replay halted early due to decision/resource budget exhaustion.
    pub budget_exhausted: bool,
    /// Number of external side effects actually executed (guaranteed `0` on `Ok`).
    pub external_actions_executed: usize,
    /// Number of candidate effects safely intercepted by the non-live side-effect barrier.
    pub side_effects_intercepted: usize,
}

/// Options controlling isolated counterfactual decision replay.
#[derive(Debug, Clone)]
pub struct CounterfactualReplayOptions {
    /// Source artifact identifier/path for baseline identity verification against `pkg.meta.base_artifact`.
    pub source_artifact: Option<String>,
    /// Optional caller-pinned canonical baseline stream SHA-256 digest.
    pub expected_baseline_stream_hash: Option<String>,
    /// Optional map of `rule_id -> expected_original_definition_hash` verified against baseline decisions.
    pub expected_rule_hashes: BTreeMap<String, String>,
    /// Optional expected baseline event count for truncation detection.
    pub expected_event_count: Option<usize>,
    /// Upstream truncation diagnostics (e.g. from [`extract_decisions_from_recorder_events`]).
    pub truncation_reasons: Vec<String>,
    /// Pre-identified indeterminate baseline indices (e.g. missing parent after capture gap).
    pub indeterminate_indices: BTreeMap<usize, String>,
    /// Guardrail resource limits enforced via [`ResourceTracker`].
    pub resource_limits: ResourceLimits,
    /// Explicit maximum number of baseline decisions to replay (`Some(0)` exhausts immediately).
    pub max_decisions: Option<usize>,
    /// Diff configuration passed to [`DecisionDiff::diff`].
    pub diff_config: DiffConfig,
    /// Fail closed with [`CounterfactualReplayError::RuleHashMismatch`] on rule hash mismatch (default `true`).
    pub fail_on_hash_mismatch: bool,
    /// Fail closed with [`CounterfactualReplayError::UnmatchedOverrides`] if any override matches nothing (default `false`).
    pub fail_on_unmatched_override: bool,
    /// Fail closed with [`CounterfactualReplayError::TruncatedHistory`] if baseline history is truncated (default `false`).
    pub fail_on_truncated_history: bool,
    /// Fail closed with [`CounterfactualReplayError::BudgetExhausted`] if decision/resource budget is exceeded (default `false`).
    pub fail_on_budget_exhausted: bool,
    /// Run identifier stamped on transient candidate `DecisionEvent::replay_run_id`.
    pub candidate_run_id: String,
}

impl Default for CounterfactualReplayOptions {
    fn default() -> Self {
        Self {
            source_artifact: None,
            expected_baseline_stream_hash: None,
            expected_rule_hashes: BTreeMap::new(),
            expected_event_count: None,
            truncation_reasons: Vec::new(),
            indeterminate_indices: BTreeMap::new(),
            resource_limits: ResourceLimits::default(),
            max_decisions: None,
            diff_config: DiffConfig::default(),
            fail_on_hash_mismatch: true,
            fail_on_unmatched_override: false,
            fail_on_truncated_history: false,
            fail_on_budget_exhausted: false,
            candidate_run_id: "counterfactual-replay".to_string(),
        }
    }
}

impl CounterfactualReplayOptions {
    /// Populate truncation/indeterminacy context from an [`ExtractedDecisionStream`].
    #[must_use]
    pub fn from_extracted(stream: &ExtractedDecisionStream) -> Self {
        Self {
            expected_event_count: stream.expected_event_count,
            truncation_reasons: stream.truncation_reasons.clone(),
            indeterminate_indices: stream.indeterminate_indices.clone(),
            ..Self::default()
        }
    }
}

/// Errors returned when isolated counterfactual replay fails closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CounterfactualReplayError {
    /// A live barrier was supplied or an intercepted effect actually executed.
    SideEffectEscaped { mode: String, summary: String },
    /// The override package's `meta.base_artifact` does not match the supplied source identity.
    SourceIdentityMismatch { expected: String, actual: String },
    /// The pinned baseline stream digest does not match the supplied decisions.
    SourceHashMismatch { expected: String, actual: String },
    /// A rule's baseline `definition_hash` did not match the pinned expected hash.
    RuleHashMismatch {
        rule_id: String,
        category: String,
        baseline_index: usize,
        expected: String,
        actual: String,
    },
    /// One or more overrides in the package matched zero baseline decisions (strict mode).
    UnmatchedOverrides { overrides: Vec<UnmatchedOverride> },
    /// Baseline decision history was truncated or causally incomplete (strict mode).
    TruncatedHistory { reasons: Vec<String> },
    /// Decision or resource budget was exhausted before completing replay (strict mode).
    BudgetExhausted {
        processed: usize,
        total: usize,
        limit: usize,
        violation: String,
    },
    /// Override package failed validation.
    InvalidOverridePackage(OverrideError),
    /// Invalid input trace or configuration.
    InvalidInput(String),
}

impl std::fmt::Display for CounterfactualReplayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SideEffectEscaped { mode, summary } => {
                write!(
                    f,
                    "counterfactual replay refused live side effect in barrier mode '{mode}': {summary}"
                )
            }
            Self::SourceIdentityMismatch { expected, actual } => write!(
                f,
                "baseline source identity mismatch: package expects '{expected}', got '{actual}'"
            ),
            Self::SourceHashMismatch { expected, actual } => write!(
                f,
                "baseline stream hash mismatch: expected '{expected}', got '{actual}'"
            ),
            Self::RuleHashMismatch {
                rule_id,
                category,
                baseline_index,
                expected,
                actual,
            } => write!(
                f,
                "baseline {category} rule hash mismatch for '{rule_id}' at index {baseline_index}: expected '{expected}', got '{actual}'"
            ),
            Self::UnmatchedOverrides { overrides } => write!(
                f,
                "{} override(s) did not match any baseline decision",
                overrides.len()
            ),
            Self::TruncatedHistory { reasons } => {
                write!(f, "baseline history is truncated: {}", reasons.join("; "))
            }
            Self::BudgetExhausted {
                processed,
                total,
                limit,
                violation,
            } => write!(
                f,
                "replay budget exhausted after {processed}/{total} decisions (limit {limit}): {violation}"
            ),
            Self::InvalidOverridePackage(err) => write!(f, "invalid override package: {err}"),
            Self::InvalidInput(msg) => write!(f, "invalid replay input: {msg}"),
        }
    }
}

impl std::error::Error for CounterfactualReplayError {}

/// Complete result of an isolated counterfactual decision-replay run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CounterfactualReplayResult {
    /// Result schema version (`COUNTERFACTUAL_DECISION_REPLAY_SCHEMA_VERSION`).
    pub schema_version: String,
    /// Name from `OverridePackage.meta.name`.
    pub package_name: String,
    /// Source artifact identifier (if supplied or declared in package metadata).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_artifact: Option<String>,
    /// Canonical SHA-256 hash of the unmodified pinned baseline stream.
    pub baseline_stream_hash: String,
    /// Canonical SHA-256 hash of the counterfactual candidate stream.
    pub candidate_stream_hash: String,
    /// Baseline index of the earliest decision whose outcome diverged (if any).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_changed_decision: Option<usize>,
    /// Aggregate summary counts and coverage/isolation flags.
    pub summary: CounterfactualReplaySummary,
    /// Per-decision replay diff records (one entry per baseline decision in order).
    pub per_decision: Vec<DecisionReplayRecord>,
    /// Replayed counterfactual candidate decision stream.
    pub candidate_decisions: Vec<DecisionEvent>,
    /// Graph-level diff between evaluated baseline prefix and candidate decisions.
    pub diff: DecisionDiff,
    /// Hash-pair manifest pairing observed baseline rule hashes with overrides.
    pub manifest: OverrideManifest,
    /// Substitutions recorded by [`OverrideApplicator`] at decision time.
    pub substitutions: Vec<SubstitutionRecord>,
    /// Overrides in the package that matched zero baseline decisions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmatched_overrides: Vec<UnmatchedOverride>,
    /// Rule hash mismatches observed (populated when `fail_on_hash_mismatch == false`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hash_mismatches: Vec<RuleHashMismatchRecord>,
    /// Truncation diagnostics observed on the baseline stream.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub truncation_reasons: Vec<String>,
    /// Resource guardrail violations recorded during replay.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limit_violations: Vec<LimitViolation>,
    /// Active barrier mode name (guaranteed non-live).
    pub side_effect_barrier_mode: String,
    /// Intercepted side-effect entries captured by the barrier (zero executed externally).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub side_effects: Vec<SideEffectEntry>,
}

#[derive(Debug, Clone)]
enum UpstreamCausalState {
    Unchanged,
    Modified {
        upstream_index: usize,
        upstream_rule_id: String,
        candidate_output_hash: String,
    },
    Suppressed {
        upstream_index: usize,
        upstream_rule_id: String,
    },
    Indeterminate {
        reason: String,
    },
}

/// Isolated counterfactual replay engine for `.ftoverride` packages (ft-l4nnf).
///
/// Consumes a pinned baseline [`DecisionEvent`] stream, applies matching
/// pattern, workflow, and policy overrides at the original decision points via
/// [`OverrideApplicator`], propagates causal effects downstream, enforces
/// isolation through [`SimulationGuard`] and a non-live [`SideEffectBarrier`],
/// and produces both per-decision diff records and a [`DecisionDiff`].
#[derive(Debug, Default)]
pub struct CounterfactualDecisionReplay;

impl CounterfactualDecisionReplay {
    /// Replay a pinned baseline decision stream with the given `.ftoverride`
    /// package using an explicit non-live [`SideEffectBarrier`] and options.
    pub fn replay(
        baseline: &[DecisionEvent],
        package: &OverridePackage,
        barrier: &dyn SideEffectBarrier,
        options: &CounterfactualReplayOptions,
    ) -> Result<CounterfactualReplayResult, CounterfactualReplayError> {
        // 1. Refuse any live barrier fail-closed before touching any decision.
        if barrier.mode_name().eq_ignore_ascii_case("live") {
            return Err(CounterfactualReplayError::SideEffectEscaped {
                mode: barrier.mode_name().to_string(),
                summary: "counterfactual replay requires a non-live SideEffectBarrier".to_string(),
            });
        }

        // 2. Enter process-wide simulation guard so no live choke point can fire.
        let _simulation_guard = SimulationGuard::enter();

        // 3. Probe barrier once to guarantee execution stays disabled even on empty streams.
        let barrier_log_start = barrier.log().map_or(0, |log| log.len());
        let probe = barrier.process(&EffectRequest {
            timestamp_ms: baseline.first().map_or(0, |ev| ev.timestamp_ms),
            effect_type: EffectType::EmitNotification,
            pane_id: None,
            payload: format!("counterfactual-replay-init:{}", package.meta.name),
            caller: "replay_counterfactual::CounterfactualDecisionReplay::replay".to_string(),
            action_kind: ActionKind::ReadOutput,
            metadata: HashMap::from([
                (
                    "scope".to_string(),
                    "counterfactual_decision_replay".to_string(),
                ),
                ("package".to_string(), package.meta.name.clone()),
            ]),
        });
        if probe.executed {
            return Err(CounterfactualReplayError::SideEffectEscaped {
                mode: barrier.mode_name().to_string(),
                summary: probe.summary,
            });
        }

        // 4. Verify source identity and baseline stream digest without mutating baseline.
        let baseline_stream_hash = canonical_decision_stream_hash(baseline);
        if !package.meta.base_artifact.is_empty() {
            if let Some(ref actual_source) = options.source_artifact {
                if actual_source != &package.meta.base_artifact {
                    return Err(CounterfactualReplayError::SourceIdentityMismatch {
                        expected: package.meta.base_artifact.clone(),
                        actual: actual_source.clone(),
                    });
                }
            }
        }
        if let Some(ref expected_hash) = package.meta.base_stream_hash {
            if expected_hash != &baseline_stream_hash {
                return Err(CounterfactualReplayError::SourceHashMismatch {
                    expected: expected_hash.clone(),
                    actual: baseline_stream_hash,
                });
            }
        }
        if let Some(ref expected_hash) = options.expected_baseline_stream_hash {
            if expected_hash != &baseline_stream_hash {
                return Err(CounterfactualReplayError::SourceHashMismatch {
                    expected: expected_hash.clone(),
                    actual: baseline_stream_hash,
                });
            }
        }

        // 5. Collect truncation reasons (explicit + expected count shortfall).
        let mut truncation_reasons = options.truncation_reasons.clone();
        if let Some(expected_count) = options.expected_event_count {
            if baseline.len() < expected_count {
                truncation_reasons.push(format!(
                    "baseline stream has {} decision(s), fewer than expected {}",
                    baseline.len(),
                    expected_count
                ));
            }
        }

        // 6. Build baseline rule-hash map for OverrideManifest and prepare applicator/tracker.
        let mut observed_baseline_hashes: BTreeMap<String, String> = BTreeMap::new();
        for ev in baseline {
            observed_baseline_hashes
                .entry(ev.rule_id.clone())
                .or_insert_with(|| ev.definition_hash.clone());
        }
        let manifest = OverrideManifest::build(package, &observed_baseline_hashes);
        let applicator = OverrideApplicator::new(package);

        let mut limits = options.resource_limits.clone();
        if let Some(max_decisions) = options.max_decisions {
            if max_decisions > 0 {
                limits.max_events = limits.max_events.min(max_decisions as u64);
            }
        }
        if let Err(err) = limits.validate() {
            return Err(CounterfactualReplayError::InvalidInput(err.to_string()));
        }
        let start_ms = baseline.first().map_or(0, |ev| ev.timestamp_ms);
        let tracker = ResourceTracker::new(limits.clone(), start_ms);

        // 7. Replay each baseline decision in order with override lookup + causal propagation.
        let mut candidate_decisions: Vec<DecisionEvent> = Vec::with_capacity(baseline.len());
        let mut per_decision: Vec<DecisionReplayRecord> = Vec::with_capacity(baseline.len());
        let mut baseline_to_candidate_idx: HashMap<usize, usize> = HashMap::new();
        let mut causal_states: Vec<UpstreamCausalState> = Vec::with_capacity(baseline.len());
        let mut matched_overrides: BTreeSet<(String, String)> = BTreeSet::new();
        let mut hash_mismatches: Vec<RuleHashMismatchRecord> = Vec::new();
        let mut limit_violations: Vec<LimitViolation> = Vec::new();

        let mut evaluated_count = 0usize;
        let mut budget_exhausted = false;
        let mut budget_violation_msg = String::new();
        let mut side_effects_intercepted = 1usize; // includes initial barrier probe

        for (idx, ev) in baseline.iter().enumerate() {
            // Check explicit zero-decision budget or ResourceTracker limit BEFORE evaluating.
            let budget_hit = if options.max_decisions == Some(0) {
                Some(LimitViolation::MaxEvents {
                    limit: 0,
                    actual: (idx + 1) as u64,
                })
            } else {
                match tracker.record_event(ev.timestamp_ms.max(start_ms)) {
                    CheckResult::Ok => None,
                    CheckResult::Warning(warning) => {
                        limit_violations.push(warning);
                        None
                    }
                    CheckResult::Halt(violation) => Some(violation),
                }
            };

            if let Some(violation) = budget_hit {
                budget_exhausted = true;
                budget_violation_msg = violation.to_string();
                limit_violations.push(violation);
                for (rem_idx, rem_ev) in baseline.iter().enumerate().skip(idx) {
                    per_decision.push(DecisionReplayRecord {
                        baseline_index: rem_idx,
                        candidate_index: None,
                        timestamp_ms: rem_ev.timestamp_ms,
                        pane_id: rem_ev.pane_id,
                        decision_type: rem_ev.decision_type,
                        rule_id: rem_ev.rule_id.clone(),
                        status: DecisionReplayStatus::SkippedBudgetExhausted,
                        baseline_definition_hash: rem_ev.definition_hash.clone(),
                        candidate_definition_hash: None,
                        baseline_output_hash: rem_ev.output_hash.clone(),
                        candidate_output_hash: None,
                        upstream_cause_index: None,
                    });
                }
                break;
            }

            evaluated_count += 1;

            // Check caller-supplied expected_rule_hashes for this baseline decision.
            if let Some(expected_hash) = options.expected_rule_hashes.get(&ev.rule_id) {
                if expected_hash != &ev.definition_hash {
                    let mismatch = RuleHashMismatchRecord {
                        baseline_index: idx,
                        rule_id: ev.rule_id.clone(),
                        category: decision_category_label(ev.decision_type).to_string(),
                        expected_hash: expected_hash.clone(),
                        actual_hash: ev.definition_hash.clone(),
                    };
                    if options.fail_on_hash_mismatch {
                        return Err(CounterfactualReplayError::RuleHashMismatch {
                            rule_id: mismatch.rule_id,
                            category: mismatch.category,
                            baseline_index: mismatch.baseline_index,
                            expected: mismatch.expected_hash,
                            actual: mismatch.actual_hash,
                        });
                    }
                    let reason = format!(
                        "baseline rule hash mismatch for '{}': expected {}, got {}",
                        mismatch.rule_id, mismatch.expected_hash, mismatch.actual_hash
                    );
                    hash_mismatches.push(mismatch);
                    causal_states.push(UpstreamCausalState::Indeterminate {
                        reason: reason.clone(),
                    });
                    per_decision.push(indeterminate_record(idx, ev, reason));
                    continue;
                }
            }

            // Check pre-flagged indeterminacy or dangling causal references (truncated history).
            if let Some(reason) = options.indeterminate_indices.get(&idx) {
                causal_states.push(UpstreamCausalState::Indeterminate {
                    reason: reason.clone(),
                });
                per_decision.push(indeterminate_record(idx, ev, reason.clone()));
                continue;
            }
            if let Some(trigger_id) = ev.triggered_by {
                if (trigger_id as usize) >= idx {
                    let reason = format!(
                        "dangling triggered_by reference {} at baseline index {}",
                        trigger_id, idx
                    );
                    truncation_reasons.push(reason.clone());
                    causal_states.push(UpstreamCausalState::Indeterminate {
                        reason: reason.clone(),
                    });
                    per_decision.push(indeterminate_record(idx, ev, reason));
                    continue;
                }
            }
            if let Some(overridden_id) = ev.overrides {
                if (overridden_id as usize) >= idx {
                    let reason = format!(
                        "dangling overrides reference {} at baseline index {}",
                        overridden_id, idx
                    );
                    truncation_reasons.push(reason.clone());
                    causal_states.push(UpstreamCausalState::Indeterminate {
                        reason: reason.clone(),
                    });
                    per_decision.push(indeterminate_record(idx, ev, reason));
                    continue;
                }
            }

            // Inspect upstream causal state (if this decision was triggered by an earlier one).
            let upstream_state = ev
                .triggered_by
                .and_then(|parent_id| causal_states.get(parent_id as usize))
                .cloned()
                .unwrap_or(UpstreamCausalState::Unchanged);

            if let UpstreamCausalState::Indeterminate { reason } = upstream_state {
                let propagated = format!("upstream decision indeterminate: {reason}");
                causal_states.push(UpstreamCausalState::Indeterminate {
                    reason: propagated.clone(),
                });
                per_decision.push(indeterminate_record(idx, ev, propagated));
                continue;
            }

            if let UpstreamCausalState::Suppressed {
                upstream_index,
                upstream_rule_id,
            } = upstream_state
            {
                // Upstream trigger was disabled/suppressed -> downstream does not fire.
                causal_states.push(UpstreamCausalState::Suppressed {
                    upstream_index: idx,
                    upstream_rule_id: ev.rule_id.clone(),
                });
                per_decision.push(DecisionReplayRecord {
                    baseline_index: idx,
                    candidate_index: None,
                    timestamp_ms: ev.timestamp_ms,
                    pane_id: ev.pane_id,
                    decision_type: ev.decision_type,
                    rule_id: ev.rule_id.clone(),
                    status: DecisionReplayStatus::DownstreamSuppressed {
                        upstream_index,
                        upstream_rule_id,
                    },
                    baseline_definition_hash: ev.definition_hash.clone(),
                    candidate_definition_hash: None,
                    baseline_output_hash: ev.output_hash.clone(),
                    candidate_output_hash: None,
                    upstream_cause_index: Some(upstream_index),
                });
                continue;
            }

            // Peek matching override metadata to verify `expected_original_hash` BEFORE applying.
            let matched_meta: Option<(&str, String, Option<String>)> = match ev.decision_type {
                DecisionType::PatternMatch => {
                    applicator.peek_pattern_override(&ev.rule_id).map(|o| {
                        (
                            "pattern",
                            o.rule_id.clone(),
                            o.expected_original_hash.clone(),
                        )
                    })
                }
                DecisionType::WorkflowStep => {
                    applicator.peek_workflow_override(&ev.rule_id).map(|o| {
                        (
                            "workflow",
                            o.workflow_id.clone(),
                            o.expected_original_hash.clone(),
                        )
                    })
                }
                DecisionType::PolicyDecision | DecisionType::PolicyEvaluation => {
                    applicator.peek_policy_override(&ev.rule_id).map(|o| {
                        (
                            "policy",
                            o.policy_id.clone(),
                            o.expected_original_hash.clone(),
                        )
                    })
                }
                _ => None,
            };

            if let Some((category, ref pattern, Some(ref expected_orig_hash))) = matched_meta {
                if expected_orig_hash != &ev.definition_hash {
                    let mismatch = RuleHashMismatchRecord {
                        baseline_index: idx,
                        rule_id: ev.rule_id.clone(),
                        category: category.to_string(),
                        expected_hash: expected_orig_hash.clone(),
                        actual_hash: ev.definition_hash.clone(),
                    };
                    if options.fail_on_hash_mismatch {
                        return Err(CounterfactualReplayError::RuleHashMismatch {
                            rule_id: mismatch.rule_id,
                            category: mismatch.category,
                            baseline_index: mismatch.baseline_index,
                            expected: mismatch.expected_hash,
                            actual: mismatch.actual_hash,
                        });
                    }
                    matched_overrides.insert((category.to_string(), pattern.clone()));
                    let reason = format!(
                        "{category} override '{pattern}' expected original hash {}, got {}",
                        mismatch.expected_hash, mismatch.actual_hash
                    );
                    hash_mismatches.push(mismatch);
                    causal_states.push(UpstreamCausalState::Indeterminate {
                        reason: reason.clone(),
                    });
                    per_decision.push(indeterminate_record(idx, ev, reason));
                    continue;
                }
            }

            // Invoke OverrideApplicator at decision time!
            let lookup = match ev.decision_type {
                DecisionType::PatternMatch => {
                    applicator.lookup_pattern(&ev.rule_id, Some(&ev.definition_hash))
                }
                DecisionType::WorkflowStep => {
                    applicator.lookup_workflow(&ev.rule_id, Some(&ev.definition_hash))
                }
                DecisionType::PolicyDecision | DecisionType::PolicyEvaluation => {
                    applicator.lookup_policy(&ev.rule_id, Some(&ev.definition_hash))
                }
                _ => LookupResult::NoOverride,
            };

            if !matches!(lookup, LookupResult::NoOverride) {
                if let Some((category, ref pattern, _)) = matched_meta {
                    matched_overrides.insert((category.to_string(), pattern.clone()));
                }
            }

            match lookup {
                LookupResult::Disabled => {
                    let (category, pattern) = matched_meta
                        .map(|(cat, pat, _)| (cat.to_string(), pat))
                        .unwrap_or_else(|| {
                            (
                                decision_category_label(ev.decision_type).to_string(),
                                ev.rule_id.clone(),
                            )
                        });
                    causal_states.push(UpstreamCausalState::Suppressed {
                        upstream_index: idx,
                        upstream_rule_id: ev.rule_id.clone(),
                    });
                    per_decision.push(DecisionReplayRecord {
                        baseline_index: idx,
                        candidate_index: None,
                        timestamp_ms: ev.timestamp_ms,
                        pane_id: ev.pane_id,
                        decision_type: ev.decision_type,
                        rule_id: ev.rule_id.clone(),
                        status: DecisionReplayStatus::OverriddenDisabled {
                            category,
                            override_pattern: pattern,
                        },
                        baseline_definition_hash: ev.definition_hash.clone(),
                        candidate_definition_hash: None,
                        baseline_output_hash: ev.output_hash.clone(),
                        candidate_output_hash: None,
                        upstream_cause_index: None,
                    });
                }
                LookupResult::Replace(new_def) | LookupResult::Add(new_def) => {
                    let (category, pattern) = matched_meta
                        .map(|(cat, pat, _)| (cat.to_string(), pat))
                        .unwrap_or_else(|| {
                            (
                                decision_category_label(ev.decision_type).to_string(),
                                ev.rule_id.clone(),
                            )
                        });
                    let mut cand = ev.clone();
                    cand.replay_run_id.clone_from(&options.candidate_run_id);
                    cand.triggered_by = ev.triggered_by.and_then(|p| {
                        baseline_to_candidate_idx
                            .get(&(p as usize))
                            .map(|&c| c as u64)
                    });
                    cand.overrides = ev.overrides.and_then(|p| {
                        baseline_to_candidate_idx
                            .get(&(p as usize))
                            .map(|&c| c as u64)
                    });

                    let new_def_hash = sha256_hex(new_def.as_bytes());
                    let upstream_cause_index = match &upstream_state {
                        UpstreamCausalState::Modified {
                            upstream_index,
                            candidate_output_hash,
                            ..
                        } => {
                            cand.input_hash =
                                derive_downstream_input_hash(&ev.input_hash, candidate_output_hash);
                            Some(*upstream_index)
                        }
                        _ => None,
                    };
                    cand.definition_hash = new_def_hash;
                    if cand.definition_hash != ev.definition_hash
                        || cand.input_hash != ev.input_hash
                    {
                        cand.output_hash = derive_counterfactual_output_hash(
                            ev.decision_type,
                            &ev.rule_id,
                            &cand.definition_hash,
                            &cand.input_hash,
                            Some(&new_def),
                        );
                    }

                    intercept_decision_effect(barrier, &cand, Some(&pattern))?;
                    side_effects_intercepted += 1;

                    let cand_idx = candidate_decisions.len();
                    let cand_def_hash = cand.definition_hash.clone();
                    let cand_out_hash = cand.output_hash.clone();
                    candidate_decisions.push(cand);
                    baseline_to_candidate_idx.insert(idx, cand_idx);
                    causal_states.push(UpstreamCausalState::Modified {
                        upstream_index: idx,
                        upstream_rule_id: ev.rule_id.clone(),
                        candidate_output_hash: cand_out_hash.clone(),
                    });
                    per_decision.push(DecisionReplayRecord {
                        baseline_index: idx,
                        candidate_index: Some(cand_idx),
                        timestamp_ms: ev.timestamp_ms,
                        pane_id: ev.pane_id,
                        decision_type: ev.decision_type,
                        rule_id: ev.rule_id.clone(),
                        status: DecisionReplayStatus::OverriddenReplaced {
                            category,
                            override_pattern: pattern,
                        },
                        baseline_definition_hash: ev.definition_hash.clone(),
                        candidate_definition_hash: Some(cand_def_hash),
                        baseline_output_hash: ev.output_hash.clone(),
                        candidate_output_hash: Some(cand_out_hash),
                        upstream_cause_index,
                    });
                }
                LookupResult::NoOverride => {
                    let mut cand = ev.clone();
                    cand.replay_run_id.clone_from(&options.candidate_run_id);
                    cand.triggered_by = ev.triggered_by.and_then(|p| {
                        baseline_to_candidate_idx
                            .get(&(p as usize))
                            .map(|&c| c as u64)
                    });
                    cand.overrides = ev.overrides.and_then(|p| {
                        baseline_to_candidate_idx
                            .get(&(p as usize))
                            .map(|&c| c as u64)
                    });

                    match upstream_state {
                        UpstreamCausalState::Modified {
                            upstream_index,
                            upstream_rule_id,
                            candidate_output_hash,
                        } => {
                            cand.input_hash = derive_downstream_input_hash(
                                &ev.input_hash,
                                &candidate_output_hash,
                            );
                            cand.output_hash = derive_counterfactual_output_hash(
                                ev.decision_type,
                                &ev.rule_id,
                                &cand.definition_hash,
                                &cand.input_hash,
                                None,
                            );
                            intercept_decision_effect(barrier, &cand, None)?;
                            side_effects_intercepted += 1;

                            let cand_idx = candidate_decisions.len();
                            let cand_def_hash = cand.definition_hash.clone();
                            let cand_out_hash = cand.output_hash.clone();
                            candidate_decisions.push(cand);
                            baseline_to_candidate_idx.insert(idx, cand_idx);
                            causal_states.push(UpstreamCausalState::Modified {
                                upstream_index: idx,
                                upstream_rule_id: ev.rule_id.clone(),
                                candidate_output_hash: cand_out_hash.clone(),
                            });
                            per_decision.push(DecisionReplayRecord {
                                baseline_index: idx,
                                candidate_index: Some(cand_idx),
                                timestamp_ms: ev.timestamp_ms,
                                pane_id: ev.pane_id,
                                decision_type: ev.decision_type,
                                rule_id: ev.rule_id.clone(),
                                status: DecisionReplayStatus::DownstreamModified {
                                    upstream_index,
                                    upstream_rule_id,
                                },
                                baseline_definition_hash: ev.definition_hash.clone(),
                                candidate_definition_hash: Some(cand_def_hash),
                                baseline_output_hash: ev.output_hash.clone(),
                                candidate_output_hash: Some(cand_out_hash),
                                upstream_cause_index: Some(upstream_index),
                            });
                        }
                        UpstreamCausalState::Unchanged => {
                            intercept_decision_effect(barrier, &cand, None)?;
                            side_effects_intercepted += 1;

                            let cand_idx = candidate_decisions.len();
                            let cand_def_hash = cand.definition_hash.clone();
                            let cand_out_hash = cand.output_hash.clone();
                            candidate_decisions.push(cand);
                            baseline_to_candidate_idx.insert(idx, cand_idx);
                            causal_states.push(UpstreamCausalState::Unchanged);
                            per_decision.push(DecisionReplayRecord {
                                baseline_index: idx,
                                candidate_index: Some(cand_idx),
                                timestamp_ms: ev.timestamp_ms,
                                pane_id: ev.pane_id,
                                decision_type: ev.decision_type,
                                rule_id: ev.rule_id.clone(),
                                status: DecisionReplayStatus::Unchanged,
                                baseline_definition_hash: ev.definition_hash.clone(),
                                candidate_definition_hash: Some(cand_def_hash),
                                baseline_output_hash: ev.output_hash.clone(),
                                candidate_output_hash: Some(cand_out_hash),
                                upstream_cause_index: None,
                            });
                        }
                        UpstreamCausalState::Suppressed { .. }
                        | UpstreamCausalState::Indeterminate { .. } => {
                            unreachable!("handled above")
                        }
                    }
                }
            }
        }

        // 8. Identify unmatched overrides from the package.
        let mut unmatched_overrides = Vec::new();
        for o in &package.pattern_overrides {
            if !matched_overrides.contains(&("pattern".to_string(), o.rule_id.clone())) {
                unmatched_overrides.push(UnmatchedOverride {
                    category: "pattern".to_string(),
                    pattern: o.rule_id.clone(),
                    action: o.action,
                });
            }
        }
        for o in &package.workflow_overrides {
            if !matched_overrides.contains(&("workflow".to_string(), o.workflow_id.clone())) {
                unmatched_overrides.push(UnmatchedOverride {
                    category: "workflow".to_string(),
                    pattern: o.workflow_id.clone(),
                    action: o.action,
                });
            }
        }
        for o in &package.policy_overrides {
            if !matched_overrides.contains(&("policy".to_string(), o.policy_id.clone())) {
                unmatched_overrides.push(UnmatchedOverride {
                    category: "policy".to_string(),
                    pattern: o.policy_id.clone(),
                    action: o.action,
                });
            }
        }

        // 9. Enforce strict-mode fail-closed gates if configured.
        if budget_exhausted && options.fail_on_budget_exhausted {
            return Err(CounterfactualReplayError::BudgetExhausted {
                processed: evaluated_count,
                total: baseline.len(),
                limit: options.max_decisions.unwrap_or(limits.max_events as usize),
                violation: budget_violation_msg,
            });
        }
        if !truncation_reasons.is_empty() && options.fail_on_truncated_history {
            return Err(CounterfactualReplayError::TruncatedHistory {
                reasons: truncation_reasons,
            });
        }
        if !unmatched_overrides.is_empty() && options.fail_on_unmatched_override {
            return Err(CounterfactualReplayError::UnmatchedOverrides {
                overrides: unmatched_overrides,
            });
        }

        // 10. Compute graph-level DecisionDiff on evaluated baseline prefix vs candidate
        //     and enrich divergence root causes with OverrideApplied / upstream InputDivergence.
        let baseline_graph = DecisionGraph::from_decisions(&baseline[..evaluated_count]);
        let candidate_graph = DecisionGraph::from_decisions(&candidate_decisions);
        let mut diff = DecisionDiff::diff(&baseline_graph, &candidate_graph, &options.diff_config);
        for div in &mut diff.divergences {
            if let Some(ref bnode) = div.baseline_node {
                if let Some(record) = per_decision.get(bnode.node_id as usize) {
                    match &record.status {
                        DecisionReplayStatus::OverriddenReplaced {
                            override_pattern, ..
                        }
                        | DecisionReplayStatus::OverriddenDisabled {
                            override_pattern, ..
                        } => {
                            div.root_cause = RootCause::OverrideApplied {
                                rule_id: record.rule_id.clone(),
                                override_id: override_pattern.clone(),
                            };
                        }
                        DecisionReplayStatus::DownstreamModified {
                            upstream_index,
                            upstream_rule_id,
                        }
                        | DecisionReplayStatus::DownstreamSuppressed {
                            upstream_index,
                            upstream_rule_id,
                        } => {
                            div.root_cause = RootCause::InputDivergence {
                                upstream_rule_id: upstream_rule_id.clone(),
                                upstream_position: *upstream_index as u64,
                            };
                        }
                        _ => {}
                    }
                }
            }
        }

        // 11. Build aggregate summary and capture barrier side-effect entries.
        let mut summary = CounterfactualReplaySummary {
            total_baseline: baseline.len(),
            total_candidate: candidate_decisions.len(),
            evaluated: evaluated_count,
            unmatched_override_count: unmatched_overrides.len(),
            hash_mismatch_count: hash_mismatches.len(),
            truncated_history: !truncation_reasons.is_empty(),
            budget_exhausted,
            external_actions_executed: 0,
            side_effects_intercepted,
            ..Default::default()
        };
        let mut first_changed_decision = None;
        for record in &per_decision {
            match &record.status {
                DecisionReplayStatus::Unchanged => summary.unchanged += 1,
                DecisionReplayStatus::OverriddenReplaced { .. } => {
                    summary.overridden_replaced += 1;
                    first_changed_decision.get_or_insert(record.baseline_index);
                }
                DecisionReplayStatus::OverriddenDisabled { .. } => {
                    summary.overridden_disabled += 1;
                    first_changed_decision.get_or_insert(record.baseline_index);
                }
                DecisionReplayStatus::DownstreamModified { .. } => {
                    summary.downstream_modified += 1;
                    first_changed_decision.get_or_insert(record.baseline_index);
                }
                DecisionReplayStatus::DownstreamSuppressed { .. } => {
                    summary.downstream_suppressed += 1;
                    first_changed_decision.get_or_insert(record.baseline_index);
                }
                DecisionReplayStatus::SkippedBudgetExhausted => summary.skipped += 1,
                DecisionReplayStatus::Indeterminate { .. } => summary.indeterminate += 1,
            }
        }
        summary.coverage_complete = summary.skipped == 0
            && summary.indeterminate == 0
            && !summary.truncated_history
            && !summary.budget_exhausted
            && summary.hash_mismatch_count == 0
            && summary.unmatched_override_count == 0;

        let side_effects = barrier
            .log()
            .map(|log| {
                let entries = log.entries();
                entries.into_iter().skip(barrier_log_start).collect()
            })
            .unwrap_or_default();

        let source_artifact = options.source_artifact.clone().or_else(|| {
            (!package.meta.base_artifact.is_empty()).then(|| package.meta.base_artifact.clone())
        });
        let candidate_stream_hash = canonical_decision_stream_hash(&candidate_decisions);

        Ok(CounterfactualReplayResult {
            schema_version: COUNTERFACTUAL_DECISION_REPLAY_SCHEMA_VERSION.to_string(),
            package_name: package.meta.name.clone(),
            source_artifact,
            baseline_stream_hash,
            candidate_stream_hash,
            first_changed_decision,
            summary,
            per_decision,
            candidate_decisions,
            diff,
            manifest,
            substitutions: applicator.substitutions(),
            unmatched_overrides,
            hash_mismatches,
            truncation_reasons,
            limit_violations,
            side_effect_barrier_mode: barrier.mode_name().to_string(),
            side_effects,
        })
    }
}

fn decision_category_label(decision_type: DecisionType) -> &'static str {
    match decision_type {
        DecisionType::PatternMatch => "pattern",
        DecisionType::WorkflowStep => "workflow",
        DecisionType::PolicyDecision | DecisionType::PolicyEvaluation => "policy",
        DecisionType::AlertFired => "alert",
        DecisionType::OverrideApplied => "override",
        DecisionType::BarrierDecision => "barrier",
        DecisionType::NoOp => "noop",
    }
}

fn indeterminate_record(
    baseline_index: usize,
    ev: &DecisionEvent,
    reason: String,
) -> DecisionReplayRecord {
    DecisionReplayRecord {
        baseline_index,
        candidate_index: None,
        timestamp_ms: ev.timestamp_ms,
        pane_id: ev.pane_id,
        decision_type: ev.decision_type,
        rule_id: ev.rule_id.clone(),
        status: DecisionReplayStatus::Indeterminate { reason },
        baseline_definition_hash: ev.definition_hash.clone(),
        candidate_definition_hash: None,
        baseline_output_hash: ev.output_hash.clone(),
        candidate_output_hash: None,
        upstream_cause_index: None,
    }
}

fn derive_downstream_input_hash(baseline_input_hash: &str, upstream_output_hash: &str) -> String {
    let payload = format!(
        "ft.counterfactual.downstream_input.v1|{baseline_input_hash}|{upstream_output_hash}"
    );
    sha256_hex(payload.as_bytes())
}

fn derive_counterfactual_output_hash(
    decision_type: DecisionType,
    rule_id: &str,
    definition_hash: &str,
    input_hash: &str,
    override_definition: Option<&str>,
) -> String {
    let payload = format!(
        "ft.counterfactual.output.v1|{decision_type:?}|{rule_id}|{definition_hash}|{input_hash}|{}",
        override_definition.unwrap_or("")
    );
    sha256_hex(payload.as_bytes())
}

fn intercept_decision_effect(
    barrier: &dyn SideEffectBarrier,
    decision: &DecisionEvent,
    override_pattern: Option<&str>,
) -> Result<(), CounterfactualReplayError> {
    let (effect_type, action_kind) = match decision.decision_type {
        DecisionType::WorkflowStep => (EffectType::ApiCall, ActionKind::WorkflowRun),
        DecisionType::PolicyDecision | DecisionType::PolicyEvaluation => {
            (EffectType::SendKeys, ActionKind::SendText)
        }
        DecisionType::AlertFired => (EffectType::EmitNotification, ActionKind::ConnectorNotify),
        _ => (EffectType::EmitNotification, ActionKind::ReadOutput),
    };
    let mut metadata = HashMap::from([
        ("rule_id".to_string(), decision.rule_id.clone()),
        (
            "decision_type".to_string(),
            format!("{:?}", decision.decision_type),
        ),
        (
            "definition_hash".to_string(),
            decision.definition_hash.clone(),
        ),
        ("output_hash".to_string(), decision.output_hash.clone()),
    ]);
    if let Some(pat) = override_pattern {
        metadata.insert("override_pattern".to_string(), pat.to_string());
    }
    let outcome = barrier.process(&EffectRequest {
        timestamp_ms: decision.timestamp_ms,
        effect_type,
        pane_id: Some(decision.pane_id),
        payload: format!(
            "decision:{:?}:{}:{}",
            decision.decision_type, decision.rule_id, decision.output_hash
        ),
        caller: "replay_counterfactual::CounterfactualDecisionReplay".to_string(),
        action_kind,
        metadata,
    });
    if outcome.executed {
        return Err(CounterfactualReplayError::SideEffectEscaped {
            mode: barrier.mode_name().to_string(),
            summary: outcome.summary,
        });
    }
    Ok(())
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::BTreeSet;

    fn sample_toml() -> &'static str {
        r#"
[meta]
name = "test-experiment"
description = "Test override"
base_artifact = "baseline.ftreplay"
created_at = "2026-01-01T00:00:00Z"
author = "tester"

[[pattern_overrides]]
rule_id = "rate_limit_api"
action = "replace"
new_definition = "threshold = 100"

[[pattern_overrides]]
rule_id = "error_detect_timeout"
action = "disable"

[[workflow_overrides]]
workflow_id = "deploy_canary"
action = "replace"
new_steps = "step1 = 'validate'\nstep2 = 'deploy'"

[[policy_overrides]]
policy_id = "max_retries"
action = "replace"
new_rules = "retries = 5"
"#
    }

    fn minimal_toml() -> &'static str {
        r#"
[meta]
name = "empty-experiment"
"#
    }

    fn wildcard_toml() -> &'static str {
        r#"
[meta]
name = "wildcard-test"

[[pattern_overrides]]
rule_id = "rate_limit_*"
action = "disable"
"#
    }

    // ── Parsing ─────────────────────────────────────────────────────────

    #[test]
    fn parse_full_package() {
        let pkg = OverridePackageLoader::load(sample_toml()).unwrap();
        assert_eq!(pkg.meta.name, "test-experiment");
        assert_eq!(pkg.pattern_overrides.len(), 2);
        assert_eq!(pkg.workflow_overrides.len(), 1);
        assert_eq!(pkg.policy_overrides.len(), 1);
        assert_eq!(pkg.override_count(), 4);
    }

    #[test]
    fn parse_minimal_package() {
        let pkg = OverridePackageLoader::load(minimal_toml()).unwrap();
        assert!(pkg.is_empty());
        assert_eq!(pkg.override_count(), 0);
    }

    #[test]
    fn parse_only_patterns() {
        let toml = r#"
[meta]
name = "patterns-only"

[[pattern_overrides]]
rule_id = "foo"
action = "replace"
new_definition = "bar"
"#;
        let pkg = OverridePackageLoader::load(toml).unwrap();
        assert_eq!(pkg.pattern_overrides.len(), 1);
        assert!(pkg.workflow_overrides.is_empty());
        assert!(pkg.policy_overrides.is_empty());
    }

    #[test]
    fn parse_invalid_toml() {
        let result = OverridePackageLoader::load("not valid toml {{{");
        assert!(result.is_err());
        let err = result.unwrap_err();
        let is_parse = matches!(err, OverrideError::ParseError(_));
        assert!(is_parse);
    }

    // ── Conflict detection ──────────────────────────────────────────────

    #[test]
    fn conflicting_pattern_overrides() {
        let toml = r#"
[meta]
name = "conflict"

[[pattern_overrides]]
rule_id = "foo"
action = "replace"
new_definition = "bar"

[[pattern_overrides]]
rule_id = "foo"
action = "disable"
"#;
        let result = OverridePackageLoader::load(toml);
        assert!(result.is_err());
        let is_conflict = matches!(
            result.unwrap_err(),
            OverrideError::ConflictingOverrides { .. }
        );
        assert!(is_conflict);
    }

    #[test]
    fn conflicting_workflow_overrides() {
        let toml = r#"
[meta]
name = "conflict"

[[workflow_overrides]]
workflow_id = "wf1"
action = "replace"
new_steps = "step1"

[[workflow_overrides]]
workflow_id = "wf1"
action = "disable"
"#;
        let result = OverridePackageLoader::load(toml);
        assert!(result.is_err());
    }

    #[test]
    fn same_action_not_conflict() {
        let toml = r#"
[meta]
name = "no-conflict"

[[pattern_overrides]]
rule_id = "foo"
action = "replace"
new_definition = "v1"

[[pattern_overrides]]
rule_id = "foo"
action = "replace"
new_definition = "v2"
"#;
        let result = OverridePackageLoader::load(toml);
        assert!(result.is_ok());
    }

    // ── Baseline validation ─────────────────────────────────────────────

    #[test]
    fn validate_known_ids() {
        let pkg = OverridePackageLoader::load(sample_toml()).unwrap();
        let known = vec![
            "rate_limit_api".to_string(),
            "error_detect_timeout".to_string(),
            "deploy_canary".to_string(),
            "max_retries".to_string(),
        ];
        let result = OverridePackageLoader::validate_against_baseline(&pkg, &known);
        assert!(result.is_ok());
    }

    #[test]
    fn reject_unknown_rule_id() {
        let pkg = OverridePackageLoader::load(sample_toml()).unwrap();
        let known = vec!["rate_limit_api".to_string()]; // Missing others.
        let result = OverridePackageLoader::validate_against_baseline(&pkg, &known);
        assert!(result.is_err());
        let is_unknown = matches!(result.unwrap_err(), OverrideError::UnknownRuleId(_));
        assert!(is_unknown);
    }

    #[test]
    fn add_action_skips_unknown_check() {
        let toml = r#"
[meta]
name = "add-test"

[[pattern_overrides]]
rule_id = "new_rule"
action = "add"
new_definition = "threshold = 50"
"#;
        let pkg = OverridePackageLoader::load(toml).unwrap();
        let result = OverridePackageLoader::validate_against_baseline(&pkg, &[]);
        assert!(result.is_ok());
    }

    // ── Wildcard matching ───────────────────────────────────────────────

    #[test]
    fn wildcard_suffix() {
        assert!(wildcard_matches("rate_limit_*", "rate_limit_api"));
        assert!(wildcard_matches("rate_limit_*", "rate_limit_db"));
        assert!(!wildcard_matches("rate_limit_*", "error_detect"));
    }

    #[test]
    fn wildcard_prefix() {
        assert!(wildcard_matches("*_timeout", "api_timeout"));
        assert!(wildcard_matches("*_timeout", "db_timeout"));
        assert!(!wildcard_matches("*_timeout", "timeout_api"));
    }

    #[test]
    fn wildcard_contains() {
        assert!(wildcard_matches("*error*", "my_error_handler"));
        assert!(wildcard_matches("*error*", "error"));
        assert!(!wildcard_matches("*error*", "errthing"));
    }

    #[test]
    fn wildcard_star_only() {
        assert!(wildcard_matches("*", "anything"));
        assert!(wildcard_matches("*", ""));
    }

    #[test]
    fn wildcard_exact() {
        assert!(wildcard_matches("exact", "exact"));
        assert!(!wildcard_matches("exact", "not_exact"));
    }

    #[test]
    fn wildcard_validates_against_baseline() {
        let pkg = OverridePackageLoader::load(wildcard_toml()).unwrap();
        let known = vec![
            "rate_limit_api".to_string(),
            "rate_limit_db".to_string(),
            "error_detect".to_string(),
        ];
        let result = OverridePackageLoader::validate_against_baseline(&pkg, &known);
        assert!(result.is_ok());
    }

    #[test]
    fn wildcard_no_match_rejects() {
        let toml = r#"
[meta]
name = "no-match"

[[pattern_overrides]]
rule_id = "nonexistent_*"
action = "disable"
"#;
        let pkg = OverridePackageLoader::load(toml).unwrap();
        let known = vec!["rate_limit_api".to_string()];
        let result = OverridePackageLoader::validate_against_baseline(&pkg, &known);
        assert!(result.is_err());
    }

    // ── Definition hashing ──────────────────────────────────────────────

    #[test]
    fn hash_deterministic() {
        let h1 = definition_hash("threshold = 100");
        let h2 = definition_hash("threshold = 100");
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 16); // 64-bit FNV-1a = 16 hex chars.
    }

    #[test]
    fn hash_differs_for_different_input() {
        let h1 = definition_hash("threshold = 100");
        let h2 = definition_hash("threshold = 200");
        assert_ne!(h1, h2);
    }

    #[test]
    fn loader_computes_hash() {
        let pkg = OverridePackageLoader::load(sample_toml()).unwrap();
        let first = &pkg.pattern_overrides[0];
        assert!(first.definition_hash.is_some());
        let expected = definition_hash("threshold = 100");
        assert_eq!(first.definition_hash.as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn hash_mismatch_rejected() {
        let toml = r#"
[meta]
name = "mismatch"

[[pattern_overrides]]
rule_id = "foo"
action = "replace"
new_definition = "bar"
definition_hash = "0000000000000000"
"#;
        let result = OverridePackageLoader::load(toml);
        assert!(result.is_err());
        let is_mismatch = matches!(result.unwrap_err(), OverrideError::HashMismatch { .. });
        assert!(is_mismatch);
    }

    // ── OverrideManifest ────────────────────────────────────────────────

    #[test]
    fn manifest_build() {
        let pkg = OverridePackageLoader::load(sample_toml()).unwrap();
        let mut baseline = BTreeMap::new();
        baseline.insert("rate_limit_api".to_string(), "orig_hash_1".to_string());
        baseline.insert(
            "error_detect_timeout".to_string(),
            "orig_hash_2".to_string(),
        );
        baseline.insert("deploy_canary".to_string(), "orig_hash_3".to_string());
        baseline.insert("max_retries".to_string(), "orig_hash_4".to_string());

        let manifest = OverrideManifest::build(&pkg, &baseline);
        assert_eq!(manifest.package_name, "test-experiment");
        assert_eq!(manifest.entries.len(), 4);
    }

    #[test]
    fn manifest_wildcard_expands() {
        let pkg = OverridePackageLoader::load(wildcard_toml()).unwrap();
        let mut baseline = BTreeMap::new();
        baseline.insert("rate_limit_api".to_string(), "h1".to_string());
        baseline.insert("rate_limit_db".to_string(), "h2".to_string());
        baseline.insert("error_detect".to_string(), "h3".to_string());

        let manifest = OverrideManifest::build(&pkg, &baseline);
        // Should expand rate_limit_* to two entries.
        assert_eq!(manifest.entries.len(), 2);
        assert!(
            manifest
                .entries
                .iter()
                .all(|e| e.action == OverrideAction::Disable)
        );
    }

    #[test]
    fn manifest_add_creates_entry() {
        let toml = r#"
[meta]
name = "add"

[[pattern_overrides]]
rule_id = "new_rule"
action = "add"
new_definition = "def"
"#;
        let pkg = OverridePackageLoader::load(toml).unwrap();
        let manifest = OverrideManifest::build(&pkg, &BTreeMap::new());
        assert_eq!(manifest.entries.len(), 1);
        assert!(manifest.entries[0].original_hash.is_none());
        assert!(manifest.entries[0].override_hash.is_some());
    }

    // ── OverrideApplicator ──────────────────────────────────────────────

    #[test]
    fn applicator_exact_replace() {
        let pkg = OverridePackageLoader::load(sample_toml()).unwrap();
        let app = OverrideApplicator::new(&pkg);
        let result = app.lookup_pattern("rate_limit_api", Some("orig"));
        assert_eq!(result, LookupResult::Replace("threshold = 100".to_string()));
        assert_eq!(app.substitution_count(), 1);
    }

    #[test]
    fn applicator_exact_disable() {
        let pkg = OverridePackageLoader::load(sample_toml()).unwrap();
        let app = OverrideApplicator::new(&pkg);
        let result = app.lookup_pattern("error_detect_timeout", None);
        assert_eq!(result, LookupResult::Disabled);
    }

    #[test]
    fn applicator_no_override() {
        let pkg = OverridePackageLoader::load(sample_toml()).unwrap();
        let app = OverrideApplicator::new(&pkg);
        let result = app.lookup_pattern("nonexistent_rule", None);
        assert_eq!(result, LookupResult::NoOverride);
        assert_eq!(app.substitution_count(), 0);
    }

    #[test]
    fn applicator_wildcard_match() {
        let pkg = OverridePackageLoader::load(wildcard_toml()).unwrap();
        let app = OverrideApplicator::new(&pkg);
        let r1 = app.lookup_pattern("rate_limit_api", None);
        assert_eq!(r1, LookupResult::Disabled);
        let r2 = app.lookup_pattern("rate_limit_db", None);
        assert_eq!(r2, LookupResult::Disabled);
        let r3 = app.lookup_pattern("error_detect", None);
        assert_eq!(r3, LookupResult::NoOverride);
        assert_eq!(app.substitution_count(), 2);
    }

    #[test]
    fn applicator_workflow_lookup() {
        let pkg = OverridePackageLoader::load(sample_toml()).unwrap();
        let app = OverrideApplicator::new(&pkg);
        let result = app.lookup_workflow("deploy_canary", None);
        let is_replace = matches!(result, LookupResult::Replace(_));
        assert!(is_replace);
    }

    #[test]
    fn applicator_policy_lookup() {
        let pkg = OverridePackageLoader::load(sample_toml()).unwrap();
        let app = OverrideApplicator::new(&pkg);
        let result = app.lookup_policy("max_retries", None);
        let is_replace = matches!(result, LookupResult::Replace(_));
        assert!(is_replace);
    }

    #[test]
    fn applicator_records_substitution() {
        let pkg = OverridePackageLoader::load(sample_toml()).unwrap();
        let app = OverrideApplicator::new(&pkg);
        app.lookup_pattern("rate_limit_api", Some("orig_h"));
        let subs = app.substitutions();
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].item_id, "rate_limit_api");
        assert_eq!(subs[0].category, "pattern");
        assert_eq!(subs[0].action, OverrideAction::Replace);
        assert_eq!(subs[0].original_hash.as_deref(), Some("orig_h"));
    }

    #[test]
    fn applicator_recovers_after_poisoned_inner_lock() {
        let pkg = OverridePackageLoader::load(sample_toml()).unwrap();
        let app = OverrideApplicator::new(&pkg);

        std::thread::scope(|scope| {
            let poisoner = scope.spawn(|| {
                let _guard = app.inner.lock().unwrap();
                panic!("poison override applicator");
            });
            assert!(poisoner.join().is_err());
        });

        assert!(app.inner.is_poisoned());
        let result = app.lookup_pattern("rate_limit_api", Some("orig_h"));
        assert_eq!(result, LookupResult::Replace("threshold = 100".to_string()));
        assert_eq!(app.substitution_count(), 1);
        let substitutions = app.substitutions();
        assert_eq!(substitutions[0].item_id, "rate_limit_api");
        assert_eq!(substitutions[0].original_hash.as_deref(), Some("orig_h"));
    }

    // ── Serde roundtrips ────────────────────────────────────────────────

    #[test]
    fn override_action_serde() {
        for action in [
            OverrideAction::Replace,
            OverrideAction::Disable,
            OverrideAction::Add,
        ] {
            let json = serde_json::to_string(&action).unwrap();
            let restored: OverrideAction = serde_json::from_str(&json).unwrap();
            assert_eq!(restored, action);
        }
    }

    #[test]
    fn override_package_json_roundtrip() {
        let pkg = OverridePackageLoader::load(sample_toml()).unwrap();
        let json = serde_json::to_string(&pkg).unwrap();
        let restored: OverridePackage = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.meta.name, pkg.meta.name);
        assert_eq!(restored.override_count(), pkg.override_count());
    }

    #[test]
    fn override_error_display() {
        let err = OverrideError::UnknownRuleId("foo".into());
        assert!(err.to_string().contains("foo"));
    }

    #[test]
    fn manifest_serde_roundtrip() {
        let pkg = OverridePackageLoader::load(sample_toml()).unwrap();
        let mut baseline = BTreeMap::new();
        baseline.insert("rate_limit_api".to_string(), "h1".to_string());
        baseline.insert("error_detect_timeout".to_string(), "h2".to_string());
        baseline.insert("deploy_canary".to_string(), "h3".to_string());
        baseline.insert("max_retries".to_string(), "h4".to_string());
        let manifest = OverrideManifest::build(&pkg, &baseline);
        let json = serde_json::to_string(&manifest).unwrap();
        let restored: OverrideManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.entries.len(), manifest.entries.len());
    }

    #[test]
    fn substitution_record_serde() {
        let rec = SubstitutionRecord {
            item_id: "foo".into(),
            category: "pattern".into(),
            action: OverrideAction::Replace,
            original_hash: Some("h1".into()),
            override_hash: Some("h2".into()),
        };
        let json = serde_json::to_string(&rec).unwrap();
        let restored: SubstitutionRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.item_id, "foo");
    }

    #[test]
    fn all_ids_collects_everything() {
        let pkg = OverridePackageLoader::load(sample_toml()).unwrap();
        let ids = pkg.all_ids();
        assert_eq!(ids.len(), 4);
        assert!(ids.contains(&"rate_limit_api".to_string()));
        assert!(ids.contains(&"deploy_canary".to_string()));
    }

    fn resource_override_toml() -> &'static str {
        r#"
[meta]
schema_version = "ft.resource_control_override.v1"
name = "resource-candidate"
description = "tighten queue pressure while raising hot memory budget"
base_trace = "baseline.fttrace"
created_at = "2026-05-06T00:00:00Z"
author = "SilverHarbor"

[[overrides]]
knob_id = "admission.max_queue_utilization"
domain = "admission"
value = "0.82"
reason = "degrade before p99 latency spikes"

[[overrides]]
knob_id = "memory.hot_resident_budget_bytes"
domain = "memory_tier"
value = "268435456"
reason = "give hot scrollback more room during replay"

[[overrides]]
knob_id = "autotune.enabled"
domain = "auto_tune"
action = "disable"
reason = "hold auto-tune constant for baseline comparison"
"#
    }

    fn sectioned_resource_override_toml() -> &'static str {
        r#"
[meta]
schema_version = "ft.resource_control_override.v1"
name = "sectioned-resource-candidate"

[[admission]]
knob_id = "admission.max_pending_items"
domain = "admission"
value = "2048"
reason = "bound queue growth"

[[qos]]
knob_id = "qos.interactive_weight"
domain = "qos"
value = "2.5"
reason = "favor live panes"

[[topology]]
knob_id = "topology.locality_spread_factor"
domain = "topology"
value = "0.75"
reason = "spread pressure across hosts"

[[memory_tier]]
knob_id = "memory.search_cache_budget_bytes"
domain = "memory_tier"
value = "134217728"
reason = "cap search cache footprint"

[[auto_tune]]
knob_id = "autotune.exploration_budget_percent"
domain = "auto_tune"
value = "5.0"
reason = "limit replay candidate exploration"
"#
    }

    const RESOURCE_TEST_KNOBS: [(&str, &str, &str); 5] = [
        ("admission.max_queue_utilization", "admission", "0.80"),
        ("qos.interactive_weight", "qos", "1.5"),
        ("topology.max_migrations_per_epoch", "topology", "12"),
        (
            "memory.hot_resident_budget_bytes",
            "memory_tier",
            "67108864",
        ),
        ("autotune.enabled", "auto_tune", "true"),
    ];

    fn resource_override_toml_from_indices(indices: &[usize]) -> String {
        let mut toml = String::from(
            r#"
[meta]
name = "generated-resource-candidate"
"#,
        );
        for index in indices {
            let (knob_id, domain, value) = RESOURCE_TEST_KNOBS[*index];
            toml.push_str(&format!(
                r#"
[[overrides]]
knob_id = "{knob_id}"
domain = "{domain}"
value = "{value}"
reason = "generated"
"#
            ));
        }
        toml
    }

    // ── Resource-control override packages ─────────────────────────────

    #[test]
    fn resource_override_package_parses_and_hashes() {
        let pkg = ResourceControlOverrideLoader::load(resource_override_toml()).unwrap();
        assert_eq!(pkg.meta.name, "resource-candidate");
        assert_eq!(pkg.override_count(), 3);
        assert!(
            pkg.overrides
                .iter()
                .all(|override_| override_.value_hash.is_some())
        );
        let ids = pkg.knob_ids();
        assert_eq!(
            ids,
            vec![
                "admission.max_queue_utilization".to_string(),
                "autotune.enabled".to_string(),
                "memory.hot_resident_budget_bytes".to_string(),
            ]
        );
    }

    #[test]
    fn resource_override_sectioned_package_covers_domains() {
        let pkg = ResourceControlOverrideLoader::load(sectioned_resource_override_toml()).unwrap();
        assert_eq!(pkg.override_count(), 5);
        assert_eq!(pkg.admission.len(), 1);
        assert_eq!(pkg.qos.len(), 1);
        assert_eq!(pkg.topology.len(), 1);
        assert_eq!(pkg.memory_tier.len(), 1);
        assert_eq!(pkg.auto_tune.len(), 1);
        assert_eq!(
            pkg.knob_ids(),
            vec![
                "admission.max_pending_items".to_string(),
                "autotune.exploration_budget_percent".to_string(),
                "memory.search_cache_budget_bytes".to_string(),
                "qos.interactive_weight".to_string(),
                "topology.locality_spread_factor".to_string(),
            ]
        );
    }

    #[test]
    fn resource_override_rejects_section_domain_mismatch() {
        let toml = r#"
[meta]
name = "bad-section"

[[memory_tier]]
knob_id = "memory.hot_resident_budget_bytes"
domain = "admission"
value = "268435456"
"#;
        let error = ResourceControlOverrideLoader::load(toml).unwrap_err();
        assert!(matches!(
            error,
            ResourceOverrideError::DomainMismatch { .. }
        ));
    }

    #[test]
    fn resource_override_rejects_unknown_knob() {
        let toml = r#"
[meta]
name = "unknown"

[[overrides]]
knob_id = "scheduler.mystery_knob"
domain = "admission"
value = "1"
"#;
        let error = ResourceControlOverrideLoader::load(toml).unwrap_err();
        assert!(matches!(error, ResourceOverrideError::UnknownKnob(_)));
    }

    #[test]
    fn resource_override_rejects_wildcard_knob() {
        let toml = r#"
[meta]
name = "wildcard"

[[overrides]]
knob_id = "admission.*"
domain = "admission"
value = "0.5"
"#;
        let error = ResourceControlOverrideLoader::load(toml).unwrap_err();
        assert!(matches!(error, ResourceOverrideError::UnsafeWildcard(_)));
    }

    #[test]
    fn resource_override_rejects_domain_mismatch() {
        let toml = r#"
[meta]
name = "domain-mismatch"

[[overrides]]
knob_id = "memory.hot_resident_budget_bytes"
domain = "admission"
value = "268435456"
"#;
        let error = ResourceControlOverrideLoader::load(toml).unwrap_err();
        assert!(matches!(
            error,
            ResourceOverrideError::DomainMismatch { .. }
        ));
    }

    #[test]
    fn resource_override_rejects_out_of_range_value() {
        let toml = r#"
[meta]
name = "out-of-range"

[[overrides]]
knob_id = "admission.max_queue_utilization"
domain = "admission"
value = "1.5"
"#;
        let error = ResourceControlOverrideLoader::load(toml).unwrap_err();
        assert!(matches!(
            error,
            ResourceOverrideError::ValueOutOfRange { .. }
        ));
    }

    #[test]
    fn resource_override_rejects_bad_value_type() {
        let toml = r#"
[meta]
name = "bad-type"

[[overrides]]
knob_id = "autotune.enabled"
domain = "auto_tune"
value = "sometimes"
"#;
        let error = ResourceControlOverrideLoader::load(toml).unwrap_err();
        assert!(matches!(
            error,
            ResourceOverrideError::ValueTypeMismatch { .. }
        ));
    }

    #[test]
    fn resource_override_rejects_duplicate_knob() {
        let toml = r#"
[meta]
name = "duplicate"

[[overrides]]
knob_id = "qos.interactive_weight"
domain = "qos"
value = "2.0"

[[overrides]]
knob_id = "qos.interactive_weight"
domain = "qos"
value = "3.0"
"#;
        let error = ResourceControlOverrideLoader::load(toml).unwrap_err();
        assert!(matches!(
            error,
            ResourceOverrideError::ConflictingKnobOverrides(_)
        ));
    }

    #[test]
    fn resource_override_rejects_disable_when_not_allowed() {
        let toml = r#"
[meta]
name = "unsafe-disable"

[[overrides]]
knob_id = "admission.max_pending_items"
domain = "admission"
action = "disable"
"#;
        let error = ResourceControlOverrideLoader::load(toml).unwrap_err();
        assert!(matches!(error, ResourceOverrideError::DisableNotAllowed(_)));
    }

    #[test]
    fn resource_override_allows_reset_without_value() {
        let toml = r#"
[meta]
name = "reset"

[[overrides]]
knob_id = "topology.max_migrations_per_epoch"
domain = "topology"
action = "reset_to_default"
"#;
        let pkg = ResourceControlOverrideLoader::load(toml).unwrap();
        assert_eq!(pkg.override_count(), 1);
        assert_eq!(
            pkg.overrides[0].action,
            ResourceOverrideAction::ResetToDefault
        );
        assert!(pkg.overrides[0].value_hash.is_some());
    }

    #[test]
    fn resource_override_hash_mismatch_rejected() {
        let toml = r#"
[meta]
name = "hash-mismatch"

[[overrides]]
knob_id = "qos.bulk_search_weight"
domain = "qos"
value = "2.0"
value_hash = "0000000000000000"
"#;
        let error = ResourceControlOverrideLoader::load(toml).unwrap_err();
        assert!(matches!(error, ResourceOverrideError::HashMismatch { .. }));
    }

    #[test]
    fn resource_manifest_is_deterministic_and_sorted() {
        let pkg = ResourceControlOverrideLoader::load(resource_override_toml()).unwrap();
        let mut baseline = BTreeMap::new();
        baseline.insert(
            "memory.hot_resident_budget_bytes".to_string(),
            "baseline-memory".to_string(),
        );
        baseline.insert(
            "admission.max_queue_utilization".to_string(),
            "baseline-admission".to_string(),
        );

        let manifest = ResourceControlOverrideManifest::build(&pkg, &baseline);
        assert_eq!(
            manifest.schema_version,
            RESOURCE_CONTROL_OVERRIDE_SCHEMA_VERSION
        );
        assert_eq!(manifest.entries.len(), 3);
        assert_eq!(
            manifest
                .entries
                .iter()
                .map(|entry| entry.knob_id.as_str())
                .collect::<Vec<_>>(),
            vec![
                "admission.max_queue_utilization",
                "autotune.enabled",
                "memory.hot_resident_budget_bytes",
            ]
        );
        assert_eq!(
            manifest.entries[0].baseline_hash.as_deref(),
            Some("baseline-admission")
        );
        assert!(manifest.entries[1].baseline_hash.is_none());
    }

    #[test]
    fn resource_manifest_serde_roundtrip() {
        let pkg = ResourceControlOverrideLoader::load(resource_override_toml()).unwrap();
        let manifest = ResourceControlOverrideManifest::build(&pkg, &BTreeMap::new());
        let json = serde_json::to_string(&manifest).unwrap();
        let restored: ResourceControlOverrideManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, manifest);
    }

    proptest! {
        #[test]
        fn resource_manifest_order_is_deterministic_for_any_input_order(
            raw_indices in proptest::collection::vec(0usize..RESOURCE_TEST_KNOBS.len(), 1..32)
        ) {
            let mut seen = BTreeSet::new();
            let unique = raw_indices
                .into_iter()
                .filter(|index| seen.insert(*index))
                .collect::<Vec<_>>();
            let toml = resource_override_toml_from_indices(&unique);
            let pkg = ResourceControlOverrideLoader::load(&toml).unwrap();
            let manifest = ResourceControlOverrideManifest::build(&pkg, &BTreeMap::new());
            let ids = manifest
                .entries
                .iter()
                .map(|entry| entry.knob_id.as_str())
                .collect::<Vec<_>>();
            let mut sorted = ids.clone();
            sorted.sort_unstable();
            sorted.dedup();

            prop_assert_eq!(ids, sorted);
        }

        #[test]
        fn resource_duplicate_knobs_fail_closed(knob_index in 0usize..RESOURCE_TEST_KNOBS.len()) {
            let toml = resource_override_toml_from_indices(&[knob_index, knob_index]);
            let error = ResourceControlOverrideLoader::load(&toml).unwrap_err();
            prop_assert!(matches!(
                error,
                ResourceOverrideError::ConflictingKnobOverrides(_)
            ));
        }
    }
}
