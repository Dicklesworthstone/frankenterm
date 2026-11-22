//! `ft rules` CLI subcommand family (list, test, show, profile).

use std::path::Path;

use clap::Subcommand;

use crate::{RulesProfileCommands, handle_rules_profile_command};

/// Human CLI rules subcommands
#[derive(Subcommand)]
pub(crate) enum RulesCommands {
    /// List all pattern detection rules
    List {
        /// Filter by agent type (codex, claude_code, gemini, wezterm)
        #[arg(long, short = 'a')]
        agent_type: Option<String>,

        /// Show descriptions for each rule (-v verbose, -vv debug)
        #[arg(long, short, action = clap::ArgAction::Count)]
        verbose: u8,

        /// Output format: auto, plain, or json
        #[arg(long, short = 'f', default_value = "auto")]
        format: String,
    },

    /// Test text against pattern rules
    Test {
        /// Text to test against all rules
        text: String,

        /// Output format: auto, plain, or json
        #[arg(long, short = 'f', default_value = "auto")]
        format: String,
    },

    /// Show full details for a specific rule
    Show {
        /// Rule ID (e.g., "codex.usage.reached")
        rule_id: String,

        /// Output format: auto, plain, or json
        #[arg(long, short = 'f', default_value = "auto")]
        format: String,
    },

    /// Manage ruleset profiles
    Profile {
        #[command(subcommand)]
        command: RulesProfileCommands,
    },
}

/// Handle `ft rules` subcommands
pub(crate) async fn handle_rules_command(
    cx: &frankenterm_core::cx::Cx,
    command: RulesCommands,
    config: &frankenterm_core::config::Config,
    cli_config: Option<&str>,
    resolved_config_path: Option<&Path>,
    layout: &frankenterm_core::config::WorkspaceLayout,
) {
    use frankenterm_core::output::{
        OutputFormat, RenderContext, RuleDetail, RuleDetailRenderer, RuleListItem, RuleTestMatch,
        RulesListRenderer, RulesTestRenderer, detect_format,
    };
    use frankenterm_core::patterns::{AgentType, PatternEngine};

    let patterns_root = resolved_config_path.and_then(|p| p.parent());
    let load_engine = || {
        PatternEngine::from_config_with_root(&config.patterns, patterns_root).unwrap_or_else(
            |err| {
                eprintln!("Failed to load pattern packs: {err}");
                std::process::exit(1);
            },
        )
    };

    match command {
        RulesCommands::List {
            agent_type,
            verbose,
            format,
        } => {
            let engine = load_engine();
            let fmt = match format.to_lowercase().as_str() {
                "json" => OutputFormat::Json,
                "plain" => OutputFormat::Plain,
                _ => detect_format(),
            };

            let agent_filter: Option<AgentType> =
                agent_type.as_ref().and_then(|s| match s.as_str() {
                    "codex" => Some(AgentType::Codex),
                    "claude_code" => Some(AgentType::ClaudeCode),
                    "gemini" => Some(AgentType::Gemini),
                    "wezterm" => Some(AgentType::Wezterm),
                    _ => None,
                });

            let rules: Vec<RuleListItem> = engine
                .rules()
                .iter()
                .filter(|rule| {
                    if let Some(ref agent) = agent_filter {
                        rule.agent_type == *agent
                    } else {
                        true
                    }
                })
                .map(|rule| RuleListItem {
                    id: rule.id.clone(),
                    agent_type: format!("{}", rule.agent_type),
                    event_type: rule.event_type.clone(),
                    severity: format!("{:?}", rule.severity).to_lowercase(),
                    description: rule.description.clone(),
                    workflow: rule.workflow.clone(),
                    anchor_count: rule.anchors.len(),
                    has_regex: rule.regex.is_some(),
                })
                .collect();

            let ctx = RenderContext::new(fmt).verbose(verbose);
            let output = if verbose > 0 {
                RulesListRenderer::render_verbose(&rules, &ctx)
            } else {
                RulesListRenderer::render(&rules, &ctx)
            };
            print!("{output}");
        }

        RulesCommands::Test { text, format } => {
            let engine = load_engine();
            let fmt = match format.to_lowercase().as_str() {
                "json" => OutputFormat::Json,
                "plain" => OutputFormat::Plain,
                _ => detect_format(),
            };

            let detections = engine.detect(&text);
            let matches: Vec<RuleTestMatch> = detections
                .iter()
                .map(|d| RuleTestMatch {
                    rule_id: d.rule_id.clone(),
                    agent_type: format!("{}", d.agent_type),
                    event_type: d.event_type.clone(),
                    severity: format!("{:?}", d.severity).to_lowercase(),
                    confidence: d.confidence,
                    matched_text: d.matched_text.clone(),
                    extracted: if d.extracted.is_null()
                        || d.extracted
                            .as_object()
                            .is_some_and(serde_json::Map::is_empty)
                    {
                        None
                    } else {
                        Some(d.extracted.clone())
                    },
                })
                .collect();

            let ctx = RenderContext::new(fmt);
            let output = RulesTestRenderer::render(&matches, text.len(), &ctx);
            print!("{output}");
        }

        RulesCommands::Show { rule_id, format } => {
            let engine = load_engine();
            let fmt = match format.to_lowercase().as_str() {
                "json" => OutputFormat::Json,
                "plain" => OutputFormat::Plain,
                _ => detect_format(),
            };

            if let Some(rule) = engine.rules().iter().find(|r| r.id == rule_id) {
                let detail = RuleDetail {
                    id: rule.id.clone(),
                    agent_type: format!("{}", rule.agent_type),
                    event_type: rule.event_type.clone(),
                    severity: format!("{:?}", rule.severity).to_lowercase(),
                    description: rule.description.clone(),
                    anchors: rule.anchors.clone(),
                    regex: rule.regex.clone(),
                    workflow: rule.workflow.clone(),
                    remediation: rule.remediation.clone(),
                    manual_fix: rule.manual_fix.clone(),
                    learn_more_url: rule.learn_more_url.clone(),
                };

                let ctx = RenderContext::new(fmt);
                let output = RuleDetailRenderer::render(&detail, &ctx);
                print!("{output}");
            } else {
                eprintln!("Rule '{}' not found.", rule_id);
                eprintln!("Use 'ft rules list' to see available rules.");
                std::process::exit(1);
            }
        }

        RulesCommands::Profile { command } => {
            if let Err(err) =
                handle_rules_profile_command(cx, command, cli_config, resolved_config_path, layout)
                    .await
            {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
    }
}
