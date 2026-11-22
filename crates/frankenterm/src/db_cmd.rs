//! `ft db` CLI subcommand family (migration, health check, repair, stats).

use std::path::Path;

use clap::Subcommand;
use frankenterm_core::storage::{MigrationPlan, MigrationStatusReport};

use crate::{prompt_confirm, serialize_simple_display_error};

#[derive(Subcommand)]
pub(crate) enum DbCommands {
    /// Migrate or inspect the database schema
    Migrate {
        /// Show migration status without applying changes
        #[arg(long)]
        status: bool,

        /// Target schema version (default: current SCHEMA_VERSION)
        #[arg(long)]
        to: Option<i32>,

        /// Apply without prompting for confirmation
        #[arg(long)]
        yes: bool,

        /// Allow downgrades (dangerous)
        #[arg(long)]
        allow_downgrade: bool,

        /// Show the plan without applying migrations
        #[arg(long)]
        dry_run: bool,
    },

    /// Check database health (integrity, FTS, WAL, schema)
    Check {
        /// Output format (auto, plain, json)
        #[arg(long, short = 'f', default_value = "auto")]
        format: String,
    },

    /// Repair database issues (FTS rebuild, WAL checkpoint, vacuum)
    Repair {
        /// Show what would be repaired without executing
        #[arg(long)]
        dry_run: bool,

        /// Skip confirmation prompt
        #[arg(long)]
        yes: bool,

        /// Skip creating a backup before repair
        #[arg(long)]
        no_backup: bool,

        /// Output format (auto, plain, json)
        #[arg(long, short = 'f', default_value = "auto")]
        format: String,
    },

    /// Show database size, record counts, and cleanup suggestions
    Stats {
        /// Output format (auto, plain, json)
        #[arg(long, short = 'f', default_value = "auto")]
        format: String,
    },
}

/// Handle `ft db` subcommands
pub(crate) async fn handle_db_command(
    command: DbCommands,
    layout: &frankenterm_core::config::WorkspaceLayout,
    retention_days: u32,
) -> anyhow::Result<()> {
    use frankenterm_core::storage::{
        MigrationDirection, SCHEMA_VERSION, migrate_database_to_version, migration_plan_for_path,
        migration_status_for_path,
    };

    let db_path = &layout.db_path;

    match command {
        DbCommands::Migrate {
            status,
            to,
            yes,
            allow_downgrade,
            dry_run,
        } => {
            let target_version = to.unwrap_or(SCHEMA_VERSION);

            if status {
                let report = migration_status_for_path(db_path)?;
                print_migration_status(&report, db_path);
                return Ok(());
            }

            if dry_run {
                let report = migration_status_for_path(db_path)?;
                if report.needs_initialization {
                    println!("Database is uninitialized at {}.", db_path.display());
                    println!("Would initialize to schema v{}.", SCHEMA_VERSION);
                    return Ok(());
                }
                let plan = migration_plan_for_path(db_path, target_version)?;
                print_migration_plan(&plan);
                return Ok(());
            }

            let report = migration_status_for_path(db_path)?;
            if report.needs_initialization {
                if target_version != SCHEMA_VERSION {
                    anyhow::bail!(
                        "Database is uninitialized; can only initialize to schema v{}.",
                        SCHEMA_VERSION
                    );
                }
                println!(
                    "Database is uninitialized; will initialize to schema v{}.",
                    SCHEMA_VERSION
                );
                if !yes && !prompt_confirm("Proceed? [y/N]: ")? {
                    println!("Aborted.");
                    return Ok(());
                }
                let plan = migrate_database_to_version(db_path, target_version)?;
                println!("Migration complete.");
                print_migration_plan(&plan);
                return Ok(());
            }

            let plan = migration_plan_for_path(db_path, target_version)?;
            if plan.steps.is_empty() {
                println!("Database already at schema v{}.", plan.to_version);
                return Ok(());
            }

            if plan.direction == MigrationDirection::Down && !allow_downgrade {
                anyhow::bail!(
                    "Refusing to downgrade from v{} to v{} without --allow-downgrade.",
                    plan.from_version,
                    plan.to_version
                );
            }

            print_migration_plan(&plan);
            if !yes && !prompt_confirm("Apply migrations? [y/N]: ")? {
                println!("Aborted.");
                return Ok(());
            }

            let applied_plan = migrate_database_to_version(db_path, target_version)?;
            println!("Migration complete.");
            print_migration_plan(&applied_plan);
        }

        DbCommands::Check { format } => {
            use frankenterm_core::output::{OutputFormat, detect_format};
            use frankenterm_core::storage::{DbCheckStatus, check_database_health};

            let output_format = match format.to_lowercase().as_str() {
                "json" => OutputFormat::Json,
                "plain" => OutputFormat::Plain,
                _ => detect_format(),
            };
            let report = check_database_health(db_path);

            if output_format == OutputFormat::Json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report)
                        .unwrap_or_else(|e| serialize_simple_display_error(&e))
                );
            } else {
                println!("Database: {}", report.db_path);
                if let Some(size) = report.db_size_bytes {
                    let size_display = format_db_size_bytes(size);
                    println!("Size: {size_display}");
                }
                println!();
                println!("Running health checks...");

                for check in &report.checks {
                    let icon = match check.status {
                        DbCheckStatus::Ok => "  [OK]",
                        DbCheckStatus::Warning => "  [WARN]",
                        DbCheckStatus::Error => "  [ERR]",
                    };
                    if let Some(detail) = &check.detail {
                        println!("{icon} {}: {detail}", check.name);
                    } else {
                        println!("{icon} {}", check.name);
                    }
                }

                let problems = report.problem_count();
                println!();
                if problems == 0 {
                    println!("Summary: Database is healthy");
                } else {
                    println!("Problems found: {problems}");
                    println!("Run: ft db repair --dry-run");
                }
            }

            if report.has_errors() {
                std::process::exit(1);
            } else if report.has_warnings() {
                std::process::exit(2);
            }
        }

        DbCommands::Repair {
            dry_run,
            yes,
            no_backup,
            format,
        } => {
            use frankenterm_core::output::{OutputFormat, detect_format};
            use frankenterm_core::storage::repair_database;

            let output_format = match format.to_lowercase().as_str() {
                "json" => OutputFormat::Json,
                "plain" => OutputFormat::Plain,
                _ => detect_format(),
            };

            if dry_run {
                if output_format != OutputFormat::Json {
                    println!("Dry run — no changes will be made.\n");
                }
            } else if !yes {
                println!("This will repair the database at:");
                println!("  {}", db_path.display());
                if !no_backup {
                    println!("\nA backup will be created before repair.");
                }
                println!();
                if !prompt_confirm("Proceed with repair? [y/N]: ")? {
                    println!("Aborted.");
                    return Ok(());
                }
            }

            let report = repair_database(db_path, dry_run, no_backup)?;

            if output_format == OutputFormat::Json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report)
                        .unwrap_or_else(|e| serialize_simple_display_error(&e))
                );
            } else {
                if let Some(backup) = &report.backup_path {
                    println!("Backup created: {backup}");
                    println!();
                }

                let label = if dry_run {
                    "Would perform"
                } else {
                    "Repairing"
                };
                println!("{label}:");
                for (i, repair) in report.repairs.iter().enumerate() {
                    let status = if repair.success { "done" } else { "FAILED" };
                    if dry_run {
                        println!("  {}. {}", i + 1, repair.detail);
                    } else {
                        println!("  [{}] {} - {}", status, repair.name, repair.detail);
                    }
                }

                println!();
                if dry_run {
                    println!("No changes made. Run without --dry-run to apply.");
                } else if report.all_succeeded() {
                    println!("Repair complete. Run: ft db check");
                } else {
                    eprintln!("Some repairs failed. Check output above.");
                    std::process::exit(1);
                }
            }
        }

        DbCommands::Stats { format } => {
            use frankenterm_core::output::{OutputFormat, detect_format};
            use frankenterm_core::storage::database_stats;

            let output_format = match format.to_lowercase().as_str() {
                "json" => OutputFormat::Json,
                "plain" => OutputFormat::Plain,
                _ => detect_format(),
            };

            // ft-oqfsx: database_stats now returns Result so SQL errors
            // surface to the user instead of presenting a green report
            // for a corrupt DB.
            let report = match database_stats(db_path, retention_days) {
                Ok(r) => r,
                Err(err) => {
                    if output_format == OutputFormat::Json {
                        println!("{}", serialize_simple_display_error(&err));
                    } else {
                        eprintln!("ft db stats failed: {err}");
                    }
                    std::process::exit(1);
                }
            };

            if output_format == OutputFormat::Json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report)
                        .unwrap_or_else(|e| serialize_simple_display_error(&e))
                );
            } else {
                println!("Database: {}", report.db_path);
                if let Some(size) = report.db_size_bytes {
                    let size_display = format_db_size_bytes(size);
                    println!("Size: {size_display}");
                }

                println!();
                println!("Table row counts:");
                for table in &report.tables {
                    println!("  {:<25} {:>10}", table.name, table.row_count);
                }

                if !report.top_panes.is_empty() {
                    println!();
                    println!("Top panes by data volume:");
                    for pane in &report.top_panes {
                        let title = pane.title.as_deref().unwrap_or("(untitled)");
                        #[allow(clippy::cast_precision_loss)]
                        let seg_display = if pane.segment_bytes > 1_048_576 {
                            format!("{:.1} MB", pane.segment_bytes as f64 / 1_048_576.0)
                        } else if pane.segment_bytes > 1024 {
                            format!("{:.1} KB", pane.segment_bytes as f64 / 1024.0)
                        } else {
                            format!("{} B", pane.segment_bytes)
                        };
                        println!(
                            "  pane {} ({title}): {seg_display}, {} segments, {} events",
                            pane.pane_id, pane.segment_count, pane.event_count
                        );
                    }
                }

                if !report.event_types.is_empty() {
                    println!();
                    println!("Event type distribution:");
                    for et in &report.event_types {
                        println!("  {:<35} {:>8}", et.event_type, et.count);
                    }
                }

                println!();
                println!("Suggestions:");
                for suggestion in &report.suggestions {
                    println!("  - {suggestion}");
                }
            }
        }
    }

    Ok(())
}

#[allow(clippy::cast_precision_loss)]
fn format_db_size_bytes(size: u64) -> String {
    if size > 1_048_576 {
        format!("{:.1} MB", size as f64 / 1_048_576.0)
    } else if size > 1024 {
        format!("{:.1} KB", size as f64 / 1024.0)
    } else {
        format!("{size} bytes")
    }
}

fn print_migration_status(report: &MigrationStatusReport, db_path: &Path) {
    println!("Database: {}", db_path.display());
    println!("Exists: {}", report.db_exists);
    println!("Needs initialization: {}", report.needs_initialization);
    println!("Current schema version: {}", report.current_version);
    println!("Target schema version: {}", report.target_version);
    println!();
    println!("Migrations:");
    for entry in &report.entries {
        let applied = if entry.applied { "[x]" } else { "[ ]" };
        let rollback = if entry.rollback_supported {
            "rollback: yes"
        } else {
            "rollback: no"
        };
        println!(
            "  {applied} v{version:02} {desc} ({rollback})",
            version = entry.version,
            desc = entry.description
        );
    }
}

fn print_migration_plan(plan: &MigrationPlan) {
    println!(
        "Migration plan ({direction}): v{from} -> v{to}",
        direction = plan.direction.as_str(),
        from = plan.from_version,
        to = plan.to_version
    );

    if plan.steps.is_empty() {
        println!("  (no steps)");
        return;
    }

    for step in &plan.steps {
        println!(
            "  - {dir} v{from} -> v{to}: {desc}",
            dir = step.direction.as_str(),
            from = step.migration_version,
            to = step.resulting_version,
            desc = step.description
        );
    }
}

#[cfg(test)]
mod tests {
    use super::format_db_size_bytes;

    #[test]
    fn db_size_formatting_covers_bytes_kb_and_mb() {
        assert_eq!(format_db_size_bytes(512), "512 bytes");
        assert_eq!(format_db_size_bytes(2048), "2.0 KB");
        assert_eq!(format_db_size_bytes(2 * 1_048_576), "2.0 MB");
    }
}
