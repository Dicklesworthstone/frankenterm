//! Backup export/import CLI subcommands (`ft backup ...`).
//!
//! Extracted from `main.rs` as part of the `ft-mgy5t2.25` / `ft-xxfwy.26`
//! CLI modularization track.

use std::path::{Path, PathBuf};

use clap::Subcommand;

#[derive(Subcommand)]
pub(crate) enum BackupCommands {
    /// Export database and metadata to a portable backup archive
    Export {
        /// Output directory path (default: .ft/backups/ft_backup_<timestamp>)
        #[arg(long, short = 'o')]
        output: Option<String>,

        /// Include SQL text dump alongside binary database copy
        #[arg(long)]
        sql_dump: bool,

        /// Skip post-export verification
        #[arg(long)]
        no_verify: bool,

        /// Output format: auto, plain, or json
        #[arg(long, short = 'f', default_value = "auto")]
        format: String,
    },

    /// Import (restore) from a backup archive
    Import {
        /// Path to the backup directory to import
        path: String,

        /// Only verify and show what would happen (no modifications)
        #[arg(long)]
        dry_run: bool,

        /// Skip interactive confirmation
        #[arg(long)]
        yes: bool,

        /// Skip creating a safety backup of current data before import
        #[arg(long)]
        no_safety_backup: bool,

        /// Only verify the backup integrity without importing
        #[arg(long)]
        verify: bool,

        /// Output format: auto, plain, or json
        #[arg(long, short = 'f', default_value = "auto")]
        format: String,
    },
}

pub(crate) async fn handle_backup_command(
    command: BackupCommands,
    layout: &frankenterm_core::config::WorkspaceLayout,
    workspace_root: &Path,
) -> anyhow::Result<()> {
    match command {
        BackupCommands::Export {
            output,
            sql_dump,
            no_verify,
            format,
        } => {
            let db_path = &layout.db_path;

            if !db_path.exists() {
                if format == "json" {
                    let resp = serde_json::json!({
                        "ok": false,
                        "error": format!("Database not found: {}", db_path.display()),
                        "error_code": "E_DB_NOT_FOUND",
                        "hint": "Run 'ft watch' first to create the database.",
                    });
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else {
                    eprintln!("Error: Database not found at {}", db_path.display());
                    eprintln!("Hint: Run 'ft watch' first to create the database.");
                }
                std::process::exit(1);
            }

            let opts = frankenterm_core::backup::ExportOptions {
                output: output.map(PathBuf::from),
                include_sql_dump: sql_dump,
                verify: !no_verify,
            };

            if format != "json" {
                println!("Exporting backup...");
                println!("  Source: {}", db_path.display());
            }

            match frankenterm_core::backup::export_backup(db_path, workspace_root, &opts) {
                Ok(result) => {
                    if format == "json" {
                        let resp = serde_json::json!({
                            "ok": true,
                            "data": {
                                "output_path": result.output_path,
                                "manifest": result.manifest,
                                "total_size_bytes": result.total_size_bytes,
                            }
                        });
                        println!("{}", serde_json::to_string_pretty(&resp)?);
                    } else {
                        println!("Backup saved: {}", result.output_path);
                        println!();
                        println!("  Schema version: {}", result.manifest.schema_version);
                        println!("  Database size:  {} bytes", result.manifest.db_size_bytes);
                        println!("  Total size:     {} bytes", result.total_size_bytes);
                        println!("  Checksum:       {}", result.manifest.db_checksum);
                        println!();
                        println!("  Stats:");
                        println!("    Panes:      {}", result.manifest.stats.panes);
                        println!("    Segments:   {}", result.manifest.stats.segments);
                        println!("    Events:     {}", result.manifest.stats.events);
                        println!("    Audit:      {}", result.manifest.stats.audit_actions);
                        println!(
                            "    Workflows:  {}",
                            result.manifest.stats.workflow_executions
                        );
                        if !no_verify {
                            println!();
                            println!("  Verified: OK");
                        }
                    }
                }
                Err(e) => {
                    if format == "json" {
                        let resp = serde_json::json!({
                            "ok": false,
                            "error": format!("{e}"),
                            "error_code": "E_BACKUP_FAILED",
                        });
                        println!("{}", serde_json::to_string_pretty(&resp)?);
                    } else {
                        eprintln!("Backup failed: {e}");
                    }
                    std::process::exit(1);
                }
            }
        }

        BackupCommands::Import {
            path,
            dry_run,
            yes,
            no_safety_backup,
            verify,
            format,
        } => {
            let backup_dir = PathBuf::from(&path);

            if !backup_dir.exists() || !backup_dir.is_dir() {
                if format == "json" {
                    let resp = serde_json::json!({
                        "ok": false,
                        "error": format!("Backup directory not found: {path}"),
                        "error_code": "E_BACKUP_NOT_FOUND",
                        "hint": "Provide the path to a backup directory created by 'ft backup export'.",
                    });
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else {
                    eprintln!("Error: Backup directory not found: {path}");
                    eprintln!(
                        "Hint: Provide the path to a backup directory created by 'ft backup export'."
                    );
                }
                std::process::exit(1);
            }

            // Verify-only mode
            if verify {
                let manifest = frankenterm_core::backup::load_backup_manifest(&backup_dir)?;
                match frankenterm_core::backup::verify_backup(&backup_dir, &manifest) {
                    Ok(()) => {
                        if format == "json" {
                            let resp = serde_json::json!({
                                "ok": true,
                                "data": {
                                    "verified": true,
                                    "manifest": manifest,
                                }
                            });
                            println!("{}", serde_json::to_string_pretty(&resp)?);
                        } else {
                            println!("Backup verified: OK");
                            println!("  Version:  {}", manifest.wa_version);
                            println!("  Schema:   {}", manifest.schema_version);
                            println!("  Created:  {}", manifest.created_at);
                            println!("  Checksum: {}", manifest.db_checksum);
                            println!("  Size:     {} bytes", manifest.db_size_bytes);
                            println!();
                            println!("  Stats:");
                            println!("    Panes:     {}", manifest.stats.panes);
                            println!("    Segments:  {}", manifest.stats.segments);
                            println!("    Events:    {}", manifest.stats.events);
                            println!("    Audit:     {}", manifest.stats.audit_actions);
                            println!("    Workflows: {}", manifest.stats.workflow_executions);
                        }
                    }
                    Err(e) => {
                        if format == "json" {
                            let resp = serde_json::json!({
                                "ok": false,
                                "error": format!("{e}"),
                                "error_code": "E_VERIFICATION_FAILED",
                            });
                            println!("{}", serde_json::to_string_pretty(&resp)?);
                        } else {
                            eprintln!("Backup verification failed: {e}");
                        }
                        std::process::exit(1);
                    }
                }
                return Ok(());
            }

            let db_path = &layout.db_path;
            let opts = frankenterm_core::backup::ImportOptions {
                dry_run,
                yes,
                no_safety_backup,
            };

            if dry_run {
                if format != "json" {
                    println!("Dry-run: showing what would happen...");
                }
            } else if !yes {
                let manifest = frankenterm_core::backup::load_backup_manifest(&backup_dir)?;
                println!("Import backup from: {path}");
                println!("  Version: {}", manifest.wa_version);
                println!("  Schema:  {}", manifest.schema_version);
                println!("  Created: {}", manifest.created_at);
                println!(
                    "  Data:    {} segments, {} events",
                    manifest.stats.segments, manifest.stats.events
                );
                println!();
                if db_path.exists() {
                    println!(
                        "WARNING: This will replace the current database at {}",
                        db_path.display()
                    );
                    if !no_safety_backup {
                        println!("  A safety backup will be created first.");
                    }
                }
                if !crate::prompt_confirm("Proceed? [y/N]: ")? {
                    println!("Aborted.");
                    return Ok(());
                }
            }

            match frankenterm_core::backup::import_backup(
                &backup_dir,
                db_path,
                workspace_root,
                &opts,
            ) {
                Ok(result) => {
                    if format == "json" {
                        let resp = serde_json::json!({
                            "ok": true,
                            "data": {
                                "source_path": result.source_path,
                                "manifest": result.manifest,
                                "safety_backup_path": result.safety_backup_path,
                                "dry_run": result.dry_run,
                            }
                        });
                        println!("{}", serde_json::to_string_pretty(&resp)?);
                    } else if result.dry_run {
                        println!("Would import from: {}", result.source_path);
                        println!("  Schema: {}", result.manifest.schema_version);
                        println!("  Segments: {}", result.manifest.stats.segments);
                        println!("  Events: {}", result.manifest.stats.events);
                        if let Some(ref safety) = result.safety_backup_path {
                            println!("  Safety backup would be created at: {safety}");
                        }
                        println!();
                        println!("No changes made (dry-run).");
                    } else {
                        println!("Import complete.");
                        if let Some(ref safety) = result.safety_backup_path {
                            println!("  Safety backup: {safety}");
                        }
                        println!(
                            "  Restored {} segments, {} events",
                            result.manifest.stats.segments, result.manifest.stats.events
                        );
                    }
                }
                Err(e) => {
                    if format == "json" {
                        let resp = serde_json::json!({
                            "ok": false,
                            "error": format!("{e}"),
                            "error_code": "E_IMPORT_FAILED",
                        });
                        println!("{}", serde_json::to_string_pretty(&resp)?);
                    } else {
                        eprintln!("Import failed: {e}");
                    }
                    std::process::exit(1);
                }
            }
        }
    }

    Ok(())
}
