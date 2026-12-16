//! Bounded watcher polling and fresh observations for exact GUI registrations.

use frankenterm_core::agent_pane_state::{
    AgentDetectionConfig, AgentPaneState, PaneActivityTimestamps,
};
use frankenterm_core::config::{IpcConfig, IpcScope};
use frankenterm_core::ipc::{
    IpcClient, IpcRuntimeLimits, MAX_NATIVE_ACTIVITY_TARGETS, NativePaneActivity,
    NativePaneActivitySnapshot, NativePaneActivityTarget,
};
use frankenterm_core::runtime_async::ShutdownSignal;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const REFRESH_INTERVAL: Duration = Duration::from_secs(1);
const MAX_OBSERVATION_AGE: Duration = Duration::from_secs(3);

fn wall_now_ms() -> Option<u64> {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_millis(),
    )
    .ok()
}

#[derive(Default)]
struct ObservedAgentStates {
    panes: HashMap<NativePaneActivityTarget, NativePaneActivity>,
    sampled_at_ms: u64,
    received_at: Option<Instant>,
}

impl ObservedAgentStates {
    fn clear(&mut self) -> bool {
        let changed = !self.panes.is_empty();
        self.panes.clear();
        self.received_at = None;
        changed
    }

    fn replace(
        &mut self,
        requested: &[NativePaneActivityTarget],
        snapshot: NativePaneActivitySnapshot,
        received_at: Instant,
    ) {
        self.clear();
        let requested = requested.iter().collect::<HashSet<_>>();
        if requested.len() > MAX_NATIVE_ACTIVITY_TARGETS || snapshot.panes.len() > requested.len() {
            return;
        }
        for pane in snapshot.panes {
            let valid_uuid = pane.capture_uuid.len() == 32
                && pane
                    .capture_uuid
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            let valid_times = u64::try_from(pane.first_seen_at).ok().is_some_and(|first| {
                first <= snapshot.sampled_at_ms
                    && [pane.last_output_at, pane.last_input_at]
                        .into_iter()
                        .flatten()
                        .all(|at| {
                            u64::try_from(at)
                                .ok()
                                .is_some_and(|at| at >= first && at <= snapshot.sampled_at_ms)
                        })
            });
            if !requested.contains(&pane.target)
                || !valid_uuid
                || !valid_times
                || self.panes.contains_key(&pane.target)
            {
                self.clear();
                return;
            }
            self.panes.insert(pane.target.clone(), pane);
        }
        self.sampled_at_ms = snapshot.sampled_at_ms;
        self.received_at = Some(received_at);
    }

    fn state_at(
        &self,
        target: &NativePaneActivityTarget,
        config: &AgentDetectionConfig,
        now: Instant,
        now_ms: u64,
    ) -> Option<AgentPaneState> {
        if !config.enabled
            || now.checked_duration_since(self.received_at?)? >= MAX_OBSERVATION_AGE
            || now_ms.checked_sub(self.sampled_at_ms)? >= MAX_OBSERVATION_AGE.as_millis() as u64
        {
            return None;
        }
        let pane = self.panes.get(target)?;
        if !matches!(
            pane.detected_agent_type.as_deref(),
            Some("codex" | "claude_code" | "gemini")
        ) || (pane.last_output_at.is_none() && pane.last_input_at.is_none())
        {
            return None;
        }
        Some(
            PaneActivityTimestamps {
                last_output_ms: pane
                    .last_output_at
                    .and_then(|at| u64::try_from(at).ok())
                    .unwrap_or(0),
                last_input_ms: pane
                    .last_input_at
                    .and_then(|at| u64::try_from(at).ok())
                    .unwrap_or(0),
                is_agent: true,
                flagged_stuck: false,
            }
            .classify(now_ms, config),
        )
    }
}

struct PendingActivity {
    targets: Vec<NativePaneActivityTarget>,
    response: mpsc::Receiver<(Result<NativePaneActivitySnapshot, String>, Instant)>,
    stop: Arc<ShutdownSignal>,
}

impl Drop for PendingActivity {
    fn drop(&mut self) {
        self.stop.request();
    }
}

/// At most one admitted socket request per window. Cancelling retains the
/// in-flight owner until it acknowledges completion, so repeated tab/config
/// changes cannot accumulate background work.
#[derive(Default)]
pub(crate) struct AgentActivityPoll {
    observed: ObservedAgentStates,
    pending: Option<PendingActivity>,
    last_attempt: Option<Instant>,
    published: HashMap<NativePaneActivityTarget, AgentPaneState>,
}

impl AgentActivityPoll {
    /// Publish only visible state changes. Successful polling alone must not
    /// turn a quiet window into a periodic repaint loop.
    pub(crate) fn refresh_and_publish(
        &mut self,
        targets: Vec<NativePaneActivityTarget>,
        config: &AgentDetectionConfig,
    ) -> bool {
        self.refresh(targets, config.enabled);
        self.publish_at(config, Instant::now(), wall_now_ms())
    }

    fn publish_at(
        &mut self,
        config: &AgentDetectionConfig,
        now: Instant,
        now_ms: Option<u64>,
    ) -> bool {
        let next = self
            .observed
            .panes
            .keys()
            .filter_map(|target| {
                self.observed
                    .state_at(target, config, now, now_ms?)
                    .map(|state| (target.clone(), state))
            })
            .collect();
        if self.published == next {
            false
        } else {
            self.published = next;
            true
        }
    }

    pub(crate) fn retire_pane(&mut self, pane_id: u64) {
        self.observed
            .panes
            .retain(|target, _| target.pane_id != pane_id);
        if let Some(pending) = &self.pending {
            if pending
                .targets
                .iter()
                .any(|target| target.pane_id == pane_id)
            {
                pending.stop.request();
            }
        }
    }

    pub(crate) fn state(
        &self,
        target: &NativePaneActivityTarget,
        config: &AgentDetectionConfig,
    ) -> Option<AgentPaneState> {
        self.observed
            .state_at(target, config, Instant::now(), wall_now_ms()?)
    }

    pub(crate) fn refresh(
        &mut self,
        mut targets: Vec<NativePaneActivityTarget>,
        enabled: bool,
    ) -> bool {
        targets.truncate(MAX_NATIVE_ACTIVITY_TARGETS);
        let mut changed = false;
        if self
            .observed
            .received_at
            .is_some_and(|received| received.elapsed() >= MAX_OBSERVATION_AGE)
            || wall_now_ms().is_none_or(|now| {
                now.checked_sub(self.observed.sampled_at_ms)
                    .is_none_or(|age| age >= MAX_OBSERVATION_AGE.as_millis() as u64)
            })
        {
            changed |= self.observed.clear();
        }
        if let Some(pending) = &self.pending {
            match pending.response.try_recv() {
                Ok((result, received_at)) => {
                    if enabled && !pending.stop.is_requested() && pending.targets == targets {
                        match result {
                            Ok(snapshot) => self.observed.replace(&targets, snapshot, received_at),
                            Err(_) => {
                                self.observed.clear();
                            }
                        }
                    } else {
                        self.observed.clear();
                    }
                    self.pending = None;
                    changed = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.pending = None;
                    changed |= self.observed.clear();
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        let old_len = self.observed.panes.len();
        self.observed
            .panes
            .retain(|target, _| enabled && targets.contains(target));
        changed |= old_len != self.observed.panes.len();
        if let Some(pending) = &self.pending {
            if !enabled || pending.targets != targets {
                pending.stop.request();
            }
            return changed;
        }
        let now = Instant::now();
        if !enabled
            || targets.is_empty()
            || self
                .last_attempt
                .is_some_and(|last| now.saturating_duration_since(last) < REFRESH_INTERVAL)
        {
            return changed;
        }
        self.last_attempt = Some(now);
        // Charge request, bounded response, decoder and runtime-owner overhead.
        let Ok(reservation) = promise::spawn::try_reserve_background_task(1024 * 1024) else {
            return changed;
        };
        let stop = Arc::new(ShutdownSignal::new());
        let task_stop = Arc::clone(&stop);
        let task_targets = targets.clone();
        let (sender, response) = mpsc::sync_channel(1);
        self.pending = Some(PendingActivity {
            targets,
            response,
            stop,
        });
        if reservation
            .spawn_io(async move {
                let result = fetch_snapshot(task_targets, task_stop).await;
                let _ = sender.send((result, Instant::now()));
            })
            .is_err()
        {
            self.pending = None;
            changed |= self.observed.clear();
        }
        changed
    }
}

/// Match the CLI's credential selection for this workspace, requiring only the
/// read scope. Never try credentials or socket paths from another workspace.
fn select_activity_token<'a>(
    ipc: &'a IpcConfig,
    environment_token: Option<&'a str>,
    now_ms: u64,
) -> Result<Option<&'a str>, &'static str> {
    if !ipc.enabled {
        return Err("watcher IPC is disabled by configuration");
    }
    let environment_token = environment_token.filter(|token| !token.is_empty());
    if ipc.tokens.is_empty() {
        return Ok(environment_token);
    }
    let allowed = |token: &&frankenterm_core::config::IpcAuthToken| {
        !token.token.is_empty()
            && token
                .expires_at_ms
                .is_none_or(|expires_at| now_ms < expires_at)
            && (token.scopes.is_empty()
                || token
                    .scopes
                    .iter()
                    .any(|scope| scope.allows(IpcScope::Read)))
    };
    if let Some(presented) = environment_token
        && ipc
            .tokens
            .iter()
            .filter(allowed)
            .any(|token| token.token == presented)
    {
        return Ok(Some(presented));
    }
    ipc.tokens
        .iter()
        .find(allowed)
        .map(|token| Some(token.token.as_str()))
        .ok_or("no current IPC credential authorizes activity reads")
}

async fn fetch_snapshot(
    targets: Vec<NativePaneActivityTarget>,
    stop: Arc<ShutdownSignal>,
) -> Result<NativePaneActivitySnapshot, String> {
    let config = frankenterm_core::config::Config::load().map_err(|error| error.to_string())?;
    let layout = config
        .workspace_layout(None)
        .map_err(|error| error.to_string())?;
    let environment_token = std::env::var("FT_IPC_TOKEN").ok();
    let token = select_activity_token(
        &config.ipc,
        environment_token.as_deref(),
        wall_now_ms().ok_or("activity clock unavailable")?,
    )?;
    let mut client = IpcClient::new(layout.ipc_socket_path)
        .try_with_runtime_limits(IpcRuntimeLimits {
            max_message_size: 128 * 1024,
            max_concurrent_connections: 1,
            initial_request_timeout_ms: 2000,
            io_timeout_ms: 2000,
        })
        .map_err(|error| error.to_string())?;
    client.set_token(token.map(str::to_owned));
    // Use the managed task's reactor capability. A fresh request context does
    // not inherit the scheduler's I/O driver. This read-only request can safely
    // relinquish its socket on stop.
    let cx =
        frankenterm_core::cx::Cx::current().ok_or("activity I/O runtime context unavailable")?;
    let response = frankenterm_core::select! {
        _ = stop.wait(&cx) => return Err("activity request cancelled".into()),
        response = client.native_pane_activity_with_cx(&cx, targets) => response,
    }
    .map_err(|error| error.to_string())?;
    if !response.ok {
        return Err(response
            .error_code
            .unwrap_or_else(|| "activity unavailable".into()));
    }
    serde_json::from_value(response.data.ok_or("missing activity snapshot")?)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticated_activity_uses_current_workspace_read_credentials() {
        use frankenterm_core::config::IpcAuthToken;

        let mut ipc = IpcConfig::default();
        assert_eq!(select_activity_token(&ipc, None, 100), Ok(None));
        assert_eq!(
            select_activity_token(&ipc, Some("environment"), 100),
            Ok(Some("environment"))
        );
        ipc.tokens = vec![
            IpcAuthToken {
                token: "expired-test-credential".into(),
                scopes: vec![IpcScope::Read],
                expires_at_ms: Some(100),
                visibility_scope: None,
            },
            IpcAuthToken {
                token: "configured-test-credential".into(),
                scopes: vec![IpcScope::Read],
                expires_at_ms: Some(200),
                visibility_scope: None,
            },
            IpcAuthToken {
                token: "environment-test-credential".into(),
                scopes: vec![IpcScope::All],
                expires_at_ms: None,
                visibility_scope: None,
            },
        ];
        for presented in [None, Some("unknown"), Some("expired-test-credential")] {
            assert_eq!(
                select_activity_token(&ipc, presented, 100),
                Ok(Some("configured-test-credential"))
            );
        }
        assert_eq!(
            select_activity_token(&ipc, Some("environment-test-credential"), 100),
            Ok(Some("environment-test-credential"))
        );
        ipc.tokens.truncate(2);
        assert!(select_activity_token(&ipc, None, 200).is_err());
        ipc.tokens[1].expires_at_ms = None;
        ipc.tokens[1].scopes.clear();
        assert_eq!(
            select_activity_token(&ipc, None, 200),
            Ok(Some("configured-test-credential"))
        );
        ipc.enabled = false;
        assert!(select_activity_token(&ipc, None, 200).is_err());
    }

    fn target() -> NativePaneActivityTarget {
        NativePaneActivityTarget {
            pane_id: 7,
            session_incarnation: [1; 16],
            pane_registration: [2; 16],
        }
    }

    fn snapshot() -> NativePaneActivitySnapshot {
        NativePaneActivitySnapshot {
            sampled_at_ms: 100_000,
            panes: vec![NativePaneActivity {
                target: target(),
                capture_uuid: "a".repeat(32),
                first_seen_at: 10,
                last_output_at: Some(99_000),
                last_input_at: None,
                detected_agent_type: Some("codex".into()),
            }],
        }
    }

    #[test]
    fn state_requires_exact_registration_and_both_fresh_clocks() {
        let now = Instant::now();
        let mut states = ObservedAgentStates::default();
        states.replace(&[target()], snapshot(), now);
        let config = AgentDetectionConfig::default();
        assert_eq!(
            states.state_at(&target(), &config, now, 100_000),
            Some(AgentPaneState::Active)
        );
        for replacement in [
            NativePaneActivityTarget {
                session_incarnation: [3; 16],
                ..target()
            },
            NativePaneActivityTarget {
                pane_registration: [3; 16],
                ..target()
            },
        ] {
            assert_eq!(states.state_at(&replacement, &config, now, 100_000), None);
        }
        assert_eq!(
            states.state_at(&target(), &config, now + MAX_OBSERVATION_AGE, 100_000),
            None
        );
        assert_eq!(states.state_at(&target(), &config, now, 103_000), None);
        assert_eq!(states.state_at(&target(), &config, now, 99_999), None);
    }

    #[test]
    fn stale_unknown_and_malformed_responses_never_preserve_old_state() {
        let now = Instant::now();
        let config = AgentDetectionConfig::default();
        let mut states = ObservedAgentStates::default();
        for corrupt in 0..5 {
            states.replace(&[target()], snapshot(), now);
            let mut bad = snapshot();
            match corrupt {
                0 => bad.panes.push(bad.panes[0].clone()),
                1 => bad.panes[0].target.pane_id = 8,
                2 => bad.panes[0].last_output_at = Some(100_001),
                3 => bad.panes[0].detected_agent_type = Some("unknown".into()),
                _ => bad.panes.clear(),
            }
            states.replace(&[target()], bad, now);
            assert_eq!(states.state_at(&target(), &config, now, 100_000), None);
        }
    }

    #[test]
    fn classification_uses_the_canonical_thresholds() {
        let now = Instant::now();
        let mut states = ObservedAgentStates::default();
        let mut sample = snapshot();
        sample.panes[0].last_output_at = Some(20_000);
        states.replace(&[target()], sample, now);
        let config = AgentDetectionConfig::default();
        assert_eq!(
            states.state_at(&target(), &config, now, 100_000),
            Some(AgentPaneState::Idle)
        );
        let disabled = AgentDetectionConfig {
            enabled: false,
            ..config
        };
        assert_eq!(states.state_at(&target(), &disabled, now, 100_000), None);
    }

    #[test]
    fn cancelled_poll_retains_ownership_until_worker_settles() {
        let (send, response) = mpsc::sync_channel(1);
        let stop = Arc::new(ShutdownSignal::new());
        let mut poll = AgentActivityPoll {
            pending: Some(PendingActivity {
                targets: vec![target()],
                response,
                stop: Arc::clone(&stop),
            }),
            ..AgentActivityPoll::default()
        };
        poll.refresh(vec![], false);
        assert!(stop.is_requested());
        assert!(poll.pending.is_some());
        send.send((Ok(snapshot()), Instant::now())).unwrap();
        poll.refresh(vec![], false);
        assert!(poll.pending.is_none());
        assert!(poll.observed.panes.is_empty());
    }

    #[test]
    fn unchanged_samples_do_not_repaint_quiet_windows() {
        let now = Instant::now();
        let config = AgentDetectionConfig::default();
        let mut poll = AgentActivityPoll::default();
        poll.observed.replace(&[target()], snapshot(), now);
        assert!(poll.publish_at(&config, now, Some(100_000)));
        let mut next = snapshot();
        next.sampled_at_ms += 1000;
        poll.observed
            .replace(&[target()], next, now + Duration::from_secs(1));
        assert!(!poll.publish_at(&config, now + Duration::from_secs(1), Some(101_000)));
        assert!(poll.publish_at(&config, now + Duration::from_secs(4), Some(104_000)));
        assert!(!poll.publish_at(&config, now + Duration::from_secs(5), Some(105_000)));
    }
}
