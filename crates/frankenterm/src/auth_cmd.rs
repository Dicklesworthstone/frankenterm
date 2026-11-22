//! `ft auth` subcommands (extracted from `main.rs` under `ft-mgy5t2.25` /
//! `ft-xxfwy.26`).

#[cfg(feature = "browser")]
use std::path::PathBuf;

use clap::Subcommand;

#[derive(Subcommand)]
pub(crate) enum AuthCommands {
    /// Validate local browser runtime/profile evidence without launching a browser
    #[command(after_help = r#"EXAMPLES:
    ft auth test openai --account work     Validate local state for 'work'
    ft auth test openai --timeout-secs 120  Bound the runtime readiness probe

OUTCOMES:
    LocalStateReady  Runtime and persisted state are locally valid; live auth is unverified
    NeedsHuman       Interactive bootstrap is required
    Fail             Runtime, profile, metadata, or state validation failed"#)]
    Test {
        /// Service to test (e.g., "openai")
        service: String,

        /// Account name for profile selection (default: "default")
        #[arg(long, default_value = "default")]
        account: String,

        /// Runtime readiness-probe timeout in seconds (1..=1800; default: 60)
        #[arg(long, default_value = "60")]
        timeout_secs: u64,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Check browser profile health and authentication status
    #[command(after_help = r#"EXAMPLES:
    ft auth status openai                  Check OpenAI profile
    ft auth status openai --account work   Check specific account
    ft auth status --all                   Check all profiles"#)]
    Status {
        /// Service to check (omit with --all for all services)
        service: Option<String>,

        /// Account name (default: "default")
        #[arg(long, default_value = "default")]
        account: String,

        /// Check all profiles
        #[arg(long, conflicts_with_all = ["service", "account"])]
        all: bool,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Interactively bootstrap a browser profile (one-time login)
    #[command(after_help = r#"EXAMPLES:
    ft auth bootstrap openai               Bootstrap OpenAI profile
    ft auth bootstrap openai --account work  Bootstrap specific account

NOTE: Opens a visible browser window. You must complete login manually."#)]
    Bootstrap {
        /// Service to bootstrap (e.g., "openai")
        service: String,

        /// Account name (default: "default")
        #[arg(long, default_value = "default")]
        account: String,

        /// Login URL override
        #[arg(long)]
        login_url: Option<String>,

        /// Bootstrap timeout in seconds (default: 300)
        #[arg(long, default_value = "300")]
        timeout_secs: u64,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
}

/// Outcome of a local browser-auth evidence check.
#[cfg(feature = "browser")]
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "outcome")]
enum AuthTestOutcome {
    /// Local runtime and persisted state are valid. This does not prove that a
    /// remote service still accepts the credentials.
    #[serde(rename = "local_state_ready")]
    LocalStateReady {
        service: String,
        account: String,
        live_auth_verified: bool,
        last_bootstrapped: String,
    },
    /// Interactive login required (MFA/password).
    #[serde(rename = "needs_human")]
    NeedsHuman {
        service: String,
        account: String,
        reason: String,
        next_step: String,
    },
    /// Auth test failed with an error.
    #[serde(rename = "fail")]
    Fail {
        service: String,
        account: String,
        error: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        next_step: Option<String>,
    },
}

#[cfg(feature = "browser")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum AuthEvidenceState {
    Missing,
    Valid,
    InvalidOrUnavailable,
}

/// Profile status for `ft auth status`.
#[cfg(feature = "browser")]
#[derive(Debug, Clone, serde::Serialize)]
struct AuthProfileStatus {
    service: String,
    account: String,
    profile_exists: bool,
    storage_state: AuthEvidenceState,
    metadata_state: AuthEvidenceState,
    local_evidence_only: bool,
    #[serde(skip)]
    profile_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    bootstrapped_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bootstrap_method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_used_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    automated_use_count: Option<u64>,
}

#[cfg(feature = "browser")]
#[derive(Debug, Clone, serde::Serialize)]
struct AuthStatusScan {
    scope: &'static str,
    entries_examined: usize,
    metadata_bytes_examined: u64,
    unclassified_entries: usize,
    truncated: bool,
    complete: bool,
}

#[cfg(feature = "browser")]
#[derive(Debug, Clone, serde::Serialize)]
struct AuthStatusReport {
    profiles: Vec<AuthProfileStatus>,
    scan: AuthStatusScan,
    live_auth_verified: bool,
}

#[cfg(feature = "browser")]
const AUTH_BROWSER_TIMEOUT_MAX_SECS: u64 = 30 * 60;

#[cfg(feature = "browser")]
fn auth_browser_timeout_ms(timeout_secs: u64) -> Option<u64> {
    if (1..=AUTH_BROWSER_TIMEOUT_MAX_SECS).contains(&timeout_secs) {
        timeout_secs.checked_mul(1000)
    } else {
        None
    }
}

#[cfg(feature = "browser")]
fn auth_identity_for_display(value: &str) -> String {
    crate::bounded_terminal_diagnostic(value, 128, 512)
}

#[cfg(feature = "browser")]
fn classify_auth_profile_evidence(
    profile: &frankenterm_core::browser::BrowserProfile,
    service: &str,
    account: &str,
) -> AuthTestOutcome {
    use frankenterm_core::browser::StorageStateValidation;

    // Metadata and state are independent persisted evidence. Always validate
    // metadata even when state is absent; otherwise a malformed/torn metadata
    // file is silently downgraded to an ordinary interactive-login prompt.
    let metadata = match profile.read_metadata() {
        Ok(metadata) => metadata,
        Err(_) => {
            return AuthTestOutcome::Fail {
                service: service.to_string(),
                account: account.to_string(),
                error: "Profile metadata is invalid or unavailable".to_string(),
                next_step: Some("Re-run ft auth bootstrap for this profile".to_string()),
            };
        }
    };

    match profile.validate_storage_state() {
        Ok(StorageStateValidation::Valid) => {
            let Some(metadata) = metadata else {
                return AuthTestOutcome::Fail {
                    service: service.to_string(),
                    account: account.to_string(),
                    error: "Persisted browser state has incomplete matching metadata".to_string(),
                    next_step: Some("Re-run ft auth bootstrap for this profile".to_string()),
                };
            };
            let Some(last_bootstrapped) = metadata.bootstrapped_at else {
                return AuthTestOutcome::Fail {
                    service: service.to_string(),
                    account: account.to_string(),
                    error: "Persisted browser state has incomplete matching metadata".to_string(),
                    next_step: Some("Re-run ft auth bootstrap for this profile".to_string()),
                };
            };
            if metadata.bootstrap_method.is_none() {
                return AuthTestOutcome::Fail {
                    service: service.to_string(),
                    account: account.to_string(),
                    error: "Persisted browser state has incomplete matching metadata".to_string(),
                    next_step: Some("Re-run ft auth bootstrap for this profile".to_string()),
                };
            }
            AuthTestOutcome::LocalStateReady {
                service: service.to_string(),
                account: account.to_string(),
                live_auth_verified: false,
                last_bootstrapped,
            }
        }
        Ok(StorageStateValidation::Missing)
            if metadata
                .as_ref()
                .is_some_and(|metadata| metadata.storage_state_sha256.is_some()) =>
        {
            AuthTestOutcome::Fail {
                service: service.to_string(),
                account: account.to_string(),
                error: "Persisted browser state and metadata do not form a complete pair"
                    .to_string(),
                next_step: Some("Re-run ft auth bootstrap for this profile".to_string()),
            }
        }
        Ok(StorageStateValidation::Missing) if profile.exists() => AuthTestOutcome::NeedsHuman {
            service: service.to_string(),
            account: account.to_string(),
            reason: "Profile exists but has no persisted storage state".to_string(),
            next_step: "Run ft auth bootstrap for this profile".to_string(),
        },
        Ok(StorageStateValidation::Missing) => AuthTestOutcome::NeedsHuman {
            service: service.to_string(),
            account: account.to_string(),
            reason: "No browser profile found for this service/account".to_string(),
            next_step: "Run ft auth bootstrap for this profile".to_string(),
        },
        Err(_) => AuthTestOutcome::Fail {
            service: service.to_string(),
            account: account.to_string(),
            error: "Persisted browser storage state is invalid or unavailable".to_string(),
            next_step: Some("Re-run ft auth bootstrap for this profile".to_string()),
        },
    }
}

#[cfg(feature = "browser")]
pub(crate) async fn handle_auth_command(
    command: AuthCommands,
    layout: &frankenterm_core::config::WorkspaceLayout,
    verbose: bool,
) -> anyhow::Result<()> {
    use frankenterm_core::browser::{
        BrowserAuthService, BrowserConfig, BrowserContext, BrowserProfile,
        discover_browser_profiles_bounded,
    };

    match command {
        AuthCommands::Test {
            service,
            account,
            timeout_secs,
            json,
        } => {
            let timeout_ms = auth_browser_timeout_ms(timeout_secs);
            let config = BrowserConfig {
                headless: true,
                readiness_probe_timeout_ms: timeout_ms.unwrap_or(0),
                ..Default::default()
            };
            let mut ctx = BrowserContext::new(config, &layout.ft_dir);

            let outcome = if timeout_ms.is_none() {
                AuthTestOutcome::Fail {
                    service: service.clone(),
                    account: account.clone(),
                    error: format!(
                        "Readiness timeout must be between 1 and {AUTH_BROWSER_TIMEOUT_MAX_SECS} seconds"
                    ),
                    next_step: None,
                }
            } else if BrowserAuthService::try_from(service.as_str()).is_err() {
                AuthTestOutcome::Fail {
                    service: service.clone(),
                    account: account.clone(),
                    error: "Unsupported browser authentication service".to_string(),
                    next_step: Some(
                        "Use one of the supported services: openai, google, anthropic".to_string(),
                    ),
                }
            } else if ctx.try_profile(&service, &account).is_err() {
                AuthTestOutcome::Fail {
                    service: service.clone(),
                    account: account.clone(),
                    error: "Browser profile identity is invalid".to_string(),
                    next_step: Some(
                        "Use a non-empty bounded account name without terminal or bidi controls"
                            .to_string(),
                    ),
                }
            } else {
                match ctx.ensure_ready() {
                    Ok(()) => {
                        let profile = ctx
                            .try_profile(&service, &account)
                            .expect("identity was validated before runtime readiness");
                        classify_auth_profile_evidence(&profile, &service, &account)
                    }
                    Err(_) => AuthTestOutcome::Fail {
                        service: service.clone(),
                        account: account.clone(),
                        error: "Browser runtime readiness validation failed".to_string(),
                        next_step: Some(
                            "Repair or reinstall the exact browser-runtime component shipped with FrankenTerm"
                                .into(),
                        ),
                    },
                }
            };

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&outcome)
                        .unwrap_or_else(|e| crate::serialize_simple_display_error(&e))
                );
                if matches!(outcome, AuthTestOutcome::Fail { .. }) {
                    std::process::exit(1);
                }
            } else {
                match &outcome {
                    AuthTestOutcome::LocalStateReady {
                        service,
                        account,
                        last_bootstrapped,
                        ..
                    } => {
                        let display_service = auth_identity_for_display(service);
                        let display_account = auth_identity_for_display(account);
                        println!(
                            "✓ Local auth state is valid: {display_service}/{display_account}"
                        );
                        println!("  Live service authentication: not verified");
                        println!("  Bootstrapped: {last_bootstrapped}");
                        if verbose && let Ok(profile) = ctx.try_profile(service, account) {
                            println!(
                                "  Profile: {}",
                                crate::bounded_terminal_diagnostic(
                                    &profile.path().display().to_string(),
                                    256,
                                    1_024,
                                )
                            );
                        }
                    }
                    AuthTestOutcome::NeedsHuman {
                        service,
                        account,
                        reason,
                        next_step,
                    } => {
                        let display_service = auth_identity_for_display(service);
                        let display_account = auth_identity_for_display(account);
                        println!("⚠ Auth test: needs human: {display_service}/{display_account}");
                        println!(
                            "  Reason: {}",
                            crate::bounded_terminal_diagnostic(reason, 256, 1_024)
                        );
                        println!(
                            "  Next: {}",
                            crate::bounded_terminal_diagnostic(next_step, 256, 1_024)
                        );
                    }
                    AuthTestOutcome::Fail {
                        service,
                        account,
                        error,
                        next_step,
                    } => {
                        let display_service = auth_identity_for_display(service);
                        let display_account = auth_identity_for_display(account);
                        eprintln!("✗ Auth test failed: {display_service}/{display_account}");
                        eprintln!(
                            "  Error: {}",
                            crate::bounded_terminal_diagnostic(error, 256, 1_024)
                        );
                        if let Some(step) = next_step {
                            eprintln!(
                                "  Next: {}",
                                crate::bounded_terminal_diagnostic(step, 256, 1_024)
                            );
                        }
                        std::process::exit(1);
                    }
                }
            }
        }

        AuthCommands::Status {
            service,
            account,
            all,
            json,
        } => {
            let config = BrowserConfig::default();
            let ctx = BrowserContext::new(config, &layout.ft_dir);
            let profiles_root = ctx.profiles_root();

            let mut statuses: Vec<AuthProfileStatus> = Vec::new();
            let scan = if all {
                let discovery = match discover_browser_profiles_bounded(profiles_root) {
                    Ok(discovery) => discovery,
                    Err(_) => {
                        if json {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&serde_json::json!({
                                    "ok": false,
                                    "error": "Browser profile discovery failed safely",
                                    "error_code": "E_BROWSER_PROFILE_DISCOVERY",
                                }))?
                            );
                        } else {
                            eprintln!("Error: Browser profile discovery failed safely");
                        }
                        std::process::exit(1);
                    }
                };
                for profile in &discovery.profiles {
                    statuses.push(build_profile_status(profile));
                }
                AuthStatusScan {
                    scope: "all_profiles",
                    entries_examined: discovery.entries_examined,
                    metadata_bytes_examined: discovery.metadata_bytes_examined,
                    unclassified_entries: discovery.unclassified_entries,
                    truncated: discovery.truncated,
                    complete: discovery.is_complete(),
                }
            } else {
                let svc = service.as_deref().unwrap_or_else(|| {
                    eprintln!("Error: --service is required unless --all is used.");
                    std::process::exit(1);
                });
                if BrowserAuthService::try_from(svc).is_err() {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "ok": false,
                                "error": "Unsupported browser authentication service",
                                "error_code": "E_BROWSER_SERVICE_UNSUPPORTED",
                            }))?
                        );
                    } else {
                        eprintln!("Error: Unsupported browser authentication service");
                        eprintln!("Supported services: openai, google, anthropic");
                    }
                    std::process::exit(1);
                }
                let profile = match BrowserProfile::try_new(profiles_root, svc, &account) {
                    Ok(profile) => profile,
                    Err(_) => {
                        if json {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&serde_json::json!({
                                    "ok": false,
                                    "error": "Browser profile identity is invalid",
                                    "error_code": "E_BROWSER_PROFILE_IDENTITY_INVALID",
                                }))?
                            );
                        } else {
                            eprintln!("Error: Browser profile identity is invalid");
                        }
                        std::process::exit(1);
                    }
                };
                statuses.push(build_profile_status(&profile));
                AuthStatusScan {
                    scope: "single_profile",
                    entries_examined: 1,
                    metadata_bytes_examined: 0,
                    unclassified_entries: 0,
                    truncated: false,
                    complete: true,
                }
            };

            let report = AuthStatusReport {
                profiles: statuses,
                scan,
                live_auth_verified: false,
            };

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report)
                        .unwrap_or_else(|e| crate::serialize_simple_display_error(&e))
                );
            } else {
                if report.profiles.is_empty() {
                    if report.scan.complete {
                        println!("No browser profiles found.");
                    } else {
                        println!("No safely classified browser profiles found.");
                    }
                    println!("  Hint: Run 'ft auth bootstrap <service>' to create one.");
                }
                for status in &report.profiles {
                    println!(
                        "Profile: {}/{}",
                        auth_identity_for_display(&status.service),
                        auth_identity_for_display(&status.account)
                    );
                    println!(
                        "  Exists: {}",
                        if status.profile_exists { "yes" } else { "no" }
                    );
                    println!(
                        "  Storage state: {}",
                        auth_evidence_state_label(status.storage_state)
                    );
                    println!(
                        "  Metadata state: {}",
                        auth_evidence_state_label(status.metadata_state)
                    );
                    println!("  Live service authentication: not verified");
                    if let Some(ts) = &status.bootstrapped_at {
                        println!("  Bootstrapped: {ts}");
                    }
                    if let Some(method) = &status.bootstrap_method {
                        println!("  Method: {method}");
                    }
                    if let Some(ts) = &status.last_used_at {
                        println!("  Last used: {ts}");
                    }
                    if let Some(count) = status.automated_use_count {
                        println!("  Automated uses: {count}");
                    }
                    if verbose {
                        println!(
                            "  Path: {}",
                            crate::bounded_terminal_diagnostic(
                                &status.profile_path.display().to_string(),
                                256,
                                1_024,
                            )
                        );
                    }
                    println!();
                }
                if !report.scan.complete {
                    println!(
                        "Warning: profile scan incomplete (entries_examined={}, metadata_bytes_examined={}, unclassified_entries={}, truncated={}).",
                        report.scan.entries_examined,
                        report.scan.metadata_bytes_examined,
                        report.scan.unclassified_entries,
                        report.scan.truncated
                    );
                }
            }
        }

        AuthCommands::Bootstrap {
            service,
            account,
            login_url,
            timeout_secs,
            json,
        } => {
            use frankenterm_core::browser::bootstrap::{
                BootstrapConfig, BootstrapResult, InteractiveBootstrap,
            };

            let Some(timeout_ms) = auth_browser_timeout_ms(timeout_secs) else {
                let message = format!(
                    "Bootstrap timeout must be between 1 and {AUTH_BROWSER_TIMEOUT_MAX_SECS} seconds"
                );
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "ok": false,
                            "error": message,
                            "error_code": "E_BROWSER_TIMEOUT_INVALID",
                        }))?
                    );
                } else {
                    eprintln!("Error: {message}");
                }
                std::process::exit(1);
            };

            let mut bootstrap_config = match BootstrapConfig::try_for_service_name(&service) {
                Ok(config) => config,
                Err(_) => {
                    let message = "Unsupported browser authentication service";
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "ok": false,
                                "error": message,
                                "error_code": "E_BROWSER_SERVICE_UNSUPPORTED",
                            }))?
                        );
                    } else {
                        eprintln!("Error: {message}");
                        eprintln!("Supported services: openai, google, anthropic");
                    }
                    std::process::exit(1);
                }
            };
            bootstrap_config.timeout_ms = timeout_ms;
            if login_url
                .as_deref()
                .is_some_and(|url| bootstrap_config.set_login_url_override(url).is_err())
            {
                let message = "Login URL is not admitted for the selected service";
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "ok": false,
                            "error": message,
                            "error_code": "E_BROWSER_LOGIN_URL_INVALID",
                        }))?
                    );
                } else {
                    eprintln!("Error: {message}");
                }
                std::process::exit(1);
            }

            let config = BrowserConfig {
                headless: false, // Bootstrap always visible
                ..Default::default()
            };
            let mut ctx = BrowserContext::new(config, &layout.ft_dir);

            let profile = match ctx.try_profile(&service, &account) {
                Ok(profile) => profile,
                Err(_) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "ok": false,
                                "error": "Browser profile identity is invalid",
                                "error_code": "E_BROWSER_PROFILE_IDENTITY_INVALID",
                            }))?
                        );
                    } else {
                        eprintln!("Error: Browser profile identity is invalid");
                    }
                    std::process::exit(1);
                }
            };

            if ctx.ensure_ready().is_err() {
                if json {
                    let resp = serde_json::json!({
                        "ok": false,
                        "error": "Browser runtime readiness validation failed",
                        "error_code": "E_BROWSER_NOT_READY",
                        "hint": "Repair or reinstall the exact browser-runtime component shipped with FrankenTerm",
                    });
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else {
                    eprintln!("Error: Browser runtime readiness validation failed");
                    eprintln!(
                        "Hint: Repair or reinstall the exact browser-runtime component shipped with FrankenTerm"
                    );
                }
                std::process::exit(1);
            }

            if !json {
                println!(
                    "Starting interactive bootstrap for {}/{}",
                    auth_identity_for_display(&service),
                    auth_identity_for_display(&account)
                );
                println!("  Login URL: configured");
                println!("  Timeout: {timeout_secs}s");
                println!();
                println!("A browser window will open. Complete login manually.");
                println!("Press Ctrl+C to cancel.");
                println!();
            }

            let bootstrap = InteractiveBootstrap::new(bootstrap_config);
            let result = bootstrap.execute(&ctx, &profile, None);

            match &result {
                BootstrapResult::Success {
                    elapsed_ms,
                    profile_dir,
                } => {
                    if json {
                        let resp = serde_json::json!({
                            "ok": true,
                            "status": "success",
                            "service": service,
                            "account": account,
                            "elapsed_ms": elapsed_ms,
                            "profile_persisted": true,
                        });
                        println!("{}", serde_json::to_string_pretty(&resp)?);
                    } else {
                        println!(
                            "✓ Bootstrap complete: {}/{}",
                            auth_identity_for_display(&service),
                            auth_identity_for_display(&account)
                        );
                        println!("  Elapsed: {elapsed_ms}ms");
                        if verbose {
                            println!(
                                "  Profile: {}",
                                crate::bounded_terminal_diagnostic(
                                    &profile_dir.display().to_string(),
                                    256,
                                    1_024,
                                )
                            );
                        }
                        println!();
                        println!(
                            "You can now run auth test for: {}/{}",
                            auth_identity_for_display(&service),
                            auth_identity_for_display(&account)
                        );
                    }
                }
                BootstrapResult::Timeout { waited_ms } => {
                    if json {
                        let resp = serde_json::json!({
                            "ok": false,
                            "status": "timeout",
                            "service": service,
                            "account": account,
                            "waited_ms": waited_ms,
                            "error_code": "E_BOOTSTRAP_TIMEOUT",
                        });
                        println!("{}", serde_json::to_string_pretty(&resp)?);
                    } else {
                        eprintln!(
                            "✗ Bootstrap timed out after {}s: {}/{}",
                            waited_ms / 1000,
                            auth_identity_for_display(&service),
                            auth_identity_for_display(&account)
                        );
                        eprintln!(
                            "  Hint: Use --timeout-secs to increase (current: {timeout_secs}s)"
                        );
                    }
                    std::process::exit(1);
                }
                BootstrapResult::Cancelled { reason } => {
                    if json {
                        let resp = serde_json::json!({
                            "ok": false,
                            "status": "cancelled",
                            "service": service,
                            "account": account,
                            "reason": reason,
                        });
                        println!("{}", serde_json::to_string_pretty(&resp)?);
                    } else {
                        eprintln!(
                            "Bootstrap cancelled: {}",
                            crate::bounded_terminal_diagnostic(reason, 256, 1_024)
                        );
                    }
                    std::process::exit(1);
                }
                BootstrapResult::Failed { error } => {
                    if json {
                        let resp = serde_json::json!({
                            "ok": false,
                            "status": "failed",
                            "service": service,
                            "account": account,
                            "error": error,
                            "error_code": "E_BOOTSTRAP_FAILED",
                        });
                        println!("{}", serde_json::to_string_pretty(&resp)?);
                    } else {
                        eprintln!(
                            "✗ Bootstrap failed: {}/{}",
                            auth_identity_for_display(&service),
                            auth_identity_for_display(&account)
                        );
                        eprintln!(
                            "  Error: {}",
                            crate::bounded_terminal_diagnostic(error, 256, 1_024)
                        );
                    }
                    std::process::exit(1);
                }
            }
        }
    }

    Ok(())
}

#[cfg(feature = "browser")]
fn build_profile_status(profile: &frankenterm_core::browser::BrowserProfile) -> AuthProfileStatus {
    let (metadata_state, metadata) = match profile.read_metadata() {
        Ok(Some(metadata)) => (AuthEvidenceState::Valid, Some(metadata)),
        Ok(None) => (AuthEvidenceState::Missing, None),
        Err(_) => (AuthEvidenceState::InvalidOrUnavailable, None),
    };
    let storage_state = match profile.validate_storage_state() {
        Ok(frankenterm_core::browser::StorageStateValidation::Valid) => AuthEvidenceState::Valid,
        Ok(frankenterm_core::browser::StorageStateValidation::Missing) => {
            AuthEvidenceState::Missing
        }
        Err(_) => AuthEvidenceState::InvalidOrUnavailable,
    };
    AuthProfileStatus {
        service: profile.service().to_string(),
        account: profile.account().to_string(),
        profile_exists: profile.exists(),
        storage_state,
        metadata_state,
        local_evidence_only: true,
        profile_path: profile.path(),
        bootstrapped_at: metadata.as_ref().and_then(|m| m.bootstrapped_at.clone()),
        bootstrap_method: metadata.as_ref().and_then(|m| {
            m.bootstrap_method
                .as_ref()
                .map(|b| format!("{b:?}").to_lowercase())
        }),
        last_used_at: metadata.as_ref().and_then(|m| m.last_used_at.clone()),
        automated_use_count: metadata.map(|m| m.automated_use_count),
    }
}

#[cfg(feature = "browser")]
const fn auth_evidence_state_label(state: AuthEvidenceState) -> &'static str {
    match state {
        AuthEvidenceState::Missing => "missing",
        AuthEvidenceState::Valid => "valid",
        AuthEvidenceState::InvalidOrUnavailable => "invalid or unavailable",
    }
}

#[cfg(not(feature = "browser"))]
pub(crate) async fn handle_auth_command(
    _command: AuthCommands,
    _layout: &frankenterm_core::config::WorkspaceLayout,
    _verbose: bool,
) -> anyhow::Result<()> {
    eprintln!("Error: Browser feature not enabled.");
    eprintln!("Rebuild with: cargo build -p frankenterm --features browser");
    std::process::exit(1);
}

#[cfg(test)]
mod cli_parse_tests {
    use clap::Parser;

    #[test]
    fn auth_status_all_rejects_an_account_selector_instead_of_ignoring_it() {
        assert!(
            crate::Cli::try_parse_from(["ft", "auth", "status", "--all", "--account", "work"])
                .is_err()
        );
        assert!(crate::Cli::try_parse_from(["ft", "auth", "status", "--all"]).is_ok());
    }
}

#[cfg(all(test, feature = "browser"))]
mod auth_tests {
    use super::*;

    #[test]
    fn auth_test_outcome_local_state_ready_is_explicitly_not_live_auth() {
        let outcome = AuthTestOutcome::LocalStateReady {
            service: "openai".into(),
            account: "default".into(),
            live_auth_verified: false,
            last_bootstrapped: "2025-01-01T00:00:00Z".into(),
        };
        let json = serde_json::to_string(&outcome).unwrap();
        assert!(json.contains(r#""outcome":"local_state_ready""#));
        assert!(json.contains(r#""service":"openai""#));
        assert!(json.contains(r#""live_auth_verified":false"#));
    }

    #[test]
    fn auth_test_outcome_needs_human_json() {
        let outcome = AuthTestOutcome::NeedsHuman {
            service: "openai".into(),
            account: "work".into(),
            reason: "No profile".into(),
            next_step: "ft auth bootstrap openai".into(),
        };
        let json = serde_json::to_string(&outcome).unwrap();
        assert!(json.contains(r#""outcome":"needs_human""#));
        assert!(json.contains(r#""reason":"No profile""#));
        assert!(json.contains(r#""next_step""#));
    }

    #[test]
    fn auth_test_outcome_fail_json() {
        let outcome = AuthTestOutcome::Fail {
            service: "openai".into(),
            account: "default".into(),
            error: "Browser init failed".into(),
            next_step: None,
        };
        let json = serde_json::to_string(&outcome).unwrap();
        assert!(json.contains(r#""outcome":"fail""#));
        assert!(json.contains(r#""error":"Browser init failed""#));
        // next_step should be absent (skip_serializing_if = None)
        assert!(!json.contains(r#""next_step""#));
    }

    #[test]
    fn auth_test_outcome_fail_with_next_step() {
        let outcome = AuthTestOutcome::Fail {
            service: "openai".into(),
            account: "default".into(),
            error: "something".into(),
            next_step: Some("do this".into()),
        };
        let json = serde_json::to_string(&outcome).unwrap();
        assert!(json.contains(r#""next_step":"do this""#));
    }

    #[test]
    fn auth_profile_status_serialization() {
        let status = AuthProfileStatus {
            service: "openai".into(),
            account: "default".into(),
            profile_exists: true,
            storage_state: AuthEvidenceState::Valid,
            metadata_state: AuthEvidenceState::Valid,
            local_evidence_only: true,
            profile_path: PathBuf::from("/redacted-test-profile"),
            bootstrapped_at: Some("2025-06-01T00:00:00Z".into()),
            bootstrap_method: Some("interactive".into()),
            last_used_at: Some("2025-06-02T00:00:00Z".into()),
            automated_use_count: Some(42),
        };
        let json = serde_json::to_string_pretty(&status).unwrap();
        assert!(json.contains(r#""profile_exists": true"#));
        assert!(json.contains(r#""storage_state": "valid""#));
        assert!(json.contains(r#""metadata_state": "valid""#));
        assert!(json.contains(r#""local_evidence_only": true"#));
        assert!(json.contains(r#""automated_use_count": 42"#));
        assert!(!json.contains("redacted-test-profile"));
        assert!(!json.contains("profile_path"));
    }

    #[test]
    fn auth_profile_status_omits_none_fields() {
        let status = AuthProfileStatus {
            service: "openai".into(),
            account: "default".into(),
            profile_exists: false,
            storage_state: AuthEvidenceState::Missing,
            metadata_state: AuthEvidenceState::Missing,
            local_evidence_only: true,
            profile_path: PathBuf::from("/redacted-test-profile"),
            bootstrapped_at: None,
            bootstrap_method: None,
            last_used_at: None,
            automated_use_count: None,
        };
        let json = serde_json::to_string(&status).unwrap();
        assert!(!json.contains("bootstrapped_at"));
        assert!(!json.contains("bootstrap_method"));
        assert!(!json.contains("last_used_at"));
        assert!(!json.contains("automated_use_count"));
        assert!(!json.contains("redacted-test-profile"));
        assert!(!json.contains("profile_path"));
    }

    #[test]
    fn build_profile_status_no_profile() {
        let tmp = tempfile::tempdir().expect("isolated auth-profile root");
        let profiles_root = tmp.path().join("profiles");

        let profile = frankenterm_core::browser::BrowserProfile::new(
            &profiles_root,
            "nonexistent_service",
            "nonexistent_account",
        );
        let status = build_profile_status(&profile);

        assert_eq!(status.service, "nonexistent_service");
        assert_eq!(status.account, "nonexistent_account");
        assert!(!status.profile_exists);
        assert_eq!(status.storage_state, AuthEvidenceState::Missing);
        assert_eq!(status.metadata_state, AuthEvidenceState::Missing);
        assert!(status.local_evidence_only);
        assert!(status.bootstrapped_at.is_none());
        assert!(status.bootstrap_method.is_none());
    }

    #[test]
    fn build_profile_status_with_profile_dir() {
        let tmp = tempfile::tempdir().expect("isolated auth-profile root");
        let profiles_root = tmp.path().join("profiles");

        let profile = frankenterm_core::browser::BrowserProfile::new(
            &profiles_root,
            "testservice",
            "testaccount",
        );
        profile
            .ensure_dir()
            .expect("create private test profile directory");

        let status = build_profile_status(&profile);
        assert!(status.profile_exists);
        assert_eq!(status.storage_state, AuthEvidenceState::Missing);
        assert_eq!(status.metadata_state, AuthEvidenceState::Missing);
        assert!(status.bootstrapped_at.is_none());
    }

    #[test]
    fn build_profile_status_with_metadata() {
        let tmp = tempfile::tempdir().expect("isolated auth-profile root");
        let profiles_root = tmp.path().join("profiles");

        let profile =
            frankenterm_core::browser::BrowserProfile::new(&profiles_root, "openai", "default");
        profile
            .ensure_dir()
            .expect("create private metadata test profile directory");

        let mut metadata = frankenterm_core::browser::ProfileMetadata::new("openai", "default");
        metadata.record_bootstrap(frankenterm_core::browser::BootstrapMethod::Interactive);
        metadata.record_use();
        profile
            .write_metadata(&metadata)
            .expect("write valid profile metadata fixture");

        let status = build_profile_status(&profile);
        assert!(status.profile_exists);
        assert_eq!(status.metadata_state, AuthEvidenceState::Valid);
        assert!(status.bootstrapped_at.is_some());
        assert_eq!(status.bootstrap_method.as_deref(), Some("interactive"));
        assert!(status.last_used_at.is_some());
        assert_eq!(status.automated_use_count, Some(1));
    }

    #[test]
    fn build_profile_status_with_storage_state() {
        let tmp = tempfile::tempdir().expect("isolated auth-profile root");
        let profiles_root = tmp.path().join("profiles");

        let profile =
            frankenterm_core::browser::BrowserProfile::new(&profiles_root, "openai", "default");
        profile
            .ensure_dir()
            .expect("create private storage-state test profile directory");
        profile
            .save_storage_state(br#"{"cookies":[],"origins":[]}"#)
            .expect("valid bounded storage-state fixture");

        let status = build_profile_status(&profile);
        assert!(status.profile_exists);
        assert_eq!(status.storage_state, AuthEvidenceState::Valid);
        assert!(matches!(
            classify_auth_profile_evidence(&profile, "openai", "default"),
            AuthTestOutcome::Fail { ref error, .. }
                if error == "Persisted browser state has incomplete matching metadata"
        ));
    }

    #[test]
    fn classify_auth_profile_evidence_reaches_local_ready_from_a_real_bound_pair() {
        let tmp = tempfile::tempdir().expect("isolated auth-profile root");
        let profiles_root = tmp.path().join("profiles");
        let profile =
            frankenterm_core::browser::BrowserProfile::try_new(&profiles_root, "openai", "default")
                .expect("valid profile identity");
        profile
            .ensure_dir()
            .expect("create private bound-pair profile directory");
        profile
            .record_authenticated_state(
                br#"{"cookies":[],"origins":[]}"#,
                frankenterm_core::browser::BootstrapMethod::Interactive,
            )
            .expect("commit bound state and metadata");
        let expected_timestamp = profile
            .read_metadata()
            .expect("read committed metadata")
            .and_then(|metadata| metadata.bootstrapped_at)
            .expect("interactive commit records bootstrap time");

        assert!(matches!(
            classify_auth_profile_evidence(&profile, "openai", "default"),
            AuthTestOutcome::LocalStateReady {
                ref service,
                ref account,
                live_auth_verified: false,
                ref last_bootstrapped,
            } if service == "openai"
                && account == "default"
                && last_bootstrapped == &expected_timestamp
        ));
    }

    #[test]
    fn classify_auth_profile_evidence_rejects_bad_metadata_even_without_state() {
        let tmp = tempfile::tempdir().expect("isolated auth-profile root");
        let profile =
            frankenterm_core::browser::BrowserProfile::try_new(tmp.path(), "openai", "default")
                .expect("valid profile identity");
        profile
            .ensure_dir()
            .expect("create private profile directory");
        std::fs::write(profile.metadata_path(), b"{not-json")
            .expect("write malformed metadata fixture");

        assert!(matches!(
            classify_auth_profile_evidence(&profile, "openai", "default"),
            AuthTestOutcome::Fail { ref error, .. }
                if error == "Profile metadata is invalid or unavailable"
        ));
    }

    #[test]
    fn auth_timeout_conversion_is_checked_and_finite() {
        assert_eq!(auth_browser_timeout_ms(0), None);
        assert_eq!(auth_browser_timeout_ms(1), Some(1_000));
        assert_eq!(
            auth_browser_timeout_ms(AUTH_BROWSER_TIMEOUT_MAX_SECS),
            Some(1_800_000)
        );
        assert_eq!(
            auth_browser_timeout_ms(AUTH_BROWSER_TIMEOUT_MAX_SECS + 1),
            None
        );
        assert_eq!(auth_browser_timeout_ms(u64::MAX), None);
    }

    #[test]
    fn auth_status_report_exposes_incomplete_scan_and_live_auth_nonclaim() {
        let report = AuthStatusReport {
            profiles: Vec::new(),
            scan: AuthStatusScan {
                scope: "all_profiles",
                entries_examined: 4096,
                metadata_bytes_examined: 1024,
                unclassified_entries: 2,
                truncated: true,
                complete: false,
            },
            live_auth_verified: false,
        };
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains(r#""truncated":true"#));
        assert!(json.contains(r#""complete":false"#));
        assert!(json.contains(r#""live_auth_verified":false"#));
    }
}
