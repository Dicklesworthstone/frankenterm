//! Exact-lifetime watcher observations. This protocol grants no mutation authority.

use super::{IpcClient, IpcHandlerContext, IpcRequest, IpcResponse, UserVarError};
use crate::ingest::PaneEntry;
use crate::storage::agent_activity::{MAX_ACTIVITY_TARGETS, PaneActivityScope};
use crate::wezterm::MuxPaneRegistration;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const MAX_NATIVE_ACTIVITY_TARGETS: usize = MAX_ACTIVITY_TARGETS;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativePaneActivityTarget {
    pub pane_id: u64,
    pub session_incarnation: [u8; 16],
    pub pane_registration: [u8; 16],
}

impl NativePaneActivityTarget {
    fn matches(&self, entry: &PaneEntry) -> bool {
        let registration =
            MuxPaneRegistration::new(self.session_incarnation, self.pane_registration);
        registration.is_some()
            && entry.info.pane_id == self.pane_id
            && entry.lifecycle_identity.native_registration == registration
            && entry.should_observe()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativePaneActivity {
    pub target: NativePaneActivityTarget,
    /// Independent capture generation from the watcher, not a numeric pane ID.
    pub capture_uuid: String,
    pub first_seen_at: i64,
    pub last_output_at: Option<i64>,
    pub last_input_at: Option<i64>,
    pub detected_agent_type: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativePaneActivitySnapshot {
    pub sampled_at_ms: u64,
    /// Missing targets have no usable current observation; never retain an old row.
    pub panes: Vec<NativePaneActivity>,
}

fn valid_targets(targets: &[NativePaneActivityTarget]) -> bool {
    let mut ids = HashSet::with_capacity(targets.len().min(MAX_NATIVE_ACTIVITY_TARGETS));
    targets.len() <= MAX_NATIVE_ACTIVITY_TARGETS
        && targets.iter().all(|target| {
            i64::try_from(target.pane_id).is_ok()
                && MuxPaneRegistration::new(target.session_incarnation, target.pane_registration)
                    .is_some()
                && ids.insert(target.pane_id)
        })
}

fn still_current(
    target: &NativePaneActivityTarget,
    scope: &PaneActivityScope,
    entry: &PaneEntry,
) -> bool {
    target.matches(entry)
        && entry.pane_uuid == scope.capture_uuid
        && entry.first_seen_at == scope.first_seen_at
}

pub(super) async fn handle_native_activity(
    cx: &crate::cx::Cx,
    targets: Vec<NativePaneActivityTarget>,
    ctx: &IpcHandlerContext,
) -> IpcResponse {
    if !valid_targets(&targets) {
        return IpcResponse::error_with_code(
            "ipc.native_activity.invalid_targets",
            "Activity requests require at most 128 unique, non-nil native registrations",
            None,
        );
    }
    let (Some(registry_lock), Some(storage)) = (&ctx.registry, &ctx.event_storage) else {
        return IpcResponse::error_with_code(
            "ipc.native_activity.unavailable",
            "The watcher registry and capture store are required for activity observations",
            None,
        );
    };
    let accepted = {
        let registry = match registry_lock.read_with_cx(cx).await {
            Ok(registry) => registry,
            Err(error) => return super::registry_lock_error_response(error),
        };
        targets
            .into_iter()
            .filter_map(|target| {
                let entry = registry.get_entry(target.pane_id)?;
                target.matches(entry).then(|| {
                    let scope = PaneActivityScope {
                        pane_id: target.pane_id,
                        capture_uuid: entry.pane_uuid.clone(),
                        first_seen_at: entry.first_seen_at,
                    };
                    (target, scope)
                })
            })
            .collect::<Vec<_>>()
    };
    let scopes = accepted
        .iter()
        .map(|(_, scope)| scope.clone())
        .collect::<Vec<_>>();
    let mut activity = match storage
        .pane_agent_activity_scoped_with_cx(cx, &scopes)
        .await
    {
        Ok(activity) => activity,
        Err(error) => {
            return IpcResponse::error_with_code(
                "ipc.native_activity.read_failed",
                format!("Activity snapshot failed: {error}"),
                None,
            );
        }
    };
    // The store await may span retirement, ID reuse, reconnect, or observation
    // revocation. Recheck the complete registry authority before publishing.
    let registry = match registry_lock.read_with_cx(cx).await {
        Ok(registry) => registry,
        Err(error) => return super::registry_lock_error_response(error),
    };
    let panes = accepted
        .into_iter()
        .filter_map(|(target, scope)| {
            let entry = registry.get_entry(target.pane_id)?;
            if !still_current(&target, &scope, entry) {
                return None;
            }
            let evidence = activity.remove(&target.pane_id)?;
            Some(NativePaneActivity {
                target,
                capture_uuid: scope.capture_uuid,
                first_seen_at: scope.first_seen_at,
                last_output_at: evidence.last_output_at,
                last_input_at: evidence.last_input_at,
                detected_agent_type: evidence.detected_agent_type,
            })
        })
        .collect();
    let response = IpcResponse::ok();
    match serde_json::to_value(NativePaneActivitySnapshot {
        sampled_at_ms: response.now,
        panes,
    }) {
        Ok(data) => IpcResponse {
            data: Some(data),
            ..response
        },
        Err(error) => IpcResponse::error_with_code(
            "ipc.native_activity.encode_failed",
            format!("Activity snapshot encoding failed: {error}"),
            None,
        ),
    }
}

#[cfg(any(unix, windows))]
impl IpcClient {
    /// Read the watcher's bounded, identity-checked activity snapshot.
    pub async fn native_pane_activity_with_cx(
        &self,
        cx: &crate::cx::Cx,
        targets: Vec<NativePaneActivityTarget>,
    ) -> Result<IpcResponse, UserVarError> {
        self.send_request_with_cx(cx, IpcRequest::NativePaneActivity { targets })
            .await
    }
}

#[cfg(not(any(unix, windows)))]
impl IpcClient {
    /// Return the same unsupported-platform error as the other IPC methods.
    pub async fn native_pane_activity_with_cx(
        &self,
        _cx: &crate::cx::Cx,
        _targets: Vec<NativePaneActivityTarget>,
    ) -> Result<IpcResponse, UserVarError> {
        Err(Self::unsupported())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::PaneRegistry;
    use crate::wezterm::{PaneDiscoveryObservation, PaneInfo};

    fn observation(session: u8, registration: u8) -> PaneDiscoveryObservation {
        PaneDiscoveryObservation {
            pane: serde_json::from_value(serde_json::json!({
                "pane_id": 7, "tab_id": 1, "window_id": 1,
                "domain_id": 1, "domain_name": "local", "is_active": false, "is_zoomed": false
            }))
            .unwrap(),
            registration: MuxPaneRegistration::new([session; 16], [registration; 16]),
        }
    }

    fn target() -> NativePaneActivityTarget {
        NativePaneActivityTarget {
            pane_id: 7,
            session_incarnation: [1; 16],
            pane_registration: [2; 16],
        }
    }

    #[test]
    fn native_activity_is_read_scoped_bounded_and_unambiguous() {
        let target = target();
        assert_eq!(
            IpcRequest::NativePaneActivity {
                targets: vec![target.clone()]
            }
            .required_scope(),
            crate::config::IpcScope::Read
        );
        assert!(valid_targets(std::slice::from_ref(&target)));
        assert!(!valid_targets(&[target.clone(), target.clone()]));
        assert!(!valid_targets(&vec![
            target.clone();
            MAX_NATIVE_ACTIVITY_TARGETS + 1
        ]));
        assert!(!valid_targets(&[NativePaneActivityTarget {
            session_incarnation: [0; 16],
            ..target.clone()
        }]));
        assert!(!valid_targets(&[NativePaneActivityTarget {
            pane_registration: [0; 16],
            ..target
        }]));
    }

    #[test]
    fn activity_recheck_rejects_replacement_restart_and_capture_rebinding() {
        let mut registry = PaneRegistry::new();
        registry.discovery_tick_with_observations(vec![observation(1, 2)]);
        let entry = registry.get_entry(7).unwrap();
        let scope = PaneActivityScope {
            pane_id: 7,
            capture_uuid: entry.pane_uuid.clone(),
            first_seen_at: entry.first_seen_at,
        };
        assert!(still_current(&target(), &scope, entry));
        let mut changed = entry.clone();
        changed.first_seen_at += 1;
        assert!(!still_current(&target(), &scope, &changed));
        changed = entry.clone();
        changed.pane_uuid = "f".repeat(32);
        assert!(!still_current(&target(), &scope, &changed));
        for (session, registration) in [(1, 3), (4, 2)] {
            registry.discovery_tick_with_observations(vec![observation(session, registration)]);
            assert!(!still_current(
                &target(),
                &scope,
                registry.get_entry(7).unwrap()
            ));
        }
        let legacy: PaneInfo = observation(1, 2).pane;
        registry.discovery_tick(vec![legacy]);
        assert!(!still_current(
            &target(),
            &scope,
            registry.get_entry(7).unwrap()
        ));
    }
}
