//! End-to-end verification that `ft watch` daemonizes by default (GH#180),
//! detaches from the launcher session/process group, records logs securely,
//! rejects duplicate instances, and stops cleanly via `ft stop`.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use frankenterm_core::lock::{LockStatus, check_running};

struct DaemonCleanupGuard {
    workspace: PathBuf,
    lock_path: PathBuf,
    daemon_pid: Option<u32>,
}

impl DaemonCleanupGuard {
    fn new(workspace: &Path) -> Self {
        Self {
            workspace: workspace.to_path_buf(),
            lock_path: workspace.join(".ft").join("watch.lock"),
            daemon_pid: None,
        }
    }

    fn record_pid(&mut self, pid: u32) {
        self.daemon_pid = Some(pid);
    }

    fn clear_pid(&mut self) {
        self.daemon_pid = None;
    }
}

impl Drop for DaemonCleanupGuard {
    fn drop(&mut self) {
        let Some(pid) = self.daemon_pid else {
            return;
        };

        // First try cooperative stop via `ft stop`.
        let _ = ft_command(&self.workspace)
            .args(["stop", "--timeout", "5"])
            .output();

        // Only if our exact recorded PID still holds the workspace lock, fall
        // back to signaling that exact PID so no test can leak a daemon.
        if let LockStatus::HeldKnown(meta) = check_running(&self.lock_path)
            && meta.pid == pid
        {
            let _ = frankenterm_core::runtime_async::process::send_signal_to_pid(
                i64::from(pid),
                "TERM",
            );
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if matches!(check_running(&self.lock_path), LockStatus::Free) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn short_workspace_tempdir() -> tempfile::TempDir {
    // Keep Unix IPC socket path `<ws>/.ft/ipc.sock` well under the 104-byte
    // macOS SUN_LEN ceiling.
    #[cfg(unix)]
    if let Ok(dir) = tempfile::Builder::new().prefix("ftw").tempdir_in("/tmp") {
        return dir;
    }
    tempfile::Builder::new()
        .prefix("ftw")
        .tempdir()
        .expect("create watch daemonize test tempdir")
}

fn ft_command(workspace: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ft"));
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", workspace)
        .env("XDG_RUNTIME_DIR", workspace)
        .env("FRANKENTERM_UNIX_SOCKET", workspace.join("no-mux.sock"))
        .env("WEZTERM_UNIX_SOCKET", workspace.join("no-mux.sock"))
        .env("FT_WEZTERM_CLI", workspace.join("no-wezterm"))
        .env("RUST_LOG", "info")
        .current_dir(workspace)
        .arg("--workspace")
        .arg(workspace);
    cmd
}

fn parse_started_pid(stdout: &str) -> u32 {
    let marker = "Watcher daemon started (pid ";
    let rest = stdout
        .split_once(marker)
        .unwrap_or_else(|| panic!("expected `{marker}` in stdout:\n{stdout}"))
        .1;
    let pid_str = rest
        .split_once(')')
        .unwrap_or_else(|| panic!("expected closing `)` after pid in stdout:\n{stdout}"))
        .0;
    pid_str
        .parse::<u32>()
        .unwrap_or_else(|err| panic!("failed to parse daemon pid `{pid_str}`: {err}"))
}

fn format_output(output: &Output) -> String {
    format!(
        "status={:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[cfg(unix)]
fn ps_pid_pgid_sid(pid: u32) -> Vec<u32> {
    let mut fields = vec!["-o", "pid=", "-o", "pgid="];
    if cfg!(target_os = "linux") {
        fields.extend(["-o", "sid="]);
    }
    let output = Command::new("ps")
        .args(&fields)
        .arg("-p")
        .arg(pid.to_string())
        .output()
        .expect("run ps on daemon pid");
    assert!(
        output.status.success(),
        "ps failed for pid {pid}: {}",
        format_output(&output)
    );
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .map(|token| token.parse::<u32>().expect("numeric ps field"))
        .collect()
}

#[cfg(unix)]
#[test]
fn ft_watch_daemonizes_by_default_detaches_and_stops_cleanly() {
    use std::os::unix::fs::PermissionsExt as _;

    let workspace = short_workspace_tempdir();
    let ws = workspace.path();
    let lock_path = ws.join(".ft").join("watch.lock");
    let log_path = ws.join(".ft").join("logs").join("ft-watch.log");
    let mut guard = DaemonCleanupGuard::new(ws);

    // 1. Default `ft watch` (no --foreground) must return promptly with exit 0.
    let started_at = Instant::now();
    let watch_output = ft_command(ws)
        .args(["watch", "--no-patterns"])
        .output()
        .expect("spawn ft watch");
    assert!(
        watch_output.status.success(),
        "ft watch failed to daemonize:\n{}",
        format_output(&watch_output)
    );
    assert!(
        started_at.elapsed() < Duration::from_secs(15),
        "ft watch took too long to return: {:?}",
        started_at.elapsed()
    );

    let stdout = String::from_utf8_lossy(&watch_output.stdout);
    let daemon_pid = parse_started_pid(&stdout);
    guard.record_pid(daemon_pid);
    assert!(
        stdout.contains("Log file:"),
        "expected log file path in stdout:\n{stdout}"
    );

    // 2. Single-instance lock must be held by the spawned daemon PID.
    match check_running(&lock_path) {
        LockStatus::HeldKnown(meta) => {
            assert_eq!(
                meta.pid, daemon_pid,
                "watcher lock PID should match reported daemon PID"
            );
        }
        other => panic!("expected HeldKnown watcher lock, got {other:?}"),
    }

    // 3. Daemon must have detached into its own process group (and session on Linux).
    let launcher_ids = ps_pid_pgid_sid(std::process::id());
    let daemon_ids = ps_pid_pgid_sid(daemon_pid);
    assert_eq!(daemon_ids[0], daemon_pid, "ps pid mismatch: {daemon_ids:?}");
    assert_eq!(
        daemon_ids[1], daemon_pid,
        "daemon must lead its own process group: {daemon_ids:?}"
    );
    assert_ne!(
        daemon_ids[1], launcher_ids[1],
        "daemon must leave the launcher's process group: daemon={daemon_ids:?} launcher={launcher_ids:?}"
    );
    if cfg!(target_os = "linux") {
        assert_eq!(
            daemon_ids[2], daemon_pid,
            "daemon must lead its own session on Linux: {daemon_ids:?}"
        );
        assert_ne!(
            daemon_ids[2], launcher_ids[2],
            "daemon must leave the launcher's session on Linux: daemon={daemon_ids:?} launcher={launcher_ids:?}"
        );
    }

    // 4. Daemon log file must exist with owner-only 0600 permissions and contain startup output.
    let log_meta = std::fs::metadata(&log_path)
        .unwrap_or_else(|err| panic!("expected daemon log file {}: {err}", log_path.display()));
    assert_eq!(
        log_meta.permissions().mode() & 0o777,
        0o600,
        "daemon log file must have 0600 permissions"
    );
    let log_contents = std::fs::read_to_string(&log_path).unwrap_or_else(|err| {
        panic!(
            "failed to read daemon log file {}: {err}",
            log_path.display()
        )
    });
    assert!(
        log_contents.contains("Watcher starting with resolved paths"),
        "expected watcher startup trace in {}:\n{log_contents}",
        log_path.display()
    );
    assert!(
        log_contents.contains("daemon"),
        "expected daemon mode marker in {}:\n{log_contents}",
        log_path.display()
    );

    // 5. A second `ft watch` must fail fast because a watcher is already running.
    let dup_output = ft_command(ws)
        .args(["watch", "--no-patterns"])
        .output()
        .expect("spawn duplicate ft watch");
    assert!(
        !dup_output.status.success(),
        "duplicate ft watch unexpectedly succeeded:\n{}",
        format_output(&dup_output)
    );
    let dup_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&dup_output.stdout),
        String::from_utf8_lossy(&dup_output.stderr)
    );
    assert!(
        dup_combined.contains("Another watcher is already running"),
        "expected already-running diagnostic:\n{dup_combined}"
    );

    // 6. `ft stop` must cleanly shut down the backgrounded watcher and free the lock.
    let stop_output = ft_command(ws)
        .args(["stop", "--timeout", "10"])
        .output()
        .expect("run ft stop");
    assert!(
        stop_output.status.success(),
        "ft stop failed against daemonized watcher:\n{}",
        format_output(&stop_output)
    );
    let stop_stdout = String::from_utf8_lossy(&stop_output.stdout);
    assert!(
        stop_stdout.contains("Watcher stopped gracefully"),
        "expected graceful stop output:\n{stop_stdout}"
    );
    assert!(
        matches!(check_running(&lock_path), LockStatus::Free),
        "watcher lock must be Free after ft stop"
    );
    guard.clear_pid();
}

#[cfg(unix)]
#[test]
fn ft_watch_daemonize_rejects_invalid_config_without_spawning_daemon() {
    let workspace = short_workspace_tempdir();
    let ws = workspace.path();
    let lock_path = ws.join(".ft").join("watch.lock");
    let bad_config = ws.join("bad-ft.toml");
    std::fs::write(
        &bad_config,
        "[storage]\nretention_days = 0\n\n[notifications]\nenabled = true\n[[notifications.webhooks]]\nname = \"bad\"\nurl = \"not-a-url\"\n",
    )
    .expect("write invalid config");

    let output = ft_command(ws)
        .arg("--config")
        .arg(&bad_config)
        .args(["watch", "--no-patterns"])
        .output()
        .expect("spawn ft watch with invalid config");
    assert!(
        !output.status.success(),
        "ft watch should fail with invalid notification config:\n{}",
        format_output(&output)
    );
    assert!(
        matches!(check_running(&lock_path), LockStatus::Free),
        "failed ft watch must not leave a running watcher holding the lock"
    );
}

#[cfg(unix)]
#[test]
fn ft_watch_help_hides_internal_daemon_child_flag() {
    let workspace = short_workspace_tempdir();
    let output = ft_command(workspace.path())
        .args(["watch", "--help"])
        .output()
        .expect("run ft watch --help");
    assert!(
        output.status.success(),
        "ft watch --help failed:\n{}",
        format_output(&output)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("--foreground"),
        "expected --foreground in ft watch --help:\n{stdout}"
    );
    assert!(
        !stdout.contains("--internal-daemon-child"),
        "internal daemon flag must remain hidden from ft watch --help:\n{stdout}"
    );
}
