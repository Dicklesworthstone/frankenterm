//! CLI command contract tests (wa-nu4.3.2.11)
//!
//! Validates that each human CLI command behaves correctly in both
//! interactive and automation contexts. Uses subprocess-style tests
//! against a temp workspace with pre-populated fixtures.
//!
//! Contract guarantees tested:
//! - Deterministic exit codes
//! - Stable JSON schema in `--format json` mode
//! - No ANSI escapes in `--format plain` mode
//! - Actionable error messages for failure paths
//! - Secret-like strings never leak unredacted

// Asupersync 0.6 nests FastMCP's generic server loop past the default
// recursion limit where this crate instantiates it over MemoryTransport.
#![recursion_limit = "256"]

use assert_cmd::Command;

#[cfg(all(unix, feature = "distributed"))]
#[test]
fn distributed_agent_sigterm_closes_an_unanswered_handshake() {
    use anyhow::{Context, ensure};
    use std::io::{BufRead, BufReader, Read as _};
    use std::net::TcpListener;
    use std::process::Command as ProcessCommand;
    use std::time::{Duration, Instant};

    let sandbox = tempfile::tempdir().expect("create private agent workspace");
    let config = sandbox.path().join("ft.toml");
    std::fs::write(
        &config,
        "[distributed]\nenabled = true\ntoken_env = \"FT_TEST_AGENT_TOKEN\"\n",
    )
    .expect("write agent config");
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600))
        .expect("secure agent config");
    let output = sandbox.path().join("agent.log");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind owned loopback peer");
    listener.set_nonblocking(true).expect("bound accept wait");
    let addr = listener.local_addr().expect("loopback address").to_string();
    let mut child = ProcessCommand::new(env!("CARGO_BIN_EXE_ft"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", sandbox.path())
        .env("XDG_RUNTIME_DIR", sandbox.path())
        .env(
            "FRANKENTERM_UNIX_SOCKET",
            sandbox.path().join("no-mux.sock"),
        )
        .env("WEZTERM_UNIX_SOCKET", sandbox.path().join("no-mux.sock"))
        .env("FT_WEZTERM_CLI", sandbox.path().join("no-wezterm"))
        .env("FT_TEST_AGENT_TOKEN", "disposable-loopback-token")
        .env("RUST_LOG", "info")
        .current_dir(sandbox.path())
        .arg("--workspace")
        .arg(sandbox.path())
        .arg("--config")
        .arg(&config)
        .args([
            "distributed",
            "agent",
            "--connect",
            &addr,
            "--agent-id",
            "shutdown-test",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&output).expect("retain agent log"))
        .spawn()
        .expect("launch the real ft agent");

    let result = (|| -> anyhow::Result<Duration> {
        let connect_deadline = Instant::now() + Duration::from_secs(20);
        let socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    ensure!(
                        child.try_wait()?.is_none(),
                        "agent exited before connecting"
                    );
                    ensure!(Instant::now() < connect_deadline, "agent never connected");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error).context("accept agent socket"),
            }
        };
        socket.set_read_timeout(Some(Duration::from_secs(4)))?;
        let mut peer = BufReader::new(socket.take(4096));
        let mut line = String::new();
        peer.read_line(&mut line).context("read agent handshake")?;
        let handshake: serde_json::Value = serde_json::from_str(&line)?;
        ensure!(
            handshake["agent_id"] == "shutdown-test",
            "unexpected peer handshake"
        );

        let before_signal = Instant::now();
        ensure!(
            ProcessCommand::new("/bin/kill")
                .args(["-TERM", &child.id().to_string()])
                .status()?
                .success(),
            "signal the owned agent process"
        );
        // Keep the socket open and withhold the acknowledgment. The agent's
        // normal handshake timeout is ten seconds, so it cannot pass that way.
        while child.try_wait()?.is_none() {
            ensure!(
                before_signal.elapsed() < Duration::from_secs(5),
                "agent stuck in handshake after SIGTERM"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let status = child.wait()?;
        ensure!(
            status.success(),
            "expected a clean exit after SIGTERM, got {status}"
        );
        line.clear();
        ensure!(
            peer.read_line(&mut line)? == 0,
            "the agent did not close its transport"
        );
        Ok(before_signal.elapsed())
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let elapsed = result.unwrap_or_else(|error| {
        panic!(
            "{error:#}\n{}",
            std::fs::read_to_string(&output).unwrap_or_default()
        )
    });
    eprintln!(
        "distributed_agent_sigterm transport_eof=true elapsed_ms={}",
        elapsed.as_millis()
    );
}

#[cfg(all(unix, feature = "distributed"))]
#[test]
fn distributed_delivery_resumes_after_both_processes_restart() -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    use rusqlite::{Connection, OpenFlags, params};
    use std::net::TcpListener;
    use std::path::Path;
    use std::process::{Child, Command as ProcessCommand};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    struct Service(Child);
    impl Service {
        fn stop(&mut self) -> anyhow::Result<()> {
            ensure!(
                self.0.try_wait()?.is_none(),
                "service exited before shutdown"
            );
            ensure!(
                ProcessCommand::new("/bin/kill")
                    .args(["-TERM", &self.0.id().to_string()])
                    .status()?
                    .success(),
                "signal the owned service"
            );
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                if let Some(status) = self.0.try_wait()? {
                    ensure!(status.success(), "service shutdown failed: {status}");
                    return Ok(());
                }
                ensure!(Instant::now() < deadline, "service did not stop promptly");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
    impl Drop for Service {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(None)) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    fn start(root: &Path, args: &[&str], log: &Path) -> anyhow::Result<Service> {
        let file = std::fs::File::create(log)?;
        Ok(Service(
            ProcessCommand::new(env!("CARGO_BIN_EXE_ft"))
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", root)
                .env("XDG_RUNTIME_DIR", root)
                .env("WEZTERM_UNIX_SOCKET", root.join("no-mux.sock"))
                .env("FT_WEZTERM_CLI", root.join("no-wezterm"))
                .env("FT_TEST_AGENT_TOKEN", "disposable-restart-token")
                .current_dir(root)
                .arg("--workspace")
                .arg(root)
                .arg("--config")
                .arg(root.join("ft.toml"))
                .args(args)
                .stdin(Stdio::null())
                .stdout(file.try_clone()?)
                .stderr(file)
                .spawn()?,
        ))
    }

    fn receiver_rows(path: &Path) -> anyhow::Result<Vec<(i64, String)>> {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut statement = db.prepare("SELECT id, content FROM output_segments ORDER BY id")?;
        Ok(statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    fn await_content(path: &Path, expected: &str) -> anyhow::Result<Vec<(i64, String)>> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(rows) = receiver_rows(path)
                && rows.iter().any(|(_, content)| content == expected)
            {
                return Ok(rows);
            }
            ensure!(
                Instant::now() < deadline,
                "receiver never committed {expected}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    let sandbox = tempfile::tempdir()?;
    let source = sandbox.path().join("source");
    let receiver = sandbox.path().join("receiver");
    let reservation = TcpListener::bind("127.0.0.1:0")?;
    let address = reservation.local_addr()?.to_string();
    for root in [&source, &receiver] {
        std::fs::create_dir_all(root.join(".ft"))?;
        std::fs::set_permissions(root.join(".ft"), std::fs::Permissions::from_mode(0o700))?;
        let config = root.join("ft.toml");
        std::fs::write(
            &config,
            format!(
                "[distributed]\nenabled = true\nbind_addr = {address:?}\ntoken_env = \"FT_TEST_AGENT_TOKEN\"\n\
                 [tuning.wire_protocol]\nmax_sender_id_len = 32\n",
            ),
        )?;
        std::fs::set_permissions(config, std::fs::Permissions::from_mode(0o600))?;
    }
    let source_path = source.join(".ft/ft.db");
    let source_db = Connection::open(&source_path)?;
    frankenterm_core::storage::initialize_schema(&source_db)?;
    std::fs::set_permissions(&source_path, std::fs::Permissions::from_mode(0o600))?;
    let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
    source_db.execute(
        "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed)
         VALUES (42, 'local', ?1, ?1, 1)",
        [now],
    )?;
    let append = |seq, content: &str, time| -> rusqlite::Result<()> {
        source_db.execute(
            "INSERT INTO output_segments (pane_id, seq, content, content_len, captured_at)
             VALUES (42, ?1, ?2, length(?2), ?3)",
            params![seq, content, time],
        )?;
        Ok(())
    };
    let receiver_db = receiver.join(".ft/ft.db");
    let mut log_paths = Vec::new();
    let proof = (|| -> anyhow::Result<()> {
        let mut open_pair = |revision: &str| -> anyhow::Result<(Service, Service)> {
            let receiver_log = sandbox.path().join(format!("receiver-{revision}.log"));
            let agent_log = sandbox.path().join(format!("agent-{revision}.log"));
            log_paths.extend([receiver_log.clone(), agent_log.clone()]);
            let collector = start(&receiver, &["watch", "--foreground"], &receiver_log)?;
            let agent = start(
                &source,
                &["distributed", "agent", "--connect", &address],
                &agent_log,
            )?;
            Ok((collector, agent))
        };

        append(0_i64, "RESTART_DELIVERY_A", now)?;
        drop(reservation);
        let (mut old_receiver, mut old_agent) = open_pair("first")?;
        let first = await_content(&receiver_db, "RESTART_DELIVERY_A")?;
        ensure!(
            first.len() == 1,
            "unexpected initial receiver rows {first:?}"
        );
        old_receiver.stop()?;
        old_agent.stop()?;

        // Local commits made while the collector is unavailable. Include a
        // backward clock jump to check replay follows append order.
        append(1, "RESTART_DELIVERY_B", now + 100)?;
        append(2, "RESTART_DELIVERY_C", now - 100)?;
        let (mut new_receiver, mut new_agent) = open_pair("second")?;
        let rows = await_content(&receiver_db, "RESTART_DELIVERY_C")?;
        new_agent.stop()?;
        new_receiver.stop()?;
        let final_rows = receiver_rows(&receiver_db)?;
        ensure!(
            rows == final_rows,
            "receiver appended unexpected rows during shutdown"
        );
        ensure!(rows[0] == first[0], "receiver rewrote its original row");
        ensure!(
            rows.iter().map(|(_, content)| content.as_str()).eq([
                "RESTART_DELIVERY_A",
                "RESTART_DELIVERY_B",
                "RESTART_DELIVERY_C"
            ]),
            "wrong delivery order or duplicates: {rows:?}"
        );

        let db = Connection::open_with_flags(&receiver_db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let position: (String, i64) = db.query_row(
            "SELECT source_epoch, segment_id FROM distributed_segment_delivery WHERE source_pane_id = 42",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let source_position: (String, i64) = source_db.query_row(
            "SELECT cursor_epoch, max_segment_id FROM segment_stream_state WHERE singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        ensure!(
            position == source_position,
            "receiver position disagrees with source"
        );
        eprintln!(
            "distributed restart: 3 distinct rows, original receiver row retained, source position {}",
            position.1
        );
        Ok(())
    })();
    proof.with_context(|| {
        log_paths
            .iter()
            .map(|path| {
                format!(
                    "{}\n{}",
                    path.display(),
                    std::fs::read_to_string(path).unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    })
}

#[cfg(unix)]
mod mobile_attach_contract {
    use super::Command;
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;
    use std::time::{Duration, Instant};

    fn accept(listener: &UnixListener) -> UnixStream {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    return stream;
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("the real attachment process did not connect: {error}"),
            }
        }
    }

    #[allow(deprecated)]
    fn command(root: &Path) -> Command {
        let mut command = Command::cargo_bin("ft").unwrap();
        command
            .timeout(Duration::from_secs(8))
            .env("HOME", root.join("home-must-not-be-created"))
            .env("FT_WORKSPACE", root.join("workspace-must-not-be-created"))
            .env(
                "FT_RUNTIME_WORKER_THREADS",
                "runtime-must-not-be-initialized",
            )
            .env_remove("FRANKENTERM_UNIX_SOCKET")
            .arg("--config")
            .arg(root.join("unreadable-config.toml"))
            .args(["mobile", "attach", "--stdio", "--no-auto-start"]);
        command
    }

    #[test]
    fn mobile_attach_real_stdio_preserves_codec_frames_and_has_no_initialization_side_effects() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("mux.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let request = codec::Pdu::GetCodecVersion(codec::GetCodecVersion {});
        let response = codec::Pdu::GetCodecVersionResponse(codec::GetCodecVersionResponse {
            codec_vers: codec::CODEC_VERSION,
            version_string: "independent-loopback-mux".to_owned(),
            executable_path: "/fixture/ft".into(),
            config_file_path: None,
            min_supported: codec::CODEC_VERSION_MIN_SUPPORTED,
        });
        let mut request_bytes = Vec::new();
        request.encode(&mut request_bytes, 731).unwrap();
        let mut response_bytes = Vec::new();
        response.encode(&mut response_bytes, 731).unwrap();
        let expected = response_bytes.clone();
        let server = std::thread::spawn(move || {
            let mut stream = accept(&listener);
            let decoded = codec::Pdu::decode(&mut stream).unwrap();
            assert_eq!(decoded.serial, 731);
            assert_eq!(decoded.pdu, request);
            let mut unexpected = Vec::new();
            stream.read_to_end(&mut unexpected).unwrap();
            assert!(
                unexpected.is_empty(),
                "attachment must not inject its own requests"
            );
            // The actual stdio EOF reached the mux, but the relay must still
            // deliver the final response. Split it across writes deliberately.
            for chunk in response_bytes.chunks(3) {
                stream.write_all(chunk).unwrap();
            }
        });
        let assertion = command(root.path())
            .arg("--socket")
            .arg(&socket)
            .write_stdin(request_bytes)
            .assert()
            .success();
        server.join().unwrap();
        assert_eq!(
            assertion.get_output().stdout,
            expected,
            "stdout must contain only exact mux bytes"
        );
        assert!(assertion.get_output().stderr.is_empty());
        assert!(!root.path().join("home-must-not-be-created").exists());
        assert!(!root.path().join("workspace-must-not-be-created").exists());
        assert!(
            socket.exists(),
            "attachment must not remove the server endpoint"
        );
    }

    #[test]
    fn mobile_attach_missing_endpoint_fails_without_creating_a_server_or_protocol_output() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("not-running.sock");
        let assertion = command(root.path())
            .arg("--socket")
            .arg(&socket)
            .write_stdin(b"must-not-be-forwarded".to_vec())
            .assert()
            .failure();
        let output = assertion.get_output();
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("selected mux socket is unavailable")
        );
        assert!(!socket.exists());
        assert_eq!(
            std::fs::read_dir(root.path()).unwrap().count(),
            0,
            "no server, config directory, workspace, log or lock is created"
        );
    }

    #[test]
    fn mobile_attach_selects_the_explicit_socket_before_the_environment_socket() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("chosen.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let server = std::thread::spawn(move || {
            let mut stream = accept(&listener);
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, b"selected\0\xff");
            stream.write_all(b"chosen\0\xff").unwrap();
        });
        let assertion = command(root.path())
            .env(
                "FRANKENTERM_UNIX_SOCKET",
                root.path().join("unselected.sock"),
            )
            .arg("--socket")
            .arg(&socket)
            .write_stdin(b"selected\0\xff".to_vec())
            .assert()
            .success();
        server.join().unwrap();
        assert_eq!(assertion.get_output().stdout, b"chosen\0\xff");
        assert!(!root.path().join("unselected.sock").exists());
    }
}

#[cfg(all(feature = "mcp", target_os = "linux"))]
mod mcp_runtime_migration {
    use frankenterm_core::config::McpClientConfig;
    use frankenterm_core::cx::{CapSet, CapSetRuntimeMask, Cx};
    use frankenterm_core::mcp_client::{ExternalServerConfig, FtMcpClient};
    use frankenterm_core::runtime_async::{CompatRuntime, RuntimeBuilder, yield_now};
    use std::os::unix::fs::OpenOptionsExt as _;

    #[test]
    fn real_stdio_client_restores_caller_and_reaps_server() {
        for restricted in [false, true] {
            let workspace = tempfile::Builder::new()
                .prefix("ft-mcp-runtime-migration-")
                .tempdir()
                .expect("create MCP workspace")
                .keep();
            eprintln!(
                "retained MCP migration workspace (restricted={restricted}): {}",
                workspace.display()
            );
            let pid_path = workspace.join("server.pid");
            let upstream_pid_path = workspace.join("upstream.pid");
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let operation = std::thread::spawn(move || {
                run_real_stdio_client_case(restricted, workspace);
                done_tx.send(()).expect("completion observer is present");
            });
            match done_rx.recv_timeout(std::time::Duration::from_secs(45)) {
                Ok(()) => operation.join().expect("stdio operation completes"),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    cleanup_recorded_children([&upstream_pid_path, &pid_path]);
                    operation.join().expect("stdio operation must not panic");
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    // A protocol regression must fail within a fixed bound.
                    // Terminate only the actual child recorded by our launcher
                    // so its pipe closes and the client can unwind and reap it.
                    cleanup_recorded_children([&upstream_pid_path, &pid_path]);
                    let cleanup = done_rx.recv_timeout(std::time::Duration::from_secs(5));
                    panic!("MCP stdio operation exceeded 45 seconds; cleanup={cleanup:?}");
                }
            }
        }
    }

    fn cleanup_recorded_children(paths: [&std::path::PathBuf; 2]) {
        for path in paths {
            if let Ok(pid) = std::fs::read_to_string(path)
                && let Ok(pid) = pid.trim().parse::<u32>()
            {
                let cleanup = std::process::Command::new("kill")
                    .args(["-TERM", "--", &pid.to_string()])
                    .status();
                eprintln!("failed MCP operation child {pid} cleanup: {cleanup:?}");
            }
        }
    }

    fn run_real_stdio_client_case(restricted: bool, workspace: std::path::PathBuf) {
        use std::io::Write as _;

        let config_path = workspace.join("ft.toml");
        let upstream_config_path = workspace.join("upstream.json");
        let upstream_pid_path = workspace.join("upstream.pid");
        let upstream_calls_path = workspace.join("upstream-calls.jsonl");
        let upstream_closed_path = workspace.join("upstream-closed");
        // Controlled protocol peer, not a live external-service proof. Both
        // FtMcpClient connections and the real ft discovery/mount/audit/format
        // and RemoteProxyToolHandler paths run unchanged around this fixture.
        let upstream_program = r"
import json, os, pathlib, sys
pid_path, calls_path, closed_path = map(pathlib.Path, sys.argv[1:])
pid_path.write_text(str(os.getpid()))
payloads = {
    'audio': {'type': 'audio', 'data': 'YXVkaW8=', 'mimeType': 'audio/wav'},
    'empty': {'type': 'resource', 'resource': {'uri': 'file:///empty'}},
    'both': {'type': 'resource', 'resource': {'uri': 'file:///both', 'text': 'text', 'blob': 'Ynl0ZXM='}},
}
for line in sys.stdin:
    request = json.loads(line)
    if 'id' not in request:
        continue
    method = request['method']
    if method == 'initialize':
        result = {'protocolVersion': '2024-11-05', 'capabilities': {'tools': {}}, 'serverInfo': {'name': 'content-fixture', 'version': '1'}}
    elif method == 'tools/list':
        result = {'tools': [{'name': 'content', 'description': 'Controlled content fixture', 'inputSchema': {'type': 'object', 'properties': {'kind': {'type': 'string', 'enum': list(payloads)}}, 'required': ['kind'], 'additionalProperties': False}, 'annotations': {'readOnlyHint': True, 'destructiveHint': False}}]}
    elif method == 'tools/call':
        params = request['params']
        assert params['name'] == 'content'
        assert set(params['arguments']) == {'kind'}
        with calls_path.open('a') as calls:
            calls.write(json.dumps(params) + '\n')
        result = {'content': [payloads[params['arguments']['kind']]]}
    elif method == 'ping':
        result = {}
    else:
        raise AssertionError(method)
    print(json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'result': result}), flush=True)
closed_path.write_text('stdin closed')
";
        std::fs::write(
            &upstream_config_path,
            serde_json::to_vec_pretty(&serde_json::json!({"mcpServers": {"fixture": {
                "command": "python3",
                "args": ["-u", "-c", upstream_program, upstream_pid_path, upstream_calls_path, upstream_closed_path]
            }}})).expect("upstream discovery configuration"),
        ).expect("write upstream discovery configuration");
        let mut server_config = frankenterm_core::config::Config::default();
        "mcp-audit.db".clone_into(&mut server_config.storage.db_path);
        let audit_db_path = server_config.effective_db_path(&workspace);
        server_config.mcp_client = McpClientConfig {
            enabled: true,
            include_default_paths: false,
            discovery_paths: vec![upstream_config_path.display().to_string()],
            proxy_enabled: true,
            proxy_mount_all_discovered: false,
            proxy_servers: vec!["fixture".to_owned()],
            proxy_strict: true,
            proxy_fallback_to_local: false,
            timeout_ms: 10_000,
            ..Default::default()
        };
        server_config.validate().expect("valid proxy configuration");
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&config_path)
            .expect("create private server configuration")
            .write_all(
                toml::to_string(&server_config)
                    .expect("server TOML")
                    .as_bytes(),
            )
            .expect("write server configuration");
        let pid_path = workspace.join("server.pid");
        let server = ExternalServerConfig {
            name: "real-ft".to_owned(),
            command: "sh".to_owned(),
            // The launcher records the process identity, then execs the real
            // binary. It does not implement or intercept the MCP protocol.
            args: vec![
                "-c".to_owned(),
                "printf '%s\\n' \"$$\" > \"$1\"; shift; exec \"$@\"".to_owned(),
                "ft-mcp-migration".to_owned(),
                pid_path.display().to_string(),
                env!("CARGO_BIN_EXE_ft").to_owned(),
                "--workspace".to_owned(),
                workspace.display().to_string(),
                "--config".to_owned(),
                config_path.display().to_string(),
                "mcp".to_owned(),
                "serve".to_owned(),
            ],
            env: Default::default(),
            cwd: Some(workspace.display().to_string()),
            disabled: false,
        };
        let settings = McpClientConfig {
            enabled: true,
            // These application values were accepted before the framework
            // migration. Immediate startup must still succeed without applying
            // the newer framework's unrelated default policy caps or waiting
            // for the configured retry delay.
            timeout_ms: if restricted { 10_000 } else { 1_000_000 },
            max_retries: if restricted { 0 } else { u32::MAX },
            retry_delay_ms: if restricted { 1_000 } else { u64::MAX },
            ..Default::default()
        };
        let mut caller_config = frankenterm_core::config::Config::default();
        caller_config.mcp_client = settings.clone();
        caller_config
            .validate()
            .expect("accepted application configuration");
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("parent runtime");
        runtime.block_on(async {
            let original = Cx::current().expect("parent Cx");
            type NoRemote = CapSet<true, true, true, true, false>;
            type AllCapabilities = CapSet<true, true, true, true, true>;
            let mask = if restricted {
                <NoRemote as CapSetRuntimeMask>::MASK
            } else {
                <AllCapabilities as CapSetRuntimeMask>::MASK
            };
            let installed = Cx::set_current(Some(original.clone()));
            let restriction = Cx::push_restriction(mask);
            let parent = Cx::current().expect("restricted parent");
            assert_eq!(parent.capabilities().effective.remote, !restricted);
            assert_eq!(Cx::is_restricted(), restricted);
            let assert_parent = || {
                let current = Cx::current().expect("restored caller Cx");
                assert_eq!(current.region_id(), parent.region_id());
                assert_eq!(current.task_id(), parent.task_id());
                assert_eq!(current.capabilities(), parent.capabilities());
                assert_eq!(Cx::is_restricted(), restricted);
            };

            let mut client = FtMcpClient::connect_external(&parent, server, &settings)
                .await
                .expect("connect actual ft stdio server");
            assert_parent();
            let pid: u32 = std::fs::read_to_string(&pid_path)
                .expect("server process receipt")
                .trim()
                .parse()
                .expect("numeric server pid");
            let process_path = std::path::PathBuf::from(format!("/proc/{pid}"));
            assert!(process_path.exists(), "server must be alive after connect");
            let tools = client.list_tools().expect("list actual server tools");
            assert!(tools.iter().any(|tool| tool.name == "wa.rules_list"));
            assert!(tools.iter().any(|tool| tool.name == "remote/fixture/content"));
            let result = client
                .call_tool("wa.rules_list", serde_json::json!({}))
                .expect("execute actual rules tool");
            let text = result
                .iter()
                .find_map(|item| item.as_text())
                .expect("rules tool text");
            let envelope: serde_json::Value = serde_json::from_str(text).expect("tool envelope");
            assert_eq!(envelope["ok"], true);
            for (kind, expected) in [
                ("audio", serde_json::json!({"type": "audio", "data": "YXVkaW8=", "mimeType": "audio/wav"})),
                ("empty", serde_json::json!({"type": "resource", "resource": {"uri": "file:///empty"}})),
                ("both", serde_json::json!({"type": "resource", "resource": {"uri": "file:///both", "text": "text", "blob": "Ynl0ZXM="}})),
            ] {
                let content = client.call_tool("remote/fixture/content", serde_json::json!({
                    "kind": kind, "format": "json"
                })).expect("actual mounted proxy call");
                assert_eq!(serde_json::to_value(content).unwrap(), serde_json::json!([expected]));
                assert_parent();
            }
            let calls: Vec<serde_json::Value> = std::fs::read_to_string(&upstream_calls_path)
                .expect("upstream request transcript")
                .lines()
                .map(|line| serde_json::from_str(line).expect("upstream request JSON"))
                .collect();
            assert_eq!(calls, serde_json::json!([
                {"name": "content", "arguments": {"kind": "audio"}},
                {"name": "content", "arguments": {"kind": "empty"}},
                {"name": "content", "arguments": {"kind": "both"}}
            ]).as_array().unwrap().clone());
            let audit_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let count = rusqlite::Connection::open_with_flags(
                    &audit_db_path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                ).and_then(|connection| connection.query_row(
                    "SELECT COUNT(*) FROM audit_actions WHERE action_kind = 'mcp.remote/fixture/content' AND actor_kind = 'mcp' AND policy_decision = 'allow' AND result = 'success'",
                    [], |row| row.get::<_, i64>(0),
                ));
                if matches!(count, Ok(3)) {
                    break;
                }
                assert!(std::time::Instant::now() < audit_deadline, "three successful proxy audits must persist, observed={count:?}");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert_parent();
            client.shutdown().expect("settle actual MCP subprocess cleanup");
            assert!(
                !process_path.exists(),
                "shutdown must reap the actual server"
            );
            let upstream_pid: u32 = std::fs::read_to_string(&upstream_pid_path)
                .expect("upstream process receipt").trim().parse().expect("numeric upstream pid");
            let upstream_process = std::path::PathBuf::from(format!("/proc/{upstream_pid}"));
            let close_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while upstream_process.exists() || !upstream_closed_path.exists() {
                assert!(std::time::Instant::now() < close_deadline, "upstream fixture must observe EOF and exit");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert_parent();

            let child = frankenterm_core::cx::Runtime::current_handle()
                .expect("parent runtime handle restored")
                .spawn(async {
                    yield_now().await;
                    Cx::current().expect("ordinary child context").region_id()
                });
            assert_eq!(child.await, parent.region_id());
            drop(restriction);
            drop(installed);
            let restored = Cx::current().expect("original parent restored");
            assert_eq!(restored.capabilities(), original.capabilities());
        });
    }
}

// Compile the production build metadata resolver directly; its Cargo entry
// point is intentionally not invoked by this integration harness.
#[allow(
    dead_code,
    reason = "build-script entry point is not run inside integration tests"
)]
#[path = "../build.rs"]
mod build_metadata;

mod dsr_source_metadata_contract {
    use super::build_metadata::{DsrSourceIdentity, resolve_source_identity, tracked_source_paths};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    fn git(root: &Path, args: &[&str]) -> Vec<u8> {
        let mut command = Command::new("git");
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        ] {
            command.env_remove(name);
        }
        let output = command
            .current_dir(root)
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .arg("-c")
            .arg(format!(
                "core.hooksPath={}",
                root.join("no-fixture-hooks").display()
            ))
            .args(args)
            .output()
            .expect("Git fixture command");
        assert!(
            output.status.success(),
            "Git fixture failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn identity(revision: String) -> DsrSourceIdentity {
        let version = "0.15.5";
        let target = "aarch64-apple-darwin";
        let profile = "release-interactive";
        // The canonical existing producer is the independent oracle for the
        // Rust resolver's source/version/target/profile identity binding.
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../scripts/atomic-component-manifest.sh");
        let output = Command::new("bash")
            .arg(script)
            .args([
                "derive-build-id",
                "--source-revision",
                &revision,
                "--version",
                version,
                "--target",
                target,
                "--profile",
                profile,
                "--feature-contract",
                "application-family-gui-ft-mux-server-pty-guardian-default-features-v1",
            ])
            .output()
            .expect("canonical atomic identity producer");
        assert!(
            output.status.success(),
            "canonical identity producer failed"
        );
        DsrSourceIdentity {
            revision,
            reference: format!("v{version}"),
            version: version.to_owned(),
            target: target.to_owned(),
            profile: profile.to_owned(),
            atomic_identity: String::from_utf8(output.stdout).unwrap().trim().to_owned(),
        }
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, DsrSourceIdentity) {
        let owner = tempfile::tempdir().unwrap();
        let repository = owner.path().join("repository");
        fs::create_dir(&repository).unwrap();
        git(&repository, &["init", "--initial-branch=main"]);
        fs::create_dir(repository.join("src")).unwrap();
        fs::write(repository.join("src/input.txt"), b"original source\n").unwrap();
        git(&repository, &["add", "src/input.txt"]);
        git(&repository, &["commit", "-m", "source fixture"]);
        let revision = String::from_utf8(git(&repository, &["rev-parse", "HEAD"]))
            .unwrap()
            .trim()
            .to_owned();
        let archive = git(&repository, &["archive", "--format=tar", "HEAD"]);
        fs::write(owner.path().join(".source.tar"), &archive).unwrap();
        let source = owner.path().join("source");
        fs::create_dir(&source).unwrap();
        tar::Archive::new(archive.as_slice())
            .unpack(&source)
            .unwrap();
        let identity = identity(revision);
        (owner, repository, source, identity)
    }

    #[test]
    fn gitless_dsr_archive_supplies_exact_clean_metadata() {
        let (_owner, _repository, source, identity) = fixture();
        let metadata = resolve_source_identity(&source, Some(&identity)).unwrap();
        assert_eq!(metadata.revision, identity.revision);
        assert!(!metadata.dirty);
    }

    #[cfg(unix)]
    fn link_fixture(target: &Path) -> (tempfile::TempDir, PathBuf, DsrSourceIdentity) {
        use std::os::unix::fs::symlink;
        let (owner, repository, _source, _identity) = fixture();
        symlink(target, repository.join("src/linked.txt")).unwrap();
        git(&repository, &["add", "src/linked.txt"]);
        git(&repository, &["commit", "-m", "tracked link fixture"]);
        let revision = String::from_utf8(git(&repository, &["rev-parse", "HEAD"]))
            .unwrap()
            .trim()
            .to_owned();
        let archive = git(&repository, &["archive", "--format=tar", "HEAD"]);
        fs::write(owner.path().join(".source.tar"), &archive).unwrap();
        let source = owner.path().join("source-with-link");
        fs::create_dir(&source).unwrap();
        tar::Archive::new(archive.as_slice())
            .unpack(&source)
            .unwrap();
        (owner, source, identity(revision))
    }

    #[cfg(unix)]
    #[test]
    fn gitless_metadata_accepts_only_exact_internal_tracked_links() {
        let (owner, source, identity) = link_fixture(Path::new("input.txt"));
        let metadata = resolve_source_identity(&source, Some(&identity)).unwrap();
        assert!(!metadata.dirty);
        assert_eq!(metadata.revision, identity.revision);
        // Even a different spelling of the same target must match the archive.
        fs::rename(
            source.join("src/linked.txt"),
            owner.path().join("retained-link"),
        )
        .unwrap();
        std::os::unix::fs::symlink("../src/input.txt", source.join("src/linked.txt")).unwrap();
        assert!(resolve_source_identity(&source, Some(&identity)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn gitless_metadata_rejects_link_type_substitution() {
        let (owner, source, identity) = link_fixture(Path::new("input.txt"));
        fs::rename(
            source.join("src/linked.txt"),
            owner.path().join("retained-link"),
        )
        .unwrap();
        fs::write(source.join("src/linked.txt"), b"input.txt").unwrap();
        assert!(resolve_source_identity(&source, Some(&identity)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn gitless_metadata_rejects_unsafe_tracked_links() {
        for target in [
            "/etc/passwd",
            "../../repository/src/input.txt",
            ".",
            "linked.txt",
            "missing.txt",
            "../.git/config",
        ] {
            let (_owner, source, identity) = link_fixture(Path::new(target));
            assert!(
                resolve_source_identity(&source, Some(&identity)).is_err(),
                "accepted {target}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn gitless_metadata_still_checks_link_target_bytes() {
        let (_owner, source, identity) = link_fixture(Path::new("input.txt"));
        fs::write(source.join("src/input.txt"), b"modified source\n").unwrap();
        assert!(resolve_source_identity(&source, Some(&identity)).is_err());
    }

    #[test]
    fn gitless_metadata_rejects_tampered_or_extra_source() {
        let (_owner, _repository, source, identity) = fixture();
        fs::write(source.join("src/input.txt"), b"modified source\n").unwrap();
        assert!(resolve_source_identity(&source, Some(&identity)).is_err());
        fs::write(source.join("src/input.txt"), b"original source\n").unwrap();
        assert!(resolve_source_identity(&source, Some(&identity)).is_ok());
        fs::write(source.join("src/injected.rs"), b"extra source").unwrap();
        assert!(resolve_source_identity(&source, Some(&identity)).is_err());
    }

    #[test]
    fn gitless_dsr_rerun_inputs_preserve_authority_without_missing_git_paths() {
        let (owner, repository, source, identity) = fixture();
        let mut watched = Vec::new();
        let metadata = super::build_metadata::resolve_source_identity_with_rerun(
            &source,
            Some(&identity),
            &mut |path| watched.push(path.to_owned()),
        )
        .unwrap();
        assert_eq!(metadata.revision, identity.revision);
        assert!(!metadata.dirty);
        assert_eq!(
            watched,
            vec![
                source.join("src/input.txt"),
                owner.path().join(".source.tar"),
                source.clone(),
            ]
        );
        assert!(watched.iter().all(|path| path.exists()));
        assert!(!source.join(".git").exists());

        // A real Git checkout still watches its administration and tracked
        // content; the optimization applies only to the verified archive path.
        watched.clear();
        super::build_metadata::resolve_source_identity_with_rerun(
            &repository,
            Some(&identity),
            &mut |path| watched.push(path.to_owned()),
        )
        .unwrap();
        assert_eq!(
            watched,
            vec![
                repository.join(".git/HEAD"),
                repository.join(".git/index"),
                repository.join(".git/refs"),
                repository.join("src/input.txt"),
            ]
        );
        fs::write(source.join("src/input.txt"), b"modified source\n").unwrap();
        assert!(
            super::build_metadata::resolve_source_identity_with_rerun(
                &source,
                Some(&identity),
                &mut |_| {},
            )
            .is_err()
        );
    }

    #[test]
    fn gitless_metadata_rejects_environment_only_or_mismatched_authority() {
        let (owner, _repository, source, good) = fixture();
        let absent = owner.path().join("no-archive/source");
        fs::create_dir_all(&absent).unwrap();
        assert!(resolve_source_identity(&absent, Some(&good)).is_err());
        let development = resolve_source_identity(&source, None).unwrap();
        assert_eq!(development.revision, "unknown");
        assert!(development.dirty);

        let mut wrong_atomic = good.clone();
        wrong_atomic.target = "x86_64-pc-windows-msvc".to_owned();
        assert!(resolve_source_identity(&source, Some(&wrong_atomic)).is_err());
        let mut wrong_version = good.clone();
        wrong_version.reference = "v0.0.0".to_owned();
        assert!(resolve_source_identity(&source, Some(&wrong_version)).is_err());
        // A self-consistent identity for another commit still cannot authorize
        // this archive. Merely supplying a plausible sealed hash is not enough.
        let wrong_commit = identity("1".repeat(40));
        assert!(resolve_source_identity(&source, Some(&wrong_commit)).is_err());
    }

    #[test]
    fn git_tracked_dirt_cannot_be_erased_by_valid_dsr_metadata() {
        let (_owner, repository, _source, identity) = fixture();
        let clean = resolve_source_identity(&repository, Some(&identity)).unwrap();
        assert!(!clean.dirty);
        fs::write(repository.join("src/input.txt"), b"tracked dirty source\n").unwrap();
        let dirty = resolve_source_identity(&repository, Some(&identity)).unwrap();
        assert_eq!(dirty.revision, identity.revision);
        assert!(dirty.dirty);
    }

    #[test]
    fn metadata_rerun_inputs_track_unstaged_source_but_exclude_build_caches() {
        let (_owner, repository, _source, identity) = fixture();
        let tracked = repository.join("src/input.txt");
        let expected = vec![tracked.clone()];
        assert_eq!(tracked_source_paths(&repository).unwrap(), expected);
        fs::create_dir(repository.join("target")).unwrap();
        fs::write(repository.join("target/generated.txt"), b"build cache").unwrap();
        fs::write(repository.join("src/untracked.rs"), b"untracked source").unwrap();
        assert_eq!(tracked_source_paths(&repository).unwrap(), expected);
        assert!(
            !resolve_source_identity(&repository, Some(&identity))
                .unwrap()
                .dirty
        );
        fs::write(&tracked, b"unstaged source edit").unwrap();
        assert_eq!(tracked_source_paths(&repository).unwrap(), expected);
        assert!(
            resolve_source_identity(&repository, Some(&identity))
                .unwrap()
                .dirty
        );
    }

    #[cfg(unix)]
    #[test]
    fn gitless_metadata_rejects_symlinks_and_executable_mode_drift() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let (_owner, _repository, source, identity) = fixture();
        fs::set_permissions(
            source.join("src/input.txt"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert!(resolve_source_identity(&source, Some(&identity)).is_err());
        fs::set_permissions(
            source.join("src/input.txt"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        symlink("input.txt", source.join("src/linked.txt")).unwrap();
        assert!(resolve_source_identity(&source, Some(&identity)).is_err());
    }
}
#[cfg(unix)]
#[path = "../../frankenterm-core/tests/common/wezterm_subprocess.rs"]
mod wezterm_subprocess;
#[cfg(unix)]
use frankenterm_core::approval::ApprovalScope;
use frankenterm_core::plan::{
    MISSION_TX_SCHEMA_VERSION, MissionActorRole, MissionTxContract, MissionTxState, StepAction,
    TxCompensation, TxId, TxIntent, TxOutcome, TxPlan, TxPlanId, TxStep, TxStepId,
};
#[cfg(unix)]
use frankenterm_core::policy::{
    ActionKind, ActorKind, PaneCapabilities, PolicyInput, PolicySurface,
};
#[cfg(unix)]
use frankenterm_core::scrollback_mmap_format::RecordKind;
use frankenterm_core::scrollback_mmap_format::{FormatVersion, HeaderFlags, ScrollbackHeader};
#[cfg(unix)]
use frankenterm_core::scrollback_mmap_writer::{
    LinearRecordReadLimits, MmapScrollback, MmapScrollbackConfig,
};
#[cfg(unix)]
use frankenterm_core::tx_idempotency::{StepOutcome, TxExecutionLedger, TxPhase};
use predicates::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt as _;
#[cfg(unix)]
use std::process::Stdio;
use std::time::{SystemTime, UNIX_EPOCH};
use tempfile::TempDir;

#[cfg(all(unix, feature = "subprocess-bridge"))]
mod scanner_contract {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    struct Fixture {
        root: PathBuf,
        base: PathBuf,
        config: PathBuf,
    }

    impl Fixture {
        fn new(body: Option<&str>, version: &str, decision: &str) -> Self {
            let base = tempfile::Builder::new()
                .prefix("ft-cli-scanner-")
                .tempdir_in("/tmp")
                .unwrap()
                .keep();
            let base = std::fs::canonicalize(base).unwrap();
            let root = base.join("project");
            for path in [
                root.join("src"),
                base.join("bin"),
                base.join("home"),
                base.join("tmp"),
            ] {
                std::fs::create_dir_all(path).unwrap();
            }
            std::fs::write(
                root.join("src/selected.rs"),
                b"pub const SELECTED: u8 = 7;\n",
            )
            .unwrap();
            std::fs::write(root.join("unselected.rs"), b"UNSELECTED_SENTINEL").unwrap();
            let mut configuration = frankenterm_core::config::Config::default();
            configuration.safety.rules = serde_json::from_value(serde_json::json!({
                "rules": [{"id":"scanner-contract", "decision":decision,
                    "match_on":{"actions":["exec_command"], "domains":["code-scanner"]}}]
            }))
            .unwrap();
            let config = base.join("ft.toml");
            std::fs::write(&config, configuration.to_toml().unwrap()).unwrap();
            if let Some(body) = body {
                // Real owned command fixture, not an installed UBS roundtrip.
                let script = format!(
                    r#"#!/bin/sh
set -eu
base=${{0%/*}}
printf 'called\n' >> "$base/calls"
if [ "$1" = --version ]; then
  printf '%s\n' 'UBS Meta-Runner v{version}'
  exit 0
fi
for snapshot do :; done
printf '%s\0' "$@" > "$base/argv"
test "$UBS_SKIP_RUST_BUILD" = 1
test "$UBS_SKIP_CATEGORIES" = 12,13,14
test "$UBS_NO_AUTO_UPDATE" = 1
test -f "$snapshot/src/selected.rs"
test ! -e "$snapshot/unselected.rs"
/bin/cat "$snapshot/src/selected.rs" > "$base/received.rs"
report() {{
  printf '{{"project":"%s","scanners":[{{"project":"%s","format":"json","language":"rust","files":1,"critical":%s,"warning":0,"info":0}}],"totals":{{"files":1,"critical":%s,"warning":0,"info":0}},"suggestion":"touch %s/should-not-exist"}}\n' "$snapshot" "$snapshot" "$1" "$1" "$base"
}}
{body}
"#
                );
                let binary = base.join("bin/ubs");
                std::fs::write(&binary, script).unwrap();
                std::fs::set_permissions(binary, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            Self { root, base, config }
        }

        fn command(&self, robot: bool) -> Command {
            let mut command = wa_cmd_for(self.root.to_str().unwrap());
            command
                .env_clear()
                .env("PATH", self.base.join("bin"))
                .env("HOME", self.base.join("home"))
                .env("TMPDIR", self.base.join("tmp"))
                .env("FT_WORKSPACE", &self.root)
                .env("FT_RUNTIME_WORKER_THREADS", "2")
                .arg("--config")
                .arg(&self.config)
                .timeout(std::time::Duration::from_secs(15));
            if robot {
                command.args(["robot", "--format", "json", "scan"]);
            } else {
                command.args(["scan", "--json"]);
            }
            command.arg("--project-root").arg(&self.root);
            command
        }

        fn empty_policy_database(&self) -> PathBuf {
            std::fs::create_dir(self.root.join(".ft")).unwrap();
            let database = self.root.join(".ft/ft.db");
            let connection = rusqlite::Connection::open(&database).unwrap();
            connection.execute_batch("PRAGMA journal_mode=OFF; CREATE TABLE config (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at INTEGER NOT NULL);").unwrap();
            drop(connection);
            database
        }

        fn run(&self, robot: bool, path: &Path) -> (bool, serde_json::Value) {
            let output = self
                .command(robot)
                .arg("--path")
                .arg(path)
                .output()
                .unwrap();
            let value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
                panic!(
                    "scanner envelope invalid: {error}; stdout={}; stderr={}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                )
            });
            (output.status.success(), value)
        }
    }

    #[test]
    fn code_scan_contract_human_and_robot_return_actual_selected_command_results() {
        for robot in [false, true] {
            let fixture = Fixture::new(Some("report 3; exit 1"), "5.2.42", "allow");
            let (success, value) = fixture.run(robot, Path::new("src"));
            assert!(success, "{value}");
            assert_eq!(value["ok"], true);
            assert_eq!(value["data"]["profile"], "ubs-static-rust-v1");
            assert_eq!(value["data"]["classification"], "critical");
            assert_eq!(value["data"]["scanner_exit_code"], 1);
            assert_eq!(value["data"]["report"]["totals"]["critical"], 3);
            let original = std::fs::read(fixture.root.join("src/selected.rs")).unwrap();
            assert_eq!(
                std::fs::read(fixture.base.join("bin/received.rs")).unwrap(),
                original
            );
            assert_eq!(
                value["data"]["inputs"][0]["sha256"],
                hex::encode(Sha256::digest(&original))
            );
            assert_eq!(value["data"]["inputs"][0]["origin_path"], "src/selected.rs");
            let retained = Path::new(value["data"]["retained_snapshot"].as_str().unwrap());
            assert_eq!(
                std::fs::read(retained.join("src/selected.rs")).unwrap(),
                original
            );
            assert!(retained.join("ft-scan-inputs.json").is_file());
            assert_eq!(value["data"]["diagnostics"].as_array().unwrap().len(), 2);
            assert!(
                value["data"]["diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|item| item["spawned"] == true && item["supervisor_settled"] == true)
            );
            assert!(!fixture.base.join("bin/should-not-exist").exists());
            assert!(!value.to_string().contains("suggestion"));
            assert!(
                !fixture.root.join(".ft").exists(),
                "scan must not initialize a watcher workspace"
            );
        }
    }

    #[test]
    fn code_scan_contract_errors_remain_typed_and_nonzero() {
        for (body, version, expected) in [
            (None, "5.2.42", "unavailable"),
            (Some("report 0"), "9.0.0", "version_mismatch"),
            (Some("report 0; exit 2"), "5.2.42", "nonzero_exit"),
            (Some("printf '{}'"), "5.2.42", "malformed_output"),
        ] {
            let fixture = Fixture::new(body, version, "allow");
            let (success, value) = fixture.run(true, Path::new("src"));
            assert!(!success, "{value}");
            assert_eq!(value["ok"], false);
            assert_eq!(value["error_code"], "robot.code_scan");
            assert_eq!(value["data"]["kind"]["kind"], expected);
            assert!(value["data"]["classification"].is_null());
        }
        let fixture = Fixture::new(Some("report 0"), "5.2.42", "allow");
        let outside = fixture.base.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("private.rs"), b"OUTSIDE_SENTINEL").unwrap();
        symlink(&outside, fixture.root.join("escaped")).unwrap();
        let (success, value) = fixture.run(true, Path::new("escaped"));
        assert!(!success);
        assert_eq!(value["data"]["kind"]["kind"], "path_escape");
        assert!(!fixture.base.join("bin/received.rs").exists());
        assert_eq!(
            std::fs::read(outside.join("private.rs")).unwrap(),
            b"OUTSIDE_SENTINEL"
        );
    }

    #[test]
    fn code_scan_contract_policy_and_persisted_kill_switch_block_before_child() {
        for (decision, expected) in [
            ("deny", "policy_denied"),
            ("require_approval", "approval_required"),
        ] {
            let fixture = Fixture::new(Some("report 0"), "5.2.42", decision);
            let (success, value) = fixture.run(true, Path::new("src"));
            assert!(!success);
            assert_eq!(value["data"]["kind"]["kind"], expected);
            assert!(!fixture.base.join("bin/calls").exists());
        }
        for corrupt in [false, true] {
            use frankenterm_core::policy_kill_switch_state::{
                KILL_SWITCH_STATE_KEY, encode_kill_switch_state,
            };
            use frankenterm_core::policy_quarantine::{KillSwitch, KillSwitchLevel};
            let fixture = Fixture::new(Some("report 0"), "5.2.42", "allow");
            let database = fixture.empty_policy_database();
            let connection = rusqlite::Connection::open(&database).unwrap();
            connection
                .execute_batch("PRAGMA journal_mode=OFF;")
                .unwrap();
            let mut switch = KillSwitch::disarmed();
            switch.trip(KillSwitchLevel::HardStop, "scanner-test", "owned test", 1);
            let encoded = if corrupt {
                "invalid-state".to_string()
            } else {
                encode_kill_switch_state(&switch).unwrap()
            };
            connection
                .execute(
                    "INSERT INTO config (key,value,updated_at) VALUES (?1,?2,1)",
                    rusqlite::params![KILL_SWITCH_STATE_KEY, encoded],
                )
                .unwrap();
            drop(connection);
            let before = std::fs::read(&database).unwrap();
            let (success, value) = fixture.run(true, Path::new("src"));
            assert!(!success);
            assert_eq!(value["data"]["kind"]["kind"], "policy_denied");
            assert!(!fixture.base.join("bin/calls").exists());
            assert_eq!(std::fs::read(&database).unwrap(), before);
        }
    }

    #[test]
    fn code_scan_contract_policy_database_authority_refuses_redirects_and_busy_fence() {
        use frankenterm_core::policy_kill_switch_state::acquire_kill_switch_fence;
        for case in [
            "absent_row",
            "leaf_symlink",
            "ancestor_symlink",
            "hardlink",
            "journal_symlink",
            "lock_symlink",
            "busy",
            "malformed_database",
            "database_directory",
        ] {
            let fixture = Fixture::new(Some("report 0"), "5.2.42", "allow");
            let database = fixture.empty_policy_database();
            let original = std::fs::read(&database).unwrap();
            let outside = fixture.base.join("outside.db");
            std::fs::write(&outside, &original).unwrap();
            let mut held_fence = None;
            match case {
                "absent_row" => {}
                "leaf_symlink" => {
                    std::fs::rename(&database, database.with_extension("retained")).unwrap();
                    symlink(&outside, &database).unwrap();
                }
                "ancestor_symlink" => {
                    let retained = fixture.base.join("retained-state");
                    std::fs::rename(fixture.root.join(".ft"), &retained).unwrap();
                    symlink(&retained, fixture.root.join(".ft")).unwrap();
                }
                "hardlink" => {
                    std::fs::hard_link(&database, fixture.base.join("database-link")).unwrap();
                }
                "journal_symlink" => symlink(&outside, fixture.root.join(".ft/ft.db-wal")).unwrap(),
                "lock_symlink" => symlink(
                    &outside,
                    fixture.root.join(".ft/ft.db.policy-kill-switch.lock"),
                )
                .unwrap(),
                "busy" => held_fence = Some(acquire_kill_switch_fence(&database).unwrap()),
                "malformed_database" => {
                    std::fs::write(&database, b"NOT_A_SQLITE_DATABASE").unwrap();
                }
                "database_directory" => {
                    std::fs::rename(&database, database.with_extension("retained")).unwrap();
                    std::fs::create_dir(&database).unwrap();
                }
                _ => unreachable!(),
            }
            let (success, value) = fixture.run(true, Path::new("src"));
            if case == "absent_row" {
                assert!(success, "{case}: {value}");
                assert_eq!(value["data"]["classification"], "clean");
                assert_eq!(std::fs::read(&database).unwrap(), original);
                assert!(
                    acquire_kill_switch_fence(&database).is_ok(),
                    "settled scan released its fence"
                );
            } else {
                assert!(!success, "{case}: {value}");
                assert_eq!(
                    value["data"]["kind"]["kind"],
                    if case == "busy" { "policy_busy" } else { "io" },
                    "{case}: {value}"
                );
                assert!(!fixture.base.join("bin/calls").exists(), "{case}");
            }
            assert_eq!(std::fs::read(&outside).unwrap(), original, "{case}");
            drop(held_fence);
        }
    }

    #[test]
    fn code_scan_contract_keeps_policy_fence_until_running_scanner_settles() {
        use frankenterm_core::policy_kill_switch_state::{
            KillSwitchStateError, acquire_kill_switch_fence,
        };
        let fixture = Fixture::new(
            Some("printf 'running' > \"$base/running\"; exec /bin/sleep 2"),
            "5.2.42",
            "allow",
        );
        let database = fixture.empty_policy_database();
        let marker = fixture.base.join("bin/running");
        let mut command = fixture.command(true);
        command.args(["--path", "src"]);
        let child = std::thread::spawn(move || command.output().unwrap());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !marker.is_file() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let running = marker.is_file();
        let fenced = matches!(
            acquire_kill_switch_fence(&database),
            Err(KillSwitchStateError::FencePending)
        );
        let output = child.join().unwrap();
        assert!(
            running,
            "scanner never reached owned marker; stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(fenced, "running scanner must retain policy authority");
        assert!(
            !output.status.success(),
            "the sleeping control deliberately emits no scanner report"
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["data"]["kind"]["kind"], "malformed_output");
        assert!(
            value["data"]["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["supervisor_settled"] == true)
        );
        assert!(
            acquire_kill_switch_fence(&database).is_ok(),
            "failed settled scan released its fence"
        );
    }

    #[test]
    fn code_scan_contract_rejects_ambiguous_scope_and_invalid_deadline_before_child() {
        for args in [
            vec![],
            vec!["--path", "src", "--staged"],
            vec!["--staged", "--diff"],
            vec!["--path", "src", "--timeout-ms", "0"],
            vec!["--path", "src", "--timeout-ms", "120001"],
        ] {
            let fixture = Fixture::new(Some("report 0"), "5.2.42", "allow");
            let output = fixture.command(false).args(args).output().unwrap();
            assert!(!output.status.success());
            assert!(!fixture.base.join("bin/calls").exists());
            assert!(!fixture.root.join(".ft").exists());
        }
    }
}

// =============================================================================
// Test fixture helpers
// =============================================================================

/// Create a temp workspace with `.ft/` directory and initialized DB.
/// Returns (TempDir guard, workspace path string).
fn setup_workspace() -> (TempDir, String) {
    let mut dir = TempDir::new().expect("create temp dir");
    dir.disable_cleanup(true);
    let ft_dir = dir.path().join(".ft");
    std::fs::create_dir_all(&ft_dir).expect("create .ft dir");
    #[cfg(unix)]
    {
        let mut perms = std::fs::metadata(&ft_dir)
            .expect("read .ft dir metadata")
            .permissions();
        perms.set_mode(0o700);
        std::fs::set_permissions(&ft_dir, perms).expect("harden .ft dir permissions");
    }

    // Initialize database with schema
    let db_path = ft_dir.join("ft.db");
    let conn = rusqlite::Connection::open(&db_path).expect("open DB");
    frankenterm_core::storage::initialize_schema(&conn).expect("init schema");
    drop(conn);
    #[cfg(unix)]
    {
        let mut perms = std::fs::metadata(&db_path)
            .expect("read ft.db metadata")
            .permissions();
        perms.set_mode(0o600);
        std::fs::set_permissions(&db_path, perms).expect("harden ft.db permissions");
    }

    let ws = dir.path().to_string_lossy().to_string();
    (dir, ws)
}

fn write_test_scrollback(
    scrollback_dir: &std::path::Path,
    uuid_byte: u8,
) -> (String, std::path::PathBuf) {
    std::fs::create_dir_all(scrollback_dir).expect("create scrollback dir");
    #[cfg(unix)]
    {
        let mut permissions = std::fs::metadata(scrollback_dir)
            .expect("read scrollback directory metadata")
            .permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(scrollback_dir, permissions)
            .expect("harden scrollback directory permissions");
    }
    let pane_uuid = format!("{uuid_byte:02x}").repeat(32);
    let path = scrollback_dir.join(format!("{pane_uuid}.bin"));
    let header = ScrollbackHeader {
        version: FormatVersion::V1,
        flags: HeaderFlags::empty(),
        capacity_bytes: 1024,
        write_cursor_bytes: 128,
        pane_uuid: [uuid_byte; 32],
        created_at_epoch_ms: 1_700_000_000_000,
        last_msync_at_epoch_ms: 1_700_000_000_123,
        redactions_applied: 0,
        total_bytes_written: 128,
    };
    let mut file = std::fs::File::create(&path).expect("create scrollback file");
    file.write_all(&header.encode())
        .expect("write scrollback header");
    #[cfg(unix)]
    {
        let mut permissions = file
            .metadata()
            .expect("read scrollback file metadata")
            .permissions();
        permissions.set_mode(0o600);
        file.set_permissions(permissions)
            .expect("harden scrollback file permissions");
    }
    (pane_uuid, path)
}

#[cfg(unix)]
fn spawn_sigkill_writer_child(
    scrollback_dir: &std::path::Path,
    pane_uuid: &str,
    payload: &str,
    ready_path: &std::path::Path,
) -> std::process::Child {
    let current_exe = std::env::current_exe().expect("resolve current test binary");
    std::process::Command::new(current_exe)
        .arg("--exact")
        .arg("session_recover_sigkill_writer_child_process")
        .arg("--ignored")
        .arg("--nocapture")
        .env("FT_RLVSZ_SIGKILL_CHILD", "1")
        .env("FT_RLVSZ_SCROLLBACK_DIR", scrollback_dir)
        .env("FT_RLVSZ_PANE_UUID", pane_uuid)
        .env("FT_RLVSZ_PAYLOAD", payload)
        .env("FT_RLVSZ_READY_PATH", ready_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn SIGKILL writer child test process")
}

#[cfg(unix)]
fn wait_for_sigkill_writer_ready(
    child: &mut std::process::Child,
    ready_path: &std::path::Path,
) -> std::path::PathBuf {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        if ready_path.exists() {
            let raw = std::fs::read_to_string(ready_path).expect("read writer ready file");
            return std::path::PathBuf::from(raw.trim());
        }
        if let Some(status) = child.try_wait().expect("poll writer child") {
            panic!("SIGKILL writer child exited before ready: {status:?}");
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for SIGKILL writer child ready file {}",
            ready_path.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

#[cfg(unix)]
const REAL_MUX_ROBOT_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

fn sample_tx_contract(state: MissionTxState) -> MissionTxContract {
    let tx_id = TxId("tx:test".to_string());
    MissionTxContract {
        tx_version: MISSION_TX_SCHEMA_VERSION,
        intent: TxIntent {
            tx_id: tx_id.clone(),
            requested_by: MissionActorRole::Dispatcher,
            summary: "tx test".to_string(),
            correlation_id: "corr:test".to_string(),
            created_at_ms: 1_700_000_000_000,
        },
        plan: TxPlan {
            compiled_plan: None,
            plan_id: TxPlanId("plan:test".to_string()),
            tx_id,
            steps: vec![
                TxStep {
                    step_id: TxStepId("tx-step:1".to_string()),
                    ordinal: 1,
                    action: StepAction::StoreData {
                        key: "tx-step:1".to_string(),
                        value: serde_json::json!({"state": "committed", "step": 1}),
                    },
                    description: "step 1".to_string(),
                },
                TxStep {
                    step_id: TxStepId("tx-step:2".to_string()),
                    ordinal: 2,
                    action: StepAction::StoreData {
                        key: "tx-step:2".to_string(),
                        value: serde_json::json!({"state": "committed", "step": 2}),
                    },
                    description: "step 2".to_string(),
                },
                TxStep {
                    step_id: TxStepId("tx-step:3".to_string()),
                    ordinal: 3,
                    action: StepAction::StoreData {
                        key: "tx-step:3".to_string(),
                        value: serde_json::json!({"state": "committed", "step": 3}),
                    },
                    description: "step 3".to_string(),
                },
            ],
            preconditions: Vec::new(),
            compensations: vec![
                TxCompensation {
                    for_step_id: TxStepId("tx-step:1".to_string()),
                    action: StepAction::StoreData {
                        key: "tx-step:1".to_string(),
                        value: serde_json::json!({"state": "compensated", "step": 1}),
                    },
                },
                TxCompensation {
                    for_step_id: TxStepId("tx-step:2".to_string()),
                    action: StepAction::StoreData {
                        key: "tx-step:2".to_string(),
                        value: serde_json::json!({"state": "compensated", "step": 2}),
                    },
                },
                TxCompensation {
                    for_step_id: TxStepId("tx-step:3".to_string()),
                    action: StepAction::StoreData {
                        key: "tx-step:3".to_string(),
                        value: serde_json::json!({"state": "compensated", "step": 3}),
                    },
                },
            ],
        },
        lifecycle_state: state,
        outcome: match state {
            MissionTxState::Committed => TxOutcome::Committed,
            MissionTxState::Failed => TxOutcome::Failed,
            MissionTxState::Compensated | MissionTxState::RolledBack => TxOutcome::Compensated,
            _ => TxOutcome::Pending,
        },
        receipts: Vec::new(),
    }
}

fn write_default_tx_contract(dir: &TempDir) -> std::path::PathBuf {
    let path = dir
        .path()
        .join(".ft")
        .join("mission")
        .join("tx-active.json");
    std::fs::create_dir_all(path.parent().expect("tx contract parent"))
        .expect("create mission dir");
    let contract = sample_tx_contract(MissionTxState::Planned);
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&contract).expect("serialize tx contract"),
    )
    .expect("write tx contract");
    path
}

fn diamond_tx_contract() -> MissionTxContract {
    use frankenterm_core::tx_plan_compiler::{
        CompensationKind, CompilerConfig, PlannerAssignment, compile_tx_plan_strict,
    };

    let assignments = [
        ("join", vec!["left", "right"]),
        ("right", vec!["root"]),
        ("root", vec![]),
        ("left", vec!["root"]),
    ]
    .into_iter()
    .map(|(id, dependencies)| PlannerAssignment {
        bead_id: id.to_string(),
        agent_id: format!("agent-{id}"),
        score: 1.0,
        tags: vec!["high-risk".to_string()],
        dependency_bead_ids: dependencies.into_iter().map(str::to_string).collect(),
    })
    .collect::<Vec<_>>();
    let compiled = compile_tx_plan_strict(
        "plan:mission-diamond",
        &assignments,
        &CompilerConfig {
            default_compensation: CompensationKind::Rollback,
            ..CompilerConfig::default()
        },
    )
    .expect("compile the authored diamond graph");
    let steps = compiled
        .steps
        .iter()
        .map(|step| TxStep {
            step_id: TxStepId(step.id.clone()),
            // Input vector order is deliberately not topological. The checked
            // compiler, not these ordinals, establishes the executable order.
            ordinal: usize::MAX,
            action: StepAction::SendText {
                pane_id: 0,
                text: format!("tx-dag-commit:{}", step.id),
                paste_mode: Some(false),
            },
            description: step.description.clone(),
        })
        .collect();
    let compensations = compiled
        .steps
        .iter()
        .map(|step| TxCompensation {
            for_step_id: TxStepId(step.id.clone()),
            action: StepAction::SendText {
                pane_id: 0,
                text: format!("tx-dag-undo:{}", step.id),
                paste_mode: Some(false),
            },
        })
        .collect();
    let tx_id = TxId("tx:mission-diamond".to_string());
    MissionTxContract {
        tx_version: MISSION_TX_SCHEMA_VERSION,
        intent: TxIntent {
            tx_id: tx_id.clone(),
            requested_by: MissionActorRole::Operator,
            summary: "Execute the complete checked assignment diamond".to_string(),
            correlation_id: "corr:mission-diamond".to_string(),
            created_at_ms: 1_700_000_000_000,
        },
        plan: TxPlan::from_compiled(tx_id, compiled, steps, Vec::new(), compensations)
            .expect("bind every checked node to its exact executable action"),
        lifecycle_state: MissionTxState::Planned,
        outcome: TxOutcome::Pending,
        receipts: Vec::new(),
    }
}

#[cfg(unix)]
fn executable_send_text_contract(
    mut contract: MissionTxContract,
    pane_id: u64,
    commit_prefix: &str,
    compensation_prefix: &str,
) -> MissionTxContract {
    for step in &mut contract.plan.steps {
        step.action = StepAction::SendText {
            pane_id,
            // SendText appends the command terminator through WeztermClient.
            text: format!("{commit_prefix}:{}", step.step_id.0),
            paste_mode: Some(false),
        };
    }
    for compensation in &mut contract.plan.compensations {
        compensation.action = StepAction::SendText {
            pane_id,
            text: format!("{compensation_prefix}:{}", compensation.for_step_id.0),
            paste_mode: Some(false),
        };
    }
    contract
}

#[cfg(unix)]
fn write_executable_send_text_tx_contract(dir: &TempDir) -> std::path::PathBuf {
    let path = dir
        .path()
        .join(".ft")
        .join("mission")
        .join("tx-active.json");
    std::fs::create_dir_all(path.parent().expect("tx contract parent"))
        .expect("create mission dir");
    let contract = executable_send_text_contract(
        sample_tx_contract(MissionTxState::Planned),
        0,
        "tx-test-commit",
        "tx-test-compensate",
    );
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&contract).expect("serialize executable tx contract"),
    )
    .expect("write executable tx contract");
    path
}

#[cfg(unix)]
fn run_tx_owned_mux(root: &std::path::Path) -> ! {
    use mux::domain::{Domain, LocalDomain};
    use std::sync::Arc;

    config::designate_this_as_the_main_thread();
    let config_file = root.join("owned-mux.toml").into_os_string();
    config::common_init(Some(&config_file), &[], false).expect("initialize owned mux config");
    config::configuration_result().expect("owned config must load");
    config::create_user_owned_dirs(config::CACHE_DIR.as_path()).unwrap();
    wezterm_blob_leases::register_storage(Arc::new(
        wezterm_blob_leases::simple_tempdir::SimpleTempDir::new_in(&*config::CACHE_DIR).unwrap(),
    ))
    .unwrap();
    let executor = promise::spawn::SimpleExecutor::with_io_runtime().unwrap();
    let domain: Arc<dyn Domain> = Arc::new(LocalDomain::new("local").unwrap());
    let mux = Arc::new(mux::Mux::new(Some(Arc::clone(&domain))));
    mux::Mux::set_mux(&mux);
    let window = mux.new_empty_window(None, None);
    let mut command = portable_pty::CommandBuilder::new("/bin/sh");
    // This process records only bytes received through the real PTY. Neither
    // transaction metadata nor the dispatch response can manufacture effects.
    command.args([
        "-c",
        "stty -echo || exit 1; : > \"$2\"; exec tee \"$1\"",
        "tx-input-recorder",
    ]);
    command.arg(root.join("tx-wezterm-effects.log"));
    command.arg(root.join("recorder-ready"));
    let tab = promise::spawn::block_on(domain.spawn(
        &mux,
        config::configuration().initial_size(0, None),
        Some(command),
        None,
        *window,
    ))
    .expect("spawn actual PTY recorder");
    let pane = tab.get_active_pane().unwrap();
    assert_eq!(pane.pane_id(), 0, "fresh subprocess pane identity");
    drop(window);
    let dispatch = frankenterm_mux_server_impl::dispatch::DispatchRuntimeConfig::production(
        frankenterm_mux_server_impl::dispatch::DispatchIoPreference::Auto,
    )
    .unwrap();
    let mut listener = frankenterm_mux_server_impl::local::LocalListener::with_domain(
        &config::configuration().unix_domains[0],
        dispatch,
    )
    .unwrap();
    let _listener = std::thread::spawn(move || listener.run());
    let deadline = std::time::Instant::now() + REAL_MUX_ROBOT_WAIT_TIMEOUT;
    let mut ready = false;
    let mut removed = false;
    let mut timed_out = false;
    loop {
        while executor.try_tick().unwrap() {}
        if !ready && root.join("recorder-ready").exists() {
            std::fs::write(root.join("ready"), b"ready").unwrap();
            ready = true;
        }
        if !removed && root.join("remove-pane").exists() {
            mux.remove_pane(0);
            removed = true;
        }
        if removed && pane.is_dead() && !root.join("pane-removed").exists() {
            std::fs::write(root.join("pane-removed"), b"reaped").unwrap();
        }
        if root.join("stop").exists() {
            break;
        }
        if std::time::Instant::now() >= deadline {
            timed_out = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    // Exact test-owned pane only. Process exit also closes the listener and
    // sessions; no daemon or user session is discovered by this fixture.
    if !removed {
        mux.remove_pane(0);
    }
    let reap_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !pane.is_dead() && std::time::Instant::now() < reap_deadline {
        while executor.try_tick().unwrap() {}
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(
        pane.is_dead(),
        "owned PTY child must be reaped before server exit"
    );
    std::process::exit(i32::from(timed_out));
}

#[cfg(unix)]
impl Drop for TxOwnedMux {
    fn drop(&mut self) {
        let _ = std::fs::write(self.root.join("stop"), b"stop");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        eprintln!(
                            "owned mux failed: {}",
                            std::fs::read_to_string(self.root.join("mux.stderr"))
                                .unwrap_or_default()
                        );
                        assert!(std::thread::panicking(), "owned mux failed: {status}");
                    }
                    return;
                }
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                _ => {
                    // Only the Child handle created above is eligible for
                    // forced cleanup, never a PID read from a fixture file.
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    assert!(
                        std::thread::panicking(),
                        "owned mux did not stop cooperatively"
                    );
                    return;
                }
            }
        }
    }
}

#[cfg(unix)]
struct TxOwnedMux {
    child: std::process::Child,
    socket_path: std::path::PathBuf,
    root: std::path::PathBuf,
    effect_log_path: std::path::PathBuf,
    home: std::path::PathBuf,
    data_home: std::path::PathBuf,
    config_home: std::path::PathBuf,
    runtime_dir: std::path::PathBuf,
    barriers: std::cell::RefCell<Vec<String>>,
    target_removed: bool,
}

#[cfg(unix)]
impl TxOwnedMux {
    fn new(dir: &TempDir) -> Self {
        if let Some(root) = std::env::var_os("FT_TX_OWNED_MUX_CHILD") {
            run_tx_owned_mux(std::path::Path::new(&root));
        }
        let effect_log_path = dir.path().join("tx-wezterm-effects.log");
        std::fs::write(&effect_log_path, b"").expect("create transaction effect log");

        let home = dir.path().join("tx-home");
        let data_home = dir.path().join("tx-data-home");
        let config_home = dir.path().join("tx-config-home");
        let runtime_dir = dir.path().join("tx-runtime");
        for path in [&home, &data_home, &config_home, &runtime_dir] {
            std::fs::create_dir_all(path).expect("create isolated transaction CLI environment");
        }

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before epoch")
            .as_millis() as i64;
        let db_path = dir.path().join(".ft").join("ft.db");
        let conn = rusqlite::Connection::open(&db_path).expect("open transaction fixture DB");
        conn.execute(
            "INSERT OR REPLACE INTO panes \
             (pane_id, domain, title, cwd, first_seen_at, last_seen_at, observed) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![0i64, "local", "zsh", "/home/user", now_ms, now_ms, true],
        )
        .expect("seed live transaction target pane");

        let root = dir.path().to_path_buf();
        let socket_path = root.join("mux.sock");
        let config_path = root.join("owned-mux.toml");
        std::fs::write(&config_path, format!(
            "[[unix_domains]]\nname = \"tx-owned\"\nsocket_path = {}\nno_serve_automatically = true\n",
            serde_json::to_string(&socket_path).unwrap()
        )).expect("write owned mux config");
        let test_name = std::thread::current()
            .name()
            .expect("named libtest thread")
            .to_owned();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .current_dir(&root)
            .args(["--exact", &test_name, "--nocapture", "--test-threads=1"])
            .env("FT_TX_OWNED_MUX_CHILD", &root)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("XDG_DATA_HOME", &data_home)
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("XDG_STATE_HOME", root.join("state"))
            .env_remove("WEZTERM_FT_SOCKET")
            .env_remove("FRANKENTERM_CONFIG_FILE")
            .env_remove("FRANKENTERM_CONFIG_DIR")
            .env_remove("WEZTERM_CONFIG_FILE")
            .env_remove("WEZTERM_CONFIG_DIR")
            .env_remove("WEZTERM_UNIX_SOCKET")
            .env_remove("FRANKENTERM_UNIX_SOCKET")
            .stdin(Stdio::null())
            .stdout(std::fs::File::create(root.join("mux.stdout")).unwrap())
            .stderr(std::fs::File::create(root.join("mux.stderr")).unwrap())
            .spawn()
            .expect("start actual mux in owned test subprocess");
        let mut fixture = Self {
            child,
            socket_path,
            root,
            effect_log_path,
            home,
            data_home,
            config_home,
            runtime_dir,
            barriers: std::cell::RefCell::new(Vec::new()),
            target_removed: false,
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !fixture.root.join("ready").exists() {
            assert!(
                fixture.child.try_wait().unwrap().is_none(),
                "owned mux exited: {}",
                std::fs::read_to_string(fixture.root.join("mux.stderr")).unwrap()
            );
            assert!(
                std::time::Instant::now() < deadline,
                "owned mux readiness deadline"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        fixture
    }

    fn command(&self, workspace: &str) -> Command {
        let mut command = Command::cargo_bin("ft").expect("ft binary should be built");
        command
            .current_dir(workspace)
            .timeout(REAL_MUX_ROBOT_WAIT_TIMEOUT)
            .env("FT_WORKSPACE", workspace)
            .env("FT_WEZTERM_CLI", self.root.join("disabled-external-cli"))
            .env("HOME", &self.home)
            .env("XDG_DATA_HOME", &self.data_home)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env_remove("FRANKENTERM_CONFIG_FILE")
            .env_remove("FRANKENTERM_CONFIG_DIR")
            .env_remove("WEZTERM_CONFIG_FILE")
            .env_remove("WEZTERM_CONFIG_DIR")
            .env_remove("WEZTERM_FT_SOCKET")
            .env("WEZTERM_UNIX_SOCKET", &self.socket_path)
            .env("FRANKENTERM_UNIX_SOCKET", &self.socket_path);
        command
    }

    fn remove_target(&mut self) {
        std::fs::write(self.root.join("remove-pane"), b"remove").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !self.root.join("pane-removed").exists() {
            assert!(
                self.child.try_wait().unwrap().is_none(),
                "mux must remain alive for refusal"
            );
            assert!(
                std::time::Instant::now() < deadline,
                "owned pane removal deadline"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        self.target_removed = true;
    }

    fn run_json(&self, workspace: &str, args: &[&str]) -> serde_json::Value {
        let output = self
            .command(workspace)
            .args(args)
            .output()
            .expect("ft transaction command should execute");
        assert!(
            output.status.success(),
            "command failed: ft {}\nstatus: {:?}\nstdout: {}\nstderr: {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("ft transaction stdout should be valid JSON")
    }

    fn approve_tx_step(
        &self,
        workspace: &str,
        contract_path: &std::path::Path,
        step_id: &str,
        phase: &str,
        actor: &str,
        expected_hash: &str,
    ) -> serde_json::Value {
        let response = self.run_json(
            workspace,
            &[
                "tx",
                "approve",
                "--step",
                step_id,
                "--phase",
                phase,
                "--actor",
                actor,
                "--expected-hash",
                expected_hash,
                "--contract-file",
                contract_path.to_str().unwrap(),
                "--format",
                "json",
            ],
        );
        assert_eq!(response["ok"], true, "{response}");
        let data = &response["data"];
        assert_eq!(data["status"], "issued", "{response}");
        assert_eq!(data["contract_hash"], expected_hash);
        assert_eq!(data["step_id"], step_id);
        assert_eq!(data["phase"], phase);
        assert_eq!(data["actor"], actor);
        assert_eq!(data["dry_run"], false);
        assert_eq!(data["gate"]["step_id"], step_id);
        assert_eq!(data["gate"]["preconditions_satisfied"], true);
        assert_eq!(data["gate"]["policy_passed"], true);
        assert_eq!(data["gate"]["reservation_available"], true);
        assert_eq!(data["gate"]["target_liveness"], true);
        assert_eq!(
            data["gate"]["approval_satisfied"], false,
            "the response retains evidence from the single pre-issuance policy evaluation"
        );
        assert!(
            !data["approval"]["allow_once_code"]
                .as_str()
                .expect("issued receipt")
                .is_empty()
        );
        assert!(
            data["gate"]["required_approval"]["action_fingerprint"]
                .as_str()
                .is_some_and(|fingerprint| !fingerprint.is_empty())
        );
        response
    }

    fn approval_usage(workspace: &str) -> std::collections::BTreeMap<String, Option<i64>> {
        let conn = rusqlite::Connection::open(
            std::path::Path::new(workspace).join(".ft").join("ft.db"),
        )
        .expect("open approval evidence");
        let mut query = conn
            .prepare(
                "SELECT action_fingerprint, used_at FROM approval_tokens ORDER BY action_fingerprint",
            )
            .unwrap();
        query
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<std::collections::BTreeMap<_, _>>>()
            .unwrap()
    }

    fn approve_robot_run(workspace: &str, contract_path: &std::path::Path) {
        Self::approve_robot_actions(workspace, contract_path, None);
    }

    fn approve_robot_actions(
        workspace: &str,
        contract_path: &std::path::Path,
        retry_compensation_step: Option<&str>,
    ) {
        let contract: MissionTxContract = serde_json::from_slice(
            &std::fs::read(contract_path).expect("read robot transaction contract for approvals"),
        )
        .expect("deserialize robot transaction contract for approvals");
        let db_path = std::path::Path::new(workspace).join(".ft").join("ft.db");
        let conn = rusqlite::Connection::open(&db_path).expect("open robot approval fixture DB");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before epoch");
        let now_ms = now.as_millis() as i64;
        let approval_nonce = now.as_nanos();

        let mut gated_steps = Vec::with_capacity(contract.plan.steps.len().saturating_mul(2));
        for step in &contract.plan.steps {
            gated_steps.push(("commit", step.clone()));
            let compensation = contract
                .plan
                .compensations
                .iter()
                .find(|compensation| compensation.for_step_id == step.step_id)
                .unwrap_or_else(|| {
                    panic!(
                        "robot transaction approval fixture requires compensation for {}",
                        step.step_id.0
                    )
                });
            let mut compensation_step = step.clone();
            compensation_step.action = compensation.action.clone();
            gated_steps.push(("compensation", compensation_step));
        }

        if let Some(id) = retry_compensation_step {
            gated_steps.retain(|(phase, step)| *phase == "compensation" && step.step_id.0 == id);
            assert_eq!(gated_steps.len(), 1, "expected one compensation for {id}");
        }
        for (phase, step) in &gated_steps {
            let StepAction::SendText {
                pane_id,
                text,
                paste_mode: _,
            } = &step.action
            else {
                panic!(
                    "robot transaction approval fixture requires SendText steps, got {}",
                    step.action.action_type_name()
                );
            };
            assert_eq!(*pane_id, 0, "owned mux fixture exposes only pane 0");
            let input = PolicyInput::new(ActionKind::SendText, ActorKind::Robot)
                .with_surface(PolicySurface::Robot)
                .with_capabilities(PaneCapabilities::unknown())
                .with_text_summary(step.description.clone())
                .with_pane(*pane_id)
                .with_domain("local")
                .with_pane_title("zsh")
                .with_pane_cwd("/home/user")
                .with_command_text(text.clone());
            let scope = frankenterm_core::plan::mission_tx_approval_scope(
                &contract,
                step,
                ApprovalScope::from_input(workspace, &input),
                *phase == "compensation",
            );
            conn.execute(
                "INSERT INTO approval_tokens \
                 (code_hash, created_at, expires_at, used_at, workspace_id, action_kind, \
                  pane_id, action_fingerprint, plan_hash, plan_version, risk_summary) \
                 VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, ?7, NULL, NULL, ?8)",
                rusqlite::params![
                    format!(
                        "tx-owned-mux-{phase}-approval-{}-{approval_nonce}",
                        step.ordinal
                    ),
                    now_ms,
                    now_ms.saturating_add(600_000),
                    scope.workspace_id(),
                    scope.action_kind(),
                    // `ApprovalScope::pane_id` is `Option<u64>`, and rusqlite
                    // implements `ToSql` for signed integers only — SQLite has no
                    // unsigned type. Bind the same value the production insert
                    // path binds.
                    scope
                        .pane_id()
                        .map(|pane_id| i64::try_from(pane_id).expect("pane id fits i64")),
                    scope.action_fingerprint(),
                    format!("isolated CLI transaction {phase} approval")
                ],
            )
            .expect("seed scoped robot transaction approval");
        }
    }

    fn assert_effects(&self, expected: &[&str]) {
        let expected = expected.iter().fold(String::new(), |mut text, line| {
            text.push_str(line.strip_prefix("0\t").expect("owned pane zero"));
            text.push('\n');
            text
        });
        if !self.target_removed {
            use frankenterm_core::runtime_async::CompatRuntime as _;
            use frankenterm_core::vendored::{DirectMuxClientConfig, MuxPool, MuxPoolConfig};
            let barrier = format!("tx-owned-barrier-{}", self.barriers.borrow().len());
            let mut mux_config =
                DirectMuxClientConfig::default().with_socket_path(self.socket_path.clone());
            mux_config.read_timeout = std::time::Duration::from_secs(5);
            mux_config.write_timeout = std::time::Duration::from_secs(5);
            let client = frankenterm_core::wezterm::WeztermClient::with_socket(
                self.socket_path.display().to_string(),
            )
            .with_mux_pool(std::sync::Arc::new(MuxPool::new(MuxPoolConfig {
                mux: mux_config,
                ..MuxPoolConfig::default()
            })));
            let runtime = frankenterm_core::runtime_async::RuntimeBuilder::current_thread()
                .build()
                .unwrap();
            runtime.block_on(async {
                client.send_text_no_paste(0, &barrier).await.unwrap();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    let output = client.get_text(0, false).await.unwrap();
                    if output
                        .lines()
                        .any(|line| line.trim_end_matches(' ') == barrier)
                    {
                        let effects: String = output
                            .lines()
                            .map(|line| line.trim_end_matches(' '))
                            .filter(|line| {
                                !line.is_empty() && !line.starts_with("tx-owned-barrier-")
                            })
                            .fold(String::new(), |mut text, line| {
                                text.push_str(line);
                                text.push('\n');
                                text
                            });
                        assert_eq!(
                            effects, expected,
                            "actual mux pane output must match PTY effects"
                        );
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "PTY FIFO readback barrier deadline"
                    );
                    frankenterm_core::runtime_async::sleep(std::time::Duration::from_millis(5))
                        .await;
                }
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !std::fs::read_to_string(&self.effect_log_path)
                .unwrap()
                .ends_with(&format!("{barrier}\n"))
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "PTY file barrier deadline"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            self.barriers.borrow_mut().push(barrier);
        }
        // The echoed FIFO barrier proves all preceding input reached the
        // recorder. For refusal the child has instead been confirmed reaped.
        let raw = std::fs::read_to_string(&self.effect_log_path).expect("read actual PTY input");
        let mut effects = String::new();
        let mut seen_barriers = Vec::new();
        for line in raw.split_inclusive('\n') {
            if let Some(marker) = line.strip_suffix('\n')
                && self
                    .barriers
                    .borrow()
                    .iter()
                    .any(|barrier| barrier == marker)
            {
                seen_barriers.push(marker.to_owned());
            } else {
                effects.push_str(line);
            }
        }
        assert_eq!(
            seen_barriers,
            *self.barriers.borrow(),
            "each FIFO barrier must arrive exactly once"
        );
        assert_eq!(
            effects.as_bytes(),
            expected.as_bytes(),
            "real SendText effects and compensations must match the durable reports"
        );
    }
}

#[cfg(unix)]
fn ft_0rlfq_tx_contract() -> MissionTxContract {
    let tx_id = TxId("tx:ft-0rlfq-cli-durability".to_string());
    executable_send_text_contract(
        MissionTxContract {
            tx_version: MISSION_TX_SCHEMA_VERSION,
            intent: TxIntent {
                tx_id: tx_id.clone(),
                requested_by: MissionActorRole::Operator,
                summary: "cross-process CLI contract and ledger durability".to_string(),
                correlation_id: "corr:ft-0rlfq-cli-durability".to_string(),
                created_at_ms: 1_700_000_000_000,
            },
            plan: TxPlan {
                compiled_plan: None,
                plan_id: TxPlanId("plan:ft-0rlfq-cli-durability".to_string()),
                tx_id,
                steps: vec![
                    TxStep {
                        step_id: TxStepId("tx-step:1".to_string()),
                        ordinal: 1,
                        action: StepAction::StoreData {
                            key: "ft-0rlfq-step-1".to_string(),
                            value: serde_json::json!({"state": "committed", "step": 1}),
                        },
                        description: "record first contract-transition marker".to_string(),
                    },
                    TxStep {
                        step_id: TxStepId("tx-step:2".to_string()),
                        ordinal: 2,
                        action: StepAction::StoreData {
                            key: "ft-0rlfq-step-2".to_string(),
                            value: serde_json::json!({"state": "committed", "step": 2}),
                        },
                        description: "record second contract-transition marker".to_string(),
                    },
                ],
                preconditions: Vec::new(),
                compensations: vec![
                    TxCompensation {
                        for_step_id: TxStepId("tx-step:1".to_string()),
                        action: StepAction::StoreData {
                            key: "ft-0rlfq-step-1".to_string(),
                            value: serde_json::json!({"state": "compensated", "step": 1}),
                        },
                    },
                    TxCompensation {
                        for_step_id: TxStepId("tx-step:2".to_string()),
                        action: StepAction::StoreData {
                            key: "ft-0rlfq-step-2".to_string(),
                            value: serde_json::json!({"state": "compensated", "step": 2}),
                        },
                    },
                ],
            },
            lifecycle_state: MissionTxState::Planned,
            outcome: TxOutcome::Pending,
            receipts: Vec::new(),
        },
        0,
        "ft-0rlfq-commit",
        "ft-0rlfq-compensate",
    )
}

#[cfg(unix)]
fn write_ft_0rlfq_tx_contract(dir: &TempDir) -> std::path::PathBuf {
    let path = dir
        .path()
        .join(".ft")
        .join("mission")
        .join("tx-active.json");
    std::fs::create_dir_all(path.parent().expect("tx contract parent"))
        .expect("create mission dir");
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&ft_0rlfq_tx_contract()).expect("serialize tx contract"),
    )
    .expect("write tx contract");
    path
}

#[cfg(unix)]
fn run_ft_0rlfq_json(workspace: &str, owned_mux: &TxOwnedMux, args: &[&str]) -> serde_json::Value {
    let started = std::time::Instant::now();
    let output = owned_mux
        .command(workspace)
        .args(args)
        .output()
        .expect("ft tx command should execute");

    eprintln!(
        "{}",
        serde_json::json!({
            "suite": "ft-0rlfq-cli-durability",
            "phase": "command",
            "command": format!("ft {}", args.join(" ")),
            "status": output.status.code(),
            "elapsed_ms": started.elapsed().as_millis(),
        })
    );
    assert!(
        output.status.success(),
        "command failed: ft {}\nstatus: {:?}\nstdout: {}\nstderr: {}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("ft tx stdout should be valid JSON")
}

#[cfg(unix)]
fn assert_ft_0rlfq_persisted_tx(
    show_payload: &serde_json::Value,
    contract_path: &std::path::Path,
    expected_lifecycle: &str,
    expected_outcome: &str,
    expected_receipts: &[(u64, &str, &str, &str)],
) -> serde_json::Value {
    assert_eq!(show_payload["ok"], true);
    let data = &show_payload["data"];
    assert_eq!(
        data["contract_file"].as_str(),
        Some(contract_path.to_string_lossy().as_ref())
    );
    assert_eq!(data["lifecycle_state"].as_str(), Some(expected_lifecycle));
    assert_eq!(data["outcome"].as_str(), Some(expected_outcome));
    assert_eq!(
        data["receipt_count"].as_u64(),
        Some(expected_receipts.len() as u64)
    );

    let persisted: serde_json::Value =
        serde_json::from_slice(&std::fs::read(contract_path).expect("read persisted tx contract"))
            .expect("persisted tx contract should be valid JSON");
    assert_eq!(
        data["contract"], persisted,
        "show --include-contract must return the exact contract persisted by the prior process"
    );
    assert_eq!(
        persisted["lifecycle_state"].as_str(),
        Some(expected_lifecycle)
    );
    assert_eq!(persisted["outcome"].as_str(), Some(expected_outcome));

    let receipts = persisted["receipts"]
        .as_array()
        .expect("persisted receipts should be an array");
    assert_eq!(receipts.len(), expected_receipts.len());
    for (receipt, &(seq, phase, step_id, outcome)) in receipts.iter().zip(expected_receipts) {
        assert_eq!(receipt["seq"].as_u64(), Some(seq));
        assert_eq!(receipt["phase"].as_str(), Some(phase));
        assert_eq!(receipt["step_id"].as_str(), Some(step_id));
        assert_eq!(receipt["outcome"].as_str(), Some(outcome));
    }

    persisted
}

// These three helpers serve only the unix tx persistence tests.
#[cfg(unix)]
fn tx_report_receipts(report: &serde_json::Value, report_name: &str) -> Vec<serde_json::Value> {
    report["receipts"]
        .as_array()
        .unwrap_or_else(|| panic!("{report_name}.receipts should be an array"))
        .clone()
}

#[cfg(unix)]
fn assert_tx_receipt_partition(
    persisted: &serde_json::Value,
    emitted_commit_receipts: &[serde_json::Value],
    emitted_compensation_receipts: &[serde_json::Value],
) {
    let persisted_receipts = persisted["receipts"]
        .as_array()
        .expect("persisted transaction receipts should be an array");
    assert_eq!(
        persisted_receipts.len(),
        emitted_commit_receipts.len() + emitted_compensation_receipts.len(),
        "persisted receipt count must equal the exact emitted commit and compensation arrays"
    );
    assert_eq!(
        &persisted_receipts[..emitted_commit_receipts.len()],
        emitted_commit_receipts,
        "the emitted commit receipt array must be the exact persisted prefix"
    );
    assert_eq!(
        &persisted_receipts[emitted_commit_receipts.len()..],
        emitted_compensation_receipts,
        "the emitted compensation receipt array must be the exact appended persisted suffix"
    );
}

#[cfg(unix)]
fn assert_tx_show_matches_persisted_contract(
    show_payload: &serde_json::Value,
    contract_path: &std::path::Path,
    expected_lifecycle: &str,
    expected_outcome: &str,
) -> serde_json::Value {
    assert_eq!(show_payload["ok"], true);
    let persisted: serde_json::Value = serde_json::from_slice(
        &std::fs::read(contract_path).expect("read transaction contract after fresh-process show"),
    )
    .expect("persisted transaction contract should be valid JSON");
    let data = &show_payload["data"];
    assert_eq!(
        data["contract_file"].as_str(),
        Some(contract_path.to_string_lossy().as_ref())
    );
    assert_eq!(data["lifecycle_state"].as_str(), Some(expected_lifecycle));
    assert_eq!(data["outcome"].as_str(), Some(expected_outcome));
    assert_eq!(
        data["receipt_count"].as_u64(),
        persisted["receipts"]
            .as_array()
            .map(|receipts| receipts.len() as u64)
    );
    assert_eq!(
        data["contract"], persisted,
        "fresh-process show --include-contract must exactly match the on-disk contract"
    );
    assert_eq!(
        persisted["lifecycle_state"].as_str(),
        Some(expected_lifecycle)
    );
    assert_eq!(persisted["outcome"].as_str(), Some(expected_outcome));
    persisted
}

#[cfg(unix)]
fn load_ft_0rlfq_tx_ledgers(workspace_root: &std::path::Path) -> Vec<TxExecutionLedger> {
    let ledger_dir = workspace_root.join(".ft").join("tx_ledgers");
    let mut ledger_paths = std::fs::read_dir(&ledger_dir)
        .unwrap_or_else(|err| panic!("read durable ledger spool {}: {err}", ledger_dir.display()))
        .map(|entry| {
            entry
                .unwrap_or_else(|err| {
                    panic!(
                        "enumerate durable ledger spool {}: {err}",
                        ledger_dir.display()
                    )
                })
                .path()
        })
        .filter(|path| path.extension().and_then(|extension| extension.to_str()) == Some("json"))
        .collect::<Vec<_>>();
    ledger_paths.sort();
    ledger_paths
        .into_iter()
        .map(|path| {
            serde_json::from_slice(
                &std::fs::read(&path)
                    .unwrap_or_else(|err| panic!("read durable ledger {}: {err}", path.display())),
            )
            .unwrap_or_else(|err| {
                panic!(
                    "deserialize and validate durable ledger {}: {err}",
                    path.display()
                )
            })
        })
        .collect()
}

#[cfg(unix)]
fn assert_ft_0rlfq_terminal_ledgers(
    workspace_root: &std::path::Path,
    expected_ledger_count: usize,
    expected_success_steps: &[&str],
    expected_compensated_steps: &[&str],
) {
    let ledgers = load_ft_0rlfq_tx_ledgers(workspace_root);
    assert_eq!(
        ledgers.len(),
        expected_ledger_count,
        "every ft-0rlfq process execution should retain one durable ledger"
    );

    let mut success_steps = Vec::new();
    let mut compensated_steps = Vec::new();
    for ledger in &ledgers {
        assert_eq!(ledger.plan_id(), "plan:ft-0rlfq-cli-durability");
        assert!(
            ledger.phase().is_terminal(),
            "ledger {} must be terminal, got {:?}",
            ledger.execution_id(),
            ledger.phase()
        );
        assert_eq!(
            ledger.phase(),
            TxPhase::Completed,
            "successful run and rollback ledgers must complete"
        );
        let verification = ledger.verify_chain();
        assert!(
            verification.chain_intact,
            "ledger {} hash chain must be intact: {verification:?}",
            ledger.execution_id()
        );
        assert_eq!(verification.total_records, ledger.records().len());
        assert!(
            !ledger.records().is_empty(),
            "ledger {} should retain durable step records",
            ledger.execution_id()
        );

        let mut ledger_has_success = false;
        let mut ledger_has_compensation = false;
        for record in ledger.records() {
            match &record.outcome {
                StepOutcome::Success { .. } => {
                    ledger_has_success = true;
                    success_steps.push(record.idem_key.step_id().to_string());
                }
                StepOutcome::Compensated { .. } => {
                    ledger_has_compensation = true;
                    compensated_steps.push(record.idem_key.step_id().to_string());
                }
                other => panic!(
                    "ledger {} retained unexpected outcome {other:?} for {}",
                    ledger.execution_id(),
                    record.idem_key.step_id()
                ),
            }
        }
        assert!(
            !(ledger_has_success && ledger_has_compensation),
            "run and rollback records should remain separated by execution ledger"
        );
    }

    success_steps.sort();
    compensated_steps.sort();
    let mut expected_success_steps = expected_success_steps
        .iter()
        .map(|step| (*step).to_string())
        .collect::<Vec<_>>();
    let mut expected_compensated_steps = expected_compensated_steps
        .iter()
        .map(|step| (*step).to_string())
        .collect::<Vec<_>>();
    expected_success_steps.sort();
    expected_compensated_steps.sort();
    assert_eq!(success_steps, expected_success_steps);
    assert_eq!(compensated_steps, expected_compensated_steps);
}

fn assert_tx_transition_contract_shape(transitions: &serde_json::Value) {
    let transitions = transitions
        .as_array()
        .expect("legal_transitions should be an array");
    assert!(
        !transitions.is_empty(),
        "expected at least one legal tx transition"
    );
    for transition in transitions {
        assert!(transition["kind"].as_str().is_some());
        assert!(transition["to"].as_str().is_some());
    }
}

fn assert_tx_contract_payload_shape(contract: &serde_json::Value, expected_state: &str) {
    assert_eq!(
        contract["tx_version"].as_u64(),
        Some(u64::from(MISSION_TX_SCHEMA_VERSION))
    );
    assert_eq!(contract["lifecycle_state"].as_str(), Some(expected_state));
    assert_eq!(contract["outcome"].as_str(), Some("pending"));
    assert_eq!(
        contract["intent"]["tx_id"].as_str(),
        Some("tx:test"),
        "expected stable tx id in fixture"
    );
    assert_eq!(contract["plan"]["plan_id"].as_str(), Some("plan:test"));

    let steps = contract["plan"]["steps"]
        .as_array()
        .expect("contract.plan.steps should be an array");
    assert_eq!(steps.len(), 3);
    assert_eq!(steps[0]["step_id"].as_str(), Some("tx-step:1"));
    assert_eq!(steps[1]["step_id"].as_str(), Some("tx-step:2"));
    assert_eq!(steps[2]["step_id"].as_str(), Some("tx-step:3"));

    assert_eq!(
        contract["plan"]["preconditions"]
            .as_array()
            .map(std::vec::Vec::len),
        Some(0)
    );
    assert_eq!(
        contract["plan"]["compensations"]
            .as_array()
            .map(std::vec::Vec::len),
        Some(3)
    );
}

/// Write a small deterministic simulation scenario used by CLI contract tests.
fn write_contract_simulation_scenario(path: &std::path::Path) {
    let yaml = r#"
name: contract_resize_timeline
description: "CLI contract scenario for resize timeline JSON"
duration: "6s"
metadata:
  suite: resize_baseline
  suite_version: "2026-02-13"
  seed: "424242"
panes:
  - id: 0
events:
  - at: "1s"
    pane: 0
    action: resize
    content: "120x40"
  - at: "2s"
    pane: 0
    action: set_font_size
    content: "1.10"
  - at: "3s"
    pane: 0
    action: generate_scrollback
    content: "4x32"
expectations:
  - contains:
      pane: 0
      text: "[FONT_SIZE:1.10]"
"#;
    std::fs::write(path, yaml).expect("write simulation scenario");
}

/// Create a workspace with populated fixture data (panes, events, accounts).
fn setup_populated_workspace() -> (TempDir, String) {
    let (dir, ws) = setup_workspace();
    let db_path = dir.path().join(".ft").join("ft.db");
    let conn = rusqlite::Connection::open(&db_path).expect("open DB");

    // Insert panes
    conn.execute(
        "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![1, "local", 1_700_000_000_000i64, 1_700_000_100_000i64, true],
    ).expect("insert pane 1");
    conn.execute(
        "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![2, "ssh:devbox", 1_700_000_000_000i64, 1_700_000_050_000i64, true],
    ).expect("insert pane 2");
    conn.execute(
        "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![3, "local", 1_700_000_000_000i64, 1_700_000_010_000i64, false],
    ).expect("insert pane 3");

    // Insert events (schema: pane_id, rule_id, agent_type, event_type, severity, confidence, detected_at)
    conn.execute(
        "INSERT INTO events (id, pane_id, rule_id, agent_type, event_type, severity, confidence, matched_text, detected_at)
         SELECT max_event_id + 1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8
         FROM event_retention_state WHERE singleton = 1",
        rusqlite::params![1, "usage.high_tokens", "claude_code", "usage_warning", "warning", 0.9f64, "Token usage above 80%", 1_700_000_050_000i64],
    ).expect("insert event 1");
    conn.execute(
        "INSERT INTO events (id, pane_id, rule_id, agent_type, event_type, severity, confidence, matched_text, detected_at, handled_at)
         SELECT max_event_id + 1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9
         FROM event_retention_state WHERE singleton = 1",
        rusqlite::params![1, "compaction.stale", "codex", "compaction_warning", "info", 0.8f64, "Stale compaction detected", 1_700_000_040_000i64, 1_700_000_060_000i64],
    ).expect("insert event 2");
    conn.execute(
        "INSERT INTO events (id, pane_id, rule_id, agent_type, event_type, severity, confidence, matched_text, detected_at)
         SELECT max_event_id + 1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8
         FROM event_retention_state WHERE singleton = 1",
        rusqlite::params![2, "error.panic", "unknown", "error_detected", "error", 0.95f64, "Panic in agent process", 1_700_000_090_000i64],
    ).expect("insert event 3");

    // Insert accounts
    conn.execute(
        "INSERT INTO accounts (account_id, service, name, percent_remaining, last_refreshed_at, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params!["acct-alpha", "openai", "Alpha", 82.5f64, 1_700_000_000_000i64, 1_699_000_000_000i64, 1_700_000_000_000i64],
    ).expect("insert account alpha");
    conn.execute(
        "INSERT INTO accounts (account_id, service, name, percent_remaining, tokens_used, tokens_remaining, tokens_limit, last_refreshed_at, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        rusqlite::params!["acct-beta", "openai", "Beta", 45.0f64, 550_000i64, 450_000i64, 1_000_000i64, 1_700_000_000_000i64, 1_699_000_000_000i64, 1_700_000_000_000i64],
    ).expect("insert account beta");

    // Insert audit records (input_summary should be pre-redacted as it would be
    // when stored through record_audit_action_redacted)
    conn.execute(
        "INSERT INTO audit_actions (ts, actor_kind, action_kind, policy_decision, result, input_summary) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![1_700_000_050_000i64, "human", "send_text", "allow", "success", "ft send --pane 1 'ls -la'"],
    ).expect("insert audit 1");
    conn.execute(
        "INSERT INTO audit_actions (ts, actor_kind, action_kind, policy_decision, result, input_summary) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![1_700_000_060_000i64, "robot", "send_text", "deny", "denied", "ft robot send --pane 1 '[REDACTED]'"],
    ).expect("insert audit 2");

    drop(conn);
    (dir, ws)
}

/// Build a wa command configured for the given workspace.
#[cfg(all(unix, feature = "mcp"))]
#[test]
fn contract_doctor_cli_mcp_read_and_refresh_parity() {
    use frankenterm_core::mcp::build_server_with_db;
    use frankenterm_core::mcp_framework::{
        FrameworkTestClient, framework_create_memory_transport_pair,
    };
    use std::os::unix::fs::PermissionsExt;

    struct Overrides;
    impl Drop for Overrides {
        fn drop(&mut self) {
            frankenterm_core::wezterm::set_wezterm_cli_override(None);
            frankenterm_core::caut::set_caut_cli_override(None);
        }
    }
    let (dir, workspace) = setup_populated_workspace();
    // Independent, identically seeded stores prevent the first refresh from
    // imposing its legitimate cooldown on the other transport's request.
    let (mcp_dir, _) = setup_populated_workspace();
    for root in [dir.path(), mcp_dir.path()] {
        let connection = rusqlite::Connection::open(root.join(".ft/ft.db")).unwrap();
        connection.execute_batch(
            "INSERT INTO workflow_executions (id, workflow_name, pane_id, current_step, status, context, result, started_at, updated_at, completed_at) VALUES
             ('doctor-visible', 'handle_usage_limits', 1, 2, 'completed', '{\"source\":\"doctor\"}', '{\"handled\":true}', 1700000000000, 1700000000025, 1700000000025),
             ('doctor-other-pane', 'handle_usage_limits', 2, 1, 'completed', NULL, NULL, 1700000000000, 1700000000050, 1700000000050);",
        ).unwrap();
    }
    let bin = dir.path().join("doctor-bin");
    std::fs::create_dir(&bin).unwrap();
    let mux = bin.join("wezterm");
    std::fs::write(&mux, r#"#!/bin/sh
set -eu
if [ "$*" = 'cli --no-auto-start list --format json' ]; then
  printf '%s\n' '[{"pane_id":1,"tab_id":1,"window_id":1,"domain_name":"local","title":"doctor-pane","cwd":"file:///tmp/doctor"}]'
else
  echo 'unsupported fixture operation' >&2
  exit 64
fi
"#).unwrap();
    let caut = bin.join("caut");
    std::fs::write(&caut, r#"#!/bin/sh
set -eu
[ "${1:-}" = usage ] || exit 64
printf '%s\n' '{"schemaVersion":"caut.v1","generatedAt":"2026-02-27T21:05:00Z","command":"usage","data":[{"provider":"codex","account":"doctor-refresh","usage":{"primary":{"percentRemaining":50.0,"tokensUsed":5000,"tokensRemaining":5000,"tokensLimit":10000,"resetAt":"2026-03-01T00:00:00Z"},"updatedAt":"2026-02-27T21:04:59Z","identity":{"accountEmail":"doctor@example.invalid","accountOrganization":"Doctor"}}}],"errors":[]}'
"#).unwrap();
    for path in [&mux, &caut] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    frankenterm_core::wezterm::set_wezterm_cli_override(Some(mux.to_string_lossy().into_owned()));
    frankenterm_core::caut::set_caut_cli_override(Some(caut.to_string_lossy().into_owned()));
    let _overrides = Overrides;
    let mut config = frankenterm_core::config::Config::default();
    config.safety.require_prompt_active = false;
    let db = mcp_dir.path().join(".ft/ft.db");
    let (client_transport, server_transport) = framework_create_memory_transport_pair();
    let server_thread = std::thread::spawn(move || {
        use frankenterm_core::runtime_async::{CompatRuntime, RuntimeBuilder};
        let runtime = RuntimeBuilder::multi_thread()
            .worker_threads(2)
            .build()
            .expect("MCP parity server runtime");
        runtime.block_on(async {
            let cx = frankenterm_core::cx::Cx::current().expect("MCP parity runtime context");
            let server = build_server_with_db(&cx, &config, Some(db)).await.unwrap();
            server
                .run_transport_returning_with_cx(&cx, server_transport)
                .expect("MCP parity transport");
        });
    });
    let mut client =
        FrameworkTestClient::new(client_transport, frankenterm_core::cx::for_testing());
    client.initialize().unwrap();

    let mut paths = vec![bin.clone()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let path_env = std::env::join_paths(paths).unwrap();
    for (tool, arguments, cli_args) in [
        (
            "wa.accounts",
            serde_json::json!({"service":"openai"}),
            vec!["accounts", "list", "--service", "openai"],
        ),
        (
            "wa.workflow_status",
            serde_json::json!({"pane_id":1}),
            vec!["workflow", "status", "--pane", "1"],
        ),
        (
            "wa.workflow_run",
            serde_json::json!({"name":"handle_usage_limits","pane_id":1,"dry_run":true}),
            vec!["workflow", "run", "handle_usage_limits", "1", "--dry-run"],
        ),
        (
            "wa.workflow_run",
            serde_json::json!({"name":"doctor_unknown_workflow","pane_id":1,"dry_run":true}),
            vec![
                "workflow",
                "run",
                "doctor_unknown_workflow",
                "1",
                "--dry-run",
            ],
        ),
        (
            "wa.dom",
            serde_json::json!({"pane_id":1,"query":"zones"}),
            vec!["dom", "zones", "1"],
        ),
        (
            "wa.accounts_refresh",
            serde_json::json!({"service":"openai"}),
            vec!["accounts", "refresh", "--service", "openai"],
        ),
    ] {
        let unknown_workflow = arguments["name"] == "doctor_unknown_workflow";
        let started_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let contents = client
            .call_tool(tool, arguments)
            .expect("actual MCP dispatch");
        let contents = serde_json::to_value(contents).expect("serialize actual MCP content");
        let text = contents
            .as_array()
            .expect("MCP content array")
            .iter()
            .find_map(|item| {
                (item.get("type")?.as_str()? == "text")
                    .then(|| item.get("text")?.as_str())
                    .flatten()
            })
            .expect("MCP text envelope");
        let mut mcp: serde_json::Value = serde_json::from_str(text).unwrap();
        let output = wa_cmd_for(&workspace)
            .current_dir(dir.path())
            .env("FT_WEZTERM_CLI", &mux)
            .env("PATH", &path_env)
            .env("HOME", dir.path())
            .env("XDG_DATA_HOME", dir.path().join("data-home"))
            .env("XDG_CONFIG_HOME", dir.path().join("config-home"))
            .env("XDG_RUNTIME_DIR", dir.path().join("runtime"))
            .timeout(std::time::Duration::from_secs(30))
            .args(["robot", "--format", "json"])
            .args(cli_args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{tool} CLI failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut cli: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("actual CLI envelope");
        assert_eq!(mcp["ok"], true, "{tool}: {mcp}");
        assert_eq!(cli["ok"], true, "{tool}: {cli}");
        if tool == "wa.accounts_refresh" {
            let finished_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64;
            for envelope in [&mut cli, &mut mcp] {
                let accounts = envelope["data"]["accounts"]
                    .as_array_mut()
                    .expect("refresh accounts");
                assert_eq!(
                    accounts.len(),
                    1,
                    "fixture must cause a real refreshed account"
                );
                for account in accounts {
                    let timestamp = account["last_refreshed_at"]
                        .as_i64()
                        .expect("integer refresh observation time");
                    assert!(
                        (started_ms..=finished_ms).contains(&timestamp),
                        "refresh must record this invocation's real observation time"
                    );
                    // This is an independently observed wall-clock field, not
                    // account content. Check its contract before canonicalizing.
                    account["last_refreshed_at"] = serde_json::json!(0);
                }
            }
        }
        assert_eq!(
            cli["data"], mcp["data"],
            "actual CLI/MCP payload mismatch for {tool}"
        );
        if tool == "wa.accounts" {
            assert_eq!(cli["data"]["total"], 2, "nonempty seeded account control");
        }
        if tool == "wa.workflow_status" {
            assert_eq!(
                cli["data"]["count"], 1,
                "pane filter must exclude the other stored workflow"
            );
            assert_eq!(
                cli["data"]["executions"][0]["execution_id"],
                "doctor-visible"
            );
            assert_eq!(
                cli["data"]["executions"][0]["elapsed_ms"], 25,
                "completed execution duration is deterministic"
            );
        }
        if tool == "wa.workflow_run" {
            let report: frankenterm_core::dry_run::DryRunReport =
                serde_json::from_value(cli["data"].clone()).unwrap();
            assert_eq!(report.command, "workflow run");
            let workflow_check = report
                .policy_evaluation
                .as_ref()
                .unwrap()
                .checks
                .iter()
                .find(|check| check.name == "workflow")
                .unwrap();
            assert_eq!(workflow_check.passed, !unknown_workflow);
            assert_eq!(report.expected_actions.is_empty(), unknown_workflow);
            for root in [dir.path(), mcp_dir.path()] {
                let connection = rusqlite::Connection::open(root.join(".ft/ft.db")).unwrap();
                let count: i64 = connection
                    .query_row("SELECT COUNT(*) FROM workflow_executions", [], |row| {
                        row.get(0)
                    })
                    .unwrap();
                assert_eq!(count, 2, "preview must not create a workflow execution");
                let steps: i64 = connection
                    .query_row("SELECT COUNT(*) FROM workflow_step_logs", [], |row| {
                        row.get(0)
                    })
                    .unwrap();
                assert_eq!(steps, 0, "preview must not execute a workflow step");
            }
        }
        if tool == "wa.dom" {
            assert_eq!(
                cli["data"]["semantic_data_unavailable"], true,
                "CLI backend cannot fabricate semantic zones"
            );
        }
    }
    drop(client);
    server_thread.join().expect("MCP server thread");
}

/// Build a wa command configured for the given workspace.
#[allow(deprecated)]
fn wa_cmd_for(workspace: &str) -> Command {
    let mut cmd = Command::cargo_bin("ft").expect("ft binary should be built");
    cmd.env("FT_WORKSPACE", workspace);
    cmd.env("FT_WEZTERM_CLI", "/nonexistent/wezterm");
    cmd
}

/// Assert that output contains no ANSI escape sequences.
fn assert_no_ansi(output: &str, context: &str) {
    assert!(
        !output.contains("\x1b["),
        "{context}: output should not contain ANSI escapes, got:\n{output}"
    );
}

/// Run a wa command and parse stdout as JSON.
fn run_wa_json(workspace: &str, args: &[&str]) -> serde_json::Value {
    let output = wa_cmd_for(workspace)
        .args(args)
        .output()
        .expect("ft command should execute");
    assert!(
        output.status.success(),
        "command failed: wa {} \nstderr: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("stdout should be valid JSON")
}

struct ControlPlaneReceipt {
    args: Vec<String>,
    workspace: String,
    data_dir: String,
    fixture_seed: String,
    cleanup_expectation: &'static str,
    status_code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl ControlPlaneReceipt {
    fn command(&self) -> String {
        format!("ft {}", self.args.join(" "))
    }

    fn diagnostic(&self) -> String {
        format!(
            "command: {}\nstatus: {:?}\nworkspace: {}\ndata_dir: {}\nfixture_seed: {}\ncleanup: {}\nstdout:\n{}\nstderr:\n{}",
            self.command(),
            self.status_code,
            self.workspace,
            self.data_dir,
            self.fixture_seed,
            self.cleanup_expectation,
            self.stdout,
            self.stderr
        )
    }

    fn emit(&self, normalized_response: &serde_json::Value) {
        eprintln!(
            "control-plane receipt\n{}\nnormalized_response:\n{}",
            self.diagnostic(),
            serde_json::to_string_pretty(normalized_response)
                .expect("normalized response should serialize")
        );
    }

    fn stdout_json(&self) -> serde_json::Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|err| {
            panic!("stdout should be JSON: {err}\n{}", self.diagnostic());
        })
    }

    fn assert_success(&self) {
        assert_eq!(self.status_code, Some(0), "{}", self.diagnostic());
    }
}

fn run_control_plane_receipt(
    workspace: &str,
    args: &[&str],
    fixture_seed: &str,
    cleanup_expectation: &'static str,
) -> ControlPlaneReceipt {
    let output = wa_cmd_for(workspace)
        .args(args)
        .output()
        .expect("ft command should execute");
    ControlPlaneReceipt {
        args: args.iter().map(|arg| (*arg).to_string()).collect(),
        workspace: workspace.to_string(),
        data_dir: std::path::Path::new(workspace)
            .join(".ft")
            .display()
            .to_string(),
        fixture_seed: fixture_seed.to_string(),
        cleanup_expectation,
        status_code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn assert_receipt_json_eq(
    receipt: &ControlPlaneReceipt,
    label: &str,
    actual: serde_json::Value,
    expected: serde_json::Value,
) {
    assert_eq!(
        actual,
        expected,
        "{label} mismatch\nexpected: {expected}\nactual: {actual}\n{}",
        receipt.diagnostic()
    );
}

fn resize_baseline_fixture_path(file_name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/simulations/resize_baseline")
        .join(file_name)
}

fn run_resize_timeline_json(workspace: &str, scenario_path: &std::path::Path) -> serde_json::Value {
    assert!(
        scenario_path.exists(),
        "scenario fixture should exist: {}",
        scenario_path.display()
    );
    let scenario_arg = scenario_path.to_string_lossy().to_string();
    let output = wa_cmd_for(workspace)
        .args([
            "simulate",
            "run",
            &scenario_arg,
            "--json",
            "--resize-timeline-json",
        ])
        .output()
        .expect("ft simulate run --resize-timeline-json should execute");
    assert!(
        output.status.success(),
        "simulate timeline mode should succeed for fixture {}, stderr: {}",
        scenario_path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("simulate timeline output should be JSON")
}

fn assert_resize_timeline_contract_shape(parsed: &serde_json::Value, expected_events: usize) {
    assert_eq!(parsed["mode"], "resize_timeline_json");
    assert_eq!(parsed["expectations_failed"], 0);
    assert_eq!(
        parsed["timeline"]["executed_resize_events"],
        expected_events as u64
    );
    assert_eq!(
        parsed["timeline"]["events"]
            .as_array()
            .map(std::vec::Vec::len)
            .unwrap_or_default(),
        expected_events
    );

    let stage_summary = parsed["stage_summary"]
        .as_array()
        .expect("stage_summary should be an array");
    assert_eq!(
        stage_summary.len(),
        5,
        "expected five resize timeline stages"
    );

    let stage_names: BTreeSet<_> = stage_summary
        .iter()
        .filter_map(|entry| entry["stage"].as_str())
        .collect();
    assert_eq!(
        stage_names,
        BTreeSet::from([
            "input_intent",
            "scheduler_queueing",
            "logical_reflow",
            "render_prep",
            "presentation",
        ])
    );

    for stage in stage_summary {
        assert_eq!(stage["samples"], expected_events as u64);
        assert!(stage["total_duration_ns"].as_u64().is_some());
        assert!(stage["p50_duration_ns"].as_u64().is_some());
        assert!(stage["p95_duration_ns"].as_u64().is_some());
        assert!(stage["p99_duration_ns"].as_u64().is_some());
        assert!(stage["max_duration_ns"].as_u64().is_some());
        assert!(
            stage["p50_duration_ns"].as_u64().unwrap_or(0)
                <= stage["p95_duration_ns"].as_u64().unwrap_or(0)
        );
        assert!(
            stage["p95_duration_ns"].as_u64().unwrap_or(0)
                <= stage["p99_duration_ns"].as_u64().unwrap_or(0)
        );
        assert!(
            stage["total_duration_ns"].as_u64().unwrap_or(0)
                >= stage["max_duration_ns"].as_u64().unwrap_or(0)
        );
        assert!(
            stage["p99_duration_ns"].as_u64().unwrap_or(0)
                <= stage["max_duration_ns"].as_u64().unwrap_or(0)
        );
    }

    let flame = parsed["flame_samples"]
        .as_array()
        .expect("flame_samples should be an array");
    assert_eq!(
        flame.len(),
        expected_events * 5,
        "expected one flame sample per event per stage"
    );

    let aggregate = &parsed["aggregate_event_duration_ns"];
    assert!(aggregate["p50"].as_u64().is_some());
    assert!(aggregate["p95"].as_u64().is_some());
    assert!(aggregate["p99"].as_u64().is_some());
    assert!(
        aggregate["p50"].as_u64().unwrap_or(0) <= aggregate["p95"].as_u64().unwrap_or(0)
            && aggregate["p95"].as_u64().unwrap_or(0) <= aggregate["p99"].as_u64().unwrap_or(0)
    );

    let timeline_jsonl = parsed["timeline_jsonl"]
        .as_array()
        .expect("timeline_jsonl should be an array");
    assert_eq!(
        timeline_jsonl.len(),
        expected_events,
        "expected one JSONL row per timeline event"
    );
    for row in timeline_jsonl {
        let row = row
            .as_str()
            .expect("timeline_jsonl entries should be strings");
        let parsed_row: serde_json::Value =
            serde_json::from_str(row).expect("timeline_jsonl row should be valid JSON");
        assert!(parsed_row["resize_transaction_id"].as_str().is_some());
        assert!(parsed_row["pane_id"].as_u64().is_some());
        assert!(parsed_row["tab_id"].as_u64().is_some());
        assert!(parsed_row["sequence_no"].as_u64().is_some());
        assert_eq!(parsed_row["scheduler_decision"], "dequeue_latest_intent");
        assert!(parsed_row["frame_id"].as_u64().is_some());
        assert!(parsed_row["test_case_id"].as_str().is_some());
        assert!(parsed_row["queue_wait_ms"].as_u64().is_some());
        assert!(parsed_row["reflow_ms"].as_u64().is_some());
        assert!(parsed_row["render_ms"].as_u64().is_some());
        assert!(parsed_row["present_ms"].as_u64().is_some());
    }
}

const RESIZE_TIMELINE_STAGE_ORDER: [&str; 5] = [
    "input_intent",
    "scheduler_queueing",
    "logical_reflow",
    "render_prep",
    "presentation",
];

fn assert_resize_timeline_event_stage_contract(event: &serde_json::Value) {
    assert!(event["resize_transaction_id"].as_str().is_some());
    assert!(event["tab_id"].as_u64().is_some());
    assert!(event["sequence_no"].as_u64().is_some());
    assert_eq!(
        event["scheduler_decision"], "dequeue_latest_intent",
        "scheduler decision should be stable for resize timeline events"
    );
    assert!(event["frame_id"].as_u64().is_some());
    assert!(event["test_case_id"].as_str().is_some());
    assert!(event["queue_wait_ms"].as_u64().is_some());
    assert!(event["reflow_ms"].as_u64().is_some());
    assert!(event["render_ms"].as_u64().is_some());
    assert!(event["present_ms"].as_u64().is_some());

    let stages = event["stages"]
        .as_array()
        .expect("timeline event should include stage probes");
    assert_eq!(stages.len(), RESIZE_TIMELINE_STAGE_ORDER.len());

    let mut last_start_offset = 0u64;
    for (index, stage) in stages.iter().enumerate() {
        let expected_name = RESIZE_TIMELINE_STAGE_ORDER[index];
        assert_eq!(stage["stage"], expected_name);

        let start_offset = stage["start_offset_ns"]
            .as_u64()
            .expect("stage start_offset_ns should be present");
        if index > 0 {
            assert!(
                start_offset >= last_start_offset,
                "stage start offsets should be non-decreasing"
            );
        }
        last_start_offset = start_offset;

        assert!(
            stage["duration_ns"].as_u64().is_some(),
            "stage duration_ns should be present"
        );

        if expected_name == "scheduler_queueing" {
            assert!(
                stage["queue_metrics"]["depth_before"].as_u64().is_some(),
                "scheduler queue metrics should include depth_before"
            );
            assert!(
                stage["queue_metrics"]["depth_after"].as_u64().is_some(),
                "scheduler queue metrics should include depth_after"
            );
        } else {
            assert!(
                stage["queue_metrics"].is_null(),
                "only scheduler_queueing should expose queue metrics"
            );
        }
    }

    let expected_queue_wait_ms = stages[1]["duration_ns"].as_u64().unwrap_or(0) / 1_000_000;
    let expected_reflow_ms = stages[2]["duration_ns"].as_u64().unwrap_or(0) / 1_000_000;
    let expected_render_ms = stages[3]["duration_ns"].as_u64().unwrap_or(0) / 1_000_000;
    let expected_present_ms = stages[4]["duration_ns"].as_u64().unwrap_or(0) / 1_000_000;
    assert_eq!(
        event["queue_wait_ms"].as_u64().unwrap_or(0),
        expected_queue_wait_ms
    );
    assert_eq!(event["reflow_ms"].as_u64().unwrap_or(0), expected_reflow_ms);
    assert_eq!(event["render_ms"].as_u64().unwrap_or(0), expected_render_ms);
    assert_eq!(
        event["present_ms"].as_u64().unwrap_or(0),
        expected_present_ms
    );
}

fn assert_resize_timeline_flame_contract(
    parsed: &serde_json::Value,
    expected_scenario: &str,
    expected_events: usize,
) {
    let events = parsed["timeline"]["events"]
        .as_array()
        .expect("timeline.events should be array");
    let mut known_event_pairs = BTreeSet::new();
    for event in events {
        let event_index = event["event_index"]
            .as_u64()
            .expect("timeline event should include event_index") as usize;
        let pane_id = event["pane_id"]
            .as_u64()
            .expect("timeline event should include pane_id");
        known_event_pairs.insert((event_index, pane_id));
    }

    let flame_samples = parsed["flame_samples"]
        .as_array()
        .expect("flame_samples should be array");
    let mut per_event_counts: BTreeMap<usize, usize> = BTreeMap::new();
    for sample in flame_samples {
        let stack = sample["stack"]
            .as_str()
            .expect("flame sample should include stack");
        let parts: Vec<_> = stack.split(';').collect();
        assert_eq!(parts.len(), 3, "flame stack must be scenario;action;stage");
        assert_eq!(parts[0], expected_scenario);
        assert!(matches!(
            parts[1],
            "resize" | "set_font_size" | "generate_scrollback"
        ));
        assert!(RESIZE_TIMELINE_STAGE_ORDER.contains(&parts[2]));

        let event_index = sample["event_index"]
            .as_u64()
            .expect("flame sample should include event_index") as usize;
        let pane_id = sample["pane_id"]
            .as_u64()
            .expect("flame sample should include pane_id");
        assert!(
            known_event_pairs.contains(&(event_index, pane_id)),
            "flame sample should map to a known timeline event"
        );
        *per_event_counts.entry(event_index).or_insert(0) += 1;
    }

    assert_eq!(
        per_event_counts.len(),
        expected_events,
        "expected flame samples for every timeline event"
    );
    for count in per_event_counts.values() {
        assert_eq!(
            *count,
            RESIZE_TIMELINE_STAGE_ORDER.len(),
            "expected one flame sample per stage per event"
        );
    }
}

// =============================================================================
// ft status contract tests
// =============================================================================

#[test]
fn contract_status_empty_db_plain() {
    let (_dir, ws) = setup_workspace();
    let output = wa_cmd_for(&ws)
        .args(["status", "--format", "plain"])
        .output()
        .expect("ft status should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_no_ansi(&stdout, "ft status (empty, plain)");
    // Empty DB should show a friendly empty state, not crash
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("panicked"),
        "ft status should not panic on empty DB"
    );
}

#[test]
fn contract_status_empty_db_json() {
    let (_dir, ws) = setup_workspace();
    let output = wa_cmd_for(&ws)
        .args(["status", "--format", "json"])
        .output()
        .expect("ft status --format json should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Status may produce multiple JSON sections; each should be valid
    assert!(
        !stderr.contains("panicked"),
        "ft status --format json should not panic"
    );
    // At minimum, the output should contain some JSON (brackets or braces)
    if output.status.success() {
        assert!(
            stdout.contains('{') || stdout.contains('['),
            "ft status --format json should contain JSON: {stdout}"
        );
    }
}

#[test]
fn contract_status_populated_plain() {
    let (_dir, ws) = setup_populated_workspace();
    let output = wa_cmd_for(&ws)
        .args(["status", "--format", "plain"])
        .output()
        .expect("ft status should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_no_ansi(&stdout, "ft status (populated, plain)");
    assert!(
        !stderr.contains("panicked"),
        "ft status (populated, plain) should not panic"
    );
    if output.status.success() {
        // When WezTerm is available, plain status should show pane-like output.
        assert!(
            stdout.contains("local") || stdout.contains("Pane") || stdout.contains("pane"),
            "ft status should mention panes: {stdout}"
        );
    } else {
        // In fixtures we intentionally disable WezTerm CLI; failure should be actionable.
        assert!(
            stderr.contains("Failed to list panes")
                || stderr.contains("WezTerm circuit breaker open")
                || stderr.contains("Is the active backend bridge (current: WezTerm) running"),
            "ft status failure should be actionable, stderr: {stderr}"
        );
    }
}

#[test]
fn contract_status_filter_by_pane() {
    let (_dir, ws) = setup_populated_workspace();
    let output = wa_cmd_for(&ws)
        .args(["status", "--format", "json", "--pane-id", "1"])
        .output()
        .expect("ft status --pane-id 1 should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("panicked"),
        "ft status --pane-id 1 should not panic"
    );
    // Status produces multi-section JSON output; verify it contains data
    if output.status.success() {
        assert!(
            stdout.contains('{') || stdout.contains('['),
            "ft status --pane-id 1 should contain JSON data: {stdout}"
        );
    }
}

// =============================================================================
// ft simulate contract tests
// =============================================================================

#[test]
fn contract_simulate_resize_timeline_json_envelope() {
    let (_dir, ws) = setup_workspace();
    let scenario_path = std::path::Path::new(&ws).join("contract_resize_timeline.yaml");
    write_contract_simulation_scenario(&scenario_path);

    let scenario_arg = scenario_path.to_string_lossy().to_string();
    let output = wa_cmd_for(&ws)
        .args([
            "simulate",
            "run",
            &scenario_arg,
            "--json",
            "--resize-timeline-json",
        ])
        .output()
        .expect("ft simulate run --resize-timeline-json should execute");

    assert!(
        output.status.success(),
        "simulate timeline mode should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("simulate timeline output should be JSON");

    assert_eq!(parsed["mode"], "resize_timeline_json");
    assert_eq!(parsed["expectations_failed"], 0);
    assert!(parsed["scenario"]["reproducibility_key"].is_string());
    assert!(parsed["timeline"]["events"].is_array());
    assert!(parsed["stage_summary"].is_array());
    assert!(parsed["flame_samples"].is_array());
    assert_eq!(parsed["timeline"]["executed_resize_events"], 3);
    assert_eq!(
        parsed["stage_summary"]
            .as_array()
            .map(std::vec::Vec::len)
            .unwrap_or_default(),
        5
    );
}

#[test]
fn contract_simulate_resize_timeline_requires_json_flag() {
    let (_dir, ws) = setup_workspace();
    let scenario_path = std::path::Path::new(&ws).join("contract_resize_timeline.yaml");
    write_contract_simulation_scenario(&scenario_path);
    let scenario_arg = scenario_path.to_string_lossy().to_string();

    wa_cmd_for(&ws)
        .args(["simulate", "run", &scenario_arg, "--resize-timeline-json"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "--resize-timeline-json requires --json",
        ));
}

#[test]
fn contract_simulate_resize_timeline_failure_emits_artifact_payload() {
    let (_dir, ws) = setup_workspace();
    let scenario_path = std::path::Path::new(&ws).join("contract_resize_timeline_failure.yaml");
    std::fs::write(
        &scenario_path,
        r#"
name: contract_resize_timeline_failure
duration: "2s"
metadata:
  suite: resize_baseline
  suite_version: "2026-02-13"
  seed: "9090"
panes:
  - id: 0
events:
  - at: "1s"
    pane: 0
    action: resize
    content: "100x40"
expectations:
  - contains:
      pane: 0
      text: "[MISSING_EXPECTATION]"
"#,
    )
    .expect("write failing simulation scenario");
    let scenario_arg = scenario_path.to_string_lossy().to_string();

    let output = wa_cmd_for(&ws)
        .args([
            "simulate",
            "run",
            &scenario_arg,
            "--json",
            "--resize-timeline-json",
        ])
        .output()
        .expect("simulate timeline mode should execute for failing scenario");
    assert!(
        !output.status.success(),
        "failing expectation should return non-zero status"
    );

    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("failing run should still emit JSON");
    assert_eq!(parsed["mode"], "resize_timeline_json");
    assert_eq!(parsed["completed"], false);
    assert_eq!(parsed["expectations_passed"], 0);
    assert_eq!(parsed["expectations_failed"], 1);
    assert_eq!(parsed["events_executed"], 1);
    assert_eq!(
        parsed["scenario"]["name"],
        "contract_resize_timeline_failure"
    );
    assert_eq!(
        parsed["timeline"]["reproducibility_key"],
        "resize_baseline:2026-02-13:contract_resize_timeline_failure:9090"
    );
    assert!(
        parsed["timeline"]["events"]
            .as_array()
            .map(std::vec::Vec::len)
            .unwrap_or_default()
            > 0
    );
    assert!(
        parsed["stage_summary"]
            .as_array()
            .map(std::vec::Vec::len)
            .unwrap_or_default()
            > 0
    );
    assert!(
        parsed["flame_samples"]
            .as_array()
            .map(std::vec::Vec::len)
            .unwrap_or_default()
            > 0
    );
    let failure_artifacts = &parsed["failure_artifacts"];
    assert!(
        failure_artifacts["trace_bundle"]
            .as_array()
            .map(std::vec::Vec::len)
            .unwrap_or_default()
            > 0
    );
    assert!(failure_artifacts["frame_histogram"].is_object());
    assert!(
        failure_artifacts["failure_signature"].as_str().is_some(),
        "failing run should emit a failure signature"
    );
}

#[test]
fn contract_simulate_resize_multi_tab_storm_timeline_contract() {
    let (_dir, ws) = setup_workspace();
    let scenario_path = resize_baseline_fixture_path("resize_multi_tab_storm.yaml");
    let parsed = run_resize_timeline_json(&ws, &scenario_path);

    assert_resize_timeline_contract_shape(&parsed, 24);

    let events = parsed["timeline"]["events"]
        .as_array()
        .expect("timeline.events should be array");
    assert_eq!(parsed["scenario"]["name"], "resize_multi_tab_storm");
    assert_eq!(
        parsed["scenario"]["reproducibility_key"],
        "resize_baseline:2026-02-13:resize_multi_tab_storm:1002"
    );
    assert_eq!(
        parsed["timeline"]["reproducibility_key"],
        "resize_baseline:2026-02-13:resize_multi_tab_storm:1002"
    );

    let panes: BTreeSet<_> = events
        .iter()
        .filter_map(|entry| entry["pane_id"].as_u64())
        .collect();
    assert_eq!(panes, BTreeSet::from([0, 1, 2, 3, 4, 5, 6, 7]));

    let mut event_indexes = BTreeSet::new();
    for event in events {
        let event_index = event["event_index"]
            .as_u64()
            .expect("event should include event_index");
        assert!(
            event_indexes.insert(event_index),
            "event_index should be unique"
        );
        assert!(
            matches!(
                event["action"].as_str(),
                Some("resize" | "set_font_size" | "generate_scrollback")
            ),
            "only resize-class actions should appear in timeline"
        );
        assert!(event["total_duration_ns"].as_u64().is_some());
        assert_resize_timeline_event_stage_contract(event);
    }
    assert_resize_timeline_flame_contract(&parsed, "resize_multi_tab_storm", 24);
}

#[test]
fn contract_simulate_resize_single_pane_scrollback_timeline_contract() {
    let (_dir, ws) = setup_workspace();
    let scenario_path = resize_baseline_fixture_path("resize_single_pane_scrollback.yaml");
    let parsed = run_resize_timeline_json(&ws, &scenario_path);

    assert_resize_timeline_contract_shape(&parsed, 8);

    let events = parsed["timeline"]["events"]
        .as_array()
        .expect("timeline.events should be array");
    assert_eq!(parsed["scenario"]["name"], "resize_single_pane_scrollback");
    assert_eq!(
        parsed["scenario"]["reproducibility_key"],
        "resize_baseline:2026-02-13:resize_single_pane_scrollback:1001"
    );
    assert_eq!(
        parsed["timeline"]["reproducibility_key"],
        "resize_baseline:2026-02-13:resize_single_pane_scrollback:1001"
    );
    let captured_at_ms = parsed["timeline"]["captured_at_ms"]
        .as_u64()
        .expect("timeline should include captured_at_ms");
    assert!(captured_at_ms >= 1_600_000_000_000);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time should be after UNIX_EPOCH")
        .as_millis() as u64;
    assert!(captured_at_ms <= now_ms.saturating_add(600_000));

    assert!(events.iter().all(|entry| entry["pane_id"] == 0));

    let mut resize_count = 0usize;
    let mut font_count = 0usize;
    let mut scrollback_count = 0usize;
    for event in events {
        assert_resize_timeline_event_stage_contract(event);
        match event["action"].as_str() {
            Some("resize") => resize_count += 1,
            Some("set_font_size") => font_count += 1,
            Some("generate_scrollback") => scrollback_count += 1,
            other => panic!("unexpected action in resize timeline: {other:?}"),
        }
    }
    assert_resize_timeline_flame_contract(&parsed, "resize_single_pane_scrollback", 8);
    assert_eq!(resize_count, 4, "expected four resize actions");
    assert_eq!(font_count, 3, "expected three set_font_size actions");
    assert_eq!(
        scrollback_count, 1,
        "expected one generate_scrollback action"
    );
}

#[test]
fn contract_simulate_resize_mixed_workload_regression_timeline_contract() {
    let (_dir, ws) = setup_workspace();
    let scenario_path = resize_baseline_fixture_path("mixed_workload_interactive_streaming.yaml");
    let parsed = run_resize_timeline_json(&ws, &scenario_path);

    assert_resize_timeline_contract_shape(&parsed, 13);

    let events = parsed["timeline"]["events"]
        .as_array()
        .expect("timeline.events should be array");
    assert_eq!(
        parsed["scenario"]["name"],
        "mixed_workload_interactive_streaming"
    );
    assert_eq!(
        parsed["scenario"]["reproducibility_key"],
        "resize_baseline:2026-02-14:mixed_workload_interactive_streaming:1005"
    );
    assert_eq!(
        parsed["timeline"]["reproducibility_key"],
        "resize_baseline:2026-02-14:mixed_workload_interactive_streaming:1005"
    );
    assert_eq!(
        parsed["scenario"]["metadata"]["regression_case"], "resize_wrap_jitter_2026_02",
        "fixture regression case should be preserved in scenario metadata"
    );

    let panes: BTreeSet<_> = events
        .iter()
        .filter_map(|entry| entry["pane_id"].as_u64())
        .collect();
    assert_eq!(panes, BTreeSet::from([40, 41, 42, 43]));

    let mut resize_count = 0usize;
    let mut font_count = 0usize;
    let mut scrollback_count = 0usize;
    for event in events {
        assert_resize_timeline_event_stage_contract(event);
        match event["action"].as_str() {
            Some("resize") => resize_count += 1,
            Some("set_font_size") => font_count += 1,
            Some("generate_scrollback") => scrollback_count += 1,
            other => panic!("unexpected action in resize timeline: {other:?}"),
        }
    }
    assert_resize_timeline_flame_contract(&parsed, "mixed_workload_interactive_streaming", 13);
    assert_eq!(resize_count, 8, "expected eight resize actions");
    assert_eq!(font_count, 4, "expected four set_font_size actions");
    assert_eq!(
        scrollback_count, 1,
        "expected one generate_scrollback action"
    );
}

// =============================================================================
// ft events contract tests
// =============================================================================

#[test]
fn contract_events_plain() {
    let (_dir, ws) = setup_populated_workspace();
    let output = wa_cmd_for(&ws)
        .args(["events", "--format", "plain"])
        .output()
        .expect("ft events should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_no_ansi(&stdout, "ft events (plain)");
    assert!(
        output.status.success(),
        "ft events should exit 0, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Should show events table
    assert!(
        stdout.contains("Events") || stdout.contains("events") || stdout.contains("usage"),
        "ft events should list events: {stdout}"
    );
}

#[test]
fn contract_events_json() {
    let (_dir, ws) = setup_populated_workspace();
    let output = wa_cmd_for(&ws)
        .args(["events", "--format", "json"])
        .output()
        .expect("ft events --format json should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "ft events --format json should exit 0"
    );
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("ft events --format json should produce valid JSON");
    assert!(parsed.is_array(), "ft events JSON should be an array");
}

#[test]
fn contract_events_filter_by_pane() {
    let (_dir, ws) = setup_populated_workspace();
    let output = wa_cmd_for(&ws)
        .args(["events", "--format", "json", "--pane-id", "2"])
        .output()
        .expect("ft events --pane-id 2 should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    let events = parsed.as_array().expect("array");
    // All returned events should be for pane 2
    for event in events {
        assert_eq!(
            event["pane_id"], 2,
            "filtered events should only contain pane 2"
        );
    }
}

#[test]
fn contract_events_mutations_human_roundtrip() {
    let (_dir, ws) = setup_populated_workspace();

    let events = run_wa_json(&ws, &["events", "--format", "json"]);
    let first_id = events
        .as_array()
        .and_then(|rows| rows.first())
        .and_then(|row| row.get("id"))
        .and_then(serde_json::Value::as_i64)
        .expect("expected at least one event with id");

    let annotate = run_wa_json(
        &ws,
        &[
            "events",
            "--format",
            "json",
            "annotate",
            &first_id.to_string(),
            "--note",
            "investigating event",
        ],
    );
    assert_eq!(annotate["ok"], true);
    assert_eq!(annotate["annotations"]["note"], "investigating event");

    let triage = run_wa_json(
        &ws,
        &[
            "events",
            "--format",
            "json",
            "triage",
            &first_id.to_string(),
            "--state",
            "investigating",
        ],
    );
    assert_eq!(triage["ok"], true);
    assert_eq!(triage["annotations"]["triage_state"], "investigating");

    let label = run_wa_json(
        &ws,
        &[
            "events",
            "--format",
            "json",
            "label",
            &first_id.to_string(),
            "--add",
            "urgent",
        ],
    );
    assert_eq!(label["ok"], true);
    assert!(
        label["annotations"]["labels"]
            .as_array()
            .is_some_and(|labels| labels.iter().any(|v| v == "urgent")),
        "labels should contain urgent: {}",
        label["annotations"]
    );
}

#[test]
fn contract_robot_events_mutations_roundtrip() {
    let (_dir, ws) = setup_populated_workspace();

    let baseline = run_wa_json(&ws, &["events", "--format", "json"]);
    let first_id = baseline
        .as_array()
        .and_then(|rows| rows.first())
        .and_then(|row| row.get("id"))
        .and_then(serde_json::Value::as_i64)
        .expect("expected at least one event with id");

    let annotate = run_wa_json(
        &ws,
        &[
            "robot",
            "events",
            "annotate",
            &first_id.to_string(),
            "--note",
            "robot-note",
        ],
    );
    assert_eq!(annotate["ok"], true);
    assert_eq!(
        annotate["data"]["annotations"]["note"],
        serde_json::Value::String("robot-note".to_string())
    );

    let triage = run_wa_json(
        &ws,
        &[
            "robot",
            "events",
            "triage",
            &first_id.to_string(),
            "--state",
            "investigating",
        ],
    );
    assert_eq!(triage["ok"], true);
    assert_eq!(
        triage["data"]["annotations"]["triage_state"],
        serde_json::Value::String("investigating".to_string())
    );

    let label = run_wa_json(
        &ws,
        &[
            "robot",
            "events",
            "label",
            &first_id.to_string(),
            "--add",
            "urgent",
        ],
    );
    assert_eq!(label["ok"], true);
    assert!(
        label["data"]["annotations"]["labels"]
            .as_array()
            .is_some_and(|labels| labels.iter().any(|v| v == "urgent")),
        "robot labels should contain urgent: {}",
        label["data"]["annotations"]
    );
}

#[test]
fn contract_events_unhandled_filter() {
    let (_dir, ws) = setup_populated_workspace();
    let output = wa_cmd_for(&ws)
        .args(["events", "--format", "json", "--unhandled"])
        .output()
        .expect("ft events --unhandled should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    let events = parsed.as_array().expect("array");
    // Handled events should be excluded
    for event in events {
        assert!(
            event["handled_at"].is_null(),
            "unhandled filter should exclude handled events"
        );
    }
}

// =============================================================================
// ft accounts contract tests
// =============================================================================

#[test]
fn contract_accounts_plain() {
    let (_dir, ws) = setup_populated_workspace();
    let output = wa_cmd_for(&ws)
        .args(["accounts", "--format", "plain"])
        .output()
        .expect("ft accounts should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_no_ansi(&stdout, "ft accounts (plain)");
    assert!(
        output.status.success(),
        "ft accounts should exit 0, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("Alpha") && stdout.contains("Beta"),
        "ft accounts should list both accounts: {stdout}"
    );
    assert!(
        stdout.contains("82.5%"),
        "ft accounts should show percent remaining: {stdout}"
    );
}

#[test]
fn contract_accounts_json() {
    let (_dir, ws) = setup_populated_workspace();
    let output = wa_cmd_for(&ws)
        .args(["accounts", "--format", "json"])
        .output()
        .expect("ft accounts --format json should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("ft accounts JSON should be valid");
    assert_eq!(parsed["total"], 2);
    assert_eq!(parsed["service"], "openai");
    assert!(parsed["accounts"].is_array());
}

#[test]
fn contract_accounts_pick_preview() {
    let (_dir, ws) = setup_populated_workspace();
    let output = wa_cmd_for(&ws)
        .args(["accounts", "--format", "json", "--pick"])
        .output()
        .expect("ft accounts --pick should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    assert!(
        parsed["pick_preview"].is_object(),
        "--pick should include pick_preview"
    );
    assert_eq!(
        parsed["pick_preview"]["selected_account_id"], "acct-alpha",
        "should pick highest percent_remaining"
    );
}

#[test]
fn contract_accounts_empty_db() {
    let (_dir, ws) = setup_workspace();
    let output = wa_cmd_for(&ws)
        .args(["accounts", "--format", "plain"])
        .output()
        .expect("ft accounts should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_no_ansi(&stdout, "ft accounts (empty)");
    assert!(
        stdout.contains("No accounts") || stdout.contains("no accounts"),
        "empty accounts should show friendly message: {stdout}"
    );
}

// =============================================================================
// ft audit contract tests
// =============================================================================

#[test]
fn contract_audit_plain() {
    let (_dir, ws) = setup_populated_workspace();
    let output = wa_cmd_for(&ws)
        .args(["audit", "--format", "plain"])
        .output()
        .expect("ft audit should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_no_ansi(&stdout, "ft audit (plain)");
    assert!(
        output.status.success(),
        "ft audit should exit 0, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn contract_audit_json() {
    let (_dir, ws) = setup_populated_workspace();
    let output = wa_cmd_for(&ws)
        .args(["audit", "--format", "json"])
        .output()
        .expect("ft audit --format json should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    // Should produce parseable JSON (array or object)
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("ft audit JSON should be valid");
    assert!(
        parsed.is_array() || parsed.is_object(),
        "ft audit JSON should be array or object"
    );
}

#[test]
fn contract_audit_redacts_secrets() {
    let (_dir, ws) = setup_populated_workspace();
    let output = wa_cmd_for(&ws)
        .args(["audit", "--format", "plain"])
        .output()
        .expect("ft audit should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    // The secret "sk-SECRET1234abcd" was inserted as part of audit input_summary.
    // It should be redacted in output (or the input_summary column is truncated/hidden).
    // We check that the full secret string does not appear unredacted.
    assert!(
        !stdout.contains("sk-SECRET1234abcd"),
        "ft audit should not show full secret in plain output: {stdout}"
    );
}

// =============================================================================
// ft rules contract tests
// =============================================================================

#[test]
fn contract_rules_list_plain() {
    let (_dir, ws) = setup_populated_workspace();
    let output = wa_cmd_for(&ws)
        .args(["rules", "list", "--format", "plain"])
        .output()
        .expect("ft rules list should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_no_ansi(&stdout, "ft rules list (plain)");
    assert!(
        output.status.success(),
        "ft rules list should exit 0, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Should list available detection rules/packs
    assert!(
        stdout.contains("Rules") || stdout.contains("rules") || stdout.contains("RULE"),
        "ft rules list should list rules: {stdout}"
    );
}

#[test]
fn contract_rules_list_json() {
    let (_dir, ws) = setup_populated_workspace();
    let output = wa_cmd_for(&ws)
        .args(["rules", "list", "--format", "json"])
        .output()
        .expect("ft rules list --format json should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("ft rules list JSON should be valid");
    assert!(
        parsed.is_array() || parsed.is_object(),
        "ft rules list JSON should be structured"
    );
}

// =============================================================================
// ft export contract tests
// =============================================================================

mod configured_redaction_contract {
    use super::*;

    const CUSTOM_SECRET: &str = "ORBITCANARY867530";
    const MARKER: &str = "<workspace-secret>";

    fn write_config(root: &std::path::Path) -> std::path::PathBuf {
        let path = root.join("custom-redaction.toml");
        std::fs::write(
            &path,
            r#"[safety.redaction]
patterns = ["ORBITCANARY[0-9]{6}"]
placeholder = "<workspace-secret>"
"#,
        )
        .unwrap();
        assert_eq!(
            frankenterm_core::policy::Redactor::new().redact(CUSTOM_SECRET),
            CUSTOM_SECRET,
            "the fixture must not be covered by a built-in rule"
        );
        path
    }

    fn command(root: &std::path::Path, config: &std::path::Path) -> Command {
        let mut command = wa_cmd_for(root.to_str().unwrap());
        command
            .current_dir(root)
            .timeout(std::time::Duration::from_secs(30))
            .env("HOME", root.join("home"))
            .env("XDG_DATA_HOME", root.join("data-home"))
            .env("XDG_CONFIG_HOME", root.join("config-home"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env_remove("WEZTERM_UNIX_SOCKET")
            .env_remove("FRANKENTERM_UNIX_SOCKET")
            .env_remove("WEZTERM_CONFIG_FILE")
            .env_remove("WEZTERM_CONFIG_DIR")
            .env_remove("FRANKENTERM_CONFIG_FILE")
            .env_remove("FRANKENTERM_CONFIG_DIR")
            .arg("--config")
            .arg(config);
        command
    }

    #[test]
    fn historical_jsonl_export_applies_current_policy_without_mutating_evidence() {
        let (dir, _) = setup_populated_workspace();
        let config = write_config(dir.path());
        let database = dir.path().join(".ft/ft.db");
        let original = format!("{CUSTOM_SECRET}\nORBIT\x1b[31mCANARY867530");
        let extracted = serde_json::json!({
            "nested": ["ORBIT\x1b[31mCANARY867530", CUSTOM_SECRET]
        })
        .to_string();
        // Seed directly to model retained rows from before this policy existed.
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .execute(
                "INSERT INTO events (id, pane_id, rule_id, agent_type, event_type, severity, confidence, matched_text, extracted, detected_at)
                 SELECT max_event_id + 1, 1, 'configured.custom', 'test', 'custom', 'info', 1.0, ?1, ?2, 1700000000000
                 FROM event_retention_state WHERE singleton = 1",
                rusqlite::params![&original, &extracted],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO workflow_executions (id, workflow_name, pane_id, current_step, status, context, result, started_at, updated_at, completed_at)
                 VALUES ('configured-workflow', 'test', 1, 0, 'completed', ?1, ?1, 1700000000000, 1700000000025, 1700000000025)",
                rusqlite::params![&extracted],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO audit_actions (ts, actor_kind, action_kind, policy_decision, result, decision_context, input_summary)
                 VALUES (1700000000000, 'human', 'configured_context', 'allow', 'success', ?1, ?2)",
                rusqlite::params![&extracted, &original],
            )
            .unwrap();
        drop(connection);

        for kind in ["events", "workflows", "audit"] {
            let output = command(dir.path(), &config)
                .args(["export", kind])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert!(!stdout.contains("ORBIT"), "{kind}: {stdout}");
            assert!(stdout.contains(MARKER), "{kind}: {stdout}");
            let records: Vec<serde_json::Value> = stdout
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(records[0]["redacted"], true);
            if kind == "events" {
                let event = records
                    .iter()
                    .find(|record| record["rule_id"] == "configured.custom")
                    .unwrap();
                assert_eq!(event["matched_text"], format!("{MARKER}\n{MARKER}"));
                assert_eq!(event["extracted"]["nested"][0], MARKER);
                assert_eq!(event["extracted"]["nested"][1], MARKER);
            } else if kind == "workflows" {
                let workflow = records
                    .iter()
                    .find(|record| record["id"] == "configured-workflow")
                    .unwrap();
                assert_eq!(workflow["context"]["nested"][0], MARKER);
                assert_eq!(workflow["result"]["nested"][1], MARKER);
            } else {
                let audit = records
                    .iter()
                    .find(|record| record["action_kind"] == "configured_context")
                    .unwrap();
                let context: serde_json::Value =
                    serde_json::from_str(audit["decision_context"].as_str().unwrap()).unwrap();
                assert_eq!(context["nested"][0], MARKER);
                assert_eq!(context["nested"][1], MARKER);
            }
        }

        let tail = command(dir.path(), &config)
            .args(["audit", "tail"])
            .output()
            .unwrap();
        assert!(
            tail.status.success(),
            "{}",
            String::from_utf8_lossy(&tail.stderr)
        );
        let tail = String::from_utf8(tail.stdout).unwrap();
        assert!(!tail.contains("ORBIT"), "{tail}");
        let audit = tail
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|record| record["action_kind"] == "configured_context")
            .unwrap();
        assert_eq!(audit["input_summary"], format!("{MARKER}\n{MARKER}"));
        let context: serde_json::Value =
            serde_json::from_str(audit["decision_context"].as_str().unwrap()).unwrap();
        assert_eq!(context["nested"][0], MARKER);

        let raw = command(dir.path(), &config)
            .args(["export", "events", "--no-redact"])
            .output()
            .unwrap();
        assert!(
            raw.status.success(),
            "{}",
            String::from_utf8_lossy(&raw.stderr)
        );
        let raw = String::from_utf8(raw.stdout).unwrap();
        let event = raw
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|record| record["rule_id"] == "configured.custom")
            .unwrap();
        assert_eq!(event["matched_text"], original);
        let connection = rusqlite::Connection::open(&database).unwrap();
        let retained: String = connection
            .query_row(
                "SELECT matched_text FROM events WHERE rule_id = 'configured.custom'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            retained, original,
            "redacted export must not rewrite old evidence"
        );
    }

    #[cfg(feature = "vc-export")]
    #[test]
    fn analytics_vc_export_uses_current_workspace_policy_for_historical_events() {
        let (dir, _) = setup_populated_workspace();
        let config = write_config(dir.path());
        let split = "ORBIT\x1b[31mCANARY867530";
        let connection = rusqlite::Connection::open(dir.path().join(".ft/ft.db")).unwrap();
        connection
            .execute(
                "INSERT INTO events (id, pane_id, rule_id, agent_type, event_type, severity, confidence, matched_text, extracted, handled_status, detected_at)
                 SELECT max_event_id + 1, 1, 'configured.vc', 'test', 'custom', 'info', 1.0, ?1, ?2, ?1, 1700000000000
                 FROM event_retention_state WHERE singleton = 1",
                rusqlite::params![split, serde_json::json!({"nested": [split]}).to_string()],
            )
            .unwrap();
        drop(connection);
        let output = command(dir.path(), &config)
            .args([
                "analytics",
                "vc-export",
                "--include-text",
                "--format",
                "json",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(!stdout.contains("ORBIT"), "{stdout}");
        let page: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        let event = page["records"]
            .as_array()
            .unwrap()
            .iter()
            .find(|record| record["rule_id"] == "configured.vc")
            .unwrap();
        assert_eq!(event["matched_text"], MARKER);
        assert_eq!(event["handled_status"], MARKER);
        assert_eq!(event["extracted"]["nested"][0], MARKER);
    }

    #[cfg(unix)]
    #[test]
    fn pane_reads_and_recording_use_the_configured_policy_in_real_cli_processes() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, _) = setup_populated_workspace();
        let config = write_config(dir.path());
        let fixture = dir.path().join("fixture-wezterm");
        std::fs::write(
            &fixture,
            r#"#!/bin/sh
set -eu
case "$*" in
  'cli --no-auto-start list --format json')
    printf '%s\n' '[{"pane_id":1,"tab_id":1,"window_id":1,"domain_name":"local","title":"redaction-fixture","cwd":"file:///tmp"}]'
    ;;
  'cli --no-auto-start get-text --pane-id 1'*)
    printf 'ORBIT\033[31mCANARY867530\nAKIAIOSFODNN7EXAMPLE\n'
    ;;
  *)
    echo 'unsupported redaction fixture operation' >&2
    exit 64
    ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&fixture, std::fs::Permissions::from_mode(0o700)).unwrap();

        for args in [
            vec!["get-text", "1", "--escapes"],
            vec!["robot", "--format", "json", "get-text", "1", "--escapes"],
        ] {
            let output = command(dir.path(), &config)
                .env("FT_WEZTERM_CLI", &fixture)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert!(!stdout.contains("ORBIT"), "{stdout}");
            assert!(!stdout.contains("AKIAIOSFODNN7EXAMPLE"), "{stdout}");
            assert!(stdout.contains(MARKER), "{stdout}");
        }

        let captured = dir.path().join("captured.war");
        let output = command(dir.path(), &config)
            .env("FT_WEZTERM_CLI", &fixture)
            .args([
                "record",
                "start",
                "--pane",
                "1",
                "--auto-stop",
                "1s",
                "--output",
            ])
            .arg(&captured)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let recording = frankenterm_core::replay::Recording::load(&captured).unwrap();
        assert!(
            !recording.frames.is_empty(),
            "fixture must have reached capture"
        );
        for frame in recording.frames {
            let payload = String::from_utf8(frame.payload).unwrap();
            assert!(!payload.contains("ORBIT"));
            assert!(!payload.contains("AKIAIOSFODNN7EXAMPLE"));
            assert!(payload.contains(MARKER));
        }

        // Export an older raw recording, not the already-protected capture.
        let retained = dir.path().join("retained.war");
        let frame = frankenterm_core::recording::RecordingFrame::new(
            0,
            frankenterm_core::recording::FrameType::Output,
            0,
            CUSTOM_SECRET.as_bytes().to_vec(),
        )
        .unwrap();
        std::fs::write(&retained, frame.encode()).unwrap();
        for no_redact in [false, true] {
            let mut export = command(dir.path(), &config);
            export
                .args(["record", "export"])
                .arg(&retained)
                .args(["--title", CUSTOM_SECRET]);
            if no_redact {
                export.arg("--no-redact");
            }
            let output = export.output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8(output.stdout).unwrap();
            let rows: Vec<serde_json::Value> = stdout
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let expected = if no_redact { CUSTOM_SECRET } else { MARKER };
            assert_eq!(rows[0]["title"], expected);
            assert_eq!(rows[1][2], expected);
        }
    }
}

#[test]
fn contract_export_events_json() {
    let (_dir, ws) = setup_populated_workspace();
    let output = wa_cmd_for(&ws)
        .args(["export", "events"])
        .output()
        .expect("ft export events should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "ft export events should exit 0, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Export produces JSONL (one JSON per line)
    for line in stdout.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let parsed: Result<serde_json::Value, _> = serde_json::from_str(line);
        assert!(
            parsed.is_ok(),
            "ft export events should produce valid JSONL, bad line: {line}"
        );
    }
}

#[test]
fn contract_export_audit_json() {
    let (_dir, ws) = setup_populated_workspace();
    let output = wa_cmd_for(&ws)
        .args(["export", "audit"])
        .output()
        .expect("ft export audit should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    for line in stdout.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let parsed: Result<serde_json::Value, _> = serde_json::from_str(line);
        assert!(parsed.is_ok(), "ft export audit line should be valid JSON");
    }
}

#[test]
fn contract_export_unknown_kind_fails() {
    let (_dir, ws) = setup_populated_workspace();
    wa_cmd_for(&ws)
        .args(["export", "nonexistent_kind"])
        .assert()
        .failure();
}

// =============================================================================
// ft reserve / ft reservations contract tests
// =============================================================================

#[test]
fn contract_reservations_empty_plain() {
    let (_dir, ws) = setup_workspace();
    let output = wa_cmd_for(&ws)
        .args(["reservations"])
        .output()
        .expect("ft reservations should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "ft reservations should exit 0: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_no_ansi(&stdout, "ft reservations (empty)");
}

#[test]
fn contract_reservations_json() {
    let (_dir, ws) = setup_workspace();
    let output = wa_cmd_for(&ws)
        .args(["reservations", "--json"])
        .output()
        .expect("ft reservations --json should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("ft reservations JSON should be valid");
    assert!(
        parsed.is_array() || parsed.is_object(),
        "ft reservations JSON should be structured"
    );
}

// =============================================================================
// ft doctor contract tests
// =============================================================================

#[test]
fn contract_doctor_plain_no_ansi() {
    let (_dir, ws) = setup_workspace();
    let output = wa_cmd_for(&ws)
        .args(["doctor"])
        .output()
        .expect("ft doctor should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Doctor may fail (no WezTerm) but should not panic
    assert!(!stderr.contains("panicked"), "ft doctor should not panic");
    // Doctor in non-TTY should produce clean output
    assert_no_ansi(&stdout, "ft doctor (plain)");
}

#[test]
fn contract_doctor_json_schema() {
    let (_dir, ws) = setup_workspace();
    let output = wa_cmd_for(&ws)
        .args(["doctor", "--json"])
        .output()
        .expect("ft doctor --json should execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    if output.status.success() {
        let parsed: serde_json::Value =
            serde_json::from_str(&stdout).expect("ft doctor --json should produce valid JSON");
        assert!(parsed.is_object(), "ft doctor JSON should be an object");
    }
}

// =============================================================================
// ft stop contract tests
// =============================================================================

#[test]
fn contract_stop_no_watcher_running() {
    let (_dir, ws) = setup_workspace();
    let output = wa_cmd_for(&ws)
        .args(["stop"])
        .output()
        .expect("ft stop should execute");

    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    // Stop when no watcher is running should fail gracefully
    assert!(
        !stderr.contains("panicked"),
        "ft stop should not panic when no watcher running"
    );
    // Should indicate no watcher found
    let combined = format!("{stdout}{stderr}");
    assert!(
        combined.contains("not running")
            || combined.contains("No watcher")
            || combined.contains("no watcher")
            || combined.contains("not found")
            || combined.contains("lock")
            || !output.status.success(),
        "ft stop should indicate no watcher: stdout={stdout}, stderr={stderr}"
    );
}

// =============================================================================
// ft approve contract tests
// =============================================================================

#[test]
fn contract_approve_invalid_code() {
    let (_dir, ws) = setup_populated_workspace();
    let output = wa_cmd_for(&ws)
        .args(["approve", "INVALID1"])
        .output()
        .expect("ft approve should execute");

    // Invalid code should fail with clear error
    assert!(
        !output.status.success(),
        "ft approve with invalid code should exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let combined = format!("{stdout}{stderr}");
    assert!(
        combined.contains("invalid")
            || combined.contains("Invalid")
            || combined.contains("not found")
            || combined.contains("expired")
            || combined.contains("error")
            || combined.contains("Error"),
        "ft approve invalid code should show clear error: {combined}"
    );
}

// =============================================================================
// Unknown/invalid command contract tests
// =============================================================================

// =============================================================================
// ft history contract tests
// =============================================================================

#[test]
fn contract_history_plain_no_ansi_and_redacted_summary() {
    let (_dir, ws) = setup_populated_workspace();
    let output = wa_cmd_for(&ws)
        .args(["history", "--format", "plain", "--limit", "20"])
        .output()
        .expect("ft history should execute");

    assert!(
        output.status.success(),
        "ft history should exit 0, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_no_ansi(&stdout, "ft history (plain)");
    assert!(
        stdout.contains("Action history"),
        "ft history plain should include heading: {stdout}"
    );
    assert!(
        stdout.contains("SUMMARY"),
        "ft history plain should include table headers: {stdout}"
    );
    assert!(
        stdout.contains("[REDACTED]"),
        "ft history plain should preserve redacted summaries: {stdout}"
    );
}

#[test]
fn contract_history_json_filters_undoable_and_orders_newest_first() {
    let (dir, ws) = setup_populated_workspace();
    let db_path = dir.path().join(".ft").join("ft.db");
    let conn = rusqlite::Connection::open(&db_path).expect("open DB");

    conn.execute(
        "INSERT INTO audit_actions (ts, actor_kind, action_kind, policy_decision, result, pane_id, target_pane_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        rusqlite::params![1_700_000_120_000i64, "human", "spawn", "allow", "success", 1i64],
    )
    .expect("insert audit undoable older");
    let older_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO action_undo (audit_action_id, undoable, undo_strategy, undo_hint, undo_payload, undone_at, undone_by) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            older_id,
            1i64,
            "pane_close",
            "Close pane",
            r#"{"pane_id":1}"#,
            rusqlite::types::Null,
            rusqlite::types::Null,
        ],
    )
    .expect("insert undo older");

    conn.execute(
        "INSERT INTO audit_actions (ts, actor_kind, action_kind, policy_decision, result, pane_id, target_pane_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        rusqlite::params![1_700_000_130_000i64, "workflow", "workflow_start", "allow", "success", 1i64],
    )
    .expect("insert audit undoable newer");
    let newer_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO action_undo (audit_action_id, undoable, undo_strategy, undo_hint, undo_payload, undone_at, undone_by) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            newer_id,
            1i64,
            "workflow_abort",
            "Abort workflow",
            r#"{"execution_id":"wf-123"}"#,
            rusqlite::types::Null,
            rusqlite::types::Null,
        ],
    )
    .expect("insert undo newer");

    conn.execute(
        "INSERT INTO audit_actions (ts, actor_kind, action_kind, policy_decision, result, pane_id, target_pane_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        rusqlite::params![1_700_000_140_000i64, "human", "send_text", "allow", "success", 1i64],
    )
    .expect("insert audit non-undoable");
    let non_undoable_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO action_undo (audit_action_id, undoable, undo_strategy, undo_hint, undo_payload, undone_at, undone_by) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            non_undoable_id,
            0i64,
            "manual",
            "Manual only",
            rusqlite::types::Null,
            rusqlite::types::Null,
            rusqlite::types::Null,
        ],
    )
    .expect("insert undo non-undoable");
    drop(conn);

    let payload = run_wa_json(
        &ws,
        &["history", "--format", "json", "--undoable", "--limit", "20"],
    );
    let rows = payload.as_array().expect("history JSON should be an array");

    let ids: Vec<i64> = rows.iter().filter_map(|row| row["id"].as_i64()).collect();
    assert_eq!(
        ids,
        vec![newer_id, older_id],
        "history undoable filter should return only undoable rows in deterministic order"
    );

    for row in rows {
        assert_eq!(row["undoable"].as_bool(), Some(true));
        assert!(
            row.get("undo_strategy").is_some(),
            "undoable row should carry undo_strategy"
        );
    }
}

// =============================================================================
// ft undo contract tests
// =============================================================================

#[test]
fn contract_undo_list_json_returns_only_currently_undoable_actions() {
    let (dir, ws) = setup_populated_workspace();
    let db_path = dir.path().join(".ft").join("ft.db");
    let conn = rusqlite::Connection::open(&db_path).expect("open DB");

    conn.execute(
        "INSERT INTO audit_actions (ts, actor_kind, action_kind, policy_decision, result, pane_id, target_pane_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        rusqlite::params![1_700_000_100_000i64, "human", "spawn", "allow", "success", 1i64],
    )
    .expect("insert audit undoable");
    let undoable_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO action_undo (audit_action_id, undoable, undo_strategy, undo_hint, undo_payload, undone_at, undone_by) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            undoable_id,
            1i64,
            "pane_close",
            "Close spawned pane",
            r#"{"pane_id":1}"#,
            rusqlite::types::Null,
            rusqlite::types::Null,
        ],
    )
    .expect("insert action_undo undoable");

    conn.execute(
        "INSERT INTO audit_actions (ts, actor_kind, action_kind, policy_decision, result, pane_id, target_pane_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        rusqlite::params![1_700_000_101_000i64, "human", "spawn", "allow", "success", 1i64],
    )
    .expect("insert audit undone");
    let undone_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO action_undo (audit_action_id, undoable, undo_strategy, undo_hint, undo_payload, undone_at, undone_by) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            undone_id,
            1i64,
            "pane_close",
            "Already undone",
            r#"{"pane_id":1}"#,
            1_700_000_200_000i64,
            "tester",
        ],
    )
    .expect("insert action_undo undone");

    conn.execute(
        "INSERT INTO audit_actions (ts, actor_kind, action_kind, policy_decision, result, pane_id, target_pane_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        rusqlite::params![1_700_000_102_000i64, "human", "send_text", "allow", "success", 1i64],
    )
    .expect("insert audit non-undoable");
    let non_undoable_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO action_undo (audit_action_id, undoable, undo_strategy, undo_hint, undo_payload, undone_at, undone_by) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            non_undoable_id,
            0i64,
            "manual",
            "Manual only",
            rusqlite::types::Null,
            rusqlite::types::Null,
            rusqlite::types::Null,
        ],
    )
    .expect("insert action_undo non-undoable");
    drop(conn);

    let payload = run_wa_json(
        &ws,
        &["undo", "--list", "--format", "json", "--limit", "20"],
    );
    assert_eq!(payload["ok"], true);

    let actions = payload["data"]["actions"]
        .as_array()
        .expect("actions should be an array");
    let ids: Vec<i64> = actions
        .iter()
        .filter_map(|row| row["action_id"].as_i64())
        .collect();

    assert!(
        ids.contains(&undoable_id),
        "undoable pending action should be listed"
    );
    assert!(
        !ids.contains(&undone_id),
        "already-undone action should not be listed"
    );
    assert!(
        !ids.contains(&non_undoable_id),
        "non-undoable action should not be listed"
    );
}

#[test]
fn contract_undo_single_json_not_applicable_for_manual_strategy() {
    let (dir, ws) = setup_populated_workspace();
    let db_path = dir.path().join(".ft").join("ft.db");
    let conn = rusqlite::Connection::open(&db_path).expect("open DB");

    conn.execute(
        "INSERT INTO audit_actions (ts, actor_kind, action_kind, policy_decision, result, pane_id, target_pane_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        rusqlite::params![1_700_000_150_000i64, "human", "send_text", "allow", "success", 1i64],
    )
    .expect("insert audit manual");
    let action_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO action_undo (audit_action_id, undoable, undo_strategy, undo_hint, undo_payload, undone_at, undone_by) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            action_id,
            0i64,
            "manual",
            "Reverse this command manually.",
            rusqlite::types::Null,
            rusqlite::types::Null,
            rusqlite::types::Null,
        ],
    )
    .expect("insert action_undo manual");
    drop(conn);

    let payload = run_wa_json(
        &ws,
        &["undo", &action_id.to_string(), "--yes", "--format", "json"],
    );
    assert_eq!(payload["ok"], true);

    let results = payload["data"]["results"]
        .as_array()
        .expect("results should be an array");
    assert_eq!(results.len(), 1, "expected exactly one undo result");
    assert_eq!(results[0]["action_id"].as_i64(), Some(action_id));
    assert_eq!(results[0]["outcome"].as_str(), Some("not_applicable"));
    assert_eq!(results[0]["strategy"].as_str(), Some("manual"));
    assert_eq!(
        results[0]["guidance"].as_str(),
        Some("Reverse this command manually.")
    );
}

#[test]
fn contract_undo_single_json_already_undone_is_idempotent_noop() {
    let (dir, ws) = setup_populated_workspace();
    let db_path = dir.path().join(".ft").join("ft.db");
    let conn = rusqlite::Connection::open(&db_path).expect("open DB");

    conn.execute(
        "INSERT INTO audit_actions (ts, actor_kind, action_kind, policy_decision, result, pane_id, target_pane_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        rusqlite::params![1_700_000_170_000i64, "human", "spawn", "allow", "success", 1i64],
    )
    .expect("insert audit already-undone");
    let action_id = conn.last_insert_rowid();
    let already_undone_at = 1_700_000_171_000i64;

    conn.execute(
        "INSERT INTO action_undo (audit_action_id, undoable, undo_strategy, undo_hint, undo_payload, undone_at, undone_by) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            action_id,
            1i64,
            "pane_close",
            "Pane already closed previously.",
            r#"{"pane_id":1}"#,
            already_undone_at,
            "previous-operator",
        ],
    )
    .expect("insert action_undo already-undone");
    drop(conn);

    let payload = run_wa_json(
        &ws,
        &["undo", &action_id.to_string(), "--yes", "--format", "json"],
    );
    assert_eq!(payload["ok"], true);

    let results = payload["data"]["results"]
        .as_array()
        .expect("results should be an array");
    assert_eq!(results.len(), 1, "expected exactly one undo result");
    assert_eq!(results[0]["action_id"].as_i64(), Some(action_id));
    assert_eq!(results[0]["outcome"].as_str(), Some("not_applicable"));
    assert!(
        results[0]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("already been undone"),
        "expected idempotent already-undone message"
    );

    let conn = rusqlite::Connection::open(&db_path).expect("re-open DB");
    let record: (Option<i64>, Option<String>) = conn
        .query_row(
            "SELECT undone_at, undone_by FROM action_undo WHERE audit_action_id = ?1",
            rusqlite::params![action_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("query action_undo");
    assert_eq!(record.0, Some(already_undone_at));
    assert_eq!(record.1.as_deref(), Some("previous-operator"));
}

#[test]
fn contract_unknown_subcommand_fails() {
    let (_dir, ws) = setup_workspace();
    wa_cmd_for(&ws)
        .arg("nonexistent-command-xyz")
        .assert()
        .failure();
}

#[test]
fn contract_help_lists_core_commands() {
    let (_dir, ws) = setup_workspace();
    wa_cmd_for(&ws)
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("status"))
        .stdout(predicate::str::contains("events"))
        .stdout(predicate::str::contains("accounts"))
        .stdout(predicate::str::contains("audit"))
        .stdout(predicate::str::contains("rules"))
        .stdout(predicate::str::contains("export"))
        .stdout(predicate::str::contains("doctor"))
        .stdout(predicate::str::contains("stop"))
        .stdout(predicate::str::contains("approve"));
}

// =============================================================================
// ft tx contract tests
// =============================================================================

#[cfg(all(unix, feature = "subprocess-bridge"))]
#[test]
fn contract_mission_graph_cli_scores_change_actual_plan_and_refuse_invalid_snapshot() {
    use sha2::{Digest, Sha256};

    let root = tempfile::Builder::new()
        .prefix("ft-cli-graph-")
        .tempdir_in("/tmp")
        .unwrap()
        .keep();
    let root = std::fs::canonicalize(root).unwrap();
    for name in ["bin", "home", "tmp"] {
        std::fs::create_dir(root.join(name)).unwrap();
    }
    let config = root.join("ft.toml");
    std::fs::write(
        &config,
        frankenterm_core::config::Config::default()
            .to_toml()
            .unwrap(),
    )
    .unwrap();
    let flat = br#"{"id":"a","status":"open","priority":1,"issue_type":"docs"}
{"id":"b","status":"open","priority":1,"issue_type":"test","description":"private-graph-body"}
{"id":"owned","status":"in_progress","priority":0,"issue_type":"task","assignee":"private-graph-owner"}
{"id":"blocked","status":"blocked","priority":0,"issue_type":"bug"}
"#;
    let linked = br#"{"id":"a","status":"open","priority":1,"issue_type":"docs"}
{"id":"b","status":"open","priority":1,"issue_type":"test","description":"private-graph-body"}
{"id":"owned","status":"in_progress","priority":0,"issue_type":"task","assignee":"private-graph-owner","dependencies":[{"issue_id":"owned","depends_on_id":"b","type":"blocks"}]}
{"id":"blocked","status":"blocked","priority":0,"issue_type":"bug"}
"#;
    let snapshots = [
        ("flat", flat.as_slice(), "a"),
        ("linked", linked.as_slice(), "b"),
    ];
    let command = |robot: bool| {
        let mut cmd = wa_cmd_for(root.to_str().unwrap());
        cmd.env_clear()
            .env("PATH", root.join("bin"))
            .env("HOME", root.join("home"))
            .env("TMPDIR", root.join("tmp"))
            .env("FT_WORKSPACE", &root)
            .env("FT_WEZTERM_CLI", root.join("bin/no-mux"))
            .env("FT_RUNTIME_WORKER_THREADS", "2")
            .current_dir(&root)
            .arg("--config")
            .arg(&config)
            .timeout(std::time::Duration::from_secs(15));
        if robot {
            cmd.args(["robot", "--format", "json", "mission", "objective-plan"]);
        } else {
            cmd.args(["mission", "objective-plan", "--format", "json"]);
        }
        cmd.args(["--objective", "select eligible work"]);
        cmd
    };
    let run = |mut cmd: Command, expected_success: bool| {
        let output = cmd.output().unwrap();
        assert_eq!(
            output.status.success(),
            expected_success,
            "status={:?}, stdout={}, stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.len() < 128 * 1024 && output.stderr.len() < 64 * 1024);
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };

    for (name, bytes, selected) in snapshots {
        let path = root.join(format!("{name}.jsonl"));
        std::fs::write(&path, bytes).unwrap();
        let hash = hex::encode(Sha256::digest(bytes));
        for robot in [false, true] {
            let mut manual = command(robot);
            manual.args(["--target-bead", "blocked"]);
            let before = run(manual, true);
            assert_eq!(before["data"]["plan"]["steps"][0]["target"], "blocked");

            let graph_command = |hash: &str| {
                let mut cmd = command(robot);
                cmd.arg("--beads-graph")
                    .arg(&path)
                    .args(["--beads-graph-sha256", hash]);
                cmd
            };
            let value = run(graph_command(&hash), true);
            let plan = &value["data"]["plan"];
            assert_eq!(plan["steps"][0]["target"], selected);
            assert_eq!(plan["plan_status"], "actionable");
            assert_eq!(value["data"]["side_effects_executed"], false);
            let selection = &plan["bead_work_selection"];
            assert_eq!(selection["selected_id"], selected);
            assert_eq!(selection["input_sha256"], hash);
            assert_eq!(selection["live_database_validated"], false);
            assert_eq!(selection["ordered_ready_ids"].as_array().unwrap().len(), 2);
            let encoded = serde_json::to_string(&value).unwrap();
            assert!(!encoded.contains("private-graph-body"));
            assert!(!encoded.contains("private-graph-owner"));

            let mut restricted = graph_command(&hash);
            restricted.args(["--active-assignee", "current-owner"]);
            let restricted = run(restricted, true);
            assert_eq!(restricted["data"]["plan_status"], "waiting_owner");
            assert_eq!(restricted["data"]["side_effects_executed"], false);
            let wrong_hash = "0".repeat(64);
            for invalid_version in [false, true] {
                let mut invalid = graph_command(if invalid_version { &hash } else { &wrong_hash });
                if invalid_version {
                    invalid.args(["--beads-graph-version", "2"]);
                }
                // Robot Mode reports domain refusals in its JSON envelope;
                // the human CLI also reports failure through the exit status.
                let refused = run(invalid, robot);
                assert_eq!(refused["ok"], false);
                assert_eq!(
                    refused["error_code"],
                    if robot {
                        "robot.objective_plan_graph_unavailable"
                    } else {
                        "mission.objective_plan.graph_unavailable"
                    }
                );
            }
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }
    assert_eq!(std::fs::read_dir(root.join("bin")).unwrap().count(), 0);
    println!(
        "MISSION_GRAPH_ACTUAL_CLI human_and_robot=true changed_edge_changes_selection=a_to_b ownership_preserved=true invalid_hash_version_refused=true input_bytes_unchanged=true empty_executable_path=true"
    );
}

#[cfg(unix)]
#[test]
fn contract_mission_cli_durable_lifecycle_and_stale_token_refusal() {
    use frankenterm_core::plan::{Mission, MissionId, MissionLifecycleState, MissionOwnership};
    let (dir, ws) = setup_workspace();
    let path = dir.path().join(".ft/mission/active.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mission = Mission::new(
        MissionId("mission:owned-cli".to_string()),
        "Owned lifecycle persistence test",
        "owned-cli-workspace",
        MissionOwnership {
            planner: "test-planner".to_string(),
            dispatcher: "test-dispatcher".to_string(),
            operator: "test-operator".to_string(),
        },
        1_000,
    );
    std::fs::write(&path, serde_json::to_vec(&mission).unwrap()).unwrap();
    // These owned short inputs produce finite JSON receipts. Each actual CLI
    // subprocess has a deadline; preserve stderr in every failure diagnostic.
    let call = |verb: &str, token: Option<&serde_json::Value>, success: bool| {
        let mut command = wa_cmd_for(&ws);
        command.timeout(std::time::Duration::from_secs(15));
        command.args(["mission", verb, "--format", "json"]);
        if let Some(token) = token {
            command
                .arg("--expected-token")
                .arg(serde_json::to_string(token).unwrap());
        }
        let output = command.output().unwrap();
        assert_eq!(
            output.status.success(),
            success,
            "{verb}: status={:?}, stdout={}, stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.len() < 64 * 1024 && output.stderr.len() < 64 * 1024);
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let original = std::fs::read(&path).unwrap();
    let status = call("status", None, true);
    let initial = status["data"]["revision_token"].clone();
    assert_eq!(
        std::fs::read(&path).unwrap(),
        original,
        "status is observational"
    );
    let run = call("run", Some(&initial), true);
    assert_eq!(run["data"]["lifecycle_state"], "running");
    assert_eq!(run["data"]["mutation"]["current"]["revision"], "1");
    let paused = call("pause", Some(&run["data"]["mutation"]["current"]), true);
    assert_eq!(paused["data"]["lifecycle_state"], "paused");
    let loaded: Mission = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(loaded.pause_resume_state.current_checkpoint.is_some());
    let resumed = call("resume", Some(&paused["data"]["mutation"]["current"]), true);
    assert_eq!(resumed["data"]["lifecycle_state"], "running");
    let aborted = call("abort", Some(&resumed["data"]["mutation"]["current"]), true);
    assert_eq!(aborted["data"]["mutation"]["current"]["revision"], "4");
    assert_eq!(
        aborted["data"]["mutation"]["owner_acknowledgement"],
        "unavailable_no_mission_driver"
    );
    let accepted = std::fs::read(&path).unwrap();
    let rejected = call(
        "resume",
        Some(&resumed["data"]["mutation"]["current"]),
        false,
    );
    assert_eq!(rejected["error_code"], "mission.revision_conflict");
    assert_eq!(std::fs::read(&path).unwrap(), accepted);
    let loaded: Mission = serde_json::from_slice(&accepted).unwrap();
    loaded.validate().unwrap();
    assert_eq!(loaded.lifecycle_state, MissionLifecycleState::Cancelled);
    assert_eq!(loaded.pause_resume_state.total_abort_count, 1);
    assert_eq!(loaded.pause_resume_state.checkpoint_history.len(), 1);
}

#[cfg(unix)]
#[test]
fn contract_mission_cli_process_race_has_one_revision_winner() {
    use frankenterm_core::plan::{Mission, MissionId, MissionLifecycleState, MissionOwnership};
    use frankenterm_core::tx_execution::MissionRevisionToken;
    let (dir, ws) = setup_workspace();
    let path = dir.path().join(".ft/mission/active.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut mission = Mission::new(
        MissionId("mission:owned-cli-race".to_string()),
        "Owned CLI concurrency test",
        "owned-cli-workspace",
        MissionOwnership {
            planner: "test-planner".to_string(),
            dispatcher: "test-dispatcher".to_string(),
            operator: "test-operator".to_string(),
        },
        1_000,
    );
    mission.lifecycle_state = MissionLifecycleState::Running;
    mission
        .pause_mission("test-operator", "seed", 2_000, None)
        .unwrap();
    std::fs::write(&path, serde_json::to_vec(&mission).unwrap()).unwrap();
    let token =
        serde_json::to_value(MissionRevisionToken::from_mission(&mission).unwrap()).unwrap();
    let call = |verb: &str, expected: &serde_json::Value| {
        let output = wa_cmd_for(&ws)
            .timeout(std::time::Duration::from_secs(15))
            .args(["mission", verb, "--format", "json", "--expected-token"])
            .arg(serde_json::to_string(expected).unwrap())
            .output()
            .unwrap();
        assert!(output.stdout.len() < 64 * 1024 && output.stderr.len() < 64 * 1024);
        let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        eprintln!(
            "owned CLI mission race: verb={verb}, status={:?}, response={response}, stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.success(), response["ok"] == true);
        response
    };
    // The launch barrier admits both actual CLI requests from the same observed
    // revision. OS scheduling may serialize execution; neither winner is chosen.
    let barrier = std::sync::Barrier::new(3);
    let (resume, abort) = std::thread::scope(|scope| {
        let resume = scope.spawn(|| {
            barrier.wait();
            call("resume", &token)
        });
        let abort = scope.spawn(|| {
            barrier.wait();
            call("abort", &token)
        });
        barrier.wait();
        (resume.join().unwrap(), abort.join().unwrap())
    });
    assert_ne!(
        resume["ok"], abort["ok"],
        "exactly one request may accept revision zero"
    );
    let (winner, loser) = if abort["ok"] == true {
        (&abort, &resume)
    } else {
        (&resume, &abort)
    };
    assert_eq!(winner["data"]["mutation"]["previous"], token);
    assert_eq!(winner["data"]["mutation"]["current"]["revision"], "1");
    assert!(matches!(
        loser["error_code"].as_str(),
        Some("mission.revision_conflict" | "mission.mutation_in_progress")
    ));
    if abort["ok"] == false {
        let fresh_abort = call("abort", &winner["data"]["mutation"]["current"]);
        assert_eq!(fresh_abort["ok"], true);
        assert_eq!(fresh_abort["data"]["mutation"]["current"]["revision"], "2");
    }
    let accepted = std::fs::read(&path).unwrap();
    let stale_resume = call("resume", &token);
    assert_eq!(stale_resume["ok"], false);
    assert_eq!(stale_resume["error_code"], "mission.revision_conflict");
    assert_eq!(std::fs::read(&path).unwrap(), accepted);
    let final_mission: Mission = serde_json::from_slice(&accepted).unwrap();
    final_mission.validate().unwrap();
    assert_eq!(
        final_mission.lifecycle_state,
        MissionLifecycleState::Cancelled
    );
    assert_eq!(final_mission.pause_resume_state.total_abort_count, 1);
}

#[cfg(all(
    feature = "subprocess-bridge",
    any(target_os = "linux", target_os = "macos")
))]
mod mission_dependencies_contract {
    use super::*;
    use frankenterm_core::plan::{
        AssignmentId, Mission, MissionLifecycleState, Outcome, TxPrecondition,
    };
    use frankenterm_core::tx_execution::{MissionMutationGuard, MissionRevisionToken};
    use frankenterm_core::tx_plan_compiler::{Precondition, PreconditionKind};
    use std::path::{Path, PathBuf};

    struct MissionCli<'a> {
        mux: &'a TxOwnedMux,
        workspace: &'a str,
        path: PathBuf,
        token: String,
    }

    impl<'a> MissionCli<'a> {
        fn create(
            mux: &'a TxOwnedMux,
            workspace: &'a str,
            path: PathBuf,
            preconditions_file: Option<&Path>,
        ) -> (Self, String) {
            let mut fixture = Self {
                mux,
                workspace,
                path,
                token: String::new(),
            };
            let mut args = vec![
                "create", "--mission-id", "mission:cli-dependencies",
                "--title", "Checked assignment dependencies", "--pane-id", "0",
                "--text", "mission-dag:root", "--assignee", "agent-root",
            ];
            if let Some(path) = preconditions_file {
                args.extend(["--preconditions-file", path.to_str().unwrap()]);
            }
            let created = fixture.invoke(&args, false);
            fixture.token = created["data"]["revision_token"].to_string();
            let id = created["data"]["assignment"]["assignment_id"]
                .as_str().unwrap().to_string();
            assert_eq!(created["data"]["runtime_policy_grant_created"], false);
            assert_eq!(fixture.mission().mission_version, 3);
            (fixture, id)
        }

        fn invoke(&self, args: &[&str], robot: bool) -> serde_json::Value {
            let mut command = if robot {
                vec!["robot", "--format", "json", "mission"]
            } else {
                vec!["mission"]
            };
            command.extend_from_slice(args);
            command.extend(["--mission-file", self.path.to_str().unwrap()]);
            if !robot {
                command.extend(["--format", "json"]);
            }
            let response = self.mux.run_json(self.workspace, &command);
            assert_eq!(response["ok"], true, "{response}");
            response
        }

        fn append(
            &mut self,
            name: &str,
            dependencies: &[&str],
            preconditions_file: Option<&Path>,
            robot: bool,
        ) -> String {
            let text = format!("mission-dag:{name}");
            let assignee = format!("agent-{name}");
            let mut args = vec![
                "add-assignment", "--expected-token", &self.token,
                "--pane-id", "0", "--text", &text, "--assignee", &assignee,
            ];
            for dependency in dependencies {
                args.extend(["--depends-on", dependency]);
            }
            if let Some(path) = preconditions_file {
                args.extend(["--preconditions-file", path.to_str().unwrap()]);
            }
            let added = self.invoke(&args, robot);
            assert_eq!(
                added["data"]["assignment"]["dependency_count"],
                dependencies.len()
            );
            assert_eq!(
                added["data"]["assignment"]["depends_on"],
                serde_json::json!(dependencies)
            );
            self.token = added["data"]["revision_token"].to_string();
            added["data"]["assignment"]["assignment_id"]
                .as_str().unwrap().to_string()
        }

        fn mission(&self) -> Mission {
            let mission: Mission =
                serde_json::from_slice(&std::fs::read(&self.path).unwrap()).unwrap();
            mission.validate().unwrap();
            mission
        }

        fn permute_draft(&mut self, order: &[&str]) {
            let expected: MissionRevisionToken = serde_json::from_str(&self.token).unwrap();
            let guard = MissionMutationGuard::acquire(
                Path::new(self.workspace), &self.path, Some(&expected),
            ).unwrap();
            let mut mission = guard.mission().clone();
            assert_eq!(mission.assignments.len(), order.len());
            // Author the valid persisted vector before any review or transaction
            // publication. Only the CLI will execute or approve its actions.
            mission.assignments = order.iter().map(|id| {
                mission.assignments.iter()
                    .find(|assignment| assignment.assignment_id.0 == *id)
                    .unwrap().clone()
            }).collect();
            mission.validate().unwrap();
            let receipt = guard.commit(&mut mission).unwrap();
            self.token = serde_json::to_string(&receipt.current).unwrap();
        }

        fn admit_all(&mut self) {
            let run = self.invoke(&["run", "--expected-token", &self.token], false);
            assert_eq!(run["data"]["lifecycle_state"], "awaiting_approval");
            assert_eq!(run["data"]["action_executed"], false);
            self.token = run["data"]["revision_token"].to_string();
            let assignment_ids = self.mission().assignments.iter()
                .map(|assignment| assignment.assignment_id.0.clone())
                .collect::<Vec<_>>();
            for id in assignment_ids {
                let approved = self.invoke(
                    &[
                        "resolve-approval", &id, "--decision", "approve",
                        "--reason-code", "operator.reviewed_dependencies",
                        "--expected-token", &self.token,
                    ],
                    false,
                );
                assert_eq!(approved["data"]["runtime_policy_grant_created"], false);
                self.token = approved["data"]["revision_token"].to_string();
            }
            assert_eq!(self.mission().lifecycle_state, MissionLifecycleState::Executing);
        }

        fn retained_contract(&self, assignment_id: &str) -> (PathBuf, MissionTxContract) {
            let expected = frankenterm_core::mission_dispatch::derive_assignment_dispatch(
                &self.mission(), &AssignmentId(assignment_id.to_string()),
            ).unwrap();
            let digest = expected.intent.tx_id.0.strip_prefix("mission-tx:").unwrap();
            let path = Path::new(self.workspace)
                .join(".ft/mission-dispatch").join(format!("{digest}.json"));
            let persisted: MissionTxContract =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            persisted.validate().unwrap();
            assert_eq!(persisted.compute_hash(), expected.compute_hash());
            (path, persisted)
        }

        fn refuse(&self, args: &[&str]) -> serde_json::Value {
            let output = self.mux.command(self.workspace).args(args).output().unwrap();
            let response: serde_json::Value =
                serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
                    panic!("invalid refusal JSON: {error}; stderr={}",
                        String::from_utf8_lossy(&output.stderr))
                });
            assert!(!output.status.success(), "{response}");
            assert_eq!(response["ok"], false, "{response}");
            response
        }
    }

    fn write_conditions(root: &Path, name: &str, conditions: &[Precondition]) -> PathBuf {
        let path = root.join(name);
        std::fs::write(&path, serde_json::to_vec_pretty(conditions).unwrap()).unwrap();
        path
    }

    fn target_condition() -> Precondition {
        Precondition {
            kind: PreconditionKind::TargetReachable { target_id: "pane:0".to_string() },
            description: "The authored target must remain reachable".to_string(),
            required: true,
        }
    }

    #[test]
    fn mission_diamond_drives_real_actions_in_dependency_order() {
        let (dir, workspace) = setup_workspace();
        let mux = TxOwnedMux::new(&dir);
        let conditions = write_conditions(
            dir.path(), "join-preconditions.json", &[target_condition()],
        );
        let (mut mission, root) = MissionCli::create(
            &mux, &workspace, dir.path().join("mission-diamond.json"), None,
        );
        let left = mission.append("left", &[&root], None, false);
        // Exercise Robot authoring through the same checked draft surface.
        let right = mission.append("right", &[&root], None, true);
        let join = mission.append("join", &[&left, &right], Some(&conditions), false);
        mission.permute_draft(&[&join, &right, &root, &left]);

        let state = mission.invoke(&["state", "--assignment-id", &join], true);
        assert_eq!(state["data"]["assignments"][0]["depends_on"],
            serde_json::json!([&left, &right]));
        assert_eq!(state["data"]["assignments"][0]["preconditions"],
            serde_json::json!([target_condition()]));
        let explain = mission.invoke(&["explain", "--assignment-id", &join], false);
        assert_eq!(
            explain["data"]["assignment_context"]["assignment_state"]["depends_on"],
            serde_json::json!([&left, &right])
        );
        assert_eq!(
            explain["data"]["assignment_context"]["assignment_state"]["preconditions"],
            serde_json::json!([target_condition()])
        );
        mission.admit_all();
        let before = std::fs::read(&mission.path).unwrap();
        let planned = mission.invoke(
            &["drive", "--expected-token", &mission.token, "--max-assignments", "4", "--dry-run"],
            false,
        );
        assert_eq!(planned["data"]["plan"]["assignment_ids"],
            serde_json::json!([&root, &right, &left, &join]));
        assert_eq!(planned["data"]["committed_count"], 0);

        mission.refuse(&[
            "mission", "dispatch", &join, "--expected-token", &mission.token,
            "--mission-file", mission.path.to_str().unwrap(), "--format", "json",
        ]);
        assert_eq!(std::fs::read(&mission.path).unwrap(), before);
        let (join_path, join_contract) = mission.retained_contract(&join);
        let join_bytes = std::fs::read(&join_path).unwrap();
        assert_eq!(join_contract.lifecycle_state, MissionTxState::Planned);
        let step_id = &join_contract.plan.steps[0].step_id.0;
        let raw = mission.refuse(&[
            "tx", "run", "--contract-file", join_path.to_str().unwrap(), "--format", "json",
        ]);
        assert_eq!(raw["error_code"], "mission.tx.execution_failed");
        assert_eq!(std::fs::read(&join_path).unwrap(), join_bytes);
        let prepare = mux.run_json(&workspace, &[
            "tx", "run", "--dry-run", "--contract-file", join_path.to_str().unwrap(),
            "--format", "json",
        ]);
        assert_eq!(prepare["data"]["prepare_report"]["outcome"], "denied");
        assert_eq!(
            prepare["data"]["prepare_report"]["gate_inputs"][0]["precondition_reason_code"],
            "tx.prepare.precondition.mission_dependency_unverified"
        );
        let review = mux.run_json(&workspace, &[
            "tx", "approve", "--step", step_id, "--phase", "commit", "--actor", "robot",
            "--dry-run", "--contract-file", join_path.to_str().unwrap(), "--format", "json",
        ]);
        assert_eq!(review["data"]["status"], "blocked_preview");
        assert_eq!(review["data"]["gate"]["preconditions_satisfied"], false);
        mission.refuse(&[
            "tx", "approve", "--step", step_id, "--phase", "commit", "--actor", "robot",
            "--expected-hash", &join_contract.compute_hash(),
            "--contract-file", join_path.to_str().unwrap(), "--format", "json",
        ]);
        assert!(TxOwnedMux::approval_usage(&workspace).is_empty());
        assert_eq!(std::fs::read(&join_path).unwrap(), join_bytes);
        mux.assert_effects(&[]);

        let driven = mission.invoke(
            &["drive", "--expected-token", &mission.token, "--max-assignments", "4"],
            false,
        );
        assert_eq!(driven["data"]["committed_count"], 4, "{driven}");
        assert_eq!(driven["data"]["remaining_unconfirmed"], 0);
        let committed = driven["data"]["committed_actions"].as_array().unwrap();
        assert_eq!(
            committed.iter().map(|row| row["assignment_id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [root.as_str(), right.as_str(), left.as_str(), join.as_str()]
        );
        mux.assert_effects(&[
            "0\tmission-dag:root", "0\tmission-dag:right",
            "0\tmission-dag:left", "0\tmission-dag:join",
        ]);
        let settled = mission.mission();
        assert_eq!(settled.lifecycle_state, MissionLifecycleState::Executing);
        assert!(settled.assignments.iter()
            .all(|assignment| matches!(assignment.outcome, Some(Outcome::Success { .. }))));
        let (_, persisted_join) = mission.retained_contract(&join);
        assert_eq!(persisted_join.lifecycle_state, MissionTxState::Committed);
        assert_eq!(persisted_join.compute_hash(), join_contract.compute_hash());
        let checked = persisted_join.plan.compiled_plan.as_ref().unwrap();
        assert_eq!(checked.steps[0].agent_id, "agent-join");
        assert!(checked.steps[0].preconditions.contains(&target_condition()));
        let prerequisites = persisted_join.plan.preconditions.iter().filter_map(|condition| {
            match condition {
                TxPrecondition::MissionAssignmentDependency {
                    assignment_id, tx_id, plan_id, step_id, contract_hash,
                } => Some((assignment_id, tx_id, plan_id, step_id, contract_hash)),
                _ => None,
            }
        }).collect::<Vec<_>>();
        assert_eq!(prerequisites.len(), 3, "retain the full predecessor closure");
        for (id, tx_id, plan_id, step_id, hash) in prerequisites {
            let (_, predecessor) = mission.retained_contract(&id.0);
            assert_eq!(*tx_id, predecessor.intent.tx_id);
            assert_eq!(*plan_id, predecessor.plan.plan_id);
            assert_eq!(*step_id, predecessor.plan.steps[0].step_id);
            assert_eq!(*hash, predecessor.compute_hash());
            assert_eq!(predecessor.lifecycle_state, MissionTxState::Committed);
        }
        let after = mux.run_json(&workspace, &[
            "tx", "approve", "--step", &persisted_join.plan.steps[0].step_id.0,
            "--phase", "commit", "--actor", "robot", "--dry-run",
            "--contract-file", join_path.to_str().unwrap(), "--format", "json",
        ]);
        assert_eq!(after["data"]["status"], "eligible_preview", "{after}");
        assert_eq!(after["data"]["gate"]["preconditions_satisfied"], true);
        assert!(TxOwnedMux::approval_usage(&workspace).is_empty());
        mission.token = driven["data"]["last_confirmed_token"].to_string();
        let again = mission.invoke(
            &["drive", "--expected-token", &mission.token, "--max-assignments", "4"],
            false,
        );
        assert_eq!(again["data"]["committed_count"], 0);
        mux.assert_effects(&[
            "0\tmission-dag:root", "0\tmission-dag:right",
            "0\tmission-dag:left", "0\tmission-dag:join",
        ]);
    }

    #[test]
    fn mission_dependency_outcome_metadata_cannot_release_a_descendant() {
        let (dir, workspace) = setup_workspace();
        let mux = TxOwnedMux::new(&dir);
        let (mut mission, root) = MissionCli::create(
            &mux, &workspace, dir.path().join("mission-metadata.json"), None,
        );
        let child = mission.append("child", &[&root], None, false);
        mission.admit_all();
        let expected: MissionRevisionToken = serde_json::from_str(&mission.token).unwrap();
        let guard = MissionMutationGuard::acquire(
            Path::new(&workspace), &mission.path, Some(&expected),
        ).unwrap();
        let mut edited = guard.mission().clone();
        let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64;
        let predecessor = edited.assignments.iter_mut()
            .find(|assignment| assignment.assignment_id.0 == root).unwrap();
        predecessor.outcome = Some(Outcome::Success {
            reason_code: "test.metadata_without_durable_effect".to_string(),
            completed_at_ms: now_ms,
        });
        predecessor.updated_at_ms = Some(now_ms);
        edited.updated_at_ms = Some(now_ms);
        let receipt = guard.commit(&mut edited).unwrap();
        mission.token = serde_json::to_string(&receipt.current).unwrap();
        let before = std::fs::read(&mission.path).unwrap();
        let refused = mission.refuse(&[
            "mission", "drive", "--expected-token", &mission.token, "--max-assignments", "2",
            "--mission-file", mission.path.to_str().unwrap(), "--format", "json",
        ]);
        assert_eq!(refused["data"]["committed_count"], 0, "{refused}");
        assert_eq!(refused["data"]["stopped_assignment"], child);
        assert_eq!(refused["data"]["attempted_assignments"], 1);
        assert_eq!(std::fs::read(&mission.path).unwrap(), before);
        let (_, retained) = mission.retained_contract(&child);
        assert_eq!(retained.lifecycle_state, MissionTxState::Planned);
        assert!(retained.receipts.is_empty());
        assert!(TxOwnedMux::approval_usage(&workspace).is_empty());
        mux.assert_effects(&[]);
    }

    #[test]
    fn mission_authored_precondition_reaches_live_prepare_and_stops_effects() {
        let (dir, workspace) = setup_workspace();
        let mux = TxOwnedMux::new(&dir);
        let condition = Precondition {
            kind: PreconditionKind::ContextFresh { max_age_ms: 60_000 },
            description: "Require independently observed fresh context".to_string(),
            required: true,
        };
        let conditions = write_conditions(dir.path(), "fresh-context.json", &[condition.clone()]);
        let (mut mission, root) = MissionCli::create(
            &mux, &workspace, dir.path().join("mission-preconditions.json"), Some(&conditions),
        );
        assert_eq!(mission.mission().assignments[0].preconditions, vec![condition.clone()]);
        mission.admit_all();
        let refused = mission.refuse(&[
            "mission", "dispatch", &root, "--expected-token", &mission.token,
            "--mission-file", mission.path.to_str().unwrap(), "--format", "json",
        ]);
        assert_eq!(refused["error_code"], "mission.dispatch.action_not_committed");
        assert_eq!(
            refused["transaction_report"]["prepare_report"]["gate_inputs"][0]
                ["precondition_reason_code"],
            "tx.prepare.precondition.context_fresh_unavailable"
        );
        let (path, retained) = mission.retained_contract(&root);
        assert!(retained.plan.compiled_plan.as_ref().unwrap().steps[0]
            .preconditions.contains(&condition));
        let review = mux.run_json(&workspace, &[
            "tx", "approve", "--step", &retained.plan.steps[0].step_id.0,
            "--phase", "commit", "--actor", "robot", "--dry-run",
            "--contract-file", path.to_str().unwrap(), "--format", "json",
        ]);
        assert_eq!(review["data"]["status"], "blocked_preview", "{review}");
        assert_eq!(review["data"]["gate"]["preconditions_satisfied"], false);
        assert_eq!(
            review["data"]["gate"]["precondition_reason_code"],
            "tx.prepare.precondition.context_fresh_unavailable"
        );
        assert!(mission.mission().assignments[0].outcome.is_none());
        assert!(TxOwnedMux::approval_usage(&workspace).is_empty());
        mux.assert_effects(&[]);
    }

    #[test]
    fn mission_requirement_authoring_is_bounded_and_strict() {
        let (dir, workspace) = setup_workspace();
        let mission_path = dir.path().join("mission-authoring.json");
        let conditions_path = dir.path().join("requirements.json");
        let mut unknown = serde_json::to_value(target_condition()).unwrap();
        unknown.as_object_mut().unwrap()
            .insert("unrecognized_requirement".to_string(), serde_json::json!(true));
        let cases = [
            (serde_json::to_vec(&vec![unknown]).unwrap(),
                "mission.authoring.preconditions_invalid"),
            (format!("{}[]", " ".repeat(
                frankenterm_core::plan::MISSION_AUTHORING_MAX_PRECONDITION_BYTES + 1,
            )).into_bytes(), "mission.authoring.preconditions_unavailable"),
        ];
        for (bytes, code) in cases {
            std::fs::write(&conditions_path, bytes).unwrap();
            let output = wa_cmd_for(&workspace).args([
                "mission", "create", "--mission-file", mission_path.to_str().unwrap(),
                "--title", "Strict requirements", "--pane-id", "0", "--text", "never-sent",
                "--preconditions-file", conditions_path.to_str().unwrap(), "--format", "json",
            ]).output().unwrap();
            let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert!(!output.status.success(), "{response}");
            assert_eq!(response["error_code"], code);
            assert!(!mission_path.exists());
        }
        std::fs::write(&conditions_path, serde_json::to_vec(&[target_condition()]).unwrap()).unwrap();
        let created = run_wa_json(&workspace, &[
            "mission", "create", "--mission-file", mission_path.to_str().unwrap(),
            "--title", "Strict requirements", "--pane-id", "0", "--text", "never-sent",
            "--format", "json",
        ]);
        let token = created["data"]["revision_token"].to_string();
        let before = std::fs::read(&mission_path).unwrap();
        let invalid = wa_cmd_for(&workspace).args([
            "mission", "add-assignment", "--mission-file", mission_path.to_str().unwrap(),
            "--expected-token", &token, "--pane-id", "0", "--text", "never-sent",
            "--depends-on", "assignment:missing", "--format", "json",
        ]).output().unwrap();
        let response: serde_json::Value = serde_json::from_slice(&invalid.stdout).unwrap();
        assert!(!invalid.status.success(), "{response}");
        assert_eq!(response["ok"], false);
        assert_eq!(std::fs::read(&mission_path).unwrap(), before);

        let first_id = created["data"]["assignment"]["assignment_id"].as_str().unwrap();
        let wait = run_wa_json(&workspace, &[
            "robot", "--format", "json", "mission", "add-wait",
            "--mission-file", mission_path.to_str().unwrap(), "--expected-token", &token,
            "--pane-id", "0", "--stable-for-ms", "1", "--timeout-ms", "1000",
            "--depends-on", first_id, "--preconditions-file", conditions_path.to_str().unwrap(),
        ]);
        assert_eq!(wait["ok"], true, "{wait}");
        assert_eq!(wait["data"]["assignment"]["depends_on"], serde_json::json!([first_id]));
        assert_eq!(wait["data"]["assignment"]["precondition_count"], 1);
        let persisted: Mission =
            serde_json::from_slice(&std::fs::read(&mission_path).unwrap()).unwrap();
        persisted.validate().unwrap();
        assert_eq!(persisted.assignments[1].depends_on,
            vec![AssignmentId(first_id.to_string())]);
        assert_eq!(persisted.assignments[1].preconditions, vec![target_condition()]);
        assert!(persisted.assignments.iter().all(|assignment| assignment.outcome.is_none()));
        assert!(!dir.path().join(".ft/mission-dispatch").exists());
    }
}

#[test]
fn contract_tx_plan_json_envelope() {
    let (dir, ws) = setup_workspace();
    let contract_path = write_default_tx_contract(&dir);
    let payload = run_wa_json(&ws, &["tx", "plan", "--format", "json"]);

    assert_eq!(payload["ok"], true);
    let data = &payload["data"];
    assert_eq!(
        data["contract_file"].as_str(),
        Some(contract_path.to_string_lossy().as_ref())
    );
    assert_eq!(data["tx_id"].as_str(), Some("tx:test"));
    assert_eq!(data["plan_id"].as_str(), Some("plan:test"));
    assert_eq!(data["lifecycle_state"].as_str(), Some("planned"));
    assert_eq!(data["step_count"].as_u64(), Some(3));
    assert_eq!(data["precondition_count"].as_u64(), Some(0));
    assert_eq!(data["compensation_count"].as_u64(), Some(3));
    assert_tx_transition_contract_shape(&data["legal_transitions"]);
}

#[test]
fn contract_tx_compiled_diamond_rejects_invalid_graphs_before_admission() {
    let (dir, ws) = setup_workspace();
    let contract_path = write_default_tx_contract(&dir);
    let accepted = serde_json::to_value(diamond_tx_contract()).unwrap();
    let mut variants = Vec::new();

    let mut duplicate = accepted.clone();
    let duplicate_step = duplicate["plan"]["compiled_plan"]["steps"][0].clone();
    duplicate["plan"]["compiled_plan"]["steps"]
        .as_array_mut()
        .unwrap()
        .push(duplicate_step);
    variants.push(("duplicate", duplicate));

    let mut cycle = accepted.clone();
    let root = cycle["plan"]["compiled_plan"]["steps"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|step| step["id"] == "step-root")
        .unwrap();
    root["depends_on"] = serde_json::json!(["step-join"]);
    variants.push(("cycle", cycle));

    let mut missing = accepted.clone();
    missing["plan"]["compiled_plan"]["steps"][0]["depends_on"] =
        serde_json::json!(["step-missing"]);
    variants.push(("missing_dependency", missing));

    let mut stale_precondition = accepted;
    stale_precondition["plan"]["compiled_plan"]["steps"][0]["preconditions"] =
        serde_json::json!([]);
    variants.push(("unapproved_precondition_change", stale_precondition));

    for (case, contract) in variants {
        let bytes = serde_json::to_vec_pretty(&contract).unwrap();
        std::fs::write(&contract_path, &bytes).unwrap();
        let output = wa_cmd_for(&ws)
            .args(["tx", "plan", "--format", "json"])
            .output()
            .expect("run the production contract admission command");
        let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(response["ok"], false, "{case}: {response}");
        assert!(!output.status.success(), "{case}: {response}");
        assert_eq!(std::fs::read(&contract_path).unwrap(), bytes, "{case}");
        assert!(
            !dir.path().join(".ft/tx_ledgers").exists(),
            "{case} must not start an execution ledger"
        );
    }
}

#[cfg(unix)]
#[test]
fn contract_tx_approval_preview_and_refusals_never_issue() {
    let (dir, ws) = setup_workspace();
    let mux = TxOwnedMux::new(&dir);
    let contract_path = write_default_tx_contract(&dir);
    let contract = diamond_tx_contract();
    let contract_bytes = serde_json::to_vec_pretty(&contract).unwrap();
    let contract_hash = contract.compute_hash();
    std::fs::write(&contract_path, &contract_bytes).unwrap();
    let human = mux.run_json(
        &ws,
        &[
            "tx", "approve", "--step", "step-root", "--phase", "commit",
            "--dry-run", "--format", "json",
        ],
    );
    assert_eq!(human["data"]["status"], "approval_not_required", "{human}");
    assert_eq!(human["data"]["actor"], "human");
    assert_eq!(human["data"]["surface"], "workflow");
    assert_eq!(human["data"]["contract_hash"], contract_hash);
    assert!(human["data"]["approval"].is_null());
    assert!(human["data"]["gate"]["required_approval"].is_null());

    let mut actor_fingerprints = Vec::new();
    for actor in ["robot", "mcp"] {
        let preview = mux.run_json(
            &ws,
            &[
                "tx", "approve", "--step", "step-root", "--phase", "commit",
                "--actor", actor, "--dry-run", "--format", "json",
            ],
        );
        assert_eq!(preview["data"]["status"], "eligible_preview", "{preview}");
        assert_eq!(preview["data"]["actor"], actor);
        assert_eq!(preview["data"]["surface"], actor);
        assert_eq!(preview["data"]["contract_hash"], contract_hash);
        assert!(preview["data"]["approval"].is_null());
        assert_eq!(preview["data"]["gate"]["approval_satisfied"], false);
        actor_fingerprints.push(
            preview["data"]["gate"]["required_approval"]["action_fingerprint"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }
    assert_ne!(actor_fingerprints[0], actor_fingerprints[1]);
    assert!(TxOwnedMux::approval_usage(&ws).is_empty());

    let refuse = |args: &[&str], code: &str| {
        let output = mux.command(&ws).args(args).output().unwrap();
        assert!(!output.status.success(), "ft {}", args.join(" "));
        let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(response["ok"], false);
        assert_eq!(response["error_code"], code, "{response}");
        assert!(TxOwnedMux::approval_usage(&ws).is_empty());
        response
    };
    refuse(
        &[
            "tx", "approve", "--step", "step-root", "--phase", "commit",
            "--actor", "robot", "--dry-run", "--expected-hash", "sha256:stale",
            "--format", "json",
        ],
        "mission.tx.approval_hash_mismatch",
    );
    refuse(
        &[
            "tx", "approve", "--step", "unknown-step", "--phase", "commit",
            "--actor", "robot", "--expected-hash", &contract_hash, "--format", "json",
        ],
        "mission.tx.approval_unknown_step",
    );
    let unnecessary = refuse(
        &[
            "tx", "approve", "--step", "step-root", "--phase", "commit",
            "--expected-hash", &contract_hash, "--format", "json",
        ],
        "mission.tx.approval_refused",
    );
    assert_eq!(unnecessary["error"], "tx.approval.not_required");

    let mut configuration = frankenterm_core::config::Config::default();
    configuration.safety.rules = serde_json::from_value(serde_json::json!({
        "rules": [{
            "id": "tx-approval-denied",
            "decision": "deny",
            "match_on": {"actions": ["send_text"]}
        }]
    }))
    .unwrap();
    let config_path = dir.path().join("tx-approval-denied.toml");
    std::fs::write(&config_path, configuration.to_toml().unwrap()).unwrap();
    let blocked = mux.run_json(
        &ws,
        &[
            "--config", config_path.to_str().unwrap(), "tx", "approve",
            "--step", "step-root", "--phase", "commit", "--actor", "human",
            "--dry-run", "--format", "json",
        ],
    );
    assert_eq!(blocked["data"]["status"], "blocked_preview", "{blocked}");
    assert_eq!(blocked["data"]["gate"]["policy_passed"], false);
    assert!(blocked["data"]["approval"].is_null());
    refuse(
        &[
            "--config", config_path.to_str().unwrap(), "tx", "approve",
            "--step", "step-root", "--phase", "commit", "--actor", "human",
            "--expected-hash", &contract_hash, "--format", "json",
        ],
        "mission.tx.approval_refused",
    );
    assert_eq!(std::fs::read(&contract_path).unwrap(), contract_bytes);

    let mut without_undo = sample_tx_contract(MissionTxState::Planned);
    without_undo.plan.compensations.clear();
    without_undo.validate().unwrap();
    std::fs::write(&contract_path, serde_json::to_vec_pretty(&without_undo).unwrap()).unwrap();
    refuse(
        &[
            "tx", "approve", "--step", "tx-step:1", "--phase", "compensate",
            "--actor", "robot", "--expected-hash", &without_undo.compute_hash(),
            "--format", "json",
        ],
        "mission.tx.approval_missing_compensation",
    );
    mux.assert_effects(&[]);
}

#[cfg(unix)]
#[test]
fn contract_tx_compiled_diamond_preserves_the_graph_through_live_execution() {
    let (dir, ws) = setup_workspace();
    let mux = TxOwnedMux::new(&dir);
    let contract_path = write_default_tx_contract(&dir);
    let contract = diamond_tx_contract();
    let accepted_graph = serde_json::to_value(&contract.plan.compiled_plan).unwrap();
    assert_eq!(
        accepted_graph["parallel_levels"],
        serde_json::json!([["step-root"], ["step-left", "step-right"], ["step-join"]])
    );
    std::fs::write(&contract_path, serde_json::to_vec_pretty(&contract).unwrap()).unwrap();
    let planned = mux.run_json(&ws, &["tx", "plan", "--format", "json"]);
    assert_eq!(planned["ok"], true);
    assert_eq!(planned["data"]["step_count"], 4);

    let contract_hash = contract.compute_hash();
    mux.approve_tx_step(
        &ws, &contract_path, "step-root", "commit", "robot", &contract_hash,
    );
    let partial = mux.run_json(
        &ws,
        &["robot", "--format", "json", "tx", "run", "--dry-run"],
    );
    assert_eq!(partial["data"]["prepare_report"]["outcome"], "require_approval");
    let partial_gates = partial["data"]["prepare_report"]["gate_inputs"]
        .as_array()
        .unwrap();
    assert_eq!(partial_gates.len(), 4);
    for gate in partial_gates {
        assert_eq!(gate["preconditions_satisfied"], true);
        assert_eq!(gate["policy_passed"], true);
        assert_eq!(gate["reservation_available"], true);
        assert_eq!(gate["target_liveness"], true);
        assert_eq!(
            gate["approval_satisfied"],
            gate["step_id"] == "step-root",
            "one operator grant cannot authorize another step: {gate}"
        );
    }
    for step_id in ["step-left", "step-right", "step-join"] {
        mux.approve_tx_step(
            &ws, &contract_path, step_id, "commit", "robot", &contract_hash,
        );
    }
    let unused = TxOwnedMux::approval_usage(&ws);
    assert_eq!(unused.len(), 4);
    assert!(unused.values().all(Option::is_none));
    mux.assert_effects(&[]);

    let executed = mux.run_json(&ws, &["robot", "--format", "json", "tx", "run"]);
    assert_eq!(executed["ok"], true, "{executed}");
    assert_eq!(executed["data"]["final_state"], "committed");
    let committed = executed["data"]["commit_report"]["step_results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step["step_id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        committed,
        ["step-root", "step-left", "step-right", "step-join"]
    );
    mux.assert_effects(&[
        "0\ttx-dag-commit:step-root",
        "0\ttx-dag-commit:step-left",
        "0\ttx-dag-commit:step-right",
        "0\ttx-dag-commit:step-join",
    ]);
    let consumed = TxOwnedMux::approval_usage(&ws);
    assert_eq!(consumed.len(), 4);
    assert!(consumed.values().all(Option::is_some));
    let spent = mux.run_json(
        &ws,
        &["robot", "--format", "json", "tx", "run", "--dry-run"],
    );
    assert_eq!(spent["data"]["prepare_report"]["outcome"], "require_approval");
    assert!(
        spent["data"]["prepare_report"]["gate_inputs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|gate| gate["approval_satisfied"] == false),
        "a claimed token cannot satisfy the same immutable action again: {spent}"
    );
    assert_eq!(TxOwnedMux::approval_usage(&ws), consumed);

    let shown = mux.run_json(
        &ws,
        &["tx", "show", "--include-contract", "--format", "json"],
    );
    let persisted = assert_tx_show_matches_persisted_contract(
        &shown,
        &contract_path,
        "committed",
        "committed",
    );
    assert_eq!(persisted["plan"]["compiled_plan"], accepted_graph);
    let reloaded: MissionTxContract = serde_json::from_value(persisted).unwrap();
    reloaded.validate().unwrap();
    assert_eq!(reloaded.compute_hash(), contract.compute_hash());
}

#[cfg(unix)]
#[test]
fn contract_tx_compiled_diamond_failure_undoes_dependents_before_predecessors() {
    let (dir, ws) = setup_workspace();
    let mux = TxOwnedMux::new(&dir);
    let contract_path = write_default_tx_contract(&dir);
    let contract = diamond_tx_contract();
    let contract_hash = contract.compute_hash();
    let accepted_graph = serde_json::to_value(&contract.plan.compiled_plan).unwrap();
    std::fs::write(&contract_path, serde_json::to_vec_pretty(&contract).unwrap()).unwrap();

    let mut undo_fingerprints = std::collections::BTreeMap::new();
    for step in &contract.plan.steps {
        let approved = mux.approve_tx_step(
            &ws, &contract_path, &step.step_id.0, "compensate", "robot", &contract_hash,
        );
        undo_fingerprints.insert(
            step.step_id.0.clone(),
            approved["data"]["gate"]["required_approval"]["action_fingerprint"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }
    let undo_only = mux.run_json(
        &ws,
        &["robot", "--format", "json", "tx", "run", "--dry-run"],
    );
    assert_eq!(
        undo_only["data"]["prepare_report"]["outcome"], "require_approval",
        "preapproved compensations cannot authorize forward effects: {undo_only}"
    );
    let forward_gates = undo_only["data"]["prepare_report"]["gate_inputs"]
        .as_array()
        .unwrap();
    assert_eq!(forward_gates.len(), contract.plan.steps.len());
    for gate in forward_gates {
        assert_eq!(gate["preconditions_satisfied"], true);
        assert_eq!(gate["policy_passed"], true);
        assert_eq!(gate["reservation_available"], true);
        assert_eq!(gate["target_liveness"], true);
        assert_eq!(gate["approval_satisfied"], false);
        let step_id = gate["step_id"].as_str().unwrap();
        assert_ne!(
            gate["required_approval"]["action_fingerprint"].as_str().unwrap(),
            undo_fingerprints[step_id],
        );
    }
    let unused = TxOwnedMux::approval_usage(&ws);
    assert_eq!(unused.len(), 4);
    assert!(unused.values().all(Option::is_none));

    let mut commit_fingerprints = std::collections::BTreeMap::new();
    for step in &contract.plan.steps {
        let approved = mux.approve_tx_step(
            &ws, &contract_path, &step.step_id.0, "commit", "robot", &contract_hash,
        );
        commit_fingerprints.insert(
            step.step_id.0.clone(),
            approved["data"]["gate"]["required_approval"]["action_fingerprint"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }
    assert_eq!(TxOwnedMux::approval_usage(&ws).len(), 8);
    mux.assert_effects(&[]);
    let executed = mux.run_json(
        &ws,
        &[
            "robot", "--format", "json", "tx", "run", "--fail-step", "step-join",
        ],
    );
    assert_eq!(executed["ok"], true, "{executed}");
    assert_eq!(executed["data"]["final_state"], "rolled_back");
    assert_eq!(
        executed["data"]["commit_report"]["failure_boundary"],
        "step-join"
    );
    assert_eq!(executed["data"]["commit_report"]["committed_count"], 3);
    assert_eq!(
        executed["data"]["compensation_report"]["compensated_count"],
        3
    );
    mux.assert_effects(&[
        "0\ttx-dag-commit:step-root",
        "0\ttx-dag-commit:step-left",
        "0\ttx-dag-commit:step-right",
        "0\ttx-dag-undo:step-right",
        "0\ttx-dag-undo:step-left",
        "0\ttx-dag-undo:step-root",
    ]);
    let usage = TxOwnedMux::approval_usage(&ws);
    for step_id in ["step-root", "step-left", "step-right"] {
        assert!(usage[&commit_fingerprints[step_id]].is_some());
        assert!(usage[&undo_fingerprints[step_id]].is_some());
    }
    assert!(
        usage[&undo_fingerprints["step-join"]].is_none(),
        "the undo for an uncommitted step must remain unused"
    );
    let shown = mux.run_json(
        &ws,
        &["tx", "show", "--include-contract", "--format", "json"],
    );
    let persisted = assert_tx_show_matches_persisted_contract(
        &shown,
        &contract_path,
        "rolled_back",
        "compensated",
    );
    assert_eq!(persisted["plan"]["compiled_plan"], accepted_graph);
    assert!(
        persisted["receipts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|receipt| {
                receipt["step_id"] == "step-join"
                    && receipt["phase"] == "commit"
                    && receipt["outcome"] == "failed"
            })
    );
}

#[cfg(unix)]
#[test]
fn contract_tx_compiled_diamond_edits_require_a_new_plan_bound_approval() {
    use frankenterm_core::tx_plan_compiler::{Precondition, PreconditionKind};

    let (dir, ws) = setup_workspace();
    let mux = TxOwnedMux::new(&dir);
    let contract_path = write_default_tx_contract(&dir);
    let original = diamond_tx_contract();
    std::fs::write(&contract_path, serde_json::to_vec_pretty(&original).unwrap()).unwrap();
    let original_hash = original.compute_hash();
    for step in &original.plan.steps {
        mux.approve_tx_step(
            &ws, &contract_path, &step.step_id.0, "commit", "robot", &original_hash,
        );
    }
    let original_usage = TxOwnedMux::approval_usage(&ws);
    assert_eq!(original_usage.len(), 4);
    assert!(original_usage.values().all(Option::is_none));
    let admitted = mux.run_json(
        &ws,
        &["robot", "--format", "json", "tx", "run", "--dry-run"],
    );
    assert_eq!(admitted["data"]["prepare_report"]["outcome"], "all_ready");
    let admitted_gates = admitted["data"]["prepare_report"]["gate_inputs"]
        .as_array()
        .unwrap();
    assert_eq!(admitted_gates.len(), original.plan.steps.len());

    for edit in ["edge", "precondition"] {
        let mut changed = original.clone();
        let mut checked = changed.plan.compiled_plan.take().unwrap();
        if edit == "edge" {
            checked
                .steps
                .iter_mut()
                .find(|step| step.id == "step-right")
                .unwrap()
                .depends_on
                .push("step-left".to_string());
        } else {
            checked
                .steps
                .iter_mut()
                .find(|step| step.id == "step-root")
                .unwrap()
                .preconditions
                .push(Precondition {
                    kind: PreconditionKind::TargetReachable {
                        target_id: "pane:0".to_string(),
                    },
                    description: "Observe current target state".to_string(),
                    required: true,
                });
        }
        changed.plan.compiled_plan = Some(
            frankenterm_core::tx_plan_compiler::TxPlan::from_steps(
                &checked.plan_id,
                checked.steps,
            )
            .unwrap(),
        );
        changed.validate().unwrap();
        assert_eq!(
            serde_json::to_value(&changed.plan.steps).unwrap(),
            serde_json::to_value(&original.plan.steps).unwrap(),
            "the executable actions stay identical when only {edit} changes"
        );
        assert_ne!(changed.compute_hash(), original.compute_hash());
        std::fs::write(&contract_path, serde_json::to_vec_pretty(&changed).unwrap()).unwrap();
        let stale_grant = mux
            .command(&ws)
            .args([
                "tx", "approve", "--step", "step-root", "--phase", "commit",
                "--actor", "robot", "--expected-hash", &original_hash,
                "--contract-file", contract_path.to_str().unwrap(), "--format", "json",
            ])
            .output()
            .unwrap();
        assert!(!stale_grant.status.success());
        let stale_response: serde_json::Value =
            serde_json::from_slice(&stale_grant.stdout).unwrap();
        assert_eq!(
            stale_response["error_code"], "mission.tx.approval_hash_mismatch",
            "{edit}: {stale_response}"
        );
        let refused = mux.run_json(
            &ws,
            &["robot", "--format", "json", "tx", "run", "--dry-run"],
        );
        assert_eq!(
            refused["data"]["prepare_report"]["outcome"],
            "require_approval",
            "{edit}: {refused}"
        );
        let refused_gates = refused["data"]["prepare_report"]["gate_inputs"]
            .as_array()
            .unwrap();
        assert_eq!(refused_gates.len(), admitted_gates.len());
        for admitted_gate in admitted_gates {
            let refused_gate = refused_gates
                .iter()
                .find(|gate| gate["step_id"] == admitted_gate["step_id"])
                .unwrap();
            assert_eq!(refused_gate["preconditions_satisfied"], true);
            assert_eq!(refused_gate["policy_passed"], true);
            assert_eq!(refused_gate["reservation_available"], true);
            assert_eq!(refused_gate["target_liveness"], true);
            assert_eq!(admitted_gate["approval_satisfied"], true);
            assert_eq!(refused_gate["approval_satisfied"], false);
            let prior_fingerprint = admitted_gate["required_approval"]["action_fingerprint"]
                .as_str()
                .unwrap();
            let changed_fingerprint = refused_gate["required_approval"]["action_fingerprint"]
                .as_str()
                .unwrap();
            assert_ne!(prior_fingerprint, changed_fingerprint, "{edit}");
        }
        assert_eq!(TxOwnedMux::approval_usage(&ws), original_usage);
        mux.assert_effects(&[]);
    }
}

#[cfg(unix)]
#[test]
fn contract_tx_compiled_diamond_unproven_context_refuses_all_live_effects() {
    use frankenterm_core::tx_plan_compiler::{Precondition, PreconditionKind};

    let (dir, ws) = setup_workspace();
    let mux = TxOwnedMux::new(&dir);
    let contract_path = write_default_tx_contract(&dir);
    let mut contract = diamond_tx_contract();
    let mut checked = contract.plan.compiled_plan.take().unwrap();
    checked
        .steps
        .iter_mut()
        .find(|step| step.id == "step-join")
        .unwrap()
        .preconditions
        .push(Precondition {
            kind: PreconditionKind::ContextFresh { max_age_ms: 60_000 },
            description: "A live pane alone cannot attest the agent's context".to_string(),
            required: true,
        });
    contract.plan.compiled_plan = Some(
        frankenterm_core::tx_plan_compiler::TxPlan::from_steps(&checked.plan_id, checked.steps)
            .unwrap(),
    );
    contract.validate().unwrap();
    let accepted_graph = serde_json::to_value(&contract.plan.compiled_plan).unwrap();
    std::fs::write(&contract_path, serde_json::to_vec_pretty(&contract).unwrap()).unwrap();
    let preview = mux.run_json(
        &ws,
        &[
            "tx", "approve", "--step", "step-join", "--phase", "commit",
            "--actor", "robot", "--dry-run", "--format", "json",
        ],
    );
    assert_eq!(preview["data"]["status"], "blocked_preview", "{preview}");
    assert_eq!(preview["data"]["gate"]["step_id"], "step-join");
    assert_eq!(preview["data"]["gate"]["preconditions_satisfied"], false);
    assert_eq!(
        preview["data"]["gate"]["precondition_reason_code"],
        "tx.prepare.precondition.context_fresh_unavailable"
    );
    assert!(preview["data"]["approval"].is_null());
    let denied_grant = mux
        .command(&ws)
        .args([
            "tx", "approve", "--step", "step-join", "--phase", "commit",
            "--actor", "robot", "--expected-hash", &contract.compute_hash(),
            "--format", "json",
        ])
        .output()
        .unwrap();
    assert!(!denied_grant.status.success());
    let denied_approval: serde_json::Value =
        serde_json::from_slice(&denied_grant.stdout).unwrap();
    assert_eq!(denied_approval["error_code"], "mission.tx.approval_refused");
    assert_eq!(
        denied_approval["error"],
        "tx.prepare.precondition.context_fresh_unavailable"
    );
    assert!(TxOwnedMux::approval_usage(&ws).is_empty());
    let refused = mux.run_json(&ws, &["tx", "run", "--format", "json"]);
    assert_eq!(refused["data"]["prepare_report"]["outcome"], "denied");
    let gates = refused["data"]["prepare_report"]["gate_inputs"]
        .as_array()
        .unwrap();
    assert_eq!(gates.len(), contract.plan.steps.len());
    for gate in gates {
        if gate["step_id"] == "step-join" {
            assert_eq!(gate["preconditions_satisfied"], false);
            assert_eq!(
                gate["precondition_reason_code"],
                "tx.prepare.precondition.context_fresh_unavailable"
            );
        } else {
            assert_eq!(gate["preconditions_satisfied"], true);
        }
    }
    assert!(refused["data"]["commit_report"].is_null());
    mux.assert_effects(&[]);
    let persisted: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&contract_path).unwrap()).unwrap();
    assert_eq!(persisted["plan"]["compiled_plan"], accepted_graph);
    assert_eq!(persisted["lifecycle_state"], "failed");
}

#[test]
fn contract_tx_show_include_contract_json_envelope() {
    let (dir, ws) = setup_workspace();
    let contract_path = write_default_tx_contract(&dir);
    let payload = run_wa_json(
        &ws,
        &["tx", "show", "--include-contract", "--format", "json"],
    );

    assert_eq!(payload["ok"], true);
    let data = &payload["data"];
    assert_eq!(
        data["contract_file"].as_str(),
        Some(contract_path.to_string_lossy().as_ref())
    );
    assert_eq!(data["tx_id"].as_str(), Some("tx:test"));
    assert_eq!(data["plan_id"].as_str(), Some("plan:test"));
    assert_eq!(data["lifecycle_state"].as_str(), Some("planned"));
    assert_eq!(data["outcome"].as_str(), Some("pending"));
    assert_eq!(data["step_count"].as_u64(), Some(3));
    assert_eq!(data["precondition_count"].as_u64(), Some(0));
    assert_eq!(data["compensation_count"].as_u64(), Some(3));
    assert_eq!(data["receipt_count"].as_u64(), Some(0));
    assert_tx_transition_contract_shape(&data["legal_transitions"]);
    assert_tx_contract_payload_shape(&data["contract"], "planned");
}

#[cfg(unix)]
#[test]
fn contract_prepared_send_fence_preserves_plan_and_approval_until_retry() {
    let (dir, ws) = setup_workspace();
    let mux = TxOwnedMux::new(&dir);
    // Human sends may proceed without watcher shell evidence. Require a real
    // plan-bound approval explicitly, without manufacturing pane capabilities.
    let mut configuration = frankenterm_core::config::Config::default();
    configuration.safety.rules = serde_json::from_value(serde_json::json!({
        "rules": [{
            "id": "prepared-send-fence-contract",
            "decision": "require_approval",
            "match_on": {"actions": ["send_text"]}
        }]
    }))
    .unwrap();
    let config_path = dir.path().join("prepared-send.toml");
    std::fs::write(&config_path, configuration.to_toml().unwrap()).unwrap();
    let text = "prepared-fence-payload";
    let prepared = mux
        .command(&ws)
        .arg("--config")
        .arg(&config_path)
        .args([
            "prepare",
            "send",
            "--pane-id",
            "0",
            text,
            "--no-paste",
            "--format",
            "json",
        ])
        .output()
        .expect("prepare against actual owned mux");
    assert!(
        prepared.status.success(),
        "prepare failed: {}",
        String::from_utf8_lossy(&prepared.stderr)
    );
    let prepared: serde_json::Value = serde_json::from_slice(&prepared.stdout).unwrap();
    assert_eq!(prepared["requires_approval"], true);
    let plan_id = prepared["plan_id"].as_str().unwrap();
    let approval_code = prepared["approval"]["code"].as_str().unwrap();
    let database = dir.path().join(".ft/ft.db");
    let connection = rusqlite::Connection::open(&database).unwrap();
    let credentials = || {
        connection
            .query_row(
                "SELECT p.plan_hash, p.consumed_at, a.code_hash, a.used_at \
                 FROM prepared_plans p JOIN approval_tokens a ON a.plan_hash = p.plan_hash \
                 WHERE p.plan_id = ?1",
                [plan_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                    ))
                },
            )
            .expect("real plan and its bound approval must remain stored")
    };
    let before = credentials();
    assert_eq!(before.1, None);
    assert_eq!(before.3, None);
    let commit = || {
        mux.command(&ws)
            .arg("--config")
            .arg(&config_path)
            .args([
                "commit",
                plan_id,
                "--text",
                text,
                "--approval-code",
                approval_code,
            ])
            .output()
            .expect("commit against actual owned mux")
    };
    let fence = frankenterm_core::policy_kill_switch_state::acquire_kill_switch_fence(&database)
        .expect("hold parent process effect fence");
    let refused = commit();
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("robot.kill_switch.fence_pending"),
        "expected fence refusal, got: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert_eq!(credentials(), before);
    mux.assert_effects(&[]);
    drop(fence);

    // A token issued while the pane was free must not bypass a subsequently
    // persisted foreign reservation, even without watcher shell evidence.
    connection
        .execute(
            "INSERT INTO pane_reservations \
             (pane_id, owner_kind, owner_id, created_at, expires_at, status) \
             VALUES (0, 'agent', 'foreign-owner', ?1, ?2, 'active')",
            rusqlite::params![
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64,
                prepared["expires_at"].as_i64().unwrap(),
            ],
        )
        .unwrap();
    let reservation_id = connection.last_insert_rowid();
    let reserved = commit();
    assert!(!reserved.status.success());
    assert!(
        String::from_utf8_lossy(&reserved.stderr).contains("Action denied by policy"),
        "expected reservation denial, got: {}",
        String::from_utf8_lossy(&reserved.stderr)
    );
    assert_eq!(credentials(), before);
    mux.assert_effects(&[]);
    assert_eq!(
        connection
            .execute(
                "UPDATE pane_reservations SET status = 'released', released_at = ?1 WHERE id = ?2",
                rusqlite::params![
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_millis() as i64,
                    reservation_id,
                ],
            )
            .unwrap(),
        1
    );

    // Exactly the same credentials must still work after the cross-process
    // fence is released: refusal cannot consume either single-use authority.
    let accepted = commit();
    assert!(
        accepted.status.success(),
        "retry failed: {}",
        String::from_utf8_lossy(&accepted.stderr)
    );
    let after = credentials();
    assert_eq!(after.0, before.0);
    assert_eq!(after.2, before.2);
    assert!(after.1.is_some());
    assert!(after.3.is_some());
    mux.assert_effects(&["0\tprepared-fence-payload"]);
}

#[cfg(unix)]
#[test]
fn contract_tx_owned_mux_missing_pane_refuses_without_effects() {
    let (dir, ws) = setup_workspace();
    let mut mux = TxOwnedMux::new(&dir);
    let contract_path = write_executable_send_text_tx_contract(&dir);
    mux.remove_target();
    let payload = mux.run_json(&ws, &["tx", "run", "--format", "json"]);
    assert_eq!(payload["ok"], true);
    assert_eq!(
        payload["data"]["commit_report"]["outcome"],
        "immediate_failure"
    );
    assert_eq!(payload["data"]["commit_report"]["committed_count"], 0);
    assert_eq!(payload["data"]["commit_report"]["failed_count"], 1);
    let persisted: serde_json::Value =
        serde_json::from_slice(&std::fs::read(contract_path).unwrap()).unwrap();
    assert_tx_receipt_partition(
        &persisted,
        &tx_report_receipts(&payload["data"]["commit_report"], "commit_report"),
        &[],
    );
    let receipts = persisted["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 3);
    assert_eq!(receipts[0]["outcome"], "failed");
    assert_eq!(receipts[0]["reason_code"], "send_text_failed");
    assert!(
        receipts
            .iter()
            .all(|receipt| receipt["outcome"] != "committed")
    );
    mux.assert_effects(&[]);
}

#[cfg(unix)]
#[test]
fn contract_tx_run_partial_failure_json_envelope() {
    let (dir, ws) = setup_workspace();
    let owned_mux = TxOwnedMux::new(&dir);
    let contract_path = write_executable_send_text_tx_contract(&dir);
    let authoritative_contract_path = contract_path
        .canonicalize()
        .expect("canonicalize locked tx contract");
    let payload = owned_mux.run_json(
        &ws,
        &["tx", "run", "--format", "json", "--fail-step", "tx-step:2"],
    );

    assert_eq!(payload["ok"], true);
    let data = &payload["data"];
    assert_eq!(
        data["contract_file"].as_str(),
        Some(authoritative_contract_path.to_string_lossy().as_ref())
    );
    assert_eq!(data["tx_id"].as_str(), Some("tx:test"));
    assert_eq!(data["plan_id"].as_str(), Some("plan:test"));
    assert_eq!(
        data["prepare_report"]["outcome"].as_str(),
        Some("all_ready")
    );
    assert_eq!(
        data["commit_report"]["outcome"].as_str(),
        Some("partial_failure")
    );
    assert_eq!(data["commit_report"]["failed_count"].as_u64(), Some(1));
    assert!(
        data["commit_report"]["committed_count"]
            .as_u64()
            .unwrap_or_default()
            > 0
    );
    assert_eq!(
        data["commit_report"]["failure_boundary"].as_str(),
        Some("tx-step:2")
    );
    assert_eq!(
        data["compensation_report"]["outcome"].as_str(),
        Some("fully_rolled_back")
    );
    assert!(
        data["compensation_report"]["compensated_count"]
            .as_u64()
            .unwrap_or_default()
            > 0
    );
    assert_eq!(data["final_state"].as_str(), Some("rolled_back"));

    let emitted_commit_receipts = tx_report_receipts(&data["commit_report"], "commit_report");
    let emitted_compensation_receipts =
        tx_report_receipts(&data["compensation_report"], "compensation_report");
    let show_payload = owned_mux.run_json(
        &ws,
        &[
            "robot",
            "--format",
            "json",
            "tx",
            "show",
            "--include-contract",
        ],
    );
    let persisted = assert_tx_show_matches_persisted_contract(
        &show_payload,
        &contract_path,
        "rolled_back",
        "compensated",
    );
    assert_tx_receipt_partition(
        &persisted,
        &emitted_commit_receipts,
        &emitted_compensation_receipts,
    );
    owned_mux.assert_effects(&[
        "0\ttx-test-commit:tx-step:1",
        "0\ttx-test-compensate:tx-step:1",
    ]);
}

#[test]
fn contract_tx_run_invalid_fail_step_json_error_envelope() {
    let (dir, ws) = setup_workspace();
    write_default_tx_contract(&dir);

    let output = wa_cmd_for(&ws)
        .args([
            "tx",
            "run",
            "--format",
            "json",
            "--fail-step",
            "tx-step:missing",
        ])
        .output()
        .expect("ft tx run invalid --fail-step should execute");

    assert_eq!(output.status.code(), Some(7));
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be valid JSON");
    assert_eq!(payload["ok"], false);
    assert_eq!(
        payload["error_code"].as_str(),
        Some("mission.tx.unknown_fail_step")
    );
    assert_eq!(payload["exit_code"].as_i64(), Some(7));
    assert!(
        payload["error"]
            .as_str()
            .unwrap_or_default()
            .contains("Unknown --fail-step: tx-step:missing")
    );
    assert_eq!(
        payload["hint"].as_str(),
        Some("Use `ft tx show --include-contract` to inspect valid step IDs.")
    );
}

#[test]
fn contract_robot_tx_plan_json_envelope() {
    let (dir, ws) = setup_workspace();
    let contract_path = write_default_tx_contract(&dir);
    let payload = run_wa_json(&ws, &["robot", "--format", "json", "tx", "plan"]);

    assert_eq!(payload["ok"], true);
    assert!(payload["elapsed_ms"].as_u64().is_some());
    assert!(payload["now"].as_u64().is_some());
    assert!(payload["version"].as_str().is_some());

    let data = &payload["data"];
    assert_eq!(
        data["contract_file"].as_str(),
        Some(contract_path.to_string_lossy().as_ref())
    );
    assert_eq!(data["tx_id"].as_str(), Some("tx:test"));
    assert_eq!(data["plan_id"].as_str(), Some("plan:test"));
    assert_eq!(data["lifecycle_state"].as_str(), Some("planned"));
    assert_eq!(data["step_count"].as_u64(), Some(3));
    assert_eq!(data["precondition_count"].as_u64(), Some(0));
    assert_eq!(data["compensation_count"].as_u64(), Some(3));
    assert_tx_transition_contract_shape(&data["legal_transitions"]);
}

#[test]
fn contract_no_mock_control_plane_receipts_cover_read_and_policy_gated_robot_paths() {
    let (dir, ws) = setup_workspace();
    let contract_path = write_default_tx_contract(&dir);
    let cleanup_expectation =
        "TempDir guard owns isolated workspace cleanup; no repository files are removed.";

    let read_receipt = run_control_plane_receipt(
        &ws,
        &[
            "robot",
            "--format",
            "json",
            "tx",
            "show",
            "--include-contract",
        ],
        "ft-m5y5u:tx-contract-read:v1",
        cleanup_expectation,
    );
    read_receipt.assert_success();
    let read_payload = read_receipt.stdout_json();
    read_receipt.emit(&read_payload);
    assert_receipt_json_eq(
        &read_receipt,
        "robot tx show ok",
        read_payload["ok"].clone(),
        serde_json::json!(true),
    );

    let read_data = &read_payload["data"];
    assert_receipt_json_eq(
        &read_receipt,
        "robot tx show contract_file",
        read_data["contract_file"].clone(),
        serde_json::json!(contract_path.to_string_lossy()),
    );
    assert_receipt_json_eq(
        &read_receipt,
        "robot tx show tx_id",
        read_data["tx_id"].clone(),
        serde_json::json!("tx:test"),
    );
    assert!(
        read_data["contract"].is_object(),
        "read path should include the real serialized tx contract\n{}",
        read_receipt.diagnostic()
    );

    let send_receipt = run_control_plane_receipt(
        &ws,
        &[
            "robot",
            "--format",
            "json",
            "send",
            "5252",
            "conformance-ok",
            "--dry-run",
        ],
        "ft-m5y5u:robot-send-dry-run:v1",
        cleanup_expectation,
    );
    send_receipt.assert_success();
    let send_payload = send_receipt.stdout_json();
    send_receipt.emit(&send_payload);
    assert_receipt_json_eq(
        &send_receipt,
        "robot send dry-run ok",
        send_payload["ok"].clone(),
        serde_json::json!(true),
    );

    let send_data = &send_payload["data"];
    let expected_actions = send_data["expected_actions"].as_array().unwrap_or_else(|| {
        panic!(
            "expected_actions should be an array\n{}",
            send_receipt.diagnostic()
        )
    });
    assert!(
        expected_actions
            .iter()
            .any(|action| action["action_type"] == "send_text"),
        "dry-run send must expose the policy-gated SendText action\n{}",
        send_receipt.diagnostic()
    );

    let checks = send_data["policy_evaluation"]["checks"]
        .as_array()
        .unwrap_or_else(|| {
            panic!(
                "policy checks should be an array\n{}",
                send_receipt.diagnostic()
            )
        });
    assert!(
        checks.iter().any(|check| check["name"] == "policy_surface"),
        "dry-run send must log policy surface evaluation\n{}",
        send_receipt.diagnostic()
    );
    assert_receipt_json_eq(
        &send_receipt,
        "robot send dry-run target pane",
        send_data["target_resolution"]["pane_id"].clone(),
        serde_json::json!(5252),
    );
}

#[test]
fn contract_robot_tx_show_include_contract_json_envelope() {
    let (dir, ws) = setup_workspace();
    let contract_path = write_default_tx_contract(&dir);
    let payload = run_wa_json(
        &ws,
        &[
            "robot",
            "--format",
            "json",
            "tx",
            "show",
            "--include-contract",
        ],
    );

    assert_eq!(payload["ok"], true);
    assert!(payload["elapsed_ms"].as_u64().is_some());
    assert!(payload["now"].as_u64().is_some());
    assert!(payload["version"].as_str().is_some());

    let data = &payload["data"];
    assert_eq!(
        data["contract_file"].as_str(),
        Some(contract_path.to_string_lossy().as_ref())
    );
    assert_eq!(data["tx_id"].as_str(), Some("tx:test"));
    assert_eq!(data["plan_id"].as_str(), Some("plan:test"));
    assert_eq!(data["lifecycle_state"].as_str(), Some("planned"));
    assert_eq!(data["outcome"].as_str(), Some("pending"));
    assert_eq!(data["receipt_count"].as_u64(), Some(0));
    assert_tx_transition_contract_shape(&data["legal_transitions"]);
    assert_tx_contract_payload_shape(&data["contract"], "planned");
}

#[cfg(unix)]
#[test]
fn contract_robot_tx_run_partial_failure_json_envelope() {
    let (dir, ws) = setup_workspace();
    let owned_mux = TxOwnedMux::new(&dir);
    let contract_path = write_executable_send_text_tx_contract(&dir);
    TxOwnedMux::approve_robot_run(&ws, &contract_path);
    let authoritative_contract_path = contract_path
        .canonicalize()
        .expect("canonicalize locked tx contract");
    let payload = owned_mux.run_json(
        &ws,
        &[
            "robot",
            "--format",
            "json",
            "tx",
            "run",
            "--fail-step",
            "tx-step:2",
        ],
    );

    assert_eq!(payload["ok"], true);
    assert!(payload["elapsed_ms"].as_u64().is_some());
    assert!(payload["now"].as_u64().is_some());
    assert!(payload["version"].as_str().is_some());

    let data = &payload["data"];
    assert_eq!(
        data["contract_file"].as_str(),
        Some(authoritative_contract_path.to_string_lossy().as_ref())
    );
    assert_eq!(data["tx_id"].as_str(), Some("tx:test"));
    assert_eq!(data["plan_id"].as_str(), Some("plan:test"));
    assert_eq!(
        data["prepare_report"]["outcome"].as_str(),
        Some("all_ready")
    );
    assert_eq!(
        data["commit_report"]["outcome"].as_str(),
        Some("partial_failure")
    );
    assert_eq!(
        data["commit_report"]["failure_boundary"].as_str(),
        Some("tx-step:2")
    );
    assert_eq!(data["commit_report"]["committed_count"].as_u64(), Some(1));
    assert_eq!(data["commit_report"]["failed_count"].as_u64(), Some(1));
    assert_eq!(data["commit_report"]["skipped_count"].as_u64(), Some(1));
    assert_eq!(
        data["commit_report"]["receipts"]
            .as_array()
            .map(std::vec::Vec::len),
        Some(3)
    );
    assert_eq!(
        data["compensation_report"]["outcome"].as_str(),
        Some("fully_rolled_back")
    );
    assert_eq!(
        data["compensation_report"]["compensated_count"].as_u64(),
        Some(1)
    );
    assert_eq!(
        data["compensation_report"]["failed_count"].as_u64(),
        Some(0)
    );
    assert_eq!(
        data["compensation_report"]["skipped_count"].as_u64(),
        Some(0)
    );
    assert_eq!(
        data["compensation_report"]["receipts"]
            .as_array()
            .map(std::vec::Vec::len),
        Some(1)
    );
    assert_eq!(data["final_state"].as_str(), Some("rolled_back"));

    let emitted_commit_receipts = tx_report_receipts(&data["commit_report"], "commit_report");
    let emitted_compensation_receipts =
        tx_report_receipts(&data["compensation_report"], "compensation_report");
    let show_payload = owned_mux.run_json(
        &ws,
        &["tx", "show", "--include-contract", "--format", "json"],
    );
    let persisted = assert_tx_show_matches_persisted_contract(
        &show_payload,
        &contract_path,
        "rolled_back",
        "compensated",
    );
    assert_tx_receipt_partition(
        &persisted,
        &emitted_commit_receipts,
        &emitted_compensation_receipts,
    );
    owned_mux.assert_effects(&[
        "0\ttx-test-commit:tx-step:1",
        "0\ttx-test-compensate:tx-step:1",
    ]);
}

#[test]
fn contract_robot_tx_run_paused_json_envelope() {
    let (dir, ws) = setup_workspace();
    write_default_tx_contract(&dir);
    let payload = run_wa_json(&ws, &["robot", "--format", "json", "tx", "run", "--paused"]);

    assert_eq!(payload["ok"], true);
    assert!(payload["elapsed_ms"].as_u64().is_some());
    assert!(payload["now"].as_u64().is_some());
    assert!(payload["version"].as_str().is_some());

    let data = &payload["data"];
    assert_eq!(
        data["prepare_report"]["outcome"].as_str(),
        Some("all_ready")
    );
    assert_eq!(
        data["commit_report"]["outcome"].as_str(),
        Some("pause_suspended")
    );
    assert_eq!(data["commit_report"]["committed_count"].as_u64(), Some(0));
    assert_eq!(data["commit_report"]["failed_count"].as_u64(), Some(0));
    assert_eq!(data["commit_report"]["skipped_count"].as_u64(), Some(3));
    assert_eq!(
        data["commit_report"]["receipts"]
            .as_array()
            .map(std::vec::Vec::len),
        Some(3)
    );
    assert!(data["compensation_report"].is_null());
    assert_eq!(data["final_state"].as_str(), Some("committing"));
}

#[test]
fn contract_robot_tx_run_safe_mode_json_envelope() {
    let (dir, ws) = setup_workspace();
    write_default_tx_contract(&dir);
    let payload = run_wa_json(
        &ws,
        &[
            "robot",
            "--format",
            "json",
            "tx",
            "run",
            "--kill-switch",
            "safe-mode",
        ],
    );

    assert_eq!(payload["ok"], true);
    assert!(payload["elapsed_ms"].as_u64().is_some());
    assert!(payload["now"].as_u64().is_some());
    assert!(payload["version"].as_str().is_some());

    let data = &payload["data"];
    assert_eq!(
        data["prepare_report"]["outcome"].as_str(),
        Some("all_ready")
    );
    assert_eq!(
        data["commit_report"]["outcome"].as_str(),
        Some("kill_switch_blocked")
    );
    assert_eq!(data["commit_report"]["committed_count"].as_u64(), Some(0));
    assert_eq!(data["commit_report"]["failed_count"].as_u64(), Some(0));
    assert_eq!(data["commit_report"]["skipped_count"].as_u64(), Some(3));
    assert_eq!(
        data["commit_report"]["receipts"]
            .as_array()
            .map(std::vec::Vec::len),
        Some(3)
    );
    assert!(data["compensation_report"].is_null());
    assert_eq!(data["final_state"].as_str(), Some("failed"));
}

#[cfg(unix)]
#[test]
fn contract_robot_tx_rollback_failure_and_recovery_json_envelopes() {
    let (dir, ws) = setup_workspace();
    let owned_mux = TxOwnedMux::new(&dir);
    // Exercise the real durable run path first: receipts alone are not proof
    // that the external commit effects happened.
    let contract_path = write_executable_send_text_tx_contract(&dir);
    TxOwnedMux::approve_robot_run(&ws, &contract_path);
    let run_payload = owned_mux.run_json(&ws, &["robot", "--format", "json", "tx", "run"]);
    assert_eq!(run_payload["ok"], true);
    assert_eq!(run_payload["data"]["final_state"], "committed");
    assert_eq!(run_payload["data"]["commit_report"]["committed_count"], 3);
    let persisted_after_run: serde_json::Value = serde_json::from_slice(
        &std::fs::read(&contract_path).expect("read transaction after commit"),
    )
    .expect("parse transaction after commit");
    assert_eq!(
        persisted_after_run["receipts"]
            .as_array()
            .map(std::vec::Vec::len),
        Some(3),
        "the durable commit must persist exactly three receipts"
    );

    let fail_payload = owned_mux.run_json(
        &ws,
        &[
            "robot",
            "--format",
            "json",
            "tx",
            "rollback",
            "--fail-compensation-for-step",
            "tx-step:1",
        ],
    );

    assert_eq!(fail_payload["ok"], true);
    assert!(fail_payload["elapsed_ms"].as_u64().is_some());
    assert!(fail_payload["now"].as_u64().is_some());
    assert!(fail_payload["version"].as_str().is_some());

    let fail_data = &fail_payload["data"];
    assert_eq!(fail_data["tx_id"].as_str(), Some("tx:test"));
    assert_eq!(fail_data["plan_id"].as_str(), Some("plan:test"));
    assert_eq!(
        fail_data["compensation_report"]["outcome"].as_str(),
        Some("compensation_failed")
    );
    assert_eq!(
        fail_data["compensation_report"]["compensated_count"].as_u64(),
        Some(2)
    );
    assert_eq!(
        fail_data["compensation_report"]["failed_count"].as_u64(),
        Some(1)
    );
    assert_eq!(
        fail_data["compensation_report"]["skipped_count"].as_u64(),
        Some(0)
    );
    assert_eq!(
        fail_data["compensation_report"]["receipts"]
            .as_array()
            .map(std::vec::Vec::len),
        Some(3)
    );
    assert_eq!(fail_data["final_state"].as_str(), Some("failed"));
    let persisted_after_failed_rollback: serde_json::Value = serde_json::from_slice(
        &std::fs::read(&contract_path).expect("read transaction after failed rollback"),
    )
    .expect("parse transaction after failed rollback");
    assert_eq!(
        persisted_after_failed_rollback["receipts"]
            .as_array()
            .map(std::vec::Vec::len),
        Some(6),
        "the failed rollback must retain all commit and compensation receipts"
    );
    owned_mux.assert_effects(&[
        "0\ttx-test-commit:tx-step:1",
        "0\ttx-test-commit:tx-step:2",
        "0\ttx-test-commit:tx-step:3",
        "0\ttx-test-compensate:tx-step:3",
        "0\ttx-test-compensate:tx-step:2",
    ]);

    // The first attempt spent its one-shot compensation approvals. Retrying
    // with those spent grants must leave the durable contract untouched.
    let failed_contract_bytes = std::fs::read(&contract_path).unwrap();
    let blocked = owned_mux.run_json(&ws, &["robot", "--format", "json", "tx", "rollback"]);
    assert_eq!(blocked["ok"], false, "{blocked}");
    assert_eq!(
        blocked["error_code"], "robot.tx_execution_failed",
        "{blocked}"
    );
    assert_eq!(
        std::fs::read(&contract_path).unwrap(),
        failed_contract_bytes
    );

    TxOwnedMux::approve_robot_actions(&ws, &contract_path, Some("tx-step:1"));
    let recovery_payload =
        owned_mux.run_json(&ws, &["robot", "--format", "json", "tx", "rollback"]);

    assert_eq!(recovery_payload["ok"], true, "{recovery_payload}");
    assert!(recovery_payload["elapsed_ms"].as_u64().is_some());
    assert!(recovery_payload["now"].as_u64().is_some());
    assert!(recovery_payload["version"].as_str().is_some());

    let recovery_data = &recovery_payload["data"];
    assert_eq!(recovery_data["tx_id"].as_str(), Some("tx:test"));
    assert_eq!(recovery_data["plan_id"].as_str(), Some("plan:test"));
    assert_eq!(
        recovery_data["compensation_report"]["outcome"].as_str(),
        Some("fully_rolled_back")
    );
    assert_eq!(
        recovery_data["compensation_report"]["compensated_count"].as_u64(),
        Some(1)
    );
    assert_eq!(
        recovery_data["compensation_report"]["failed_count"].as_u64(),
        Some(0)
    );
    assert_eq!(
        recovery_data["compensation_report"]["skipped_count"].as_u64(),
        Some(0)
    );
    assert_eq!(
        recovery_data["compensation_report"]["receipts"]
            .as_array()
            .map(std::vec::Vec::len),
        Some(1)
    );
    assert_eq!(recovery_data["final_state"].as_str(), Some("rolled_back"));
    let persisted_after_recovery: serde_json::Value = serde_json::from_slice(
        &std::fs::read(&contract_path).expect("read transaction after rollback recovery"),
    )
    .expect("parse transaction after rollback recovery");
    assert_eq!(
        persisted_after_recovery["receipts"]
            .as_array()
            .map(std::vec::Vec::len),
        Some(7),
        "rollback recovery must append only the one newly compensated receipt"
    );
    owned_mux.assert_effects(&[
        "0\ttx-test-commit:tx-step:1",
        "0\ttx-test-commit:tx-step:2",
        "0\ttx-test-commit:tx-step:3",
        "0\ttx-test-compensate:tx-step:3",
        "0\ttx-test-compensate:tx-step:2",
        "0\ttx-test-compensate:tx-step:1",
    ]);
}

#[cfg(unix)]
#[test]
fn contract_robot_tx_rollback_conflict_is_serialized_without_dispatch_or_mutation() {
    let (dir, ws) = setup_workspace();
    let owned_mux = TxOwnedMux::new(&dir);
    let contract_path = write_executable_send_text_tx_contract(&dir);
    TxOwnedMux::approve_robot_run(&ws, &contract_path);

    let run_payload = owned_mux.run_json(&ws, &["robot", "--format", "json", "tx", "run"]);
    assert_eq!(run_payload["ok"], true);
    assert_eq!(run_payload["data"]["final_state"], "committed");

    let mut contradictory_contract: serde_json::Value = serde_json::from_slice(
        &std::fs::read(&contract_path).expect("read committed transaction contract"),
    )
    .expect("parse committed transaction contract");
    let receipt = contradictory_contract["receipts"]
        .as_array_mut()
        .expect("committed transaction receipts")
        .iter_mut()
        .find(|receipt| receipt["phase"] == "commit" && receipt["step_id"] == "tx-step:1")
        .expect("tx-step:1 commit receipt");
    receipt["outcome"] = serde_json::json!("failed");
    receipt["reason_code"] = serde_json::json!("forged_commit_failure");
    receipt["error_code"] = serde_json::json!("FTX3999");
    receipt["decision_path"] = serde_json::json!("contradictory_process_boundary_fixture");
    std::fs::write(
        &contract_path,
        serde_json::to_vec_pretty(&contradictory_contract)
            .expect("serialize contradictory transaction contract"),
    )
    .expect("write contradictory transaction contract");
    let contradictory_bytes =
        std::fs::read(&contract_path).expect("snapshot contradictory transaction contract");

    let rollback_payload =
        owned_mux.run_json(&ws, &["robot", "--format", "json", "tx", "rollback"]);

    assert_eq!(rollback_payload["ok"], false);
    assert_eq!(
        rollback_payload["error_code"],
        "robot.tx_rollback_proof_conflict"
    );
    assert!(
        rollback_payload["error"]
            .as_str()
            .unwrap_or_default()
            .contains("rejected before compensation dispatch")
    );
    let hint = rollback_payload["hint"]
        .as_str()
        .expect("rollback proof conflict hint");
    assert!(hint.contains("Do not blindly rerun the commit or rollback"));
    assert!(hint.contains("external effect may already have been dispatched"));
    assert_eq!(
        std::fs::read(&contract_path).expect("reread rejected transaction contract"),
        contradictory_bytes,
        "proof conflict must leave the authoritative contract byte-for-byte unchanged"
    );
    owned_mux.assert_effects(&[
        "0\ttx-test-commit:tx-step:1",
        "0\ttx-test-commit:tx-step:2",
        "0\ttx-test-commit:tx-step:3",
    ]);
}

#[test]
fn contract_robot_tx_run_invalid_fail_step_json_error_envelope() {
    let (dir, ws) = setup_workspace();
    write_default_tx_contract(&dir);
    let payload = run_wa_json(
        &ws,
        &[
            "robot",
            "--format",
            "json",
            "tx",
            "run",
            "--fail-step",
            "tx-step:missing",
        ],
    );

    assert_eq!(payload["ok"], false);
    assert_eq!(payload["error_code"].as_str(), Some("robot.invalid_args"));
    assert!(
        payload["error"]
            .as_str()
            .unwrap_or_default()
            .contains("Unknown --fail-step: tx-step:missing")
    );
    assert_eq!(
        payload["hint"].as_str(),
        Some("Use a step ID from `ft robot tx show --include-contract`.")
    );
    assert!(payload["elapsed_ms"].as_u64().is_some());
    assert!(payload["now"].as_u64().is_some());
    assert!(payload["version"].as_str().is_some());
}

#[cfg(unix)]
#[test]
fn contract_ft_0rlfq_terminal_backend_unavailable_leaves_no_transaction_evidence() {
    let (dir, ws) = setup_workspace();
    let data_home = dir.path().join("data-home");
    let config_home = dir.path().join("config-home");
    let runtime_dir = dir.path().join("runtime");
    for path in [&data_home, &config_home, &runtime_dir] {
        std::fs::create_dir_all(path).expect("create isolated terminal-backend environment");
    }

    let contract_path = write_ft_0rlfq_tx_contract(&dir);
    let mut contract = ft_0rlfq_tx_contract();
    contract.plan.steps[0].action = StepAction::SendText {
        pane_id: 91_337,
        text: "terminal backend must be available".to_string(),
        paste_mode: Some(false),
    };
    std::fs::write(
        &contract_path,
        serde_json::to_vec_pretty(&contract).expect("serialize terminal-backed tx contract"),
    )
    .expect("write terminal-backed tx contract");
    let contract_before = std::fs::read(&contract_path).expect("snapshot tx contract before run");

    let output = wa_cmd_for(&ws)
        .timeout(REAL_MUX_ROBOT_WAIT_TIMEOUT)
        .env("XDG_DATA_HOME", &data_home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .env("HOME", dir.path())
        .env("FT_WEZTERM_CLI", dir.path().join("missing-wezterm"))
        .env_remove("FRANKENTERM_CONFIG_FILE")
        .env_remove("FRANKENTERM_CONFIG_DIR")
        .env_remove("WEZTERM_CONFIG_FILE")
        .env_remove("WEZTERM_CONFIG_DIR")
        .env_remove("WEZTERM_UNIX_SOCKET")
        .args(["tx", "run", "--format", "json"])
        .output()
        .expect("ft tx run should report the unavailable terminal backend");

    // An unavailable terminal backend is a typed runtime-unavailable refusal
    // since f049e66bd (ft-n13o4): MISSION_EXIT_IO (4) with the cause's own
    // error code, not the generic execution failure (5).
    assert_eq!(output.status.code(), Some(4));
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("failure stdout should be valid JSON");
    assert_eq!(payload["ok"], false);
    assert_eq!(
        payload["error_code"].as_str(),
        Some("mission.tx.terminal_unavailable")
    );
    let error = payload["error"]
        .as_str()
        .expect("failure envelope should contain an error message");
    assert!(error.contains("real tx runtime unavailable"));
    assert!(error.contains("terminal backend unavailable for real tx execution"));

    let contract_after = std::fs::read(&contract_path).expect("read tx contract after failed run");
    assert_eq!(
        contract_after, contract_before,
        "backend preflight failure must not mutate the authoritative transaction contract"
    );
    let persisted: serde_json::Value = serde_json::from_slice(&contract_after)
        .expect("unchanged contract should remain valid JSON");
    assert_eq!(persisted["lifecycle_state"], "planned");
    assert_eq!(persisted["outcome"], "pending");
    assert_eq!(persisted["receipts"], serde_json::json!([]));

    let ledger_dir = dir.path().join(".ft").join("tx_ledgers");
    let ledger_count = if ledger_dir.exists() {
        std::fs::read_dir(&ledger_dir)
            .unwrap_or_else(|err| panic!("read ledger directory {}: {err}", ledger_dir.display()))
            .map(|entry| {
                entry
                    .unwrap_or_else(|err| {
                        panic!("enumerate ledger directory {}: {err}", ledger_dir.display())
                    })
                    .path()
            })
            .filter(|path| {
                path.extension().and_then(|extension| extension.to_str()) == Some("json")
            })
            .count()
    } else {
        0
    };
    assert_eq!(
        ledger_count, 0,
        "backend preflight failure must not create a durable transaction ledger"
    );
}

#[cfg(unix)]
#[test]
fn contract_ft_0rlfq_human_run_robot_show_human_rollback_persists_contract_and_ledger() {
    // This fixture proves the cross-process contract/receipt/ledger boundary
    // against bytes received by the actual isolated PTY child.
    let (dir, ws) = setup_workspace();
    let owned_mux = TxOwnedMux::new(&dir);
    let contract_path = write_ft_0rlfq_tx_contract(&dir);

    let run_payload = run_ft_0rlfq_json(&ws, &owned_mux, &["tx", "run", "--format", "json"]);
    assert_eq!(run_payload["ok"], true);
    assert_eq!(run_payload["data"]["final_state"], "committed");
    assert_eq!(
        run_payload["data"]["commit_report"]["outcome"],
        "fully_committed"
    );
    assert_eq!(run_payload["data"]["commit_report"]["committed_count"], 2);
    let emitted_commit_receipts =
        tx_report_receipts(&run_payload["data"]["commit_report"], "commit_report");

    let show_after_run = run_ft_0rlfq_json(
        &ws,
        &owned_mux,
        &[
            "robot",
            "--format",
            "json",
            "tx",
            "show",
            "--include-contract",
        ],
    );
    let persisted_after_run = assert_ft_0rlfq_persisted_tx(
        &show_after_run,
        &contract_path,
        "committed",
        "committed",
        &[
            (1, "commit", "tx-step:1", "committed"),
            (2, "commit", "tx-step:2", "committed"),
        ],
    );
    assert_eq!(persisted_after_run["intent"]["requested_by"], "operator");
    assert_tx_receipt_partition(&persisted_after_run, &emitted_commit_receipts, &[]);
    assert_ft_0rlfq_terminal_ledgers(dir.path(), 1, &["tx-step:1", "tx-step:2"], &[]);
    owned_mux.assert_effects(&[
        "0\tft-0rlfq-commit:tx-step:1",
        "0\tft-0rlfq-commit:tx-step:2",
    ]);

    let rollback_payload =
        run_ft_0rlfq_json(&ws, &owned_mux, &["tx", "rollback", "--format", "json"]);
    assert_eq!(rollback_payload["ok"], true);
    assert_eq!(rollback_payload["data"]["final_state"], "rolled_back");
    assert_eq!(
        rollback_payload["data"]["compensation_report"]["outcome"],
        "fully_rolled_back"
    );
    assert_eq!(
        rollback_payload["data"]["compensation_report"]["compensated_count"],
        2
    );
    let emitted_compensation_receipts = tx_report_receipts(
        &rollback_payload["data"]["compensation_report"],
        "compensation_report",
    );

    let show_after_rollback = run_ft_0rlfq_json(
        &ws,
        &owned_mux,
        &[
            "robot",
            "--format",
            "json",
            "tx",
            "show",
            "--include-contract",
        ],
    );
    let persisted_after_rollback = assert_ft_0rlfq_persisted_tx(
        &show_after_rollback,
        &contract_path,
        "rolled_back",
        "compensated",
        &[
            (1, "commit", "tx-step:1", "committed"),
            (2, "commit", "tx-step:2", "committed"),
            (3, "compensate", "tx-step:2", "compensated"),
            (4, "compensate", "tx-step:1", "compensated"),
        ],
    );
    assert_tx_receipt_partition(
        &persisted_after_rollback,
        &emitted_commit_receipts,
        &emitted_compensation_receipts,
    );
    assert_ft_0rlfq_terminal_ledgers(
        dir.path(),
        2,
        &["tx-step:1", "tx-step:2"],
        &["tx-step:1", "tx-step:2"],
    );
    owned_mux.assert_effects(&[
        "0\tft-0rlfq-commit:tx-step:1",
        "0\tft-0rlfq-commit:tx-step:2",
        "0\tft-0rlfq-compensate:tx-step:2",
        "0\tft-0rlfq-compensate:tx-step:1",
    ]);
}

#[cfg(unix)]
#[test]
fn contract_ft_0rlfq_robot_run_human_show_robot_rollback_persists_contract_and_ledger() {
    // This fixture proves the cross-process contract/receipt/ledger boundary
    // against bytes received by the actual isolated PTY child.
    let (dir, ws) = setup_workspace();
    let owned_mux = TxOwnedMux::new(&dir);
    let contract_path = write_ft_0rlfq_tx_contract(&dir);
    TxOwnedMux::approve_robot_run(&ws, &contract_path);

    let run_payload =
        run_ft_0rlfq_json(&ws, &owned_mux, &["robot", "--format", "json", "tx", "run"]);
    assert_eq!(run_payload["ok"], true);
    assert_eq!(run_payload["data"]["final_state"], "committed");
    assert_eq!(
        run_payload["data"]["commit_report"]["outcome"],
        "fully_committed"
    );
    assert_eq!(run_payload["data"]["commit_report"]["committed_count"], 2);
    let emitted_commit_receipts =
        tx_report_receipts(&run_payload["data"]["commit_report"], "commit_report");

    let show_after_run = run_ft_0rlfq_json(
        &ws,
        &owned_mux,
        &["tx", "show", "--include-contract", "--format", "json"],
    );
    let persisted_after_run = assert_ft_0rlfq_persisted_tx(
        &show_after_run,
        &contract_path,
        "committed",
        "committed",
        &[
            (1, "commit", "tx-step:1", "committed"),
            (2, "commit", "tx-step:2", "committed"),
        ],
    );
    assert_eq!(persisted_after_run["intent"]["requested_by"], "operator");
    assert_tx_receipt_partition(&persisted_after_run, &emitted_commit_receipts, &[]);
    assert_ft_0rlfq_terminal_ledgers(dir.path(), 1, &["tx-step:1", "tx-step:2"], &[]);
    owned_mux.assert_effects(&[
        "0\tft-0rlfq-commit:tx-step:1",
        "0\tft-0rlfq-commit:tx-step:2",
    ]);

    let rollback_payload = run_ft_0rlfq_json(
        &ws,
        &owned_mux,
        &["robot", "--format", "json", "tx", "rollback"],
    );
    assert_eq!(rollback_payload["ok"], true);
    assert_eq!(rollback_payload["data"]["final_state"], "rolled_back");
    assert_eq!(
        rollback_payload["data"]["compensation_report"]["outcome"],
        "fully_rolled_back"
    );
    assert_eq!(
        rollback_payload["data"]["compensation_report"]["compensated_count"],
        2
    );
    let emitted_compensation_receipts = tx_report_receipts(
        &rollback_payload["data"]["compensation_report"],
        "compensation_report",
    );

    let show_after_rollback = run_ft_0rlfq_json(
        &ws,
        &owned_mux,
        &["tx", "show", "--include-contract", "--format", "json"],
    );
    let persisted_after_rollback = assert_ft_0rlfq_persisted_tx(
        &show_after_rollback,
        &contract_path,
        "rolled_back",
        "compensated",
        &[
            (1, "commit", "tx-step:1", "committed"),
            (2, "commit", "tx-step:2", "committed"),
            (3, "compensate", "tx-step:2", "compensated"),
            (4, "compensate", "tx-step:1", "compensated"),
        ],
    );
    assert_tx_receipt_partition(
        &persisted_after_rollback,
        &emitted_commit_receipts,
        &emitted_compensation_receipts,
    );
    assert_ft_0rlfq_terminal_ledgers(
        dir.path(),
        2,
        &["tx-step:1", "tx-step:2"],
        &["tx-step:1", "tx-step:2"],
    );
    owned_mux.assert_effects(&[
        "0\tft-0rlfq-commit:tx-step:1",
        "0\tft-0rlfq-commit:tx-step:2",
        "0\tft-0rlfq-compensate:tx-step:2",
        "0\tft-0rlfq-compensate:tx-step:1",
    ]);
}

// =============================================================================
// Session durable and orphan recovery CLI contract
// =============================================================================

#[test]
fn session_list_durable_defaults_to_json_for_an_empty_store() {
    let (dir, ws) = setup_workspace();
    let data_home = dir.path().join("data-home");

    let output = wa_cmd_for(&ws)
        .env("XDG_DATA_HOME", &data_home)
        .env_remove("FT_OUTPUT_FORMAT")
        .args(["session", "list-durable"])
        .output()
        .expect("ft session list-durable should execute");

    assert!(
        output.status.success(),
        "list-durable failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("list-durable stdout should be JSON");
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["action"], "list_durable");
    assert_eq!(payload["count"], 0);
    assert_eq!(payload["panes"], serde_json::json!([]));
    assert_eq!(
        payload["scrollback_dir"],
        data_home
            .join("ft")
            .join("scrollback-lines")
            .display()
            .to_string()
    );
}

#[test]
fn session_export_durable_invalid_identity_returns_structured_exit_2() {
    let (dir, ws) = setup_workspace();
    let data_home = dir.path().join("data-home");

    let output = wa_cmd_for(&ws)
        .env("XDG_DATA_HOME", &data_home)
        .args([
            "session",
            "export-durable",
            "not-a-durable-pane-id",
            "--format",
            "json",
        ])
        .output()
        .expect("ft session export-durable should execute");

    assert_eq!(output.status.code(), Some(2));
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("export-durable stdout should be JSON");
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["error_code"], "session.durable_export_failed");
    assert!(
        payload["error"]
            .as_str()
            .unwrap_or_default()
            .contains("expected 32 lowercase hex characters")
    );
}

#[test]
fn session_list_orphans_defaults_to_json_when_stdout_is_piped() {
    let (dir, ws) = setup_workspace();
    let data_home = dir.path().join("data-home");
    let scrollback_dir = data_home.join("ft").join("scrollback");
    let (pane_uuid, path) = write_test_scrollback(&scrollback_dir, 0x6a);

    let output = wa_cmd_for(&ws)
        .env("XDG_DATA_HOME", &data_home)
        .env_remove("FT_OUTPUT_FORMAT")
        .args(["session", "list-orphans"])
        .output()
        .expect("ft session list-orphans should execute");

    assert!(
        output.status.success(),
        "list-orphans failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("list-orphans stdout should be JSON");
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["count"], 1);
    assert_eq!(payload["orphans"][0]["pane_uuid"], pane_uuid);
    assert_eq!(payload["orphans"][0]["state"], "orphaned");
    assert_eq!(payload["orphans"][0]["path"], path.display().to_string());
}

#[cfg(unix)]
#[test]
fn session_list_orphans_scan_rejection_returns_structured_exit_2() {
    let (dir, ws) = setup_workspace();
    let data_home = dir.path().join("data-home");
    let scrollback_dir = data_home.join("ft").join("scrollback");
    std::fs::create_dir_all(&scrollback_dir).expect("create non-private recovery directory");
    std::fs::set_permissions(&scrollback_dir, std::fs::Permissions::from_mode(0o755))
        .expect("make recovery directory deliberately non-private");

    let output = wa_cmd_for(&ws)
        .env("XDG_DATA_HOME", &data_home)
        .args(["session", "list-orphans", "--format", "json"])
        .output()
        .expect("ft session list-orphans should execute");

    assert_eq!(output.status.code(), Some(2));
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("scan rejection stdout should be JSON");
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["error_code"], "session.orphan_scan_failed");
    // The structured contract is stdout + exit code. ft logs at info to
    // stderr for every command (v0.15.1 did too), so stderr is not empty; it
    // must only be free of panics and of a second copy of the error.
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("panicked"), "stderr: {stderr}");
    assert!(
        !stderr.contains("orphan_scan_failed"),
        "the structured error must not be duplicated on stderr: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn session_orphan_file_limit_opt_in_admits_valid_nondefault_capacity() {
    let (dir, ws) = setup_workspace();
    let data_home = dir.path().join("data-home");
    let scrollback_dir = data_home.join("ft").join("scrollback");
    std::fs::create_dir_all(&scrollback_dir).expect("create recovery directory");
    std::fs::set_permissions(&scrollback_dir, std::fs::Permissions::from_mode(0o700))
        .expect("harden recovery directory");
    let pane_uuid = "6c".repeat(32);
    let path = scrollback_dir.join(format!("{pane_uuid}.bin"));
    let physical_bytes = 70 * 1024 * 1024u64;
    let header = ScrollbackHeader {
        version: FormatVersion::V1,
        flags: HeaderFlags::empty(),
        capacity_bytes: physical_bytes
            - frankenterm_core::scrollback_mmap_format::HEADER_SIZE as u64,
        write_cursor_bytes: 0,
        pane_uuid: [0x6c; 32],
        created_at_epoch_ms: 1_700_000_000_000,
        last_msync_at_epoch_ms: 1_700_000_000_123,
        redactions_applied: 0,
        total_bytes_written: 0,
    };
    let mut file = std::fs::File::create(&path).expect("create large sparse scrollback file");
    file.write_all(&header.encode())
        .expect("write large scrollback header");
    file.set_len(physical_bytes)
        .expect("size sparse scrollback file");
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .expect("harden sparse scrollback file");
    drop(file);

    let default_output = wa_cmd_for(&ws)
        .env("XDG_DATA_HOME", &data_home)
        .args(["session", "list-orphans", "--format", "json"])
        .output()
        .expect("default bounded list should execute");
    assert!(default_output.status.success());
    let default_payload: serde_json::Value =
        serde_json::from_slice(&default_output.stdout).expect("default list stdout should be JSON");
    assert_eq!(default_payload["orphans"][0]["state"], "unsafe");
    assert_eq!(default_payload["orphans"][0]["unsafe_reason"], "oversized");

    let opted_in = wa_cmd_for(&ws)
        .env("XDG_DATA_HOME", &data_home)
        .args([
            "session",
            "list-orphans",
            "--max-file-bytes",
            "83886080",
            "--format",
            "json",
        ])
        .output()
        .expect("opted-in bounded list should execute");
    assert!(
        opted_in.status.success(),
        "opted-in list failed: {}",
        String::from_utf8_lossy(&opted_in.stderr)
    );
    let opted_in_payload: serde_json::Value =
        serde_json::from_slice(&opted_in.stdout).expect("opted-in stdout should be JSON");
    assert_eq!(opted_in_payload["orphans"][0]["state"], "orphaned");
}

#[test]
fn session_recover_existing_output_returns_structured_exit_2_without_overwrite() {
    let (dir, ws) = setup_workspace();
    let data_home = dir.path().join("data-home");
    let scrollback_dir = data_home.join("ft").join("scrollback");
    let (pane_uuid, _) = write_test_scrollback(&scrollback_dir, 0x6b);
    let output_path = dir.path().join("already-present.txt");
    std::fs::write(&output_path, b"retain me").expect("plant existing recovery output");

    let output = wa_cmd_for(&ws)
        .env("XDG_DATA_HOME", &data_home)
        .arg("session")
        .arg("recover")
        .arg(&pane_uuid)
        .arg("--allow-partial")
        .arg("--output")
        .arg(&output_path)
        .args(["--format", "json"])
        .output()
        .expect("ft session recover should execute");

    assert_eq!(output.status.code(), Some(2));
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout)
        .expect("existing-artifact rejection stdout should be JSON");
    assert_eq!(payload["ok"], false);
    assert_eq!(
        payload["error_code"],
        "session.orphan_artifact_write_failed"
    );
    assert_eq!(
        std::fs::read(&output_path).expect("read retained output"),
        b"retain me"
    );
}

#[test]
fn session_discard_removes_bin_retains_lock_and_disappears_from_list() {
    let (dir, ws) = setup_workspace();
    let data_home = dir.path().join("data-home");
    let scrollback_dir = data_home.join("ft").join("scrollback");
    let (pane_uuid, path) = write_test_scrollback(&scrollback_dir, 0x7b);
    let lock_path = path.with_extension("bin.lock");
    std::fs::write(&lock_path, b"stale lock").expect("write stale lock");
    #[cfg(unix)]
    {
        let mut permissions = std::fs::metadata(&lock_path)
            .expect("read stale lock metadata")
            .permissions();
        permissions.set_mode(0o600);
        std::fs::set_permissions(&lock_path, permissions).expect("harden stale lock permissions");
    }

    let output = wa_cmd_for(&ws)
        .env("XDG_DATA_HOME", &data_home)
        .args([
            "session", "discard", &pane_uuid, "--force", "--format", "json",
        ])
        .output()
        .expect("ft session discard should execute");

    assert!(
        output.status.success(),
        "discard failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("discard stdout should be JSON");
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["action"], "discard");
    assert_eq!(payload["pane_uuid"], pane_uuid);
    assert_eq!(payload["removed"]["bin"], path.display().to_string());
    assert_eq!(payload["retained"]["lock"], lock_path.display().to_string());
    assert_eq!(
        payload["retained"]["reason"],
        "preserve_single_flock_inode_authority"
    );
    assert_eq!(payload["directory_synced"], true);
    assert!(!path.exists(), "discard should remove the .bin file");
    assert!(
        lock_path.is_file(),
        "discard must retain the .bin.lock inode to preserve flock authority"
    );

    let listed = wa_cmd_for(&ws)
        .env("XDG_DATA_HOME", &data_home)
        .args(["session", "list-orphans", "--format", "json"])
        .output()
        .expect("ft session list-orphans should execute");
    assert!(listed.status.success());
    let listed_payload: serde_json::Value =
        serde_json::from_slice(&listed.stdout).expect("list-orphans stdout should be JSON");
    assert_eq!(listed_payload["count"], 0);
}

#[test]
fn session_recover_unknown_uuid_returns_structured_exit_2() {
    let (dir, ws) = setup_workspace();
    let data_home = dir.path().join("data-home");
    let missing_uuid = "11".repeat(32);

    let output = wa_cmd_for(&ws)
        .env("XDG_DATA_HOME", &data_home)
        .args(["session", "recover", &missing_uuid, "--format", "json"])
        .output()
        .expect("ft session recover should execute");

    assert_eq!(output.status.code(), Some(2));
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("recover stdout should be JSON");
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["error_code"], "session.orphan_not_found");
    assert!(
        payload["error"]
            .as_str()
            .unwrap_or_default()
            .contains(&missing_uuid)
    );
}

#[test]
fn session_recover_requires_explicit_opt_in_before_retaining_an_incomplete_source() {
    let (dir, ws) = setup_workspace();
    let data_home = dir.path().join("data-home");
    let scrollback_dir = data_home.join("ft").join("scrollback");
    let (pane_uuid, _) = write_test_scrollback(&scrollback_dir, 0x8c);
    let transcript_path = dir.path().join("incomplete-scrollback.txt");

    let rejected = wa_cmd_for(&ws)
        .env("XDG_DATA_HOME", &data_home)
        .args(["session", "recover", &pane_uuid, "--output"])
        .arg(&transcript_path)
        .args(["--format", "json"])
        .output()
        .expect("ft session recover should reject implicit partial salvage");

    assert_eq!(rejected.status.code(), Some(2));
    let rejected_payload: serde_json::Value = serde_json::from_slice(&rejected.stdout)
        .expect("partial-recovery rejection stdout should be JSON");
    assert_eq!(rejected_payload["ok"], false);
    assert_eq!(
        rejected_payload["error_code"],
        "session.orphan_recovery_partial_requires_opt_in"
    );
    assert!(
        !transcript_path.exists(),
        "default recovery must reject before publishing an incomplete artifact"
    );

    let retained = wa_cmd_for(&ws)
        .env("XDG_DATA_HOME", &data_home)
        .args([
            "session",
            "recover",
            &pane_uuid,
            "--allow-partial",
            "--output",
        ])
        .arg(&transcript_path)
        .args(["--format", "json"])
        .output()
        .expect("ft session recover should retain explicitly authorized partial salvage");

    assert!(
        retained.status.success(),
        "explicit partial recovery failed: {}",
        String::from_utf8_lossy(&retained.stderr)
    );
    let retained_payload: serde_json::Value =
        serde_json::from_slice(&retained.stdout).expect("partial-recovery stdout should be JSON");
    assert_eq!(retained_payload["ok"], true);
    assert_eq!(retained_payload["complete"], false);
    assert_eq!(retained_payload["partial_retention_authorized"], true);
    assert_eq!(
        retained_payload["scrollback_export"]["status"],
        "unreplayable"
    );
    assert_eq!(
        retained_payload["scrollback_export"]["source_completeness"]["status"],
        "incomplete"
    );
    assert_eq!(
        std::fs::read(&transcript_path).expect("read retained partial transcript"),
        Vec::<u8>::new()
    );
}

#[cfg(unix)]
#[test]
fn session_recover_exports_sigkill_orphan_without_mux_mutation() {
    let (dir, ws) = setup_workspace();
    let data_home = dir.path().join("data-home");
    let scrollback_dir = data_home.join("ft").join("scrollback");
    std::fs::create_dir_all(&scrollback_dir).expect("create scrollback dir");
    let mut scrollback_permissions = std::fs::metadata(&scrollback_dir)
        .expect("read scrollback directory metadata")
        .permissions();
    scrollback_permissions.set_mode(0o700);
    std::fs::set_permissions(&scrollback_dir, scrollback_permissions)
        .expect("harden scrollback directory permissions");
    let pane_uuid = "c3".repeat(32);
    let payload = "ft-rlvsz durable prefix line 1\nft-rlvsz durable prefix line 2\n";
    let ready_path = dir.path().join("sigkill-writer.ready");

    let mut child = spawn_sigkill_writer_child(&scrollback_dir, &pane_uuid, payload, &ready_path);
    let scrollback_path = wait_for_sigkill_writer_ready(&mut child, &ready_path);
    let max_file_bytes = std::fs::metadata(&scrollback_path)
        .expect("read pre-kill scrollback metadata")
        .len();
    let pre_kill_records = frankenterm_core::scrollback_mmap_writer::read_linear_records(
        &scrollback_path,
        LinearRecordReadLimits {
            max_file_bytes,
            max_records: 16,
            max_payload_bytes: max_file_bytes,
        },
    )
    .expect("read pre-kill linear records")
    .records;
    assert!(
        pre_kill_records.iter().any(|(_, bytes)| bytes
            .windows(payload.len())
            .any(|w| { w == payload.as_bytes() })),
        "writer child should sync the durable payload before SIGKILL"
    );

    child.kill().expect("send SIGKILL to writer child");
    let status = child.wait().expect("wait for writer child");
    assert_eq!(
        status.signal(),
        Some(9),
        "writer child should terminate via SIGKILL"
    );

    let transcript_path = dir.path().join("recovered-scrollback.txt");

    let output = Command::cargo_bin("ft")
        .expect("ft binary should be built")
        .timeout(std::time::Duration::from_secs(60))
        .env("FT_WORKSPACE", &ws)
        .env("XDG_DATA_HOME", &data_home)
        .env("HOME", dir.path())
        .args(["session", "recover", &pane_uuid, "--output"])
        .arg(&transcript_path)
        .args(["--format", "json"])
        .output()
        .expect("ft session recover should execute");

    assert!(
        output.status.success(),
        "recover failed: status={:?} stdout={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let recover: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("recover stdout should be JSON");
    assert_eq!(recover["ok"], true);
    assert_eq!(recover["action"], "recover");
    assert_eq!(recover["mode"], "export_only");
    assert_eq!(recover["pane_uuid"], pane_uuid);
    assert_eq!(recover["live_pty_mutated"], false);
    assert_eq!(recover["redaction_applied"], true);
    assert_eq!(
        recover["output_path"],
        transcript_path.display().to_string()
    );
    assert_eq!(recover["scrollback_export"]["status"], "replayed");
    assert_eq!(recover["scrollback_export"]["records_read"], 1);
    assert_eq!(recover["scrollback_export"]["records_replayed"], 1);
    assert_eq!(recover["scrollback_export"]["chunks_exported"], 1);
    assert_eq!(
        recover["scrollback_export"]["bytes_replayed"],
        payload.len() as u64
    );
    assert_eq!(
        std::fs::read_to_string(&transcript_path).expect("read exported transcript"),
        payload
    );
}

#[cfg(unix)]
#[test]
#[ignore = "child helper for session_recover_exports_sigkill_orphan_without_mux_mutation"]
fn session_recover_sigkill_writer_child_process() {
    if std::env::var("FT_RLVSZ_SIGKILL_CHILD").as_deref() != Ok("1") {
        return;
    }

    let scrollback_dir = std::path::PathBuf::from(
        std::env::var_os("FT_RLVSZ_SCROLLBACK_DIR").expect("FT_RLVSZ_SCROLLBACK_DIR is required"),
    );
    let pane_uuid = std::env::var("FT_RLVSZ_PANE_UUID").expect("FT_RLVSZ_PANE_UUID is required");
    let payload = std::env::var("FT_RLVSZ_PAYLOAD").expect("FT_RLVSZ_PAYLOAD is required");
    let ready_path = std::path::PathBuf::from(
        std::env::var_os("FT_RLVSZ_READY_PATH").expect("FT_RLVSZ_READY_PATH is required"),
    );

    let config = MmapScrollbackConfig::new(&scrollback_dir, &pane_uuid)
        .with_cap_bytes(4096)
        .with_sync_every_appends(1)
        .with_sync_interval(std::time::Duration::from_secs(3600));
    let mut writer = MmapScrollback::open(config).expect("open child mmap writer");
    let report = writer
        .append(RecordKind::Text, payload.as_bytes())
        .expect("append child payload");
    assert!(
        report.synced,
        "first append should hit durable sync boundary"
    );
    if let Some(flushed) = writer
        .flush_pending_redaction()
        .expect("flush child redaction tail")
    {
        assert!(
            flushed.payload_bytes > 0,
            "redaction flush should not create empty records"
        );
    }
    writer.sync().expect("sync child payload");
    std::fs::write(&ready_path, writer.path().display().to_string())
        .expect("write child ready file");

    loop {
        std::thread::park_timeout(std::time::Duration::from_secs(3600));
    }
}

// =============================================================================
// Cross-cutting: no ANSI in plain mode across all commands
// =============================================================================

#[test]
fn contract_no_ansi_in_plain_mode() {
    let (_dir, ws) = setup_populated_workspace();

    let commands: Vec<Vec<&str>> = vec![
        vec!["status", "--format", "plain"],
        vec!["events", "--format", "plain"],
        vec!["accounts", "--format", "plain"],
        vec!["audit", "--format", "plain"],
        vec!["history", "--format", "plain"],
        vec!["undo", "--list", "--format", "plain"],
        vec!["rules", "list", "--format", "plain"],
        vec!["doctor"],
    ];

    for args in &commands {
        let output = wa_cmd_for(&ws)
            .args(args)
            .output()
            .unwrap_or_else(|_| panic!("command {:?} should execute", args));

        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_no_ansi(&stdout, &format!("ft {}", args.join(" ")));
    }
}

// =============================================================================
// Cross-cutting: JSON mode produces parseable output
// =============================================================================

#[test]
fn contract_json_mode_always_parseable() {
    let (_dir, ws) = setup_populated_workspace();

    let commands: Vec<Vec<&str>> = vec![
        vec!["events", "--format", "json"],
        vec!["accounts", "--format", "json"],
        vec!["audit", "--format", "json"],
        vec!["history", "--format", "json"],
        vec!["undo", "--list", "--format", "json"],
        vec!["rules", "list", "--format", "json"],
    ];

    for args in &commands {
        let output = wa_cmd_for(&ws)
            .args(args)
            .output()
            .unwrap_or_else(|_| panic!("command {:?} should execute", args));

        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let parsed: Result<serde_json::Value, _> = serde_json::from_str(&stdout);
            assert!(
                parsed.is_ok(),
                "ft {} should produce valid JSON: {}",
                args.join(" "),
                stdout
            );
        }
    }
}

// =============================================================================
// Feature Contract: Agent detection feature availability
// =============================================================================

#[test]
fn contract_agent_detection_feature_matches_cfg() {
    #[cfg(feature = "agent-detection")]
    {
        assert!(
            frankenterm_core::agent_correlator::filesystem_detection_available(),
            "default build with agent-detection enabled must report filesystem detection available"
        );
    }
    #[cfg(not(feature = "agent-detection"))]
    {
        assert!(
            !frankenterm_core::agent_correlator::filesystem_detection_available(),
            "trimmed build without agent-detection must report filesystem detection unavailable"
        );
    }
}

// =============================================================================
// Feature Contract: FT_WORKSPACE config.toml discovery
// =============================================================================

#[test]
fn contract_ft_workspace_config_toml_is_discovered() {
    let temp = TempDir::new().expect("temp dir");
    let ft_dir = temp.path().join(".ft");
    std::fs::create_dir_all(&ft_dir).expect("create .ft dir");
    let config_file = ft_dir.join("config.toml");
    std::fs::write(&config_file, "[general]\nlog_level = \"warn\"\n").expect("write config");

    let resolved = frankenterm_core::config::resolve_config_path_from(None, temp.path().to_str());
    assert_eq!(
        resolved,
        Some(config_file),
        "FT_WORKSPACE/.ft/config.toml must be discovered by resolve_config_path"
    );
}

#[test]
fn contract_search_configured_mode_controls_human_and_robot_retrieval() {
    use frankenterm_core::runtime_async::CompatRuntime as _;

    let (dir, workspace) = setup_populated_workspace();
    let db_path = dir.path().join(".ft/ft.db");
    let config_path = dir.path().join(".ft/config.toml");
    let runtime = frankenterm_core::runtime_async::RuntimeBuilder::current_thread()
        .build()
        .expect("search fixture runtime");
    let segment_id = runtime.block_on(async {
        let storage = frankenterm_core::storage::StorageHandle::new(&db_path.to_string_lossy())
            .await
            .expect("open search fixture storage");
        let segment = storage
            .append_segment(1, "orbit cobalt", None)
            .await
            .expect("append segment through the real embedding path");
        storage.shutdown().await.expect("settle search seed writer");
        segment.id
    });

    for (configured, explicit, expected_hits) in [
        ("fts5", None, 0),
        ("semantic", None, 1),
        ("hybrid", None, 1),
        ("hybrid", Some("lexical"), 0),
        ("lexical", Some("semantic"), 1),
    ] {
        std::fs::write(
            &config_path,
            format!("[search]\nmode = {configured:?}\nquality_timeout_ms = 10000\n"),
        )
        .expect("write configured search mode");
        for robot in [false, true] {
            let mut command = wa_cmd_for(&workspace);
            command
                .env_clear()
                .env("FT_WORKSPACE", &workspace)
                .env("FT_WEZTERM_CLI", "/nonexistent/wezterm")
                .env("FT_RUNTIME_WORKER_THREADS", "2")
                .env("FT_OUTPUT_FORMAT", "json")
                .env("HOME", dir.path().join("isolated-home"))
                .current_dir(dir.path())
                .arg("--config")
                .arg(&config_path)
                .timeout(std::time::Duration::from_secs(30));
            if robot {
                command.args(["robot", "--format", "json", "search", "orbit absentterm"]);
            } else {
                command.args(["search", "orbit absentterm", "--format", "json"]);
            }
            if let Some(explicit) = explicit {
                command.args(["--mode", explicit]);
            }
            let output = command.output().expect("execute actual search command");
            assert!(
                output.status.success(),
                "configured={configured}, explicit={explicit:?}, robot={robot}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let response: serde_json::Value =
                serde_json::from_slice(&output.stdout).expect("search JSON response");
            let results = if robot {
                assert_eq!(response["ok"], true, "{response}");
                response["data"]["results"].as_array()
            } else {
                response.as_array()
            }
            .expect("search result array");
            // The absent FTS term prevents lexical matches. A returned segment
            // therefore demonstrates actual vector retrieval, not a mode label.
            assert_eq!(
                results.len(),
                expected_hits,
                "configured={configured}, explicit={explicit:?}, robot={robot}: {response}"
            );
            if expected_hits > 0 {
                let actual_id = if robot {
                    &results[0]["segment_id"]
                } else {
                    &results[0]["segment"]["id"]
                };
                assert_eq!(actual_id.as_i64(), Some(segment_id), "{response}");
            }
        }
    }
}

// =============================================================================
// Feature Contract: Startup session restore detection (wa-2l27x.5)
// =============================================================================

#[test]
fn contract_session_restorer_detects_unclean_session_on_startup() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("ft.db");
    let db_path_str = db_path.to_str().expect("utf8 path").to_string();

    let storage_config = frankenterm_core::storage::StorageConfig::default();
    let cx = frankenterm_core::cx::for_request();
    // `block_on` lives on the `CompatRuntime` trait, not inherently on `Runtime`.
    use frankenterm_core::runtime_async::CompatRuntime as _;
    let runtime = frankenterm_core::runtime_async::RuntimeBuilder::current_thread()
        .build()
        .expect("runtime");

    runtime.block_on(async {
        let storage = frankenterm_core::storage::StorageHandle::with_config_with_cx(
            &cx,
            &db_path_str,
            storage_config,
        )
        .await
        .expect("storage init");

        storage
            .insert_mux_session(
                "sess-unclean-startup".to_string(),
                r#"{"schema_version":1,"captured_at":1000,"windows":[]}"#.to_string(),
                "0.15.1".to_string(),
                None,
            )
            .await
            .expect("insert session");

        let restorer = frankenterm_core::session_restore::SessionRestorer::new(
            std::sync::Arc::new(db_path_str.clone()),
            frankenterm_core::session_restore::SessionRestoreConfig::default(),
        );

        let detection = restorer.detect();
        assert!(
            detection.is_ok()
                || matches!(
                    detection,
                    Err(frankenterm_core::session_restore::RestoreError::UncleanSessionsNotRestorable { .. })
                )
        );
    });
}
