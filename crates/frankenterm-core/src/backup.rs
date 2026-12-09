//! Backup and restore for wa databases.
//!
//! Provides portable backup archives containing the SQLite database,
//! manifest metadata, and integrity checksums.

use std::cmp::Ordering;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::SystemTime;

use chrono::{DateTime, Datelike, Duration as ChronoDuration, Local, TimeZone, Timelike, Weekday};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::RuntimeOperationSource;
use crate::storage::SCHEMA_VERSION;
use crate::{Error, Result};

// br-ft-r3d4e: backup-manifest enumeration observability. The
// `list_backups` walker reads each candidate `manifest.json` via
// `fs::read_to_string(&path).ok().and_then(|d| serde_json::from_str::<BackupManifest>(&d).ok())`.
// Both .ok() drops are silent — operators trying to restore see a
// backup with no created_at and can't tell whether the manifest was
// (a) missing on disk, (b) read-failed (permissions / IO error), or
// (c) parse-failed (schema-skewed JSON). Each case has a different
// remediation. This counter aggregates both failure modes (the
// `phase` field in the structured warn discriminates).
//
// Same observability defect family as ft-iwg7x
// (robot_profile_bootstrap_serde_drop_count), ft-zkthg
// (workflows_serde_drop_count), ft-jyywz (audit_chain_export_dropped_count),
// ft-yygus (policy_decision_context_serde_drop_count), ft-rnpuc
// (mcp_clock_anomaly_count), ft-bn6qi (epoch_clock_anomaly_count),
// ft-ncijf (mcp_workflow_plan_serde_drop_count).
static BACKUP_MANIFEST_PARSE_DROP_COUNT: AtomicU64 = AtomicU64::new(0);

/// br-ft-r3d4e: cumulative count of backup-manifest enumeration
/// failures observed in `list_backups`. Each increment represents one
/// candidate backup directory whose `manifest.json` either failed to
/// read (permissions, IO error) or failed to deserialize as
/// `BackupManifest` (schema bump, hand-edit, truncation). > 0 means
/// investigate the affected directories: a corrupted manifest hides
/// the canonical `created_at` + integrity metadata used to select
/// restore points.
#[must_use]
pub fn backup_manifest_parse_drop_count() -> u64 {
    BACKUP_MANIFEST_PARSE_DROP_COUNT.load(AtomicOrdering::Relaxed)
}

/// Test helper: reset the counter so regression tests can assert
/// post-bump values without state leakage between tests.
#[cfg(test)]
pub(crate) fn reset_backup_manifest_parse_drop_count_for_test() {
    BACKUP_MANIFEST_PARSE_DROP_COUNT.store(0, AtomicOrdering::Relaxed);
}

#[inline]
fn record_backup_manifest_parse_drop() {
    BACKUP_MANIFEST_PARSE_DROP_COUNT.fetch_add(1, AtomicOrdering::Relaxed);
}

/// br-ft-r3d4e: read + parse a backup manifest with audit-fidelity
/// counter bump + structured warn on either failure. Replaces the
/// silent `fs::read_to_string(p).ok().and_then(|d| serde_json::from_str(&d).ok())`
/// pattern in `list_backups` so manifest corruption (read or parse)
/// surfaces via metrics scrape AND log search instead of dissolving
/// into a backup row with no created_at.
fn read_backup_manifest(manifest_path: &Path) -> Option<BackupManifest> {
    let raw = match fs::read_to_string(manifest_path) {
        Ok(s) => s,
        Err(err) => {
            record_backup_manifest_parse_drop();
            tracing::warn!(
                target: "frankenterm::backup",
                event = "br-ft-r3d4e",
                phase = "read_fail",
                error = %err,
                manifest_path = %manifest_path.display(),
                "failed to read backup manifest.json; excluded from rotation"
            );
            return None;
        }
    };
    match serde_json::from_str::<BackupManifest>(&raw) {
        Ok(m) => Some(m),
        Err(err) => {
            record_backup_manifest_parse_drop();
            tracing::warn!(
                target: "frankenterm::backup",
                event = "br-ft-r3d4e",
                phase = "parse_fail",
                error = %err,
                manifest_path = %manifest_path.display(),
                manifest_len = raw.len(),
                "backup manifest.json failed to deserialize and was excluded from rotation"
            );
            None
        }
    }
}

/// Manifest describing a backup archive.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupManifest {
    /// ft version that created this backup
    pub wa_version: String,
    /// Database schema version
    pub schema_version: i32,
    /// ISO-8601 timestamp of backup creation
    pub created_at: String,
    /// Workspace root that was backed up
    pub workspace: String,
    /// Database file size in bytes
    pub db_size_bytes: u64,
    /// SHA-256 checksum of the database file
    pub db_checksum: String,
    /// Statistics about the backed-up data
    pub stats: BackupStats,
    /// Redaction catalog version/fingerprint applied to the backup payload.
    #[serde(default)]
    pub redaction_catalog_version: String,
    /// Number of live secret-pattern families checked during backup redaction.
    #[serde(default)]
    pub redaction_patterns_checked: usize,
    /// Whether backup payload redaction ran before manifest/checksum finalization.
    #[serde(default)]
    pub redaction_applied: bool,
    /// Whether the database file is zstd-compressed (`database.db.zst`).
    #[serde(default)]
    pub compressed: bool,
}

/// Statistics about backed-up data.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BackupStats {
    pub panes: u64,
    pub segments: u64,
    pub events: u64,
    pub audit_actions: u64,
    pub workflow_executions: u64,
}

/// Result of a backup export operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportResult {
    /// Path to the created backup file
    pub output_path: String,
    /// Manifest describing the backup
    pub manifest: BackupManifest,
    /// Total size of the backup directory in bytes
    pub total_size_bytes: u64,
}

/// Options for export.
#[derive(Debug, Clone)]
pub struct ExportOptions {
    /// Output directory path (backup archive directory)
    pub output: Option<PathBuf>,
    /// Whether to include a SQL text dump alongside the binary copy
    pub include_sql_dump: bool,
    /// Whether to verify the backup after creation
    pub verify: bool,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            output: None,
            include_sql_dump: false,
            verify: true,
        }
    }
}

/// Parsed schedule for automatic backups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupSchedule {
    /// Run every hour at the given minute (default: minute 0).
    Hourly { minute: u32 },
    /// Run daily at the given hour/minute (default: 03:00).
    Daily { hour: u32, minute: u32 },
    /// Run weekly on the given weekday at hour/minute (default: Sunday 03:00).
    Weekly {
        weekday: Weekday,
        hour: u32,
        minute: u32,
    },
    /// Simple 5-field cron (supports "*" or a single numeric value per field).
    Cron(CronSchedule),
}

/// Simple cron schedule representation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronSchedule {
    minute: Option<u32>,
    hour: Option<u32>,
    day_of_month: Option<u32>,
    month: Option<u32>,
    day_of_week: Option<u32>,
    raw: String,
}

impl BackupSchedule {
    /// Parse a schedule string ("hourly", "daily", "weekly", or "m h dom mon dow").
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("hourly") {
            return Ok(Self::Hourly { minute: 0 });
        }
        if trimmed.eq_ignore_ascii_case("daily") {
            return Ok(Self::Daily { hour: 3, minute: 0 });
        }
        if trimmed.eq_ignore_ascii_case("weekly") {
            return Ok(Self::Weekly {
                weekday: Weekday::Sun,
                hour: 3,
                minute: 0,
            });
        }

        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() != 5 {
            return Err(Error::Config(crate::error::ConfigError::ParseError(
                "backup schedule must be 'hourly', 'daily', 'weekly', or 5-field cron".to_string(),
            )));
        }

        let minute = parse_cron_field(parts[0], 0, 59)?;
        let hour = parse_cron_field(parts[1], 0, 23)?;
        let day_of_month = parse_cron_field(parts[2], 1, 31)?;
        let month = parse_cron_field(parts[3], 1, 12)?;
        let day_of_week = parse_cron_field(parts[4], 0, 7)?;

        Ok(Self::Cron(CronSchedule {
            minute,
            hour,
            day_of_month,
            month,
            day_of_week,
            raw: trimmed.to_string(),
        }))
    }

    /// Return a human-friendly schedule label for status output.
    #[must_use]
    pub fn display_label(&self) -> String {
        match self {
            Self::Hourly { .. } => "hourly".to_string(),
            Self::Daily { .. } => "daily".to_string(),
            Self::Weekly { .. } => "weekly".to_string(),
            Self::Cron(cron) => format!("cron: {}", cron.raw),
        }
    }

    /// Compute the next run time after `now` (local time).
    pub fn next_after(&self, now: DateTime<Local>) -> Result<DateTime<Local>> {
        match self {
            Self::Hourly { minute } => next_hourly(now, *minute),
            Self::Daily { hour, minute } => next_daily(now, *hour, *minute),
            Self::Weekly {
                weekday,
                hour,
                minute,
            } => next_weekly(now, *weekday, *hour, *minute),
            Self::Cron(cron) => next_cron(now, cron),
        }
    }
}

fn parse_cron_field(raw: &str, min: u32, max: u32) -> Result<Option<u32>> {
    if raw == "*" {
        return Ok(None);
    }
    let value: u32 = raw.parse().map_err(|_| {
        Error::Config(crate::error::ConfigError::ParseError(format!(
            "invalid cron field '{raw}'"
        )))
    })?;
    if value < min || value > max {
        return Err(Error::Config(crate::error::ConfigError::ParseError(
            format!("cron field '{raw}' out of range ({min}-{max})"),
        )));
    }
    Ok(Some(value))
}

fn backup_schedule_runtime_error(operation: &'static str, detail: &'static str) -> Error {
    Error::RuntimeOperation {
        operation,
        source: RuntimeOperationSource::Backend(detail.to_string()),
    }
}

fn next_hourly(now: DateTime<Local>, minute: u32) -> Result<DateTime<Local>> {
    if minute > 59 {
        return Err(Error::Config(crate::error::ConfigError::ParseError(
            "hourly minute must be 0-59".to_string(),
        )));
    }
    // Use UTC arithmetic to avoid DST transition failures, then convert back.
    let now_utc = now.with_timezone(&chrono::Utc);
    let mut candidate_utc = now_utc
        .with_minute(minute)
        .and_then(|t| t.with_second(0))
        .and_then(|t| t.with_nanosecond(0))
        .ok_or_else(|| {
            backup_schedule_runtime_error(
                "backup.schedule.next_hourly",
                "failed to compute hourly schedule time",
            )
        })?;

    if candidate_utc <= now_utc {
        candidate_utc += ChronoDuration::hours(1);
    }
    Ok(candidate_utc.with_timezone(&Local))
}

fn next_daily(now: DateTime<Local>, hour: u32, minute: u32) -> Result<DateTime<Local>> {
    if hour > 23 || minute > 59 {
        return Err(Error::Config(crate::error::ConfigError::ParseError(
            "daily schedule time must be in 24h range".to_string(),
        )));
    }
    // Try today first; if the local time doesn't exist (DST gap), try tomorrow.
    let try_date = |base: DateTime<Local>| -> Option<DateTime<Local>> {
        base.with_hour(hour)
            .and_then(|t| t.with_minute(minute))
            .and_then(|t| t.with_second(0))
            .and_then(|t| t.with_nanosecond(0))
    };

    if let Some(candidate) = try_date(now) {
        if candidate > now {
            return Ok(candidate);
        }
    }
    // Try tomorrow.
    let tomorrow = now + ChronoDuration::days(1);
    let candidate = try_date(tomorrow).ok_or_else(|| {
        backup_schedule_runtime_error(
            "backup.schedule.next_daily",
            "failed to compute daily schedule time",
        )
    })?;
    Ok(candidate)
}

fn next_weekly(
    now: DateTime<Local>,
    weekday: Weekday,
    hour: u32,
    minute: u32,
) -> Result<DateTime<Local>> {
    if hour > 23 || minute > 59 {
        return Err(Error::Config(crate::error::ConfigError::ParseError(
            "weekly schedule time must be in 24h range".to_string(),
        )));
    }

    let now_weekday = now.weekday().number_from_monday() as i64;
    let target_weekday = weekday.number_from_monday() as i64;
    let mut days_ahead = target_weekday - now_weekday;
    if days_ahead < 0 {
        days_ahead += 7;
    }

    let mut candidate = now
        .date_naive()
        .and_hms_opt(hour, minute, 0)
        .ok_or_else(|| {
            backup_schedule_runtime_error(
                "backup.schedule.next_weekly",
                "failed to compute weekly schedule time",
            )
        })?;
    candidate += ChronoDuration::days(days_ahead);
    // Use `earliest()` to handle ambiguous DST fall-back times (picks first occurrence).
    let candidate = Local
        .from_local_datetime(&candidate)
        .earliest()
        .ok_or_else(|| {
            backup_schedule_runtime_error(
                "backup.schedule.localize_weekly",
                "failed to localize weekly schedule time",
            )
        })?;

    if candidate <= now {
        return Ok(candidate + ChronoDuration::days(7));
    }
    Ok(candidate)
}

fn next_cron(now: DateTime<Local>, cron: &CronSchedule) -> Result<DateTime<Local>> {
    // Scan forward minute-by-minute up to 366 days.
    let max_minutes = 366_u32.saturating_mul(24).saturating_mul(60);
    for offset in 1..=max_minutes {
        let candidate = now + ChronoDuration::minutes(offset as i64);
        if cron_matches(candidate, cron) {
            return Ok(candidate);
        }
    }
    Err(backup_schedule_runtime_error(
        "backup.schedule.next_cron",
        "failed to find next cron run within 366 days",
    ))
}

fn cron_matches(candidate: DateTime<Local>, cron: &CronSchedule) -> bool {
    if let Some(minute) = cron.minute {
        if candidate.minute() != minute {
            return false;
        }
    }
    if let Some(hour) = cron.hour {
        if candidate.hour() != hour {
            return false;
        }
    }
    if let Some(month) = cron.month {
        if candidate.month() != month {
            return false;
        }
    }

    let day_of_month_matches = cron.day_of_month.is_none_or(|dom| candidate.day() == dom);
    let day_of_week_matches = cron.day_of_week.is_none_or(|dow| {
        let normalized = if dow == 7 { 0 } else { dow };
        let candidate_dow = candidate.weekday().num_days_from_sunday();
        candidate_dow == normalized
    });

    match (cron.day_of_month.is_some(), cron.day_of_week.is_some()) {
        (true, true) => day_of_month_matches || day_of_week_matches,
        _ => day_of_month_matches && day_of_week_matches,
    }
}

/// Information about a backup directory on disk.
#[derive(Debug, Clone)]
pub struct BackupEntry {
    pub path: PathBuf,
    pub created_at: Option<String>,
    pub created_ts: Option<i64>,
    pub total_size_bytes: u64,
}

/// Status summary for scheduled backups.
#[derive(Debug, Clone, Serialize)]
pub struct ScheduledBackupStatus {
    pub enabled: bool,
    pub schedule: String,
    pub next_backup_at: Option<String>,
    pub last_backup_at: Option<String>,
    pub last_backup_size_bytes: Option<u64>,
    pub backups_kept: usize,
    pub max_backups: Option<u32>,
    pub destination: String,
}

/// Export a backup of the wa database to a directory archive.
///
/// Creates a backup directory containing:
/// - `database.db` — binary copy of the SQLite database (via backup API)
/// - `manifest.json` — metadata, stats, and checksums
/// - `checksums.sha256` — per-file SHA-256 checksums
///
/// Build and redact the copy in a private sibling directory. Publish the
/// completed archive with a same-filesystem rename. An explicit destination
/// must be absent or empty; an existing backup is never overwritten.
pub fn export_backup(
    db_path: &Path,
    workspace_root: &Path,
    opts: &ExportOptions,
) -> Result<ExportResult> {
    // Validate source database exists
    if !db_path.exists() {
        return Err(Error::Storage(crate::StorageError::Database(format!(
            "Database not found: {}",
            db_path.display()
        ))));
    }

    let destination = opts
        .output
        .clone()
        .unwrap_or_else(|| default_backup_path(workspace_root));
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut stage = tempfile::Builder::new();
    stage.prefix(".ft-backup-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        stage.permissions(fs::Permissions::from_mode(0o700));
    }
    let scratch = stage.tempdir_in(parent)?;
    // Keep the manifest one level below the temporary sibling so scheduled
    // retention cannot mistake a verified but unpublished copy for an archive.
    let output_dir = scratch.path().join("archive");
    let mut directory = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        directory.mode(0o700);
    }
    directory.create(&output_dir)?;

    // Step 1: Copy database using rusqlite backup API (safe, consistent snapshot)
    let dest_db_path = output_dir.join("database.db");
    backup_database(db_path, &dest_db_path)?;

    // Step 2: Redact the copied backup before checksums, SQL dump, or verification.
    let redaction = redact_backup_database(&dest_db_path)?;

    // Step 3: Compute checksum of the backed-up database
    let db_checksum = sha256_file(&dest_db_path)?;
    let db_size = fs::metadata(&dest_db_path).map_or(0, |m| m.len());

    // Step 4: Gather stats from the backup copy
    let (schema_version, stats) = read_backup_metadata(&dest_db_path)?;

    // Step 5: Build manifest
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let created_at = format_iso8601(now.as_secs());

    let manifest = BackupManifest {
        wa_version: crate::VERSION.to_string(),
        schema_version,
        created_at,
        workspace: workspace_root.display().to_string(),
        db_size_bytes: db_size,
        db_checksum: db_checksum.clone(),
        stats,
        redaction_catalog_version: redaction.catalog_version,
        redaction_patterns_checked: redaction.patterns_checked,
        redaction_applied: true,
        compressed: false,
    };

    // Step 6: Write manifest.json
    let manifest_path = output_dir.join("manifest.json");
    let manifest_json = serde_json::to_string_pretty(&manifest).map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to serialize manifest: {e}"
        )))
    })?;
    fs::write(&manifest_path, &manifest_json).map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to write manifest: {e}"
        )))
    })?;

    // Step 7: Write checksums file
    let checksums_path = output_dir.join("checksums.sha256");
    let manifest_checksum = sha256_bytes(manifest_json.as_bytes());
    let checksums_content = format!(
        "{}  database.db\n{}  manifest.json\n",
        db_checksum, manifest_checksum
    );
    fs::write(&checksums_path, &checksums_content).map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to write checksums: {e}"
        )))
    })?;

    // Step 8: Optionally include SQL text dump
    if opts.include_sql_dump {
        let sql_path = output_dir.join("database.sql");
        dump_database_sql(&dest_db_path, &sql_path)?;
    }

    // Step 9: Verify backup integrity if requested
    if opts.verify {
        verify_resolved_database(&dest_db_path, &manifest)?;
    }

    let total_size = dir_size(&output_dir);
    // Windows does not allow rename over an existing empty directory. Only
    // remove a directory that is still empty; a complete archive must win.
    #[cfg(windows)]
    if let Ok(meta) = fs::symlink_metadata(&destination) {
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err(Error::Storage(crate::StorageError::Database(
                "Backup destination is not a plain directory".to_string(),
            )));
        }
        fs::remove_dir(&destination)?;
    }
    fs::rename(&output_dir, &destination).map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to publish completed backup at {} (destination must be absent or empty): {e}",
            destination.display()
        )))
    })?;

    Ok(ExportResult {
        output_path: destination.display().to_string(),
        manifest,
        total_size_bytes: total_size,
    })
}

/// Compress the `database.db` file inside a backup directory using zstd.
///
/// After compression:
/// - Creates `database.db.zst` alongside the original
/// - Removes the uncompressed `database.db`
/// - Re-computes the checksum file to cover the compressed artifact
/// - Updates the manifest to set `compressed: true`
///
/// Returns the updated `ExportResult` with the new size.
pub fn compress_backup_dir(result: &ExportResult) -> Result<ExportResult> {
    let backup_dir = Path::new(&result.output_path);
    let db_path = backup_dir.join("database.db");
    let compressed_path = backup_dir.join("database.db.zst");

    if !db_path.exists() {
        return Err(Error::Storage(crate::StorageError::Database(format!(
            "Cannot compress: {} not found",
            db_path.display()
        ))));
    }

    // All large I/O is streamed. Keep the original until both metadata
    // files point to the complete compressed payload.
    let input = fs::File::open(&db_path)?;
    let mut staged_db = tempfile::NamedTempFile::new_in(backup_dir)?;
    zstd::stream::copy_encode(input, staged_db.as_file_mut(), 3)?;
    staged_db.as_file().sync_all()?;
    let checksum = sha256_file(staged_db.path())?;

    let mut manifest = result.manifest.clone();
    manifest.compressed = true;
    let manifest_json = serde_json::to_vec_pretty(&manifest).map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to serialize compressed backup manifest: {e}"
        )))
    })?;
    let checksums = format!(
        "{checksum}  database.db.zst\n{}  manifest.json\n",
        sha256_bytes(&manifest_json)
    );
    let mut staged_manifest = tempfile::NamedTempFile::new_in(backup_dir)?;
    staged_manifest.write_all(&manifest_json)?;
    staged_manifest.as_file().sync_all()?;
    let mut staged_checksums = tempfile::NamedTempFile::new_in(backup_dir)?;
    staged_checksums.write_all(checksums.as_bytes())?;
    staged_checksums.as_file().sync_all()?;

    staged_db.persist(&compressed_path).map_err(|e| e.error)?;
    staged_checksums
        .persist(backup_dir.join("checksums.sha256"))
        .map_err(|e| e.error)?;
    staged_manifest
        .persist(backup_dir.join("manifest.json"))
        .map_err(|e| e.error)?;
    #[cfg(unix)]
    fs::File::open(backup_dir)?.sync_all()?;
    fs::remove_file(&db_path)?;

    let total_size = dir_size(backup_dir);

    Ok(ExportResult {
        output_path: result.output_path.clone(),
        manifest,
        total_size_bytes: total_size,
    })
}

/// Compute scheduled backup status for `ft status`.
pub fn scheduled_backup_status(
    config: &crate::config::ScheduledBackupConfig,
    workspace_root: &Path,
    now: DateTime<Local>,
) -> Result<ScheduledBackupStatus> {
    let schedule = BackupSchedule::parse(&config.schedule)?;
    let destination_root = resolve_destination_root(workspace_root, config.destination.as_deref());
    let entries = list_backup_entries(&destination_root)?;
    let latest = entries.iter().max_by(|a, b| compare_backup_entries(a, b));

    let next_backup_at = if config.enabled {
        Some(format_local_datetime(schedule.next_after(now)?))
    } else {
        None
    };

    Ok(ScheduledBackupStatus {
        enabled: config.enabled,
        schedule: schedule.display_label(),
        next_backup_at,
        last_backup_at: latest.and_then(|entry| entry.created_at.clone()),
        last_backup_size_bytes: latest.map(|entry| entry.total_size_bytes),
        backups_kept: entries.len(),
        max_backups: if config.max_backups == 0 {
            None
        } else {
            Some(config.max_backups)
        },
        destination: destination_root.display().to_string(),
    })
}

/// Resolve a backup destination root directory.
#[must_use]
pub fn backup_destination_root(workspace_root: &Path, destination: Option<&str>) -> PathBuf {
    resolve_destination_root(workspace_root, destination)
}

/// Build a unique output directory for a scheduled backup.
#[must_use]
pub fn scheduled_backup_output_path(
    workspace_root: &Path,
    destination: Option<&str>,
    now: DateTime<Local>,
) -> PathBuf {
    let base_dir = resolve_destination_root(workspace_root, destination);
    let ts = format_timestamp_compact(now.timestamp().max(0) as u64);
    unique_backup_path(&base_dir, &format!("ft_backup_{ts}"))
}

// A rotation destination can be a shared directory. Only a finalized archive
// consisting entirely of our regular files belongs to the retention policy.
fn rotation_manifest(path: &Path) -> Result<Option<BackupManifest>> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return Ok(None);
    }
    let manifest_path = path.join("manifest.json");
    match fs::symlink_metadata(&manifest_path) {
        Ok(meta) if meta.is_file() && meta.len() <= 1024 * 1024 => {}
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let mut db = false;
    let mut compressed = false;
    let mut checksums = false;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            return Ok(None);
        }
        match entry.file_name().to_str() {
            Some("manifest.json" | "database.sql") => {}
            Some("checksums.sha256") => checksums = true,
            Some("database.db") => db = true,
            Some("database.db.zst") => compressed = true,
            _ => return Ok(None),
        }
    }
    if !checksums || db == compressed {
        return Ok(None);
    }
    Ok(read_backup_manifest(&manifest_path).filter(|m| {
        m.compressed == compressed && parse_manifest_timestamp(&m.created_at).is_some()
    }))
}

/// List completed backup archives under the configured destination.
pub fn list_backup_entries(base_dir: &Path) -> Result<Vec<BackupEntry>> {
    if !base_dir.exists() {
        return Ok(Vec::new());
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(base_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        if let Some(manifest) = rotation_manifest(&path)? {
            entries.push(BackupEntry {
                created_ts: parse_manifest_timestamp(&manifest.created_at),
                created_at: Some(manifest.created_at),
                total_size_bytes: dir_size(&path),
                path,
            });
        }
    }
    Ok(entries)
}

#[cfg(feature = "sync")]
pub(crate) struct SyncArchiveCandidate {
    pub path: PathBuf,
    pub problem: Option<&'static str>,
}

#[cfg(feature = "sync")]
fn generated_backup_name(name: &str) -> bool {
    let Some(stamp) = name.strip_prefix("ft_backup_") else {
        return false;
    };
    let mut parts = stamp.split('_');
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    parts.next().is_some_and(|s| s.len() == 8 && digits(s))
        && parts.next().is_some_and(|s| s.len() == 6 && digits(s))
        && parts.next().is_none_or(|s| {
            (2..=4).contains(&s.len())
                && s.parse::<u16>()
                    .is_ok_and(|n| (1..=1000).contains(&n) && format!("{n:02}") == s)
        })
        && parts.next().is_none()
}

/// Rotation only owns finalized archives. Sync also reports recognizable damaged
/// exports, so a successful run cannot silently omit a restore point.
#[cfg(feature = "sync")]
pub(crate) fn sync_archive_candidates(base: &Path) -> Result<Vec<SyncArchiveCandidate>> {
    let mut candidates = Vec::new();
    for entry in fs::read_dir(base)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".ft-backup-") || name.starts_with(".ft-sync-") {
            continue;
        }
        if rotation_manifest(&path)?.is_some() {
            candidates.push(SyncArchiveCandidate {
                path,
                problem: None,
            });
            continue;
        }
        let member = |file: &str| -> std::io::Result<Option<fs::Metadata>> {
            match path.join(file).symlink_metadata() {
                Ok(meta) => Ok(Some(meta)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            }
        };
        let manifest = member("manifest.json")?;
        let checksums = member("checksums.sha256")?;
        let plain = member("database.db")?;
        let compressed = member("database.db.zst")?;
        let has_db = plain.is_some() || compressed.is_some();
        let named = generated_backup_name(&name)
            || (name.ends_with(".backup") && (manifest.is_some() || checksums.is_some() || has_db));
        // A custom name can still be identified by the paired restore members
        // or by the export manifest schema. An unrelated manifest is insufficient.
        if !named && !(has_db && checksums.is_some()) {
            let typed_manifest = if manifest
                .as_ref()
                .is_some_and(|m| m.is_file() && m.len() <= 1024 * 1024)
            {
                let f = fs::File::open(path.join("manifest.json"))?;
                serde_json::from_reader::<_, BackupManifest>(std::io::BufReader::new(
                    f.take(1024 * 1024 + 1),
                ))
                .is_ok()
            } else {
                false
            };
            if !typed_manifest {
                continue;
            }
        }
        let reason = if !manifest.is_some_and(|m| m.is_file()) {
            "missing or non-regular manifest.json"
        } else if !checksums.is_some_and(|m| m.is_file()) {
            "missing or non-regular checksums.sha256"
        } else if !has_db {
            "missing backup database (database.db or database.db.zst)"
        } else {
            "invalid backup manifest, database layout, or unexpected archive members"
        };
        candidates.push(SyncArchiveCandidate {
            path,
            problem: Some(reason),
        });
    }
    candidates.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(candidates)
}

#[cfg(feature = "sync")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplicaMode {
    Preview,
    Apply,
}

/// Replicate the restorable payload of a finished, redacted backup. Stage and
/// verify an immutable copy before publishing it. An identical verified
/// destination is a successful retry. Optional SQL dumps are not required
/// to restore the database and do not enter the replica.
#[cfg(feature = "sync")]
pub(crate) fn replicate_backup(
    source: &Path,
    destination: &Path,
    compressed: bool,
    mode: ReplicaMode,
) -> Result<bool> {
    use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
    let invalid =
        |reason: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, reason.to_owned());
    let parent = destination
        .parent()
        .ok_or_else(|| invalid("missing replica parent"))?;
    let source_parent = source
        .parent()
        .ok_or_else(|| invalid("missing backup parent"))?;
    let name = source
        .file_name()
        .ok_or_else(|| invalid("missing archive name"))?;
    let source_dir =
        cap_std::fs::Dir::open_ambient_dir(source_parent, cap_std::ambient_authority())?
            .open_dir_nofollow(Path::new(name))?;
    let open_member = |dir: &cap_std::fs::Dir, name: &str| -> std::io::Result<_> {
        let mut options = cap_std::fs::OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        let file = dir.open_with(name, &options)?;
        if !file.metadata()?.is_file() {
            return Err(invalid("backup member is not a regular file"));
        }
        Ok(file.into_std())
    };
    let mut manifest_bytes = Vec::new();
    open_member(&source_dir, "manifest.json")?
        .take(1024 * 1024 + 1)
        .read_to_end(&mut manifest_bytes)?;
    if manifest_bytes.len() > 1024 * 1024 {
        return Err(invalid("backup manifest exceeds 1 MiB").into());
    }
    let manifest: BackupManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|e| invalid(&format!("invalid backup manifest: {e}")))?;
    if !manifest.redaction_applied {
        return Err(invalid("snapshot sync requires an export with redaction applied").into());
    }
    if compressed != manifest.compressed {
        return Err(invalid("snapshot compression changed during sync; retry").into());
    }
    let member = if manifest.compressed {
        "database.db.zst"
    } else {
        "database.db"
    };
    if mode == ReplicaMode::Apply {
        fs::create_dir_all(parent)?;
    }
    match fs::symlink_metadata(parent) {
        Ok(meta) if !meta.is_dir() => {
            return Err(invalid("snapshot destination must be a plain directory").into());
        }
        Ok(_) => {}
        Err(e) if mode == ReplicaMode::Preview && e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    // Existing archives are immutable. Verify their database in private scratch
    // as well, so SQLite can never create a journal beside a source or replica.
    let existing = match fs::symlink_metadata(destination) {
        Ok(_) => {
            rotation_manifest(destination)?
                .ok_or_else(|| invalid("snapshot name conflicts with an existing entry"))?;
            let dest_name = destination
                .file_name()
                .ok_or_else(|| invalid("missing replica name"))?;
            let dest_dir =
                cap_std::fs::Dir::open_ambient_dir(parent, cap_std::ambient_authority())?
                    .open_dir_nofollow(Path::new(dest_name))?;
            let mut dest_manifest = Vec::new();
            open_member(&dest_dir, "manifest.json")?
                .take(1024 * 1024 + 1)
                .read_to_end(&mut dest_manifest)?;
            if dest_manifest != manifest_bytes {
                return Err(invalid("snapshot name conflicts with a different manifest").into());
            }
            Some(open_member(&dest_dir, member)?)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let needs_copy = existing.is_none();
    let publish = mode == ReplicaMode::Apply && needs_copy;
    let scratch = if publish {
        tempfile::Builder::new()
            .prefix(".ft-sync-")
            .tempdir_in(parent)?
    } else {
        tempfile::Builder::new()
            .prefix(".ft-sync-check-")
            .tempdir()?
    };
    let archive = scratch.path().join("archive");
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&archive)?;
    let db_path = archive.join(member);
    let mut db = fs::File::create_new(&db_path)?;
    let source_member = open_member(&source_dir, member)?;
    let original = match existing {
        Some(replica) => {
            // Both ends must still match the same uncompressed image. The
            // replica below receives the SQLite integrity check, so verifying
            // the source stream against its digest needs no second disk copy.
            let mut source_image = backup_image_reader(source_member, compressed)?;
            let mut bounded = source_image.by_ref().take(manifest.db_size_bytes);
            let checksum = sha256_reader(&mut bounded)?;
            if bounded.limit() != 0
                || source_image.read(&mut [0; 1])? != 0
                || checksum != manifest.db_checksum
            {
                return Err(invalid("source snapshot differs from its manifest").into());
            }
            replica
        }
        None => source_member,
    };
    let expected_len = original.metadata()?.len();
    if !compressed && expected_len != manifest.db_size_bytes {
        return Err(invalid("snapshot size differs from its manifest").into());
    }
    if std::io::copy(&mut original.take(expected_len), &mut db)? != expected_len {
        return Err(invalid("snapshot changed while copying; retry").into());
    }
    if publish {
        db.sync_all()?;
    }
    drop(db);
    if compressed {
        verify_backup(&archive, &manifest)?;
    } else {
        verify_resolved_database(&db_path, &manifest)?;
    }
    if !publish {
        return Ok(needs_copy);
    }
    let checksums = format!(
        "{}  {member}\n{}  manifest.json\n",
        sha256_file(&db_path)?,
        sha256_bytes(&manifest_bytes)
    );
    for (name, bytes) in [
        ("manifest.json", manifest_bytes.as_slice()),
        ("checksums.sha256", checksums.as_bytes()),
    ] {
        let mut file = fs::File::create_new(archive.join(name))?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    #[cfg(unix)]
    fs::File::open(&archive)?.sync_all()?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        &archive,
        rustix::fs::CWD,
        destination,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(std::io::Error::from)?;
    // Windows cannot replace a directory using MoveFileEx.
    #[cfg(windows)]
    fs::rename(&archive, destination)?;
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    return Err(
        std::io::Error::other("atomic no-replace directory publication is unavailable").into(),
    );
    #[cfg(unix)]
    fs::File::open(parent)?.sync_all()?;
    Ok(true)
}

// Recheck eligibility immediately before removal. Remove only archive files:
// a file added after the inspection prevents rmdir and is left intact.
fn remove_rotation_archive(path: &Path) -> Result<bool> {
    let Some(manifest) = rotation_manifest(path)? else {
        return Ok(false);
    };
    let database = if manifest.compressed {
        "database.db.zst"
    } else {
        "database.db"
    };
    for name in [
        database,
        "database.sql",
        "checksums.sha256",
        "manifest.json",
    ] {
        match fs::remove_file(path.join(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    fs::remove_dir(path)?;
    Ok(true)
}

/// Summary of retention/rotation pruning.
#[derive(Debug, Clone)]
pub struct PruneSummary {
    pub removed: usize,
    pub kept: usize,
}

/// Prune backups by retention and max count.
pub fn prune_backups(
    base_dir: &Path,
    retention_days: u32,
    max_backups: u32,
    now: DateTime<Local>,
) -> Result<PruneSummary> {
    let mut entries = list_backup_entries(base_dir)?;
    if entries.is_empty() {
        return Ok(PruneSummary {
            removed: 0,
            kept: 0,
        });
    }

    entries.sort_by(compare_backup_entries);
    let cutoff = (retention_days > 0)
        .then(|| (now - ChronoDuration::days(i64::from(retention_days))).timestamp());
    let excess = if max_backups == 0 {
        0
    } else {
        entries.len().saturating_sub(max_backups as usize)
    };
    let mut removed = 0;
    for (index, entry) in entries.iter().enumerate() {
        if index < excess
            || cutoff
                .zip(entry.created_ts)
                .is_some_and(|(cut, ts)| ts < cut)
        {
            match remove_rotation_archive(&entry.path) {
                Ok(true) => removed += 1,
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(path = %entry.path.display(), %error, "Failed to prune backup");
                }
            }
        }
    }
    let kept = list_backup_entries(base_dir)?.len();
    Ok(PruneSummary { removed, kept })
}

fn backup_image_reader(file: fs::File, compressed: bool) -> Result<Box<dyn Read>> {
    if compressed {
        Ok(Box::new(zstd::stream::read::Decoder::new(file)?))
    } else {
        Ok(Box::new(file))
    }
}

/// Copy the manifest's exact image into private storage before SQLite opens it.
/// An archive can be moved or have SQLite sidecars beside it during restore.
/// Neither later path lookups nor sidecars may change the image we verified.
fn stage_verified_database(
    backup_dir: &Path,
    manifest: &BackupManifest,
) -> Result<(tempfile::TempDir, i32)> {
    let mut stage = tempfile::Builder::new();
    stage.prefix(".ft-restore-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        stage.permissions(fs::Permissions::from_mode(0o700));
    }
    let scratch = stage.tempdir()?;
    let image = scratch.path().join("database.db");
    let mut output = fs::File::create_new(&image)?;
    let member = if manifest.compressed {
        "database.db.zst"
    } else {
        "database.db"
    };
    let mut input = backup_image_reader(
        fs::File::open(backup_dir.join(member))?,
        manifest.compressed,
    )?;
    // Bound disk usage by the declared size, including for compressed streams.
    let written = std::io::copy(
        &mut input.by_ref().take(manifest.db_size_bytes),
        &mut output,
    )?;
    if written != manifest.db_size_bytes || input.read(&mut [0; 1])? != 0 {
        return Err(Error::Storage(crate::StorageError::Database(format!(
            "Backup verification failed: database size differs from manifest db_size_bytes {}",
            manifest.db_size_bytes
        ))));
    }
    drop(output);
    let schema_version = verify_resolved_database(&image, manifest)?;
    Ok((scratch, schema_version))
}

/// Verify an already-resolved (uncompressed) database file against its manifest.
fn verify_resolved_database(db_path: &Path, manifest: &BackupManifest) -> Result<i32> {
    let actual_checksum = sha256_file(db_path)?;
    if actual_checksum != manifest.db_checksum {
        return Err(Error::Storage(crate::StorageError::Database(format!(
            "Backup verification failed: checksum mismatch (expected {}, got {})",
            manifest.db_checksum, actual_checksum
        ))));
    }

    // Verify the database can be opened and queried
    let conn = Connection::open(db_path).map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Backup verification failed: cannot open database: {e}"
        )))
    })?;
    set_backup_busy_timeout(&conn, "backup verification")?;

    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(|e| {
            Error::Storage(crate::StorageError::Database(format!(
                "Backup verification failed: integrity check error: {e}"
            )))
        })?;

    if integrity != "ok" {
        return Err(Error::Storage(crate::StorageError::Database(format!(
            "Backup verification failed: integrity check returned: {integrity}"
        ))));
    }

    crate::storage::get_user_version(&conn)
}

/// Verify the database image named in the manifest, independent of archive sidecars.
pub fn verify_backup(backup_dir: &Path, manifest: &BackupManifest) -> Result<()> {
    stage_verified_database(backup_dir, manifest).map(drop)
}

/// Result of an import operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportResult {
    /// Path of the backup that was imported
    pub source_path: String,
    /// Manifest from the imported backup
    pub manifest: BackupManifest,
    /// Path to the pre-import safety backup (if created)
    pub safety_backup_path: Option<String>,
    /// Whether this was a dry-run
    pub dry_run: bool,
}

/// Options for import.
#[derive(Debug, Clone, Default)]
pub struct ImportOptions {
    /// If true, only verify and show what would happen
    pub dry_run: bool,
    /// If true, skip interactive confirmation
    pub yes: bool,
    /// If true, skip creating a safety backup of current data
    pub no_safety_backup: bool,
}

/// Load and verify a backup manifest from a backup directory.
pub fn load_backup_manifest(backup_dir: &Path) -> Result<BackupManifest> {
    let manifest_path = backup_dir.join("manifest.json");
    if !manifest_path.exists() {
        return Err(Error::Storage(crate::StorageError::Database(format!(
            "No manifest.json found in backup directory: {}",
            backup_dir.display()
        ))));
    }

    let data = fs::read_to_string(&manifest_path).map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to read manifest: {e}"
        )))
    })?;

    let manifest: BackupManifest = serde_json::from_str(&data).map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to parse manifest: {e}"
        )))
    })?;

    Ok(manifest)
}

fn check_import_schema(version: i32) -> Result<()> {
    if version > SCHEMA_VERSION {
        return Err(Error::Storage(crate::StorageError::Database(format!(
            "Backup schema version {version} is newer than supported version {SCHEMA_VERSION}. \
             Upgrade ft before importing this backup."
        ))));
    }
    Ok(())
}

/// Import (restore) a backup into the target database location.
///
/// Safety:
/// - Verifies backup integrity before importing
/// - Creates a safety backup of the current database (unless opted out)
/// - Refuses to import if schema version is incompatible
/// - Dry-run mode shows what would happen without modifying anything
pub fn import_backup(
    backup_dir: &Path,
    target_db_path: &Path,
    workspace_root: &Path,
    opts: &ImportOptions,
) -> Result<ImportResult> {
    // Step 1: Load and validate manifest
    let manifest = load_backup_manifest(backup_dir)?;

    // Step 2: Check schema compatibility
    check_import_schema(manifest.schema_version)?;

    // Keep this verified private image alive through the destination transaction.
    let (verified, image_schema_version) = stage_verified_database(backup_dir, &manifest)?;
    // Older exporters wrote their build's supported version into the manifest.
    // They can overstate an older image or understate a newer one.
    check_import_schema(image_schema_version)?;
    let backup_db = verified.path().join("database.db");

    // Dry-run: report what would happen and return
    if opts.dry_run {
        let safety_backup_path = if target_db_path.exists() && !opts.no_safety_backup {
            let path = default_backup_path(workspace_root);
            Some(path.display().to_string())
        } else {
            None
        };

        return Ok(ImportResult {
            source_path: backup_dir.display().to_string(),
            manifest,
            safety_backup_path,
            dry_run: true,
        });
    }

    // Step 4: Create safety backup of current database
    let safety_backup_path = if target_db_path.exists() && !opts.no_safety_backup {
        let safety_opts = ExportOptions {
            output: None, // default timestamped path
            include_sql_dump: false,
            verify: true,
        };
        let safety_result = export_backup(target_db_path, workspace_root, &safety_opts)?;
        Some(safety_result.output_path)
    } else {
        None
    };

    // SQLite must own the destination transaction, including hot-journal
    // recovery and WAL checkpointing. Other connections can still be reading
    // the old WAL snapshot or committing to it while a restore is attempted.
    backup_database(&backup_db, target_db_path)?;

    Ok(ImportResult {
        source_path: backup_dir.display().to_string(),
        manifest,
        safety_backup_path,
        dry_run: false,
    })
}

// --- Internal helpers ---

fn set_backup_busy_timeout(conn: &Connection, context: &str) -> Result<()> {
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| {
            Error::Storage(crate::StorageError::Database(format!(
                "Failed to configure SQLite busy timeout for {context}: {e}"
            )))
        })
}

/// Use rusqlite's online backup API for a consistent snapshot.
fn backup_database(src_path: &Path, dest_path: &Path) -> Result<()> {
    let src = Connection::open_with_flags(src_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| {
            Error::Storage(crate::StorageError::Database(format!(
                "Failed to open source database: {e}"
            )))
        })?;
    // Source is the LIVE production DB. Without busy_timeout, a concurrent
    // writer makes the online-backup read locks fail immediately with
    // SQLITE_BUSY and the backup aborts. Match the standard 5s recipe.
    set_backup_busy_timeout(&src, "source database backup")?;

    let mut dest = Connection::open(dest_path).map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to create backup database: {e}"
        )))
    })?;

    set_backup_busy_timeout(&dest, "destination database backup")?;
    let backup = rusqlite::backup::Backup::new(&src, &mut dest).map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to initialize backup: {e}"
        )))
    })?;

    // BUSY and LOCKED are successful Rust return values from step(), but
    // neither commits the destination. Only SQLITE_DONE completes a copy.
    let outcome = backup.step(-1).map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!("Backup failed: {e}")))
    })?;
    match outcome {
        rusqlite::backup::StepResult::Done => Ok(()),
        other => Err(Error::Storage(crate::StorageError::Database(format!(
            "SQLite backup did not complete ({other:?}); retry after concurrent writers finish"
        )))),
    }
}

#[derive(Debug, Clone)]
struct BackupRedactionInfo {
    catalog_version: String,
    patterns_checked: usize,
}

fn backup_redaction_catalog_version() -> String {
    crate::redactor::secret_catalog_version()
}

fn redact_backup_database(db_path: &Path) -> Result<BackupRedactionInfo> {
    let conn = Connection::open(db_path).map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to open backup database for redaction: {e}"
        )))
    })?;
    set_backup_busy_timeout(&conn, "backup redaction")?;
    conn.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA secure_delete=ON;")
        .map_err(|e| {
            Error::Storage(crate::StorageError::Database(format!(
                "Failed to configure backup database redaction journaling: {e}"
            )))
        })?;

    let redactor = crate::redactor::Redactor::new();
    verify_backup_delivery_payloads(&conn, &redactor)?;
    for table in backup_redaction_tables(&conn)? {
        for column in backup_redaction_columns(&conn, &table)? {
            if backup_redaction_payload_column(&table, &column) {
                redact_backup_text_column(&conn, &redactor, &table, &column)?;
            }
        }
    }
    rebuild_backup_output_segments_fts(&conn)?;
    // The online backup also copies free pages and unused bytes within live
    // pages. Enabling secure_delete now cannot erase data deleted before the
    // snapshot, even when every current row is clean and there is no FTS index.
    conn.execute_batch("VACUUM").map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to vacuum redacted backup database: {e}"
        )))
    })?;

    Ok(BackupRedactionInfo {
        catalog_version: backup_redaction_catalog_version(),
        patterns_checked: crate::redactor::secret_pattern_names().count(),
    })
}

// These envelopes can be replayed after import. The recorder identity hashes
// its text, and connector dispatch must retain exactly the operation originally
// admitted. Keep the original bytes or refuse the archive before publication.
fn verify_backup_delivery_payloads(
    conn: &Connection,
    redactor: &crate::redactor::Redactor,
) -> Result<()> {
    for (table, column) in [
        ("recorder_delivery_ledger", "event_json"),
        ("connector_ingress_delivery", "record_json"),
        ("connector_outbox", "record_json"),
    ] {
        if !backup_sqlite_table_exists(conn, table)? {
            continue;
        }
        let read_error = |_: rusqlite::Error| {
            Error::Storage(crate::StorageError::Database(format!(
                "Could not inspect delivery records in {table} for backup redaction"
            )))
        };
        let mut stmt = conn
            .prepare(&format!("SELECT {column} FROM {table}"))
            .map_err(read_error)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(read_error)?;
        for row in rows {
            let raw = row.map_err(read_error)?;
            let value: serde_json::Value = serde_json::from_str(&raw).map_err(|_| {
                Error::Storage(crate::StorageError::Database(format!(
                    "Invalid JSON in {table}.{column} prevents backup redaction"
                )))
            })?;
            if delivery_contains_secret(&raw, &value, redactor) {
                return Err(Error::Storage(crate::StorageError::Database(format!(
                    "Backup refused: {table}.{column} contains sensitive delivery data. \
                     Rewriting a delivery could change the operation or its replay identity."
                ))));
            }
        }
    }
    Ok(())
}

fn delivery_contains_secret(
    raw: &str,
    value: &serde_json::Value,
    redactor: &crate::redactor::Redactor,
) -> bool {
    // Ignore the catalog's existing replacement marker when matching assignments.
    // This lets an already sanitized {"password":"[REDACTED]"} pass unchanged.
    let matches = |text: &str| {
        redactor.contains_secrets(text)
            && (!text.contains(redactor.marker())
                || redactor.contains_secrets(&text.replace(redactor.marker(), "")))
    };
    // Check the original representation as well as decoded keys and values.
    // JSON escaping and terminal formatting can split a recognizable token.
    if matches(raw) || matches(&value.to_string()) {
        return true;
    }
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        match value {
            serde_json::Value::String(s) => {
                if matches(&crate::output::normalize_terminal_text_for_redaction(s)) {
                    return true;
                }
            }
            serde_json::Value::Array(values) => pending.extend(values),
            serde_json::Value::Object(fields) => {
                if fields
                    .keys()
                    .any(|k| matches(&crate::output::normalize_terminal_text_for_redaction(k)))
                {
                    return true;
                }
                pending.extend(fields.values());
            }
            _ => {}
        }
    }
    false
}

fn backup_redaction_tables(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("PRAGMA table_list").map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to list backup database tables for redaction: {e}"
        )))
    })?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    });
    let rows = rows.map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to query backup database tables for redaction: {e}"
        )))
    })?;

    let mut tables = Vec::new();
    for row in rows {
        let (schema, name, kind) = row.map_err(|e| {
            Error::Storage(crate::StorageError::Database(format!(
                "Failed to read backup database table metadata for redaction: {e}"
            )))
        })?;
        if schema == "main" && kind == "table" && !name.starts_with("sqlite_") {
            tables.push(name);
        }
    }
    Ok(tables)
}

fn backup_redaction_columns(conn: &Connection, table_name: &str) -> Result<Vec<String>> {
    let pragma_sql = format!("PRAGMA table_xinfo({})", quote_identifier(table_name));
    let mut stmt = conn.prepare(&pragma_sql).map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to list backup database columns for {table_name}: {e}"
        )))
    })?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, i64>(6)?,
        ))
    });
    let rows = rows.map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to query backup database columns for {table_name}: {e}"
        )))
    })?;

    let mut columns = Vec::new();
    for row in rows {
        let (name, declared_type, hidden) = row.map_err(|e| {
            Error::Storage(crate::StorageError::Database(format!(
                "Failed to read backup database column metadata for {table_name}: {e}"
            )))
        })?;
        if hidden == 0 && backup_redaction_text_affinity(declared_type.as_deref()) {
            columns.push(name);
        }
    }
    Ok(columns)
}

fn backup_sqlite_table_exists(conn: &Connection, table_name: &str) -> Result<bool> {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        rusqlite::params![table_name],
        |_| Ok(()),
    )
    .optional()
    .map(|row| row.is_some())
    .map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to check backup database table {table_name}: {e}"
        )))
    })
}

fn rebuild_backup_output_segments_fts(conn: &Connection) -> Result<()> {
    if !backup_sqlite_table_exists(conn, "output_segments_fts")? {
        return Ok(());
    }

    conn.execute_batch("INSERT INTO output_segments_fts(output_segments_fts) VALUES('rebuild')")
        .map_err(|e| {
            Error::Storage(crate::StorageError::Database(format!(
                "Failed to rebuild redacted backup output_segments_fts index: {e}"
            )))
        })?;
    Ok(())
}

fn backup_redaction_text_affinity(declared_type: Option<&str>) -> bool {
    let Some(declared_type) = declared_type else {
        return false;
    };
    let upper = declared_type.trim().to_ascii_uppercase();
    upper.contains("TEXT")
        || upper.contains("CHAR")
        || upper.contains("CLOB")
        || upper.contains("JSON")
}

fn backup_redaction_payload_column(table_name: &str, column_name: &str) -> bool {
    match table_name {
        "output_segments" => column_name == "content",
        "output_gaps" | "policy_denied_audit" | "pane_reservations" => column_name == "reason",
        "events" => matches!(column_name, "extracted" | "matched_text"),
        "event_labels" => matches!(column_name, "label" | "created_by"),
        "event_notes" => matches!(column_name, "note" | "updated_by"),
        "event_mutes" => matches!(column_name, "identity_key" | "created_by" | "reason"),
        "agent_sessions" => matches!(column_name, "session_id" | "external_id" | "external_meta"),
        "workflow_executions" => {
            matches!(
                column_name,
                "wait_condition" | "context" | "result" | "error"
            )
        }
        "workflow_step_logs" => {
            matches!(
                column_name,
                "result_data" | "policy_summary" | "verification_refs"
            )
        }
        "workflow_action_plans" => column_name == "plan_json",
        "prepared_plans" => matches!(column_name, "params_json" | "plan_json" | "risk_summary"),
        "audit_actions" => matches!(
            column_name,
            "decision_reason" | "input_summary" | "verification_summary" | "decision_context"
        ),
        "action_undo" => matches!(column_name, "undo_hint" | "undo_payload"),
        "approval_tokens" => {
            matches!(
                column_name,
                "workspace_id" | "action_fingerprint" | "risk_summary"
            )
        }
        "panes" => matches!(column_name, "title" | "cwd" | "tty_name" | "ignore_reason"),
        "accounts" => matches!(column_name, "account_id" | "name"),
        "config" | "semantic_store_metadata" => column_name == "value",
        "saved_searches" => matches!(column_name, "name" | "query" | "last_error"),
        "maintenance_log" => matches!(column_name, "message" | "metadata"),
        "secret_scan_reports" => matches!(column_name, "scope_json" | "report_json"),
        "usage_metrics" => column_name == "metadata",
        "notification_history" => matches!(
            column_name,
            "title" | "body" | "error_message" | "acknowledged_by" | "action_taken" | "metadata"
        ),
        "pane_bookmarks" => matches!(column_name, "alias" | "tags" | "description"),
        "mux_sessions" => matches!(column_name, "topology_json" | "window_metadata_json"),
        "session_checkpoints" => column_name == "metadata_json",
        "mux_pane_state" => matches!(
            column_name,
            "cwd" | "command" | "env_json" | "terminal_state_json" | "agent_metadata_json"
        ),
        "agent_profiles" => matches!(
            column_name,
            "name" | "role" | "tags" | "shell" | "command" | "env" | "metadata"
        ),
        "profiles_applied_log" => matches!(column_name, "profile_name" | "panes_spawned_json"),
        "fleet_mutation_receipts" => column_name == "receipt_json",
        "passports" => matches!(column_name, "agent_id" | "payload"),
        "recorder_events" => matches!(column_name, "payload_json" | "event_id" | "batch_id"),
        "recorder_batches" => matches!(column_name, "batch_id" | "response_json"),
        "recorder_checkpoints" => column_name == "consumer",
        _ => matches!(column_name, "content" | "data" | "message" | "description"),
    }
}

fn backup_redaction_unique_text_column(table_name: &str, column_name: &str) -> bool {
    matches!(
        (table_name, column_name),
        ("event_labels", "label")
            | ("event_mutes", "identity_key")
            | ("accounts", "account_id")
            | ("saved_searches" | "agent_profiles", "name")
            | ("pane_bookmarks", "alias")
            | ("passports", "agent_id")
            | ("recorder_batches", "batch_id")
            | ("recorder_checkpoints", "consumer")
    )
}

fn backup_redacted_cell_value(
    table_name: &str,
    column_name: &str,
    rowid: i64,
    redacted: String,
) -> String {
    if backup_redaction_unique_text_column(table_name, column_name) {
        format!("{redacted}#redacted-rowid-{rowid}")
    } else {
        redacted
    }
}

fn redact_backup_text_column(
    conn: &Connection,
    redactor: &crate::redactor::Redactor,
    table_name: &str,
    column_name: &str,
) -> Result<()> {
    let quoted_table = quote_identifier(table_name);
    let quoted_column = quote_identifier(column_name);
    let select_sql = format!(
        "SELECT rowid, {quoted_column} FROM {quoted_table} WHERE {quoted_column} IS NOT NULL"
    );
    let mut stmt = conn.prepare(&select_sql).map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to prepare backup redaction scan for {table_name}.{column_name}: {e}"
        )))
    })?;
    let mut rows = stmt.query([]).map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to query backup redaction scan for {table_name}.{column_name}: {e}"
        )))
    })?;

    let mut updates = Vec::new();
    while let Some(row) = rows.next().map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to read backup redaction row for {table_name}.{column_name}: {e}"
        )))
    })? {
        let rowid: i64 = row.get(0).map_err(|e| {
            Error::Storage(crate::StorageError::Database(format!(
                "Failed to read rowid for backup redaction of {table_name}.{column_name}: {e}"
            )))
        })?;
        let text = match row.get_ref(1).map_err(|e| {
            Error::Storage(crate::StorageError::Database(format!(
                "Failed to inspect backup redaction cell for {table_name}.{column_name}: {e}"
            )))
        })? {
            rusqlite::types::ValueRef::Text(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            _ => continue,
        };
        let mut redacted = redactor.redact(&text);
        if matches!(
            (table_name, column_name),
            ("output_segments", "content") | ("panes", "title") | ("events", "matched_text")
        ) && redacted
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            // A color change in the middle of a credential can hide it from a
            // raw scan. Keep formatting byte-for-byte when the visible text is clean.
            let visible = crate::output::normalize_terminal_text_for_redaction(&redacted);
            if visible != redacted && redactor.contains_secrets(&visible) {
                redacted = redactor.redact(&visible);
            }
        }
        if redacted != text {
            updates.push((
                rowid,
                backup_redacted_cell_value(table_name, column_name, rowid, redacted),
            ));
        }
    }
    drop(rows);
    drop(stmt);

    for (rowid, redacted) in updates {
        update_backup_redacted_cell(conn, table_name, column_name, rowid, &redacted)?;
    }
    Ok(())
}

fn update_backup_redacted_cell(
    conn: &Connection,
    table_name: &str,
    column_name: &str,
    rowid: i64,
    redacted: &str,
) -> Result<()> {
    if table_name == "output_segments" && column_name == "content" {
        let content_len = i64::try_from(redacted.len()).map_err(|_| {
            Error::Storage(crate::StorageError::Database(format!(
                "Redacted output_segments content length exceeds i64 for rowid {rowid}"
            )))
        })?;
        conn.execute(
            "UPDATE output_segments
             SET content = ?1, content_len = ?2, content_hash = NULL
             WHERE rowid = ?3",
            rusqlite::params![redacted, content_len, rowid],
        )
        .map_err(|e| {
            Error::Storage(crate::StorageError::Database(format!(
                "Failed to update redacted backup output_segments rowid {rowid}: {e}"
            )))
        })?;
        return Ok(());
    }

    let quoted_table = quote_identifier(table_name);
    let quoted_column = quote_identifier(column_name);
    let update_sql = format!("UPDATE {quoted_table} SET {quoted_column} = ?1 WHERE rowid = ?2");
    conn.execute(&update_sql, rusqlite::params![redacted, rowid])
        .map_err(|e| {
            Error::Storage(crate::StorageError::Database(format!(
                "Failed to update redacted backup cell {table_name}.{column_name} rowid {rowid}: {e}"
            )))
        })?;
    Ok(())
}

/// Dump the database to a SQL text file using sqlite3 .dump equivalent.
fn dump_database_sql(db_path: &Path, sql_path: &Path) -> Result<()> {
    let conn = Connection::open(db_path).map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to open database for SQL dump: {e}"
        )))
    })?;
    // Reading the LIVE DB while a writer holds the write lock returns
    // SQLITE_BUSY without busy_timeout. Cheap insurance for the dump path.
    set_backup_busy_timeout(&conn, "SQL dump")?;

    let mut file = fs::File::create(sql_path).map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to create SQL dump file: {e}"
        )))
    })?;

    let write_err = |e: std::io::Error| {
        Error::Storage(crate::StorageError::Database(format!(
            "SQL dump write failed: {e}"
        )))
    };

    // Write header
    writeln!(file, "-- wa database backup (SQL dump)").map_err(&write_err)?;
    let schema_version = crate::storage::get_user_version(&conn)?;
    writeln!(file, "-- Schema version: {schema_version}").map_err(&write_err)?;
    writeln!(file, "PRAGMA foreign_keys=OFF;").map_err(&write_err)?;
    writeln!(file, "BEGIN TRANSACTION;").map_err(&write_err)?;
    writeln!(file, "PRAGMA user_version={schema_version};").map_err(&write_err)?;

    let schema = load_dump_schema(&conn)?;

    for table in &schema.tables {
        let name = &table.name;
        writeln!(file, "\n-- Table: {name}").map_err(&write_err)?;
        writeln!(file, "{};", table.create_sql).map_err(&write_err)?;
        dump_rows_as_inserts(&conn, &mut file, name, false)?;
    }

    if !schema.virtual_tables.is_empty() {
        writeln!(file, "\n-- Virtual tables").map_err(&write_err)?;
        for table in &schema.virtual_tables {
            writeln!(file, "{};", table.create_sql).map_err(&write_err)?;
        }
        for table in &schema.virtual_tables {
            match table.virtual_table_restore_strategy {
                Some(VirtualTableRestoreStrategy::RebuildExternalContent) => {
                    let quoted = quote_identifier(&table.name);
                    writeln!(file, "INSERT INTO {quoted}({quoted}) VALUES('rebuild');")
                        .map_err(&write_err)?;
                }
                Some(VirtualTableRestoreStrategy::DumpRows) => {
                    dump_rows_as_inserts(&conn, &mut file, &table.name, true)?;
                }
                Some(VirtualTableRestoreStrategy::DumpShadowTables) => {
                    dump_fts5_shadow_tables(&conn, &mut file, &table.name)?;
                }
                None => {}
            }
        }
    }

    if !schema.views.is_empty() {
        writeln!(file, "\n-- Views").map_err(&write_err)?;
        for view in &schema.views {
            writeln!(file, "{};", view.create_sql).map_err(&write_err)?;
        }
    }

    // Dump indexes
    let mut idx_stmt = conn
        .prepare(
            "SELECT sql FROM sqlite_master WHERE type='index' AND sql IS NOT NULL ORDER BY name",
        )
        .map_err(|e| {
            Error::Storage(crate::StorageError::Database(format!(
                "Failed to list indexes: {e}"
            )))
        })?;

    let indexes: Vec<String> = idx_stmt
        .query_map([], |row| row.get(0))
        .map_err(|e| {
            Error::Storage(crate::StorageError::Database(format!(
                "Failed to query indexes: {e}"
            )))
        })?
        .filter_map(|r| r.ok())
        .collect();

    if !indexes.is_empty() {
        writeln!(file, "\n-- Indexes").map_err(&write_err)?;
        for idx_sql in &indexes {
            writeln!(file, "{idx_sql};").map_err(&write_err)?;
        }
    }

    let mut trigger_stmt = conn
        .prepare(
            "SELECT sql FROM sqlite_master WHERE type='trigger' AND sql IS NOT NULL ORDER BY name",
        )
        .map_err(|e| {
            Error::Storage(crate::StorageError::Database(format!(
                "Failed to list triggers: {e}"
            )))
        })?;

    let triggers: Vec<String> = trigger_stmt
        .query_map([], |row| row.get(0))
        .map_err(|e| {
            Error::Storage(crate::StorageError::Database(format!(
                "Failed to query triggers: {e}"
            )))
        })?
        .filter_map(|r| r.ok())
        .collect();

    if !triggers.is_empty() {
        writeln!(file, "\n-- Triggers").map_err(&write_err)?;
        for trigger_sql in &triggers {
            writeln!(file, "{trigger_sql};").map_err(&write_err)?;
        }
    }

    writeln!(file, "\nCOMMIT;").map_err(&write_err)?;
    writeln!(file, "PRAGMA foreign_keys=ON;").map_err(&write_err)?;

    Ok(())
}

/// Read the copied database's schema generation and row counts.
fn read_backup_metadata(db_path: &Path) -> Result<(i32, BackupStats)> {
    let conn = Connection::open(db_path).map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to open database for stats: {e}"
        )))
    })?;
    // Live DB; allow SQLite to retry under writer contention.
    set_backup_busy_timeout(&conn, "backup statistics")?;

    let count = |table: &str| -> u64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM \"{table}\""), [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap_or(0) as u64
    };

    let schema_version = crate::storage::get_user_version(&conn)?;
    let stats = BackupStats {
        panes: count("panes"),
        segments: count("output_segments"),
        events: count("events"),
        audit_actions: count("audit_actions"),
        workflow_executions: count("workflow_executions"),
    };
    Ok((schema_version, stats))
}

/// Compute SHA-256 of a file.
fn sha256_file(path: &Path) -> Result<String> {
    sha256_reader(fs::File::open(path)?)
}

fn sha256_reader(mut input: impl Read) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Compute SHA-256 of bytes.
fn sha256_bytes(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

#[derive(Debug, Clone)]
struct DumpSchemaObject {
    name: String,
    create_sql: String,
    virtual_table_restore_strategy: Option<VirtualTableRestoreStrategy>,
}

#[derive(Debug, Clone, Default)]
struct DumpSchema {
    tables: Vec<DumpSchemaObject>,
    virtual_tables: Vec<DumpSchemaObject>,
    views: Vec<DumpSchemaObject>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VirtualTableRestoreStrategy {
    DumpRows,
    RebuildExternalContent,
    DumpShadowTables,
}

fn dump_rows_as_inserts<W: Write>(
    conn: &Connection,
    writer: &mut W,
    table_name: &str,
    include_rowid: bool,
) -> Result<()> {
    let select_sql = if include_rowid {
        format!("SELECT rowid, * FROM {}", quote_identifier(table_name))
    } else {
        format!("SELECT * FROM {}", quote_identifier(table_name))
    };

    let mut row_stmt = match conn.prepare(&select_sql) {
        Ok(stmt) => stmt,
        Err(e) => {
            tracing::warn!(
                table = %table_name,
                error = %e,
                "Failed to prepare SQL dump query"
            );
            return Ok(());
        }
    };

    let value_count = row_stmt.column_count();
    let column_names = if include_rowid {
        let mut names = Vec::with_capacity(value_count);
        names.push(quote_identifier("rowid"));
        names.extend((1..value_count).map(|i| {
            let name = row_stmt.column_name(i).unwrap_or("?");
            quote_identifier(name)
        }));
        names
    } else {
        (0..value_count)
            .map(|i| {
                let name = row_stmt.column_name(i).unwrap_or("?");
                quote_identifier(name)
            })
            .collect()
    };

    let mut rows = match row_stmt.query([]) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(
                table = %table_name,
                error = %e,
                "Failed to query table for SQL dump"
            );
            return Ok(());
        }
    };

    while let Ok(Some(row)) = rows.next() {
        let values: Vec<String> = (0..value_count)
            .map(|i| match row.get_ref(i) {
                Ok(rusqlite::types::ValueRef::Null) => "NULL".to_string(),
                Ok(rusqlite::types::ValueRef::Integer(v)) => v.to_string(),
                Ok(rusqlite::types::ValueRef::Real(f)) => f.to_string(),
                Ok(rusqlite::types::ValueRef::Text(t)) => {
                    let s = String::from_utf8_lossy(t);
                    format!("'{}'", s.replace('\'', "''"))
                }
                Ok(rusqlite::types::ValueRef::Blob(b)) => {
                    format!("X'{}'", hex::encode(b))
                }
                Err(_) => "NULL".to_string(),
            })
            .collect();

        writeln!(
            writer,
            "INSERT INTO {} ({}) VALUES ({});",
            quote_identifier(table_name),
            column_names.join(", "),
            values.join(", ")
        )
        .map_err(|e| {
            Error::Storage(crate::StorageError::Database(format!(
                "SQL dump write failed: {e}"
            )))
        })?;
    }

    Ok(())
}

/// Dump FTS5 shadow tables for contentless virtual tables.
///
/// Contentless FTS5 tables (`content=''`) don't store the original text, so
/// `SELECT * FROM fts_table` returns empty strings. The only way to back up
/// the index is to dump the underlying shadow tables directly.
fn dump_fts5_shadow_tables<W: Write>(
    conn: &Connection,
    writer: &mut W,
    table_name: &str,
) -> Result<()> {
    let write_err = |e: std::io::Error| {
        Error::Storage(crate::StorageError::Database(format!(
            "SQL dump write failed: {e}"
        )))
    };

    writeln!(writer, "PRAGMA writable_schema=ON;").map_err(&write_err)?;

    for suffix in &["config", "content", "data", "docsize", "idx"] {
        let shadow_name = format!("{table_name}_{suffix}");
        let exists: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name=?1",
                [&shadow_name],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if exists {
            let quoted = quote_identifier(&shadow_name);
            writeln!(writer, "DELETE FROM {quoted};").map_err(&write_err)?;
            dump_rows_as_inserts(conn, writer, &shadow_name, false)?;
        }
    }

    writeln!(writer, "PRAGMA writable_schema=OFF;").map_err(&write_err)?;
    Ok(())
}

fn virtual_table_restore_strategy(create_sql: &str) -> VirtualTableRestoreStrategy {
    let lowered = create_sql.to_ascii_lowercase();
    if !lowered.contains("using fts5") {
        return VirtualTableRestoreStrategy::DumpRows;
    }

    match find_fts5_option_value(&lowered, "content") {
        Some(content) if !content.is_empty() => VirtualTableRestoreStrategy::RebuildExternalContent,
        Some(_) => VirtualTableRestoreStrategy::DumpShadowTables, // content='' → contentless
        None => VirtualTableRestoreStrategy::DumpRows,            // internal content (default FTS5)
    }
}

fn find_fts5_option_value(sql: &str, option_name: &str) -> Option<String> {
    let bytes = sql.as_bytes();
    let option_bytes = option_name.as_bytes();
    let mut search_from = 0;
    while search_from + option_bytes.len() <= bytes.len() {
        let relative = sql[search_from..].find(option_name)?;
        let start = search_from + relative;
        let end = start + option_bytes.len();
        search_from = end;

        if start > 0 && is_sql_identifier_char(bytes[start - 1]) {
            continue;
        }
        if end < bytes.len() && is_sql_identifier_char(bytes[end]) {
            continue;
        }

        let mut cursor = end;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() || bytes[cursor] != b'=' {
            continue;
        }
        cursor += 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() {
            return Some(String::new());
        }

        let quote = bytes[cursor];
        if matches!(quote, b'\'' | b'"') {
            cursor += 1;
            let mut value = String::new();
            while cursor < bytes.len() {
                if bytes[cursor] == quote {
                    if cursor + 1 < bytes.len() && bytes[cursor + 1] == quote {
                        value.push(quote as char);
                        cursor += 2;
                        continue;
                    }
                    return Some(value.trim().to_string());
                }
                value.push(bytes[cursor] as char);
                cursor += 1;
            }
            return Some(value.trim().to_string());
        }

        let start_value = cursor;
        while cursor < bytes.len() && !matches!(bytes[cursor], b',' | b')') {
            cursor += 1;
        }
        return Some(sql[start_value..cursor].trim().to_string());
    }

    None
}

fn is_sql_identifier_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn load_dump_schema(conn: &Connection) -> Result<DumpSchema> {
    let mut stmt = conn.prepare("PRAGMA table_list").map_err(|e| {
        Error::Storage(crate::StorageError::Database(format!(
            "Failed to inspect schema objects: {e}"
        )))
    })?;

    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| {
            Error::Storage(crate::StorageError::Database(format!(
                "Failed to query schema objects: {e}"
            )))
        })?;

    let mut schema = DumpSchema::default();
    for row in rows {
        let (schema_name, object_name, object_type) = row.map_err(|e| {
            Error::Storage(crate::StorageError::Database(format!(
                "Failed to read schema object row: {e}"
            )))
        })?;

        if schema_name != "main" || object_name.starts_with("sqlite_") {
            continue;
        }

        let Some(create_sql) = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = ?1 AND sql IS NOT NULL",
                [object_name.as_str()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| {
                Error::Storage(crate::StorageError::Database(format!(
                    "Failed to load schema SQL for {object_name}: {e}"
                )))
            })?
        else {
            continue;
        };

        match object_type.as_str() {
            "table" => schema.tables.push(DumpSchemaObject {
                name: object_name,
                create_sql,
                virtual_table_restore_strategy: None,
            }),
            "virtual" => schema.virtual_tables.push(DumpSchemaObject {
                name: object_name,
                virtual_table_restore_strategy: Some(virtual_table_restore_strategy(&create_sql)),
                create_sql,
            }),
            "view" => schema.views.push(DumpSchemaObject {
                name: object_name,
                create_sql,
                virtual_table_restore_strategy: None,
            }),
            "shadow" => {}
            _ => {}
        }
    }

    schema.tables.sort_by(|a, b| a.name.cmp(&b.name));
    schema.virtual_tables.sort_by(|a, b| a.name.cmp(&b.name));
    schema.views.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(schema)
}

fn quote_identifier(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn resolve_destination_root(workspace_root: &Path, destination: Option<&str>) -> PathBuf {
    match destination {
        Some(raw) => {
            let expanded = expand_tilde(raw);
            if expanded.is_absolute() {
                expanded
            } else {
                workspace_root.join(expanded)
            }
        }
        None => workspace_root.join(".ft").join("backups"),
    }
}

fn unique_backup_path(base_dir: &Path, base_name: &str) -> PathBuf {
    let mut candidate = base_dir.join(base_name);
    if !candidate.exists() {
        return candidate;
    }
    for idx in 1..=1000 {
        let name = format!("{base_name}_{idx:02}");
        candidate = base_dir.join(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    candidate
}

fn parse_manifest_timestamp(created_at: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(created_at)
        .ok()
        .map(|dt| dt.timestamp())
}

fn compare_backup_entries(a: &BackupEntry, b: &BackupEntry) -> Ordering {
    match (a.created_ts, b.created_ts) {
        (Some(ts_a), Some(ts_b)) => ts_a.cmp(&ts_b),
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => a.path.cmp(&b.path),
    }
}

fn format_local_datetime(value: DateTime<Local>) -> String {
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        value.year(),
        value.month(),
        value.day(),
        value.hour(),
        value.minute(),
        value.second()
    )
}

fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from(path));
    }
    if let Some(suffix) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(suffix);
        }
    }
    PathBuf::from(path)
}

/// Generate default backup path based on timestamp.
fn default_backup_path(workspace_root: &Path) -> PathBuf {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let ts = format_timestamp_compact(now.as_secs());
    unique_backup_path(
        &workspace_root.join(".ft").join("backups"),
        &format!("ft_backup_{ts}"),
    )
}

/// Format epoch seconds as compact timestamp: YYYYMMDD_HHMMSS
fn format_timestamp_compact(epoch_secs: u64) -> String {
    // Use chrono-free approach: compute date/time from epoch
    let secs = epoch_secs;
    let days = secs / 86400;
    let time_secs = secs % 86400;
    let hours = time_secs / 3600;
    let minutes = (time_secs % 3600) / 60;
    let seconds = time_secs % 60;

    // Compute date from days since epoch (1970-01-01)
    let (year, month, day) = days_to_ymd(days);

    format!("{year:04}{month:02}{day:02}_{hours:02}{minutes:02}{seconds:02}")
}

/// Format epoch seconds as ISO-8601 string.
fn format_iso8601(epoch_secs: u64) -> String {
    let secs = epoch_secs;
    let days = secs / 86400;
    let time_secs = secs % 86400;
    let hours = time_secs / 3600;
    let minutes = (time_secs % 3600) / 60;
    let seconds = time_secs % 60;

    let (year, month, day) = days_to_ymd(days);

    format!("{year:04}-{month:02}-{day:02}T{hours:02}:{minutes:02}:{seconds:02}Z")
}

/// Convert days since epoch to (year, month, day).
fn days_to_ymd(days: u64) -> (u64, u64, u64) {
    // Civil calendar algorithm
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d)
}

/// Compute total size of a directory.
fn dir_size(path: &Path) -> u64 {
    fs::read_dir(path).map_or(0, |entries| {
        entries
            .filter_map(|e| e.ok())
            .map(|e: std::fs::DirEntry| e.metadata().map_or(0, |m| m.len()))
            .sum()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Timelike};
    use tempfile::TempDir;

    const BACKUP_REDACTION_TEST_SECRET: &str =
        "sk-ant-api03-aBcDeFgHiJkLmNoPqRsTuVwXyZ1234567890aBcDeFgHiJkLmNoPqRs";

    fn create_test_db(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS panes (id INTEGER PRIMARY KEY, name TEXT);
            CREATE TABLE IF NOT EXISTS output_segments (id INTEGER PRIMARY KEY, data TEXT);
            CREATE TABLE IF NOT EXISTS events (id INTEGER PRIMARY KEY, type TEXT);
            CREATE TABLE IF NOT EXISTS audit_actions (id INTEGER PRIMARY KEY, action TEXT);
            CREATE TABLE IF NOT EXISTS workflow_executions (id INTEGER PRIMARY KEY, name TEXT);
            INSERT INTO panes (name) VALUES ('test_pane_1'), ('test_pane_2');
            INSERT INTO output_segments (data) VALUES ('segment1'), ('segment2'), ('segment3');
            INSERT INTO events (type) VALUES ('compaction_warning');
            PRAGMA user_version = 7;
            ",
        )
        .unwrap();
        conn
    }

    fn create_test_db_with_backup_secret(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "
            CREATE TABLE panes (
                pane_id INTEGER PRIMARY KEY,
                title TEXT,
                cwd TEXT,
                tty_name TEXT,
                ignore_reason TEXT,
                first_seen_at INTEGER NOT NULL,
                last_seen_at INTEGER NOT NULL
            );
            CREATE TABLE output_segments (
                id INTEGER PRIMARY KEY,
                pane_id INTEGER NOT NULL,
                seq INTEGER NOT NULL,
                content TEXT NOT NULL,
                content_len INTEGER NOT NULL,
                content_hash TEXT,
                captured_at INTEGER NOT NULL
            );
            CREATE VIRTUAL TABLE output_segments_fts USING fts5(
                content,
                content='output_segments',
                content_rowid='id'
            );
            CREATE TRIGGER output_segments_ai AFTER INSERT ON output_segments BEGIN
                INSERT INTO output_segments_fts(rowid, content) VALUES (new.id, new.content);
            END;
            CREATE TRIGGER output_segments_ad AFTER DELETE ON output_segments BEGIN
                INSERT INTO output_segments_fts(output_segments_fts, rowid, content)
                VALUES('delete', old.id, old.content);
            END;
            CREATE TRIGGER output_segments_au AFTER UPDATE ON output_segments BEGIN
                INSERT INTO output_segments_fts(output_segments_fts, rowid, content)
                VALUES('delete', old.id, old.content);
                INSERT INTO output_segments_fts(rowid, content) VALUES (new.id, new.content);
            END;
            CREATE TABLE events (
                id INTEGER PRIMARY KEY,
                pane_id INTEGER NOT NULL,
                extracted TEXT,
                matched_text TEXT
            );
            CREATE TABLE audit_actions (
                id INTEGER PRIMARY KEY,
                input_summary TEXT,
                verification_summary TEXT,
                decision_context TEXT
            );
            CREATE TABLE policy_denied_audit (
                id INTEGER PRIMARY KEY,
                reason TEXT NOT NULL
            );
            CREATE TABLE event_labels (
                event_id INTEGER NOT NULL,
                label TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                created_by TEXT,
                PRIMARY KEY (event_id, label)
            );
            CREATE TABLE approval_tokens (
                id INTEGER PRIMARY KEY,
                code_hash TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL,
                workspace_id TEXT NOT NULL,
                action_kind TEXT NOT NULL,
                action_fingerprint TEXT NOT NULL,
                risk_summary TEXT
            );
            CREATE TABLE agent_profiles (
                name TEXT PRIMARY KEY NOT NULL,
                role TEXT NOT NULL DEFAULT '',
                tags TEXT NOT NULL DEFAULT '[]',
                shell TEXT NOT NULL DEFAULT '',
                command TEXT,
                env TEXT NOT NULL DEFAULT '{}',
                metadata TEXT NOT NULL DEFAULT '{}',
                created_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL
            );
            CREATE TABLE fleet_mutation_receipts (
                idempotency_key TEXT PRIMARY KEY NOT NULL,
                payload_fingerprint TEXT NOT NULL,
                action TEXT NOT NULL,
                plan_id TEXT NOT NULL,
                dry_run INTEGER NOT NULL DEFAULT 0,
                receipt_json TEXT NOT NULL,
                recorded_at_ms INTEGER NOT NULL
            );
            CREATE TABLE passports (
                agent_id TEXT NOT NULL,
                pane_id INTEGER NOT NULL,
                generation INTEGER NOT NULL,
                signed_at_ms INTEGER NOT NULL,
                payload TEXT NOT NULL,
                PRIMARY KEY (agent_id, pane_id)
            );
            CREATE TABLE recorder_events (
                ordinal INTEGER PRIMARY KEY,
                segment_id INTEGER NOT NULL DEFAULT 0,
                byte_offset INTEGER NOT NULL,
                payload_json TEXT NOT NULL,
                payload_bytes INTEGER NOT NULL,
                event_id TEXT NOT NULL,
                pane_id INTEGER NOT NULL,
                schema_version TEXT NOT NULL,
                recorded_at_ms INTEGER NOT NULL,
                batch_id TEXT NOT NULL,
                inserted_at_ms INTEGER NOT NULL
            );
            CREATE TABLE recorder_batches (
                batch_id TEXT PRIMARY KEY,
                response_json TEXT NOT NULL,
                committed_at_ms INTEGER NOT NULL
            );
            -- Projection-only redaction fixture, deliberately not a current
            -- schema replica: this test needs only the sensitive column that
            -- backup redaction rewrites. Current v38 checkpoint/lifecycle DDL
            -- is exercised by storage and snapshot fixtures.
            CREATE TABLE session_checkpoints (
                id INTEGER PRIMARY KEY,
                metadata_json TEXT
            );
            ",
        )
        .unwrap();

        let secret = BACKUP_REDACTION_TEST_SECRET;
        let content = format!("captured token {secret} after catalog bump");
        let content_len = i64::try_from(content.len()).unwrap();
        conn.execute(
            "INSERT INTO panes (pane_id, title, cwd, tty_name, ignore_reason, first_seen_at, last_seen_at)
             VALUES (1, ?1, ?2, ?3, ?4, 0, 0)",
            rusqlite::params![
                format!("pane {secret}"),
                format!("/tmp/{secret}"),
                format!("/dev/{secret}"),
                format!("ignore {secret}"),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO output_segments
             (id, pane_id, seq, content, content_len, content_hash, captured_at)
             VALUES (1, 1, 0, ?1, ?2, 'original-hash', 0)",
            rusqlite::params![content, content_len],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events (pane_id, extracted, matched_text) VALUES (1, ?1, ?2)",
            rusqlite::params![
                format!(r#"{{"token":"{secret}"}}"#),
                format!("matched {secret}"),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO audit_actions (input_summary, verification_summary, decision_context)
             VALUES (?1, ?2, ?3)",
            rusqlite::params![
                format!("input {secret}"),
                format!("verify {secret}"),
                format!(r#"{{"secret":"{secret}"}}"#),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO policy_denied_audit (reason) VALUES (?1)",
            rusqlite::params![format!("denied {secret}")],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO event_labels (event_id, label, created_at, created_by)
             VALUES (1, ?1, 0, ?2)",
            rusqlite::params![format!("label {secret}"), format!("operator {secret}")],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO approval_tokens
             (code_hash, created_at, expires_at, workspace_id, action_kind, action_fingerprint, risk_summary)
             VALUES ('hash', 0, 1, ?1, 'send_text', ?2, ?3)",
            rusqlite::params![
                format!("workspace {secret}"),
                format!("fingerprint {secret}"),
                format!("risk {secret}"),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO agent_profiles
             (name, role, tags, shell, command, env, metadata, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 0)",
            rusqlite::params![
                format!("profile {secret}"),
                format!("role {secret}"),
                format!(r#"["tag {secret}"]"#),
                format!("shell {secret}"),
                format!("command {secret}"),
                format!(r#"{{"TOKEN":"{secret}"}}"#),
                format!(r#"{{"note":"{secret}"}}"#),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO fleet_mutation_receipts
             (idempotency_key, payload_fingerprint, action, plan_id, dry_run, receipt_json, recorded_at_ms)
             VALUES ('idem', 'fingerprint', 'scale', 'plan', 0, ?1, 0)",
            rusqlite::params![format!(r#"{{"receipt":"{secret}"}}"#)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO passports (agent_id, pane_id, generation, signed_at_ms, payload)
             VALUES (?1, 1, 1, 0, ?2)",
            rusqlite::params![
                format!("agent {secret}"),
                format!(r#"{{"passport":"{secret}"}}"#),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO recorder_events
             (ordinal, segment_id, byte_offset, payload_json, payload_bytes, event_id, pane_id,
              schema_version, recorded_at_ms, batch_id, inserted_at_ms)
             VALUES (1, 1, 0, ?1, 1, ?2, 1, '1', 0, ?3, 0)",
            rusqlite::params![
                format!(r#"{{"event":"{secret}"}}"#),
                format!("event {secret}"),
                format!("batch {secret}"),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO recorder_batches (batch_id, response_json, committed_at_ms)
             VALUES (?1, ?2, 0)",
            rusqlite::params![
                format!("batch {secret}"),
                format!(r#"{{"response":"{secret}"}}"#),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_checkpoints (id, metadata_json) VALUES (1, ?1)",
            rusqlite::params![format!(r#"{{"metadata":"{secret}"}}"#)],
        )
        .unwrap();
        conn
    }

    fn create_test_db_with_virtual_objects(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "
            CREATE TABLE output_segments (
                id INTEGER PRIMARY KEY,
                content TEXT NOT NULL
            );
            CREATE VIRTUAL TABLE output_segments_fts USING fts5(
                content,
                content='output_segments',
                content_rowid='id'
            );
            CREATE TRIGGER output_segments_ai AFTER INSERT ON output_segments BEGIN
                INSERT INTO output_segments_fts(rowid, content) VALUES (new.id, new.content);
            END;
            CREATE TRIGGER output_segments_ad AFTER DELETE ON output_segments BEGIN
                INSERT INTO output_segments_fts(output_segments_fts, rowid, content)
                VALUES('delete', old.id, old.content);
            END;
            CREATE VIEW action_history AS
                SELECT id, content FROM output_segments;
            INSERT INTO output_segments (id, content) VALUES (1, 'hello backup');
            INSERT INTO output_segments (id, content) VALUES (2, 'world search');
            ",
        )
        .unwrap();
        conn
    }

    fn create_test_db_with_contentless_fts(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "
            CREATE VIRTUAL TABLE notes_fts USING fts5(
                title,
                body,
                content=''
            );
            INSERT INTO notes_fts(rowid, title, body) VALUES
                (1, 'alpha', 'hello backup'),
                (2, 'beta', 'world search');
            ",
        )
        .unwrap();
        conn
    }

    fn create_test_db_with_rtree(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "
            CREATE VIRTUAL TABLE boxes USING rtree(
                id,
                min_x, max_x,
                min_y, max_y
            );
            INSERT INTO boxes VALUES (1, 0.0, 1.0, 0.0, 1.0);
            INSERT INTO boxes VALUES (2, 2.0, 3.0, 2.0, 3.0);
            ",
        )
        .unwrap();
        conn
    }

    #[test]
    fn export_creates_valid_backup() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("test.db");
        let _conn = create_test_db(&db_path);
        drop(_conn);

        let output_dir = tmp.path().join("backup");
        let opts = ExportOptions {
            output: Some(output_dir.clone()),
            include_sql_dump: true,
            verify: true,
        };

        let result = export_backup(&db_path, tmp.path(), &opts).unwrap();

        // Check files exist
        assert!(output_dir.join("database.db").exists());
        assert!(output_dir.join("manifest.json").exists());
        assert!(output_dir.join("checksums.sha256").exists());
        assert!(output_dir.join("database.sql").exists());

        let sql = fs::read_to_string(output_dir.join("database.sql")).unwrap();
        assert!(sql.lines().any(|line| line == "-- Schema version: 7"));
        let restored = Connection::open_in_memory().unwrap();
        restored.execute_batch(&sql).unwrap();
        assert_eq!(crate::storage::get_user_version(&restored).unwrap(), 7);

        // Check manifest
        assert_eq!(result.manifest.schema_version, 7);
        assert_eq!(result.manifest.stats.panes, 2);
        assert_eq!(result.manifest.stats.segments, 3);
        assert_eq!(result.manifest.stats.events, 1);
        assert_eq!(result.manifest.stats.audit_actions, 0);
        assert_ne!(result.manifest.db_checksum, "");
        assert!(result.manifest.redaction_applied);
        assert_ne!(result.manifest.redaction_catalog_version, "");
        assert!(result.manifest.redaction_patterns_checked > 0);
    }

    #[test]
    fn export_redacts_secrets_split_by_terminal_formatting_and_preserves_clean_color() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("source.db");
        let source = create_test_db_with_backup_secret(&db);
        let split = BACKUP_REDACTION_TEST_SECRET.replacen("sk-ant", "sk-\x1b[31mant", 1);
        let clean = "\x1b[32mready\x1b[0m";
        for (id, content) in [(2, split.as_str()), (3, clean)] {
            source
                .execute(
                    "INSERT INTO output_segments (id, pane_id, seq, content, content_len, content_hash, captured_at)
                     VALUES (?1, 1, ?1, ?2, length(CAST(?2 AS BLOB)), 'original', 0)",
                    rusqlite::params![id, content],
                )
                .unwrap();
        }
        let options = ExportOptions {
            include_sql_dump: true,
            verify: true,
            ..Default::default()
        };
        let result = export_backup(&db, tmp.path(), &options).unwrap();
        let dir = Path::new(&result.output_path);
        let archive = Connection::open(dir.join("database.db")).unwrap();
        let read = |id: i64| -> (String, i64, Option<String>) {
            archive
                .query_row(
                    "SELECT content, content_len, content_hash FROM output_segments WHERE id=?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap()
        };
        let marker = crate::redactor::Redactor::new().marker().to_owned();
        assert_eq!(read(2), (marker.clone(), marker.len() as i64, None));
        assert_eq!(
            read(3),
            (
                clean.to_owned(),
                clean.len() as i64,
                Some("original".into())
            )
        );
        assert!(
            !fs::read_to_string(dir.join("database.sql"))
                .unwrap()
                .contains(&split)
        );
    }

    #[test]
    fn backup_preserves_safe_delivery_envelopes_and_refuses_sensitive_ones() {
        for (table, column) in [
            ("recorder_delivery_ledger", "event_json"),
            ("connector_ingress_delivery", "record_json"),
            ("connector_outbox", "record_json"),
        ] {
            let tmp = TempDir::new().unwrap();
            let db = tmp.path().join("source.db");
            let source = create_test_db(&db);
            source
                .execute_batch(&format!("CREATE TABLE {table} ({column} TEXT NOT NULL)"))
                .unwrap();
            let clean = r#"{ "payload": {"password":"[REDACTED]"}, "sequence": 9 }"#;
            source
                .execute(&format!("INSERT INTO {table} VALUES (?1)"), [clean])
                .unwrap();
            let opts = ExportOptions {
                output: Some(tmp.path().join("safe")),
                include_sql_dump: true,
                verify: true,
            };
            let archive = export_backup(&db, tmp.path(), &opts).unwrap();
            let copy =
                Connection::open(Path::new(&archive.output_path).join("database.db")).unwrap();
            let saved: String = copy
                .query_row(&format!("SELECT {column} FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(saved, clean);

            // The serialized JSON and the unnormalized string each split the
            // catalog prefix. The decoded, terminal-normalized text exposes it.
            let obscured = BACKUP_REDACTION_TEST_SECRET.replacen("sk-ant", "sk-\x1b[0mant", 1);
            let json = serde_json::json!({"payload": [{"text": obscured}]}).to_string();
            source
                .execute(&format!("UPDATE {table} SET {column} = ?1"), [&json])
                .unwrap();
            let refused = tmp.path().join("refused");
            let opts = ExportOptions {
                output: Some(refused.clone()),
                ..opts
            };
            let err = export_backup(&db, tmp.path(), &opts)
                .unwrap_err()
                .to_string();
            assert!(err.contains(table));
            assert!(!err.contains(BACKUP_REDACTION_TEST_SECRET));
            assert!(!refused.exists());
            let live: String = source
                .query_row(&format!("SELECT {column} FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(live, json);
        }
    }

    #[test]
    fn export_discards_deleted_bytes_even_when_no_live_row_requires_redaction() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("source.db");
        let source = create_test_db(&db);
        let marker = "ft-deleted-output-regression";
        source.execute_batch("PRAGMA secure_delete=OFF").unwrap();
        source
            .execute(
                "INSERT INTO output_segments (data) VALUES (?1)",
                [marker.repeat(500)],
            )
            .unwrap();
        source
            .execute(
                "DELETE FROM output_segments WHERE id = last_insert_rowid()",
                [],
            )
            .unwrap();
        drop(source);
        let contains_marker = |path: &Path| {
            fs::read(path)
                .unwrap()
                .windows(marker.len())
                .any(|window| window == marker.as_bytes())
        };
        assert!(contains_marker(&db));
        let archive = export_backup(&db, tmp.path(), &ExportOptions::default()).unwrap();
        let archived_db = Path::new(&archive.output_path).join("database.db");
        assert!(!contains_marker(&archived_db));
        assert!(contains_marker(&db));
    }

    #[test]
    fn failed_redaction_never_publishes_the_raw_database() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("source.db");
        let source = create_test_db_with_backup_secret(&db);
        source
            .execute_batch(
                "CREATE TRIGGER refuse_export_update BEFORE UPDATE OF title ON panes
                 BEGIN SELECT RAISE(ABORT, 'test redaction failure'); END;",
            )
            .unwrap();
        drop(source);
        let dest = tmp.path().join("export");
        let options = ExportOptions {
            output: Some(dest.clone()),
            include_sql_dump: true,
            verify: true,
        };
        assert!(export_backup(&db, tmp.path(), &options).is_err());
        assert!(!dest.exists());
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[cfg(feature = "sync")]
    #[test]
    fn snapshot_transfer_publishes_verified_immutable_backups_and_retries() {
        use crate::config::{Config, SyncDirection, SyncTargetConfig, WorkspaceLayout};
        use crate::sync::{
            SnapshotDecision, SyncCategory, SyncPlan, SyncPlanOptions, apply_snapshot_sync,
            build_sync_plan, preview_snapshot_sync,
        };

        let tmp = TempDir::new().unwrap();
        let local = tmp.path().join("custom-backups");
        let remote = tmp.path().join("mounted");
        let db = tmp.path().join("source.db");
        drop(create_test_db(&db));
        let mut config = Config::default();
        config.backup.scheduled.destination = Some(local.display().to_string());
        config.sync.enabled = true;
        config.sync.targets.push(SyncTargetConfig {
            name: "mounted".into(),
            default_direction: SyncDirection::Pull,
            endpoint: "localhost".into(),
            transport: "local".into(),
            root: remote.display().to_string(),
            ..Default::default()
        });
        let layout = WorkspaceLayout::new(
            tmp.path().to_owned(),
            &Default::default(),
            &Default::default(),
        );
        let plan = |config: &Config, direction| {
            build_sync_plan(
                config,
                &layout,
                SyncPlanOptions {
                    target: None,
                    direction,
                    dry_run: false,
                    apply: true,
                    yes: true,
                    allow_overwrite: false,
                    include: vec![SyncCategory::Snapshots],
                    config_path: None,
                },
            )
            .unwrap()
        };
        let preview = |config: &Config, plan: &SyncPlan| {
            let mut dry = plan.clone();
            dry.apply = false;
            dry.dry_run = true;
            preview_snapshot_sync(config, &dry).unwrap()
        };
        let export = |name: &str| {
            export_backup(
                &db,
                tmp.path(),
                &ExportOptions {
                    output: Some(local.join(name)),
                    include_sql_dump: true,
                    verify: true,
                },
            )
            .unwrap()
        };
        export("plain");
        compress_backup_dir(&export("compressed")).unwrap();
        fs::write(local.join("live.db"), "not a backup").unwrap();
        let push = plan(&config, Some(SyncDirection::Push));
        let entries = preview(&config, &push).unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            ["compressed", "plain"]
        );
        assert!(
            entries
                .iter()
                .all(|e| e.decision == SnapshotDecision::Copy && e.blocked_by.is_none())
        );
        assert!(
            !remote.exists(),
            "preview must not create even the destination root"
        );
        assert_eq!(apply_snapshot_sync(&config, &push).unwrap().copied, 2);
        assert_eq!(
            apply_snapshot_sync(&config, &push).unwrap().already_present,
            2
        );
        assert!(
            preview(&config, &push)
                .unwrap()
                .iter()
                .all(|e| e.decision == SnapshotDecision::AlreadyPresent)
        );
        let copies = remote.join("snapshots");
        assert!(!copies.join("live.db").exists());
        assert!(!copies.join("plain/database.sql").exists());
        assert!(copies.join("compressed/database.db.zst").is_file());

        config.backup.scheduled.destination =
            Some(tmp.path().join("restored").display().to_string());
        config.sync.deny_paths.push("compressed/**".to_string());
        let pull = plan(&config, None);
        let entries = preview(&config, &pull).unwrap();
        assert_eq!(entries[0].decision, SnapshotDecision::Excluded);
        assert_eq!(entries[1].decision, SnapshotDecision::Copy);
        assert!(!tmp.path().join("restored").exists());
        let receipt = apply_snapshot_sync(&config, &pull).unwrap();
        assert_eq!((receipt.copied, receipt.excluded), (1, 1));
        let restored = tmp.path().join("restored/plain");
        verify_backup(&restored, &load_backup_manifest(&restored).unwrap()).unwrap();
        fs::write(restored.join("database.db"), "conflicting content").unwrap();
        let entries = preview(&config, &pull).unwrap();
        assert!(matches!(
            &entries[1].decision,
            SnapshotDecision::Rejected { .. }
        ));
        assert!(apply_snapshot_sync(&config, &pull).is_err());
        assert_eq!(
            fs::read(restored.join("database.db")).unwrap(),
            b"conflicting content"
        );
        // A conflicting first archive stops apply. Preview still inspects the
        // later names, but identifies which earlier archive prevents their copy.
        config.sync.deny_paths.clear();
        config.backup.scheduled.destination = Some(local.display().to_string());
        config.sync.targets[0].root = tmp.path().join("conflicts").display().to_string();
        let conflicted = plan(&config, Some(SyncDirection::Push));
        let conflicts = tmp.path().join("conflicts/snapshots");
        fs::create_dir_all(&conflicts).unwrap();
        fs::write(conflicts.join("compressed"), b"operator data").unwrap();
        let entries = preview(&config, &conflicted).unwrap();
        assert!(matches!(
            &entries[0].decision,
            SnapshotDecision::Rejected { .. }
        ));
        assert_eq!(entries[1].decision, SnapshotDecision::Copy);
        assert_eq!(entries[1].blocked_by.as_deref(), Some("compressed"));
        assert!(apply_snapshot_sync(&config, &conflicted).is_err());
        assert_eq!(
            fs::read(conflicts.join("compressed")).unwrap(),
            b"operator data"
        );
        assert!(!conflicts.join("plain").exists());

        fs::write(local.join("compressed/database.db.zst"), b"corrupt frame").unwrap();
        // A healthy existing replica must not hide source corruption on retry.
        config.sync.targets[0].root = remote.display().to_string();
        let retry = plan(&config, Some(SyncDirection::Push));
        let entries = preview(&config, &retry).unwrap();
        assert!(matches!(
            &entries[0].decision,
            SnapshotDecision::Rejected { .. }
        ));
        assert_eq!(entries[1].decision, SnapshotDecision::AlreadyPresent);
        assert!(apply_snapshot_sync(&config, &retry).is_err());
        let replica = copies.join("compressed");
        verify_backup(&replica, &load_backup_manifest(&replica).unwrap()).unwrap();

        config.sync.targets[0].root = tmp.path().join("new-target").display().to_string();
        let corrupt = plan(&config, Some(SyncDirection::Push));
        let entries = preview(&config, &corrupt).unwrap();
        assert!(matches!(
            &entries[0].decision,
            SnapshotDecision::Rejected { .. }
        ));
        assert!(!tmp.path().join("new-target").exists());
        assert!(apply_snapshot_sync(&config, &corrupt).is_err());
        assert!(!tmp.path().join("new-target/snapshots/compressed").exists());

        config.sync.targets[0].transport = "ssh".into();
        assert!(preview(&config, &plan(&config, None)).is_none());
        assert!(apply_snapshot_sync(&config, &plan(&config, None)).is_err());
    }

    #[cfg(feature = "sync")]
    #[test]
    fn sync_reports_torn_exports_and_ignores_unrelated_directories() {
        use crate::config::{Config, SyncDirection, SyncTargetConfig, WorkspaceLayout};
        use crate::sync::{
            SnapshotDecision, SyncCategory, SyncPlanOptions, apply_snapshot_sync, build_sync_plan,
            preview_snapshot_sync,
        };

        let temp = TempDir::new().unwrap();
        let source = temp.path().join("backups");
        let target = temp.path().join("replicas");
        fs::create_dir(&source).unwrap();
        let db = temp.path().join("live.db");
        drop(create_test_db(&db));
        let valid = source.join("valid");
        export_backup(
            &db,
            temp.path(),
            &ExportOptions {
                output: Some(valid.clone()),
                include_sql_dump: false,
                verify: true,
            },
        )
        .unwrap();

        for name in [
            "ft_backup_20261130_235959",
            "ft_backup_20261130_235959_01",
            "torn",
            "foreign",
            "unused.backup",
            ".ft-backup-in-progress",
            "ft_backup_notes",
        ] {
            fs::create_dir(source.join(name)).unwrap();
        }
        let corrupt = source.join("ft_backup_20261130_235959_01");
        fs::write(corrupt.join("manifest.json"), b"{").unwrap();
        fs::write(corrupt.join("database.db"), b"partial").unwrap();
        fs::write(corrupt.join("checksums.sha256"), b"").unwrap();
        fs::copy(
            valid.join("manifest.json"),
            source.join("torn/manifest.json"),
        )
        .unwrap();
        fs::copy(
            valid.join("checksums.sha256"),
            source.join("torn/checksums.sha256"),
        )
        .unwrap();
        fs::write(
            source.join("foreign/manifest.json"),
            br#"{"name":"some other product"}"#,
        )
        .unwrap();
        fs::write(source.join("foreign/checksums.sha256"), b"").unwrap();
        fs::copy(
            valid.join("manifest.json"),
            source.join(".ft-backup-in-progress/manifest.json"),
        )
        .unwrap();

        let mut config = Config::default();
        config.sync.enabled = true;
        config.backup.scheduled.destination = Some(source.display().to_string());
        config.sync.targets.push(SyncTargetConfig {
            name: "replica".into(),
            transport: "local".into(),
            endpoint: "localhost".into(),
            root: target.display().to_string(),
            ..Default::default()
        });
        let layout = WorkspaceLayout::new(
            temp.path().to_owned(),
            &Default::default(),
            &Default::default(),
        );
        let mut plan = build_sync_plan(
            &config,
            &layout,
            SyncPlanOptions {
                direction: SyncDirection::Push,
                target: None,
                dry_run: true,
                apply: false,
                yes: true,
                include: vec![SyncCategory::Snapshots],
                allow_overwrite: false,
                config_path: None,
            },
        )
        .unwrap();
        let entries = preview_snapshot_sync(&config, &plan).unwrap().unwrap();
        assert_eq!(
            entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            [
                "ft_backup_20261130_235959",
                "ft_backup_20261130_235959_01",
                "torn",
                "valid"
            ]
        );
        for (entry, expected) in entries.iter().zip([
            "manifest.json",
            "invalid backup manifest",
            "missing backup database",
        ]) {
            assert!(
                matches!(&entry.decision, SnapshotDecision::Rejected { reason } if reason.contains(expected))
            );
        }
        assert_eq!(entries[3].decision, SnapshotDecision::Copy);
        assert_eq!(
            entries[3].blocked_by.as_deref(),
            Some("ft_backup_20261130_235959")
        );
        assert_eq!(list_backup_entries(&source).unwrap().len(), 1);
        assert!(!target.exists());
        plan.dry_run = false;
        plan.apply = true;
        assert!(apply_snapshot_sync(&config, &plan).is_err());
        assert!(!target.exists());
    }

    #[test]
    fn export_accepts_an_empty_destination_and_preserves_a_completed_archive() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("source.db");
        drop(create_test_db(&db));
        let dest = tmp.path().join("export");
        fs::create_dir(&dest).unwrap();
        let options = ExportOptions {
            output: Some(dest.clone()),
            ..Default::default()
        };
        let original = export_backup(&db, tmp.path(), &options).unwrap();
        Connection::open(&db)
            .unwrap()
            .execute("DELETE FROM panes", [])
            .unwrap();
        assert!(export_backup(&db, tmp.path(), &options).is_err());
        verify_backup(&dest, &original.manifest).unwrap();
    }

    #[test]
    fn export_redacts_backup_database_sql_dump_and_import_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("secret.db");
        let _conn = create_test_db_with_backup_secret(&db_path);
        drop(_conn);

        let output_dir = tmp.path().join("backup");
        let opts = ExportOptions {
            output: Some(output_dir.clone()),
            include_sql_dump: true,
            verify: true,
        };

        let result = export_backup(&db_path, tmp.path(), &opts).unwrap();

        assert!(result.manifest.redaction_applied);
        assert!(
            result
                .manifest
                .redaction_catalog_version
                .starts_with("live-secret-patterns-v2-sha256:")
        );
        assert_eq!(
            result.manifest.redaction_patterns_checked,
            crate::redactor::secret_pattern_names().count()
        );

        let db_bytes = fs::read(output_dir.join("database.db")).unwrap();
        let db_text = String::from_utf8_lossy(&db_bytes);
        assert!(!db_text.contains(BACKUP_REDACTION_TEST_SECRET));
        assert!(db_text.contains("[REDACTED]"));
        assert!(!output_dir.join("database.db-wal").exists());
        assert!(!output_dir.join("database.db-shm").exists());

        let sql_dump = fs::read_to_string(output_dir.join("database.sql")).unwrap();
        assert!(!sql_dump.contains(BACKUP_REDACTION_TEST_SECRET));
        assert!(sql_dump.contains("[REDACTED]"));

        let backup_conn = Connection::open(output_dir.join("database.db")).unwrap();
        let (content, content_len, content_hash): (String, i64, Option<String>) = backup_conn
            .query_row(
                "SELECT content, content_len, content_hash FROM output_segments WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert!(!content.contains(BACKUP_REDACTION_TEST_SECRET));
        assert!(content.contains("[REDACTED]"));
        assert_eq!(content_len, i64::try_from(content.len()).unwrap());
        assert!(content_hash.is_none());

        let pane_title: String = backup_conn
            .query_row("SELECT title FROM panes WHERE pane_id = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(!pane_title.contains(BACKUP_REDACTION_TEST_SECRET));
        assert!(pane_title.contains("[REDACTED]"));

        let denial_reason: String = backup_conn
            .query_row(
                "SELECT reason FROM policy_denied_audit WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!denial_reason.contains(BACKUP_REDACTION_TEST_SECRET));
        assert!(denial_reason.contains("[REDACTED]"));

        let profile_env: String = backup_conn
            .query_row("SELECT env FROM agent_profiles", [], |row| row.get(0))
            .unwrap();
        assert!(!profile_env.contains(BACKUP_REDACTION_TEST_SECRET));
        assert!(profile_env.contains("[REDACTED]"));

        let profile_name: String = backup_conn
            .query_row("SELECT name FROM agent_profiles", [], |row| row.get(0))
            .unwrap();
        assert!(!profile_name.contains(BACKUP_REDACTION_TEST_SECRET));
        assert!(profile_name.contains("[REDACTED]#redacted-rowid-"));

        let event_label: String = backup_conn
            .query_row("SELECT label FROM event_labels", [], |row| row.get(0))
            .unwrap();
        assert!(!event_label.contains(BACKUP_REDACTION_TEST_SECRET));
        assert!(event_label.contains("[REDACTED]#redacted-rowid-"));

        let receipt_json: String = backup_conn
            .query_row(
                "SELECT receipt_json FROM fleet_mutation_receipts",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!receipt_json.contains(BACKUP_REDACTION_TEST_SECRET));
        assert!(receipt_json.contains("[REDACTED]"));

        let passport_payload: String = backup_conn
            .query_row("SELECT payload FROM passports", [], |row| row.get(0))
            .unwrap();
        assert!(!passport_payload.contains(BACKUP_REDACTION_TEST_SECRET));
        assert!(passport_payload.contains("[REDACTED]"));

        let recorder_payload: String = backup_conn
            .query_row("SELECT payload_json FROM recorder_events", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(!recorder_payload.contains(BACKUP_REDACTION_TEST_SECRET));
        assert!(recorder_payload.contains("[REDACTED]"));

        let checkpoint_metadata: String = backup_conn
            .query_row("SELECT metadata_json FROM session_checkpoints", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(!checkpoint_metadata.contains(BACKUP_REDACTION_TEST_SECRET));
        assert!(checkpoint_metadata.contains("[REDACTED]"));

        let target_db = tmp.path().join("restored.db");
        let import_opts = ImportOptions {
            dry_run: false,
            yes: true,
            no_safety_backup: true,
        };
        let import = import_backup(&output_dir, &target_db, tmp.path(), &import_opts).unwrap();
        assert!(!import.dry_run);

        let restored = Connection::open(target_db).unwrap();
        let restored_count: i64 = restored
            .query_row("SELECT COUNT(*) FROM output_segments", [], |row| row.get(0))
            .unwrap();
        assert_eq!(restored_count, 1);
        let restored_content: String = restored
            .query_row(
                "SELECT content FROM output_segments WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!restored_content.contains(BACKUP_REDACTION_TEST_SECRET));
        assert!(restored_content.contains("[REDACTED]"));
    }

    #[test]
    fn export_redacts_backup_fts_when_update_trigger_is_missing() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("secret-deferred-fts.db");
        let conn = create_test_db_with_backup_secret(&db_path);
        conn.execute_batch("DROP TRIGGER output_segments_au")
            .unwrap();
        drop(conn);

        let output_dir = tmp.path().join("backup");
        let opts = ExportOptions {
            output: Some(output_dir.clone()),
            include_sql_dump: true,
            verify: true,
        };

        export_backup(&db_path, tmp.path(), &opts).unwrap();

        let db_bytes = fs::read(output_dir.join("database.db")).unwrap();
        let db_text = String::from_utf8_lossy(&db_bytes);
        assert!(!db_text.contains(BACKUP_REDACTION_TEST_SECRET));
        assert!(db_text.contains("[REDACTED]"));

        let sql_dump = fs::read_to_string(output_dir.join("database.sql")).unwrap();
        assert!(!sql_dump.contains(BACKUP_REDACTION_TEST_SECRET));
        assert!(sql_dump.contains("[REDACTED]"));

        let backup_conn = Connection::open(output_dir.join("database.db")).unwrap();
        let redacted_fts_hits: i64 = backup_conn
            .query_row(
                "SELECT COUNT(*) FROM output_segments_fts WHERE output_segments_fts MATCH 'redacted'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(redacted_fts_hits > 0);
    }

    #[test]
    fn verify_detects_corruption() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("test.db");
        let _conn = create_test_db(&db_path);
        drop(_conn);

        let output_dir = tmp.path().join("backup");
        let opts = ExportOptions {
            output: Some(output_dir.clone()),
            verify: false, // skip initial verify
            ..Default::default()
        };

        let result = export_backup(&db_path, tmp.path(), &opts).unwrap();

        // Corrupt the backup
        fs::write(output_dir.join("database.db"), b"corrupted").unwrap();

        // Verify should fail
        let err = verify_backup(&output_dir, &result.manifest);
        assert!(err.is_err());
    }

    #[test]
    fn export_missing_db_returns_error() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("nonexistent.db");
        let opts = ExportOptions::default();

        let result = export_backup(&db_path, tmp.path(), &opts);
        assert!(result.is_err());
    }

    #[test]
    fn sha256_is_deterministic() {
        let hash1 = sha256_bytes(b"hello world");
        let hash2 = sha256_bytes(b"hello world");
        assert_eq!(hash1, hash2);
        assert_ne!(hash1, "");
    }

    #[test]
    fn days_to_ymd_epoch() {
        let (y, m, d) = days_to_ymd(0);
        assert_eq!((y, m, d), (1970, 1, 1));
    }

    #[test]
    fn days_to_ymd_known_date() {
        // 2026-01-29 is 20482 days since epoch
        let (y, m, d) = days_to_ymd(20482);
        assert_eq!(y, 2026);
        assert_eq!(m, 1);
        assert_eq!(d, 29);
    }

    #[test]
    fn format_iso8601_produces_valid_string() {
        let s = format_iso8601(0);
        assert_eq!(s, "1970-01-01T00:00:00Z");
    }

    #[test]
    fn gather_stats_counts_rows() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("test.db");
        let _conn = create_test_db(&db_path);
        drop(_conn);

        let (version, stats) = read_backup_metadata(&db_path).unwrap();
        assert_eq!(version, 7);
        assert_eq!(stats.panes, 2);
        assert_eq!(stats.segments, 3);
        assert_eq!(stats.events, 1);
    }

    #[test]
    fn default_backup_path_contains_timestamp() {
        let tmp = TempDir::new().unwrap();
        let path = default_backup_path(tmp.path());
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("ft_backup_"));
    }

    #[test]
    fn import_roundtrip_preserves_data() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("source.db");
        let _conn = create_test_db(&db_path);
        drop(_conn);

        // Export
        let backup_dir = tmp.path().join("backup");
        let export_opts = ExportOptions {
            output: Some(backup_dir.clone()),
            verify: true,
            ..Default::default()
        };
        let _export = export_backup(&db_path, tmp.path(), &export_opts).unwrap();

        // Import into a new location
        let target_db = tmp.path().join("restored.db");
        let import_opts = ImportOptions {
            dry_run: false,
            yes: true,
            no_safety_backup: true,
        };
        let result = import_backup(&backup_dir, &target_db, tmp.path(), &import_opts).unwrap();

        assert!(!result.dry_run);
        assert!(target_db.exists());

        // Verify imported data
        let conn = Connection::open(&target_db).unwrap();
        let pane_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM panes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(pane_count, 2);

        let seg_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM output_segments", [], |row| row.get(0))
            .unwrap();
        assert_eq!(seg_count, 3);
    }

    #[test]
    fn sql_dump_restores_views_triggers_and_fts_without_shadow_tables() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("virtual.db");
        let _conn = create_test_db_with_virtual_objects(&db_path);
        drop(_conn);

        let sql_path = tmp.path().join("database.sql");
        dump_database_sql(&db_path, &sql_path).unwrap();

        let sql_dump = fs::read_to_string(&sql_path).unwrap();
        assert!(sql_dump.contains("PRAGMA foreign_keys=OFF;"));
        assert!(sql_dump.contains("PRAGMA foreign_keys=ON;"));
        assert!(sql_dump.contains("CREATE VIRTUAL TABLE output_segments_fts USING fts5"));
        assert!(sql_dump.contains("CREATE VIEW action_history AS"));
        assert!(sql_dump.contains("CREATE TRIGGER output_segments_ai"));
        assert!(sql_dump.contains("VALUES('rebuild');"));
        assert!(!sql_dump.contains("output_segments_fts_data"));
        assert!(!sql_dump.contains("output_segments_fts_idx"));
        assert!(!sql_dump.contains("output_segments_fts_docsize"));
        assert!(!sql_dump.contains("output_segments_fts_config"));

        let restored_path = tmp.path().join("restored.db");
        let restored = Connection::open(&restored_path).unwrap();
        restored.execute_batch(&sql_dump).unwrap();

        let view_count: i64 = restored
            .query_row("SELECT COUNT(*) FROM action_history", [], |row| row.get(0))
            .unwrap();
        assert_eq!(view_count, 2);

        let initial_fts_hits: i64 = restored
            .query_row(
                "SELECT COUNT(*) FROM output_segments_fts WHERE output_segments_fts MATCH 'hello'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(initial_fts_hits, 1);

        restored
            .execute(
                "INSERT INTO output_segments (id, content) VALUES (?1, ?2)",
                rusqlite::params![3_i64, "later trigger"],
            )
            .unwrap();

        let trigger_fts_hits: i64 = restored
            .query_row(
                "SELECT COUNT(*) FROM output_segments_fts WHERE output_segments_fts MATCH 'later'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(trigger_fts_hits, 1);
    }

    #[test]
    fn sql_dump_restores_contentless_fts_via_shadow_tables() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("contentless.db");
        let _conn = create_test_db_with_contentless_fts(&db_path);
        drop(_conn);

        let sql_path = tmp.path().join("contentless.sql");
        dump_database_sql(&db_path, &sql_path).unwrap();

        let sql_dump = fs::read_to_string(&sql_path).unwrap();
        assert!(sql_dump.contains("CREATE VIRTUAL TABLE notes_fts USING fts5"));
        // Contentless FTS5 should NOT replay virtual table rows (they'd be empty strings).
        assert!(!sql_dump.contains("INSERT INTO \"notes_fts\" (\"rowid\""));
        // Instead, shadow tables are dumped directly.
        assert!(sql_dump.contains("PRAGMA writable_schema=ON;"));
        assert!(sql_dump.contains("DELETE FROM \"notes_fts_data\""));

        let restored_path = tmp.path().join("contentless-restored.db");
        let restored = Connection::open(&restored_path).unwrap();
        restored.execute_batch(&sql_dump).unwrap();

        let row_count: i64 = restored
            .query_row("SELECT COUNT(*) FROM notes_fts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(row_count, 2);

        let match_count: i64 = restored
            .query_row(
                "SELECT COUNT(*) FROM notes_fts WHERE notes_fts MATCH 'hello'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(match_count, 1);
    }

    #[test]
    fn sql_dump_restores_non_fts_virtual_tables_by_replaying_rows() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("rtree.db");
        let _conn = create_test_db_with_rtree(&db_path);
        drop(_conn);

        let sql_path = tmp.path().join("rtree.sql");
        dump_database_sql(&db_path, &sql_path).unwrap();

        let sql_dump = fs::read_to_string(&sql_path).unwrap();
        assert!(sql_dump.contains("CREATE VIRTUAL TABLE boxes USING rtree"));
        assert!(sql_dump.contains(
            "INSERT INTO \"boxes\" (\"rowid\", \"id\", \"min_x\", \"max_x\", \"min_y\", \"max_y\")"
        ));

        let restored_path = tmp.path().join("rtree-restored.db");
        let restored = Connection::open(&restored_path).unwrap();
        restored.execute_batch(&sql_dump).unwrap();

        let row_count: i64 = restored
            .query_row("SELECT COUNT(*) FROM boxes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(row_count, 2);
    }

    #[test]
    fn schedule_parses_keywords() {
        assert!(matches!(
            BackupSchedule::parse("hourly").unwrap(),
            BackupSchedule::Hourly { .. }
        ));
        assert!(matches!(
            BackupSchedule::parse("daily").unwrap(),
            BackupSchedule::Daily { .. }
        ));
        assert!(matches!(
            BackupSchedule::parse("weekly").unwrap(),
            BackupSchedule::Weekly { .. }
        ));
    }

    #[test]
    fn schedule_next_daily_advances() {
        let schedule = BackupSchedule::parse("daily").unwrap();
        let now = Local
            .with_ymd_and_hms(2026, 1, 18, 12, 0, 0)
            .single()
            .unwrap();
        let next = schedule.next_after(now).unwrap();
        assert!(next > now);
        assert_eq!(next.hour(), 3);
        assert_eq!(next.minute(), 0);
    }

    #[test]
    fn schedule_parses_cron() {
        let schedule = BackupSchedule::parse("15 3 * * *").unwrap();
        assert!(matches!(schedule, BackupSchedule::Cron(_)));
    }

    #[test]
    fn prune_backups_respects_max() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();

        let create_backup = |name: &str, created_at: &str| {
            let dir = root.join(name);
            fs::create_dir_all(&dir).unwrap();
            let manifest = BackupManifest {
                wa_version: "test".to_string(),
                schema_version: 1,
                created_at: created_at.to_string(),
                workspace: root.display().to_string(),
                db_size_bytes: 0,
                db_checksum: "deadbeef".to_string(),
                stats: BackupStats::default(),
                redaction_catalog_version: String::new(),
                redaction_patterns_checked: 0,
                redaction_applied: false,
                compressed: false,
            };
            let data = serde_json::to_string(&manifest).unwrap();
            fs::write(dir.join("manifest.json"), data).unwrap();
            fs::write(dir.join("database.db"), []).unwrap();
            fs::write(dir.join("checksums.sha256"), []).unwrap();
        };

        let unrelated = root.join("projects");
        fs::create_dir(&unrelated).unwrap();
        fs::write(unrelated.join("keep.txt"), "keep").unwrap();
        create_backup("incomplete", "2025-01-01T00:00:00Z");
        fs::remove_file(root.join("incomplete/checksums.sha256")).unwrap();
        create_backup("mixed", "2025-01-01T00:00:00Z");
        fs::write(root.join("mixed/keep.txt"), "keep").unwrap();
        create_backup("b1", "2026-01-01T00:00:00Z");
        create_backup("b2", "2026-01-10T00:00:00Z");
        create_backup("b3", "2026-01-20T00:00:00Z");

        let now = Local
            .with_ymd_and_hms(2026, 1, 25, 12, 0, 0)
            .single()
            .unwrap();
        let summary = prune_backups(root, 0, 2, now).unwrap();
        assert_eq!(summary.kept, 2);
        assert_eq!(summary.removed, 1);
        assert!(root.join("projects/keep.txt").is_file());
        assert!(root.join("incomplete/database.db").is_file());
        assert!(root.join("mixed/keep.txt").is_file());

        let entries = list_backup_entries(root).unwrap();
        let names: Vec<String> = entries
            .iter()
            .map(|e| e.path.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert!(names.contains(&"b2".to_string()));
        assert!(names.contains(&"b3".to_string()));
        let expired = prune_backups(root, 1, 0, now).unwrap();
        assert_eq!(expired.removed, 2);
        assert!(root.join("projects/keep.txt").is_file());
        assert!(root.join("incomplete/database.db").is_file());
        assert!(root.join("mixed/database.db").is_file());
    }

    #[test]
    fn import_dry_run_does_not_modify() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("source.db");
        let _conn = create_test_db(&db_path);
        drop(_conn);

        // Export
        let backup_dir = tmp.path().join("backup");
        let export_opts = ExportOptions {
            output: Some(backup_dir.clone()),
            verify: true,
            ..Default::default()
        };
        let _export = export_backup(&db_path, tmp.path(), &export_opts).unwrap();

        // Dry-run import
        let target_db = tmp.path().join("target.db");
        let import_opts = ImportOptions {
            dry_run: true,
            yes: true,
            no_safety_backup: true,
        };
        let result = import_backup(&backup_dir, &target_db, tmp.path(), &import_opts).unwrap();

        assert!(result.dry_run);
        assert!(
            !target_db.exists(),
            "Dry-run should not create target database"
        );
    }

    #[test]
    fn import_creates_safety_backup() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("existing.db");
        let _conn = create_test_db(&db_path);
        drop(_conn);

        // Export to create a backup archive
        let backup_dir = tmp.path().join("backup");
        let export_opts = ExportOptions {
            output: Some(backup_dir.clone()),
            verify: true,
            ..Default::default()
        };
        let _export = export_backup(&db_path, tmp.path(), &export_opts).unwrap();

        // Import over the existing database (with safety backup)
        let import_opts = ImportOptions {
            dry_run: false,
            yes: true,
            no_safety_backup: false,
        };
        let result = import_backup(&backup_dir, &db_path, tmp.path(), &import_opts).unwrap();

        assert!(result.safety_backup_path.is_some());
        let safety_path = PathBuf::from(result.safety_backup_path.unwrap());
        assert!(safety_path.join("database.db").exists());
        assert!(safety_path.join("manifest.json").exists());
    }

    #[test]
    fn import_checks_the_image_schema_even_for_legacy_exporter_manifests() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("target.db");
        drop(create_test_db(&target));
        let original = sha256_file(&target).unwrap();
        for (name, version) in [("newer", SCHEMA_VERSION + 1), ("older", 7)] {
            let source = tmp.path().join(format!("{name}.db"));
            let conn = create_test_db(&source);
            conn.pragma_update(None, "user_version", version).unwrap();
            drop(conn);
            let archive = tmp.path().join(name);
            let mut manifest = export_backup(
                &source,
                tmp.path(),
                &ExportOptions {
                    output: Some(archive.clone()),
                    ..Default::default()
                },
            )
            .unwrap()
            .manifest;
            assert_eq!(manifest.schema_version, version);
            // Previous exporters declared the build version on every archive.
            manifest.schema_version = SCHEMA_VERSION;
            fs::write(
                archive.join("manifest.json"),
                serde_json::to_vec_pretty(&manifest).unwrap(),
            )
            .unwrap();

            for dry_run in [true, false] {
                let opts = ImportOptions {
                    dry_run,
                    ..Default::default()
                };
                let result = import_backup(&archive, &target, tmp.path(), &opts);
                if version > SCHEMA_VERSION {
                    let error = result.unwrap_err().to_string();
                    assert!(error.contains(&format!("schema version {version} is newer")));
                    assert_eq!(sha256_file(&target).unwrap(), original);
                    assert!(!tmp.path().join(".ft/backups").exists());
                } else {
                    assert_eq!(result.unwrap().dry_run, dry_run);
                }
            }
        }
    }

    #[test]
    fn import_reads_only_the_manifest_image_when_archive_has_a_live_wal() {
        let tmp = TempDir::new().unwrap();
        let source = tmp.path().join("source.db");
        drop(create_test_db(&source));
        let archive = tmp.path().join("backup");
        let mut manifest = export_backup(
            &source,
            tmp.path(),
            &ExportOptions {
                output: Some(archive.clone()),
                ..Default::default()
            },
        )
        .unwrap()
        .manifest;

        let member = archive.join("database.db");
        let writer = Connection::open(&member).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        // Switching journal mode changes the main file's header. Seal that
        // version, then commit a row that lives exclusively in the sidecar.
        manifest.db_checksum = sha256_file(&member).unwrap();
        manifest.db_size_bytes = fs::metadata(&member).unwrap().len();
        fs::write(
            archive.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        writer
            .execute("INSERT INTO panes(name) VALUES ('later')", [])
            .unwrap();
        assert_eq!(sha256_file(&member).unwrap(), manifest.db_checksum);
        let count = |conn: &Connection| -> i64 {
            conn.query_row("SELECT COUNT(*) FROM panes", [], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(count(&writer), 3);

        let target = tmp.path().join("restored.db");
        import_backup(&archive, &target, tmp.path(), &ImportOptions::default()).unwrap();
        assert_eq!(count(&Connection::open(target).unwrap()), 2);
        assert_eq!(count(&writer), 3);

        manifest.db_size_bytes += 1;
        assert!(verify_backup(&archive, &manifest).is_err());
    }

    #[test]
    fn import_preserves_wal_transactions_and_requires_a_completed_copy() {
        let tmp = TempDir::new().unwrap();
        let source = tmp.path().join("source.db");
        drop(create_test_db(&source));
        let archive = tmp.path().join("backup");
        export_backup(
            &source,
            tmp.path(),
            &ExportOptions {
                output: Some(archive.clone()),
                ..Default::default()
            },
        )
        .unwrap();

        let target = tmp.path().join("existing.sqlite3");
        let writer = create_test_db(&target);
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 PRAGMA wal_autocheckpoint=0;
                 INSERT INTO panes(name) VALUES ('existing');
                 BEGIN IMMEDIATE;
                 INSERT INTO panes(name) VALUES ('pending');",
            )
            .unwrap();
        let opts = ImportOptions {
            no_safety_backup: true,
            ..Default::default()
        };
        let count = |conn: &Connection| -> i64 {
            conn.query_row("SELECT count(*) FROM panes", [], |row| row.get(0))
                .unwrap()
        };
        assert!(import_backup(&archive, &target, tmp.path(), &opts).is_err());
        writer.execute_batch("COMMIT").unwrap();

        let reader = Connection::open(&target).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        assert_eq!(count(&reader), 4);
        import_backup(&archive, &target, tmp.path(), &opts).unwrap();
        assert_eq!(count(&reader), 4, "existing WAL reader keeps its snapshot");
        reader.execute_batch("COMMIT").unwrap();
        assert_eq!(count(&reader), 2, "new snapshot sees the restored database");
        assert_eq!(count(&writer), 2);
    }

    #[test]
    fn import_rejects_nonexistent_backup() {
        let tmp = TempDir::new().unwrap();
        let fake_backup = tmp.path().join("nonexistent");
        let target = tmp.path().join("target.db");
        let opts = ImportOptions::default();

        let result = import_backup(&fake_backup, &target, tmp.path(), &opts);
        assert!(result.is_err());
    }

    #[test]
    fn load_manifest_parses_correctly() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("test.db");
        let _conn = create_test_db(&db_path);
        drop(_conn);

        let backup_dir = tmp.path().join("backup");
        let export_opts = ExportOptions {
            output: Some(backup_dir.clone()),
            verify: true,
            ..Default::default()
        };
        let _export = export_backup(&db_path, tmp.path(), &export_opts).unwrap();

        let manifest = load_backup_manifest(&backup_dir).unwrap();
        assert_eq!(manifest.schema_version, 7);
        assert_eq!(manifest.stats.panes, 2);
        assert_ne!(manifest.db_checksum, "");
    }

    // ========================================================================
    // Batch 12 — PearlSpring wa-1u90p.7.1 pure-function & edge-case tests
    // ========================================================================

    #[test]
    fn backup_stats_default_is_all_zeros() {
        let stats = BackupStats::default();
        assert_eq!(stats.panes, 0);
        assert_eq!(stats.segments, 0);
        assert_eq!(stats.events, 0);
        assert_eq!(stats.audit_actions, 0);
        assert_eq!(stats.workflow_executions, 0);
    }

    #[test]
    fn backup_stats_serde_roundtrip() {
        let stats = BackupStats {
            panes: 10,
            segments: 200,
            events: 30,
            audit_actions: 5,
            workflow_executions: 3,
        };
        let json = serde_json::to_string(&stats).unwrap();
        let back: BackupStats = serde_json::from_str(&json).unwrap();
        assert_eq!(back.panes, 10);
        assert_eq!(back.segments, 200);
        assert_eq!(back.events, 30);
        assert_eq!(back.audit_actions, 5);
        assert_eq!(back.workflow_executions, 3);
    }

    #[test]
    fn export_options_default_values() {
        let opts = ExportOptions::default();
        assert!(opts.output.is_none());
        assert!(!opts.include_sql_dump);
        assert!(opts.verify);
    }

    #[test]
    fn import_options_default_values() {
        let opts = ImportOptions::default();
        assert!(!opts.dry_run);
        assert!(!opts.yes);
        assert!(!opts.no_safety_backup);
    }

    #[test]
    fn sha256_bytes_known_value() {
        // SHA-256 of empty string
        let hash = sha256_bytes(b"");
        assert_eq!(
            hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn sha256_bytes_different_inputs_produce_different_hashes() {
        let h1 = sha256_bytes(b"abc");
        let h2 = sha256_bytes(b"abd");
        assert_ne!(h1, h2);
    }

    #[test]
    fn days_to_ymd_leap_year_feb29() {
        // 2024-02-29 is day 19782 (2024 is a leap year)
        let (y, m, d) = days_to_ymd(19_782);
        assert_eq!((y, m, d), (2024, 2, 29));
    }

    #[test]
    fn days_to_ymd_y2k_boundary() {
        // 2000-01-01 is day 10957
        let (y, m, d) = days_to_ymd(10_957);
        assert_eq!((y, m, d), (2000, 1, 1));
    }

    #[test]
    fn days_to_ymd_dec31() {
        // 2025-12-31 is day 20453
        let (y, m, d) = days_to_ymd(20_453);
        assert_eq!((y, m, d), (2025, 12, 31));
    }

    #[test]
    fn format_timestamp_compact_epoch() {
        let s = format_timestamp_compact(0);
        assert_eq!(s, "19700101_000000");
    }

    #[test]
    fn format_timestamp_compact_known() {
        // 2025-01-15 12:30:45 UTC = 1736944245
        let s = format_timestamp_compact(1_736_944_245);
        assert!(s.starts_with("2025"));
        assert!(s.contains('_'));
        assert_eq!(s.len(), 15); // YYYYMMDD_HHMMSS
    }

    #[test]
    fn format_iso8601_known_date() {
        // 2025-01-01T00:00:00Z = 1735689600
        let s = format_iso8601(1_735_689_600);
        assert_eq!(s, "2025-01-01T00:00:00Z");
    }

    #[test]
    fn parse_cron_field_wildcard() {
        assert_eq!(parse_cron_field("*", 0, 59).unwrap(), None);
    }

    #[test]
    fn parse_cron_field_valid_value() {
        assert_eq!(parse_cron_field("30", 0, 59).unwrap(), Some(30));
    }

    #[test]
    fn parse_cron_field_min_boundary() {
        assert_eq!(parse_cron_field("0", 0, 23).unwrap(), Some(0));
    }

    #[test]
    fn parse_cron_field_max_boundary() {
        assert_eq!(parse_cron_field("23", 0, 23).unwrap(), Some(23));
    }

    #[test]
    fn parse_cron_field_out_of_range() {
        assert!(parse_cron_field("60", 0, 59).is_err());
        assert!(parse_cron_field("24", 0, 23).is_err());
    }

    #[test]
    fn parse_cron_field_invalid_text() {
        assert!(parse_cron_field("abc", 0, 59).is_err());
    }

    #[test]
    fn schedule_display_label_hourly() {
        let sched = BackupSchedule::parse("hourly").unwrap();
        assert_eq!(sched.display_label(), "hourly");
    }

    #[test]
    fn virtual_table_restore_strategy_uses_rebuild_for_external_content_tables() {
        assert_eq!(
            virtual_table_restore_strategy(
                "CREATE VIRTUAL TABLE output_segments_fts USING fts5(content, content='output_segments', content_rowid='id')"
            ),
            VirtualTableRestoreStrategy::RebuildExternalContent
        );
    }

    #[test]
    fn virtual_table_restore_strategy_dumps_shadow_tables_for_contentless() {
        assert_eq!(
            virtual_table_restore_strategy(
                "CREATE VIRTUAL TABLE notes_fts USING fts5(title, body, content='')"
            ),
            VirtualTableRestoreStrategy::DumpShadowTables
        );
    }

    #[test]
    fn virtual_table_restore_strategy_replays_rows_for_internal_content_tables() {
        assert_eq!(
            virtual_table_restore_strategy("CREATE VIRTUAL TABLE docs_fts USING fts5(title, body)"),
            VirtualTableRestoreStrategy::DumpRows
        );
    }

    #[test]
    fn virtual_table_restore_strategy_replays_rows_for_non_fts_virtual_tables() {
        assert_eq!(
            virtual_table_restore_strategy(
                "CREATE VIRTUAL TABLE boxes USING rtree(id, min_x, max_x)"
            ),
            VirtualTableRestoreStrategy::DumpRows
        );
    }

    #[test]
    fn schedule_display_label_daily() {
        let sched = BackupSchedule::parse("daily").unwrap();
        assert_eq!(sched.display_label(), "daily");
    }

    #[test]
    fn schedule_display_label_weekly() {
        let sched = BackupSchedule::parse("weekly").unwrap();
        assert_eq!(sched.display_label(), "weekly");
    }

    #[test]
    fn schedule_display_label_cron() {
        let sched = BackupSchedule::parse("0 3 * * *").unwrap();
        assert!(sched.display_label().starts_with("cron:"));
        assert!(sched.display_label().contains("0 3 * * *"));
    }

    #[test]
    fn schedule_parse_case_insensitive() {
        assert!(BackupSchedule::parse("HOURLY").is_ok());
        assert!(BackupSchedule::parse("Daily").is_ok());
        assert!(BackupSchedule::parse("WEEKLY").is_ok());
    }

    #[test]
    fn schedule_parse_invalid() {
        assert!(BackupSchedule::parse("biweekly").is_err());
        assert!(BackupSchedule::parse("1 2 3").is_err()); // only 3 fields
    }

    #[test]
    fn schedule_cron_with_all_wildcards() {
        let sched = BackupSchedule::parse("* * * * *").unwrap();
        if let BackupSchedule::Cron(cron) = &sched {
            assert!(cron.minute.is_none());
            assert!(cron.hour.is_none());
            assert!(cron.day_of_month.is_none());
            assert!(cron.month.is_none());
            assert!(cron.day_of_week.is_none());
        } else {
            panic!("Expected Cron variant");
        }
    }

    #[test]
    fn schedule_cron_with_all_values() {
        let sched = BackupSchedule::parse("15 3 1 6 0").unwrap();
        if let BackupSchedule::Cron(cron) = &sched {
            assert_eq!(cron.minute, Some(15));
            assert_eq!(cron.hour, Some(3));
            assert_eq!(cron.day_of_month, Some(1));
            assert_eq!(cron.month, Some(6));
            assert_eq!(cron.day_of_week, Some(0));
        } else {
            panic!("Expected Cron variant");
        }
    }

    #[test]
    fn schedule_hourly_defaults() {
        let sched = BackupSchedule::parse("hourly").unwrap();
        assert_eq!(sched, BackupSchedule::Hourly { minute: 0 });
    }

    #[test]
    fn schedule_daily_defaults() {
        let sched = BackupSchedule::parse("daily").unwrap();
        assert_eq!(sched, BackupSchedule::Daily { hour: 3, minute: 0 });
    }

    #[test]
    fn schedule_weekly_defaults() {
        let sched = BackupSchedule::parse("weekly").unwrap();
        assert_eq!(
            sched,
            BackupSchedule::Weekly {
                weekday: Weekday::Sun,
                hour: 3,
                minute: 0,
            }
        );
    }

    #[test]
    fn schedule_next_hourly_in_future() {
        let sched = BackupSchedule::Hourly { minute: 30 };
        let now = Local
            .with_ymd_and_hms(2026, 2, 14, 10, 15, 0)
            .single()
            .unwrap();
        let next = sched.next_after(now).unwrap();
        assert!(next > now);
        assert_eq!(next.minute(), 30);
    }

    #[test]
    fn schedule_next_hourly_when_past_minute() {
        let sched = BackupSchedule::Hourly { minute: 10 };
        let now = Local
            .with_ymd_and_hms(2026, 2, 14, 10, 30, 0)
            .single()
            .unwrap();
        let next = sched.next_after(now).unwrap();
        assert!(next > now);
        assert_eq!(next.minute(), 10);
        assert_eq!(next.hour(), 11);
    }

    #[test]
    fn schedule_next_weekly_advance() {
        let sched = BackupSchedule::Weekly {
            weekday: Weekday::Mon,
            hour: 3,
            minute: 0,
        };
        let now = Local
            .with_ymd_and_hms(2026, 2, 14, 12, 0, 0)
            .single()
            .unwrap(); // Saturday
        let next = sched.next_after(now).unwrap();
        assert!(next > now);
        assert_eq!(next.weekday(), Weekday::Mon);
    }

    #[test]
    fn expand_tilde_bare() {
        let path = expand_tilde("~");
        // Should expand to home directory (not literal ~)
        assert_ne!(path, PathBuf::from("~"));
    }

    #[test]
    fn expand_tilde_with_suffix() {
        let path = expand_tilde("~/backups");
        assert!(path.to_string_lossy().contains("backups"));
        assert!(!path.to_string_lossy().starts_with('~'));
    }

    #[test]
    fn expand_tilde_absolute_unchanged() {
        let path = expand_tilde("/tmp/backups");
        assert_eq!(path, PathBuf::from("/tmp/backups"));
    }

    #[test]
    fn expand_tilde_relative_unchanged() {
        let path = expand_tilde("relative/path");
        assert_eq!(path, PathBuf::from("relative/path"));
    }

    #[test]
    fn resolve_destination_root_default() {
        let root = PathBuf::from("/workspace");
        let result = resolve_destination_root(&root, None);
        assert_eq!(result, PathBuf::from("/workspace/.ft/backups"));
    }

    #[test]
    fn resolve_destination_root_absolute() {
        let root = PathBuf::from("/workspace");
        let result = resolve_destination_root(&root, Some("/custom/backups"));
        assert_eq!(result, PathBuf::from("/custom/backups"));
    }

    #[test]
    fn resolve_destination_root_relative() {
        let root = PathBuf::from("/workspace");
        let result = resolve_destination_root(&root, Some("my_backups"));
        assert_eq!(result, PathBuf::from("/workspace/my_backups"));
    }

    #[test]
    fn unique_backup_path_first_try() {
        let tmp = TempDir::new().unwrap();
        let result = unique_backup_path(tmp.path(), "test_backup");
        assert_eq!(result, tmp.path().join("test_backup"));
    }

    #[test]
    fn unique_backup_path_increments_on_collision() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("test_backup")).unwrap();
        let result = unique_backup_path(tmp.path(), "test_backup");
        assert_eq!(result, tmp.path().join("test_backup_01"));
    }

    #[test]
    fn compare_backup_entries_both_timestamps() {
        let a = BackupEntry {
            path: PathBuf::from("/a"),
            created_at: None,
            created_ts: Some(100),
            total_size_bytes: 0,
        };
        let b = BackupEntry {
            path: PathBuf::from("/b"),
            created_at: None,
            created_ts: Some(200),
            total_size_bytes: 0,
        };
        assert_eq!(compare_backup_entries(&a, &b), Ordering::Less);
        assert_eq!(compare_backup_entries(&b, &a), Ordering::Greater);
        assert_eq!(compare_backup_entries(&a, &a), Ordering::Equal);
    }

    #[test]
    fn compare_backup_entries_one_missing_ts() {
        let with_ts = BackupEntry {
            path: PathBuf::from("/a"),
            created_at: None,
            created_ts: Some(100),
            total_size_bytes: 0,
        };
        let without_ts = BackupEntry {
            path: PathBuf::from("/b"),
            created_at: None,
            created_ts: None,
            total_size_bytes: 0,
        };
        assert_eq!(
            compare_backup_entries(&with_ts, &without_ts),
            Ordering::Greater
        );
        assert_eq!(
            compare_backup_entries(&without_ts, &with_ts),
            Ordering::Less
        );
    }

    #[test]
    fn compare_backup_entries_both_missing_ts_uses_path() {
        let a = BackupEntry {
            path: PathBuf::from("/aaa"),
            created_at: None,
            created_ts: None,
            total_size_bytes: 0,
        };
        let b = BackupEntry {
            path: PathBuf::from("/bbb"),
            created_at: None,
            created_ts: None,
            total_size_bytes: 0,
        };
        assert_eq!(compare_backup_entries(&a, &b), Ordering::Less);
    }

    #[test]
    fn dir_size_empty_dir() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(dir_size(tmp.path()), 0);
    }

    #[test]
    fn dir_size_nonexistent() {
        assert_eq!(dir_size(Path::new("/nonexistent/dir/xyz")), 0);
    }

    #[test]
    fn dir_size_with_files() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("a.txt"), "hello").unwrap();
        fs::write(tmp.path().join("b.txt"), "world!").unwrap();
        let size = dir_size(tmp.path());
        assert!(size > 0);
    }

    #[test]
    fn parse_manifest_timestamp_valid_rfc3339() {
        let ts = parse_manifest_timestamp("2026-01-15T12:30:45Z");
        assert!(ts.is_some());
        assert!(ts.unwrap() > 0);
    }

    #[test]
    fn parse_manifest_timestamp_invalid() {
        assert!(parse_manifest_timestamp("not-a-date").is_none());
        assert!(parse_manifest_timestamp("").is_none());
    }

    #[test]
    fn format_local_datetime_format() {
        let dt = Local
            .with_ymd_and_hms(2026, 2, 14, 9, 5, 30)
            .single()
            .unwrap();
        let s = format_local_datetime(dt);
        assert_eq!(s, "2026-02-14T09:05:30");
    }

    #[test]
    fn backup_manifest_serde_roundtrip() {
        let manifest = BackupManifest {
            wa_version: "0.1.0".to_string(),
            schema_version: 7,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            workspace: "/tmp/ws".to_string(),
            db_size_bytes: 4096,
            db_checksum: "abcdef1234567890".to_string(),
            stats: BackupStats {
                panes: 2,
                segments: 10,
                events: 5,
                audit_actions: 1,
                workflow_executions: 0,
            },
            redaction_catalog_version: "live-secret-patterns-sha256:test".to_string(),
            redaction_patterns_checked: 12,
            redaction_applied: true,
            compressed: false,
        };
        let json = serde_json::to_string(&manifest).unwrap();
        let back: BackupManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.wa_version, "0.1.0");
        assert_eq!(back.schema_version, 7);
        assert_eq!(back.db_size_bytes, 4096);
        assert_eq!(back.stats.panes, 2);
        assert_eq!(
            back.redaction_catalog_version,
            "live-secret-patterns-sha256:test"
        );
        assert_eq!(back.redaction_patterns_checked, 12);
        assert!(back.redaction_applied);
    }

    #[test]
    fn list_backup_entries_empty_dir() {
        let tmp = TempDir::new().unwrap();
        let entries = list_backup_entries(tmp.path()).unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn list_backup_entries_nonexistent_dir() {
        let entries = list_backup_entries(Path::new("/nonexistent/backup/dir")).unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn list_backup_entries_skips_files() {
        let tmp = TempDir::new().unwrap();
        // Create a regular file (not a directory) — should be skipped
        fs::write(tmp.path().join("not_a_backup"), "data").unwrap();
        let entries = list_backup_entries(tmp.path()).unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn prune_backups_empty_dir() {
        let tmp = TempDir::new().unwrap();
        let now = Local
            .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .single()
            .unwrap();
        let summary = prune_backups(tmp.path(), 30, 10, now).unwrap();
        assert_eq!(summary.removed, 0);
        assert_eq!(summary.kept, 0);
    }

    #[test]
    fn scheduled_backup_status_serde() {
        let status = ScheduledBackupStatus {
            enabled: true,
            schedule: "daily".to_string(),
            next_backup_at: Some("2026-02-15T03:00:00".to_string()),
            last_backup_at: Some("2026-02-14T03:00:00".to_string()),
            last_backup_size_bytes: Some(8192),
            backups_kept: 5,
            max_backups: Some(10),
            destination: "/tmp/backups".to_string(),
        };
        let json = serde_json::to_string(&status).unwrap();
        assert!(json.contains("\"enabled\":true"));
        assert!(json.contains("\"daily\""));
    }

    #[test]
    fn export_result_serde_roundtrip() {
        let manifest = BackupManifest {
            wa_version: "0.1.0".to_string(),
            schema_version: 7,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            workspace: "/ws".to_string(),
            db_size_bytes: 1024,
            db_checksum: "abc".to_string(),
            stats: BackupStats::default(),
            redaction_catalog_version: String::new(),
            redaction_patterns_checked: 0,
            redaction_applied: false,
            compressed: false,
        };
        let result = ExportResult {
            output_path: "/backup/dir".to_string(),
            manifest,
            total_size_bytes: 2048,
        };
        let json = serde_json::to_string(&result).unwrap();
        let back: ExportResult = serde_json::from_str(&json).unwrap();
        assert_eq!(back.total_size_bytes, 2048);
        assert_eq!(back.output_path, "/backup/dir");
    }

    #[test]
    fn import_result_serde_roundtrip() {
        let manifest = BackupManifest {
            wa_version: "0.1.0".to_string(),
            schema_version: 7,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            workspace: "/ws".to_string(),
            db_size_bytes: 1024,
            db_checksum: "abc".to_string(),
            stats: BackupStats::default(),
            redaction_catalog_version: String::new(),
            redaction_patterns_checked: 0,
            redaction_applied: false,
            compressed: false,
        };
        let result = ImportResult {
            source_path: "/backup".to_string(),
            manifest,
            safety_backup_path: Some("/safety".to_string()),
            dry_run: false,
        };
        let json = serde_json::to_string(&result).unwrap();
        let back: ImportResult = serde_json::from_str(&json).unwrap();
        assert_eq!(back.source_path, "/backup");
        assert!(!back.dry_run);
        assert_eq!(back.safety_backup_path.unwrap(), "/safety");
    }

    #[test]
    fn load_manifest_missing_dir_returns_error() {
        let result = load_backup_manifest(Path::new("/nonexistent/backup"));
        assert!(result.is_err());
    }

    #[test]
    fn compress_backup_dir_creates_zst_and_removes_original() {
        let tmp = TempDir::new().unwrap();
        let backup_dir = tmp.path().join("backup");
        fs::create_dir_all(&backup_dir).unwrap();

        // Write a fake database file
        let db_content = b"CREATE TABLE test; INSERT INTO test VALUES (1);";
        fs::write(backup_dir.join("database.db"), db_content).unwrap();

        // Write a manifest
        let manifest = BackupManifest {
            wa_version: "test".to_string(),
            schema_version: 1,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            workspace: "/tmp".to_string(),
            db_size_bytes: db_content.len() as u64,
            db_checksum: "fakechecksum".to_string(),
            stats: BackupStats::default(),
            redaction_catalog_version: String::new(),
            redaction_patterns_checked: 0,
            redaction_applied: false,
            compressed: false,
        };
        let manifest_json = serde_json::to_string_pretty(&manifest).unwrap();
        fs::write(backup_dir.join("manifest.json"), &manifest_json).unwrap();
        fs::write(backup_dir.join("checksums.sha256"), "fake  database.db\n").unwrap();

        let export_result = ExportResult {
            output_path: backup_dir.display().to_string(),
            manifest,
            total_size_bytes: db_content.len() as u64,
        };

        let compressed = compress_backup_dir(&export_result).unwrap();

        // Original should be gone
        assert!(!backup_dir.join("database.db").exists());
        // Compressed should exist
        assert!(backup_dir.join("database.db.zst").exists());
        // Manifest should be updated
        assert!(compressed.manifest.compressed);
        // Compressed file should be smaller or equal (zstd overhead for tiny files)
        let zst_content = fs::read(backup_dir.join("database.db.zst")).unwrap();
        assert_ne!(zst_content, [] as [u8; 0]);
        // Verify the compressed content can be decompressed back
        let decompressed = zstd::decode_all(zst_content.as_slice()).unwrap();
        assert_eq!(decompressed, db_content);
    }

    #[test]
    fn compressed_backup_verifies_and_imports_round_trip() {
        // Regression: a compressed backup (database.db.zst, no database.db) must
        // still verify and restore. Previously verify_backup/import_backup only
        // looked for `database.db`, so compressed backups — produced by
        // `compress_backup_dir` (e.g. scheduled backups with compress=true) —
        // could be created but never restored.
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("source.db");
        let conn = create_test_db(&db_path);
        drop(conn);

        let output_dir = tmp.path().join("backup");
        let opts = ExportOptions {
            output: Some(output_dir.clone()),
            verify: false,
            ..Default::default()
        };
        let result = export_backup(&db_path, tmp.path(), &opts).unwrap();
        assert!(!result.manifest.compressed);

        let compressed = compress_backup_dir(&result).unwrap();
        assert!(compressed.manifest.compressed);
        let checksums = fs::read_to_string(output_dir.join("checksums.sha256")).unwrap();
        for name in ["database.db.zst", "manifest.json"] {
            let digest = sha256_file(&output_dir.join(name)).unwrap();
            assert!(
                checksums
                    .lines()
                    .any(|line| line == format!("{digest}  {name}"))
            );
        }
        for delta in [-1_i64, 1] {
            let mut wrong_size = compressed.manifest.clone();
            wrong_size.db_size_bytes = wrong_size.db_size_bytes.checked_add_signed(delta).unwrap();
            assert!(verify_backup(&output_dir, &wrong_size).is_err());
        }
        assert!(output_dir.join("database.db.zst").exists());
        assert!(!output_dir.join("database.db").exists());

        // verify_backup must transparently handle the compressed artifact.
        verify_backup(&output_dir, &compressed.manifest).unwrap();

        // import_backup must restore from the compressed artifact.
        let target_db = tmp.path().join("restored.db");
        let import_opts = ImportOptions {
            dry_run: false,
            yes: true,
            no_safety_backup: true,
        };
        let import = import_backup(&output_dir, &target_db, tmp.path(), &import_opts).unwrap();
        assert!(!import.dry_run);

        let restored = Connection::open(&target_db).unwrap();
        let pane_count: i64 = restored
            .query_row("SELECT COUNT(*) FROM panes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(pane_count, 2);
        let segment_count: i64 = restored
            .query_row("SELECT COUNT(*) FROM output_segments", [], |row| row.get(0))
            .unwrap();
        assert_eq!(segment_count, 3);
    }

    #[test]
    fn compress_backup_dir_missing_db_returns_error() {
        let tmp = TempDir::new().unwrap();
        let backup_dir = tmp.path().join("backup");
        fs::create_dir_all(&backup_dir).unwrap();

        let manifest = BackupManifest {
            wa_version: "test".to_string(),
            schema_version: 1,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            workspace: "/tmp".to_string(),
            db_size_bytes: 0,
            db_checksum: String::new(),
            stats: BackupStats::default(),
            redaction_catalog_version: String::new(),
            redaction_patterns_checked: 0,
            redaction_applied: false,
            compressed: false,
        };

        let export_result = ExportResult {
            output_path: backup_dir.display().to_string(),
            manifest,
            total_size_bytes: 0,
        };

        let result = compress_backup_dir(&export_result);
        assert!(result.is_err());
    }

    #[test]
    fn manifest_compressed_field_defaults_to_false() {
        // Verify backwards compatibility: old manifests without "compressed" field
        let json = r#"{
            "wa_version": "0.1.0",
            "schema_version": 7,
            "created_at": "2026-01-01T00:00:00Z",
            "workspace": "/tmp",
            "db_size_bytes": 1024,
            "db_checksum": "abc",
            "stats": {"panes": 0, "segments": 0, "events": 0, "audit_actions": 0, "workflow_executions": 0}
        }"#;
        let manifest: BackupManifest = serde_json::from_str(json).unwrap();
        assert!(
            !manifest.compressed,
            "compressed should default to false for old manifests"
        );
    }
}

// br-ft-r3d4e: serialize tests that touch the process-global
// BACKUP_MANIFEST_PARSE_DROP_COUNT counter so concurrent test
// threads don't race on reset/observe pairs.
#[cfg(test)]
mod manifest_parse_drop_tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};
    use tempfile::TempDir;

    static MANIFEST_DROP_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock() -> MutexGuard<'static, ()> {
        MANIFEST_DROP_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    fn well_formed_manifest_json() -> String {
        r#"{
            "wa_version": "0.0.0-test",
            "schema_version": 1,
            "created_at": "2026-01-01T00:00:00Z",
            "workspace": "/tmp",
            "db_size_bytes": 1,
            "db_checksum": "0",
            "stats": {"panes": 0, "segments": 0, "events": 0, "audit_actions": 0, "workflow_executions": 0}
        }"#
        .to_string()
    }

    #[test]
    fn well_formed_manifest_does_not_bump() {
        let _g = lock();
        reset_backup_manifest_parse_drop_count_for_test();
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("manifest.json");
        fs::write(&path, well_formed_manifest_json()).unwrap();
        let manifest = read_backup_manifest(&path);
        assert!(manifest.is_some());
        assert_eq!(backup_manifest_parse_drop_count(), 0);
    }

    #[test]
    fn missing_file_bumps_counter_via_read_fail() {
        let _g = lock();
        reset_backup_manifest_parse_drop_count_for_test();
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("does_not_exist.json");
        let manifest = read_backup_manifest(&path);
        assert!(manifest.is_none());
        assert_eq!(backup_manifest_parse_drop_count(), 1);
    }

    #[test]
    fn malformed_json_bumps_counter_via_parse_fail() {
        let _g = lock();
        reset_backup_manifest_parse_drop_count_for_test();
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("manifest.json");
        fs::write(&path, "{ not valid json").unwrap();
        let manifest = read_backup_manifest(&path);
        assert!(manifest.is_none());
        assert_eq!(backup_manifest_parse_drop_count(), 1);
    }

    #[test]
    fn wrong_shape_bumps_counter_via_parse_fail() {
        let _g = lock();
        reset_backup_manifest_parse_drop_count_for_test();
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("manifest.json");
        // valid JSON but missing every required BackupManifest field
        fs::write(&path, r#"{"unrelated": true}"#).unwrap();
        let manifest = read_backup_manifest(&path);
        assert!(manifest.is_none());
        assert_eq!(backup_manifest_parse_drop_count(), 1);
    }

    #[test]
    fn repeated_parse_failures_bump_monotonically() {
        let _g = lock();
        reset_backup_manifest_parse_drop_count_for_test();
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("manifest.json");
        fs::write(&path, "garbage").unwrap();
        for _ in 0..6 {
            let _ = read_backup_manifest(&path);
        }
        assert_eq!(backup_manifest_parse_drop_count(), 6);
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(48))]

        // br-ft-r3d4e: any non-BackupManifest JSON or non-JSON content
        // must bump the counter exactly once and yield None.
        #[test]
        fn arbitrary_malformed_content_always_bumps(
            shape in proptest::sample::select(vec![
                "null".to_string(),
                "true".to_string(),
                "false".to_string(),
                "42".to_string(),
                "\"a string\"".to_string(),
                "[]".to_string(),
                "[1,2,3]".to_string(),
                "{}".to_string(),
                "{\"unknown\":42}".to_string(),
                "{\"wa_version\":\"x\"}".to_string(),
                "not json at all".to_string(),
                String::new(),
                "{".to_string(),
            ]),
        ) {
            let _g = lock();
            reset_backup_manifest_parse_drop_count_for_test();
            let tmp = TempDir::new().unwrap();
            let path = tmp.path().join("manifest.json");
            fs::write(&path, &shape).unwrap();
            let manifest = read_backup_manifest(&path);
            proptest::prop_assert!(manifest.is_none());
            proptest::prop_assert_eq!(backup_manifest_parse_drop_count(), 1);
        }
    }
}
