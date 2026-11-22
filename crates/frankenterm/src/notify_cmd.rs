//! `ft notify` CLI subcommand family (notification test harness).

use std::collections::HashSet;

use clap::Subcommand;

use crate::AsupersyncWebhookTransport;

#[derive(Subcommand)]
pub(crate) enum NotifyCommands {
    /// Send a test notification to a configured channel
    #[command(after_help = r#"EXAMPLES:
    ft notify test --channel desktop
    ft notify test --channel ops --format json

NOTES:
    Channel names match [notifications.webhooks].name or "desktop"."#)]
    Test {
        /// Channel name (webhook name or "desktop")
        #[arg(long)]
        channel: String,

        /// Output format: auto, plain, or json
        #[arg(long, short = 'f', default_value = "auto")]
        format: String,
    },
}

#[derive(serde::Serialize)]
struct NotifyTestOutput {
    channel: String,
    channel_type: String,
    event_type: String,
    severity: String,
    agent_type: String,
    decision: String,
    redaction_ok: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    redaction_issues: Vec<String>,
    payload: frankenterm_core::notifications::NotificationPayload,
    #[serde(skip_serializing_if = "Option::is_none")]
    delivery: Option<frankenterm_core::notifications::NotificationDelivery>,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
}

#[derive(serde::Serialize)]
struct NotifyTestResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<NotifyTestOutput>,
}

fn resolve_notify_output_format(format: &str) -> frankenterm_core::output::OutputFormat {
    use frankenterm_core::output::{OutputFormat, detect_format};

    match format.to_lowercase().as_str() {
        "json" => OutputFormat::Json,
        "plain" => OutputFormat::Plain,
        "auto" => detect_format(),
        _ => {
            eprintln!("Error: Unknown output format '{format}'. Use auto, plain, or json.");
            std::process::exit(1);
        }
    }
}

fn parse_notify_severity(value: &str) -> Option<frankenterm_core::patterns::Severity> {
    match value.to_lowercase().as_str() {
        "info" => Some(frankenterm_core::patterns::Severity::Info),
        "warning" => Some(frankenterm_core::patterns::Severity::Warning),
        "critical" => Some(frankenterm_core::patterns::Severity::Critical),
        _ => None,
    }
}

fn parse_notify_agent_type(value: &str) -> Option<frankenterm_core::patterns::AgentType> {
    match value.to_lowercase().as_str() {
        "codex" => Some(frankenterm_core::patterns::AgentType::Codex),
        "claude_code" => Some(frankenterm_core::patterns::AgentType::ClaudeCode),
        "gemini" => Some(frankenterm_core::patterns::AgentType::Gemini),
        "wezterm" => Some(frankenterm_core::patterns::AgentType::Wezterm),
        "unknown" => Some(frankenterm_core::patterns::AgentType::Unknown),
        _ => None,
    }
}

fn notify_decision_label(decision: &frankenterm_core::events::NotifyDecision) -> &'static str {
    use frankenterm_core::events::NotifyDecision;

    match decision {
        NotifyDecision::Send { .. } => "send",
        NotifyDecision::Filtered => "filtered",
        NotifyDecision::Deduplicated { .. } => "deduplicated",
        NotifyDecision::Throttled { .. } => "throttled",
    }
}

fn glob_example(pattern: &str) -> String {
    let mut out = String::new();
    for ch in pattern.chars() {
        match ch {
            '*' => out.push_str("test"),
            '?' => out.push('x'),
            other => out.push(other),
        }
    }

    if out.trim().is_empty() {
        "wa.notify_test".to_string()
    } else {
        out
    }
}

fn notify_test_candidates(
    config: &frankenterm_core::config::NotificationConfig,
    endpoint: Option<&frankenterm_core::webhook::WebhookEndpointConfig>,
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    let mut push_candidate = |value: String| {
        if seen.insert(value.clone()) {
            candidates.push(value);
        }
    };

    if let Some(endpoint) = endpoint {
        for pattern in &endpoint.events {
            push_candidate(glob_example(pattern));
        }
    }

    for pattern in &config.include {
        push_candidate(glob_example(pattern));
    }

    push_candidate("wa.notify_test".to_string());
    candidates
}

fn build_notify_test_detection(
    rule_id: &str,
    agent_type: frankenterm_core::patterns::AgentType,
    severity: frankenterm_core::patterns::Severity,
) -> frankenterm_core::patterns::Detection {
    frankenterm_core::patterns::Detection {
        rule_id: rule_id.to_string(),
        agent_type,
        event_type: rule_id.to_string(),
        severity,
        confidence: 0.95,
        extracted: serde_json::json!({ "test": true }),
        matched_text: "ft notify test".to_string(),
        span: (0, 0),
    }
}

fn build_notify_test_rendered(
    secret: &str,
    severity: frankenterm_core::patterns::Severity,
) -> frankenterm_core::event_templates::RenderedEvent {
    frankenterm_core::event_templates::RenderedEvent {
        summary: format!("ft notify test: secret {secret}"),
        description: format!("Testing redaction for {secret}"),
        suggestions: vec![frankenterm_core::event_templates::Suggestion::with_command(
            "Rotate credentials",
            format!("export FT_NOTIFY_TOKEN={secret}"),
        )],
        severity,
    }
}

fn build_notify_test_redactor(
    redaction: &frankenterm_core::config::RedactionConfig,
) -> (frankenterm_core::policy::Redactor, String) {
    let redactor = redaction.build_redactor();
    let expected_placeholder = redactor.marker().to_string();
    (redactor, expected_placeholder)
}

pub(crate) async fn handle_notify_command(
    command: NotifyCommands,
    config: &frankenterm_core::config::Config,
) -> anyhow::Result<()> {
    match command {
        NotifyCommands::Test { channel, format } => {
            use frankenterm_core::events::NotifyDecision;
            use frankenterm_core::notifications::{NotificationPayload, NotificationSender};

            let output_format = resolve_notify_output_format(&format);
            let channel = channel.trim().to_string();

            if channel.is_empty() {
                let response = NotifyTestResponse {
                    ok: false,
                    error: Some("Channel name must not be empty".to_string()),
                    error_code: Some("E_CHANNEL_REQUIRED".to_string()),
                    hint: Some("Use `ft notify test --channel <name>`.".to_string()),
                    data: None,
                };
                emit_notify_test_response(&response, output_format);
                std::process::exit(1);
            }

            let warning = if !config.notifications.enabled {
                Some("notifications.enabled=false (test still attempted)".to_string())
            } else {
                None
            };

            let (channel_type, endpoint) = if channel.eq_ignore_ascii_case("desktop") {
                ("desktop".to_string(), None)
            } else {
                let endpoint = config
                    .notifications
                    .webhooks
                    .iter()
                    .find(|ep| ep.name.eq_ignore_ascii_case(&channel));
                match endpoint {
                    Some(ep) => ("webhook".to_string(), Some(ep)),
                    None => {
                        let mut available = vec!["desktop".to_string()];
                        available.extend(
                            config
                                .notifications
                                .webhooks
                                .iter()
                                .map(|ep| ep.name.clone()),
                        );
                        let response = NotifyTestResponse {
                            ok: false,
                            error: Some(format!("Unknown channel: {channel}")),
                            error_code: Some("E_CHANNEL_NOT_FOUND".to_string()),
                            hint: Some(format!("Available channels: {}", available.join(", "))),
                            data: None,
                        };
                        emit_notify_test_response(&response, output_format);
                        std::process::exit(1);
                    }
                }
            };

            if channel_type == "webhook" {
                if let Some(ep) = endpoint {
                    if !ep.enabled {
                        let response = NotifyTestResponse {
                            ok: false,
                            error: Some(format!("Channel '{channel}' is disabled")),
                            error_code: Some("E_CHANNEL_DISABLED".to_string()),
                            hint: Some(
                                "Enable the webhook endpoint in [notifications.webhooks]."
                                    .to_string(),
                            ),
                            data: None,
                        };
                        emit_notify_test_response(&response, output_format);
                        std::process::exit(1);
                    }
                }
            } else if !config.notifications.desktop.enabled {
                let response = NotifyTestResponse {
                    ok: false,
                    error: Some("Desktop notifications are disabled".to_string()),
                    error_code: Some("E_CHANNEL_DISABLED".to_string()),
                    hint: Some("Set [notifications.desktop].enabled = true to test.".to_string()),
                    data: None,
                };
                emit_notify_test_response(&response, output_format);
                std::process::exit(1);
            }

            let severity = match config
                .notifications
                .min_severity
                .as_deref()
                .and_then(parse_notify_severity)
            {
                Some(sev) => sev,
                None => frankenterm_core::patterns::Severity::Warning,
            };

            let agent_type = if config.notifications.agent_types.is_empty() {
                frankenterm_core::patterns::AgentType::Unknown
            } else {
                match parse_notify_agent_type(&config.notifications.agent_types[0]) {
                    Some(agent) => agent,
                    None => {
                        let response = NotifyTestResponse {
                            ok: false,
                            error: Some(
                                "Invalid notifications.agent_types configuration".to_string(),
                            ),
                            error_code: Some("E_NOTIFY_CONFIG".to_string()),
                            hint: Some(
                                "Use codex, claude_code, gemini, wezterm, or unknown.".to_string(),
                            ),
                            data: None,
                        };
                        emit_notify_test_response(&response, output_format);
                        std::process::exit(1);
                    }
                }
            };

            let mut gate = config.notifications.to_notification_gate();
            let event_type = {
                let filter = gate.filter();
                notify_test_candidates(&config.notifications, endpoint)
                    .into_iter()
                    .find(|candidate| {
                        let detection =
                            build_notify_test_detection(candidate, agent_type, severity);
                        if !filter.matches(&detection) {
                            return false;
                        }
                        if let Some(ep) = endpoint {
                            return ep.matches_event_type(candidate);
                        }
                        true
                    })
            };

            let Some(event_type) = event_type else {
                let response = NotifyTestResponse {
                    ok: false,
                    error: Some("Notification filters exclude test events".to_string()),
                    error_code: Some("E_NOTIFICATION_FILTERED".to_string()),
                    hint: Some(
                        "Adjust notifications.include/exclude/min_severity/agent_types or channel events."
                            .to_string(),
                    ),
                    data: None,
                };
                emit_notify_test_response(&response, output_format);
                std::process::exit(1);
            };

            let detection = build_notify_test_detection(&event_type, agent_type, severity);
            let pane_id = 0;
            let decision = gate.should_notify(&detection, pane_id, None);
            let suppressed_since_last = match decision {
                NotifyDecision::Send {
                    suppressed_since_last,
                } => suppressed_since_last,
                _ => 0,
            };

            let secret = [
                "sk-abc",
                "123456789012345678901234567890",
                "123456789012345678901",
            ]
            .concat();
            let rendered = build_notify_test_rendered(&secret, severity);
            let (redactor, expected_placeholder) =
                build_notify_test_redactor(&config.safety.redaction);
            let payload = NotificationPayload::from_detection_with_redactor(
                &detection,
                pane_id,
                &rendered,
                suppressed_since_last,
                &redactor,
            );

            let mut redaction_issues = Vec::new();
            if !payload.summary.contains(&expected_placeholder) {
                redaction_issues.push("summary_not_redacted".to_string());
            }
            if redactor.contains_secrets(&payload.summary) {
                redaction_issues.push("summary_contains_secret".to_string());
            }
            if !payload.description.contains(&expected_placeholder) {
                redaction_issues.push("description_not_redacted".to_string());
            }
            if redactor.contains_secrets(&payload.description) {
                redaction_issues.push("description_contains_secret".to_string());
            }
            if let Some(quick_fix) = payload.quick_fix.as_deref() {
                if !quick_fix.contains(&expected_placeholder) {
                    redaction_issues.push("quick_fix_not_redacted".to_string());
                }
                if redactor.contains_secrets(quick_fix) {
                    redaction_issues.push("quick_fix_contains_secret".to_string());
                }
            } else {
                redaction_issues.push("quick_fix_missing".to_string());
            }

            let redaction_ok = redaction_issues.is_empty();
            let decision_label = notify_decision_label(&decision).to_string();

            let mut output = NotifyTestOutput {
                channel: channel.clone(),
                channel_type: channel_type.clone(),
                event_type: event_type.clone(),
                severity: payload.severity.clone(),
                agent_type: payload.agent_type.clone(),
                decision: decision_label.clone(),
                redaction_ok,
                redaction_issues,
                payload,
                delivery: None,
                warning,
            };

            if !redaction_ok {
                let response = NotifyTestResponse {
                    ok: false,
                    error: Some("Redaction failed for test payload".to_string()),
                    error_code: Some("E_REDACTION_FAILED".to_string()),
                    hint: Some(
                        "Check secret patterns in frankenterm_core::policy::Redactor.".to_string(),
                    ),
                    data: Some(output),
                };
                emit_notify_test_response(&response, output_format);
                std::process::exit(1);
            }

            if !matches!(decision, NotifyDecision::Send { .. }) {
                let response = NotifyTestResponse {
                    ok: false,
                    error: Some(format!(
                        "Notification gate returned decision: {decision_label}"
                    )),
                    error_code: Some("E_NOTIFICATION_BLOCKED".to_string()),
                    hint: Some("Review notification filters or cooldown settings.".to_string()),
                    data: Some(output),
                };
                emit_notify_test_response(&response, output_format);
                std::process::exit(1);
            }

            let delivery = if channel_type == "desktop" {
                let notifier = frankenterm_core::desktop_notify::DesktopNotifier::new(
                    config.notifications.desktop.clone(),
                );
                notifier.send(&output.payload).await
            } else {
                let endpoint = endpoint.expect("endpoint exists for webhook channel");
                let dispatcher = frankenterm_core::webhook::WebhookDispatcher::new(
                    vec![endpoint.clone()],
                    Box::new(AsupersyncWebhookTransport::new()),
                );
                dispatcher.send(&output.payload).await
            };

            output.delivery = Some(delivery.clone());

            if !delivery.success {
                let response = NotifyTestResponse {
                    ok: false,
                    error: Some(
                        delivery
                            .error
                            .clone()
                            .unwrap_or_else(|| "Notification delivery failed".to_string()),
                    ),
                    error_code: Some("E_DELIVERY_FAILED".to_string()),
                    hint: Some(
                        "Check endpoint reachability, auth headers, or desktop backend."
                            .to_string(),
                    ),
                    data: Some(output),
                };
                emit_notify_test_response(&response, output_format);
                std::process::exit(1);
            }

            let response = NotifyTestResponse {
                ok: true,
                error: None,
                error_code: None,
                hint: None,
                data: Some(output),
            };
            emit_notify_test_response(&response, output_format);
        }
    }

    Ok(())
}

fn emit_notify_test_response(
    response: &NotifyTestResponse,
    format: frankenterm_core::output::OutputFormat,
) {
    if format.is_json() {
        println!(
            "{}",
            serde_json::to_string_pretty(response).unwrap_or_else(|_| "{}".to_string())
        );
        return;
    }

    if let Some(data) = &response.data {
        println!("ft notify test\n");
        println!("Channel: {} ({})", data.channel, data.channel_type);
        println!("Event: {}", data.event_type);
        println!("Severity: {}", data.severity);
        println!("Agent type: {}", data.agent_type);
        println!("Decision: {}", data.decision);
        if data.redaction_ok {
            println!("Redaction: OK");
        } else {
            println!("Redaction: FAILED");
            if !data.redaction_issues.is_empty() {
                println!("Redaction issues: {}", data.redaction_issues.join(", "));
            }
        }

        if let Some(delivery) = &data.delivery {
            let status = if delivery.success {
                "success"
            } else {
                "failed"
            };
            println!("Delivery: {}", status);
            if let Some(err) = &delivery.error {
                println!("Delivery error: {err}");
            }
            if !delivery.records.is_empty() {
                println!("Delivery records:");
                for (idx, record) in delivery.records.iter().enumerate() {
                    let accepted = if record.accepted {
                        "accepted"
                    } else {
                        "rejected"
                    };
                    if let Some(err) = &record.error {
                        println!(
                            "  {}. {} ({accepted}, status {}, error: {})",
                            idx + 1,
                            record.target,
                            record.status_code,
                            err
                        );
                    } else {
                        println!(
                            "  {}. {} ({accepted}, status {})",
                            idx + 1,
                            record.target,
                            record.status_code
                        );
                    }
                }
            }
        }

        if let Some(warning) = &data.warning {
            println!("Warning: {warning}");
        }
    }

    if !response.ok {
        if let Some(error) = &response.error {
            eprintln!("Error: {error}");
        }
        if let Some(hint) = &response.hint {
            eprintln!("Hint: {hint}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{build_notify_test_redactor, glob_example};

    #[test]
    fn notify_test_redactor_honors_custom_placeholder_and_patterns() {
        let mut cfg = frankenterm_core::config::RedactionConfig::default();
        cfg.patterns = vec![r"ACME-[0-9]{6}".to_string()];
        cfg.placeholder = "[MASKED:$0]".to_string();
        let (redactor, expected) = build_notify_test_redactor(&cfg);
        assert_eq!(expected, "[MASKED:$0]");
        assert_eq!(redactor.redact("ticket=ACME-123456"), "ticket=[MASKED:$0]");
        assert_eq!(redactor.redact("secret=ACME-123456"), "[MASKED:$0]");
    }

    #[test]
    fn notify_glob_example_falls_back_on_blank() {
        assert_eq!(glob_example("   "), "wa.notify_test");
        assert_eq!(glob_example("codex.*.alert?"), "codex.test.alertx");
    }
}
