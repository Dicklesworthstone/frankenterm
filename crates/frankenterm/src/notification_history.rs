//! Bounded operator inspection of persisted notification delivery outcomes.

use std::path::Path;

use anyhow::Context;
use clap::Args;
use frankenterm_core::config::Config;
use frankenterm_core::policy::Redactor;
use frankenterm_core::storage::{
    NotificationHistoryQuery, NotificationHistoryRecord, NotificationStatus, StorageConfig,
    StorageHandle,
};
use serde::Serialize;

#[derive(Debug, Args)]
pub struct NotificationHistoryArgs {
    /// Delivery channel, such as desktop, email, or webhook.
    #[arg(long, value_parser = parse_channel)]
    pub channel: Option<String>,
    /// Delivery outcome. Indeterminate attempts are never automatically retried.
    #[arg(long, value_parser = ["pending", "sent", "failed", "throttled", "indeterminate"])]
    pub status: Option<String>,
    /// Show deliveries associated with one stored event.
    #[arg(long, value_parser = clap::value_parser!(i64).range(1..))]
    pub event_id: Option<i64>,
    /// Maximum records to return, from 1 to 200.
    #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u16).range(1..=200))]
    pub limit: u16,
    /// Output format: auto, plain, or json.
    #[arg(long, short = 'f', default_value = "auto", value_parser = ["auto", "plain", "json"])]
    pub format: String,
}

fn parse_channel(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() || value.len() > 64 || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err("channel must contain 1 to 64 printable ASCII bytes without spaces".to_string());
    }
    Ok(value.to_string())
}

#[derive(Debug, Serialize)]
struct HistoryEntry {
    id: i64,
    event_id: Option<i64>,
    timestamp_ms: i64,
    channel: String,
    severity: String,
    status: String,
    title: String,
    body: String,
    error: Option<String>,
}

fn present_text(redactor: &Redactor, value: &str, max_bytes: usize) -> String {
    let normalized = frankenterm_core::output::normalize_terminal_text_for_redaction(value);
    let mut text = redactor.redact(&normalized);
    if text.len() > max_bytes {
        let mut end = max_bytes.saturating_sub('…'.len_utf8());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push('…');
    }
    text
}

impl HistoryEntry {
    fn from_record(record: NotificationHistoryRecord, redactor: &Redactor) -> Self {
        Self {
            id: record.id,
            event_id: record.event_id,
            timestamp_ms: record.timestamp,
            channel: present_text(redactor, &record.channel, 64),
            severity: present_text(redactor, &record.severity, 32),
            status: record.status.as_str().to_string(),
            title: present_text(redactor, &record.title, 512),
            body: present_text(redactor, &record.body, 4096),
            error: record
                .error_message
                .as_deref()
                .map(|error| present_text(redactor, error, 512)),
        }
    }
}

pub async fn run(
    args: NotificationHistoryArgs,
    config: &Config,
    workspace_root: &Path,
) -> anyhow::Result<()> {
    let layout = config.workspace_layout(Some(workspace_root))?;
    anyhow::ensure!(
        layout.db_path.is_file(),
        "Notification history is unavailable; initialize this workspace with `ft watch` first"
    );
    let status = args
        .status
        .as_deref()
        .map(str::parse::<NotificationStatus>)
        .transpose()
        .map_err(anyhow::Error::msg)?;
    let query = NotificationHistoryQuery {
        channel: args.channel,
        status,
        event_id: args.event_id,
        limit: Some(usize::from(args.limit)),
        ..Default::default()
    };
    let cx =
        frankenterm_core::cx::Cx::current().unwrap_or_else(frankenterm_core::cx::for_request);
    let db_path = layout.db_path.to_string_lossy();
    let storage =
        StorageHandle::with_config_with_cx(&cx, &db_path, StorageConfig::from(config))
            .await
            .context("Failed to open notification history")?;
    let records = storage.query_notification_history_with_cx(&cx, query).await;
    // Settle the storage owner even when the query was cancelled or failed.
    let cleanup = storage.shutdown().await;
    let records = records.context("Failed to read notification history")?;
    cleanup.context("Notification history storage did not settle cleanly")?;
    let redactor = config.safety.redaction.build_redactor()?;
    let entries: Vec<_> = records
        .into_iter()
        .map(|record| HistoryEntry::from_record(record, &redactor))
        .collect();
    let format = super::resolve_notify_output_format(&args.format);
    if format.is_json() {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": true,
                "schema_version": 1,
                "limit": args.limit,
                "notifications": entries,
            }))?
        );
    } else if entries.is_empty() {
        println!("No matching notification deliveries.");
    } else {
        for entry in &entries {
            let event = entry
                .event_id
                .map_or_else(|| "none".to_string(), |id| id.to_string());
            println!(
                "#{} [{}] {} / {} / event {} / {} ms",
                entry.id, entry.status, entry.channel, entry.severity, event, entry.timestamp_ms
            );
            println!("  {}", entry.title);
            if !entry.body.is_empty() {
                println!("  {}", entry.body);
            }
            if let Some(error) = &entry.error {
                println!("  Detail: {error}");
            }
        }
        if entries.iter().any(|entry| entry.status == "indeterminate") {
            println!("Indeterminate delivery may have succeeded; it is not automatically retried.");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct HistoryCli {
        #[command(flatten)]
        args: NotificationHistoryArgs,
    }

    #[test]
    fn history_query_rejects_unbounded_or_invalid_filters() {
        for args in [
            ["history", "--limit", "0"],
            ["history", "--limit", "201"],
            ["history", "--event-id", "0"],
            ["history", "--status", "retry"],
            ["history", "--channel", "email\nwebhook"],
        ] {
            assert!(HistoryCli::try_parse_from(args).is_err(), "{args:?}");
        }
        let defaults = HistoryCli::try_parse_from(["history"]).unwrap();
        assert_eq!(defaults.args.limit, 50);
    }

    #[test]
    fn history_projection_redacts_legacy_rows_and_bounds_unicode() {
        let token = "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        let record = NotificationHistoryRecord {
            id: 17,
            timestamp: 1000,
            event_id: Some(42),
            channel: "email".to_string(),
            title: format!("\u{1b}[31m{token}\u{1b}[0m"),
            body: format!("{token} {}", "界".repeat(3000)),
            severity: "warning".to_string(),
            status: NotificationStatus::Indeterminate,
            error_message: Some(format!("delivery failed: {token}")),
            acknowledged_at: None,
            acknowledged_by: Some("private-operator".to_string()),
            action_taken: Some("private-action".to_string()),
            retry_count: 0,
            metadata: Some("private-route-config".to_string()),
            created_at: 1001,
        };
        let entry = HistoryEntry::from_record(record, &Redactor::new());
        assert_eq!(entry.status, "indeterminate");
        assert!(entry.body.len() <= 4096);
        assert!(entry.body.ends_with('…'));
        assert!(!entry.title.contains('\u{1b}'));
        let json = serde_json::to_string(&entry).unwrap();
        for private in [
            token,
            "private-operator",
            "private-action",
            "private-route-config",
        ] {
            assert!(!json.contains(private));
        }
    }
}
