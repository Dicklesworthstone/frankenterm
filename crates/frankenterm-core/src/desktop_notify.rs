//! Desktop notification delivery via native OS notification tools.
//!
//! Delivers event notifications as native desktop alerts on macOS
//! (osascript), Linux (notify-send), and Windows (PowerShell toast).
//!
//! # Platform detection
//!
//! The notifier auto-detects the platform at construction time and
//! selects the appropriate command. If the tool is not available, the
//! notifier returns a graceful fallback error instead of panicking.

use std::process::Output;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::event_templates::RenderedEvent;
use crate::notifications::{
    NotificationDelivery, NotificationFuture, NotificationPayload, NotificationSender,
};
use crate::patterns::Detection;
use crate::runtime_async::process::{Command, CommandCancellation};

const DESKTOP_NOTIFICATION_APP_NAME: &str = "FrankenTerm";

/// A notification command waits on the platform notification service:
/// notify-send on D-Bus, PowerShell start-up for a Windows toast. One that
/// never returns must not hold back its caller or, in the notification
/// pipeline, the other channels. Past this deadline the process group is
/// terminated and the delivery reports the timeout.
const DESKTOP_NOTIFY_TIMEOUT: Duration = Duration::from_secs(10);

// ============================================================================
// Urgency mapping
// ============================================================================

/// Urgency level for desktop notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Urgency {
    Low,
    Normal,
    Critical,
}

impl std::fmt::Display for Urgency {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Low => write!(f, "low"),
            Self::Normal => write!(f, "normal"),
            Self::Critical => write!(f, "critical"),
        }
    }
}

/// Map a detection's severity to a desktop notification urgency.
#[must_use]
pub fn severity_to_urgency(severity: crate::patterns::Severity) -> Urgency {
    match severity {
        crate::patterns::Severity::Info => Urgency::Low,
        crate::patterns::Severity::Warning => Urgency::Normal,
        crate::patterns::Severity::Critical => Urgency::Critical,
    }
}

fn urgency_from_str(severity: &str) -> Urgency {
    match severity {
        "critical" => Urgency::Critical,
        "warning" => Urgency::Normal,
        _ => Urgency::Low,
    }
}

// ============================================================================
// Platform backend
// ============================================================================

/// Which platform notification backend to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifyBackend {
    /// macOS: uses `osascript` for native Notification Center.
    MacOs,
    /// Linux: uses `notify-send` (libnotify).
    Linux,
    /// Windows: uses PowerShell toast notifications.
    Windows,
    /// No suitable backend found — notifications will be no-ops.
    None,
}

impl NotifyBackend {
    /// Auto-detect the backend for the current platform.
    #[must_use]
    pub fn detect() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "linux") {
            Self::Linux
        } else {
            Self::None
        }
    }
}

impl std::fmt::Display for NotifyBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MacOs => write!(f, "macos (osascript)"),
            Self::Linux => write!(f, "linux (notify-send)"),
            Self::Windows => write!(f, "windows (powershell)"),
            Self::None => write!(f, "none"),
        }
    }
}

// ============================================================================
// Desktop notification config
// ============================================================================

/// Desktop notification configuration.
///
/// ```toml
/// [notifications.desktop]
/// enabled = true
/// sound = false
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DesktopNotifyConfig {
    /// Enable desktop notifications.
    pub enabled: bool,

    /// Play a sound with the notification (platform-dependent).
    pub sound: bool,
}

fn desktop_routing_fingerprint(
    backend: NotifyBackend,
    config: &DesktopNotifyConfig,
    environment: &[(&str, Option<std::ffi::OsString>)],
) -> Option<String> {
    // Preserve non-Unicode environment values without lossy conversion: two
    // different desktop bus addresses must not acquire the same route key.
    let environment: Vec<_> = environment
        .iter()
        .map(|(name, value)| (*name, value.as_ref().map(|value| value.as_encoded_bytes())))
        .collect();
    let encoded = serde_json::to_vec(&(
        "frankenterm.notifications.desktop.route.v1",
        backend,
        config,
        environment,
    ))
    .ok()?;
    Some(hex::encode(Sha256::digest(encoded)))
}

// ============================================================================
// Notification command builder
// ============================================================================

/// A platform-specific notification command ready for execution.
#[derive(Debug, Clone)]
pub struct NotifyCommand {
    /// The program to run.
    pub program: String,
    /// Command-line arguments.
    pub args: Vec<String>,
}

/// Build the notification command for the given backend.
///
/// Returns `None` if the backend is `None` (no suitable tool).
#[must_use]
pub fn build_command(
    backend: NotifyBackend,
    title: &str,
    body: &str,
    urgency: Urgency,
    sound: bool,
) -> Option<NotifyCommand> {
    match backend {
        NotifyBackend::MacOs => Some(build_macos_command(title, body, sound)),
        NotifyBackend::Linux => Some(build_linux_command(title, body, urgency)),
        NotifyBackend::Windows => Some(build_windows_command(title, body)),
        NotifyBackend::None => None,
    }
}

fn notify_process(cmd: &NotifyCommand) -> Command {
    let mut command = Command::new(&cmd.program);
    command.args(&cmd.args).kill_on_drop(true);
    command
}

/// Run a notification command on the blocking pool, never on the executor,
/// under the caller's Cx and a deadline the process supervisor owns.
async fn run_notify_command(
    cx: &crate::cx::Cx,
    cmd: &NotifyCommand,
    timeout: Duration,
) -> std::io::Result<Output> {
    notify_process(cmd)
        .output_with_cx_timeout(cx, timeout)
        .await
}

/// Run a notification command from synchronous code under the same deadline.
fn run_notify_command_blocking(cmd: &NotifyCommand) -> std::io::Result<Output> {
    notify_process(cmd)
        .output_blocking_with_cancellation(DESKTOP_NOTIFY_TIMEOUT, &CommandCancellation::new())
}

/// `None` when the command reported success, otherwise the delivery error.
fn notify_command_error(result: &std::io::Result<Output>) -> Option<String> {
    match result {
        Ok(output) if output.status.success() => None,
        Ok(output) => Some(format!(
            "exit {}: {}",
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stderr).trim()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Some(format!("command not found: {error}"))
        }
        Err(error) => Some(format!("notification command failed: {error}")),
    }
}

fn build_macos_command(title: &str, body: &str, sound: bool) -> NotifyCommand {
    // osascript -e 'display notification "body" with title "title" [sound name "default"]'
    let sound_clause = if sound { " sound name \"default\"" } else { "" };
    let script = format!(
        "display notification \"{}\" with title \"{}\"{}",
        escape_applescript(body),
        escape_applescript(title),
        sound_clause
    );
    NotifyCommand {
        program: "osascript".to_string(),
        args: vec!["-e".to_string(), script],
    }
}

fn build_linux_command(title: &str, body: &str, urgency: Urgency) -> NotifyCommand {
    let urgency_str = match urgency {
        Urgency::Low => "low",
        Urgency::Normal => "normal",
        Urgency::Critical => "critical",
    };
    NotifyCommand {
        program: "notify-send".to_string(),
        args: vec![
            title.to_string(),
            body.to_string(),
            format!("--urgency={urgency_str}"),
            format!("--app-name={DESKTOP_NOTIFICATION_APP_NAME}"),
        ],
    }
}

fn build_windows_command(title: &str, body: &str) -> NotifyCommand {
    let script = format!(
        "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null; \
         $xml = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02); \
         $text = $xml.GetElementsByTagName('text'); \
         $text.Item(0).AppendChild($xml.CreateTextNode('{title}')) | Out-Null; \
         $text.Item(1).AppendChild($xml.CreateTextNode('{body}')) | Out-Null; \
         $toast = [Windows.UI.Notifications.ToastNotification]::new($xml); \
         [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('{app_name}').Show($toast)",
        title = escape_powershell(title),
        body = escape_powershell(body),
        app_name = escape_powershell(DESKTOP_NOTIFICATION_APP_NAME)
    );
    NotifyCommand {
        program: "powershell".to_string(),
        args: vec!["-Command".to_string(), script],
    }
}

/// Escape characters for AppleScript string literals.
fn escape_applescript(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Escape characters for PowerShell string interpolation.
fn escape_powershell(s: &str) -> String {
    s.replace('\'', "''")
}

// ============================================================================
// Desktop notifier
// ============================================================================

/// Result of a desktop notification attempt.
#[derive(Debug, Clone, Serialize)]
pub struct DesktopDeliveryResult {
    /// Backend used.
    pub backend: String,
    /// Whether the notification was sent successfully.
    pub success: bool,
    /// Error message (if failed).
    pub error: Option<String>,
}

/// Desktop notification sender.
///
/// Builds and executes platform-specific notification commands.
#[derive(Debug, Clone)]
pub struct DesktopNotifier {
    backend: NotifyBackend,
    config: DesktopNotifyConfig,
}

impl DesktopNotifier {
    /// Create a notifier with auto-detected backend.
    #[must_use]
    pub fn new(config: DesktopNotifyConfig) -> Self {
        Self {
            backend: NotifyBackend::detect(),
            config,
        }
    }

    /// Create a notifier with a specific backend (useful for testing).
    #[must_use]
    pub fn with_backend(backend: NotifyBackend, config: DesktopNotifyConfig) -> Self {
        Self { backend, config }
    }

    /// The detected (or configured) backend.
    #[must_use]
    pub fn backend(&self) -> NotifyBackend {
        self.backend
    }

    /// Whether desktop notifications are enabled and a backend is available.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.config.enabled && self.backend != NotifyBackend::None
    }

    /// Send a desktop notification for a detection event.
    ///
    /// Returns `Ok(result)` with delivery info, or `Err` if command
    /// building failed (e.g., no backend).
    pub fn notify(
        &self,
        detection: &Detection,
        pane_id: u64,
        rendered: &RenderedEvent,
        suppressed_since_last: u64,
    ) -> DesktopDeliveryResult {
        if !self.config.enabled {
            return DesktopDeliveryResult {
                backend: self.backend.to_string(),
                success: false,
                error: Some("desktop notifications disabled".to_string()),
            };
        }

        let payload = NotificationPayload::from_detection(
            detection,
            pane_id,
            rendered,
            suppressed_since_last,
        );
        let urgency = severity_to_urgency(detection.severity);

        let title = format!("{DESKTOP_NOTIFICATION_APP_NAME}: {}", payload.summary);
        let mut body = format!(
            "[{}] {} (pane {})",
            payload.severity, payload.event_type, payload.pane_id
        );
        if payload.suppressed_since_last > 0 {
            body.push_str(&format!(" (+{} suppressed)", payload.suppressed_since_last));
        }

        let Some(cmd) = build_command(self.backend, &title, &body, urgency, self.config.sound)
        else {
            return DesktopDeliveryResult {
                backend: self.backend.to_string(),
                success: false,
                error: Some("no notification backend available".to_string()),
            };
        };

        tracing::debug!(
            backend = %self.backend,
            program = %cmd.program,
            rule_id = %detection.rule_id,
            pane_id,
            "sending desktop notification"
        );

        let error = notify_command_error(&run_notify_command_blocking(&cmd));
        match &error {
            None => tracing::info!(
                backend = %self.backend,
                rule_id = %detection.rule_id,
                "desktop notification sent"
            ),
            Some(error) => tracing::warn!(
                backend = %self.backend,
                error = %error,
                "desktop notification failed"
            ),
        }
        DesktopDeliveryResult {
            backend: self.backend.to_string(),
            success: error.is_none(),
            error,
        }
    }

    /// Send a desktop notification with a custom title/body.
    pub fn notify_message(
        &self,
        title: &str,
        body: &str,
        urgency: Urgency,
    ) -> DesktopDeliveryResult {
        if !self.config.enabled {
            return DesktopDeliveryResult {
                backend: self.backend.to_string(),
                success: false,
                error: Some("desktop notifications disabled".to_string()),
            };
        }

        let Some(cmd) = build_command(self.backend, title, body, urgency, self.config.sound) else {
            return DesktopDeliveryResult {
                backend: self.backend.to_string(),
                success: false,
                error: Some("no notification backend available".to_string()),
            };
        };

        tracing::debug!(
            backend = %self.backend,
            program = %cmd.program,
            "sending desktop notification"
        );

        let error = notify_command_error(&run_notify_command_blocking(&cmd));
        DesktopDeliveryResult {
            backend: self.backend.to_string(),
            success: error.is_none(),
            error,
        }
    }

    async fn deliver(
        &self,
        cx: &crate::cx::Cx,
        payload: &NotificationPayload,
    ) -> NotificationDelivery {
        let failed = |error: String| NotificationDelivery {
            sender: self.name().to_string(),
            success: false,
            rate_limited: false,
            error: Some(error),
            records: Vec::new(),
        };
        if !self.config.enabled {
            return failed("desktop notifications disabled".to_string());
        }
        if cx.is_cancel_requested() {
            return failed("cancelled before desktop notification dispatch".to_string());
        }

        let urgency = urgency_from_str(&payload.severity);
        let title = format!("{DESKTOP_NOTIFICATION_APP_NAME}: {}", payload.summary);
        let mut body = format!(
            "[{}] {} (pane {})",
            payload.severity, payload.event_type, payload.pane_id
        );
        if payload.suppressed_since_last > 0 {
            body.push_str(&format!(" (+{} suppressed)", payload.suppressed_since_last));
        }

        let Some(cmd) = build_command(self.backend, &title, &body, urgency, self.config.sound)
        else {
            return failed("no notification backend available".to_string());
        };

        tracing::debug!(
            backend = %self.backend,
            program = %cmd.program,
            "sending desktop notification"
        );

        let result = run_notify_command(cx, &cmd, DESKTOP_NOTIFY_TIMEOUT).await;
        match notify_command_error(&result) {
            None => {
                tracing::info!(backend = %self.backend, "desktop notification sent");
                NotificationDelivery {
                    sender: self.name().to_string(),
                    success: true,
                    rate_limited: false,
                    error: None,
                    records: Vec::new(),
                }
            }
            Some(error) => {
                tracing::warn!(backend = %self.backend, error = %error, "desktop notification failed");
                failed(error)
            }
        }
    }
}

impl NotificationSender for DesktopNotifier {
    fn name(&self) -> &'static str {
        "desktop"
    }

    fn routing_fingerprint(&self) -> Option<String> {
        // Native tools inherit desktop selection from the process environment.
        // Bind the available session, bus and display values so changes cannot
        // inherit the preceding destination's backlog. Expose only their digest.
        let environment = [
            "DBUS_SESSION_BUS_ADDRESS",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XDG_RUNTIME_DIR",
            "XDG_SESSION_ID",
            "SESSIONNAME",
            "USER",
            "USERNAME",
            "HOSTNAME",
            "COMPUTERNAME",
        ]
        .map(|name| (name, std::env::var_os(name)));
        desktop_routing_fingerprint(self.backend, &self.config, &environment)
    }

    fn send<'a>(&'a self, payload: &'a NotificationPayload) -> NotificationFuture<'a> {
        Box::pin(async move {
            let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
            self.deliver(&cx, payload).await
        })
    }

    /// The command runs on the blocking pool, so a notification service that
    /// never answers holds back neither the executor nor the other channels.
    /// A cancelled `cx` refuses the spawn; cancellation or the notification
    /// deadline mid-flight terminates and reaps the process group.
    fn send_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        payload: &'a NotificationPayload,
    ) -> NotificationFuture<'a> {
        Box::pin(self.deliver(cx, payload))
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patterns::{AgentType, Severity};

    #[test]
    fn desktop_routing_fingerprint_binds_backend_config_and_session() {
        let config = DesktopNotifyConfig {
            enabled: true,
            sound: false,
        };
        let environment = [(
            "DBUS_SESSION_BUS_ADDRESS",
            Some(std::ffi::OsString::from("unix:path=/private/session-bus")),
        )];
        let expected = desktop_routing_fingerprint(NotifyBackend::Linux, &config, &environment)
            .expect("desktop supports durable routing");
        assert_eq!(expected.len(), 64);
        assert!(expected.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(!expected.contains("private"));
        assert_eq!(
            desktop_routing_fingerprint(NotifyBackend::Linux, &config, &environment),
            Some(expected.clone()),
        );
        assert_ne!(
            desktop_routing_fingerprint(NotifyBackend::MacOs, &config, &environment),
            Some(expected.clone()),
        );
        assert_ne!(
            desktop_routing_fingerprint(
                NotifyBackend::Linux,
                &DesktopNotifyConfig {
                    sound: true,
                    ..config.clone()
                },
                &environment,
            ),
            Some(expected.clone()),
        );
        assert_ne!(
            desktop_routing_fingerprint(
                NotifyBackend::Linux,
                &config,
                &[(
                    "DBUS_SESSION_BUS_ADDRESS",
                    Some(std::ffi::OsString::from("unix:path=/different/session-bus")),
                )],
            ),
            Some(expected),
        );
    }

    #[test]
    fn desktop_routing_fingerprint_distinguishes_missing_and_empty_destinations() {
        let config = DesktopNotifyConfig::default();
        assert_ne!(
            desktop_routing_fingerprint(NotifyBackend::Linux, &config, &[("DISPLAY", None)]),
            desktop_routing_fingerprint(
                NotifyBackend::Linux,
                &config,
                &[("DISPLAY", Some(std::ffi::OsString::new()))],
            ),
        );
    }

    #[cfg(unix)]
    #[test]
    fn desktop_routing_fingerprint_preserves_non_unicode_destination_bytes() {
        use std::os::unix::ffi::OsStringExt;

        let config = DesktopNotifyConfig::default();
        let first = [("DISPLAY", Some(std::ffi::OsString::from_vec(vec![0xff])))];
        let second = [("DISPLAY", Some(std::ffi::OsString::from_vec(vec![0xfe])))];
        assert_ne!(
            desktop_routing_fingerprint(NotifyBackend::Linux, &config, &first),
            desktop_routing_fingerprint(NotifyBackend::Linux, &config, &second),
        );
    }

    fn test_detection() -> Detection {
        Detection {
            rule_id: "core.codex:usage_reached".to_string(),
            agent_type: AgentType::Codex,
            event_type: "usage_reached".to_string(),
            severity: Severity::Warning,
            confidence: 0.95,
            extracted: serde_json::json!({}),
            matched_text: "Rate limit exceeded".to_string(),
            span: (0, 19),
        }
    }

    fn test_rendered() -> RenderedEvent {
        RenderedEvent {
            summary: "Codex hit usage limit on Pane 3".to_string(),
            description: "The Codex CLI reported a usage limit.".to_string(),
            suggestions: Vec::new(),
            severity: Severity::Warning,
        }
    }

    // ---- Urgency mapping ----

    #[test]
    fn severity_maps_to_correct_urgency() {
        assert_eq!(severity_to_urgency(Severity::Info), Urgency::Low);
        assert_eq!(severity_to_urgency(Severity::Warning), Urgency::Normal);
        assert_eq!(severity_to_urgency(Severity::Critical), Urgency::Critical);
    }

    // ---- Backend detection ----

    #[test]
    fn backend_detect_returns_platform() {
        let backend = NotifyBackend::detect();
        // On Linux CI, should be Linux; on macOS, MacOs
        assert_ne!(backend, NotifyBackend::None);
    }

    #[test]
    fn backend_display() {
        assert_eq!(format!("{}", NotifyBackend::MacOs), "macos (osascript)");
        assert_eq!(format!("{}", NotifyBackend::Linux), "linux (notify-send)");
        assert_eq!(
            format!("{}", NotifyBackend::Windows),
            "windows (powershell)"
        );
        assert_eq!(format!("{}", NotifyBackend::None), "none");
    }

    // ---- Command building ----

    #[test]
    fn build_macos_command_structure() {
        let cmd = build_command(
            NotifyBackend::MacOs,
            "FrankenTerm: test",
            "Event body",
            Urgency::Normal,
            false,
        )
        .unwrap();

        assert_eq!(cmd.program, "osascript");
        assert_eq!(cmd.args.len(), 2);
        assert_eq!(cmd.args[0], "-e");
        assert!(cmd.args[1].contains("display notification"));
        assert!(cmd.args[1].contains("Event body"));
        assert!(cmd.args[1].contains("FrankenTerm: test"));
        assert!(!cmd.args[1].contains("sound name"));
    }

    #[test]
    fn build_macos_command_with_sound() {
        let cmd = build_command(
            NotifyBackend::MacOs,
            "FrankenTerm: test",
            "body",
            Urgency::Normal,
            true,
        )
        .unwrap();
        assert!(cmd.args[1].contains("sound name \"default\""));
    }

    #[test]
    fn build_linux_command_structure() {
        let cmd = build_command(
            NotifyBackend::Linux,
            "FrankenTerm: test",
            "Event body",
            Urgency::Critical,
            false,
        )
        .unwrap();

        assert_eq!(cmd.program, "notify-send");
        assert!(cmd.args.contains(&"FrankenTerm: test".to_string()));
        assert!(cmd.args.contains(&"Event body".to_string()));
        assert!(cmd.args.contains(&"--urgency=critical".to_string()));
        assert!(cmd.args.contains(&"--app-name=FrankenTerm".to_string()));
    }

    #[test]
    fn build_linux_urgency_levels() {
        let low = build_command(NotifyBackend::Linux, "t", "b", Urgency::Low, false).unwrap();
        assert!(low.args.contains(&"--urgency=low".to_string()));

        let normal = build_command(NotifyBackend::Linux, "t", "b", Urgency::Normal, false).unwrap();
        assert!(normal.args.contains(&"--urgency=normal".to_string()));

        let crit = build_command(NotifyBackend::Linux, "t", "b", Urgency::Critical, false).unwrap();
        assert!(crit.args.contains(&"--urgency=critical".to_string()));
    }

    #[test]
    fn build_windows_command_structure() {
        let cmd = build_command(
            NotifyBackend::Windows,
            "FrankenTerm: test",
            "Event body",
            Urgency::Normal,
            false,
        )
        .unwrap();

        assert_eq!(cmd.program, "powershell");
        assert_eq!(cmd.args[0], "-Command");
        assert!(cmd.args[1].contains("ToastNotification"));
        assert!(cmd.args[1].contains("FrankenTerm: test"));
        assert!(cmd.args[1].contains("Event body"));
        assert!(cmd.args[1].contains("CreateToastNotifier('FrankenTerm')"));
    }

    #[test]
    fn build_none_backend_returns_none() {
        let cmd = build_command(NotifyBackend::None, "t", "b", Urgency::Normal, false);
        assert!(cmd.is_none());
    }

    // ---- Escaping ----

    #[test]
    fn escape_applescript_quotes() {
        assert_eq!(escape_applescript(r#"say "hello""#), r#"say \"hello\""#);
        assert_eq!(escape_applescript(r"back\slash"), r"back\\slash");
    }

    #[test]
    fn escape_powershell_quotes() {
        assert_eq!(escape_powershell("it's"), "it''s");
    }

    // ---- Config ----

    #[test]
    fn config_defaults() {
        let c = DesktopNotifyConfig::default();
        assert!(!c.enabled); // disabled by default
        assert!(!c.sound);
    }

    #[test]
    fn config_toml_roundtrip() {
        let toml_str = r"
enabled = true
sound = true
";
        let c: DesktopNotifyConfig = toml::from_str(toml_str).expect("parse");
        assert!(c.enabled);
        assert!(c.sound);
    }

    fn run_notify_test<F>(future: F)
    where
        F: std::future::Future<Output = ()>,
    {
        use crate::runtime_async::CompatRuntime;
        let runtime = crate::runtime_async::RuntimeBuilder::current_thread()
            .enable_all()
            .build()
            .expect("desktop notification test runtime");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(future);
        }));
        crate::runtime_async::test_support::finish_test_runtime(runtime, result);
    }

    // ---- Command execution ----

    /// A notification service that never answers (notify-send with no
    /// notification daemon on D-Bus) must not freeze the executor: the
    /// pipeline delivers every channel concurrently on it. Past the deadline
    /// the command is killed and reported as timed out.
    #[cfg(unix)]
    #[test]
    fn a_notification_command_that_never_exits_neither_blocks_the_executor_nor_outlives_its_deadline()
     {
        run_notify_test(async {
            let never_exits = NotifyCommand {
                program: "sleep".to_string(),
                args: vec!["30".to_string()],
            };
            let cx = crate::cx::for_request();
            let started = std::time::Instant::now();
            let mut timer_fired_at = None;
            let timer = async {
                crate::runtime_async::sleep(Duration::from_millis(50)).await;
                timer_fired_at = Some(started.elapsed());
            };
            let (result, ()) = futures::future::join(
                run_notify_command(&cx, &never_exits, Duration::from_millis(1_500)),
                timer,
            )
            .await;
            let settled_at = started.elapsed();

            let timer_fired_at = timer_fired_at.expect("the executor timer ran");
            assert!(
                timer_fired_at < Duration::from_millis(1_000),
                "the command blocked the executor for {timer_fired_at:?}"
            );
            assert!(
                settled_at < Duration::from_secs(10),
                "the deadline did not end the command: {settled_at:?}"
            );
            let error = result.as_ref().expect_err("a command that never exits");
            assert!(
                crate::runtime_async::process::CommandTimedOut::from_io_error(error).is_some(),
                "{error}"
            );
            let message = notify_command_error(&result).expect("a timeout is a failure");
            assert!(message.contains("timed out"), "{message}");
        });
    }

    #[test]
    fn a_missing_notification_program_reports_command_not_found() {
        let missing = NotifyCommand {
            program: "ft-desktop-notify-no-such-program".to_string(),
            args: Vec::new(),
        };
        let message = notify_command_error(&run_notify_command_blocking(&missing))
            .expect("a missing program is a failure");
        assert!(message.starts_with("command not found"), "{message}");
    }

    #[test]
    fn a_cancelled_caller_spawns_no_desktop_notification() {
        run_notify_test(async {
            let notifier = DesktopNotifier::with_backend(
                NotifyBackend::Linux,
                DesktopNotifyConfig {
                    enabled: true,
                    sound: false,
                },
            );
            let payload =
                NotificationPayload::from_detection(&test_detection(), 3, &test_rendered(), 0);
            let cx = crate::cx::for_request();
            cx.set_cancel_requested(true);
            let delivery = notifier.send_with_cx(&cx, &payload).await;
            assert!(!delivery.success);
            assert_eq!(
                delivery.error.as_deref(),
                Some("cancelled before desktop notification dispatch")
            );
        });
    }

    // ---- Notifier ----

    #[test]
    fn notifier_disabled_returns_error() {
        let notifier = DesktopNotifier::new(DesktopNotifyConfig::default());
        let result = notifier.notify(&test_detection(), 3, &test_rendered(), 0);
        assert!(!result.success);
        assert!(result.error.unwrap().contains("disabled"));
    }

    #[test]
    fn notifier_none_backend_returns_error() {
        let notifier = DesktopNotifier::with_backend(
            NotifyBackend::None,
            DesktopNotifyConfig {
                enabled: true,
                sound: false,
            },
        );
        let result = notifier.notify(&test_detection(), 3, &test_rendered(), 0);
        assert!(!result.success);
        assert!(result.error.unwrap().contains("no notification backend"));
    }

    #[test]
    fn notifier_is_available() {
        // Enabled + real backend → available
        let n1 = DesktopNotifier::with_backend(
            NotifyBackend::Linux,
            DesktopNotifyConfig {
                enabled: true,
                sound: false,
            },
        );
        assert!(n1.is_available());

        // Disabled → not available
        let n2 = DesktopNotifier::with_backend(
            NotifyBackend::Linux,
            DesktopNotifyConfig {
                enabled: false,
                sound: false,
            },
        );
        assert!(!n2.is_available());

        // None backend → not available
        let n3 = DesktopNotifier::with_backend(
            NotifyBackend::None,
            DesktopNotifyConfig {
                enabled: true,
                sound: false,
            },
        );
        assert!(!n3.is_available());
    }

    #[test]
    fn notifier_backend_accessor() {
        let n = DesktopNotifier::with_backend(NotifyBackend::Linux, DesktopNotifyConfig::default());
        assert_eq!(n.backend(), NotifyBackend::Linux);
    }

    #[test]
    fn urgency_display() {
        assert_eq!(format!("{}", Urgency::Low), "low");
        assert_eq!(format!("{}", Urgency::Normal), "normal");
        assert_eq!(format!("{}", Urgency::Critical), "critical");
    }

    #[test]
    fn delivery_result_serde() {
        let r = DesktopDeliveryResult {
            backend: "linux (notify-send)".to_string(),
            success: true,
            error: None,
        };
        let json = serde_json::to_string(&r).expect("serialize");
        assert!(json.contains("linux"));
        assert!(json.contains("true"));
    }

    // -----------------------------------------------------------------------
    // Batch 10 — TopazBay wa-1u90p.7.1
    // -----------------------------------------------------------------------

    // ---- urgency_from_str ----

    #[test]
    fn urgency_from_str_critical() {
        assert_eq!(urgency_from_str("critical"), Urgency::Critical);
    }

    #[test]
    fn urgency_from_str_warning() {
        assert_eq!(urgency_from_str("warning"), Urgency::Normal);
    }

    #[test]
    fn urgency_from_str_info_is_low() {
        assert_eq!(urgency_from_str("info"), Urgency::Low);
    }

    #[test]
    fn urgency_from_str_empty_is_low() {
        assert_eq!(urgency_from_str(""), Urgency::Low);
    }

    #[test]
    fn urgency_from_str_unknown_is_low() {
        assert_eq!(urgency_from_str("unknown"), Urgency::Low);
    }

    #[test]
    fn urgency_from_str_case_sensitive() {
        // "Critical" (capitalized) is not "critical" — falls to default
        assert_eq!(urgency_from_str("Critical"), Urgency::Low);
        assert_eq!(urgency_from_str("WARNING"), Urgency::Low);
    }

    // ---- escape_applescript edge cases ----

    #[test]
    fn escape_applescript_empty() {
        assert_eq!(escape_applescript(""), "");
    }

    #[test]
    fn escape_applescript_no_special_chars() {
        assert_eq!(escape_applescript("hello world"), "hello world");
    }

    #[test]
    fn escape_applescript_combined_backslash_and_quote() {
        assert_eq!(
            escape_applescript(r#"path \"to" file"#),
            r#"path \\\"to\" file"#
        );
    }

    #[test]
    fn escape_applescript_multiple_backslashes() {
        assert_eq!(escape_applescript(r"a\\b"), r"a\\\\b");
    }

    // ---- escape_powershell edge cases ----

    #[test]
    fn escape_powershell_empty() {
        assert_eq!(escape_powershell(""), "");
    }

    #[test]
    fn escape_powershell_no_quotes() {
        assert_eq!(escape_powershell("hello world"), "hello world");
    }

    #[test]
    fn escape_powershell_multiple_quotes() {
        assert_eq!(escape_powershell("it's a 'test'"), "it''s a ''test''");
    }

    #[test]
    fn escape_powershell_adjacent_quotes() {
        assert_eq!(escape_powershell("''"), "''''");
    }

    // ---- Urgency serde ----

    #[test]
    fn urgency_serde_roundtrip() {
        for urgency in [Urgency::Low, Urgency::Normal, Urgency::Critical] {
            let json = serde_json::to_string(&urgency).expect("serialize");
            let back: Urgency = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, urgency);
        }
    }

    #[test]
    fn urgency_serde_lowercase_values() {
        let low: Urgency = serde_json::from_str(r#""low""#).unwrap();
        assert_eq!(low, Urgency::Low);
        let normal: Urgency = serde_json::from_str(r#""normal""#).unwrap();
        assert_eq!(normal, Urgency::Normal);
        let critical: Urgency = serde_json::from_str(r#""critical""#).unwrap();
        assert_eq!(critical, Urgency::Critical);
    }

    #[test]
    fn urgency_copy_clone() {
        let u = Urgency::Critical;
        let u2 = u; // Copy
        let u3 = u;
        assert_eq!(u, u2);
        assert_eq!(u, u3);
    }

    // ---- NotifyBackend serde ----

    #[test]
    fn notify_backend_serde_roundtrip() {
        for backend in [
            NotifyBackend::MacOs,
            NotifyBackend::Linux,
            NotifyBackend::Windows,
            NotifyBackend::None,
        ] {
            let json = serde_json::to_string(&backend).expect("serialize");
            let back: NotifyBackend = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, backend);
        }
    }

    #[test]
    fn notify_backend_serde_snake_case_values() {
        let mac: NotifyBackend = serde_json::from_str(r#""mac_os""#).unwrap();
        assert_eq!(mac, NotifyBackend::MacOs);
        let none: NotifyBackend = serde_json::from_str(r#""none""#).unwrap();
        assert_eq!(none, NotifyBackend::None);
    }

    #[test]
    fn notify_backend_copy_clone() {
        let b = NotifyBackend::Linux;
        let b2 = b; // Copy
        let b3 = b;
        assert_eq!(b, b2);
        assert_eq!(b, b3);
    }

    // ---- DesktopNotifyConfig ----

    #[test]
    fn config_json_roundtrip() {
        let config = DesktopNotifyConfig {
            enabled: true,
            sound: true,
        };
        let json = serde_json::to_string(&config).expect("serialize");
        let back: DesktopNotifyConfig = serde_json::from_str(&json).expect("deserialize");
        assert!(back.enabled);
        assert!(back.sound);
    }

    #[test]
    fn config_debug() {
        let config = DesktopNotifyConfig::default();
        let debug = format!("{config:?}");
        assert!(debug.contains("DesktopNotifyConfig"));
        assert!(debug.contains("enabled"));
        assert!(debug.contains("sound"));
    }

    #[test]
    fn config_clone() {
        let config = DesktopNotifyConfig {
            enabled: true,
            sound: false,
        };
        let cloned = config.clone();
        assert!(cloned.enabled);
        assert!(!cloned.sound);
    }

    // ---- NotifyCommand ----

    #[test]
    fn notify_command_debug() {
        let cmd = NotifyCommand {
            program: "osascript".to_string(),
            args: vec!["-e".to_string(), "test".to_string()],
        };
        let debug = format!("{cmd:?}");
        assert!(debug.contains("NotifyCommand"));
        assert!(debug.contains("osascript"));
    }

    #[test]
    fn notify_command_clone() {
        let cmd = NotifyCommand {
            program: "notify-send".to_string(),
            args: vec!["title".to_string(), "body".to_string()],
        };
        let cloned = cmd.clone();
        assert_eq!(cloned.program, "notify-send");
        assert_eq!(cloned.args.len(), 2);
    }

    // ---- DesktopDeliveryResult ----

    #[test]
    fn delivery_result_debug() {
        let r = DesktopDeliveryResult {
            backend: "macos".to_string(),
            success: false,
            error: Some("test error".to_string()),
        };
        let debug = format!("{r:?}");
        assert!(debug.contains("DesktopDeliveryResult"));
        assert!(debug.contains("test error"));
    }

    #[test]
    fn delivery_result_clone() {
        let r = DesktopDeliveryResult {
            backend: "linux".to_string(),
            success: true,
            error: None,
        };
        let cloned = r.clone();
        assert_eq!(cloned.backend, "linux");
        assert!(cloned.success);
        assert!(cloned.error.is_none());
    }

    #[test]
    fn delivery_result_with_error_serializes() {
        let r = DesktopDeliveryResult {
            backend: "none".to_string(),
            success: false,
            error: Some("command not found".to_string()),
        };
        let json = serde_json::to_string(&r).expect("serialize");
        assert!(json.contains("command not found"));
        assert!(json.contains("false"));
    }

    // ---- build_command edge cases ----

    #[test]
    fn build_command_empty_title_and_body() {
        let cmd = build_command(NotifyBackend::Linux, "", "", Urgency::Low, false).unwrap();
        assert_eq!(cmd.program, "notify-send");
        assert!(cmd.args.contains(&String::new()));
    }

    #[test]
    fn build_command_special_chars_in_body_macos() {
        let cmd = build_command(
            NotifyBackend::MacOs,
            "title",
            r#"body with "quotes" and \backslash"#,
            Urgency::Normal,
            false,
        )
        .unwrap();
        // AppleScript escaping should handle quotes and backslashes
        assert!(cmd.args[1].contains("\\\""));
        assert!(cmd.args[1].contains("\\\\"));
    }

    #[test]
    fn build_command_special_chars_in_title_windows() {
        let cmd = build_command(
            NotifyBackend::Windows,
            "it's a test",
            "body",
            Urgency::Normal,
            false,
        )
        .unwrap();
        // PowerShell escaping should double the single quotes
        assert!(cmd.args[1].contains("it''s a test"));
    }

    // ---- DesktopNotifier ----

    #[test]
    fn notifier_with_backend_stores_backend() {
        let n = DesktopNotifier::with_backend(
            NotifyBackend::Windows,
            DesktopNotifyConfig {
                enabled: true,
                sound: true,
            },
        );
        assert_eq!(n.backend(), NotifyBackend::Windows);
        assert!(n.is_available());
    }

    #[test]
    fn notifier_notify_message_disabled() {
        let n = DesktopNotifier::with_backend(NotifyBackend::Linux, DesktopNotifyConfig::default());
        let result = n.notify_message("title", "body", Urgency::Normal);
        assert!(!result.success);
        assert!(result.error.unwrap().contains("disabled"));
    }

    #[test]
    fn notifier_notify_message_none_backend() {
        let n = DesktopNotifier::with_backend(
            NotifyBackend::None,
            DesktopNotifyConfig {
                enabled: true,
                sound: false,
            },
        );
        let result = n.notify_message("title", "body", Urgency::Critical);
        assert!(!result.success);
        assert!(result.error.unwrap().contains("no notification backend"));
    }

    #[test]
    fn notifier_debug() {
        let n = DesktopNotifier::with_backend(NotifyBackend::MacOs, DesktopNotifyConfig::default());
        let debug = format!("{n:?}");
        assert!(debug.contains("DesktopNotifier"));
        assert!(debug.contains("MacOs"));
    }

    #[test]
    fn notifier_clone() {
        let n = DesktopNotifier::with_backend(
            NotifyBackend::Linux,
            DesktopNotifyConfig {
                enabled: true,
                sound: true,
            },
        );
        let cloned = n.clone();
        assert_eq!(cloned.backend(), NotifyBackend::Linux);
        assert!(cloned.is_available());
    }

    #[test]
    fn notifier_name_is_desktop() {
        let n = DesktopNotifier::new(DesktopNotifyConfig::default());
        assert_eq!(n.name(), "desktop");
    }
}
