//! Setup automation for FrankenTerm
//!
//! Provides idempotent patching of WezTerm configuration files and shell rc files
//! to enable FrankenTerm's user-var forwarding lane and OSC 133 prompt markers.
//!
//! # Architecture (v0.2.0+)
//!
//! The WezTerm integration uses a polling-based architecture:
//! - **Pane metadata**: Obtained via `wezterm cli list` only when needed
//! - **Alt-screen detection**: Via escape sequence parsing (see `screen_state.rs`)
//! - **User-var signaling**: Via Lua `user-var-changed` hook (still active)
//!
//! The Lua `update-status` hook was removed in v0.2.0 due to performance issues
//! (it fired at ~60Hz, causing continuous Lua interpreter invocations and IPC overhead).
//!
//! # Markers
//!
//! Managed blocks are identified by `FT-BEGIN` and `FT-END` markers.
//! The comment style adapts to the file type:
//! - Lua: `-- FT-BEGIN` / `-- FT-END`
//! - Shell: `# FT-BEGIN` / `# FT-END`

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::Utc;

use crate::{Error, Result};

/// Marker for the start of ft-managed block (Lua style)
const FT_BEGIN_MARKER: &str = "-- FT-BEGIN (do not edit this block)";

/// Marker for the end of ft-managed block (Lua style)
const FT_END_MARKER: &str = "-- FT-END";

/// Marker for the start of ft-managed block (Shell style)
const FT_BEGIN_MARKER_SHELL: &str = "# FT-BEGIN (do not edit this block)";

/// Marker for the end of ft-managed block (Shell style)
const FT_END_MARKER_SHELL: &str = "# FT-END";

/// The Lua snippet for user-var forwarding
///
/// This snippet forwards ft-prefixed user-var events to the ft daemon.
/// See PLAN Appendix E.1 for the specification.
const USERVAR_FORWARDING_LUA: &str = r"-- Forward user-var events to ft daemon
wezterm.on('user-var-changed', function(window, pane, name, value)
  if name:match('^ft%-') then
    wezterm.background_child_process {
      'ft', 'event', '--from-uservar',
      '--pane', tostring(pane:pane_id()),
      '--name', name,
      '--value', value
    }
  end
end)";

const DEFAULT_WEZTERM_FONT_FAMILIES: &[&str] = &[
    "Pragmasevka NF",
    "Pragmasevka Nerd Font",
    "JetBrainsMono Nerd Font",
    "Symbols Nerd Font Mono",
];

// NOTE: STATUS_UPDATE_LUA was removed in v0.2.0 to eliminate Lua performance bottleneck.
// The update-status event fires at ~60Hz, causing significant WezTerm slowdown.
// Alt-screen detection is now handled via escape sequence parsing (see screen_state.rs).
// Pane metadata (title, dimensions, cursor) is obtained via `wezterm cli list`.

// =============================================================================
// Shell Integration: OSC 133 Prompt Markers
// =============================================================================

/// Supported shell types for integration
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellType {
    /// Bash shell
    Bash,
    /// Zsh shell
    Zsh,
    /// Fish shell
    Fish,
}

impl ShellType {
    /// Detect shell type from environment
    #[must_use]
    pub fn detect() -> Option<Self> {
        std::env::var("SHELL")
            .ok()
            .and_then(|s| Self::from_path(&s))
    }

    /// Parse shell type from a path (e.g., "/bin/bash")
    #[must_use]
    pub fn from_path(path: &str) -> Option<Self> {
        let name = path.rsplit('/').next()?;
        Self::from_name(name)
    }

    /// Parse shell type from name
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_lowercase().as_str() {
            "bash" => Some(Self::Bash),
            "zsh" => Some(Self::Zsh),
            "fish" => Some(Self::Fish),
            _ => None,
        }
    }

    /// Get the rc file path for this shell
    #[must_use]
    pub fn rc_file_path(&self) -> Option<PathBuf> {
        self.rc_file_path_in(
            dirs::home_dir().as_deref(),
            std::env::var_os("ZDOTDIR").as_deref().map(Path::new),
            std::env::var_os("XDG_CONFIG_HOME").as_deref().map(Path::new),
        )
    }

    fn rc_file_path_in(
        &self,
        home: Option<&Path>,
        zdotdir: Option<&Path>,
        xdg_config_home: Option<&Path>,
    ) -> Option<PathBuf> {
        match self {
            Self::Bash => Some(home?.join(".bashrc")),
            Self::Zsh => {
                // An explicitly empty ZDOTDIR points zsh at /.zshrc. Require
                // an explicit --rc-path to manage that machine-wide location.
                let dir = zdotdir
                    .or(home)
                    .filter(|dir| !dir.as_os_str().is_empty())?;
                Some(dir.join(".zshrc"))
            }
            Self::Fish => {
                let dir = xdg_config_home
                    .filter(|dir| !dir.as_os_str().is_empty())
                    .map(Path::to_owned)
                    .or_else(|| home.map(|home| home.join(".config")))?;
                Some(dir.join("fish/config.fish"))
            }
        }
    }

    /// Get the display name for this shell
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Fish => "fish",
        }
    }
}

/// OSC 133 integration snippet for Bash
///
/// Emits markers at prompt start (A), input/output boundary (B/C), command end
/// (D with exit code), and current working directory (OSC 7).
const BASH_OSC133_SNIPPET: &str = concat!(
    include_str!("shell_integration/osc7.sh"),
    include_str!("shell_integration/prompt.bash")
);

/// OSC 133 integration snippet for Zsh
const ZSH_OSC133_SNIPPET: &str = concat!(
    include_str!("shell_integration/osc7.sh"),
    include_str!("shell_integration/prompt.zsh")
);

/// OSC 133 integration snippet for Fish
const FISH_OSC133_SNIPPET: &str = include_str!("shell_integration/prompt.fish");

impl ShellType {
    /// Get the OSC 133 snippet for this shell
    #[must_use]
    pub const fn osc133_snippet(&self) -> &'static str {
        match self {
            Self::Bash => BASH_OSC133_SNIPPET,
            Self::Zsh => ZSH_OSC133_SNIPPET,
            Self::Fish => FISH_OSC133_SNIPPET,
        }
    }
}

fn find_unique_ft_marker(
    content: &str,
    marker: &str,
    config_kind: &str,
    marker_kind: &str,
) -> Result<Option<usize>> {
    let mut matches = content.match_indices(marker);
    let first = matches.next().map(|(idx, _)| idx);
    if matches.next().is_some() {
        return Err(Error::SetupError(format!(
            "{config_kind} contains multiple FT {marker_kind} markers"
        )));
    }
    Ok(first)
}

fn validated_ft_block_bounds(
    content: &str,
    begin_marker: &str,
    end_marker: &str,
    config_kind: &str,
) -> Result<Option<(usize, usize)>> {
    let begin_idx = find_unique_ft_marker(content, begin_marker, config_kind, "begin")?;
    let end_marker_start = find_unique_ft_marker(content, end_marker, config_kind, "end")?;

    match (begin_idx, end_marker_start) {
        (None, None) => Ok(None),
        (Some(_), None) => Err(Error::SetupError(format!(
            "{config_kind} contains FT begin marker without FT end marker"
        ))),
        (None, Some(_)) => Err(Error::SetupError(format!(
            "{config_kind} contains FT end marker without FT begin marker"
        ))),
        (Some(begin_idx), Some(end_marker_start)) => {
            if end_marker_start <= begin_idx {
                return Err(Error::SetupError(format!(
                    "{config_kind} contains FT markers out of order"
                )));
            }

            let end_idx = content[end_marker_start..]
                .find('\n')
                .map_or(content.len(), |i| end_marker_start + i + 1);
            Ok(Some((begin_idx, end_idx)))
        }
    }
}

/// Check if the shell ft-managed block is already present
#[must_use]
pub fn has_shell_ft_block(content: &str) -> bool {
    validated_shell_ft_block_bounds(content)
        .map(|bounds| bounds.is_some())
        .unwrap_or(false)
}

fn validated_shell_ft_block_bounds(content: &str) -> Result<Option<(usize, usize)>> {
    let bounds = validated_ft_block_bounds(
        content,
        FT_BEGIN_MARKER_SHELL,
        FT_END_MARKER_SHELL,
        "Shell config",
    )?;
    if let Some((start, end)) = bounds {
        let block = &content[start..end];
        if (start > 0 && !content[..start].ends_with('\n'))
            || block.lines().next() != Some(FT_BEGIN_MARKER_SHELL)
            || block.lines().last() != Some(FT_END_MARKER_SHELL)
        {
            return Err(Error::SetupError(
                "Shell config contains FT markers outside standalone comment lines".to_string(),
            ));
        }
    }
    Ok(bounds)
}

fn current_shell_block(content: &str, bounds: Option<(usize, usize)>, expected: &str) -> bool {
    bounds.is_some_and(|(start, end)| content[start..end].trim_end_matches('\n') == expected)
}

/// Whether the managed block contains this version's integration for the selected shell.
pub fn shell_ft_block_is_current(content: &str, shell: ShellType) -> Result<bool> {
    Ok(current_shell_block(
        content,
        validated_shell_ft_block_bounds(content)?,
        &create_shell_ft_block(shell),
    ))
}

/// Create the full ft-managed block for shell rc files
fn create_shell_ft_block(shell: ShellType) -> String {
    format!(
        "{}\n{}\n{}",
        FT_BEGIN_MARKER_SHELL,
        shell.osc133_snippet(),
        FT_END_MARKER_SHELL
    )
}

/// Locate the shell rc file for the given shell type
pub fn locate_shell_rc(shell: ShellType) -> Result<PathBuf> {
    shell.rc_file_path().ok_or_else(|| {
        Error::SetupError(format!(
            "Could not determine the {} startup file. Specify --rc-path explicitly.",
            shell.name()
        ))
    })
}

/// Idempotently patch a shell rc file with OSC 133 markers
///
/// # Behavior
///
/// - Leaves current integration unchanged and replaces an outdated managed block in place
/// - If the block is missing, creates a backup and appends the block
/// - Creates the rc file if it doesn't exist
///
/// # Errors
///
/// Returns an error if:
/// - The home directory cannot be determined
/// - The rc file cannot be read or written
/// - Backup creation fails
pub fn patch_shell_rc(shell: ShellType) -> Result<PatchResult> {
    let rc_path = locate_shell_rc(shell)?;
    patch_shell_rc_at(&rc_path, shell)
}

/// Patch a specific shell rc file
pub fn patch_shell_rc_at(rc_path: &Path, shell: ShellType) -> Result<PatchResult> {
    // Read current content (or empty if file doesn't exist)
    let content = if rc_path.exists() {
        fs::read_to_string(rc_path).map_err(|e| {
            Error::SetupError(format!("Failed to read {}: {}", rc_path.display(), e))
        })?
    } else {
        String::new()
    };

    // Check if already patched. Malformed marker pairs must fail before any write.
    let bounds = validated_shell_ft_block_bounds(&content)?;
    let ft_block = create_shell_ft_block(shell);
    if current_shell_block(&content, bounds, &ft_block) {
        return Ok(PatchResult {
            config_path: rc_path.to_path_buf(),
            backup_path: None,
            modified: false,
            message: format!(
                "{} already contains FrankenTerm OSC 133 integration. No changes needed.",
                rc_path.display()
            ),
        });
    }

    // Create backup if file exists
    let backup_path = if rc_path.exists() {
        Some(create_backup(rc_path)?)
    } else {
        // Create parent directory if needed
        if let Some(parent) = rc_path.parent() {
            if !parent.exists() {
                fs::create_dir_all(parent).map_err(|e| {
                    Error::SetupError(format!(
                        "Failed to create directory {}: {}",
                        parent.display(),
                        e
                    ))
                })?;
            }
        }
        None
    };

    let new_content = if let Some((start, end)) = bounds {
        let newline = if content[..end].ends_with('\n') {
            "\n"
        } else {
            ""
        };
        format!(
            "{}{ft_block}{newline}{}",
            &content[..start],
            &content[end..]
        )
    } else if content.is_empty() {
        format!("{ft_block}\n")
    } else if content.ends_with('\n') {
        format!("{content}\n{ft_block}\n")
    } else {
        format!("{content}\n\n{ft_block}\n")
    };

    // Write the modified content
    replace_file_atomically(rc_path, &new_content)?;

    let action = if bounds.is_some() { "Updated" } else { "Added" };
    let message = match &backup_path {
        Some(bp) => format!(
            "{action} FrankenTerm OSC 133 integration in {}. Backup saved to {}",
            rc_path.display(),
            bp.display()
        ),
        None => format!(
            "Created {} with FrankenTerm OSC 133 integration",
            rc_path.display()
        ),
    };

    Ok(PatchResult {
        config_path: rc_path.to_path_buf(),
        backup_path,
        modified: true,
        message,
    })
}

/// What `ft setup shell|patch --dry-run` would do to a file, without writing.
///
/// Previews apply the same marker validation as the real patch/unpatch
/// functions: malformed marker pairs are an error here too. `block` carries
/// the exact ft-managed text that would be written when installing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupFilePreview {
    /// The rc file that was inspected.
    pub config_path: PathBuf,
    /// Whether the real command would modify the file.
    pub would_modify: bool,
    /// Human-readable description of the outcome.
    pub message: String,
    /// The ft-managed block that would be installed or updated.
    pub block: Option<String>,
}

/// Preview installing (`remove == false`) or removing the OSC 133 block.
pub fn preview_shell_rc_at(
    rc_path: &Path,
    shell: ShellType,
    remove: bool,
) -> Result<SetupFilePreview> {
    let content = if rc_path.exists() {
        fs::read_to_string(rc_path).map_err(|e| {
            Error::SetupError(format!("Failed to read {}: {}", rc_path.display(), e))
        })?
    } else {
        String::new()
    };
    let bounds = validated_shell_ft_block_bounds(&content)?;
    let ft_block = create_shell_ft_block(shell);
    let (would_modify, message, block) = match (remove, bounds.is_some()) {
        (false, true) if !current_shell_block(&content, bounds, &ft_block) => (
            true,
            format!(
                "Would update the outdated FrankenTerm OSC 133 integration in {} (a backup would be saved first)",
                rc_path.display()
            ),
            Some(ft_block),
        ),
        (false, true) => (
            false,
            format!(
                "{} already contains FrankenTerm OSC 133 integration. No changes needed.",
                rc_path.display()
            ),
            None,
        ),
        (false, false) => (
            true,
            format!(
                "Would add FrankenTerm OSC 133 integration to {}{}",
                rc_path.display(),
                if rc_path.exists() {
                    " (a backup would be saved first)"
                } else {
                    " (the file would be created)"
                }
            ),
            Some(ft_block),
        ),
        (true, true) => (
            true,
            format!(
                "Would remove the ft-managed block from {} (a backup would be saved first)",
                rc_path.display()
            ),
            None,
        ),
        (true, false) => (
            false,
            format!(
                "{} does not contain an ft-managed block. No changes needed.",
                rc_path.display()
            ),
            None,
        ),
    };
    Ok(SetupFilePreview {
        config_path: rc_path.to_path_buf(),
        would_modify,
        message,
        block,
    })
}

/// Preview installing (`remove == false`) or removing the WezTerm
/// user-var forwarding block, mirroring [`patch_wezterm_config_at`] /
/// [`unpatch_wezterm_config_at`] without writing.
pub fn preview_wezterm_config_at(config_path: &Path, remove: bool) -> Result<SetupFilePreview> {
    let content = fs::read_to_string(config_path).map_err(|e| {
        Error::SetupError(format!("Failed to read {}: {}", config_path.display(), e))
    })?;
    let ft_block = create_ft_block();
    let existing = validated_wezterm_ft_block_bounds(&content)?.map(|(begin_idx, end_idx)| {
        content[begin_idx..end_idx]
            .trim_end_matches('\n')
            .to_string()
    });
    let path = config_path.display();
    let (would_modify, message, block) = match (remove, existing) {
        (false, Some(existing)) if existing == ft_block.trim_end_matches('\n') => (
            false,
            "WezTerm config already contains FrankenTerm user-var forwarding. No changes needed."
                .to_string(),
            None,
        ),
        (false, Some(_)) => (
            true,
            format!(
                "Would replace the outdated ft-managed block in {path} (a backup would be saved first)"
            ),
            Some(ft_block),
        ),
        (false, None) => (
            true,
            format!(
                "Would add FrankenTerm user-var forwarding to {path} (a backup would be saved first)"
            ),
            Some(ft_block),
        ),
        (true, Some(_)) => (
            true,
            format!(
                "Would remove the ft-managed block from {path} (a backup would be saved first)"
            ),
            None,
        ),
        (true, None) => (
            false,
            format!("{path} does not contain an ft-managed block. No changes needed."),
            None,
        ),
    };
    Ok(SetupFilePreview {
        config_path: config_path.to_path_buf(),
        would_modify,
        message,
        block,
    })
}

/// Remove the ft-managed block from a shell rc file
pub fn unpatch_shell_rc_at(rc_path: &Path) -> Result<PatchResult> {
    if !rc_path.exists() {
        return Ok(PatchResult {
            config_path: rc_path.to_path_buf(),
            backup_path: None,
            modified: false,
            message: format!("{} does not exist. No changes needed.", rc_path.display()),
        });
    }

    let content = fs::read_to_string(rc_path)
        .map_err(|e| Error::SetupError(format!("Failed to read {}: {}", rc_path.display(), e)))?;

    let Some((begin_idx, end_idx)) = validated_shell_ft_block_bounds(&content)? else {
        return Ok(PatchResult {
            config_path: rc_path.to_path_buf(),
            backup_path: None,
            modified: false,
            message: format!(
                "{} does not contain an ft-managed block. No changes needed.",
                rc_path.display()
            ),
        });
    };

    // Create backup only after marker structure is known to be valid.
    let backup_path = create_backup(rc_path)?;

    // Also remove any leading newlines before the block
    let mut start = begin_idx;
    while start > 0 && content.as_bytes()[start - 1] == b'\n' {
        start -= 1;
    }

    let new_content = format!("{}{}", &content[..start], &content[end_idx..]);

    replace_file_atomically(rc_path, &new_content)?;

    let message = format!(
        "Removed ft-managed block from {}. Backup saved to {}",
        rc_path.display(),
        backup_path.display()
    );

    Ok(PatchResult {
        config_path: rc_path.to_path_buf(),
        backup_path: Some(backup_path),
        modified: true,
        message,
    })
}

// =============================================================================
// SSH Config Parsing
// =============================================================================

/// Structured SSH host entry parsed from ~/.ssh/config
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshHost {
    /// Host alias (the `Host` stanza name)
    pub alias: String,
    /// HostName value, if specified
    pub hostname: Option<String>,
    /// User value, if specified
    pub user: Option<String>,
    /// Port value, if specified
    pub port: Option<u16>,
    /// IdentityFile entries, in order
    pub identity_files: Vec<String>,
}

impl SshHost {
    /// Return identity file paths with redacted directories for safe display.
    #[must_use]
    pub fn redacted_identity_files(&self) -> Vec<String> {
        self.identity_files
            .iter()
            .map(|path| redact_identity_path(path))
            .collect()
    }
}

#[derive(Debug, Default, Clone)]
struct SshHostBlock {
    hostname: Option<String>,
    user: Option<String>,
    port: Option<u16>,
    identity_files: Vec<String>,
}

/// Locate the default SSH config path (~/.ssh/config) if it exists.
pub fn locate_ssh_config() -> Result<PathBuf> {
    let path = dirs::home_dir()
        .map(|home| home.join(".ssh/config"))
        .ok_or_else(|| Error::SetupError("Could not determine home directory".to_string()))?;

    if path.exists() {
        Ok(path)
    } else {
        Err(Error::SetupError(format!(
            "SSH config not found at {}",
            path.display()
        )))
    }
}

/// Load and parse an SSH config file from disk.
pub fn load_ssh_hosts(path: &Path) -> Result<Vec<SshHost>> {
    let contents = fs::read_to_string(path)
        .map_err(|e| Error::SetupError(format!("Failed to read {}: {}", path.display(), e)))?;
    Ok(parse_ssh_config(&contents))
}

/// Parse the contents of an SSH config file into structured host entries.
#[must_use]
pub fn parse_ssh_config(contents: &str) -> Vec<SshHost> {
    let mut hosts = Vec::new();
    let mut alias_index: HashMap<String, usize> = HashMap::new();
    let mut current_aliases: Vec<String> = Vec::new();
    let mut current_block = SshHostBlock::default();

    for raw_line in contents.lines() {
        let line = strip_inline_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }

        let (key, raw_value) = split_key_value(line);
        if key.is_empty() {
            continue;
        }

        let key_lower = key.to_ascii_lowercase();
        if key_lower == "host" {
            flush_ssh_block(
                &mut hosts,
                &mut alias_index,
                &current_aliases,
                &current_block,
            );
            current_aliases = raw_value
                .split_whitespace()
                .filter(|alias| !is_wildcard_host(alias))
                .map(str::to_string)
                .collect();
            current_block = SshHostBlock::default();
            continue;
        }

        if current_aliases.is_empty() {
            continue;
        }

        apply_ssh_directive(&mut current_block, &key_lower, raw_value);
    }

    flush_ssh_block(
        &mut hosts,
        &mut alias_index,
        &current_aliases,
        &current_block,
    );

    hosts
}

fn apply_ssh_directive(block: &mut SshHostBlock, key: &str, value: &str) {
    let value = strip_quotes(value.trim());
    if value.is_empty() {
        return;
    }

    match key {
        "hostname" => {
            block.hostname = Some(value.to_string());
        }
        "user" => {
            block.user = Some(value.to_string());
        }
        "port" => {
            if let Ok(port) = value.parse::<u16>() {
                block.port = Some(port);
            }
        }
        "identityfile" => {
            block.identity_files.push(value.to_string());
        }
        _ => {}
    }
}

fn flush_ssh_block(
    hosts: &mut Vec<SshHost>,
    alias_index: &mut HashMap<String, usize>,
    aliases: &[String],
    block: &SshHostBlock,
) {
    if aliases.is_empty() {
        return;
    }

    for alias in aliases {
        if let Some(idx) = alias_index.get(alias).copied() {
            let host = &mut hosts[idx];
            merge_ssh_block(host, block);
            continue;
        }

        let host = SshHost {
            alias: alias.clone(),
            hostname: block.hostname.clone(),
            user: block.user.clone(),
            port: block.port,
            identity_files: block.identity_files.clone(),
        };
        alias_index.insert(alias.clone(), hosts.len());
        hosts.push(host);
    }
}

fn merge_ssh_block(host: &mut SshHost, block: &SshHostBlock) {
    if let Some(hostname) = &block.hostname {
        host.hostname = Some(hostname.clone());
    }
    if let Some(user) = &block.user {
        host.user = Some(user.clone());
    }
    if let Some(port) = block.port {
        host.port = Some(port);
    }
    if !block.identity_files.is_empty() {
        host.identity_files.clone_from(&block.identity_files);
    }
}

fn is_wildcard_host(alias: &str) -> bool {
    alias.contains('*') || alias.contains('?')
}

fn strip_inline_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut escaped = false;

    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }

        match ch {
            // Only double-quoted values honor backslash escaping.
            '\\' if quote == Some('"') => {
                escaped = true;
            }
            '"' | '\'' => match quote {
                Some(active) if active == ch => quote = None,
                None => quote = Some(ch),
                _ => {}
            },
            '#' if quote.is_none() => return &line[..idx],
            _ => {}
        }
    }

    line
}

fn split_key_value(line: &str) -> (&str, &str) {
    let mut parts = line.splitn(2, char::is_whitespace);
    let key = parts.next().unwrap_or("").trim();
    let rest = parts.next().unwrap_or("").trim();

    if rest.is_empty() {
        if let Some((key, value)) = line.split_once('=') {
            return (key.trim(), value.trim());
        }
    }

    let rest = rest.strip_prefix('=').map_or(rest, str::trim);
    (key, rest)
}

fn strip_quotes(value: &str) -> &str {
    let bytes = value.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return &value[1..bytes.len() - 1];
        }
    }
    value
}

fn redact_identity_path(path: &str) -> String {
    let filename = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("redacted");
    if path.starts_with('~') {
        format!("~/{}", filename)
    } else if path.contains('/') || path.contains('\\') {
        format!(".../{}", filename)
    } else {
        path.to_string()
    }
}

/// Generate an ft-managed wezterm.lua block for ssh_domains.
#[must_use]
pub fn generate_ssh_domains_lua(hosts: &[SshHost], scrollback_lines: u64) -> String {
    let mut output = String::new();
    output.push_str(FT_BEGIN_MARKER);
    output.push('\n');
    output.push_str("-- ft: generated ssh_domains config\n");
    output.push_str("config = config or {}\n");
    output.push_str(&format!("config.scrollback_lines = {scrollback_lines}\n\n"));
    output.push_str("local ft_wezterm = wezterm or require 'wezterm'\n");
    output.push_str("if config.font == nil then\n");
    output.push_str("  config.font = ft_wezterm.font_with_fallback({\n");
    for family in DEFAULT_WEZTERM_FONT_FAMILIES {
        output.push_str(&format!("    '{}',\n", lua_escape(family)));
    }
    output.push_str("  })\n");
    output.push_str("end\n\n");
    // Preserve any existing ssh_domains defined outside the ft-managed block.
    output.push_str("config.ssh_domains = config.ssh_domains or {}\n");
    if hosts.is_empty() {
        output.push_str(
            "-- No SSH hosts found; add entries manually or re-run ft setup --list-hosts\n",
        );
    } else {
        output.push_str("local ft_ssh_domains = {\n");

        for host in hosts {
            let name = lua_escape(&host.alias);
            let remote = lua_escape(host.hostname.as_deref().unwrap_or(&host.alias));
            output.push_str("  {\n");
            output.push_str(&format!("    name = '{name}',\n"));
            output.push_str(&format!("    remote_address = '{remote}',\n"));
            if let Some(user) = host.user.as_deref() {
                output.push_str(&format!("    username = '{}',\n", lua_escape(user)));
            }
            if let Some(port) = host.port {
                output.push_str(&format!("    port = {},\n", port));
            }
            // Emit identity files so WezTerm uses the correct SSH keys (#15).
            // ssh_option is a Lua table (key-value), so duplicate keys aren't
            // possible. Use the first identity file (SSH config tries them in
            // order, so the first is typically the most specific for this host).
            if let Some(ifile) = host.identity_files.first() {
                output.push_str("    ssh_option = {\n");
                output.push_str(&format!("      identityfile = '{}',\n", lua_escape(ifile)));
                output.push_str("    },\n");
            }
            output.push_str("    multiplexing = 'WezTerm',\n");
            output.push_str("  },\n");
        }

        output.push_str("}\n");
        // Append ft-managed domains instead of overwriting (#16).
        output.push_str("for _, domain in ipairs(ft_ssh_domains) do\n");
        output.push_str("  table.insert(config.ssh_domains, domain)\n");
        output.push_str("end\n");
    }
    output.push('\n');
    output.push_str(USERVAR_FORWARDING_LUA);
    output.push('\n');
    output.push_str(FT_END_MARKER);
    output.push('\n');
    output
}

fn lua_escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\0', "\\0")
}

// =============================================================================
// WezTerm Config Patching
// =============================================================================

/// Result of a patching operation
#[derive(Debug, Clone)]
pub struct PatchResult {
    /// Path to the config file that was patched
    pub config_path: PathBuf,
    /// Path to the backup file (if created)
    pub backup_path: Option<PathBuf>,
    /// Whether any changes were made
    pub modified: bool,
    /// Description of what happened
    pub message: String,
}

/// Locate the active WezTerm configuration file
///
/// Searches in order:
/// 1. `$XDG_CONFIG_HOME/wezterm/wezterm.lua` (or `~/.config/wezterm/wezterm.lua`)
/// 2. `~/.wezterm.lua`
///
/// Returns the first existing path, or an error if none found.
pub fn locate_wezterm_config() -> Result<PathBuf> {
    let candidates = get_config_candidates();

    for path in candidates {
        if path.exists() {
            return Ok(path);
        }
    }

    Err(Error::SetupError(
        "No WezTerm config file found. Expected ~/.config/wezterm/wezterm.lua or ~/.wezterm.lua"
            .to_string(),
    ))
}

/// Get all candidate paths for WezTerm config
fn get_config_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();

    // XDG config dir / wezterm / wezterm.lua
    if let Some(config_dir) = dirs::config_dir() {
        candidates.push(config_dir.join("wezterm/wezterm.lua"));
    }

    // ~/.wezterm.lua
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".wezterm.lua"));
        // Also check ~/.config/wezterm/wezterm.lua directly
        candidates.push(home.join(".config/wezterm/wezterm.lua"));
    }

    candidates
}

/// Check if the ft-managed block is already present in the content
#[must_use]
pub fn has_ft_block(content: &str) -> bool {
    validated_wezterm_ft_block_bounds(content)
        .map(|bounds| bounds.is_some())
        .unwrap_or(false)
}

/// Extract the current ft-managed block from content (if present)
#[must_use]
pub fn extract_ft_block(content: &str) -> Option<String> {
    extract_ft_block_checked(content).ok().flatten()
}

/// Extract the current ft-managed block while preserving malformed-marker errors.
///
/// Use this for operator-facing flows that must fail closed instead of treating a
/// corrupt managed block as if no block exists.
pub fn extract_ft_block_checked(content: &str) -> Result<Option<String>> {
    let Some((begin_idx, end_idx)) = validated_wezterm_ft_block_bounds(content)? else {
        return Ok(None);
    };

    Ok(Some(
        content[begin_idx..end_idx]
            .trim_end_matches(['\r', '\n'])
            .to_string(),
    ))
}

fn validated_wezterm_ft_block_bounds(content: &str) -> Result<Option<(usize, usize)>> {
    validated_ft_block_bounds(content, FT_BEGIN_MARKER, FT_END_MARKER, "WezTerm config")
}

fn find_return_line_start(content: &str) -> Option<usize> {
    let mut offset = 0usize;
    let mut last_match = None;

    for line in content.lines() {
        let trimmed = line.trim_start();
        if trimmed == "return" || trimmed.starts_with("return ") {
            last_match = Some(offset);
        }
        // Determine actual line separator length (CRLF vs LF)
        let after_line = offset + line.len();
        let sep_len = if content[after_line..].starts_with("\r\n") {
            2
        } else {
            usize::from(content[after_line..].starts_with('\n'))
        };
        offset = after_line + sep_len;
    }

    last_match
}

fn insert_ft_block(content: &str, ft_block: &str) -> String {
    let normalized_block = ft_block.trim_end_matches('\n');
    if let Some(return_idx) = find_return_line_start(content) {
        let before = content[..return_idx].trim_end_matches('\n');
        let after = content[return_idx..].trim_start_matches('\n');
        format!("{before}\n\n{normalized_block}\n\n{after}")
    } else if content.ends_with('\n') {
        format!("{content}\n{normalized_block}\n")
    } else {
        format!("{content}\n\n{normalized_block}\n")
    }
}

/// Create the full ft-managed block with markers
///
/// Includes user-var forwarding for SSH domain support.
/// Note: Status update Lua was removed in v0.2.0 to eliminate performance bottleneck.
fn create_ft_block() -> String {
    format!("{FT_BEGIN_MARKER}\n{USERVAR_FORWARDING_LUA}\n{FT_END_MARKER}")
}

/// Create a backup of the config file
///
/// Backup is named `<original>.bak.<timestamp>`, with `.1`, `.2`, ... added
/// when that name is taken. The timestamp has one-second resolution and
/// `fs::copy` replaces an existing file, so a second change in the same second
/// (a patch then an unpatch, or a script running setup twice) used to
/// overwrite the backup of the original with the already patched file. Each
/// name is now claimed with `create_new` before the copy.
fn create_backup(config_path: &Path) -> Result<PathBuf> {
    create_backup_at(config_path, &Utc::now().format("%Y%m%d%H%M%S").to_string())
}

fn create_backup_at(config_path: &Path, timestamp: &str) -> Result<PathBuf> {
    let base = format!(
        "{}.bak.{}",
        config_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy(),
        timestamp
    );
    for attempt in 0..1000_u32 {
        let backup_name = if attempt == 0 {
            base.clone()
        } else {
            format!("{base}.{attempt}")
        };
        let backup_path = config_path.with_file_name(backup_name);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&backup_path)
        {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(Error::SetupError(format!(
                    "Failed to create backup at {}: {}",
                    backup_path.display(),
                    e
                )));
            }
        }
        if let Err(e) = fs::copy(config_path, &backup_path) {
            // Remove the empty name this call claimed, so no backup that
            // looks complete is left behind.
            let _ = fs::remove_file(&backup_path);
            return Err(Error::SetupError(format!(
                "Failed to create backup at {}: {}",
                backup_path.display(),
                e
            )));
        }
        return Ok(backup_path);
    }
    Err(Error::SetupError(format!(
        "Failed to create backup of {}: every backup name for this second is taken",
        config_path.display()
    )))
}

/// Replace a user's rc or config file without ever leaving it half written.
///
/// `fs::write` truncates in place, so a full disk or a kill part way through
/// left a partial `~/.bashrc` that broke every new shell. The atomic writer
/// syncs a temporary file beside the target and renames it over, keeping the
/// existing permission bits. It refuses symlinks, and dotfile managers
/// symlink rc files or their directories, so the write goes to the resolved
/// file and the links stay as they are.
fn replace_file_atomically(path: &Path, content: &str) -> Result<()> {
    let target = resolve_write_target(path)?;
    // A rename needs only a writable directory, so it would replace a file
    // made read-only to protect it, which `fs::write` refused to open.
    if fs::metadata(&target).is_ok_and(|meta| meta.permissions().readonly()) {
        return Err(Error::SetupError(format!(
            "{} is read-only, so it was left unchanged",
            path.display()
        )));
    }
    crate::lock::write_file_atomic_with_policy(
        &target,
        content.as_bytes(),
        crate::lock::AtomicWritePolicy::default().with_unix_mode(0o644),
    )
    .map(|_| ())
    .map_err(|e| Error::SetupError(format!("Failed to write {}: {e}", path.display())))
}

/// The file a write to `path` must replace: `path` with every symlink
/// resolved, or for a file that does not exist yet, its resolved directory
/// joined with its name. A dangling symlink is an error, not a new file in
/// whatever place it points to.
fn resolve_write_target(path: &Path) -> Result<PathBuf> {
    let resolve_error =
        |e: std::io::Error| Error::SetupError(format!("Failed to resolve {}: {e}", path.display()));
    match fs::canonicalize(path) {
        Ok(target) => Ok(target),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound && fs::symlink_metadata(path).is_err() =>
        {
            let name = path
                .file_name()
                .ok_or_else(|| Error::SetupError(format!("{} has no file name", path.display())))?;
            let parent = match path.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent,
                _ => Path::new("."),
            };
            Ok(fs::canonicalize(parent).map_err(resolve_error)?.join(name))
        }
        Err(e) => Err(resolve_error(e)),
    }
}

/// Idempotently patch the WezTerm config with FrankenTerm's user-var forwarding snippet.
///
/// # Behavior
///
/// - If the ft-managed block is already present, returns without modification
/// - If the block is missing, creates a backup and appends the block
/// - Returns a `PatchResult` describing what happened
///
/// # Errors
///
/// Returns an error if:
/// - No WezTerm config file is found
/// - The config file cannot be read or written
/// - Backup creation fails
pub fn patch_wezterm_config() -> Result<PatchResult> {
    let config_path = locate_wezterm_config()?;
    patch_wezterm_config_at(&config_path)
}

/// Patch a specific WezTerm config file
///
/// This is the internal implementation that allows specifying the path,
/// useful for testing.
pub fn patch_wezterm_config_at(config_path: &Path) -> Result<PatchResult> {
    // Read current content
    let content = fs::read_to_string(config_path).map_err(|e| {
        Error::SetupError(format!("Failed to read {}: {}", config_path.display(), e))
    })?;

    let ft_block = create_ft_block();

    // Check if already patched. Malformed marker pairs must fail before any write.
    if let Some((begin_idx, end_idx)) = validated_wezterm_ft_block_bounds(&content)? {
        let existing = content[begin_idx..end_idx].to_string();
        let normalized_existing = existing.trim_end_matches('\n');
        let normalized_new = ft_block.trim_end_matches('\n');

        if normalized_existing == normalized_new {
            return Ok(PatchResult {
                config_path: config_path.to_path_buf(),
                backup_path: None,
                modified: false,
                message:
                    "WezTerm config already contains FrankenTerm user-var forwarding. No changes needed."
                        .to_string(),
            });
        }

        let contains_config_block = existing.contains("config.ssh_domains")
            || existing.contains("config.scrollback_lines")
            || existing.contains("config = config or {}");

        if contains_config_block {
            return Ok(PatchResult {
                config_path: config_path.to_path_buf(),
                backup_path: None,
                modified: false,
                message: "WezTerm config already contains an ft-managed block managed by `ft setup config`. Re-run `ft setup config --apply` to update it."
                    .to_string(),
            });
        }

        let legacy_status =
            existing.contains("update-status") || existing.contains("--from-status");
        if legacy_status {
            return patch_wezterm_config_block_at(config_path, &ft_block);
        }

        return Ok(PatchResult {
            config_path: config_path.to_path_buf(),
            backup_path: None,
            modified: false,
            message: "WezTerm config already contains an ft-managed block. No changes needed."
                .to_string(),
        });
    }

    // Create backup before modifying
    let backup_path = create_backup(config_path)?;

    // Append the ft-managed block (insert before return if present).
    let new_content = insert_ft_block(&content, &ft_block);

    // Write the modified content
    replace_file_atomically(config_path, &new_content)?;

    let backup_display = backup_path.display().to_string();
    let message = format!(
        "Added FrankenTerm user-var forwarding to {}. Backup saved to {}",
        config_path.display(),
        backup_display
    );

    Ok(PatchResult {
        config_path: config_path.to_path_buf(),
        backup_path: Some(backup_path),
        modified: true,
        message,
    })
}

/// Patch a WezTerm config file with a specific ft-managed block.
///
/// This supports idempotent updates for generated blocks (e.g., ssh_domains).
pub fn patch_wezterm_config_block_at(config_path: &Path, ft_block: &str) -> Result<PatchResult> {
    if validated_wezterm_ft_block_bounds(ft_block)?.is_none() {
        return Err(Error::SetupError(
            "Generated ft block is missing FT markers.".to_string(),
        ));
    }

    let content = fs::read_to_string(config_path).map_err(|e| {
        Error::SetupError(format!("Failed to read {}: {}", config_path.display(), e))
    })?;

    let normalized_block = ft_block.trim_end_matches('\n');

    if let Some((begin_idx, end_idx)) = validated_wezterm_ft_block_bounds(&content)? {
        let existing = content[begin_idx..end_idx].to_string();
        let normalized_existing = existing.trim_end_matches('\n');
        if normalized_existing == normalized_block {
            return Ok(PatchResult {
                config_path: config_path.to_path_buf(),
                backup_path: None,
                modified: false,
                message:
                    "WezTerm config already contains an up-to-date ft-managed block. No changes needed."
                        .to_string(),
            });
        }

        let backup_path = create_backup(config_path)?;

        let return_idx = find_return_line_start(&content);
        let new_content = if return_idx.is_some_and(|idx| begin_idx > idx) {
            let without_block = format!("{}{}", &content[..begin_idx], &content[end_idx..]);
            insert_ft_block(&without_block, normalized_block)
        } else {
            format!(
                "{}{}\n{}",
                &content[..begin_idx],
                normalized_block,
                &content[end_idx..]
            )
        };

        replace_file_atomically(config_path, &new_content)?;

        let backup_display = backup_path.display().to_string();
        let message = format!(
            "Updated ft-managed block in {}. Backup saved to {}",
            config_path.display(),
            backup_display
        );

        return Ok(PatchResult {
            config_path: config_path.to_path_buf(),
            backup_path: Some(backup_path),
            modified: true,
            message,
        });
    }

    let backup_path = create_backup(config_path)?;

    let new_content = insert_ft_block(&content, normalized_block);

    replace_file_atomically(config_path, &new_content)?;

    let backup_display = backup_path.display().to_string();
    let message = format!(
        "Added ft block to {}. Backup saved to {}",
        config_path.display(),
        backup_display
    );

    Ok(PatchResult {
        config_path: config_path.to_path_buf(),
        backup_path: Some(backup_path),
        modified: true,
        message,
    })
}

/// Remove the ft-managed block from a WezTerm config file
///
/// This is useful for uninstalling or resetting.
pub fn unpatch_wezterm_config_at(config_path: &Path) -> Result<PatchResult> {
    let content = fs::read_to_string(config_path).map_err(|e| {
        Error::SetupError(format!("Failed to read {}: {}", config_path.display(), e))
    })?;

    let Some((begin_idx, end_idx)) = validated_wezterm_ft_block_bounds(&content)? else {
        return Ok(PatchResult {
            config_path: config_path.to_path_buf(),
            backup_path: None,
            modified: false,
            message: "WezTerm config does not contain an ft-managed block. No changes needed."
                .to_string(),
        });
    };

    // Create backup only after marker structure is known to be valid.
    let backup_path = create_backup(config_path)?;

    // Also remove any leading newlines before the block
    let mut start = begin_idx;
    while start > 0 && content.as_bytes()[start - 1] == b'\n' {
        start -= 1;
    }

    let new_content = format!("{}{}", &content[..start], &content[end_idx..]);

    replace_file_atomically(config_path, &new_content)?;

    let backup_display = backup_path.display().to_string();
    let message = format!(
        "Removed ft-managed block from {}. Backup saved to {}",
        config_path.display(),
        backup_display
    );

    Ok(PatchResult {
        config_path: config_path.to_path_buf(),
        backup_path: Some(backup_path),
        modified: true,
        message,
    })
}

// =============================================================================
// Setup Wizard: Guided First-Run Configuration
// =============================================================================

use crate::config::Config;
use crate::environment::{AutoConfig, ConfigRecommendation, DetectedEnvironment};

/// Result of a single wizard detection step.
#[derive(Debug, Clone)]
pub struct DetectionStep {
    /// Display label (e.g. "WezTerm CLI")
    pub label: String,
    /// Whether the check passed
    pub ok: bool,
    /// Human-readable detail
    pub detail: String,
}

/// Wizard configuration choice made by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizardChoice {
    /// Accept auto-detected recommendations as-is
    Accept,
    /// Skip setup entirely (use defaults)
    Skip,
}

/// Result of running the setup wizard.
#[derive(Debug, Clone)]
pub struct WizardResult {
    /// Detection steps that were executed
    pub steps: Vec<DetectionStep>,
    /// Auto-config recommendations
    pub recommendations: Vec<ConfigRecommendation>,
    /// Generated config (if not skipped)
    pub config: Option<Config>,
    /// Path where config was saved (if any)
    pub config_path: Option<PathBuf>,
    /// Patches applied (WezTerm, shell)
    pub patches: Vec<PatchResult>,
}

/// Guided first-run setup wizard.
///
/// Uses [`DetectedEnvironment`] and [`AutoConfig`] to probe the system
/// and generate an optimal `ft.toml`.
pub struct SetupWizard {
    env: DetectedEnvironment,
    auto: AutoConfig,
}

impl SetupWizard {
    /// Create a wizard from a pre-detected environment.
    #[must_use]
    pub fn new(env: DetectedEnvironment) -> Self {
        let auto = AutoConfig::from_environment(&env);
        Self { env, auto }
    }

    /// Run the detection phase and return human-readable steps.
    #[must_use]
    pub fn detect(&self) -> Vec<DetectionStep> {
        let mut steps = Vec::new();

        // WezTerm CLI
        if let Some(ref ver) = self.env.wezterm.version {
            steps.push(DetectionStep {
                label: "WezTerm CLI".into(),
                ok: true,
                detail: format!("{ver} detected"),
            });
        } else {
            steps.push(DetectionStep {
                label: "WezTerm CLI".into(),
                ok: false,
                detail: "not found in PATH".into(),
            });
        }

        // WezTerm socket
        if let Some(ref sock) = self.env.wezterm.socket_path {
            steps.push(DetectionStep {
                label: "Socket".into(),
                ok: true,
                detail: format!("found at {}", sock.display()),
            });
        }

        // Shell
        if let Some(ref shell_type) = self.env.shell.shell_type {
            let ver_suffix = self
                .env
                .shell
                .version
                .as_deref()
                .map(|v| format!(" {v}"))
                .unwrap_or_default();
            steps.push(DetectionStep {
                label: "Shell".into(),
                ok: true,
                detail: format!("{shell_type}{ver_suffix}"),
            });
        } else {
            steps.push(DetectionStep {
                label: "Shell".into(),
                ok: false,
                detail: "could not detect from $SHELL".into(),
            });
        }

        // OSC 133
        if self.env.shell.osc_133_enabled {
            steps.push(DetectionStep {
                label: "OSC 133".into(),
                ok: true,
                detail: "enabled".into(),
            });
        } else {
            steps.push(DetectionStep {
                label: "OSC 133".into(),
                ok: false,
                detail: "not enabled (optional but recommended)".into(),
            });
        }

        // Running panes
        if self.env.wezterm.is_running {
            steps.push(DetectionStep {
                label: "Panes".into(),
                ok: true,
                detail: "WezTerm responding".into(),
            });
        }

        // Detected agents
        for agent in &self.env.agents {
            steps.push(DetectionStep {
                label: "Agent".into(),
                ok: true,
                detail: format!("{:?} in pane {}", agent.agent_type, agent.pane_id),
            });
        }

        // Remote hosts
        for remote in &self.env.remotes {
            steps.push(DetectionStep {
                label: "Remote".into(),
                ok: true,
                detail: format!(
                    "{} ({:?}, {} pane(s))",
                    remote.hostname,
                    remote.connection_type,
                    remote.pane_ids.len()
                ),
            });
        }

        // System summary
        let mem_str = self
            .env
            .system
            .memory_mb
            .map(|mb| format!(", {mb} MB RAM"))
            .unwrap_or_default();
        steps.push(DetectionStep {
            label: "System".into(),
            ok: true,
            detail: format!(
                "{} {} ({} CPUs{})",
                self.env.system.os, self.env.system.arch, self.env.system.cpu_count, mem_str
            ),
        });

        steps
    }

    /// Access the auto-configuration recommendations.
    #[must_use]
    pub fn recommendations(&self) -> &[ConfigRecommendation] {
        &self.auto.recommendations
    }

    /// Access the auto-config.
    #[must_use]
    pub fn auto_config(&self) -> &AutoConfig {
        &self.auto
    }

    /// Access the detected environment.
    #[must_use]
    pub fn environment(&self) -> &DetectedEnvironment {
        &self.env
    }

    /// Generate a [`Config`] from the auto-detected settings.
    #[must_use]
    pub fn generate_config(&self) -> Config {
        let mut config = Config::default();
        config.ingest.poll_interval_ms = self.auto.poll_interval_ms;
        config.ingest.min_poll_interval_ms = self.auto.min_poll_interval_ms;
        config.ingest.max_concurrent_captures = self.auto.max_concurrent_captures;
        config.patterns.packs.clone_from(&self.auto.pattern_packs);
        config.safety.rate_limit_per_pane = self.auto.rate_limit_per_pane;
        config
    }

    /// Build the full wizard result.
    ///
    /// `choice` controls whether a config is generated.
    /// When `apply_patches` is true, WezTerm and shell configs are patched.
    pub fn finish(
        &self,
        choice: WizardChoice,
        apply_patches: bool,
        config_save_path: Option<&Path>,
    ) -> Result<WizardResult> {
        let steps = self.detect();
        let recommendations = self.auto.recommendations.clone();
        let mut patches = Vec::new();

        let config = match choice {
            WizardChoice::Accept => Some(self.generate_config()),
            WizardChoice::Skip => None,
        };

        // Optionally save config
        let config_path = if let Some(ref cfg) = config {
            if let Some(path) = config_save_path {
                let toml_str = cfg.to_toml()?;
                if let Some(parent) = path.parent() {
                    if !parent.exists() {
                        fs::create_dir_all(parent).map_err(|e| {
                            Error::SetupError(format!(
                                "Failed to create config directory {}: {}",
                                parent.display(),
                                e
                            ))
                        })?;
                    }
                }
                replace_file_atomically(path, &toml_str)?;
                Some(path.to_path_buf())
            } else {
                None
            }
        } else {
            None
        };

        // Optionally apply patches
        if apply_patches {
            // WezTerm config
            if let Ok(wez_path) = locate_wezterm_config() {
                if let Ok(result) = patch_wezterm_config_at(&wez_path) {
                    patches.push(result);
                }
            }

            // Shell rc
            if let Some(shell_type) = ShellType::detect() {
                if let Ok(result) = patch_shell_rc(shell_type) {
                    patches.push(result);
                }
            }
        }

        Ok(WizardResult {
            steps,
            recommendations,
            config,
            config_path,
            patches,
        })
    }
}

/// Return the default config save path (~/.config/ft/ft.toml or platform equivalent).
#[must_use]
pub fn default_config_save_path() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        dirs::home_dir().map(|h| {
            h.join("Library")
                .join("Application Support")
                .join("ft")
                .join("ft.toml")
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::env::var("XDG_CONFIG_HOME")
            .ok()
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(".config")))
            .map(|p| p.join("ft").join("ft.toml"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_rc_preview_never_writes_and_matches_patch_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let rc = dir.path().join(".zshrc");
        std::fs::write(&rc, "export EDITOR=vim\n").unwrap();

        let preview = preview_shell_rc_at(&rc, ShellType::Zsh, false).unwrap();
        assert!(preview.would_modify);
        let block = preview.block.expect("install preview shows the block");
        assert!(block.contains(FT_BEGIN_MARKER_SHELL));
        assert_eq!(std::fs::read_to_string(&rc).unwrap(), "export EDITOR=vim\n");
        assert!(
            !has_backup_sibling(&rc),
            "a dry run must not create a backup"
        );

        let missing = dir.path().join("nested").join(".bashrc");
        let preview = preview_shell_rc_at(&missing, ShellType::Bash, false).unwrap();
        assert!(preview.would_modify);
        assert!(!missing.exists() && !missing.parent().unwrap().exists());

        patch_shell_rc_at(&rc, ShellType::Zsh).unwrap();
        let installed = std::fs::read_to_string(&rc).unwrap();
        assert!(
            installed.contains(&block),
            "preview shows exactly what patch appends"
        );
        assert!(
            !preview_shell_rc_at(&rc, ShellType::Zsh, false)
                .unwrap()
                .would_modify
        );
        let removal = preview_shell_rc_at(&rc, ShellType::Zsh, true).unwrap();
        assert!(removal.would_modify);
        assert_eq!(std::fs::read_to_string(&rc).unwrap(), installed);
    }

    #[test]
    fn wezterm_preview_never_writes_and_matches_patch_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("wezterm.lua");
        let original = "local config = {}\nreturn config\n";
        std::fs::write(&config, original).unwrap();

        let preview = preview_wezterm_config_at(&config, false).unwrap();
        assert!(preview.would_modify);
        assert!(preview.block.is_some());
        assert_eq!(std::fs::read_to_string(&config).unwrap(), original);
        assert!(
            !has_backup_sibling(&config),
            "a dry run must not create a backup"
        );
        assert!(
            !preview_wezterm_config_at(&config, true)
                .unwrap()
                .would_modify
        );

        patch_wezterm_config_at(&config).unwrap();
        let patched = std::fs::read_to_string(&config).unwrap();
        assert!(
            !preview_wezterm_config_at(&config, false)
                .unwrap()
                .would_modify
        );
        assert!(
            preview_wezterm_config_at(&config, true)
                .unwrap()
                .would_modify
        );
        assert_eq!(std::fs::read_to_string(&config).unwrap(), patched);
    }

    fn has_backup_sibling(path: &Path) -> bool {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .any(|entry| {
                let other = entry.file_name().to_string_lossy().to_string();
                other != name && other.starts_with(&name)
            })
    }
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn setup_fixture(name: &str) -> &'static str {
        match name {
            "wezterm_missing.lua" => include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/setup/wezterm_missing.lua"
            )),
            "wezterm_present.lua" => include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/setup/wezterm_present.lua"
            )),
            "shell_missing.bashrc" => include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/setup/shell_missing.bashrc"
            )),
            "shell_present.bashrc" => include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/setup/shell_present.bashrc"
            )),
            _ => panic!("Unknown setup fixture: {name}"),
        }
    }

    fn create_temp_config(content: &str) -> NamedTempFile {
        let mut file = NamedTempFile::new().unwrap();
        write!(file, "{}", content).unwrap();
        file
    }

    fn assert_setup_error_preserves_file(
        content: &str,
        expected_message: &str,
        action: impl FnOnce(&Path) -> Result<PatchResult>,
    ) {
        let file = create_temp_config(content);

        let err = action(file.path()).unwrap_err();

        assert!(
            err.to_string().contains(expected_message),
            "expected error to contain {expected_message:?}, got {err}"
        );
        assert_eq!(fs::read_to_string(file.path()).unwrap(), content);
    }

    #[test]
    fn test_has_ft_block_when_present() {
        let content = r"
local wezterm = require 'wezterm'
config = {}

-- FT-BEGIN (do not edit this block)
-- some ft code
-- FT-END

return config
";
        assert!(has_ft_block(content));
    }

    #[test]
    fn test_has_ft_block_when_absent() {
        let content = r"
local wezterm = require 'wezterm'
config = {}
return config
";
        assert!(!has_ft_block(content));
    }

    #[test]
    fn test_has_ft_block_partial_markers() {
        // Only BEGIN marker
        let content1 = "-- FT-BEGIN (do not edit this block)\nsome code";
        assert!(!has_ft_block(content1));

        // Only END marker
        let content2 = "some code\n-- FT-END";
        assert!(!has_ft_block(content2));

        // END before BEGIN is malformed, not a valid block.
        let content3 = "-- FT-END\nsome code\n-- FT-BEGIN (do not edit this block)";
        assert!(!has_ft_block(content3));

        // Duplicate markers are ambiguous and therefore not a valid block.
        let content4 = "-- FT-BEGIN (do not edit this block)\n-- duplicate\n-- FT-BEGIN (do not edit this block)\n-- FT-END";
        assert!(!has_ft_block(content4));
        let content5 = "-- FT-BEGIN (do not edit this block)\n-- code\n-- FT-END\n-- FT-END";
        assert!(!has_ft_block(content5));
    }

    #[test]
    fn test_patch_inserts_block() {
        let original = r"local wezterm = require 'wezterm'
local config = {}
return config
";
        let file = create_temp_config(original);

        let result = patch_wezterm_config_at(file.path()).unwrap();

        assert!(result.modified);
        assert!(result.backup_path.is_some());

        let patched = fs::read_to_string(file.path()).unwrap();
        assert!(has_ft_block(&patched));
        assert!(patched.contains("wezterm.on('user-var-changed'"));
        assert!(patched.contains("ft%-"));
        let ft_idx = patched.find(FT_BEGIN_MARKER).unwrap();
        let return_idx = patched.find("return config").unwrap();
        assert!(ft_idx < return_idx);
    }

    #[test]
    fn test_patch_is_idempotent() {
        let original = r"local wezterm = require 'wezterm'
local config = {}

-- FT-BEGIN (do not edit this block)
-- Forward user-var events to ft daemon
wezterm.on('user-var-changed', function(window, pane, name, value)
  if name:match('^ft%-') then
    wezterm.background_child_process {
      'ft', 'event', '--from-uservar',
      '--pane', tostring(pane:pane_id()),
      '--name', name,
      '--value', value
    }
  end
end)
-- FT-END

return config
";
        let file = create_temp_config(original);

        let result = patch_wezterm_config_at(file.path()).unwrap();

        assert!(!result.modified);
        assert!(result.backup_path.is_none());

        // Content should be unchanged
        let content_after = fs::read_to_string(file.path()).unwrap();
        assert_eq!(original, content_after);
    }

    #[test]
    fn test_patch_errors_on_partial_begin_marker() {
        let content = r"local wezterm = require 'wezterm'
local config = {}

-- FT-BEGIN (do not edit this block)
-- some ft code

return config
";
        let file = create_temp_config(content);

        let err = patch_wezterm_config_at(file.path()).unwrap_err();

        assert!(
            err.to_string()
                .contains("begin marker without FT end marker")
        );
        assert_eq!(fs::read_to_string(file.path()).unwrap(), content);
    }

    #[test]
    fn test_patch_errors_on_partial_end_marker() {
        let content = r"local wezterm = require 'wezterm'
local config = {}

-- some ft code
-- FT-END

return config
";
        let file = create_temp_config(content);

        let err = patch_wezterm_config_at(file.path()).unwrap_err();

        assert!(
            err.to_string()
                .contains("end marker without FT begin marker")
        );
        assert_eq!(fs::read_to_string(file.path()).unwrap(), content);
    }

    #[test]
    fn test_patch_errors_on_reversed_markers() {
        let content = r"local wezterm = require 'wezterm'
local config = {}

-- FT-END
-- some ft code
-- FT-BEGIN (do not edit this block)

return config
";
        let file = create_temp_config(content);

        let err = patch_wezterm_config_at(file.path()).unwrap_err();

        assert!(err.to_string().contains("markers out of order"));
        assert_eq!(fs::read_to_string(file.path()).unwrap(), content);
    }

    #[test]
    fn test_patch_errors_on_duplicate_begin_marker() {
        let content = r"local wezterm = require 'wezterm'
local config = {}

-- FT-BEGIN (do not edit this block)
-- first ft code
-- FT-BEGIN (do not edit this block)
-- second ft code
-- FT-END

return config
";

        assert_setup_error_preserves_file(content, "multiple FT begin markers", |path| {
            patch_wezterm_config_at(path)
        });
    }

    #[test]
    fn test_patch_errors_on_duplicate_end_marker() {
        let content = r"local wezterm = require 'wezterm'
local config = {}

-- FT-BEGIN (do not edit this block)
-- some ft code
-- FT-END
-- FT-END

return config
";

        assert_setup_error_preserves_file(content, "multiple FT end markers", |path| {
            patch_wezterm_config_at(path)
        });
    }

    #[test]
    fn test_patch_upgrades_legacy_status_update_block() {
        let original = r"local wezterm = require 'wezterm'
local config = {}

-- FT-BEGIN (do not edit this block)
-- Forward user-var events to ft daemon
wezterm.on('user-var-changed', function(window, pane, name, value)
  if name:match('^ft%-') then
    wezterm.background_child_process {
      'ft', 'event', '--from-uservar',
      '--pane', tostring(pane:pane_id()),
      '--name', name,
      '--value', value
    }
  end
end)
-- Forward pane status updates to ft daemon (rate-limited)
wezterm.on('update-status', function(window, pane)
  wezterm.background_child_process { 'ft', 'event', '--from-status' }
end)
-- FT-END

return config
";
        let file = create_temp_config(original);

        let result = patch_wezterm_config_at(file.path()).unwrap();

        assert!(result.modified);
        assert!(result.backup_path.is_some());

        let content_after = fs::read_to_string(file.path()).unwrap();
        assert!(content_after.contains("user-var-changed"));
        assert!(!content_after.contains("update-status"));
        assert!(!content_after.contains("--from-status"));
    }

    #[test]
    fn test_generate_ssh_domains_block_includes_hosts_and_snippets() {
        let hosts = vec![SshHost {
            alias: "box".to_string(),
            hostname: Some("box.example".to_string()),
            user: Some("alice".to_string()),
            port: Some(2222),
            identity_files: Vec::new(),
        }];

        let block = generate_ssh_domains_lua(&hosts, 50_000);
        assert!(block.contains(FT_BEGIN_MARKER));
        assert!(block.contains("config = config or {}"));
        assert!(block.contains("config.scrollback_lines = 50000"));
        assert!(block.contains("local ft_wezterm = wezterm or require 'wezterm'"));
        assert!(block.contains("config.font = ft_wezterm.font_with_fallback"));
        assert!(block.contains("Pragmasevka NF"));
        assert!(block.contains("config.ssh_domains = config.ssh_domains or {}"));
        assert!(block.contains("local ft_ssh_domains = {"));
        assert!(block.contains("name = 'box'"));
        assert!(block.contains("remote_address = 'box.example'"));
        assert!(block.contains("username = 'alice'"));
        assert!(block.contains("port = 2222"));
        assert!(block.contains("multiplexing = 'WezTerm'"));
        assert!(block.contains(USERVAR_FORWARDING_LUA));
        // Note: STATUS_UPDATE_LUA was removed in v0.2.0 (alt-screen now via escape sequences)
        assert!(block.contains(FT_END_MARKER));
        // Verify additive append pattern (not overwrite)
        assert!(block.contains("table.insert(config.ssh_domains, domain)"));
    }

    #[test]
    fn test_generate_ssh_domains_includes_identity_file() {
        let hosts = vec![SshHost {
            alias: "secure".to_string(),
            hostname: Some("secure.example".to_string()),
            user: Some("deploy".to_string()),
            port: None,
            identity_files: vec![
                "~/.ssh/id_ed25519_deploy".to_string(),
                "~/.ssh/id_rsa_backup".to_string(),
            ],
        }];
        let block = generate_ssh_domains_lua(&hosts, 50_000);
        // Should include first identity file in ssh_option
        assert!(block.contains("ssh_option = {"));
        assert!(block.contains("identityfile = '~/.ssh/id_ed25519_deploy'"));
        // Should NOT include second file (Lua table keys must be unique)
        assert!(!block.contains("id_rsa_backup"));
    }

    #[test]
    fn test_patch_wezterm_config_block_inserts_before_return() {
        let original = r"local wezterm = require 'wezterm'
local config = {}
return config
";
        let file = create_temp_config(original);
        let hosts = vec![SshHost {
            alias: "alpha".to_string(),
            hostname: Some("alpha.example".to_string()),
            user: None,
            port: None,
            identity_files: Vec::new(),
        }];
        let block = generate_ssh_domains_lua(&hosts, 50_000);

        let result = patch_wezterm_config_block_at(file.path(), &block).unwrap();
        assert!(result.modified);

        let patched = fs::read_to_string(file.path()).unwrap();
        let ft_idx = patched.find(FT_BEGIN_MARKER).unwrap();
        let return_idx = patched.find("return config").unwrap();
        assert!(ft_idx < return_idx);
        assert!(patched.contains("alpha.example"));
    }

    #[test]
    fn test_patch_wezterm_config_block_updates_existing_block() {
        let original = r"local wezterm = require 'wezterm'
local config = {}
";
        let file = create_temp_config(original);
        let old_block = generate_ssh_domains_lua(&[], 10_000);
        let new_hosts = vec![SshHost {
            alias: "beta".to_string(),
            hostname: Some("beta.example".to_string()),
            user: Some("dev".to_string()),
            port: Some(2200),
            identity_files: Vec::new(),
        }];
        let new_block = generate_ssh_domains_lua(&new_hosts, 50_000);

        let _ = patch_wezterm_config_block_at(file.path(), &old_block).unwrap();
        let result = patch_wezterm_config_block_at(file.path(), &new_block).unwrap();
        assert!(result.modified);

        let patched = fs::read_to_string(file.path()).unwrap();
        assert_eq!(patched.matches(FT_BEGIN_MARKER).count(), 1);
        assert!(patched.contains("beta.example"));
        assert!(patched.contains("port = 2200"));
    }

    #[test]
    fn test_patch_wezterm_config_block_is_idempotent() {
        let original = r"local wezterm = require 'wezterm'
local config = {}
";
        let file = create_temp_config(original);
        let hosts = vec![SshHost {
            alias: "gamma".to_string(),
            hostname: Some("gamma.example".to_string()),
            user: None,
            port: None,
            identity_files: Vec::new(),
        }];
        let block = generate_ssh_domains_lua(&hosts, 50_000);

        let _ = patch_wezterm_config_block_at(file.path(), &block).unwrap();
        let result = patch_wezterm_config_block_at(file.path(), &block).unwrap();
        assert!(!result.modified);

        let patched = fs::read_to_string(file.path()).unwrap();
        assert_eq!(patched.matches(FT_BEGIN_MARKER).count(), 1);
        assert!(patched.contains("gamma.example"));
    }

    #[test]
    fn test_patch_fixture_missing_inserts_once() {
        let original = setup_fixture("wezterm_missing.lua");
        let file = create_temp_config(original);

        let result = patch_wezterm_config_at(file.path()).unwrap();

        assert!(result.modified);
        assert!(result.backup_path.is_some());

        let patched = fs::read_to_string(file.path()).unwrap();
        assert_eq!(patched.matches(FT_BEGIN_MARKER).count(), 1);
        assert_eq!(patched.matches(FT_END_MARKER).count(), 1);
    }

    #[test]
    fn test_patch_fixture_present_is_idempotent() {
        let original = setup_fixture("wezterm_present.lua");
        let file = create_temp_config(original);

        let result = patch_wezterm_config_at(file.path()).unwrap();

        assert!(!result.modified);
        assert!(result.backup_path.is_none());

        let content_after = fs::read_to_string(file.path()).unwrap();
        assert_eq!(original, content_after);
    }

    #[test]
    fn test_backup_is_created() {
        let original = "local wezterm = require 'wezterm'\n";
        let file = create_temp_config(original);

        let result = patch_wezterm_config_at(file.path()).unwrap();

        assert!(result.modified);
        let backup_path = result.backup_path.unwrap();
        assert!(backup_path.exists());

        // Backup should contain original content
        let backup_content = fs::read_to_string(&backup_path).unwrap();
        assert_eq!(original, backup_content);
    }

    #[test]
    fn test_unpatch_removes_block() {
        let with_block = r"local wezterm = require 'wezterm'
local config = {}

-- FT-BEGIN (do not edit this block)
-- some ft code
-- FT-END

return config
";
        let file = create_temp_config(with_block);

        let result = unpatch_wezterm_config_at(file.path()).unwrap();

        assert!(result.modified);
        let unpatched = fs::read_to_string(file.path()).unwrap();
        assert!(!has_ft_block(&unpatched));
        assert!(unpatched.contains("return config"));
    }

    #[test]
    fn test_unpatch_is_idempotent() {
        let without_block = "local wezterm = require 'wezterm'\n";
        let file = create_temp_config(without_block);

        let result = unpatch_wezterm_config_at(file.path()).unwrap();

        assert!(!result.modified);
        assert!(result.backup_path.is_none());
    }

    #[test]
    fn test_unpatch_errors_on_partial_begin_marker() {
        let content = r"local wezterm = require 'wezterm'
local config = {}

-- FT-BEGIN (do not edit this block)
-- some ft code

return config
";
        let file = create_temp_config(content);

        let err = unpatch_wezterm_config_at(file.path()).unwrap_err();

        assert!(
            err.to_string()
                .contains("begin marker without FT end marker")
        );
        assert_eq!(fs::read_to_string(file.path()).unwrap(), content);
    }

    #[test]
    fn test_unpatch_errors_on_partial_end_marker() {
        let content = r"local wezterm = require 'wezterm'
local config = {}

-- some ft code
-- FT-END

return config
";
        let file = create_temp_config(content);

        let err = unpatch_wezterm_config_at(file.path()).unwrap_err();

        assert!(
            err.to_string()
                .contains("end marker without FT begin marker")
        );
        assert_eq!(fs::read_to_string(file.path()).unwrap(), content);
    }

    #[test]
    fn test_unpatch_errors_on_reversed_markers() {
        let content = r"local wezterm = require 'wezterm'
local config = {}

-- FT-END
-- some ft code
-- FT-BEGIN (do not edit this block)

return config
";
        let file = create_temp_config(content);

        let err = unpatch_wezterm_config_at(file.path()).unwrap_err();

        assert!(err.to_string().contains("markers out of order"));
        assert_eq!(fs::read_to_string(file.path()).unwrap(), content);
    }

    #[test]
    fn test_unpatch_errors_on_duplicate_begin_marker() {
        let content = r"local wezterm = require 'wezterm'
local config = {}

-- FT-BEGIN (do not edit this block)
-- first ft code
-- FT-BEGIN (do not edit this block)
-- second ft code
-- FT-END

return config
";

        assert_setup_error_preserves_file(content, "multiple FT begin markers", |path| {
            unpatch_wezterm_config_at(path)
        });
    }

    #[test]
    fn test_unpatch_errors_on_duplicate_end_marker() {
        let content = r"local wezterm = require 'wezterm'
local config = {}

-- FT-BEGIN (do not edit this block)
-- some ft code
-- FT-END
-- FT-END

return config
";

        assert_setup_error_preserves_file(content, "multiple FT end markers", |path| {
            unpatch_wezterm_config_at(path)
        });
    }

    #[test]
    fn test_extract_ft_block() {
        let content = r"before
-- FT-BEGIN (do not edit this block)
-- code here
-- FT-END
after";

        let block = extract_ft_block(content).unwrap();
        assert!(block.starts_with("-- FT-BEGIN"));
        assert!(block.contains("-- code here"));
        assert!(block.ends_with("-- FT-END"));
    }

    #[test]
    fn test_create_ft_block_format() {
        let block = create_ft_block();

        assert!(block.starts_with(FT_BEGIN_MARKER));
        assert!(block.ends_with(FT_END_MARKER));
        // User-var forwarding snippet
        assert!(block.contains("user-var-changed"));
        assert!(block.contains("ft%-"));
        // Status update snippet should be removed
        assert!(!block.contains("update-status"));
        assert!(!block.contains("--from-status"));
    }

    // =========================================================================
    // Shell Integration Tests
    // =========================================================================

    #[test]
    fn test_has_shell_ft_block_when_present() {
        let content = r"# existing bashrc content
export PATH=$HOME/bin:$PATH

# FT-BEGIN (do not edit this block)
# ft: OSC 133 prompt markers
__ft_prompt_start() { printf '\e]133;A\e\\'; }
# FT-END

# more user config
";
        assert!(has_shell_ft_block(content));
    }

    #[test]
    fn test_has_shell_ft_block_when_absent() {
        let content = r"# existing bashrc content
export PATH=$HOME/bin:$PATH
alias ll='ls -la'
";
        assert!(!has_shell_ft_block(content));
    }

    #[test]
    fn test_has_shell_ft_block_partial_markers() {
        // Only BEGIN marker
        let content1 = "# FT-BEGIN (do not edit this block)\nsome code";
        assert!(!has_shell_ft_block(content1));

        // Only END marker
        let content2 = "some code\n# FT-END";
        assert!(!has_shell_ft_block(content2));

        // END before BEGIN is malformed, not a valid block.
        let content3 = "# FT-END\nsome code\n# FT-BEGIN (do not edit this block)";
        assert!(!has_shell_ft_block(content3));

        // Duplicate markers are ambiguous and therefore not a valid block.
        let content4 = "# FT-BEGIN (do not edit this block)\n# duplicate\n# FT-BEGIN (do not edit this block)\n# FT-END";
        assert!(!has_shell_ft_block(content4));
        let content5 = "# FT-BEGIN (do not edit this block)\n# code\n# FT-END\n# FT-END";
        assert!(!has_shell_ft_block(content5));
    }

    #[test]
    fn test_shell_patch_errors_on_partial_begin_marker() {
        let content = r"# ~/.bashrc
export PATH=$HOME/bin:$PATH

# FT-BEGIN (do not edit this block)
# ft: OSC 133 markers
";
        let file = create_temp_config(content);

        let err = patch_shell_rc_at(file.path(), ShellType::Bash).unwrap_err();

        assert!(
            err.to_string()
                .contains("begin marker without FT end marker")
        );
        assert_eq!(fs::read_to_string(file.path()).unwrap(), content);
    }

    #[test]
    fn test_shell_patch_errors_on_partial_end_marker() {
        let content = r"# ~/.bashrc
export PATH=$HOME/bin:$PATH

# ft: OSC 133 markers
# FT-END
";
        let file = create_temp_config(content);

        let err = patch_shell_rc_at(file.path(), ShellType::Bash).unwrap_err();

        assert!(
            err.to_string()
                .contains("end marker without FT begin marker")
        );
        assert_eq!(fs::read_to_string(file.path()).unwrap(), content);
    }

    #[test]
    fn test_shell_patch_errors_on_reversed_markers() {
        let content = r"# ~/.bashrc
export PATH=$HOME/bin:$PATH

# FT-END
# ft: OSC 133 markers
# FT-BEGIN (do not edit this block)
";
        let file = create_temp_config(content);

        let err = patch_shell_rc_at(file.path(), ShellType::Bash).unwrap_err();

        assert!(err.to_string().contains("markers out of order"));
        assert_eq!(fs::read_to_string(file.path()).unwrap(), content);
    }

    #[test]
    fn test_shell_patch_errors_on_duplicate_begin_marker() {
        let content = r"# ~/.bashrc
export PATH=$HOME/bin:$PATH

# FT-BEGIN (do not edit this block)
# first ft block
# FT-BEGIN (do not edit this block)
# second ft block
# FT-END
";

        assert_setup_error_preserves_file(content, "multiple FT begin markers", |path| {
            patch_shell_rc_at(path, ShellType::Bash)
        });
    }

    #[test]
    fn test_shell_patch_errors_on_duplicate_end_marker() {
        let content = r"# ~/.bashrc
export PATH=$HOME/bin:$PATH

# FT-BEGIN (do not edit this block)
# ft block
# FT-END
# FT-END
";

        assert_setup_error_preserves_file(content, "multiple FT end markers", |path| {
            patch_shell_rc_at(path, ShellType::Bash)
        });
    }

    #[test]
    fn test_shell_patch_inserts_block() {
        let original = r"# ~/.bashrc
export PATH=$HOME/bin:$PATH
";
        let file = create_temp_config(original);

        let result = patch_shell_rc_at(file.path(), ShellType::Bash).unwrap();

        assert!(result.modified);
        assert!(result.backup_path.is_some());

        let patched = fs::read_to_string(file.path()).unwrap();
        assert!(has_shell_ft_block(&patched));
        assert!(patched.contains("OSC 133"));
        assert!(patched.contains("__ft_finish_prompt"));
        assert!(patched.contains("__ft_precmd"));
    }

    #[test]
    fn test_shell_patch_is_idempotent() {
        let original = format!(
            "export EDITOR=vi\n{}\n",
            create_shell_ft_block(ShellType::Bash)
        );
        let file = create_temp_config(&original);
        let result = patch_shell_rc_at(file.path(), ShellType::Bash).unwrap();
        assert!(!result.modified);
        assert!(result.backup_path.is_none());
        assert_eq!(fs::read_to_string(file.path()).unwrap(), original);
    }

    #[test]
    fn test_shell_patch_fixture_missing_inserts_once() {
        let original = setup_fixture("shell_missing.bashrc");
        let file = create_temp_config(original);

        let result = patch_shell_rc_at(file.path(), ShellType::Bash).unwrap();

        assert!(result.modified);
        assert!(result.backup_path.is_some());

        let patched = fs::read_to_string(file.path()).unwrap();
        assert_eq!(patched.matches(FT_BEGIN_MARKER_SHELL).count(), 1);
        assert_eq!(patched.matches(FT_END_MARKER_SHELL).count(), 1);
    }

    #[test]
    fn backups_in_the_same_second_never_overwrite_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let rc = dir.path().join(".bashrc");
        fs::write(&rc, "original\n").unwrap();
        let first = create_backup_at(&rc, "20261127120000").unwrap();
        fs::write(&rc, "patched\n").unwrap();
        let second = create_backup_at(&rc, "20261127120000").unwrap();
        assert_eq!(fs::read_to_string(&first).unwrap(), "original\n");
        assert_eq!(fs::read_to_string(&second).unwrap(), "patched\n");
        assert_eq!(second.file_name().unwrap(), ".bashrc.bak.20261127120000.1");
    }

    #[cfg(unix)]
    #[test]
    fn shell_patch_writes_through_symlinks_and_keeps_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let dotfiles = dir.path().join("dotfiles");
        let home = dir.path().join("home");
        fs::create_dir(&dotfiles).unwrap();
        fs::create_dir_all(home.join(".config")).unwrap();

        // A linked rc file: the link stays and its target gets the block.
        let real = dotfiles.join("bashrc");
        fs::write(&real, "export EDITOR=vim\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
        let rc = home.join(".bashrc");
        symlink(&real, &rc).unwrap();
        assert!(patch_shell_rc_at(&rc, ShellType::Bash).unwrap().modified);
        assert!(fs::symlink_metadata(&rc).unwrap().file_type().is_symlink());
        let patched = fs::read_to_string(&real).unwrap();
        assert!(patched.starts_with("export EDITOR=vim\n"));
        assert_eq!(patched.matches(FT_BEGIN_MARKER_SHELL).count(), 1);
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o640
        );

        // A linked directory, as dotfile managers often do for fish.
        let fish_dir = dotfiles.join("fish");
        fs::create_dir(&fish_dir).unwrap();
        fs::write(fish_dir.join("config.fish"), "set -gx EDITOR vim\n").unwrap();
        symlink(&fish_dir, home.join(".config/fish")).unwrap();
        let fish_rc = home.join(".config/fish/config.fish");
        assert!(
            patch_shell_rc_at(&fish_rc, ShellType::Fish)
                .unwrap()
                .modified
        );
        let linked = fs::symlink_metadata(home.join(".config/fish")).unwrap();
        assert!(linked.file_type().is_symlink());
        let patched = fs::read_to_string(fish_dir.join("config.fish")).unwrap();
        assert_eq!(patched.matches(FT_BEGIN_MARKER_SHELL).count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn shell_patch_leaves_a_read_only_rc_unchanged() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let rc = dir.path().join(".zshrc");
        fs::write(&rc, "export EDITOR=vim\n").unwrap();
        fs::set_permissions(&rc, fs::Permissions::from_mode(0o444)).unwrap();
        let error = patch_shell_rc_at(&rc, ShellType::Zsh).unwrap_err();
        assert!(error.to_string().contains("read-only"), "{error}");
        assert_eq!(fs::read_to_string(&rc).unwrap(), "export EDITOR=vim\n");
    }

    #[test]
    fn shell_patch_upgrades_only_the_old_block_and_preserves_a_backup() {
        let original = setup_fixture("shell_present.bashrc");
        let file = create_temp_config(original);
        let shell = ShellType::Bash;
        let preview = preview_shell_rc_at(file.path(), shell, false).unwrap();
        assert!(preview.would_modify);
        assert_eq!(preview.block.unwrap(), create_shell_ft_block(shell));
        assert_eq!(fs::read_to_string(file.path()).unwrap(), original);
        let result = patch_shell_rc_at(file.path(), shell).unwrap();
        assert!(result.modified);
        assert_eq!(
            fs::read_to_string(result.backup_path.unwrap()).unwrap(),
            original
        );
        let (start, end) = validated_shell_ft_block_bounds(original).unwrap().unwrap();
        let expected = format!(
            "{}{}\n{}",
            &original[..start],
            create_shell_ft_block(shell),
            &original[end..]
        );
        assert_eq!(fs::read_to_string(file.path()).unwrap(), expected);
        assert!(shell_ft_block_is_current(&expected, shell).unwrap());
        assert!(!patch_shell_rc_at(file.path(), shell).unwrap().modified);
    }

    #[test]
    fn shell_update_refuses_markers_embedded_in_user_commands() {
        for source in [
            "echo '# FT-BEGIN (do not edit this block)'\nkeep_this\n# FT-END\n",
            "# FT-BEGIN (do not edit this block)\nkeep_this\n# FT-END and more user text\n",
        ] {
            assert_setup_error_preserves_file(source, "standalone comment lines", |path| {
                patch_shell_rc_at(path, ShellType::Bash)
            });
        }
    }

    #[test]
    fn test_shell_unpatch_removes_block() {
        let with_block = r"# ~/.bashrc
export PATH=$HOME/bin:$PATH

# FT-BEGIN (do not edit this block)
# ft: OSC 133 markers
__ft_prompt_start() { printf '\e]133;A\e\\'; }
# FT-END

alias ll='ls -la'
";
        let file = create_temp_config(with_block);

        let result = unpatch_shell_rc_at(file.path()).unwrap();

        assert!(result.modified);
        assert!(result.backup_path.is_some());
        let unpatched = fs::read_to_string(file.path()).unwrap();
        assert!(!has_shell_ft_block(&unpatched));
        assert!(unpatched.contains("alias ll"));
    }

    #[test]
    fn test_shell_unpatch_nonexistent_file() {
        let path = std::path::Path::new("/tmp/nonexistent_file_ft_test_12345.bashrc");
        let result = unpatch_shell_rc_at(path).unwrap();

        assert!(!result.modified);
        assert!(result.backup_path.is_none());
    }

    #[test]
    fn test_shell_unpatch_errors_on_partial_begin_marker() {
        let content = r"# ~/.bashrc
export PATH=$HOME/bin:$PATH

# FT-BEGIN (do not edit this block)
# ft: OSC 133 markers
";
        let file = create_temp_config(content);

        let err = unpatch_shell_rc_at(file.path()).unwrap_err();

        assert!(
            err.to_string()
                .contains("begin marker without FT end marker")
        );
        assert_eq!(fs::read_to_string(file.path()).unwrap(), content);
    }

    #[test]
    fn test_shell_unpatch_errors_on_partial_end_marker() {
        let content = r"# ~/.bashrc
export PATH=$HOME/bin:$PATH

# ft: OSC 133 markers
# FT-END
";
        let file = create_temp_config(content);

        let err = unpatch_shell_rc_at(file.path()).unwrap_err();

        assert!(
            err.to_string()
                .contains("end marker without FT begin marker")
        );
        assert_eq!(fs::read_to_string(file.path()).unwrap(), content);
    }

    #[test]
    fn test_shell_unpatch_errors_on_reversed_markers() {
        let content = r"# ~/.bashrc
export PATH=$HOME/bin:$PATH

# FT-END
# ft: OSC 133 markers
# FT-BEGIN (do not edit this block)
";
        let file = create_temp_config(content);

        let err = unpatch_shell_rc_at(file.path()).unwrap_err();

        assert!(err.to_string().contains("markers out of order"));
        assert_eq!(fs::read_to_string(file.path()).unwrap(), content);
    }

    #[test]
    fn test_shell_unpatch_errors_on_duplicate_begin_marker() {
        let content = r"# ~/.bashrc
export PATH=$HOME/bin:$PATH

# FT-BEGIN (do not edit this block)
# first ft block
# FT-BEGIN (do not edit this block)
# second ft block
# FT-END
";

        assert_setup_error_preserves_file(content, "multiple FT begin markers", |path| {
            unpatch_shell_rc_at(path)
        });
    }

    #[test]
    fn test_shell_unpatch_errors_on_duplicate_end_marker() {
        let content = r"# ~/.bashrc
export PATH=$HOME/bin:$PATH

# FT-BEGIN (do not edit this block)
# ft block
# FT-END
# FT-END
";

        assert_setup_error_preserves_file(content, "multiple FT end markers", |path| {
            unpatch_shell_rc_at(path)
        });
    }

    #[test]
    fn test_shell_type_from_path() {
        assert_eq!(ShellType::from_path("/bin/bash"), Some(ShellType::Bash));
        assert_eq!(ShellType::from_path("/usr/bin/zsh"), Some(ShellType::Zsh));
        assert_eq!(
            ShellType::from_path("/usr/local/bin/fish"),
            Some(ShellType::Fish)
        );
        assert_eq!(ShellType::from_path("/bin/sh"), None);
        assert_eq!(ShellType::from_path("/bin/dash"), None);
    }

    #[test]
    fn test_shell_type_from_name() {
        assert_eq!(ShellType::from_name("bash"), Some(ShellType::Bash));
        assert_eq!(ShellType::from_name("BASH"), Some(ShellType::Bash));
        assert_eq!(ShellType::from_name("zsh"), Some(ShellType::Zsh));
        assert_eq!(ShellType::from_name("fish"), Some(ShellType::Fish));
        assert_eq!(ShellType::from_name("sh"), None);
    }

    #[test]
    fn test_shell_type_name() {
        assert_eq!(ShellType::Bash.name(), "bash");
        assert_eq!(ShellType::Zsh.name(), "zsh");
        assert_eq!(ShellType::Fish.name(), "fish");
    }

    #[test]
    fn test_shell_osc133_snippets_differ() {
        // Each shell should have a unique snippet
        let bash = ShellType::Bash.osc133_snippet();
        let zsh = ShellType::Zsh.osc133_snippet();
        let fish = ShellType::Fish.osc133_snippet();

        assert_ne!(bash, zsh);
        assert_ne!(bash, fish);
        assert_ne!(zsh, fish);

        // All should contain the OSC 133 escape sequence
        assert!(bash.contains("133;A"));
        assert!(zsh.contains("133;A"));
        assert!(fish.contains("133;A"));
    }

    #[test]
    fn test_shell_patch_creates_file_if_missing() {
        let temp_dir = tempfile::tempdir().unwrap();
        let rc_path = temp_dir.path().join("test.bashrc");

        // File doesn't exist yet
        assert!(!rc_path.exists());

        let result = patch_shell_rc_at(&rc_path, ShellType::Bash).unwrap();

        assert!(result.modified);
        assert!(result.backup_path.is_none()); // No backup for new file
        assert!(rc_path.exists());

        let content = fs::read_to_string(&rc_path).unwrap();
        assert!(has_shell_ft_block(&content));
    }

    #[test]
    fn test_shell_patch_creates_parent_dirs() {
        let temp_dir = tempfile::tempdir().unwrap();
        let rc_path = temp_dir.path().join("subdir/deep/config.fish");

        // Parent dirs don't exist
        assert!(!rc_path.parent().unwrap().exists());

        let result = patch_shell_rc_at(&rc_path, ShellType::Fish).unwrap();

        assert!(result.modified);
        assert!(rc_path.exists());

        let content = fs::read_to_string(&rc_path).unwrap();
        assert!(has_shell_ft_block(&content));
        // Fish snippet should have fish-specific syntax
        assert!(content.contains("--on-event fish_prompt"));
    }

    #[test]
    fn parse_ssh_config_basic_fixture() {
        let fixture = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/ssh_config/basic_config"
        ));
        let hosts = parse_ssh_config(fixture);

        let aliases: Vec<_> = hosts.iter().map(|host| host.alias.as_str()).collect();
        assert_eq!(aliases, vec!["prod", "staging", "dev"]);
        assert!(
            hosts
                .iter()
                .all(|host| !host.alias.contains('*') && !host.alias.contains('?'))
        );

        let prod = &hosts[0];
        assert_eq!(prod.hostname.as_deref(), Some("prod.example.com"));
        assert_eq!(prod.user.as_deref(), Some("ubuntu"));
        assert_eq!(prod.port, Some(2222));
        assert_eq!(
            prod.identity_files,
            vec!["~/.ssh/id_ed25519", "~/.ssh/id_ed25519_work"]
        );
    }

    #[test]
    fn parse_ssh_config_comments_fixture() {
        let fixture = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/ssh_config/comments_config"
        ));
        let hosts = parse_ssh_config(fixture);
        assert_eq!(hosts.len(), 1);

        let host = &hosts[0];
        assert_eq!(host.alias, "test");
        assert_eq!(host.hostname.as_deref(), Some("test.example.com"));
        assert_eq!(host.user.as_deref(), Some("alice"));
        assert_eq!(host.port, Some(2200));
        assert_eq!(host.identity_files, vec!["~/.ssh/id_rsa"]);
    }

    // =========================================================================
    // Setup Wizard Tests
    // =========================================================================

    use crate::environment::{
        ConnectionType, DetectedAgent, DetectedEnvironment, RemoteHost, ShellInfo, SystemInfo,
        WeztermCapabilities, WeztermInfo,
    };
    use crate::patterns::AgentType;
    use chrono::Utc;

    fn make_test_env(
        wezterm_version: Option<&str>,
        shell: Option<&str>,
        osc_133: bool,
        agents: Vec<(AgentType, u64)>,
        remotes: Vec<(&str, ConnectionType)>,
    ) -> DetectedEnvironment {
        DetectedEnvironment {
            wezterm: WeztermInfo {
                version: wezterm_version.map(str::to_string),
                socket_path: wezterm_version
                    .map(|_| std::path::PathBuf::from("/run/user/1000/wezterm-mux")),
                is_running: wezterm_version.is_some(),
                capabilities: WeztermCapabilities::default(),
            },
            shell: ShellInfo {
                shell_path: shell.map(|s| format!("/bin/{s}")),
                shell_type: shell.map(str::to_string),
                version: shell.map(|_| "5.9".to_string()),
                config_file: None,
                osc_133_enabled: osc_133,
            },
            agents: agents
                .into_iter()
                .map(|(at, pid)| DetectedAgent {
                    agent_type: at,
                    pane_id: pid,
                    confidence: 0.7,
                    indicators: vec!["test".into()],
                })
                .collect(),
            remotes: remotes
                .into_iter()
                .map(|(host, ct)| RemoteHost {
                    hostname: host.to_string(),
                    connection_type: ct,
                    pane_ids: vec![1],
                })
                .collect(),
            system: SystemInfo {
                os: "linux".into(),
                arch: "x86_64".into(),
                cpu_count: 8,
                memory_mb: Some(16384),
                load_average: Some(0.5),
                detected_at_epoch_ms: 0,
            },
            detected_at: Utc::now(),
        }
    }

    #[test]
    fn wizard_detect_shows_wezterm() {
        let env = make_test_env(Some("20260101"), Some("zsh"), true, vec![], vec![]);
        let wizard = SetupWizard::new(env);
        let steps = wizard.detect();
        let labels: Vec<&str> = steps.iter().map(|s| s.label.as_str()).collect();
        assert!(labels.contains(&"WezTerm CLI"));
        assert!(labels.contains(&"Shell"));
        assert!(labels.contains(&"OSC 133"));
        assert!(labels.contains(&"System"));

        let wez = steps.iter().find(|s| s.label == "WezTerm CLI").unwrap();
        assert!(wez.ok);
        assert!(wez.detail.contains("20260101"));
    }

    #[test]
    fn wizard_detect_missing_wezterm() {
        let env = make_test_env(None, Some("bash"), false, vec![], vec![]);
        let wizard = SetupWizard::new(env);
        let steps = wizard.detect();
        let wez = steps.iter().find(|s| s.label == "WezTerm CLI").unwrap();
        assert!(!wez.ok);
        assert!(wez.detail.contains("not found"));
    }

    #[test]
    fn wizard_detect_shows_agents() {
        let env = make_test_env(
            Some("20260101"),
            Some("zsh"),
            false,
            vec![(AgentType::Codex, 0), (AgentType::ClaudeCode, 1)],
            vec![],
        );
        let wizard = SetupWizard::new(env);
        let steps = wizard.detect();
        assert_eq!(steps.iter().filter(|s| s.label == "Agent").count(), 2);
    }

    #[test]
    fn wizard_detect_shows_remotes() {
        let env = make_test_env(
            Some("20260101"),
            Some("zsh"),
            false,
            vec![],
            vec![("prod.example.com", ConnectionType::Ssh)],
        );
        let wizard = SetupWizard::new(env);
        let steps = wizard.detect();
        let remote_steps: Vec<_> = steps.iter().filter(|s| s.label == "Remote").collect();
        assert_eq!(remote_steps.len(), 1);
        assert!(remote_steps[0].detail.contains("prod.example.com"));
    }

    #[test]
    fn wizard_generate_config_applies_autoconfig() {
        let env = make_test_env(
            Some("20260101"),
            Some("zsh"),
            true,
            vec![(AgentType::Codex, 0)],
            vec![],
        );
        let wizard = SetupWizard::new(env);
        let config = wizard.generate_config();
        assert_eq!(config.ingest.poll_interval_ms, 100);
        assert_eq!(config.ingest.min_poll_interval_ms, 25);
        assert!(config.patterns.packs.contains(&"builtin:core".to_string()));
        assert!(config.patterns.packs.contains(&"builtin:codex".to_string()));
    }

    #[test]
    fn wizard_generate_config_strict_for_production() {
        let env = make_test_env(
            Some("20260101"),
            Some("zsh"),
            false,
            vec![],
            vec![("web-prod-01", ConnectionType::Ssh)],
        );
        let wizard = SetupWizard::new(env);
        let config = wizard.generate_config();
        assert!(config.safety.rate_limit_per_pane <= 10);
    }

    #[test]
    fn wizard_finish_skip_produces_no_config() {
        let env = make_test_env(None, None, false, vec![], vec![]);
        let wizard = SetupWizard::new(env);
        let result = wizard.finish(WizardChoice::Skip, false, None).unwrap();
        assert!(result.config.is_none());
        assert!(result.config_path.is_none());
    }

    #[test]
    fn wizard_finish_accept_saves_config() {
        let env = make_test_env(Some("20260101"), Some("zsh"), true, vec![], vec![]);
        let wizard = SetupWizard::new(env);

        let temp_dir = tempfile::tempdir().unwrap();
        let config_path = temp_dir.path().join("ft.toml");
        let result = wizard
            .finish(WizardChoice::Accept, false, Some(&config_path))
            .unwrap();

        assert!(result.config.is_some());
        assert_eq!(result.config_path.as_deref(), Some(config_path.as_path()));
        assert!(config_path.exists());

        let saved = fs::read_to_string(&config_path).unwrap();
        assert!(saved.contains("poll_interval_ms"));
    }

    #[test]
    fn wizard_finish_accept_creates_parent_dirs() {
        let env = make_test_env(None, None, false, vec![], vec![]);
        let wizard = SetupWizard::new(env);

        let temp_dir = tempfile::tempdir().unwrap();
        let config_path = temp_dir.path().join("sub").join("deep").join("ft.toml");
        let result = wizard
            .finish(WizardChoice::Accept, false, Some(&config_path))
            .unwrap();

        assert!(config_path.exists());
        assert!(result.config.is_some());
    }

    #[test]
    fn wizard_default_config_save_path_not_none() {
        // On CI/test machines, home dir should generally exist
        if dirs::home_dir().is_some() {
            let path = default_config_save_path();
            assert!(path.is_some());
            let p = path.unwrap();
            assert!(p.to_string_lossy().contains("ft.toml"));
        }
    }

    #[test]
    fn wizard_recommendations_populated() {
        let env = make_test_env(
            Some("20260101"),
            Some("zsh"),
            false,
            vec![(AgentType::Codex, 0)],
            vec![("staging", ConnectionType::Ssh)],
        );
        let wizard = SetupWizard::new(env);
        assert!(!wizard.recommendations().is_empty());
    }

    // =========================================================================
    // Helper Function Tests
    // =========================================================================

    #[test]
    fn strip_inline_comment_no_comment() {
        assert_eq!(strip_inline_comment("Host prod"), "Host prod");
    }

    #[test]
    fn strip_inline_comment_bare_hash() {
        assert_eq!(strip_inline_comment("Host prod # production"), "Host prod ");
    }

    #[test]
    fn strip_inline_comment_leading_hash() {
        assert_eq!(strip_inline_comment("# full line comment"), "");
    }

    #[test]
    fn strip_inline_comment_hash_inside_quotes() {
        assert_eq!(
            strip_inline_comment(r#"HostName "server#1.example.com""#),
            r#"HostName "server#1.example.com""#
        );
    }

    #[test]
    fn strip_inline_comment_hash_inside_single_quotes() {
        assert_eq!(
            strip_inline_comment("HostName 'server#1.example.com'"),
            "HostName 'server#1.example.com'"
        );
    }

    #[test]
    fn strip_inline_comment_hash_after_quoted_value() {
        assert_eq!(strip_inline_comment(r#""value" # comment"#), r#""value" "#);
    }

    #[test]
    fn strip_inline_comment_escaped_quote_inside_double_quotes() {
        let input = "HostName \"server\\\"#1.example.com\" # trailing comment";
        let expected = "HostName \"server\\\"#1.example.com\" ";
        assert_eq!(strip_inline_comment(input), expected);
    }

    #[test]
    fn strip_inline_comment_backslash_in_single_quotes_does_not_escape_quote() {
        let input = "HostName 'server\\' # trailing comment";
        let expected = "HostName 'server\\' ";
        assert_eq!(strip_inline_comment(input), expected);
    }

    #[test]
    fn strip_inline_comment_empty_string() {
        assert_eq!(strip_inline_comment(""), "");
    }

    #[test]
    fn split_key_value_whitespace_separated() {
        let (k, v) = split_key_value("Host prod");
        assert_eq!(k, "Host");
        assert_eq!(v, "prod");
    }

    #[test]
    fn split_key_value_equals_separated() {
        let (k, v) = split_key_value("Host=prod");
        assert_eq!(k, "Host");
        assert_eq!(v, "prod");
    }

    #[test]
    fn split_key_value_whitespace_and_equals() {
        let (k, v) = split_key_value("Host = prod");
        assert_eq!(k, "Host");
        assert_eq!(v, "prod");
    }

    #[test]
    fn split_key_value_key_only() {
        let (k, v) = split_key_value("Host");
        assert_eq!(k, "Host");
        assert_eq!(v, "");
    }

    #[test]
    fn split_key_value_multiple_spaces_in_value() {
        let (k, v) = split_key_value("Host   prod staging");
        assert_eq!(k, "Host");
        assert_eq!(v, "prod staging");
    }

    #[test]
    fn strip_quotes_double() {
        assert_eq!(strip_quotes(r#""hello""#), "hello");
    }

    #[test]
    fn strip_quotes_single() {
        assert_eq!(strip_quotes("'hello'"), "hello");
    }

    #[test]
    fn strip_quotes_no_quotes() {
        assert_eq!(strip_quotes("hello"), "hello");
    }

    #[test]
    fn strip_quotes_mismatched() {
        // Mismatched quote types should not strip
        assert_eq!(strip_quotes(r#""hello'"#), r#""hello'"#);
    }

    #[test]
    fn strip_quotes_empty_string() {
        assert_eq!(strip_quotes(""), "");
    }

    #[test]
    fn strip_quotes_single_char() {
        assert_eq!(strip_quotes("a"), "a");
    }

    #[test]
    fn strip_quotes_empty_quoted() {
        assert_eq!(strip_quotes(r#""""#), "");
    }

    #[test]
    fn lua_escape_backslash() {
        assert_eq!(lua_escape(r"C:\Users"), r"C:\\Users");
    }

    #[test]
    fn lua_escape_single_quote() {
        assert_eq!(lua_escape("it's"), r"it\'s");
    }

    #[test]
    fn lua_escape_newline() {
        assert_eq!(lua_escape("line1\nline2"), r"line1\nline2");
    }

    #[test]
    fn lua_escape_combined() {
        assert_eq!(lua_escape("a\\b'c\nd"), r"a\\b\'c\nd");
    }

    #[test]
    fn lua_escape_no_special() {
        assert_eq!(lua_escape("plain"), "plain");
    }

    #[test]
    fn redact_identity_path_tilde_prefix() {
        assert_eq!(redact_identity_path("~/.ssh/id_ed25519"), "~/id_ed25519");
    }

    #[test]
    fn redact_identity_path_absolute() {
        assert_eq!(redact_identity_path("/home/user/.ssh/id_rsa"), ".../id_rsa");
    }

    #[test]
    fn redact_identity_path_bare_filename() {
        assert_eq!(redact_identity_path("id_rsa"), "id_rsa");
    }

    #[test]
    fn redact_identity_path_windows_style() {
        // On Unix, backslashes are not path separators, so file_name() returns
        // the full string. The function still detects backslash as a separator hint.
        let result = redact_identity_path(r"C:\Users\alice\.ssh\id_rsa");
        assert!(result.starts_with(".../"));
    }

    #[test]
    fn is_wildcard_host_star() {
        assert!(is_wildcard_host("*"));
        assert!(is_wildcard_host("*.example.com"));
    }

    #[test]
    fn is_wildcard_host_question_mark() {
        assert!(is_wildcard_host("host?"));
    }

    #[test]
    fn is_wildcard_host_no_wildcard() {
        assert!(!is_wildcard_host("prod"));
        assert!(!is_wildcard_host("staging.example.com"));
    }

    #[test]
    fn find_return_line_start_simple() {
        let content = "local config = {}\nreturn config\n";
        let idx = find_return_line_start(content).unwrap();
        assert_eq!(&content[idx..idx + 6], "return");
    }

    #[test]
    fn find_return_line_start_no_return() {
        let content = "local config = {}\n";
        assert!(find_return_line_start(content).is_none());
    }

    #[test]
    fn find_return_line_start_last_wins() {
        let content = "return early\nlocal x = 1\nreturn config\n";
        let idx = find_return_line_start(content).unwrap();
        assert!(content[idx..].starts_with("return config"));
    }

    #[test]
    fn find_return_line_start_indented() {
        let content = "  return config\n";
        let idx = find_return_line_start(content).unwrap();
        assert!(content[idx..].contains("return config"));
    }

    #[test]
    fn find_return_line_start_return_as_substring() {
        // "noreturn" should not match (line doesn't start with "return")
        let content = "local noreturn = true\n";
        assert!(find_return_line_start(content).is_none());
    }

    #[test]
    fn insert_ft_block_before_return() {
        let content = "local x = 1\nreturn config\n";
        let block = "-- FT-BEGIN (do not edit this block)\n-- code\n-- FT-END\n";
        let result = insert_ft_block(content, block);
        let ft_pos = result.find("-- FT-BEGIN").unwrap();
        let ret_pos = result.find("return config").unwrap();
        assert!(ft_pos < ret_pos);
    }

    #[test]
    fn insert_ft_block_no_return_trailing_newline() {
        let content = "local x = 1\n";
        let block = "-- FT-BEGIN (do not edit this block)\n-- code\n-- FT-END\n";
        let result = insert_ft_block(content, block);
        assert!(result.contains("-- FT-BEGIN"));
        assert!(result.contains("local x = 1"));
    }

    #[test]
    fn insert_ft_block_no_return_no_trailing_newline() {
        let content = "local x = 1";
        let block = "-- FT-BEGIN (do not edit this block)\n-- code\n-- FT-END\n";
        let result = insert_ft_block(content, block);
        assert!(result.contains("-- FT-BEGIN"));
        assert!(result.contains("local x = 1"));
    }

    #[test]
    fn create_shell_ft_block_bash() {
        let block = create_shell_ft_block(ShellType::Bash);
        assert!(block.starts_with(FT_BEGIN_MARKER_SHELL));
        assert!(block.ends_with(FT_END_MARKER_SHELL));
        assert!(block.contains("__ft_precmd"));
        assert!(block.contains("PROMPT_COMMAND"));
    }

    #[test]
    fn create_shell_ft_block_zsh() {
        let block = create_shell_ft_block(ShellType::Zsh);
        assert!(block.starts_with(FT_BEGIN_MARKER_SHELL));
        assert!(block.ends_with(FT_END_MARKER_SHELL));
        assert!(block.contains("precmd_functions"));
        assert!(block.contains("preexec_functions"));
    }

    #[test]
    fn create_shell_ft_block_fish() {
        let block = create_shell_ft_block(ShellType::Fish);
        assert!(block.starts_with(FT_BEGIN_MARKER_SHELL));
        assert!(block.ends_with(FT_END_MARKER_SHELL));
        assert!(block.contains("--on-event fish_prompt"));
        assert!(block.contains("--on-event fish_preexec"));
    }

    // =========================================================================
    // SshHost Tests
    // =========================================================================

    #[test]
    fn ssh_host_redacted_identity_files() {
        let host = SshHost {
            alias: "prod".into(),
            hostname: Some("prod.example.com".into()),
            user: None,
            port: None,
            identity_files: vec![
                "~/.ssh/id_ed25519".into(),
                "/home/user/.ssh/id_rsa".into(),
                "my_key".into(),
            ],
        };
        let redacted = host.redacted_identity_files();
        assert_eq!(redacted[0], "~/id_ed25519");
        assert_eq!(redacted[1], ".../id_rsa");
        assert_eq!(redacted[2], "my_key");
    }

    #[test]
    fn ssh_host_redacted_identity_files_empty() {
        let host = SshHost {
            alias: "dev".into(),
            hostname: None,
            user: None,
            port: None,
            identity_files: vec![],
        };
        assert!(host.redacted_identity_files().is_empty());
    }

    #[test]
    fn ssh_host_clone_and_eq() {
        let host = SshHost {
            alias: "test".into(),
            hostname: Some("test.example.com".into()),
            user: Some("admin".into()),
            port: Some(22),
            identity_files: vec!["~/.ssh/id_rsa".into()],
        };
        let cloned = host.clone();
        assert_eq!(host, cloned);
    }

    #[test]
    fn ssh_host_debug() {
        let host = SshHost {
            alias: "x".into(),
            hostname: None,
            user: None,
            port: None,
            identity_files: vec![],
        };
        let dbg = format!("{:?}", host);
        assert!(dbg.contains("SshHost"));
        assert!(dbg.contains("alias"));
    }

    // =========================================================================
    // SSH Config Parsing Edge Cases
    // =========================================================================

    #[test]
    fn parse_ssh_config_empty_input() {
        assert!(parse_ssh_config("").is_empty());
    }

    #[test]
    fn parse_ssh_config_comments_only() {
        let input = "# This is a comment\n# Another comment\n";
        assert!(parse_ssh_config(input).is_empty());
    }

    #[test]
    fn parse_ssh_config_wildcard_hosts_skipped() {
        let input = "Host *\n  ServerAliveInterval 60\n\nHost *.example.com\n  User admin\n";
        assert!(parse_ssh_config(input).is_empty());
    }

    #[test]
    fn parse_ssh_config_duplicate_host_merges() {
        let input = "Host myhost\n  User alice\n\nHost myhost\n  Port 2222\n";
        let hosts = parse_ssh_config(input);
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].user.as_deref(), Some("alice"));
        assert_eq!(hosts[0].port, Some(2222));
    }

    #[test]
    fn parse_ssh_config_equals_syntax() {
        let input = "Host myhost\n  HostName=server.example.com\n  User=deploy\n";
        let hosts = parse_ssh_config(input);
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].hostname.as_deref(), Some("server.example.com"));
        assert_eq!(hosts[0].user.as_deref(), Some("deploy"));
    }

    #[test]
    fn parse_ssh_config_quoted_values() {
        let input = "Host myhost\n  HostName \"server.example.com\"\n  User 'deploy'\n";
        let hosts = parse_ssh_config(input);
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].hostname.as_deref(), Some("server.example.com"));
        assert_eq!(hosts[0].user.as_deref(), Some("deploy"));
    }

    #[test]
    fn parse_ssh_config_invalid_port_ignored() {
        let input = "Host myhost\n  Port notaport\n";
        let hosts = parse_ssh_config(input);
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].port, None);
    }

    #[test]
    fn parse_ssh_config_multiple_identity_files() {
        let input = "Host myhost\n  IdentityFile ~/.ssh/id_ed25519\n  IdentityFile ~/.ssh/id_rsa\n";
        let hosts = parse_ssh_config(input);
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].identity_files.len(), 2);
    }

    #[test]
    fn parse_ssh_config_case_insensitive_keys() {
        let input = "Host myhost\n  HOSTNAME server.example.com\n  USER admin\n  PORT 2222\n";
        let hosts = parse_ssh_config(input);
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].hostname.as_deref(), Some("server.example.com"));
        assert_eq!(hosts[0].user.as_deref(), Some("admin"));
        assert_eq!(hosts[0].port, Some(2222));
    }

    #[test]
    fn parse_ssh_config_unknown_directives_ignored() {
        let input = "Host myhost\n  ProxyCommand ssh -W %h:%p bastion\n  HostName actual.host\n";
        let hosts = parse_ssh_config(input);
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].hostname.as_deref(), Some("actual.host"));
    }

    #[test]
    fn parse_ssh_config_multi_alias_host_line() {
        let input = "Host alpha beta\n  HostName shared.example.com\n";
        let hosts = parse_ssh_config(input);
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].alias, "alpha");
        assert_eq!(hosts[1].alias, "beta");
        assert_eq!(hosts[0].hostname.as_deref(), Some("shared.example.com"));
        assert_eq!(hosts[1].hostname.as_deref(), Some("shared.example.com"));
    }

    #[test]
    fn parse_ssh_config_directives_before_first_host_ignored() {
        let input = "ServerAliveInterval 60\n\nHost myhost\n  HostName server.example.com\n";
        let hosts = parse_ssh_config(input);
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].alias, "myhost");
    }

    // =========================================================================
    // generate_ssh_domains_lua Edge Cases
    // =========================================================================

    #[test]
    fn generate_ssh_domains_lua_empty_hosts() {
        let block = generate_ssh_domains_lua(&[], 50_000);
        assert!(block.contains(FT_BEGIN_MARKER));
        assert!(block.contains(FT_END_MARKER));
        assert!(block.contains("config.font = ft_wezterm.font_with_fallback"));
        assert!(block.contains("No SSH hosts found"));
        assert!(!block.contains("ft_ssh_domains"));
    }

    #[test]
    fn generate_ssh_domains_lua_special_chars_escaped() {
        let hosts = vec![SshHost {
            alias: "it's-a-host".into(),
            hostname: Some("host'name.example".into()),
            user: Some("o'brien".into()),
            port: None,
            identity_files: vec![],
        }];
        let block = generate_ssh_domains_lua(&hosts, 10_000);
        assert!(block.contains(r"it\'s-a-host"));
        assert!(block.contains(r"host\'name.example"));
        assert!(block.contains(r"o\'brien"));
    }

    #[test]
    fn generate_ssh_domains_lua_no_port_no_user() {
        let hosts = vec![SshHost {
            alias: "simple".into(),
            hostname: Some("simple.example.com".into()),
            user: None,
            port: None,
            identity_files: vec![],
        }];
        let block = generate_ssh_domains_lua(&hosts, 10_000);
        assert!(block.contains("name = 'simple'"));
        assert!(!block.contains("username"));
        assert!(!block.contains("port ="));
        assert!(!block.contains("ssh_option"));
    }

    #[test]
    fn generate_ssh_domains_lua_hostname_falls_back_to_alias() {
        let hosts = vec![SshHost {
            alias: "myalias".into(),
            hostname: None,
            user: None,
            port: None,
            identity_files: vec![],
        }];
        let block = generate_ssh_domains_lua(&hosts, 10_000);
        assert!(block.contains("remote_address = 'myalias'"));
    }

    // =========================================================================
    // Trait Coverage
    // =========================================================================

    #[test]
    fn shell_type_copy_clone() {
        let s = ShellType::Bash;
        let s2 = s; // Copy
        let s3 = s;
        assert_eq!(s, s2);
        assert_eq!(s, s3);
    }

    #[test]
    fn shell_type_debug() {
        assert_eq!(format!("{:?}", ShellType::Bash), "Bash");
        assert_eq!(format!("{:?}", ShellType::Zsh), "Zsh");
        assert_eq!(format!("{:?}", ShellType::Fish), "Fish");
    }

    #[test]
    fn shell_type_eq_ne() {
        assert_eq!(ShellType::Bash, ShellType::Bash);
        assert_ne!(ShellType::Bash, ShellType::Zsh);
        assert_ne!(ShellType::Zsh, ShellType::Fish);
    }

    #[cfg(unix)]
    #[test]
    fn shell_rc_locations_follow_the_shells_startup_directories() {
        let home = Some(Path::new("/home/operator"));
        let zdotdir = Some(Path::new("/home/operator/dotfiles/zsh"));
        let xdg = Some(Path::new("/home/operator/preferences"));
        let resolve = |shell: ShellType| shell.rc_file_path_in(home, zdotdir, xdg).unwrap();
        assert_eq!(
            resolve(ShellType::Bash),
            Path::new("/home/operator/.bashrc")
        );
        assert_eq!(
            resolve(ShellType::Zsh),
            Path::new("/home/operator/dotfiles/zsh/.zshrc")
        );
        assert_eq!(
            resolve(ShellType::Fish),
            Path::new("/home/operator/preferences/fish/config.fish")
        );
        assert_eq!(
            ShellType::Zsh.rc_file_path_in(home, None, xdg).unwrap(),
            Path::new("/home/operator/.zshrc")
        );
        assert!(
            ShellType::Zsh
                .rc_file_path_in(home, Some(Path::new("")), None)
                .is_none()
        );
        assert_eq!(
            ShellType::Fish
                .rc_file_path_in(home, None, Some(Path::new("")))
                .unwrap(),
            Path::new("/home/operator/.config/fish/config.fish")
        );
        assert_eq!(
            ShellType::Fish
                .rc_file_path_in(None, None, Some(Path::new("settings")))
                .unwrap(),
            Path::new("settings/fish/config.fish")
        );
    }

    #[test]
    fn shell_type_rc_file_path_differs_per_shell() {
        if dirs::home_dir().is_some() {
            let bash_rc = ShellType::Bash.rc_file_path().unwrap();
            let zsh_rc = ShellType::Zsh.rc_file_path().unwrap();
            let fish_rc = ShellType::Fish.rc_file_path().unwrap();
            assert!(bash_rc.to_string_lossy().contains(".bashrc"));
            assert!(zsh_rc.to_string_lossy().contains(".zshrc"));
            assert!(fish_rc.to_string_lossy().contains("config.fish"));
            assert_ne!(bash_rc, zsh_rc);
            assert_ne!(zsh_rc, fish_rc);
        }
    }

    #[test]
    fn patch_result_debug_clone() {
        let pr = PatchResult {
            config_path: PathBuf::from("/tmp/test"),
            backup_path: Some(PathBuf::from("/tmp/test.bak")),
            modified: true,
            message: "test".into(),
        };
        let cloned = pr.clone();
        assert_eq!(pr.modified, cloned.modified);
        assert_eq!(pr.config_path, cloned.config_path);
        let dbg = format!("{:?}", pr);
        assert!(dbg.contains("PatchResult"));
    }

    #[test]
    fn detection_step_debug_clone() {
        let step = DetectionStep {
            label: "Test".into(),
            ok: true,
            detail: "all good".into(),
        };
        let cloned = step.clone();
        assert_eq!(step.label, cloned.label);
        assert_eq!(step.ok, cloned.ok);
        let dbg = format!("{:?}", step);
        assert!(dbg.contains("DetectionStep"));
    }

    #[test]
    fn wizard_choice_copy_clone_eq() {
        let a = WizardChoice::Accept;
        let b = a; // Copy
        let c = a;
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert_ne!(WizardChoice::Accept, WizardChoice::Skip);
    }

    #[test]
    fn wizard_choice_debug() {
        assert_eq!(format!("{:?}", WizardChoice::Accept), "Accept");
        assert_eq!(format!("{:?}", WizardChoice::Skip), "Skip");
    }

    #[test]
    fn wizard_result_debug_clone() {
        let wr = WizardResult {
            steps: vec![],
            recommendations: vec![],
            config: None,
            config_path: None,
            patches: vec![],
        };
        let cloned = wr.clone();
        assert_eq!(wr.steps.len(), cloned.steps.len());
        let dbg = format!("{:?}", wr);
        assert!(dbg.contains("WizardResult"));
    }

    // =========================================================================
    // Constants Validation
    // =========================================================================

    #[test]
    fn marker_constants_valid() {
        assert!(FT_BEGIN_MARKER.starts_with("-- FT-BEGIN"));
        assert_eq!(FT_END_MARKER, "-- FT-END");
        assert!(FT_BEGIN_MARKER_SHELL.starts_with("# FT-BEGIN"));
        assert_eq!(FT_END_MARKER_SHELL, "# FT-END");
    }

    #[test]
    fn uservar_forwarding_lua_content() {
        assert!(USERVAR_FORWARDING_LUA.contains("user-var-changed"));
        assert!(USERVAR_FORWARDING_LUA.contains("ft%-"));
        assert!(USERVAR_FORWARDING_LUA.contains("background_child_process"));
    }

    // =========================================================================
    // extract_ft_block Edge Cases
    // =========================================================================

    #[test]
    fn extract_ft_block_no_markers() {
        assert!(extract_ft_block("just some content").is_none());
    }

    #[test]
    fn extract_ft_block_reversed_markers() {
        // END before BEGIN should return None
        let content = "-- FT-END\nsome code\n-- FT-BEGIN (do not edit this block)\n";
        assert!(extract_ft_block(content).is_none());
    }

    #[test]
    fn extract_ft_block_checked_preserves_marker_errors() {
        let content = "-- FT-END\nsome code\n-- FT-BEGIN (do not edit this block)\n";
        let err = extract_ft_block_checked(content).unwrap_err();
        assert!(err.to_string().contains("markers out of order"));

        let duplicate_begin = "-- FT-BEGIN (do not edit this block)\n-- one\n-- FT-BEGIN (do not edit this block)\n-- FT-END\n";
        let err = extract_ft_block_checked(duplicate_begin).unwrap_err();
        assert!(err.to_string().contains("multiple FT begin markers"));

        let duplicate_end = "-- FT-BEGIN (do not edit this block)\n-- one\n-- FT-END\n-- FT-END\n";
        let err = extract_ft_block_checked(duplicate_end).unwrap_err();
        assert!(err.to_string().contains("multiple FT end markers"));
    }

    #[test]
    fn extract_ft_block_duplicate_markers() {
        let duplicate_begin = "-- FT-BEGIN (do not edit this block)\n-- one\n-- FT-BEGIN (do not edit this block)\n-- FT-END\n";
        assert!(extract_ft_block(duplicate_begin).is_none());

        let duplicate_end = "-- FT-BEGIN (do not edit this block)\n-- one\n-- FT-END\n-- FT-END\n";
        assert!(extract_ft_block(duplicate_end).is_none());
    }

    #[test]
    fn extract_ft_block_end_without_newline() {
        let content = "-- FT-BEGIN (do not edit this block)\n-- code\n-- FT-END";
        let block = extract_ft_block(content).unwrap();
        assert!(block.starts_with("-- FT-BEGIN"));
        assert!(block.ends_with("-- FT-END"));
    }

    // =========================================================================
    // patch_wezterm_config_block_at Validation
    // =========================================================================

    #[test]
    fn patch_wezterm_config_block_missing_markers_error() {
        let original = "local x = 1\n";
        let file = create_temp_config(original);
        let bad_block = "no markers here";
        let result = patch_wezterm_config_block_at(file.path(), bad_block);
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("marker"));
    }

    #[test]
    fn patch_wezterm_config_block_reversed_generated_markers_error() {
        let original = "local x = 1\n";
        let file = create_temp_config(original);
        let bad_block = "-- FT-END\nbad block\n-- FT-BEGIN (do not edit this block)\n";

        let result = patch_wezterm_config_block_at(file.path(), bad_block);

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("out of order"));
        assert_eq!(fs::read_to_string(file.path()).unwrap(), original);
    }

    #[test]
    fn patch_wezterm_config_block_duplicate_generated_markers_error() {
        let original = "local x = 1\n";
        let file = create_temp_config(original);
        let bad_block = "-- FT-BEGIN (do not edit this block)\nfirst\n-- FT-BEGIN (do not edit this block)\nsecond\n-- FT-END\n";

        let result = patch_wezterm_config_block_at(file.path(), bad_block);

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("multiple FT begin markers")
        );
        assert_eq!(fs::read_to_string(file.path()).unwrap(), original);
    }

    #[test]
    fn patch_wezterm_config_block_reversed_existing_markers_error() {
        let content = r"local wezterm = require 'wezterm'
local config = {}

-- FT-END
-- some ft code
-- FT-BEGIN (do not edit this block)

return config
";
        let file = create_temp_config(content);
        let block = create_ft_block();

        let err = patch_wezterm_config_block_at(file.path(), &block).unwrap_err();

        assert!(err.to_string().contains("markers out of order"));
        assert_eq!(fs::read_to_string(file.path()).unwrap(), content);
    }

    #[test]
    fn patch_wezterm_config_block_duplicate_existing_markers_error() {
        let content = r"local wezterm = require 'wezterm'
local config = {}

-- FT-BEGIN (do not edit this block)
-- first ft code
-- FT-BEGIN (do not edit this block)
-- second ft code
-- FT-END

return config
";
        let block = create_ft_block();

        assert_setup_error_preserves_file(content, "multiple FT begin markers", |path| {
            patch_wezterm_config_block_at(path, &block)
        });
    }

    // =========================================================================
    // Wizard Accessors
    // =========================================================================

    #[test]
    fn wizard_environment_accessor() {
        let env = make_test_env(Some("20260101"), Some("zsh"), true, vec![], vec![]);
        let wizard = SetupWizard::new(env);
        assert_eq!(
            wizard.environment().wezterm.version.as_deref(),
            Some("20260101")
        );
    }

    #[test]
    fn wizard_auto_config_accessor() {
        let env = make_test_env(Some("20260101"), Some("zsh"), true, vec![], vec![]);
        let wizard = SetupWizard::new(env);
        let ac = wizard.auto_config();
        assert!(ac.poll_interval_ms > 0);
    }

    // =========================================================================
    // Shell Snippet Content Validation
    // =========================================================================

    #[test]
    fn bash_snippet_has_all_markers() {
        let snippet = ShellType::Bash.osc133_snippet();
        assert!(snippet.contains("133;A")); // prompt start
        assert!(snippet.contains("133;B")); // command/input start
        assert!(snippet.contains("133;C")); // output start
        assert!(snippet.contains("133;D")); // command end
        assert!(snippet.contains("]7;file://")); // current working directory
        assert!(snippet.contains("__ft_precmd"));
        assert!(snippet.contains("__ft_preexec"));
    }

    #[test]
    fn zsh_snippet_uses_hook_arrays() {
        let snippet = ShellType::Zsh.osc133_snippet();
        assert!(snippet.contains("133;B"));
        assert!(snippet.contains("133;C"));
        assert!(snippet.contains("]7;file://"));
        assert!(snippet.contains("precmd_functions"));
        assert!(snippet.contains("preexec_functions"));
        // Should NOT use bash-specific PROMPT_COMMAND
        assert!(!snippet.contains("PROMPT_COMMAND"));
    }

    #[test]
    fn fish_snippet_uses_events() {
        let snippet = ShellType::Fish.osc133_snippet();
        assert!(snippet.contains("133;B"));
        assert!(snippet.contains("133;C"));
        assert!(snippet.contains("]7;file://"));
        assert!(snippet.contains("--on-event fish_prompt"));
        assert!(snippet.contains("--on-event fish_preexec"));
        assert!(snippet.contains("--on-event fish_postexec"));
        // Fish uses $status not $?
        assert!(snippet.contains("$status"));
    }
}
