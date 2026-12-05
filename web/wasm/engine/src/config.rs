//! The two `frankenterm_core::config` types `patterns.rs` imports.
//!
//! Field-for-field copies of `PatternsConfig` and `PackOverride` from
//! crates/frankenterm-core/src/config.rs (the "Patterns Config" section): the
//! same fields, the same `Default` (five builtin packs, `quick_reject_enabled:
//! false`, `user_packs_enabled: true`), the same serde shape, and the same
//! rejection of the retired `pack_overrides.<pack>.extra` key. The rest of
//! frankenterm-core's config tree is not needed by the engine.
//!
//! `resolved_user_packs_dir` keeps the real precedence (explicit dir with `~`
//! expansion, else `<config dir>/patterns`); the home directory comes from
//! `$HOME` instead of the `dirs` crate. The site engine turns user packs off,
//! so this path is only reached if a caller turns them back on.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Pattern detection configuration
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PatternsConfig {
    /// Enabled pattern packs (order matters for overrides)
    /// Format: `builtin:<name>` or `file:<path>`
    pub packs: Vec<String>,

    /// Per-pack configuration overrides
    /// Key: pack name, Value: pack-specific settings
    pub pack_overrides: HashMap<String, PackOverride>,

    /// Enable quick-reject optimization (memchr-based pre-filtering)
    pub quick_reject_enabled: bool,

    /// Enable auto-discovery of user pattern packs from config directory.
    pub user_packs_enabled: bool,

    /// Override user patterns directory (default: ~/.config/wa/patterns/).
    pub user_packs_dir: Option<String>,
}

impl Default for PatternsConfig {
    fn default() -> Self {
        Self {
            packs: vec![
                "builtin:core".to_string(),
                "builtin:codex".to_string(),
                "builtin:claude_code".to_string(),
                "builtin:gemini".to_string(),
                "builtin:wezterm".to_string(),
            ],
            pack_overrides: HashMap::new(),
            // ft-ui1xn (round-9): production default is OFF; a Bloom filter has no
            // false negatives, so this never changes detection output.
            quick_reject_enabled: false,
            user_packs_enabled: true,
            user_packs_dir: None,
        }
    }
}

impl PatternsConfig {
    /// Resolve the user patterns directory.
    pub fn resolved_user_packs_dir(&self) -> Option<PathBuf> {
        if let Some(ref explicit) = self.user_packs_dir {
            return Some(expand_tilde(explicit));
        }
        dirs_config_path().map(|d| d.join("patterns"))
    }
}

/// Per-pack configuration override
#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct PackOverride {
    /// Disable specific rules by ID
    pub disabled_rules: Vec<String>,

    /// Override severity for specific rules
    pub severity_overrides: HashMap<String, String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PackOverrideWire {
    disabled_rules: Vec<String>,
    severity_overrides: HashMap<String, String>,
    #[serde(default, deserialize_with = "reject_retired_pack_override_extra")]
    extra: (),
}

fn reject_retired_pack_override_extra<'de, D>(deserializer: D) -> Result<(), D::Error>
where
    D: serde::Deserializer<'de>,
{
    let _ignored = serde::de::IgnoredAny::deserialize(deserializer)?;
    Err(serde::de::Error::custom(
        "patterns.pack_overrides.<pack>.extra was removed (ft-mgy5t2.17 / ft-l3m07); delete it because pack overrides apply only disabled_rules and severity_overrides",
    ))
}

impl<'de> Deserialize<'de> for PackOverride {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let PackOverrideWire {
            disabled_rules,
            severity_overrides,
            extra: (),
        } = PackOverrideWire::deserialize(deserializer)?;
        Ok(Self {
            disabled_rules,
            severity_overrides,
        })
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

fn dirs_config_path() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        home_dir().map(|h| h.join("Library").join("Application Support").join("ft"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::env::var("XDG_CONFIG_HOME")
            .ok()
            .map(PathBuf::from)
            .or_else(|| home_dir().map(|h| h.join(".config")))
            .map(|p| p.join("ft"))
    }
}

/// Expand ~ to home directory
fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        return home_dir().unwrap_or_else(|| PathBuf::from(path));
    }
    if let Some(suffix) = path.strip_prefix("~/") {
        if let Some(home) = home_dir() {
            return home.join(suffix);
        }
    }
    PathBuf::from(path)
}
