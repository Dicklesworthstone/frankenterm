//! `ft config` and `ft config profile` subcommands (extracted from `main.rs`
//! under `ft-mgy5t2.25` / `ft-xxfwy.26`).

use std::path::{Path, PathBuf};

use clap::Subcommand;

#[derive(Subcommand)]
pub(crate) enum ConfigCommands {
    /// Initialize configuration (creates default config if absent)
    Init {
        /// Overwrite existing config (dangerous)
        #[arg(long)]
        force: bool,

        /// Custom config path (default: ./ft.toml or ~/.config/ft/ft.toml)
        #[arg(long)]
        path: Option<String>,
    },

    /// Validate configuration file (schema + semantic checks)
    Validate {
        /// Custom config path to validate
        #[arg(long)]
        path: Option<String>,

        /// Strict validation (fail on warnings)
        #[arg(long)]
        strict: bool,
    },

    /// Show current configuration
    Show {
        /// Show effective config including resolved paths
        #[arg(long)]
        effective: bool,

        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Custom config path
        #[arg(long)]
        path: Option<String>,
    },

    /// Set a configuration value
    Set {
        /// Configuration key (dot notation, e.g., "general.log_level")
        key: String,

        /// Value to set
        value: String,

        /// Preview changes without applying
        #[arg(long)]
        dry_run: bool,

        /// Custom config path
        #[arg(long)]
        path: Option<String>,
    },

    /// Export configuration to a TOML file
    Export {
        /// Output path (default: stdout)
        #[arg(long, short = 'o')]
        output: Option<String>,

        /// Output as JSON instead of TOML
        #[arg(long)]
        json: bool,

        /// Source config path
        #[arg(long)]
        path: Option<String>,
    },

    /// Import configuration from a TOML file
    Import {
        /// Path to the config file to import
        source: String,

        /// Preview changes without applying
        #[arg(long)]
        dry_run: bool,

        /// Replace entire config instead of merging
        #[arg(long)]
        replace: bool,

        /// Skip confirmation prompt
        #[arg(long)]
        yes: bool,

        /// Target config path
        #[arg(long)]
        path: Option<String>,
    },

    /// Manage configuration profiles (overlays)
    Profile {
        #[command(subcommand)]
        command: ConfigProfileCommands,
    },
}

#[derive(Subcommand)]
pub(crate) enum ConfigProfileCommands {
    /// List available config profiles
    List {
        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Custom config path
        #[arg(long)]
        path: Option<String>,
    },

    /// Show the diff between base config and a profile overlay
    Diff {
        /// Profile name
        name: String,

        /// Custom config path
        #[arg(long)]
        path: Option<String>,
    },

    /// Create a new profile from the current config or another profile
    Create {
        /// Profile name
        name: String,

        /// Source profile name or "current" (default)
        #[arg(long, default_value = "current")]
        from: String,

        /// Optional description stored in manifest
        #[arg(long)]
        description: Option<String>,

        /// Overwrite existing profile file
        #[arg(long)]
        force: bool,

        /// Custom config path
        #[arg(long)]
        path: Option<String>,
    },

    /// Apply a profile overlay to the base config
    Apply {
        /// Profile name
        name: String,

        /// Preview changes without applying
        #[arg(long)]
        dry_run: bool,

        /// Custom config path
        #[arg(long)]
        path: Option<String>,
    },

    /// Roll back to the previous config saved before profile apply
    Rollback {
        /// Skip confirmation prompt
        #[arg(long)]
        yes: bool,

        /// Custom config path
        #[arg(long)]
        path: Option<String>,
    },
}

pub(crate) fn resolve_config_path_for_edit(cli_config: Option<&str>) -> PathBuf {
    if let Some(path) = cli_config {
        return PathBuf::from(path);
    }

    let cwd_config = PathBuf::from("ft.toml");
    if cwd_config.exists() {
        return cwd_config;
    }

    frankenterm_core::config::default_config_dir().join("ft.toml")
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ConfigProfileApplyMeta {
    profile: String,
    applied_at: u64,
    backup_path: String,
    config_path: String,
}

fn profile_backup_path(config_path: &Path) -> PathBuf {
    config_path.with_extension("toml.profile.bak")
}

fn profile_meta_path(config_path: &Path) -> PathBuf {
    config_path.with_extension("toml.profile.meta.json")
}

pub(crate) fn merge_toml_documents(base: &str, overlay: &str) -> anyhow::Result<String> {
    let mut base_doc = base
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| anyhow::anyhow!("Failed to parse base config: {e}"))?;
    let overlay_doc = overlay
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| anyhow::anyhow!("Failed to parse profile overlay: {e}"))?;

    let overlay_table = overlay_doc.as_table();
    let base_table = base_doc.as_table_mut();
    merge_toml_tables(base_table, overlay_table);

    Ok(base_doc.to_string())
}

fn merge_toml_tables(target: &mut toml_edit::Table, overlay: &toml_edit::Table) {
    for (key, overlay_item) in overlay {
        if let Some(target_item) = target.get_mut(key) {
            merge_toml_item(target_item, overlay_item);
        } else {
            target.insert(key, overlay_item.clone());
        }
    }
}

fn merge_toml_item(target: &mut toml_edit::Item, overlay: &toml_edit::Item) {
    if let (toml_edit::Item::Table(target_table), toml_edit::Item::Table(overlay_table)) =
        (&mut *target, overlay)
    {
        merge_toml_tables(target_table, overlay_table);
        return;
    }
    *target = overlay.clone();
}

fn update_profile_manifest_on_create(
    manifest: &mut frankenterm_core::config_profiles::ConfigProfileManifest,
    name: &str,
    rel_path: &str,
    description: Option<String>,
    timestamp_ms: u64,
) {
    if let Some(entry) = manifest
        .profiles
        .iter_mut()
        .find(|entry| entry.name == name)
    {
        entry.path = rel_path.to_string();
        if description.is_some() {
            entry.description = description;
        }
        entry.updated_at = Some(timestamp_ms);
        entry.created_at = entry.created_at.or(Some(timestamp_ms));
        return;
    }

    manifest.profiles.push(
        frankenterm_core::config_profiles::ConfigProfileManifestEntry {
            name: name.to_string(),
            path: rel_path.to_string(),
            description,
            created_at: Some(timestamp_ms),
            updated_at: Some(timestamp_ms),
            last_applied_at: None,
        },
    );
    manifest.profiles.sort_by(|a, b| a.name.cmp(&b.name));
}

pub(crate) fn handle_config_profile_command(
    command: ConfigProfileCommands,
    cli_config: Option<&str>,
) -> anyhow::Result<()> {
    match command {
        ConfigProfileCommands::List { json, path } => {
            let config_path = if let Some(p) = path {
                PathBuf::from(p)
            } else {
                resolve_config_path_for_edit(cli_config)
            };
            let profiles_dir =
                frankenterm_core::config_profiles::resolve_profiles_dir(Some(&config_path));
            let profiles = frankenterm_core::config_profiles::list_profiles(&profiles_dir)?;

            if json {
                println!("{}", serde_json::to_string_pretty(&profiles)?);
                return Ok(());
            }

            println!("Config profiles:");
            for profile in profiles {
                let description = profile.description.unwrap_or_default();
                let suffix = if profile.implicit {
                    "(implicit)".to_string()
                } else if let Some(path) = profile.path {
                    format!("({path})")
                } else {
                    String::new()
                };
                if description.is_empty() {
                    if suffix.is_empty() {
                        println!("  {}", profile.name);
                    } else {
                        println!("  {} {suffix}", profile.name);
                    }
                } else if suffix.is_empty() {
                    println!("  {} - {description}", profile.name);
                } else {
                    println!("  {} - {description} {suffix}", profile.name);
                }
            }
        }

        ConfigProfileCommands::Diff { name, path } => {
            let config_path = if let Some(p) = path {
                PathBuf::from(p)
            } else {
                resolve_config_path_for_edit(cli_config)
            };

            let (base_toml, merged_toml) = load_and_merge_config_profile(&config_path, &name)?;

            let diff_lines = compute_config_diff(&base_toml, &merged_toml);
            if diff_lines.is_empty() {
                println!("No changes detected — profile produces identical config.");
                return Ok(());
            }

            println!(
                "Profile diff ({} change{}):",
                diff_lines.len(),
                if diff_lines.len() == 1 { "" } else { "s" }
            );
            for line in diff_lines {
                println!("  {line}");
            }
        }

        ConfigProfileCommands::Apply {
            name,
            dry_run,
            path,
        } => {
            let config_path = if let Some(p) = path {
                PathBuf::from(p)
            } else {
                resolve_config_path_for_edit(cli_config)
            };

            let (base_toml, merged_toml) = load_and_merge_config_profile(&config_path, &name)?;

            let diff_lines = compute_config_diff(&base_toml, &merged_toml);
            if diff_lines.is_empty() {
                println!("No changes detected — profile produces identical config.");
                return Ok(());
            }

            println!(
                "Profile apply preview ({} change{}):",
                diff_lines.len(),
                if diff_lines.len() == 1 { "" } else { "s" }
            );
            for line in &diff_lines {
                println!("  {line}");
            }

            if dry_run {
                println!("\n(dry run — no changes applied)");
                println!("Config file: {}", config_path.display());
                return Ok(());
            }

            let backup_path = profile_backup_path(&config_path);
            frankenterm_core::lock::write_file_atomic(&backup_path, base_toml.as_bytes())?;

            frankenterm_core::lock::write_file_atomic(&config_path, merged_toml.as_bytes())?;

            let applied_at = u64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis(),
            )
            .unwrap_or(u64::MAX);

            let meta = ConfigProfileApplyMeta {
                profile: name.clone(),
                applied_at,
                backup_path: backup_path.display().to_string(),
                config_path: config_path.display().to_string(),
            };
            let meta_path = profile_meta_path(&config_path);
            let meta_json = serde_json::to_string_pretty(&meta)?;
            frankenterm_core::lock::write_file_atomic(&meta_path, meta_json.as_bytes())?;

            let profiles_dir =
                frankenterm_core::config_profiles::resolve_profiles_dir(Some(&config_path));
            let mut manifest = match frankenterm_core::config_profiles::load_manifest(&profiles_dir)
            {
                Ok(Some(manifest)) => manifest,
                Ok(None) => frankenterm_core::config_profiles::scan_profiles(&profiles_dir)?,
                Err(err) => {
                    eprintln!(
                        "Warning: failed to read config profile manifest: {err}. Scanning directory."
                    );
                    frankenterm_core::config_profiles::scan_profiles(&profiles_dir)?
                }
            };

            let (canonical, _path, rel_path) =
                frankenterm_core::config_profiles::resolve_profile_path(
                    &profiles_dir,
                    Some(&manifest),
                    &name,
                )?;
            frankenterm_core::config_profiles::touch_last_applied(
                &mut manifest,
                &canonical,
                &rel_path,
                applied_at,
            );
            frankenterm_core::config_profiles::write_manifest(&profiles_dir, &manifest)?;

            println!("Applied profile '{canonical}' to {}", config_path.display());
            println!("Backup saved to: {}", backup_path.display());
        }

        ConfigProfileCommands::Create {
            name,
            from,
            description,
            force,
            path,
        } => {
            let config_path = if let Some(p) = path {
                PathBuf::from(p)
            } else {
                resolve_config_path_for_edit(cli_config)
            };

            let profiles_dir =
                frankenterm_core::config_profiles::resolve_profiles_dir(Some(&config_path));
            if !profiles_dir.exists() {
                std::fs::create_dir_all(&profiles_dir)?;
            }

            let canonical = frankenterm_core::config_profiles::canonicalize_profile_name(&name)?;
            if canonical == "default" {
                anyhow::bail!("Profile name 'default' is reserved");
            }

            let manifest = match frankenterm_core::config_profiles::load_manifest(&profiles_dir) {
                Ok(Some(manifest)) => Some(manifest),
                Ok(None) => Some(frankenterm_core::config_profiles::scan_profiles(
                    &profiles_dir,
                )?),
                Err(err) => {
                    eprintln!(
                        "Warning: failed to read config profile manifest: {err}. Scanning directory."
                    );
                    Some(frankenterm_core::config_profiles::scan_profiles(
                        &profiles_dir,
                    )?)
                }
            };

            let (_canonical, profile_path, rel_path) =
                frankenterm_core::config_profiles::resolve_profile_path(
                    &profiles_dir,
                    manifest.as_ref(),
                    &canonical,
                )?;

            if profile_path.exists() && !force {
                anyhow::bail!(
                    "Profile already exists at {}. Use --force to overwrite.",
                    profile_path.display()
                );
            }

            let source_toml = match from.trim() {
                "current" => {
                    if config_path.exists() {
                        frankenterm_core::lock::read_file_to_string_bounded(
                            &config_path,
                            4 * 1024 * 1024,
                        )?
                    } else {
                        generate_default_config_toml()
                    }
                }
                "empty" => String::new(),
                other => {
                    let source_name =
                        frankenterm_core::config_profiles::canonicalize_profile_name(other)?;
                    let (_name, source_path, _) =
                        frankenterm_core::config_profiles::resolve_profile_path(
                            &profiles_dir,
                            manifest.as_ref(),
                            &source_name,
                        )?;
                    if !source_path.exists() {
                        anyhow::bail!(
                            "Source profile '{source_name}' not found at {}",
                            source_path.display()
                        );
                    }
                    frankenterm_core::lock::read_file_to_string_bounded(
                        &source_path,
                        4 * 1024 * 1024,
                    )?
                }
            };

            if !source_toml.trim().is_empty() {
                frankenterm_core::config::Config::from_toml(&source_toml)?;
            }

            frankenterm_core::lock::write_file_atomic_with_policy(
                &profile_path,
                source_toml.as_bytes(),
                frankenterm_core::lock::AtomicWritePolicy::default().with_require_absent(!force),
            )?;

            let applied_at = u64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis(),
            )
            .unwrap_or(u64::MAX);

            let mut updated_manifest = manifest.unwrap_or_default();
            update_profile_manifest_on_create(
                &mut updated_manifest,
                &canonical,
                &rel_path,
                description,
                applied_at,
            );
            frankenterm_core::config_profiles::write_manifest(&profiles_dir, &updated_manifest)?;

            println!(
                "Created profile '{canonical}' at {}",
                profile_path.display()
            );
        }

        ConfigProfileCommands::Rollback { yes, path } => {
            let config_path = if let Some(p) = path {
                PathBuf::from(p)
            } else {
                resolve_config_path_for_edit(cli_config)
            };
            let backup_path = profile_backup_path(&config_path);
            if !backup_path.exists() {
                anyhow::bail!("No profile backup found at {}", backup_path.display());
            }

            if !yes {
                println!(
                    "This will overwrite {} with the backup from {}.",
                    config_path.display(),
                    backup_path.display()
                );
                if let Ok(meta) = frankenterm_core::lock::read_file_to_string_bounded(
                    &profile_meta_path(&config_path),
                    1024 * 1024,
                ) && let Ok(parsed) = serde_json::from_str::<ConfigProfileApplyMeta>(&meta)
                {
                    println!(
                        "Last applied profile: {} (applied_at {} ms)",
                        parsed.profile, parsed.applied_at
                    );
                }
                if !crate::prompt_confirm("Continue rollback? [y/N]: ")? {
                    println!("Aborted.");
                    return Ok(());
                }
            }

            let backup_contents =
                frankenterm_core::lock::read_file_to_string_bounded(&backup_path, 4 * 1024 * 1024)?;
            frankenterm_core::lock::write_file_atomic(&config_path, backup_contents.as_bytes())?;
            println!("Rollback complete: {}", config_path.display());
        }
    }

    Ok(())
}

pub(crate) fn load_and_merge_config_profile(
    config_path: &Path,
    profile_name: &str,
) -> anyhow::Result<(String, String)> {
    use frankenterm_core::config::Config;

    let base_toml = if config_path.exists() {
        frankenterm_core::lock::read_file_to_string_bounded(config_path, 4 * 1024 * 1024)?
    } else {
        generate_default_config_toml()
    };

    let profiles_dir = frankenterm_core::config_profiles::resolve_profiles_dir(Some(config_path));
    let manifest = match frankenterm_core::config_profiles::load_manifest(&profiles_dir) {
        Ok(Some(manifest)) => Some(manifest),
        Ok(None) => Some(frankenterm_core::config_profiles::scan_profiles(
            &profiles_dir,
        )?),
        Err(err) => {
            eprintln!(
                "Warning: failed to read config profile manifest: {err}. Scanning directory."
            );
            Some(frankenterm_core::config_profiles::scan_profiles(
                &profiles_dir,
            )?)
        }
    };

    let canonical = frankenterm_core::config_profiles::canonicalize_profile_name(profile_name)?;
    if canonical == "default" {
        return Ok((base_toml.clone(), base_toml));
    }

    let (canonical, profile_path, _rel_path) =
        frankenterm_core::config_profiles::resolve_profile_path(
            &profiles_dir,
            manifest.as_ref(),
            &canonical,
        )?;
    if !profile_path.exists() {
        anyhow::bail!(
            "Profile '{canonical}' not found at {}",
            profile_path.display()
        );
    }

    let overlay_toml =
        frankenterm_core::lock::read_file_to_string_bounded(&profile_path, 4 * 1024 * 1024)?;
    let merged_toml = merge_toml_documents(&base_toml, &overlay_toml)?;

    Config::from_toml(&merged_toml)?;

    Ok((base_toml, merged_toml))
}

/// Handle `ft config` subcommands
pub(crate) async fn handle_config_command(
    command: ConfigCommands,
    cli_config: Option<&str>,
    cli_workspace: Option<&str>,
) -> anyhow::Result<()> {
    use frankenterm_core::config::{Config, ConfigOverrides};

    match command {
        ConfigCommands::Init { force, path } => {
            // Determine config path
            let config_path = if let Some(p) = path {
                PathBuf::from(p)
            } else if let Some(p) = cli_config {
                PathBuf::from(p)
            } else {
                // Default: ./ft.toml, fallback to ~/.config/ft/ft.toml
                let cwd_config = PathBuf::from("ft.toml");
                if cwd_config.exists() && !force {
                    anyhow::bail!(
                        "Config file already exists at {}. Use --force to overwrite.",
                        cwd_config.display()
                    );
                }
                if cwd_config.exists() || std::env::current_dir().is_ok() {
                    cwd_config
                } else {
                    frankenterm_core::config::default_config_dir().join("ft.toml")
                }
            };

            // Check if exists
            if config_path.exists() && !force {
                anyhow::bail!(
                    "Config file already exists at {}. Use --force to overwrite.",
                    config_path.display()
                );
            }

            // Write default config atomically (fail-closed if target appeared concurrently).
            let toml_content = generate_default_config_toml();
            frankenterm_core::lock::write_file_atomic_with_policy(
                &config_path,
                toml_content.as_bytes(),
                frankenterm_core::lock::AtomicWritePolicy::default().with_require_absent(!force),
            )?;

            println!("Created config at: {}", config_path.display());
            println!();
            println!("Edit this file to customize FrankenTerm behavior.");
            println!("Run `ft config validate` to check for errors.");
        }

        ConfigCommands::Validate { path, strict } => {
            // Find config
            let config_path = if let Some(p) = path {
                Some(PathBuf::from(p))
            } else {
                cli_config.map(PathBuf::from)
            };

            let config = Config::load_with_overrides(
                config_path.as_deref(),
                strict,
                &ConfigOverrides::default(),
            )?;

            // Run validation
            config.validate()?;

            let path_display = config_path
                .as_ref()
                .map_or_else(|| "(default)".to_string(), |p| p.display().to_string());

            println!("✓ Config is valid: {path_display}");

            // Show any warnings (non-fatal)
            let warnings = validate_config_warnings(&config);
            if !warnings.is_empty() {
                println!();
                println!("Warnings:");
                for warning in &warnings {
                    println!("  ⚠ {warning}");
                }
                if strict {
                    anyhow::bail!("{} warning(s) found in strict mode", warnings.len());
                }
            }

            // ft-7h5da.5.7: surface every parsed-but-unconsumed key so operators
            // learn which settings have no effect BEFORE customizing one (a
            // customized value fails validate loudly above). Informational —
            // these keys are inert at their defaults, so they do not trip
            // --strict.
            let unconsumed = frankenterm_core::config::config_key_wiring_validate_report();
            if !unconsumed.is_empty() {
                println!();
                println!(
                    "Parsed-but-unconsumed keys ({} — inventory: docs/attestations/doctrine/config-key-wiring-status.json):",
                    unconsumed.len()
                );
                for line in &unconsumed {
                    println!("  ○ {line}");
                }
            }
        }

        ConfigCommands::Show {
            effective,
            json,
            path,
        } => {
            // Find config
            let config_path = if let Some(p) = path {
                Some(PathBuf::from(p))
            } else {
                cli_config.map(PathBuf::from)
            };

            let config = Config::load_with_overrides(
                config_path.as_deref(),
                false,
                &ConfigOverrides::default(),
            )?;

            if effective {
                // Show effective config with resolved paths
                let workspace_root = cli_workspace.map(PathBuf::from);
                let effective_config = config.effective_config(workspace_root.as_deref())?;

                if json {
                    println!("{}", serde_json::to_string_pretty(&effective_config)?);
                } else {
                    println!("Effective Configuration");
                    println!("=======================");
                    println!();
                    println!("Paths:");
                    println!(
                        "  workspace_root: {}",
                        effective_config.paths.workspace_root
                    );
                    println!("  ft_dir:         {}", effective_config.paths.ft_dir);
                    println!("  db_path:        {}", effective_config.paths.db_path);
                    println!("  lock_path:      {}", effective_config.paths.lock_path);
                    println!(
                        "  ipc_socket:     {}",
                        effective_config.paths.ipc_socket_path
                    );
                    println!("  logs_dir:       {}", effective_config.paths.logs_dir);
                    println!("  log_path:       {}", effective_config.paths.log_path);
                    println!();
                    println!("Settings:");
                    println!(
                        "  log_level:      {}",
                        effective_config.config.general.log_level
                    );
                    println!(
                        "  log_format:     {}",
                        effective_config.config.general.log_format
                    );
                    println!(
                        "  poll_interval:  {}ms",
                        effective_config.config.ingest.poll_interval_ms
                    );
                    println!(
                        "  retention_days: {}",
                        effective_config.config.storage.retention_days
                    );
                }
            } else {
                // Show raw config
                if json {
                    println!("{}", serde_json::to_string_pretty(&config)?);
                } else {
                    // Re-serialize to TOML for display
                    let toml_str =
                        toml::to_string_pretty(&config).unwrap_or_else(|_| format!("{config:?}"));
                    println!("{toml_str}");
                }
            }
        }

        ConfigCommands::Set {
            key,
            value,
            dry_run,
            path,
        } => {
            // Find config path
            let config_path = if let Some(p) = path {
                PathBuf::from(p)
            } else if let Some(p) = cli_config {
                PathBuf::from(p)
            } else {
                // Default to ./ft.toml or user config
                let cwd_config = PathBuf::from("ft.toml");
                if cwd_config.exists() {
                    cwd_config
                } else {
                    frankenterm_core::config::default_config_dir().join("ft.toml")
                }
            };

            // Read existing config
            let content = if config_path.exists() {
                let config_io_cx = frankenterm_core::cx::Cx::current()
                    .unwrap_or_else(frankenterm_core::cx::for_request);
                frankenterm_core::lock::read_file_to_string_bounded_with_cx(
                    &config_io_cx,
                    config_path.clone(),
                    4 * 1024 * 1024,
                )
                .await?
            } else {
                generate_default_config_toml()
            };

            // Parse as TOML value for modification
            let mut doc = content
                .parse::<toml_edit::DocumentMut>()
                .map_err(|e| anyhow::anyhow!("Failed to parse config: {e}"))?;

            // Split key by dots
            let parts: Vec<&str> = key.split('.').collect();
            if parts.is_empty() || parts.iter().any(|part| part.trim().is_empty()) {
                anyhow::bail!("Invalid key: '{key}' (dot-separated segments must be non-empty)");
            }

            // Navigate to the target and set value
            set_toml_value(&mut doc, &parts, &value)?;

            let updated = doc.to_string();
            let diff_lines = compute_config_diff(&content, &updated);
            if diff_lines.is_empty() {
                println!("No changes detected — configuration already matches.");
                return Ok(());
            }

            println!(
                "Set preview ({} change{}):",
                diff_lines.len(),
                if diff_lines.len() == 1 { "" } else { "s" }
            );
            for line in &diff_lines {
                println!("  {line}");
            }

            if dry_run {
                println!("\n(dry run — no changes applied)");
                println!("Config file: {}", config_path.display());
                return Ok(());
            }

            // Write back atomically
            frankenterm_core::lock::write_file_atomic(&config_path, updated.as_bytes())?;

            println!("Set {key} = {value}");
            println!("Config file: {}", config_path.display());
        }

        ConfigCommands::Export { output, json, path } => {
            let config_path = if let Some(p) = path {
                Some(PathBuf::from(p))
            } else {
                cli_config.map(PathBuf::from)
            };

            let config = Config::load_with_overrides(
                config_path.as_deref(),
                false,
                &ConfigOverrides::default(),
            )?;

            let exported = if json {
                serde_json::to_string_pretty(&config)?
            } else {
                let mut header = String::new();
                header.push_str("# ft configuration export\n");
                header.push_str(&format!("# Exported: {}\n", utc_now_iso8601()));
                header.push_str(&format!("# ft version: {}\n\n", frankenterm_core::VERSION));

                let toml_body = config.to_toml()?;
                format!("{header}{toml_body}")
            };

            if let Some(out_path) = output {
                let out = PathBuf::from(&out_path);
                frankenterm_core::lock::write_file_atomic(&out, exported.as_bytes())?;
                println!("Exported config to: {out_path}");
            } else {
                print!("{exported}");
            }
        }

        ConfigCommands::Import {
            source,
            dry_run,
            replace,
            yes,
            path,
        } => {
            let source_path = PathBuf::from(&source);
            if !source_path.exists() {
                anyhow::bail!("Source config not found: {source}");
            }

            // Load and validate the incoming config
            let config_io_cx = frankenterm_core::cx::Cx::current()
                .unwrap_or_else(frankenterm_core::cx::for_request);
            let source_content = frankenterm_core::lock::read_file_to_string_bounded_with_cx(
                &config_io_cx,
                source_path.clone(),
                4 * 1024 * 1024,
            )
            .await?;
            let incoming: Config = toml::from_str(&source_content)
                .map_err(|e| anyhow::anyhow!("Invalid config in {source}: {e}"))?;
            incoming.validate()?;

            // Resolve target config path
            let config_path = if let Some(p) = path {
                PathBuf::from(p)
            } else if let Some(p) = cli_config {
                PathBuf::from(p)
            } else {
                let cwd_config = PathBuf::from("ft.toml");
                if cwd_config.exists() {
                    cwd_config
                } else {
                    frankenterm_core::config::default_config_dir().join("ft.toml")
                }
            };

            // Show what would change
            let existing_toml = if config_path.exists() {
                frankenterm_core::lock::read_file_to_string_bounded_with_cx(
                    &config_io_cx,
                    config_path.clone(),
                    4 * 1024 * 1024,
                )
                .await?
            } else {
                generate_default_config_toml()
            };
            let incoming_toml = incoming.to_toml()?;

            // Compute simple diff summary
            let diff_lines = compute_config_diff(&existing_toml, &incoming_toml);
            if diff_lines.is_empty() {
                println!("No changes detected — configs are equivalent.");
                return Ok(());
            }

            let mode_label = if replace { "Replace" } else { "Import" };
            println!(
                "{mode_label} preview ({} change{}):",
                diff_lines.len(),
                if diff_lines.len() == 1 { "" } else { "s" }
            );
            for line in &diff_lines {
                println!("  {line}");
            }

            if dry_run {
                println!("\n(dry run — no changes applied)");
                return Ok(());
            }

            if replace && !yes {
                println!();
                eprintln!("Warning: --replace will overwrite your entire configuration.");
                if !crate::prompt_confirm("Continue? [y/N]: ")? {
                    println!("Aborted.");
                    return Ok(());
                }
            }

            // Backup existing config atomically before overwriting
            if config_path.exists() {
                let backup = config_path.with_extension("toml.bak");
                frankenterm_core::lock::write_file_atomic(&backup, existing_toml.as_bytes())?;
                println!("Backup saved to: {}", backup.display());
            }

            // Write the new config atomically
            if replace {
                // Full replacement
                let header = format!(
                    "# ft configuration (imported)\n# Imported: {}\n# Source: {}\n\n",
                    utc_now_iso8601(),
                    source,
                );
                let rendered = format!("{header}{incoming_toml}");
                frankenterm_core::lock::write_file_atomic(&config_path, rendered.as_bytes())?;
            } else {
                // Merge: load incoming on top of existing defaults
                // Parse both as TOML documents and overlay incoming sections
                let mut existing_doc = existing_toml
                    .parse::<toml_edit::DocumentMut>()
                    .map_err(|e| anyhow::anyhow!("Failed to parse existing config: {e}"))?;
                let incoming_doc = incoming_toml
                    .parse::<toml_edit::DocumentMut>()
                    .map_err(|e| anyhow::anyhow!("Failed to parse incoming config: {e}"))?;

                // Overlay all top-level tables from incoming into existing
                for (key, item) in incoming_doc.iter() {
                    existing_doc[key] = item.clone();
                }
                let rendered = existing_doc.to_string();
                frankenterm_core::lock::write_file_atomic(&config_path, rendered.as_bytes())?;
            }

            println!("Config updated: {}", config_path.display());
        }

        ConfigCommands::Profile { command } => {
            handle_config_profile_command(command, cli_config)?;
        }
    }

    Ok(())
}

/// Format the current UTC time as ISO 8601 (e.g., `2026-04-03T02:44:10Z`).
pub(crate) fn utc_now_iso8601() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Compute a simple line-level diff summary between two TOML strings
pub(crate) fn compute_config_diff(existing: &str, incoming: &str) -> Vec<String> {
    let existing_lines: Vec<&str> = existing.lines().collect();
    let incoming_lines: Vec<&str> = incoming.lines().collect();
    let mut diffs = Vec::new();

    // Build sets for quick lookup
    let existing_set: std::collections::HashSet<&str> = existing_lines.iter().copied().collect();
    let incoming_set: std::collections::HashSet<&str> = incoming_lines.iter().copied().collect();

    // Find added lines (in incoming but not existing), skip comments and blanks
    for line in &incoming_lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !existing_set.contains(line) {
            diffs.push(format!("+ {trimmed}"));
        }
    }

    // Find removed lines (in existing but not incoming), skip comments and blanks
    for line in &existing_lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !incoming_set.contains(line) {
            diffs.push(format!("- {trimmed}"));
        }
    }

    diffs
}

/// Generate default config TOML with comments
pub(crate) fn generate_default_config_toml() -> String {
    r#"# ft configuration file
# See: https://github.com/Dicklesworthstone/frankenterm for documentation

[general]
# Log level: trace, debug, info, warn, error
log_level = "info"
# Log format: pretty (human) or json (machine)
log_format = "pretty"
# Optional log file path
# log_file = "~/.ft/ft.log"

[ingest]
# Base poll interval in milliseconds
poll_interval_ms = 200
# Minimum poll interval (adaptive polling lower bound)
min_poll_interval_ms = 50
# Maximum concurrent pane captures
max_concurrent_captures = 10

[storage]
# Database file name (relative to workspace .ft/ directory)
db_path = "ft.db"
# Retention period in days (0 = unlimited)
retention_days = 30
# Maximum database size in MB (0 = unlimited)
retention_max_mb = 1000

[patterns]
# Enabled pattern packs
enabled_packs = ["builtin:core"]

[workflows]
# Enabled workflows (empty = all built-in workflows)
enabled = []
# Maximum concurrent workflows
max_concurrent = 3

[safety]
# Require prompt to be active for send operations
require_prompt_active = true
# Block sends during alt-screen
block_alt_screen = true
# Block sends when there's a recent capture gap
block_recent_gap = true
"#
    .to_string()
}

/// Validate config and return warnings (non-fatal issues)
fn validate_config_warnings(config: &frankenterm_core::config::Config) -> Vec<String> {
    let mut warnings = Vec::new();

    if config.ingest.poll_interval_ms < 50 {
        warnings.push(format!(
            "poll_interval_ms ({}) is very low; may cause high CPU usage",
            config.ingest.poll_interval_ms
        ));
    }

    if config.storage.retention_days == 0 && config.storage.retention_max_mb == 0 {
        warnings.push(
            "Both retention_days and retention_max_mb are 0; database may grow unbounded"
                .to_string(),
        );
    }

    if config.ingest.max_concurrent_captures > 50 {
        warnings.push(format!(
            "max_concurrent_captures ({}) is very high; may cause system instability",
            config.ingest.max_concurrent_captures
        ));
    }

    warnings
}

/// Set a value in a TOML document using dot-notation path
fn set_toml_value(
    doc: &mut toml_edit::DocumentMut,
    path: &[&str],
    value: &str,
) -> anyhow::Result<()> {
    if path.is_empty() || path.iter().any(|part| part.trim().is_empty()) {
        anyhow::bail!("Empty path segment");
    }

    // Navigate to the parent table
    let mut current: &mut toml_edit::Item = doc.as_item_mut();
    for (i, part) in path.iter().enumerate() {
        if i == path.len() - 1 {
            // Last element - set the value
            if let Some(table) = current.as_table_mut() {
                // Try to parse the value as appropriate type
                let toml_value = parse_toml_value(value);
                table[*part] = toml_value;
            } else {
                anyhow::bail!("Cannot set value: parent is not a table");
            }
        } else {
            // Intermediate element - navigate or create table
            if let Some(table) = current.as_table_mut() {
                if !table.contains_key(part) {
                    table[*part] = toml_edit::Item::Table(toml_edit::Table::new());
                }
                current = &mut table[*part];
            } else {
                anyhow::bail!("Cannot navigate: {} is not a table", path[..=i].join("."));
            }
        }
    }

    Ok(())
}

/// Parse a string value into appropriate TOML type
fn parse_toml_value(value: &str) -> toml_edit::Item {
    // Try integer
    if let Ok(n) = value.parse::<i64>() {
        return toml_edit::value(n);
    }

    // Try float
    if let Ok(f) = value.parse::<f64>() {
        return toml_edit::value(f);
    }

    // Try boolean
    match value.to_lowercase().as_str() {
        "true" => return toml_edit::value(true),
        "false" => return toml_edit::value(false),
        _ => {}
    }

    // Default to string
    toml_edit::value(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_toml_value_creates_nested_tables_and_rejects_empty_segment() {
        let mut doc = generate_default_config_toml()
            .parse::<toml_edit::DocumentMut>()
            .expect("default config toml parses");
        set_toml_value(&mut doc, &["general", "log_level"], "debug").expect("set scalar");
        set_toml_value(&mut doc, &["ingest", "max_segment_bytes"], "8192").expect("set int");
        assert_eq!(doc["general"]["log_level"].as_str(), Some("debug"));
        assert_eq!(doc["ingest"]["max_segment_bytes"].as_integer(), Some(8192));

        assert!(
            set_toml_value(&mut doc, &["general", ""], "x").is_err(),
            "empty trailing segment must fail closed"
        );
        assert!(
            set_toml_value(&mut doc, &[], "x").is_err(),
            "empty path must fail closed"
        );
    }

    #[test]
    fn validate_config_warnings_flags_aggressive_poll_and_unbounded_retention() {
        let mut cfg = frankenterm_core::config::Config::default();
        assert!(validate_config_warnings(&cfg).is_empty());

        cfg.ingest.poll_interval_ms = 10;
        cfg.storage.retention_days = 0;
        cfg.storage.retention_max_mb = 0;
        cfg.ingest.max_concurrent_captures = 64;
        let warnings = validate_config_warnings(&cfg);
        assert_eq!(warnings.len(), 3, "{warnings:?}");
    }

    #[test]
    fn generate_default_config_toml_parses_and_validates() {
        let toml_text = generate_default_config_toml();
        let parsed = frankenterm_core::config::Config::from_toml(&toml_text).expect(
            "default ft.toml template must parse and validate cleanly without retired keys",
        );
        assert_eq!(parsed.ingest.poll_interval_ms, 200);
        assert_eq!(parsed.storage.retention_max_mb, 1000);
    }
}
