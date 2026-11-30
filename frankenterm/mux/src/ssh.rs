use crate::Mux;
use crate::client::ClientId;
use crate::connui::ConnectionUI;
use crate::domain::{Domain, DomainId, DomainState, WriterWrapper, alloc_domain_id};
use crate::localpane::LocalPane;
use crate::pane::{Pane, PaneId, alloc_pane_id};
use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use config::{Shell, SshBackend, SshDomain, configuration};
use filedescriptor::{AsRawSocketDescriptor, FileDescriptor, POLLIN, poll, pollfd, socketpair};
use frankenterm_ssh::{
    ConfigMap, HostVerificationFailed, Session, SessionEvent, SshChildProcess, SshPty,
    SshPtyCancellation,
    runtime::{
        self as ssh_runtime,
        channel::{Receiver as AsyncReceiver, TryRecvError as AsyncTryRecvError, bounded},
    },
};
use frankenterm_term::TerminalSize;
use portable_pty::cmdbuilder::CommandBuilder;
use portable_pty::{ChildKiller, ExitStatus, MasterPty, PtySize};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::io::{BufWriter, Read, Write};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use termwiz::cell::{AttributeChange, Intensity, unicode_column_width};
use termwiz::input::{InputEvent, InputParser};
use termwiz::lineedit::*;
use termwiz::render::terminfo::TerminfoRenderer;
use termwiz::surface::{Change, LineAttribute};
use termwiz::terminal::{ScreenSize, Terminal, TerminalWaker};

#[derive(Default)]
struct PasswordPromptHost {
    history: BasicHistory,
    echo: bool,
}
impl LineEditorHost for PasswordPromptHost {
    fn history(&mut self) -> &mut dyn History {
        &mut self.history
    }

    fn highlight_line(&self, line: &str, cursor_position: usize) -> (Vec<OutputElement>, usize) {
        if self.echo {
            (vec![OutputElement::Text(line.to_string())], cursor_position)
        } else {
            // Rewrite the input so that we can obscure the password
            // characters when output to the terminal widget
            let placeholder = "🔑";
            let grapheme_count = unicode_column_width(line, None);
            let mut output = vec![];
            for _ in 0..grapheme_count {
                output.push(OutputElement::Text(placeholder.to_string()));
            }
            (
                output,
                unicode_column_width(placeholder, None) * cursor_position,
            )
        }
    }
}

pub fn ssh_connect_with_ui(
    ssh_config: frankenterm_ssh::ConfigMap,
    ui: &mut ConnectionUI,
) -> anyhow::Result<Session> {
    let cloned_ui = ui.clone();
    cloned_ui.run_and_log_error(move || {
        let remote_address = ssh_config
            .get("hostname")
            .ok_or_else(|| anyhow::anyhow!("ssh config missing required 'hostname' field"))?;
        ui.output_str(&format!("Connecting to {} using SSH\n", remote_address));
        let (session, events) = Session::connect(ssh_config.clone())?;

        while let Ok(event) = ssh_runtime::block_on(events.recv()) {
            match event {
                SessionEvent::Banner(banner) => {
                    if let Some(banner) = banner {
                        ui.output_str(&format!("{}\n", banner));
                    }
                }
                SessionEvent::HostVerify(verify) => {
                    ui.output_str(&format!("{}\n", verify.message));
                    let ok = if let Ok(line) = ui.input("Enter [y/n]> ") {
                        match line.as_ref() {
                            "y" | "Y" | "yes" | "YES" => true,
                            "n" | "N" | "no" | "NO" | _ => false,
                        }
                    } else {
                        false
                    };
                    ssh_runtime::block_on(verify.answer(ok)).context("send verify response")?;
                }
                SessionEvent::Authenticate(auth) => {
                    if !auth.username.is_empty() {
                        ui.output_str(&format!("Authentication for {}\n", auth.username));
                    }
                    if !auth.instructions.is_empty() {
                        ui.output_str(&format!("{}\n", auth.instructions));
                    }
                    let mut answers = vec![];
                    for prompt in &auth.prompts {
                        let mut prompt_lines = prompt.prompt.split('\n').collect::<Vec<_>>();
                        let editor_prompt = prompt_lines.pop().unwrap_or_default();
                        for line in &prompt_lines {
                            ui.output_str(&format!("{}\n", line));
                        }
                        let res = if prompt.echo {
                            ui.input(editor_prompt)
                        } else {
                            ui.password(editor_prompt)
                        };
                        if let Ok(line) = res {
                            answers.push(line);
                        } else {
                            anyhow::bail!("Authentication was cancelled");
                        }
                    }
                    ssh_runtime::block_on(auth.answer(answers))?;
                }
                SessionEvent::HostVerificationFailed(failed) => {
                    let message = format_host_verification_for_terminal(failed);
                    ui.output(message);
                    anyhow::bail!("Host key verification failed");
                }
                SessionEvent::Error(err) => {
                    anyhow::bail!("Error: {}", err);
                }
                SessionEvent::Authenticated => return Ok(session),
            }
        }
        bail!("unable to authenticate session");
    })
}

fn format_host_verification_for_terminal(failed: HostVerificationFailed) -> Vec<Change> {
    vec![
        AttributeChange::Intensity(Intensity::Bold).into(),
        LineAttribute::DoubleHeightTopHalfLine.into(),
        Change::Text("REMOTE HOST IDENTIFICATION CHANGED\r\n".to_string()),
        LineAttribute::DoubleHeightBottomHalfLine.into(),
        Change::Text("REMOTE HOST IDENTIFICATION CHANGED\r\n".to_string()),
        Change::Text("SOMEONE MAY BE DOING SOMETHING NASTY!\r\n".to_string()),
        AttributeChange::Intensity(Intensity::Normal).into(),
        Change::Text("\r\nThere are two likely causes for this:\r\n".to_string()),
        Change::Text(
            " 1. Someone is eavesdropping right now (man-in-the-middle attack)\r\n".to_string(),
        ),
        Change::Text(" 2. The host key may have been changed by the administrator\r\n".to_string()),
        Change::Text("\r\n".to_string()),
        AttributeChange::Intensity(Intensity::Bold).into(),
        Change::Text(
            "Please contact your system administrator to discuss how to proceed!\r\n".to_string(),
        ),
        AttributeChange::Intensity(Intensity::Normal).into(),
        Change::Text("\r\n".to_string()),
        match failed.file {
            Some(file) => Change::Text(format!(
                "The host is {}, and its fingerprint is\r\n{}\r\n\
                If the administrator confirms that the key has changed, you can\r\n\
                fix this for yourself by removing the offending entry from\r\n\
                {} and then try connecting again.\r\n",
                failed.remote_address,
                failed.key,
                file.display(),
            )),
            None => Change::Text(format!(
                "The host is {}, and its fingerprint is\r\n{}\r\n",
                failed.remote_address, failed.key
            )),
        },
    ]
}

/// Represents a connection to remote host via ssh.
/// The domain is created with the ssh config prior to making the
/// connection.  The connection is established by the first spawn()
/// call.
/// In order to show the authentication dialog inline in that spawned
/// pane, we play some tricks with wrapped versions of the pty, child
/// and the reader and writer instances so that we can inject the
/// interactive setup.  The bulk of that is driven by `connect_ssh_session`.
pub struct RemoteSshDomain {
    session: Mutex<Option<Session>>,
    dom: SshDomain,
    origin: RemoteSshDomainOrigin,
    id: DomainId,
    name: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RemoteSshDomainOrigin {
    Runtime,
    Configuration,
}

fn lock_or_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn ssh_domain_to_ssh_config(ssh_dom: &SshDomain) -> anyhow::Result<ConfigMap> {
    let mut ssh_config = frankenterm_ssh::Config::new();
    if let Some(config_file) = &ssh_dom.ssh_config_file {
        ssh_config.add_config_file(config_file);
    } else {
        ssh_config.add_default_config_files();
    }

    let (remote_host_name, port) = {
        let parts: Vec<&str> = ssh_dom.remote_address.split(':').collect();

        if parts.len() == 2 {
            (parts[0], Some(parts[1].parse::<u16>()?))
        } else {
            (ssh_dom.remote_address.as_str(), None)
        }
    };

    let mut ssh_config = ssh_config.for_host(&remote_host_name);
    ssh_config.insert(
        "frankenterm_ssh_backend".to_string(),
        match ssh_dom
            .ssh_backend
            .unwrap_or_else(|| config::configuration().ssh_backend)
        {
            SshBackend::Ssh2 => "ssh2",
            SshBackend::LibSsh => "libssh",
        }
        .to_string(),
    );
    for (k, v) in &ssh_dom.ssh_option {
        ssh_config.insert(k.to_string(), v.to_string());
    }
    if let Some(config_file) = &ssh_dom.ssh_config_file {
        ssh_config.insert(
            "frankenterm_ssh_config_file".to_string(),
            config_file.to_string(),
        );
    }

    if let Some(username) = &ssh_dom.username {
        ssh_config.insert("user".to_string(), username.to_string());
    }
    if let Some(port) = port {
        ssh_config.insert("port".to_string(), port.to_string());
    }
    if ssh_dom.no_agent_auth {
        ssh_config.insert("identitiesonly".to_string(), "yes".to_string());
    }
    if let Some("true") = ssh_config
        .get("frankenterm_ssh_verbose")
        .map(|s| s.as_str())
    {
        log::info!("Using ssh config: {ssh_config:#?}");
    }
    Ok(ssh_config)
}

impl RemoteSshDomain {
    pub fn with_ssh_domain(dom: &SshDomain) -> anyhow::Result<Self> {
        Self::with_ssh_domain_origin(dom, RemoteSshDomainOrigin::Runtime)
    }

    pub fn with_configured_ssh_domain(dom: &SshDomain) -> anyhow::Result<Self> {
        Self::with_ssh_domain_origin(dom, RemoteSshDomainOrigin::Configuration)
    }

    fn with_ssh_domain_origin(
        dom: &SshDomain,
        origin: RemoteSshDomainOrigin,
    ) -> anyhow::Result<Self> {
        let id = alloc_domain_id();
        Ok(Self {
            id,
            name: dom.name.clone(),
            session: Mutex::new(None),
            dom: dom.clone(),
            origin,
        })
    }

    /// Whether this exact raw-SSH generation came from reloadable
    /// configuration rather than an ad-hoc runtime command such as
    /// `frankenterm ssh`.
    pub fn is_configuration_owned(&self) -> bool {
        self.origin == RemoteSshDomainOrigin::Configuration
    }

    /// Compare the complete configuration captured by this exact raw-SSH
    /// generation with a desired reload entry.
    ///
    /// Raw SSH retains transport and spawn policy in `dom`; matching only the
    /// public name would silently keep stale addresses, credentials, backend
    /// selection, commands, or timeouts after a configuration reload.
    pub fn matches_configuration(&self, expected: &SshDomain) -> bool {
        self.is_configuration_owned() && &self.dom == expected
    }

    pub fn ssh_config(&self) -> anyhow::Result<ConfigMap> {
        ssh_domain_to_ssh_config(&self.dom)
    }

    fn build_command(
        &self,
        _pane_id: PaneId,
        command: Option<CommandBuilder>,
        command_dir: Option<String>,
    ) -> anyhow::Result<(Option<String>, HashMap<String, String>)> {
        let config = config::configuration();
        let cmd = match command {
            Some(mut cmd) => {
                config.apply_cmd_defaults(&mut cmd, self.dom.default_prog.as_ref(), None);
                cmd
            }
            None => config.build_prog(None, self.dom.default_prog.as_ref(), None)?,
        };
        let env: HashMap<String, String> = cmd
            .iter_extra_env_as_str()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();

        // Do not advertise a pane-targeting env var to the remote side until
        // there is an actual remote mux transport that can consume it. The
        // old WEZTERM_REMOTE_PANE hint was dead code and could produce noisy
        // AcceptEnv warnings on stricter sshd configurations.

        fn build_env_command(
            dir: Option<String>,
            cmd: &CommandBuilder,
            env: &HashMap<String, String>,
        ) -> anyhow::Result<String> {
            // "Soft" chdir: if it doesn't exist then it doesn't matter
            let cd_cmd = if let Some(dir) = dir {
                format!("cd {};", shell_words::quote(&dir))
            } else if let Some(dir) = cmd.get_cwd() {
                let dir = dir.to_str().context("converting cwd to string")?;
                format!("cd {};", shell_words::quote(&dir))
            } else {
                String::new()
            };

            let mut env_cmd = vec!["env".to_string()];

            for (k, v) in env {
                env_cmd.push(format!("{}={}", k, v));
            }

            let cmd = if cmd.is_default_prog() {
                // We'd like to spawn a login shell, but since we are invoking env
                // we end up in a regular shell.
                // This guff tries to find a reasonably portable way to execute
                // the shell as a login shell.
                // Per: <https://unix.stackexchange.com/a/666850/123914>
                // the most portable way is to use perl, but in case perl is not
                // installed, zsh, bash and ksh all support `exec -a`.
                // Other shells may support `exec -a` but there isn't a simple
                // way to test for them, so we assume that if we have one of those
                // three that we can use it, otherwise we fall back to just running
                // the shell directly.
                let login_shell = "command -v perl > /dev/null && \
                  exec perl -e 'use File::Basename; $shell = basename($ENV{SHELL}); exec {$ENV{SHELL}} \"-$shell\"'; \
                  case \"$SHELL\" in */zsh|*/bash|*/ksh ) exec -a \"-$(basename $SHELL)\" $SHELL ;; esac ; \
                  exec $SHELL";

                format!("$SHELL -c {}", shell_words::quote(login_shell))
            } else {
                cmd.as_unix_command_line()?
            };

            Ok(cd_cmd + &shell_words::join(env_cmd) + " " + &cmd)
        }

        let command_line = match (cmd.is_default_prog(), self.dom.assume_shell, command_dir) {
            (_, Shell::Posix, dir) => Some(build_env_command(dir, &cmd, &env)?),
            (true, _, _) => None,
            (false, _, _) => Some(cmd.as_unix_command_line()?),
        };

        Ok((command_line, env))
    }

    async fn start_new_session(
        &self,
        mux: &Arc<Mux>,
        command_line: Option<String>,
        env: HashMap<String, String>,
        size: TerminalSize,
    ) -> anyhow::Result<StartNewSessionResult> {
        let (session, events) = Session::connect(self.ssh_config().context("obtain ssh config")?)
            .context("connect to ssh server")?;

        // We get to establish the session!
        //
        // Since we want spawn to return the Pane in which
        // we'll carry out interactive auth, we generate
        // some shim/wrapper versions of the pty, child
        // and reader/writer.

        let (stdout_read, stdout_write) = socketpair()?;
        let (reader_tx, reader_rx) = channel();
        let (stdin_read, stdin_write) = socketpair()?;
        let (writer_tx, writer_rx) = channel();

        let pty_reader = PtyReader {
            reader: Box::new(stdout_read),
            rx: reader_rx,
        };

        let pty_writer = PtyWriter {
            writer: Box::new(stdin_write),
            rx: writer_rx,
        };
        let writer = Box::new(pty_writer);

        let (child_tx, child_rx) = channel();
        let cancellation = SshPtyCancellation::default();
        let killer = WrappedSshChildKiller::new(cancellation.clone(), events.clone());

        let child = Box::new(WrappedSshChild {
            status: None,
            child: None,
            rx: child_rx,
            exited: None,
            mux_owner: Arc::downgrade(mux),
            killer: killer.clone(),
        });

        let (pty_tx, pty_rx) = channel();

        let size = Arc::new(Mutex::new(size));

        let pty = Box::new(WrappedSshPty {
            inner: RefCell::new(WrappedSshPtyInner::Connecting {
                size: Arc::clone(&size),
                reader: Some(pty_reader),
                connected: pty_rx,
            }),
        });

        // And with those created, we can now spawn a new thread
        // to perform the blocking (from its perspective) terminal
        // UI to carry out any authentication.
        let mut stdout_write = BufWriter::new(stdout_write);
        std::thread::Builder::new()
            .name("ssh-domain-connect".to_string())
            .spawn({
                let session = session.clone();
                move || {
                    if let Err(err) = connect_ssh_session(
                        session,
                        events,
                        stdin_read,
                        writer_tx,
                        &mut stdout_write,
                        reader_tx,
                        child_tx,
                        pty_tx,
                        size,
                        command_line,
                        env,
                        cancellation,
                        killer,
                    ) {
                        let _ = write!(stdout_write, "{:#}", err);
                        log::error!("Failed to connect ssh: {:#}", err);
                    }
                    let _ = stdout_write.flush();
                }
            })
            .context("spawn SSH domain connection thread")?;
        lock_or_recover(&self.session).replace(session);

        Ok(StartNewSessionResult { pty, child, writer })
    }
}

struct StartNewSessionResult {
    pty: Box<dyn portable_pty::MasterPty + Send>,
    child: Box<dyn portable_pty::Child + Send>,
    writer: BoxedWriter,
}

fn poll_ssh_authentication_input(
    stdin: &mut FileDescriptor,
    size: &Arc<Mutex<TerminalSize>>,
    parser: &mut InputParser,
    input_queue: &mut VecDeque<InputEvent>,
    cancellation: &SshPtyCancellation,
    wait: Option<Duration>,
) -> termwiz::Result<Option<InputEvent>> {
    if cancellation.is_cancelled() {
        termwiz::bail!("Authentication was cancelled");
    }
    if let Some(event) = input_queue.pop_front() {
        return Ok(Some(event));
    }

    let deadline = wait.and_then(|d| {
        Instant::now().checked_add(d).or_else(|| {
            log::warn!(
                "SSH terminal input poll timeout is too large for Instant; waiting without a deadline"
            );
            None
        })
    });
    let starting_size = *lock_or_recover(size);

    stdin.set_non_blocking(true)?;

    loop {
        if cancellation.is_cancelled() {
            termwiz::bail!("Authentication was cancelled");
        }
        if let Some(deadline) = deadline.as_ref() {
            if Instant::now() >= *deadline {
                return Ok(None);
            }
        }
        let mut pfd = [pollfd {
            fd: stdin.as_socket_descriptor(),
            events: POLLIN,
            revents: 0,
        }];

        // A large user-configured poll interval must not delay closing an
        // authentication prompt. The SSH worker may be waiting on its answer.
        if let Ok(1) = poll(
            &mut pfd,
            Some(Duration::from_millis(
                configuration().ssh_terminal_poll_timeout_ms.min(100),
            )),
        ) {
            let mut buf = [0u8; 64];
            let n = stdin.read(&mut buf)?;
            if n == 0 {
                termwiz::bail!("Authentication input was closed");
            }
            parser.parse(&buf[0..n], |evt| input_queue.push_back(evt), n == buf.len());
            return Ok(input_queue.pop_front());
        } else {
            let size = *lock_or_recover(size);
            if starting_size != size {
                return Ok(Some(InputEvent::Resized {
                    cols: size.cols as usize,
                    rows: size.rows as usize,
                }));
            }
        }
    }
}

/// Carry out the authentication process and create the initial pty.
fn connect_ssh_session(
    session: Session,
    events: AsyncReceiver<SessionEvent>,
    mut stdin_read: FileDescriptor,
    stdin_tx: Sender<BoxedWriter>,
    stdout_write: &mut BufWriter<FileDescriptor>,
    stdout_tx: Sender<BoxedReader>,
    child_tx: Sender<SshChildProcess>,
    pty_tx: Sender<SshPty>,
    size: Arc<Mutex<TerminalSize>>,
    command_line: Option<String>,
    env: HashMap<String, String>,
    cancellation: SshPtyCancellation,
    killer: WrappedSshChildKiller,
) -> anyhow::Result<()> {
    struct StdoutShim<'a> {
        size: Arc<Mutex<TerminalSize>>,
        stdout: &'a mut BufWriter<FileDescriptor>,
    }

    impl<'a> Write for StdoutShim<'a> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.stdout.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.stdout.flush()
        }
    }

    impl<'a> termwiz::render::RenderTty for StdoutShim<'a> {
        fn get_size_in_cells(&mut self) -> termwiz::Result<(usize, usize)> {
            let size = *lock_or_recover(&self.size);
            Ok((size.cols as _, size.rows as _))
        }
    }

    /// a termwiz Terminal for use with the line editor
    struct TerminalShim<'a> {
        stdout: &'a mut StdoutShim<'a>,
        stdin: &'a mut FileDescriptor,
        size: Arc<Mutex<TerminalSize>>,
        renderer: TerminfoRenderer,
        parser: InputParser,
        input_queue: VecDeque<InputEvent>,
        cancellation: SshPtyCancellation,
    }

    impl<'a> termwiz::terminal::Terminal for TerminalShim<'a> {
        fn set_raw_mode(&mut self) -> termwiz::Result<()> {
            use termwiz::escape::csi::{CSI, DecPrivateMode, DecPrivateModeCode, Mode};

            macro_rules! decset {
                ($variant:ident) => {
                    write!(
                        self.stdout,
                        "{}",
                        CSI::Mode(Mode::SetDecPrivateMode(DecPrivateMode::Code(
                            DecPrivateModeCode::$variant
                        )))
                    )?;
                };
            }

            decset!(BracketedPaste);
            self.flush()?;

            Ok(())
        }

        fn flush(&mut self) -> termwiz::Result<()> {
            self.stdout.flush()?;
            Ok(())
        }

        fn set_cooked_mode(&mut self) -> termwiz::Result<()> {
            Ok(())
        }

        fn enter_alternate_screen(&mut self) -> termwiz::Result<()> {
            termwiz::bail!("TerminalShim has no alt screen");
        }

        fn exit_alternate_screen(&mut self) -> termwiz::Result<()> {
            termwiz::bail!("TerminalShim has no alt screen");
        }

        fn get_screen_size(&mut self) -> termwiz::Result<ScreenSize> {
            let size = *lock_or_recover(&self.size);
            Ok(ScreenSize {
                cols: size.cols as _,
                rows: size.rows as _,
                xpixel: size.pixel_width as _,
                ypixel: size.pixel_height as _,
            })
        }

        fn set_screen_size(&mut self, _size: ScreenSize) -> termwiz::Result<()> {
            termwiz::bail!("TerminalShim cannot set screen size");
        }

        fn render(&mut self, changes: &[Change]) -> termwiz::Result<()> {
            self.renderer.render_to(changes, self.stdout)?;
            Ok(())
        }

        fn poll_input(&mut self, wait: Option<Duration>) -> termwiz::Result<Option<InputEvent>> {
            poll_ssh_authentication_input(
                self.stdin,
                &self.size,
                &mut self.parser,
                &mut self.input_queue,
                &self.cancellation,
                wait,
            )
        }

        fn waker(&self) -> TerminalWaker {
            TerminalWaker::noop()
        }
    }

    let renderer = crate::terminfo_renderer::new_frankenterm_terminfo_renderer();
    let mut shim = TerminalShim {
        stdout: &mut StdoutShim {
            stdout: stdout_write,
            size: Arc::clone(&size),
        },
        size: Arc::clone(&size),
        renderer,
        stdin: &mut stdin_read,
        parser: InputParser::new(),
        input_queue: VecDeque::new(),
        cancellation: cancellation.clone(),
    };

    impl<'a> TerminalShim<'a> {
        fn output_line(&mut self, s: &str) -> termwiz::Result<()> {
            let mut s = s.replace("\n", "\r\n");
            s.push_str("\r\n");
            self.render(&[Change::Text(s)])
        }
    }

    // Process authentication related events
    while let Ok(event) = ssh_runtime::block_on(events.recv()) {
        if cancellation.is_cancelled() {
            anyhow::bail!("Authentication was cancelled");
        }
        match event {
            SessionEvent::Banner(banner) => {
                if let Some(banner) = banner {
                    shim.output_line(&banner)?;
                }
            }
            SessionEvent::HostVerify(verify) => {
                shim.output_line(&verify.message)?;
                let mut editor = LineEditor::new(&mut shim);
                let mut host = PasswordPromptHost::default();
                host.echo = true;
                editor.set_prompt("Enter [y/n]> ");
                let ok = if let Some(line) = editor.read_line(&mut host)? {
                    match line.as_ref() {
                        "y" | "Y" | "yes" | "YES" => true,
                        "n" | "N" | "no" | "NO" | _ => false,
                    }
                } else {
                    false
                };
                ssh_runtime::block_on(verify.answer(ok)).context("send verify response")?;
            }
            SessionEvent::Authenticate(auth) => {
                if !auth.username.is_empty() {
                    shim.output_line(&format!("Authentication for {}", auth.username))?;
                }
                if !auth.instructions.is_empty() {
                    shim.output_line(&auth.instructions)?;
                }
                let mut answers = vec![];
                for prompt in &auth.prompts {
                    let mut prompt_lines = prompt.prompt.split('\n').collect::<Vec<_>>();
                    let editor_prompt = prompt_lines.pop().unwrap_or_default();
                    for line in &prompt_lines {
                        shim.output_line(line)?;
                    }
                    let mut editor = LineEditor::new(&mut shim);
                    let mut host = PasswordPromptHost::default();
                    editor.set_prompt(editor_prompt);
                    host.echo = prompt.echo;
                    if let Some(line) = editor.read_line(&mut host)? {
                        answers.push(line);
                    } else {
                        anyhow::bail!("Authentication was cancelled");
                    }
                }
                ssh_runtime::block_on(auth.answer(answers))?;
            }
            SessionEvent::Error(err) => {
                shim.output_line(&format!("Error: {}", err))?;
            }
            SessionEvent::HostVerificationFailed(failed) => {
                let message = format_host_verification_for_terminal(failed);
                shim.render(&message)?;
            }
            SessionEvent::Authenticated => {
                // Our session has been authenticated: we can now
                // set up the real pty for the pane
                match ssh_runtime::block_on(session.request_pty_with_cancellation(
                    &config::configuration().term,
                    crate::terminal_size_to_pty_size(*lock_or_recover(&size))?,
                    command_line.as_ref().map(|s| s.as_str()),
                    Some(env),
                    cancellation.clone(),
                )) {
                    Err(err) => {
                        shim.output_line(&format!("Failed to spawn command: {:#}", err))?;
                        break;
                    }
                    Ok((pty, child)) => {
                        drop(shim);

                        // Publish kill authority before handing anything to the
                        // pane. It may already have closed, or may close while
                        // the PTY resources are being transferred.
                        let mut handoff = PendingSshChildHandoff::new(killer.clone());
                        if killer.install_killer(child.clone_killer())? {
                            anyhow::bail!("SSH pane was cancelled during remote spawn");
                        }

                        // Obtain the real stdin/stdout for the pty
                        let reader = pty.try_clone_reader()?;
                        let writer = pty.take_writer()?;

                        // And send them to the wrapped reader/writer
                        stdin_tx
                            .send(Box::new(writer))
                            .map_err(|e| anyhow!("{:#}", e))?;
                        stdout_tx
                            .send(Box::new(reader))
                            .map_err(|e| anyhow!("{:#}", e))?;

                        // Likewise, send the real pty and child to
                        // the wrappers
                        pty_tx.send(pty)?;
                        child_tx.send(child)?;
                        handoff.complete = true;

                        // Now when we return, our stdin_read and
                        // stdout_write will close and that will cause
                        // the PtyReader and PtyWriter to recv the
                        // the new reader/writer above and continue.
                        //
                        // The pty and child will be picked up when
                        // they are next polled or resized.

                        return Ok(());
                    }
                }
            }
        }
    }

    if cancellation.is_cancelled() {
        anyhow::bail!("Authentication was cancelled");
    }
    Ok(())
}

#[async_trait(?Send)]
impl Domain for RemoteSshDomain {
    async fn spawn_pane(
        &self,
        mux: &Arc<Mux>,
        size: TerminalSize,
        command: Option<CommandBuilder>,
        command_dir: Option<String>,
    ) -> anyhow::Result<Arc<dyn Pane>> {
        let pane_id = alloc_pane_id()?;

        let (command_line, env) = self
            .build_command(pane_id, command, command_dir)
            .context("build_command")?;

        // This needs to be separate from the if let block below in order
        // for the lock to be released at the appropriate time
        let mut session: Option<Session> = lock_or_recover(&self.session).as_ref().cloned();

        let StartNewSessionResult { pty, child, writer } = if let Some(session) = session.take() {
            match session
                .request_pty(
                    &config::configuration().term,
                    crate::terminal_size_to_pty_size(size)
                        .context("compute pty size from terminal size")?,
                    command_line.as_ref().map(|s| s.as_str()),
                    Some(env.clone()),
                )
                .await
                .context("request ssh pty")
            {
                Ok((concrete_pty, concrete_child)) => {
                    let pty = Box::new(concrete_pty);
                    let child = Box::new(concrete_child);
                    let writer = Box::new(pty.take_writer().context("take writer from pty")?);

                    StartNewSessionResult { pty, child, writer }
                }
                Err(err) => {
                    if err
                        .root_cause()
                        .downcast_ref::<frankenterm_ssh::DeadSession>()
                        .is_some()
                    {
                        // Session died (perhaps they closed the initial tab?)
                        // So we'll try making a new one
                        self.start_new_session(mux, command_line, env, size).await?
                    } else {
                        log::error!("{err:#?}");
                        return Err(err);
                    }
                }
            }
        } else {
            self.start_new_session(mux, command_line, env, size).await?
        };

        // Wrap up the pty etc. in a LocalPane.  That allows for
        // eg: tmux integration to be tunnelled via the remote
        // session without duplicating a lot of logic over here.

        let writer = WriterWrapper::new(writer);

        let command_description = "RemoteSshDomain".to_string();
        let durable_pane_id = *uuid::Uuid::new_v4().as_bytes();
        let term_config = config::TermConfig::new_for_pane(
            pane_id,
            self.id,
            durable_pane_id,
            command_description.clone(),
        );
        let terminal = frankenterm_term::Terminal::new(
            size,
            std::sync::Arc::new(term_config),
            "WezTerm",
            config::wezterm_version(),
            Box::new(writer.clone()),
        );

        let pane: Arc<dyn Pane> = Arc::new(LocalPane::new(
            pane_id,
            terminal,
            child,
            pty,
            Box::new(writer),
            self.id,
            durable_pane_id,
            command_description,
        ));
        crate::domain::register_spawned_pane_or_rollback(mux, &pane)?;

        Ok(pane)
    }

    fn domain_id(&self) -> DomainId {
        self.id
    }

    fn domain_name(&self) -> &str {
        &self.name
    }

    async fn attach(
        &self,
        _mux: &Arc<Mux>,
        _owner_client_id: Option<Arc<ClientId>>,
        _window_id: Option<crate::WindowId>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn detachable(&self) -> bool {
        false
    }

    fn detach(&self) -> anyhow::Result<()> {
        bail!(
            "detach is unsupported for RemoteSshDomain because remote SSH panes are direct child sessions of the current mux"
        );
    }

    fn state(&self) -> DomainState {
        // Just pretend that we are always attached, as we don't
        // have a defined attach operation that is distinct from
        // a spawn.
        DomainState::Attached
    }
}

#[derive(Debug)]
struct KillerInner {
    killer: Option<Box<dyn ChildKiller + Send + Sync>>,
    bootstrap: Option<SshBootstrapCancellation>,
    kill_delivered: bool,
    /// If we haven't populated `killer` by the time someone has called
    /// `kill`, then we use this to remember to kill as soon as we recv
    /// the child process.
    pending_kill: bool,
}

impl KillerInner {
    fn deliver_pending_kill(&mut self) -> std::io::Result<()> {
        if self.pending_kill && !self.kill_delivered {
            if let Some(killer) = self.killer.as_mut() {
                killer.kill()?;
                self.kill_delivered = true;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct WrappedSshChildKiller {
    inner: Arc<Mutex<KillerInner>>,
}

#[derive(Debug)]
struct SshBootstrapCancellation {
    cancellation: SshPtyCancellation,
    events: AsyncReceiver<SessionEvent>,
}

impl WrappedSshChildKiller {
    fn new(cancellation: SshPtyCancellation, events: AsyncReceiver<SessionEvent>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(KillerInner {
                killer: None,
                bootstrap: Some(SshBootstrapCancellation {
                    cancellation,
                    events,
                }),
                kill_delivered: false,
                pending_kill: false,
            })),
        }
    }

    /// Installs authority before the child is delivered to the pane. A kill
    /// that arrived during authentication must not depend on later pane polling.
    fn install_killer(&self, killer: Box<dyn ChildKiller + Send + Sync>) -> std::io::Result<bool> {
        let mut inner = lock_or_recover(&self.inner);
        inner.bootstrap.take();
        inner.killer.replace(killer);
        inner.deliver_pending_kill()?;
        Ok(inner.pending_kill)
    }
}

/// A failed handoff must not leave a remotely spawned child running just because
/// its receiving pane has disappeared. Successful delivery transfers this duty
/// to WrappedSshChild and its cloned killers.
struct PendingSshChildHandoff {
    killer: WrappedSshChildKiller,
    complete: bool,
}

impl PendingSshChildHandoff {
    fn new(killer: WrappedSshChildKiller) -> Self {
        Self {
            killer,
            complete: false,
        }
    }
}

impl Drop for PendingSshChildHandoff {
    fn drop(&mut self) {
        if !self.complete {
            if let Err(err) = self.killer.kill() {
                log::error!("Failed to kill SSH child after interrupted handoff: {err:#}");
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct WrappedSshChild {
    status: Option<AsyncReceiver<ExitStatus>>,
    child: Option<SshChildProcess>,
    rx: Receiver<SshChildProcess>,
    exited: Option<ExitStatus>,
    mux_owner: Weak<Mux>,
    killer: WrappedSshChildKiller,
}

impl WrappedSshChild {
    fn check_connected(&mut self) {
        if self.status.is_none() && self.child.is_none() {
            match self.rx.try_recv() {
                Ok(c) => {
                    self.got_child(c);
                }
                Err(TryRecvError::Empty) => {}
                Err(err) => {
                    log::debug!("WrappedSshChild::check_connected err: {:#?}", err);
                    self.exited.replace(ExitStatus::with_exit_code(1));
                }
            }
        }
    }

    fn got_child(&mut self, mut child: SshChildProcess) {
        let (tx, rx) = bounded(1);
        if promise::spawn::is_scheduler_configured() {
            match promise::spawn::try_reserve_background_task(8 * 1024) {
                Ok(background) => {
                    let mux_owner = Weak::clone(&self.mux_owner);
                    background.spawn(async move {
                        match child.async_wait().await {
                            Ok(status) => {
                                tx.send(status).await.ok();
                                if let Some(mux) = mux_owner.upgrade() {
                                    match promise::spawn::try_reserve_main_thread(
                                        promise::spawn::MainThreadServiceClass::Topology,
                                        4 * 1024,
                                    ) {
                                        promise::spawn::MainThreadReservationOutcome::Reserved(
                                            reservation,
                                        ) => {
                                            reservation
                                                .spawn(async move {
                                                    mux.prune_dead_windows();
                                                })
                                                .detach();
                                        }
                                        rejected => {
                                            metrics::counter!(
                                                "mux.ssh_child_prune_admission",
                                                "outcome" => "inline_fallback"
                                            )
                                            .increment(1);
                                            log::error!(
                                                "main-thread scheduler rejected SSH child prune; preserving cleanup inline: {rejected:?}"
                                            );
                                            mux.prune_dead_windows();
                                        }
                                    }
                                }
                            }
                            Err(err) => {
                                log::error!("SSH child wait failed on background executor: {err:#}");
                            }
                        }
                    });
                    self.status.replace(rx);
                }
                Err(err) => {
                    log::error!(
                        "background executor rejected SSH child wait; retaining synchronous child authority: {err:#}"
                    );
                    self.child.replace(child);
                }
            }
        } else {
            self.child.replace(child);
        }
    }
}

impl Drop for WrappedSshChild {
    fn drop(&mut self) {
        // Closing a pane before its child is delivered must cancel authentication
        // too, including callers that drop the pane without an explicit kill.
        if self.status.is_none() && self.child.is_none() && self.exited.is_none() {
            if let Err(err) = self.killer.kill() {
                log::error!("Failed to cancel pending SSH pane: {err:#}");
            }
        }
    }
}

impl portable_pty::Child for WrappedSshChild {
    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        if let Some(status) = self.exited.as_ref() {
            return Ok(Some(status.clone()));
        }

        self.check_connected();

        if let Some(rx) = self.status.as_mut() {
            match rx.try_recv() {
                Ok(status) => {
                    self.exited.replace(status.clone());
                    Ok(Some(status))
                }
                Err(AsyncTryRecvError::Empty) => Ok(None),
                Err(err) => {
                    log::debug!("WrappedSshChild::try_wait err: {:#?}", err);
                    let status = ExitStatus::with_exit_code(1);
                    self.exited.replace(status.clone());
                    Ok(Some(status))
                }
            }
        } else if let Some(child) = self.child.as_mut() {
            match portable_pty::Child::try_wait(child) {
                Ok(Some(status)) => {
                    self.exited.replace(status.clone());
                    if let Some(mux) = self.mux_owner.upgrade() {
                        mux.prune_dead_windows();
                    }
                    Ok(Some(status))
                }
                result => result,
            }
        } else {
            Ok(None)
        }
    }

    fn wait(&mut self) -> std::io::Result<portable_pty::ExitStatus> {
        if let Some(status) = self.exited.as_ref() {
            return Ok(status.clone());
        }

        if self.status.is_none() && self.child.is_none() {
            match ssh_runtime::block_on(async { self.rx.recv() }) {
                Ok(c) => {
                    self.got_child(c);
                }
                Err(err) => {
                    log::debug!("WrappedSshChild err: {:#?}", err);
                    let status = ExitStatus::with_exit_code(1);
                    self.exited.replace(status.clone());
                    return Ok(status);
                }
            }
        }

        if let Some(rx) = self.status.as_mut() {
            match ssh_runtime::block_on(rx.recv()) {
                Ok(status) => {
                    self.exited.replace(status.clone());
                    Ok(status)
                }
                Err(err) => {
                    log::error!("WrappedSshChild err: {:#?}", err);
                    let status = ExitStatus::with_exit_code(1);
                    self.exited.replace(status.clone());
                    Ok(status)
                }
            }
        } else if let Some(child) = self.child.as_mut() {
            let status = portable_pty::Child::wait(child)?;
            self.exited.replace(status.clone());
            if let Some(mux) = self.mux_owner.upgrade() {
                mux.prune_dead_windows();
            }
            Ok(status)
        } else {
            let status = ExitStatus::with_exit_code(1);
            self.exited.replace(status.clone());
            Ok(status)
        }
    }

    fn process_id(&self) -> Option<u32> {
        None
    }

    #[cfg(windows)]
    fn as_raw_handle(&self) -> Option<std::os::windows::io::RawHandle> {
        None
    }
}

impl ChildKiller for WrappedSshChild {
    fn kill(&mut self) -> std::io::Result<()> {
        self.killer.kill()
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(self.killer.clone())
    }
}

impl ChildKiller for WrappedSshChildKiller {
    fn kill(&mut self) -> std::io::Result<()> {
        let mut killer = lock_or_recover(&self.inner);
        killer.pending_kill = true;
        if let Some(bootstrap) = killer.bootstrap.take() {
            bootstrap.cancellation.cancel();
            // Wake a thread waiting for authentication events. Prompt input also
            // observes the cancellation token, so dropping its answer releases
            // the SSH worker if it is waiting on password or host verification.
            bootstrap.events.close();
            // The SSH worker retains a sender while waiting for an answer.
            // Closing alone can retain buffered prompt senders in the queue,
            // so explicitly drop them instead of leaving that worker blocked.
            while bootstrap.events.try_recv().is_ok() {}
        }
        killer.deliver_pending_kill()
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(self.clone())
    }
}

type BoxedReader = Box<dyn Read + Send + 'static>;
type BoxedWriter = Box<dyn Write + Send + 'static>;

pub(crate) struct WrappedSshPty {
    inner: RefCell<WrappedSshPtyInner>,
}

impl WrappedSshPty {
    pub fn is_connecting(&mut self) -> bool {
        self.inner.borrow_mut().is_connecting()
    }
}

enum WrappedSshPtyInner {
    Connecting {
        reader: Option<PtyReader>,
        connected: Receiver<SshPty>,
        size: Arc<Mutex<TerminalSize>>,
    },
    Connected {
        reader: Option<PtyReader>,
        pty: SshPty,
    },
}

struct PtyReader {
    reader: BoxedReader,
    rx: Receiver<BoxedReader>,
}

struct PtyWriter {
    writer: BoxedWriter,
    rx: Receiver<BoxedWriter>,
}

impl WrappedSshPtyInner {
    fn check_connected(&mut self) -> anyhow::Result<()> {
        match self {
            Self::Connecting {
                reader,
                connected,
                size,
                ..
            } => {
                if let Ok(pty) = connected.try_recv() {
                    let res = pty.resize(crate::terminal_size_to_pty_size(*lock_or_recover(size))?);
                    *self = Self::Connected {
                        pty,
                        reader: reader.take(),
                    };
                    res
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
        }
    }

    fn is_connecting(&mut self) -> bool {
        self.check_connected().ok();
        match self {
            Self::Connecting { .. } => true,
            Self::Connected { .. } => false,
        }
    }
}

impl portable_pty::MasterPty for WrappedSshPty {
    fn resize(&self, new_size: PtySize) -> anyhow::Result<()> {
        let mut inner = self.inner.borrow_mut();
        match &mut *inner {
            WrappedSshPtyInner::Connecting { ref mut size, .. } => {
                {
                    let mut size = lock_or_recover(size);
                    size.cols = new_size.cols as usize;
                    size.rows = new_size.rows as usize;
                    size.pixel_height = new_size.pixel_height as usize;
                    size.pixel_width = new_size.pixel_width as usize;
                }
                inner.check_connected()
            }
            WrappedSshPtyInner::Connected { pty, .. } => pty.resize(new_size),
        }
    }

    fn get_size(&self) -> anyhow::Result<PtySize> {
        let mut inner = self.inner.borrow_mut();
        match &*inner {
            WrappedSshPtyInner::Connecting { size, .. } => {
                let size = crate::terminal_size_to_pty_size(*lock_or_recover(size))?;
                inner.check_connected()?;
                Ok(size)
            }
            WrappedSshPtyInner::Connected { pty, .. } => pty.get_size(),
        }
    }

    fn try_clone_reader(&self) -> anyhow::Result<Box<dyn Read + Send + 'static>> {
        let mut inner = self.inner.borrow_mut();
        inner.check_connected()?;
        match &mut *inner {
            WrappedSshPtyInner::Connected { ref mut reader, .. }
            | WrappedSshPtyInner::Connecting { ref mut reader, .. } => match reader.take() {
                Some(r) => Ok(Box::new(r)),
                None => anyhow::bail!("reader already taken"),
            },
        }
    }

    fn take_writer(&self) -> anyhow::Result<Box<dyn Write + Send + 'static>> {
        anyhow::bail!("writer must be created during bootstrap");
    }

    #[cfg(unix)]
    fn process_group_leader(&self) -> Option<i32> {
        let mut inner = self.inner.borrow_mut();
        let _ = inner.check_connected();
        None
    }

    #[cfg(unix)]
    fn as_raw_fd(&self) -> Option<std::os::fd::RawFd> {
        None
    }

    #[cfg(unix)]
    fn tty_name(&self) -> Option<std::path::PathBuf> {
        None
    }
}

impl std::io::Write for PtyWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // Check for a new writer first: on Windows, the socket
        // will let us successfully write a byte to a disconnected
        // socket and we won't discover the issue until we write
        // the next byte.
        // <https://github.com/wezterm/wezterm/issues/771>
        if let Ok(writer) = self.rx.try_recv() {
            self.writer = writer;
        }
        self.writer.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self.writer.flush() {
            Ok(_) => Ok(()),
            res => match self.rx.recv() {
                Ok(writer) => {
                    self.writer = writer;
                    self.writer.flush()
                }
                _ => res,
            },
        }
    }
}

impl std::io::Read for PtyReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.reader.read(buf) {
            Ok(len) if len > 0 => Ok(len),
            res => match self.rx.recv() {
                Ok(reader) => {
                    self.reader = reader;
                    self.reader.read(buf)
                }
                _ => res,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::Config;
    use std::sync::{Mutex as StdMutex, OnceLock};

    #[derive(Clone, Debug)]
    struct CountingChildKiller(Arc<std::sync::atomic::AtomicUsize>);

    impl ChildKiller for CountingChildKiller {
        fn kill(&mut self) -> std::io::Result<()> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
            Box::new(self.clone())
        }
    }

    #[test]
    fn pending_ssh_kill_cancels_authentication_and_closes_event_wait() {
        let (events_tx, events) = bounded(1);
        let cancellation = SshPtyCancellation::default();
        let mut killer = WrappedSshChildKiller::new(cancellation.clone(), events.clone());
        events_tx.try_send(SessionEvent::Authenticated).unwrap();
        let already_received = events.try_recv().unwrap();

        killer.kill().unwrap();

        assert!(cancellation.is_cancelled());
        // An event received just before cancellation must not authorize a PTY
        // after the close. The token travels through to the execution gate.
        assert!(matches!(already_received, SessionEvent::Authenticated));
        assert!(ssh_runtime::block_on(events.recv()).is_err());
        assert!(events_tx.try_send(SessionEvent::Authenticated).is_err());
    }

    #[test]
    fn pending_ssh_kill_releases_queued_authentication_answers() {
        let (events_tx, events) = bounded(1);
        let (answer_tx, answers) = bounded(1);
        events_tx
            .try_send(SessionEvent::Authenticate(
                frankenterm_ssh::AuthenticationEvent {
                    username: "test".to_string(),
                    instructions: String::new(),
                    prompts: vec![],
                    reply: answer_tx,
                },
            ))
            .unwrap();
        let cancellation = SshPtyCancellation::default();
        let mut killer = WrappedSshChildKiller::new(cancellation.clone(), events.clone());

        killer.kill().unwrap();
        drop(events);

        assert!(cancellation.is_cancelled());
        // The SSH worker retains events_tx while waiting for an answer. The
        // buffered prompt must be drained even while that sender remains alive.
        assert!(matches!(answers.try_recv(), Err(AsyncTryRecvError::Closed)));
    }

    #[test]
    fn late_ssh_child_installation_honors_kill_without_pane_polling() {
        let (_events_tx, events) = bounded(1);
        let cancellation = SshPtyCancellation::default();
        let mut killer = WrappedSshChildKiller::new(cancellation, events);
        let kills = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        killer.kill().unwrap();
        let handoff = PendingSshChildHandoff::new(killer.clone());
        assert!(
            killer
                .install_killer(Box::new(CountingChildKiller(kills.clone())))
                .unwrap()
        );
        drop(handoff);
        killer.kill().unwrap();

        // Abandoned handoff and pane Drop can repeat the request. Do not send
        // HUP twice: a remote process may handle it with a non-idempotent trap.
        assert_eq!(kills.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn failed_ssh_child_kill_is_retried_until_delivery_succeeds() {
        #[derive(Clone, Debug)]
        struct RetryKiller(Arc<std::sync::atomic::AtomicUsize>);

        impl ChildKiller for RetryKiller {
            fn kill(&mut self) -> std::io::Result<()> {
                if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    Err(std::io::Error::other("signal queue is full"))
                } else {
                    Ok(())
                }
            }

            fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
                Box::new(self.clone())
            }
        }

        let (_events_tx, events) = bounded(1);
        let mut killer = WrappedSshChildKiller::new(SshPtyCancellation::default(), events);
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        killer.kill().unwrap();
        let handoff = PendingSshChildHandoff::new(killer.clone());
        assert!(
            killer
                .install_killer(Box::new(RetryKiller(attempts.clone())))
                .is_err()
        );

        drop(handoff);
        killer.kill().unwrap();

        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn interrupted_ssh_child_handoff_kills_but_completed_handoff_stays_live() {
        let (_events_tx, events) = bounded(1);
        let cancellation = SshPtyCancellation::default();
        let killer = WrappedSshChildKiller::new(cancellation, events);
        let kills = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        assert!(
            !killer
                .install_killer(Box::new(CountingChildKiller(kills.clone())))
                .unwrap()
        );

        let mut delivered = PendingSshChildHandoff::new(killer.clone());
        delivered.complete = true;
        drop(delivered);
        assert_eq!(kills.load(std::sync::atomic::Ordering::SeqCst), 0);

        drop(PendingSshChildHandoff::new(killer));
        assert_eq!(kills.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn dropping_pending_ssh_child_cancels_its_authentication() {
        let (_events_tx, events) = bounded(1);
        let (_child_tx, child_rx) = channel();
        let cancellation = SshPtyCancellation::default();
        let killer = WrappedSshChildKiller::new(cancellation.clone(), events.clone());
        let child = WrappedSshChild {
            status: None,
            child: None,
            rx: child_rx,
            exited: None,
            mux_owner: Weak::new(),
            killer,
        };

        drop(child);

        assert!(cancellation.is_cancelled());
        assert!(ssh_runtime::block_on(events.recv()).is_err());
    }

    fn test_lock() -> &'static StdMutex<()> {
        static LOCK: OnceLock<StdMutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| StdMutex::new(()))
    }

    struct TestConfigGuard {
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl TestConfigGuard {
        fn new() -> Self {
            let guard = test_lock().lock().expect("lock");
            config::use_test_configuration();
            Self { _guard: guard }
        }
    }

    impl Drop for TestConfigGuard {
        fn drop(&mut self) {
            config::use_test_configuration();
        }
    }

    fn start_authentication_input_poll(
        mut stdin: FileDescriptor,
        cancellation: SshPtyCancellation,
    ) -> (std::thread::JoinHandle<()>, Receiver<Result<bool, String>>) {
        let (started_tx, started) = channel();
        let (result_tx, result) = channel();
        let thread = std::thread::spawn(move || {
            let size = Arc::new(Mutex::new(TerminalSize::default()));
            let mut parser = InputParser::new();
            let mut queue = VecDeque::new();
            started_tx.send(()).unwrap();
            let outcome = poll_ssh_authentication_input(
                &mut stdin,
                &size,
                &mut parser,
                &mut queue,
                &cancellation,
                None,
            )
            .map(|event| event.is_some())
            .map_err(|err| err.to_string());
            result_tx.send(outcome).unwrap();
        });
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        (thread, result)
    }

    #[test]
    fn ssh_authentication_input_eof_terminates_the_prompt() {
        let _guard = TestConfigGuard::new();
        let (stdin, writer) = socketpair().unwrap();
        drop(writer);
        let (thread, result) =
            start_authentication_input_poll(stdin, SshPtyCancellation::default());

        let error = result
            .recv_timeout(Duration::from_secs(2))
            .expect("EOF must terminate authentication instead of spinning")
            .unwrap_err();
        thread.join().unwrap();
        assert!(error.contains("input was closed"), "{error}");
    }

    #[test]
    fn ssh_authentication_input_observes_cancel_with_the_writer_still_open() {
        let _guard = TestConfigGuard::new();
        let mut config = Config::default_config();
        config.ssh_terminal_poll_timeout_ms = 60_000;
        config::use_this_configuration(config);
        let (stdin, _writer) = socketpair().unwrap();
        let cancellation = SshPtyCancellation::default();
        let (thread, result) = start_authentication_input_poll(stdin, cancellation.clone());

        cancellation.cancel();

        let error = result
            .recv_timeout(Duration::from_secs(2))
            .expect("a long configured poll must not hold a cancelled prompt open")
            .unwrap_err();
        thread.join().unwrap();
        assert!(error.contains("cancelled"), "{error}");
    }

    fn test_domain(remote_address: &str) -> SshDomain {
        SshDomain {
            name: "ssh-test".to_string(),
            remote_address: remote_address.to_string(),
            ..SshDomain::default()
        }
    }

    fn env_value<'a>(env: &'a HashMap<String, String>, key: &str) -> &'a str {
        env.get(key)
            .map(String::as_str)
            .unwrap_or_else(|| panic!("missing env var {}", key))
    }

    fn assert_no_remote_pane_env(env: &HashMap<String, String>) {
        assert!(
            !env.contains_key("WEZTERM_REMOTE_PANE"),
            "remote SSH commands should not advertise a pane env until remote mux forwarding exists"
        );
    }

    #[test]
    fn ssh_domain_to_ssh_config_maps_domain_overrides() -> anyhow::Result<()> {
        let _guard = TestConfigGuard::new();

        let mut domain = test_domain("unit-test.example.invalid:2202");
        domain.username = Some("deploy".to_string());
        domain.no_agent_auth = true;
        domain.ssh_backend = Some(SshBackend::Ssh2);
        domain
            .ssh_option
            .insert("compression".to_string(), "yes".to_string());

        let ssh_config = ssh_domain_to_ssh_config(&domain)?;

        assert_eq!(
            ssh_config
                .get("frankenterm_ssh_backend")
                .map(String::as_str),
            Some("ssh2")
        );
        assert_eq!(ssh_config.get("user").map(String::as_str), Some("deploy"));
        assert_eq!(ssh_config.get("port").map(String::as_str), Some("2202"));
        assert_eq!(
            ssh_config.get("identitiesonly").map(String::as_str),
            Some("yes")
        );
        assert_eq!(
            ssh_config.get("compression").map(String::as_str),
            Some("yes")
        );
        Ok(())
    }

    #[test]
    fn ssh_domain_to_ssh_config_uses_global_backend_default() -> anyhow::Result<()> {
        let _guard = TestConfigGuard::new();

        let mut config = Config::default_config();
        config.ssh_backend = SshBackend::Ssh2;
        config::use_this_configuration(config);

        let ssh_config = ssh_domain_to_ssh_config(&test_domain("backend-default.invalid"))?;

        assert_eq!(
            ssh_config
                .get("frankenterm_ssh_backend")
                .map(String::as_str),
            Some("ssh2")
        );
        Ok(())
    }

    #[test]
    fn ssh_domain_to_ssh_config_uses_override_config_file() -> anyhow::Result<()> {
        let _guard = TestConfigGuard::new();

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time before unix epoch")
            .as_nanos();
        let config_path =
            std::env::temp_dir().join(format!("frankenterm-ssh-config-{unique}.conf"));
        std::fs::write(
            &config_path,
            "Host override.example.invalid\n  User overridden-user\n",
        )?;

        let mut domain = test_domain("override.example.invalid");
        domain.ssh_config_file = Some(config_path.display().to_string());

        let ssh_config = ssh_domain_to_ssh_config(&domain)?;
        std::fs::remove_file(&config_path).ok();

        assert_eq!(
            ssh_config.get("user").map(String::as_str),
            Some("overridden-user")
        );
        assert_eq!(
            ssh_config
                .get("frankenterm_ssh_config_file")
                .map(String::as_str),
            domain.ssh_config_file.as_deref()
        );
        Ok(())
    }

    #[test]
    fn raw_ssh_configuration_ownership_is_explicit() -> anyhow::Result<()> {
        let domain = test_domain("provenance.invalid");
        let runtime = RemoteSshDomain::with_ssh_domain(&domain)?;
        assert!(!runtime.is_configuration_owned());
        assert!(!runtime.matches_configuration(&domain));

        let configured = RemoteSshDomain::with_configured_ssh_domain(&domain)?;
        assert!(configured.is_configuration_owned());
        assert!(configured.matches_configuration(&domain));
        Ok(())
    }

    #[test]
    fn build_command_non_posix_keeps_explicit_command_line() -> anyhow::Result<()> {
        let _guard = TestConfigGuard::new();

        let remote = RemoteSshDomain::with_ssh_domain(&test_domain("builder.invalid"))?;
        let mut cmd = CommandBuilder::new("printf");
        cmd.arg("%s");
        cmd.arg("hello world");
        cmd.env("CUSTOM", "VALUE");
        let expected = cmd.as_unix_command_line()?;

        let pane_id: PaneId = 4242;
        let (command_line, env) =
            remote.build_command(pane_id, Some(cmd), Some("/tmp/ignored".to_string()))?;

        assert_eq!(command_line.as_deref(), Some(expected.as_str()));
        assert_eq!(env_value(&env, "CUSTOM"), "VALUE");
        assert_no_remote_pane_env(&env);
        Ok(())
    }

    #[test]
    fn build_command_posix_prefers_command_dir_and_inlines_env() -> anyhow::Result<()> {
        let _guard = TestConfigGuard::new();

        let mut domain = test_domain("builder.invalid");
        domain.assume_shell = Shell::Posix;
        let remote = RemoteSshDomain::with_ssh_domain(&domain)?;

        let mut cmd = CommandBuilder::new("printf");
        cmd.arg("%s");
        cmd.arg("hello world");
        cmd.env("CUSTOM", "VALUE");
        cmd.cwd("/tmp/original-dir");
        let expected_tail = cmd.as_unix_command_line()?;

        let pane_id: PaneId = 77;
        let (command_line, env) =
            remote.build_command(pane_id, Some(cmd), Some("/tmp/override dir".to_string()))?;

        let command_line = command_line.expect("posix shell should wrap command");
        assert!(command_line.starts_with("cd '/tmp/override dir';env "));
        assert!(command_line.contains("CUSTOM=VALUE"));
        assert!(!command_line.contains("WEZTERM_REMOTE_PANE="));
        assert!(command_line.contains(&expected_tail));
        assert!(
            !command_line.contains("/tmp/original-dir"),
            "command_dir should override builder cwd"
        );
        assert_eq!(env_value(&env, "CUSTOM"), "VALUE");
        assert_no_remote_pane_env(&env);
        Ok(())
    }

    #[test]
    fn build_command_uses_domain_default_prog() -> anyhow::Result<()> {
        let _guard = TestConfigGuard::new();

        let mut domain = test_domain("builder.invalid");
        domain.default_prog = Some(vec![
            "bash".to_string(),
            "-lc".to_string(),
            "echo hi".to_string(),
        ]);
        let remote = RemoteSshDomain::with_ssh_domain(&domain)?;

        let mut expected = CommandBuilder::new("bash");
        expected.arg("-lc");
        expected.arg("echo hi");
        let expected = expected.as_unix_command_line()?;

        let (command_line, env) = remote.build_command(9, None, None)?;

        assert_eq!(command_line.as_deref(), Some(expected.as_str()));
        assert_no_remote_pane_env(&env);
        Ok(())
    }

    #[test]
    fn build_command_default_prog_without_shell_wrapper_returns_none() -> anyhow::Result<()> {
        let _guard = TestConfigGuard::new();

        let remote = RemoteSshDomain::with_ssh_domain(&test_domain("builder.invalid"))?;

        let (command_line, env) = remote.build_command(11, None, None)?;

        assert!(command_line.is_none());
        assert_no_remote_pane_env(&env);
        assert_eq!(env_value(&env, "TERM_PROGRAM"), "WezTerm");
        Ok(())
    }

    #[test]
    fn remote_ssh_domain_detach_is_explicitly_unsupported() -> anyhow::Result<()> {
        let remote = RemoteSshDomain::with_ssh_domain(&test_domain("builder.invalid"))?;
        assert!(!remote.detachable());

        let err = remote
            .detach()
            .expect_err("remote ssh detach should be unsupported");
        let err = err.to_string();
        assert!(err.contains("unsupported"), "{}", err);
        assert!(err.contains("RemoteSshDomain"), "{}", err);
        Ok(())
    }
}
