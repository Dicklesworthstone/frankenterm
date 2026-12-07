use crate::auth::*;
use crate::config::ConfigMap;
use crate::host::*;
use crate::pty::*;
use crate::runtime::channel::{bounded, Receiver, Sender};
use crate::sessioninner::*;
use crate::sftp::{Sftp, SftpRequest};
use anyhow::Context;
use filedescriptor::{socketpair, FileDescriptor};
use portable_pty::PtySize;
use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub enum SessionEvent {
    Banner(Option<String>),
    HostVerify(HostVerificationEvent),
    Authenticate(AuthenticationEvent),
    HostVerificationFailed(HostVerificationFailed),
    Error(String),
    Authenticated,
}

#[derive(Debug, Clone)]
pub(crate) struct SessionSender {
    pub tx: Sender<SessionRequest>,
    pub pipe: Arc<Mutex<FileDescriptor>>,
}

impl SessionSender {
    fn lock_pipe(&self) -> MutexGuard<'_, FileDescriptor> {
        self.pipe
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn post_send(&self) {
        let mut pipe = self.lock_pipe();
        let _ = pipe.write(b"x");
    }

    pub fn try_send(&self, event: SessionRequest) -> anyhow::Result<()> {
        self.tx.try_send(event)?;
        self.post_send();
        Ok(())
    }

    pub async fn send(&self, event: SessionRequest) -> anyhow::Result<()> {
        self.tx.send(event).await?;
        self.post_send();
        Ok(())
    }
}

#[derive(thiserror::Error, Debug)]
#[error("SSH session is dead")]
pub struct DeadSession;

#[derive(Debug)]
pub(crate) enum SessionRequest {
    NewPty(NewPty, Sender<anyhow::Result<(SshPty, SshChildProcess)>>),
    ResizePty(ResizePty, Option<Sender<anyhow::Result<()>>>),
    Exec(Exec, Sender<anyhow::Result<ExecResult>>),
    Sftp(SftpRequest),
    SignalChannel(SignalChannel),
    SessionDropped,
}

#[derive(Debug)]
pub(crate) struct SignalChannel {
    pub channel: ChannelId,
    pub signame: &'static str,
}

#[derive(Debug)]
pub(crate) struct Exec {
    pub command_line: String,
    pub env: Option<HashMap<String, String>>,
}

#[derive(Clone)]
pub struct Session {
    tx: SessionSender,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.tx.try_send(SessionRequest::SessionDropped).ok();
        log::trace!("Drop Session");
    }
}

impl Session {
    pub fn connect(config: ConfigMap) -> anyhow::Result<(Self, Receiver<SessionEvent>)> {
        let (tx_event, rx_event) = bounded(8);
        let (tx_req, rx_req) = bounded(8);
        let (mut sender_write, mut sender_read) = socketpair()?;
        sender_write.set_non_blocking(true)?;
        sender_read.set_non_blocking(true)?;

        let session_sender = SessionSender {
            tx: tx_req,
            pipe: Arc::new(Mutex::new(sender_write)),
        };

        let keep_alive = config.get("serveraliveinterval").and_then(|value| {
            let seconds: u64 = value.parse().ok()?;
            if seconds == 0 {
                None
            } else {
                Some(Duration::from_secs(seconds))
            }
        });

        let now = Instant::now();

        let mut inner = SessionInner {
            config,
            tx_event,
            rx_req,
            channels: HashMap::new(),
            files: HashMap::new(),
            dirs: HashMap::new(),
            next_channel_id: 1,
            next_file_id: 1,
            sender_read,
            session_was_dropped: false,
            shown_accept_env_error: false,
            last_keep_alive: now,
            keep_alive,
        };
        std::thread::Builder::new()
            .name("ssh-session".to_string())
            .spawn(move || inner.run())
            .context("spawn SSH session runtime thread")?;
        Ok((Self { tx: session_sender }, rx_event))
    }

    pub async fn request_pty(
        &self,
        term: &str,
        size: PtySize,
        command_line: Option<&str>,
        env: Option<HashMap<String, String>>,
    ) -> anyhow::Result<(SshPty, SshChildProcess)> {
        self.request_pty_impl(term, size, command_line, env, None)
            .await
    }

    /// Request a PTY whose remote program can be cancelled during authentication
    /// or channel setup. Use a fresh token for each request. If dispatch has
    /// already won the cancellation gate, keep awaiting this call and kill the
    /// returned child; cancellation cannot undo an exec already sent remotely.
    pub async fn request_pty_with_cancellation(
        &self,
        term: &str,
        size: PtySize,
        command_line: Option<&str>,
        env: Option<HashMap<String, String>>,
        cancellation: SshPtyCancellation,
    ) -> anyhow::Result<(SshPty, SshChildProcess)> {
        self.request_pty_impl(term, size, command_line, env, Some(cancellation))
            .await
    }

    async fn request_pty_impl(
        &self,
        term: &str,
        size: PtySize,
        command_line: Option<&str>,
        env: Option<HashMap<String, String>>,
        cancellation: Option<SshPtyCancellation>,
    ) -> anyhow::Result<(SshPty, SshChildProcess)> {
        if cancellation
            .as_ref()
            .is_some_and(SshPtyCancellation::is_cancelled)
        {
            anyhow::bail!("SSH PTY spawn was cancelled before it was queued");
        }
        let (reply, rx) = bounded(1);
        self.tx
            .send(SessionRequest::NewPty(
                NewPty {
                    term: term.to_string(),
                    size,
                    command_line: command_line.map(|s| s.to_string()),
                    env,
                    cancellation,
                },
                reply,
            ))
            .await
            .map_err(|_| DeadSession)?;
        let (mut ssh_pty, mut child) = rx.recv().await??;
        ssh_pty.tx.replace(self.tx.clone());
        child.tx.replace(self.tx.clone());
        Ok((ssh_pty, child))
    }

    pub async fn exec(
        &self,
        command_line: &str,
        env: Option<HashMap<String, String>>,
    ) -> anyhow::Result<ExecResult> {
        let (reply, rx) = bounded(1);
        self.tx
            .send(SessionRequest::Exec(
                Exec {
                    command_line: command_line.to_string(),
                    env,
                },
                reply,
            ))
            .await
            .map_err(|_| DeadSession)?;
        let mut exec = rx.recv().await??;
        exec.child.tx.replace(self.tx.clone());
        Ok(exec)
    }

    /// Creates a new reference to the sftp channel for filesystem operations
    ///
    /// ### Note
    ///
    /// This does not actually initialize the sftp subsystem and only provides
    /// a reference to a means to perform sftp operations. Upon requesting the
    /// first sftp operation, the sftp subsystem will be initialized.
    pub fn sftp(&self) -> Sftp {
        Sftp {
            tx: self.tx.clone(),
        }
    }
}

#[derive(Debug)]
pub struct ExecResult {
    pub stdin: FileDescriptor,
    pub stdout: FileDescriptor,
    pub stderr: FileDescriptor,
    pub child: SshChildProcess,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn test_session_sender() -> (SessionSender, Receiver<SessionRequest>, FileDescriptor) {
        let (tx, rx) = bounded(1);
        let (writer, reader) = socketpair().expect("socketpair failed");
        (
            SessionSender {
                tx,
                pipe: Arc::new(Mutex::new(writer)),
            },
            rx,
            reader,
        )
    }

    fn assert_pipe_wakeup(mut reader: FileDescriptor) {
        let mut wake = [0u8; 1];
        reader
            .read_exact(&mut wake)
            .expect("failed to read wake byte");
        assert_eq!(wake, [b'x']);
    }

    #[test]
    fn cancelled_pty_is_rejected_before_queueing() {
        let (sender, requests, _reader) = test_session_sender();
        let session = Session { tx: sender };
        let cancellation = SshPtyCancellation::default();
        assert!(cancellation.cancel());

        let error = crate::runtime::block_on(session.request_pty_with_cancellation(
            "xterm",
            PtySize::default(),
            Some("must-not-run"),
            None,
            cancellation,
        ))
        .unwrap_err();

        assert!(error.to_string().contains("cancelled"));
        assert!(matches!(
            requests.try_recv(),
            Err(crate::runtime::channel::TryRecvError::Empty)
        ));
    }

    #[test]
    fn queued_pty_retains_the_callers_cancellation_token() {
        let (sender, requests, _reader) = test_session_sender();
        let session = Session { tx: sender };
        let cancellation = SshPtyCancellation::default();
        let closing_pane = cancellation.clone();
        let worker = std::thread::spawn(move || {
            let request = crate::runtime::block_on(requests.recv()).unwrap();
            match request {
                SessionRequest::NewPty(pty, reply) => {
                    assert_eq!(pty.command_line.as_deref(), Some("queued-command"));
                    let queued = pty.cancellation.expect("spawn must retain cancellation");
                    assert!(!queued.is_cancelled());
                    assert!(closing_pane.cancel());
                    assert!(queued.is_cancelled());
                    reply
                        .try_send(Err(anyhow::anyhow!("cancelled queued request")))
                        .unwrap();
                }
                other => panic!("unexpected SSH request: {:?}", other),
            }
        });

        let error = crate::runtime::block_on(session.request_pty_with_cancellation(
            "xterm",
            PtySize::default(),
            Some("queued-command"),
            None,
            cancellation.clone(),
        ))
        .unwrap_err();

        worker.join().unwrap();
        assert!(cancellation.is_cancelled());
        assert!(error.to_string().contains("cancelled queued request"));
    }

    #[test]
    fn dead_session_display() {
        let err = DeadSession;
        assert_eq!(format!("{}", err), "SSH session is dead");
    }

    #[test]
    fn dead_session_debug() {
        let err = DeadSession;
        let dbg = format!("{:?}", err);
        assert!(dbg.contains("DeadSession"));
    }

    #[test]
    fn dead_session_is_error() {
        let err = DeadSession;
        let error: &dyn std::error::Error = &err;
        assert_eq!(error.to_string(), "SSH session is dead");
    }

    #[test]
    fn session_event_banner_debug() {
        let event = SessionEvent::Banner(Some("Welcome".to_string()));
        let dbg = format!("{:?}", event);
        assert!(dbg.contains("Banner"));
        assert!(dbg.contains("Welcome"));
    }

    #[test]
    fn session_event_banner_none() {
        let event = SessionEvent::Banner(None);
        let dbg = format!("{:?}", event);
        assert!(dbg.contains("Banner"));
        assert!(dbg.contains("None"));
    }

    #[test]
    fn session_event_error() {
        let event = SessionEvent::Error("connection failed".to_string());
        let dbg = format!("{:?}", event);
        assert!(dbg.contains("Error"));
        assert!(dbg.contains("connection failed"));
    }

    #[test]
    fn session_event_authenticated() {
        let event = SessionEvent::Authenticated;
        let dbg = format!("{:?}", event);
        assert!(dbg.contains("Authenticated"));
    }

    #[test]
    fn dead_session_source_is_none() {
        let err = DeadSession;
        let error: &dyn std::error::Error = &err;
        assert!(error.source().is_none());
    }

    #[test]
    fn session_event_host_verify_debug() {
        let (tx, _rx) = bounded(1);
        let event = SessionEvent::HostVerify(HostVerificationEvent {
            message: "Trust this host?".to_string(),
            reply: tx,
        });
        let dbg = format!("{:?}", event);
        assert!(dbg.contains("HostVerify"));
    }

    #[test]
    fn session_event_authenticate_debug() {
        let (tx, _rx) = bounded(1);
        let event = SessionEvent::Authenticate(AuthenticationEvent {
            username: "testuser".to_string(),
            instructions: "".to_string(),
            prompts: vec![],
            reply: tx,
        });
        let dbg = format!("{:?}", event);
        assert!(dbg.contains("Authenticate"));
        assert!(dbg.contains("testuser"));
    }

    #[test]
    fn session_event_host_verification_failed_debug() {
        let event = SessionEvent::HostVerificationFailed(HostVerificationFailed {
            remote_address: "10.0.0.1:22".to_string(),
            key: "SHA256:test".to_string(),
            file: None,
        });
        let dbg = format!("{:?}", event);
        assert!(dbg.contains("HostVerificationFailed"));
        assert!(dbg.contains("10.0.0.1:22"));
    }

    #[test]
    fn exec_debug() {
        let exec = Exec {
            command_line: "ls -la".to_string(),
            env: None,
        };
        let dbg = format!("{:?}", exec);
        assert!(dbg.contains("Exec"));
        assert!(dbg.contains("ls -la"));
    }

    #[test]
    fn signal_channel_debug() {
        let sig = SignalChannel {
            channel: 1,
            signame: "TERM",
        };
        let dbg = format!("{:?}", sig);
        assert!(dbg.contains("SignalChannel"));
        assert!(dbg.contains("TERM"));
    }

    #[test]
    fn session_sender_send_enqueues_request_and_wakes_pipe() {
        let (sender, rx, reader) = test_session_sender();

        crate::runtime::block_on(async {
            sender
                .send(SessionRequest::SessionDropped)
                .await
                .expect("send failed");
        });

        assert!(matches!(rx.try_recv(), Ok(SessionRequest::SessionDropped)));
        assert_pipe_wakeup(reader);
    }

    #[test]
    fn dropping_session_enqueues_session_dropped_and_wakes_pipe() {
        let (sender, rx, reader) = test_session_sender();

        let session = Session { tx: sender };
        drop(session);

        assert!(matches!(rx.try_recv(), Ok(SessionRequest::SessionDropped)));
        assert_pipe_wakeup(reader);
    }
}
