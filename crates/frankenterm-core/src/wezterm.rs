//! WezTerm CLI client wrapper
//!
//! Provides a type-safe interface to WezTerm's CLI commands.
//!
//! ## JSON Model Design
//!
//! WezTerm's CLI output can vary between versions. We design for robustness:
//! - All non-ID fields are optional with sane defaults
//! - Unknown fields are ignored via `#[serde(flatten)]` with `Value`
//! - Domain inference falls back to `local` if not explicitly provided

// WezTerm mux futures are inherently large due to deep async call chains.
#![allow(clippy::large_futures)]

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Result;
use crate::circuit_breaker::{
    CircuitBreaker, CircuitBreakerConfig, CircuitBreakerStatus, CircuitStateKind,
    TransportCircuitKey, TransportCircuitKind, get_or_register_transport_circuit,
};
use crate::error::{
    MuxEffectCertainty, MuxObjectIdentity, MuxObjectKind, MuxOperation, MuxRejection,
    MuxRejectionCode, MuxRetryAuthority, WeztermError,
};
use crate::runtime_async::RuntimeTime;
#[cfg(test)]
use crate::runtime_async::sleep;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

// =============================================================================
// br-ft-wd0fc: wezterm Mutex poison-recovery observability counter
// =============================================================================
//
// Pre-fix the 2 production lock-sites (CLI socket-path cache)
// already used `.unwrap_or_else(record_poison_and_recover)`
// for fail-soft poison recovery — correct but invisible. Same defect
// class as ft-ky7nf / ft-l65jg / ft-rln0q.
static WEZTERM_LOCK_POISONED_COUNT: AtomicU64 = AtomicU64::new(0);

/// Read the current count of recovered wezterm-module Mutex-poison
/// events. Non-zero values mean a prior thread panicked while
/// holding a wezterm internal lock; the module continued
/// (fail-soft) after recovering.
#[must_use]
pub fn wezterm_lock_poisoned_count() -> u64 {
    WEZTERM_LOCK_POISONED_COUNT.load(Ordering::Relaxed)
}

/// Test-only reset of the counter so tests don't observe
/// cross-test pollution.
#[cfg(test)]
pub fn reset_wezterm_lock_poisoned_count_for_test() {
    WEZTERM_LOCK_POISONED_COUNT.store(0, Ordering::Relaxed);
}

/// Recover a poisoned guard via [`std::sync::PoisonError::into_inner`]
/// and bump the `WEZTERM_LOCK_POISONED_COUNT` observability counter
/// on recovery. [ft-wd0fc]
fn record_poison_and_recover<T>(poison: std::sync::PoisonError<T>) -> T {
    saturating_increment_u64(&WEZTERM_LOCK_POISONED_COUNT);
    poison.into_inner()
}

fn saturating_increment_u64(counter: &AtomicU64) -> u64 {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        let next = current.saturating_add(1);
        match counter.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return current,
            Err(actual) => current = actual,
        }
    }
}

/// Boxed future for WezTerm interface operations.
pub type WeztermFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// Shared handle to a mux interface implementation.
///
/// Renamed from `WeztermHandle` per ft-zoxxq.1; the old name remains as
/// a backward-compatibility alias below so external callers continue to
/// resolve through `crate::wezterm::WeztermHandle` until the swarm-wide
/// rename sweep lands.
pub type MuxHandle = Arc<dyn MuxInterface>;

/// Backward-compatibility alias for the pre-ft-zoxxq.1 type name. Existing
/// imports of `WeztermHandle` keep working; new code should reach for
/// [`MuxHandle`].
pub type WeztermHandle = MuxHandle;

/// Native identity of one registered pane in one mux session.
///
/// Numeric pane IDs can be reused after a pane closes or a mux restarts. A
/// durable operation must compare all three components before attributing
/// new observations to the pane on which it originally acted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MuxPaneIdentity {
    pub session_incarnation: [u8; 16],
    pub durable_pane_id: [u8; 16],
    pub pane_registration: [u8; 16],
}

impl MuxPaneIdentity {
    /// Whether every component carries an authoritative, non-nil identity.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.session_incarnation != [0; 16]
            && self.durable_pane_id != [0; 16]
            && self.pane_registration != [0; 16]
    }

    /// Project the live registration without inventing a durable pane UUID
    /// for observation surfaces that do not carry one.
    #[must_use]
    pub fn registration(&self) -> Option<MuxPaneRegistration> {
        self.is_valid().then_some(MuxPaneRegistration {
            session_incarnation: self.session_incarnation,
            pane_registration: self.pane_registration,
        })
    }
}

/// Exact live membership observed in a coherent native mux listing.
///
/// This is sufficient to invalidate capture after a mux restart or same-ID
/// replacement. It is not a durable pane identity or mutation capability.
/// The fields are private so reserved nil identities cannot be constructed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MuxPaneRegistration {
    session_incarnation: [u8; 16],
    pane_registration: [u8; 16],
}

impl MuxPaneRegistration {
    #[must_use]
    pub fn new(session_incarnation: [u8; 16], pane_registration: [u8; 16]) -> Option<Self> {
        (session_incarnation != [0; 16] && pane_registration != [0; 16]).then_some(Self {
            session_incarnation,
            pane_registration,
        })
    }
}

/// Pane metadata and its native registration from the same observation.
///
/// Legacy and CLI observations have no native registration. In particular,
/// arbitrary JSON fields in `PaneInfo::extra` cannot mint this authority.
#[derive(Debug, Clone)]
pub struct PaneDiscoveryObservation {
    pub pane: PaneInfo,
    pub registration: Option<MuxPaneRegistration>,
}

impl From<PaneInfo> for PaneDiscoveryObservation {
    fn from(pane: PaneInfo) -> Self {
        Self {
            pane,
            registration: None,
        }
    }
}

#[cfg(all(feature = "vendored", unix))]
impl From<codec::PaneIdentityV1> for MuxPaneIdentity {
    fn from(identity: codec::PaneIdentityV1) -> Self {
        Self {
            session_incarnation: identity.session_incarnation.as_bytes(),
            durable_pane_id: identity.durable_pane_id,
            pane_registration: identity.pane_registration.as_bytes(),
        }
    }
}

/// Semantic type for a contiguous OSC 133 terminal zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MuxSemanticZoneKind {
    Prompt,
    Input,
    Output,
}

/// A contiguous terminal region carrying one OSC 133 semantic type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MuxSemanticZone {
    pub start_y: isize,
    pub start_x: usize,
    pub end_y: isize,
    pub end_x: usize,
    pub semantic_type: MuxSemanticZoneKind,
    pub text: String,
}

#[cfg(all(feature = "vendored", unix))]
impl From<(frankenterm_term::SemanticZone, String)> for MuxSemanticZone {
    fn from((zone, text): (frankenterm_term::SemanticZone, String)) -> Self {
        let semantic_type = match zone.semantic_type {
            frankenterm_cell::SemanticType::Prompt => MuxSemanticZoneKind::Prompt,
            frankenterm_cell::SemanticType::Input => MuxSemanticZoneKind::Input,
            frankenterm_cell::SemanticType::Output => MuxSemanticZoneKind::Output,
        };
        Self {
            start_y: zone.start_y,
            start_x: zone.start_x,
            end_y: zone.end_y,
            end_x: zone.end_x,
            semantic_type,
            text,
        }
    }
}

/// Live semantic-zone snapshot for a mux pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MuxSemanticSnapshot {
    pub zones: Vec<MuxSemanticZone>,
    pub last_exit_code: Option<i32>,
}

/// Result of reading text from a pane, optionally bounded by a tail limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MuxPaneText {
    pub text: String,
    pub original_lines: usize,
    pub original_bytes: Option<usize>,
    pub truncated: bool,
}

impl MuxPaneText {
    /// Bound a full pane read to its last `tail` rows of content. Blank
    /// screen rows below the last output are padding, not content, so they
    /// are dropped before counting (a fresh tall pane that printed one line
    /// must not tail to blank rows).
    fn from_full_text(full_text: String, tail: Option<usize>) -> Self {
        let original_lines = full_text.lines().count();
        let original_bytes = Some(full_text.len());
        let lines: Vec<&str> = full_text.lines().collect();
        let content = lines
            .iter()
            .rposition(|line| !line.trim().is_empty())
            .map_or(0, |last| last + 1);
        match tail {
            Some(n) if n > 0 && n < content => Self {
                text: lines[content - n..content].join("\n"),
                original_lines,
                original_bytes,
                truncated: true,
            },
            _ => Self {
                text: full_text,
                original_lines,
                original_bytes,
                truncated: false,
            },
        }
    }
}

/// Abstraction layer over an in-process mux session — the API the
/// recorder, workflows, and policy layers use to drive panes/tabs/windows
/// regardless of which concrete client (`WeztermClient`, mocks, sharded
/// dispatchers) implements it.
///
/// Renamed from `WeztermInterface` per ft-zoxxq.1. The old name is
/// re-exported below as a deprecation-free alias so existing
/// `impl WeztermInterface for X` blocks and `use crate::wezterm::WeztermInterface`
/// imports keep compiling. Aliasing — rather than the more invasive
/// 192-call-site stance-(a) trait extraction — is the path the
/// docs/proposals/ft-zoxxq-mux-boundary-truth.md proposal recommends.
pub trait MuxInterface: Send + Sync {
    /// List all panes across all windows and tabs.
    fn list_panes(&self) -> WeztermFuture<'_, Vec<PaneInfo>>;

    /// List all panes bound to the caller's asupersync capability
    /// context (ft-xbnl0.2.3 Cx-first trait extension).
    ///
    /// Default implementation delegates to [`list_panes`](Self::list_panes),
    /// which uses ambient Cx. Concrete implementations that have a
    /// Cx-aware path (e.g. `WeztermClient::list_panes_with_cx` routing
    /// through `MuxPool::list_panes_with_cx`) SHOULD override this
    /// method to propagate caller Cx through to the underlying
    /// cancellable operation.
    ///
    /// The `cx` parameter is `&'a crate::cx::Cx` where `'a` matches the
    /// returned future's lifetime, allowing overrides to thread the
    /// caller's Cx into async operations held by the future.
    fn list_panes_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
    ) -> WeztermFuture<'a, Vec<PaneInfo>> {
        self.list_panes()
    }

    /// Discover panes while retaining any exact native registration evidence.
    ///
    /// The default deliberately marks legacy observations unidentified. A
    /// native implementation must take metadata and registration from the
    /// same coherent listing, never join independent per-pane identity reads.
    fn discover_panes_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
    ) -> WeztermFuture<'a, Vec<PaneDiscoveryObservation>> {
        Box::pin(async move {
            self.list_panes_with_cx(cx).await.map(|panes| {
                panes
                    .into_iter()
                    .map(PaneDiscoveryObservation::from)
                    .collect()
            })
        })
    }

    /// Fill `domain_id`/`domain_name` on legacy listings from the mux that owns
    /// them (codec 68, ft-pdawh). Native codec-73 listings already contain a
    /// coherent domain observation and must not be annotated a second time.
    /// The legacy cwd fallback cannot identify a pane's owning mux domain.
    /// Best effort and user-facing only: a backend or peer without the
    /// request leaves the fields untouched, so callers keep the inferred
    /// domain. Background loops should not pay this extra round trip; the
    /// mux client's single-pane `get_pane_with_cx` pays it, because a pane is
    /// fetched alone to act on it.
    fn annotate_pane_domains_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        _panes: &'a mut [PaneInfo],
    ) -> WeztermFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    /// Get a specific pane by ID.
    fn get_pane(&self, pane_id: u64) -> WeztermFuture<'_, PaneInfo>;

    /// Get a specific pane by ID bound to the caller's asupersync
    /// capability context (ft-xbnl0.2.3 Cx-first trait extension).
    ///
    /// Default delegates to [`get_pane`](Self::get_pane). Concrete
    /// impls with a Cx-aware path (e.g. `WeztermClient::get_pane_with_cx`
    /// which delegates to `list_panes_with_cx`) SHOULD override.
    fn get_pane_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, PaneInfo> {
        self.get_pane(pane_id)
    }

    /// Read the mux-issued identity of this exact pane registration.
    ///
    /// Backends without native identity support return `None`. Callers must
    /// not replace a missing identity with a numeric pane ID, host name, or
    /// locally generated UUID when recovering a durable operation.
    fn pane_native_identity_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        _pane_id: u64,
    ) -> WeztermFuture<'a, Option<MuxPaneIdentity>> {
        Box::pin(async { Ok(None) })
    }

    /// Get text content from a pane.
    fn get_text(&self, pane_id: u64, escapes: bool) -> WeztermFuture<'_, String>;

    /// Get text content from a pane bound to the caller's asupersync
    /// capability context (ft-xbnl0.2.3 Cx-first trait extension).
    ///
    /// Default delegates to [`get_text`](Self::get_text). Concrete
    /// impls with a Cx-aware mux-pool path (e.g.
    /// `WeztermClient::get_text_with_cx` routing through
    /// `MuxPool::get_pane_render_changes_with_cx` +
    /// `MuxPool::get_lines_with_cx`) SHOULD override.
    ///
    /// For long scrollback reads this is the main cancellation lever
    /// — a caller-cancelled read terminates promptly after the
    /// in-flight 2000-row chunk instead of consuming the full
    /// scrollback-fetch budget.
    fn get_text_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        pane_id: u64,
        escapes: bool,
    ) -> WeztermFuture<'a, String> {
        self.get_text(pane_id, escapes)
    }

    /// Get text content from a pane, optionally bounded by a tail limit.
    ///
    /// Default impl delegates to [`get_text_with_cx`](Self::get_text_with_cx)
    /// and performs in-memory tail slicing. Concrete impls with native mux
    /// support bound the read over the wire at the RPC source.
    fn get_text_tail_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        escapes: bool,
        tail: Option<usize>,
    ) -> WeztermFuture<'a, MuxPaneText> {
        Box::pin(async move {
            let full_text = self.get_text_with_cx(cx, pane_id, escapes).await?;
            Ok(MuxPaneText::from_full_text(full_text, tail))
        })
    }

    /// Get OSC 133 semantic zones retained by the live terminal state.
    fn get_semantic_zones(&self, pane_id: u64) -> WeztermFuture<'_, MuxSemanticSnapshot> {
        Box::pin(async move {
            Err(WeztermError::CommandFailed(format!(
                "semantic data unavailable for pane {pane_id}: active mux backend does not expose SemanticZone data"
            ))
            .into())
        })
    }

    /// Get semantic zones bound to the caller's asupersync capability context.
    fn get_semantic_zones_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, MuxSemanticSnapshot> {
        self.get_semantic_zones(pane_id)
    }

    /// Send text using paste mode.
    fn send_text(&self, pane_id: u64, text: &str) -> WeztermFuture<'_, ()>;

    /// Send text using paste mode bound to the caller's Cx (ft-xbnl0.2.3).
    /// Default delegates to [`send_text`](Self::send_text); concrete
    /// impls with a Cx-aware mux-pool write path SHOULD override.
    fn send_text_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        pane_id: u64,
        text: &str,
    ) -> WeztermFuture<'a, ()> {
        self.send_text(pane_id, text)
    }

    /// Send text without paste mode.
    fn send_text_no_paste(&self, pane_id: u64, text: &str) -> WeztermFuture<'_, ()>;

    /// Send text without paste mode bound to the caller's Cx (ft-xbnl0.2.3).
    /// Default delegates; concrete impls SHOULD override.
    fn send_text_no_paste_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        pane_id: u64,
        text: &str,
    ) -> WeztermFuture<'a, ()> {
        self.send_text_no_paste(pane_id, text)
    }

    /// Send text with explicit options (paste/newline).
    fn send_text_with_options(
        &self,
        pane_id: u64,
        text: &str,
        no_paste: bool,
        no_newline: bool,
    ) -> WeztermFuture<'_, ()>;

    /// Send text with explicit options bound to the caller's Cx
    /// (ft-xbnl0.2.3). Default delegates; concrete impls SHOULD
    /// override.
    fn send_text_with_options_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        pane_id: u64,
        text: &str,
        no_paste: bool,
        no_newline: bool,
    ) -> WeztermFuture<'a, ()> {
        self.send_text_with_options(pane_id, text, no_paste, no_newline)
    }

    /// Send a control character (no-paste).
    fn send_control(&self, pane_id: u64, control_char: &str) -> WeztermFuture<'_, ()>;

    /// Send a control character bound to the caller's Cx (ft-xbnl0.2.3).
    /// Default delegates; concrete impls SHOULD override.
    fn send_control_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        pane_id: u64,
        control_char: &str,
    ) -> WeztermFuture<'a, ()> {
        self.send_control(pane_id, control_char)
    }

    /// Send Ctrl+C.
    fn send_ctrl_c(&self, pane_id: u64) -> WeztermFuture<'_, ()>;

    /// Send Ctrl+C bound to the caller's Cx (ft-xbnl0.2.3).
    /// Default delegates; concrete impls SHOULD override.
    fn send_ctrl_c_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, ()> {
        self.send_ctrl_c(pane_id)
    }

    /// Send Ctrl+D.
    fn send_ctrl_d(&self, pane_id: u64) -> WeztermFuture<'_, ()>;

    /// Send Ctrl+D bound to the caller's Cx (ft-xbnl0.2.3).
    /// Default delegates; concrete impls SHOULD override.
    fn send_ctrl_d_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, ()> {
        self.send_ctrl_d(pane_id)
    }
    /// Spawn a new root pane/tab using the backend default target.
    fn spawn(&self, cwd: Option<&str>, domain_name: Option<&str>) -> WeztermFuture<'_, u64>;

    /// Spawn a new root pane/tab bound to the caller's Cx
    /// (ft-xbnl0.2.3). Default delegates to [`spawn`](Self::spawn);
    /// concrete impls SHOULD override so caller
    /// cancellation/budget/virtual time propagate into the
    /// `wezterm cli spawn` subprocess.
    fn spawn_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        cwd: Option<&'a str>,
        domain_name: Option<&'a str>,
    ) -> WeztermFuture<'a, u64> {
        self.spawn(cwd, domain_name)
    }

    /// Spawn a new root pane/tab into a specific window or a new window.
    fn spawn_targeted(
        &self,
        cwd: Option<&str>,
        domain_name: Option<&str>,
        target: SpawnTarget,
    ) -> WeztermFuture<'_, u64>;

    /// Spawn into a specific target bound to the caller's Cx
    /// (ft-xbnl0.2.3). Default delegates to
    /// [`spawn_targeted`](Self::spawn_targeted); concrete impls with a
    /// Cx-aware path SHOULD override.
    fn spawn_targeted_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        cwd: Option<&'a str>,
        domain_name: Option<&'a str>,
        target: SpawnTarget,
    ) -> WeztermFuture<'a, u64> {
        self.spawn_targeted(cwd, domain_name, target)
    }

    /// Split an existing pane.
    fn split_pane(
        &self,
        pane_id: u64,
        direction: SplitDirection,
        cwd: Option<&str>,
        percent: Option<u8>,
    ) -> WeztermFuture<'_, u64>;

    /// Split a pane bound to the caller's Cx (ft-xbnl0.2.3). Default
    /// delegates to [`split_pane`](Self::split_pane); concrete impls
    /// with a Cx-aware path SHOULD override.
    fn split_pane_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        pane_id: u64,
        direction: SplitDirection,
        cwd: Option<&'a str>,
        percent: Option<u8>,
    ) -> WeztermFuture<'a, u64> {
        self.split_pane(pane_id, direction, cwd, percent)
    }
    /// Activate a pane.
    fn activate_pane(&self, pane_id: u64) -> WeztermFuture<'_, ()>;

    /// Activate a pane bound to the caller's Cx (ft-xbnl0.2.3).
    /// Default delegates to [`activate_pane`](Self::activate_pane);
    /// concrete impls with a Cx-aware `wezterm cli activate-pane`
    /// path (e.g. `WeztermClient::activate_pane_with_cx`) SHOULD
    /// override to thread caller cancellation, budget, and virtual
    /// time through the subprocess invocation.
    fn activate_pane_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, ()> {
        self.activate_pane(pane_id)
    }

    /// Get a pane in a direction relative to another.
    fn get_pane_direction(
        &self,
        pane_id: u64,
        direction: MoveDirection,
    ) -> WeztermFuture<'_, Option<u64>>;

    /// Get a pane in a direction bound to the caller's Cx
    /// (ft-xbnl0.2.3). Default delegates to
    /// [`get_pane_direction`](Self::get_pane_direction); concrete
    /// impls with Cx-first geometry helpers (e.g.
    /// `WeztermClient::get_pane_direction_with_cx` using
    /// `list_panes_with_cx` + `find_neighbor_pane`) SHOULD override.
    fn get_pane_direction_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        pane_id: u64,
        direction: MoveDirection,
    ) -> WeztermFuture<'a, Option<u64>> {
        self.get_pane_direction(pane_id, direction)
    }
    /// Kill (close) a pane.
    fn kill_pane(&self, pane_id: u64) -> WeztermFuture<'_, ()>;

    /// Kill a pane bound to the caller's Cx (ft-xbnl0.2.3). Default
    /// delegates to [`kill_pane`](Self::kill_pane); concrete impls
    /// with a Cx-aware `wezterm cli kill-pane` path (e.g.
    /// `WeztermClient::kill_pane_with_cx`) SHOULD override so caller
    /// cancellation/budget/virtual time propagate into the subprocess
    /// invocation.
    fn kill_pane_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, ()> {
        self.kill_pane(pane_id)
    }

    /// Zoom or unzoom a pane.
    fn zoom_pane(&self, pane_id: u64, zoom: bool) -> WeztermFuture<'_, ()>;

    /// Zoom or unzoom a pane bound to the caller's Cx
    /// (ft-xbnl0.2.3). Default delegates to
    /// [`zoom_pane`](Self::zoom_pane); concrete impls with a Cx-aware
    /// `wezterm cli zoom-pane` path (e.g.
    /// `WeztermClient::zoom_pane_with_cx`) SHOULD override.
    fn zoom_pane_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        pane_id: u64,
        zoom: bool,
    ) -> WeztermFuture<'a, ()> {
        self.zoom_pane(pane_id, zoom)
    }
    /// Get current circuit breaker status.
    fn circuit_status(&self) -> CircuitBreakerStatus;
    /// Backend-selection metadata when this handle was built from the parsed
    /// config (a [`UnifiedClient`]); `None` means the handle was constructed
    /// without consulting config — such a handle can never honor a
    /// configured vendored mux socket (GH#72 regression guard).
    fn backend_selection(&self) -> Option<&BackendSelection> {
        None
    }
    /// Emit health warnings suitable for watchdog snapshots.
    ///
    /// Implementations may provide backend-specific warnings; default is empty.
    fn watchdog_warnings(&self) -> WeztermFuture<'_, Vec<String>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// ft-xbnl0.2.3 Cx-first sibling of [`watchdog_warnings`]
    /// (tick 211). Default implementation delegates to
    /// [`watchdog_warnings`](Self::watchdog_warnings), which uses
    /// ambient cx. Concrete impls with a Cx-aware path should
    /// override to propagate caller cx into their backend
    /// telemetry reads (e.g. mux pool status fetch).
    fn watchdog_warnings_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
    ) -> WeztermFuture<'a, Vec<String>> {
        self.watchdog_warnings()
    }

    /// Best-effort tiered scrollback summary for a pane.
    ///
    /// This is only available from backends that can expose mux-side pane
    /// telemetry directly. Backends without a tiered scrollback surface must
    /// return an explicit error so runtime maintenance can flag telemetry
    /// blindness instead of silently assuming the pane had no status.
    fn pane_tiered_scrollback_summary(
        &self,
        pane_id: u64,
    ) -> WeztermFuture<'_, PaneTieredScrollbackSummary> {
        Box::pin(async move {
            Err(WeztermError::CommandFailed(format!(
                "tiered scrollback telemetry unavailable for pane {pane_id}: backend does not expose tiered scrollback status"
            ))
            .into())
        })
    }

    /// Tiered scrollback summary bound to the caller's Cx
    /// (ft-xbnl0.2.3). Default delegates to
    /// [`pane_tiered_scrollback_summary`](Self::pane_tiered_scrollback_summary);
    /// concrete impls with a Cx-aware mux-pool path SHOULD override to
    /// route through `MuxPool::get_pane_render_changes_with_cx`.
    fn pane_tiered_scrollback_summary_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, PaneTieredScrollbackSummary> {
        self.pane_tiered_scrollback_summary(pane_id)
    }

    /// Fetch lightweight tiered-scrollback status for a bounded pane batch.
    ///
    /// `Ok(None)` means that this backend or negotiated peer does not expose
    /// the additive bulk operation; callers may then use a bounded legacy
    /// fallback. `Ok(Some(_))` preserves request order and returns one typed
    /// outcome per requested pane. Requests must contain 1..=256 unique pane
    /// identities; malformed batches fail before backend admission.
    fn pane_tiered_scrollback_summaries_bulk_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        pane_ids: &'a [u64],
    ) -> WeztermFuture<'a, Option<Vec<PaneTieredScrollbackBatchEntry>>> {
        if let Err(error) = validate_pane_tiered_scrollback_bulk_request(pane_ids) {
            return Box::pin(async move { Err(error) });
        }
        Box::pin(async { Ok(None) })
    }

    /// Ask the mux to move each pane's resident warm scrollback to the cold
    /// tier (the fleet coordinator's memory-pressure action).
    ///
    /// `Ok(None)` means this backend or negotiated peer cannot evict, so the
    /// coordinator's eviction stays a recommendation. `Ok(Some(_))` returns
    /// each pane's tiered status *after* the eviction, in request order, so
    /// the caller can measure what the mux released. Same 1..=256 unique-pane
    /// batch contract as the bulk status read.
    fn evict_warm_scrollback_bulk_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        pane_ids: &'a [u64],
    ) -> WeztermFuture<'a, Option<Vec<PaneTieredScrollbackBatchEntry>>> {
        if let Err(error) = validate_pane_tiered_scrollback_bulk_request(pane_ids) {
            return Box::pin(async move { Err(error) });
        }
        Box::pin(async { Ok(None) })
    }
}

/// Backward-compatibility alias for the pre-ft-zoxxq.1 trait name.
/// `impl WeztermInterface for X` blocks throughout the workspace continue
/// to resolve through this re-export so the rename is non-breaking. New
/// code should use [`MuxInterface`] directly.
pub use MuxInterface as WeztermInterface;

/// Create a default WezTerm interface handle.
#[must_use]
pub fn default_wezterm_handle() -> WeztermHandle {
    Arc::new(WeztermClient::new())
}

/// Create a WezTerm handle with a custom timeout.
#[must_use]
pub fn wezterm_handle_with_timeout(timeout_secs: u64) -> WeztermHandle {
    Arc::new(WeztermClient::new().with_timeout(timeout_secs))
}

/// Create a WezTerm handle configured from the provided `ft` config.
///
/// When the `vendored` feature is available and a mux socket is discoverable,
/// this prefers the direct mux socket backend with a connection pool, falling
/// back to `wezterm cli` subprocesses when needed.
#[must_use]
pub fn wezterm_handle_from_config(config: &crate::config::Config) -> WeztermHandle {
    Arc::new(build_unified_client(config))
}

// `PaneSize` and `CursorVisibility` were physically relocated to
// `crate::mux_client` per ft-zoxxq.2. Existing imports of
// `crate::wezterm::PaneSize` and `crate::wezterm::CursorVisibility`
// continue to resolve through this re-export.
pub use crate::mux_client::{CursorVisibility, PaneSize};

/// Parsed working directory URI with domain inference
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CwdInfo {
    /// Raw URI string from WezTerm (e.g., "file:///home/user" or "file://remote-host/path")
    pub raw_uri: String,
    /// Extracted path component
    pub path: String,
    /// Inferred host (empty string for local)
    pub host: String,
    /// Whether this is a remote cwd
    pub is_remote: bool,
}

impl CwdInfo {
    /// Parse a cwd URI string into components
    ///
    /// WezTerm uses file:// URIs:
    /// - Local: `file:///home/user` (host empty, 3 slashes)
    /// - Remote: `file://hostname/path` (host present, 2 slashes before host)
    ///
    /// `localhost` and this machine's own hostname are local: shell
    /// integration (OSC 7) reports `file://$HOSTNAME/...` for every local
    /// shell, so a host naming this machine is not a remote cwd.
    #[must_use]
    pub fn parse(uri: &str) -> Self {
        Self::parse_with_local_hostname(uri, local_hostname())
    }

    /// [`parse`](Self::parse) against an explicit local hostname; with `None`
    /// only `localhost` is local.
    #[must_use]
    #[allow(clippy::option_if_let_else)] // if-let-else is clearer for this multi-branch logic
    pub fn parse_with_local_hostname(uri: &str, local_hostname: Option<&str>) -> Self {
        let uri = uri.trim();

        if uri.is_empty() {
            return Self::default();
        }

        // Handle file:// scheme; URI schemes are case-insensitive.
        const FILE_URI_SCHEME: &str = "file://";
        if uri
            .as_bytes()
            .get(..FILE_URI_SCHEME.len())
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case(FILE_URI_SCHEME.as_bytes()))
        {
            let rest = &uri[FILE_URI_SCHEME.len()..];
            // file:///path -> local (empty host, path starts with /)
            // file://host/path -> remote
            if rest.starts_with('/') {
                // Local path
                Self {
                    raw_uri: uri.to_string(),
                    path: percent_decode_file_uri_path(rest),
                    host: String::new(),
                    is_remote: false,
                }
            } else if let Some(slash_pos) = rest.find('/') {
                // Remote path: host/path
                let host = &rest[..slash_pos];
                let path = &rest[slash_pos..];
                let is_localhost = cwd_host_is_local(host, local_hostname);
                Self {
                    raw_uri: uri.to_string(),
                    path: percent_decode_file_uri_path(path),
                    host: if is_localhost {
                        String::new()
                    } else {
                        host.to_string()
                    },
                    is_remote: !is_localhost,
                }
            } else {
                // Just host, no path
                let is_localhost = cwd_host_is_local(rest, local_hostname);
                Self {
                    raw_uri: uri.to_string(),
                    path: String::new(),
                    host: if is_localhost {
                        String::new()
                    } else {
                        rest.to_string()
                    },
                    is_remote: !is_localhost,
                }
            }
        } else {
            // Not a file:// URI, treat as raw path
            Self {
                raw_uri: uri.to_string(),
                path: uri.to_string(),
                host: String::new(),
                is_remote: false,
            }
        }
    }

    /// The `ssh:<host>` alias a remote cwd suggests. Shell integration
    /// reports the host the shell runs on, which says nothing about which
    /// mux domain owns the pane, so this is a hint, never ownership.
    #[must_use]
    pub fn domain_alias(&self) -> Option<String> {
        (self.is_remote && !self.host.is_empty()).then(|| format!("ssh:{}", self.host))
    }
}

/// This machine's hostname, read once.
pub(crate) fn local_hostname() -> Option<&'static str> {
    static LOCAL_HOSTNAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    LOCAL_HOSTNAME
        .get_or_init(|| {
            hostname::get()
                .ok()?
                .into_string()
                .ok()
                .filter(|name| !name.is_empty())
        })
        .as_deref()
}

/// Whether a cwd URI host names this machine: `localhost`, or the local
/// hostname compared case-insensitively, also when one side is the other's
/// first label (`mac-mini` for `Mac-mini.local`).
pub(crate) fn cwd_host_is_local(host: &str, local_hostname: Option<&str>) -> bool {
    fn first_label(name: &str) -> &str {
        name.split('.').next().unwrap_or(name)
    }

    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let Some(local) = local_hostname else {
        return false;
    };
    host.eq_ignore_ascii_case(local)
        || (!host.contains('.') && host.eq_ignore_ascii_case(first_label(local)))
        || (!local.contains('.') && local.eq_ignore_ascii_case(first_label(host)))
}

fn percent_decode_file_uri_path(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' && idx + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex_value(bytes[idx + 1]), hex_value(bytes[idx + 2]))
            {
                decoded.push((high << 4) | low);
                idx += 3;
                continue;
            }
        }
        decoded.push(bytes[idx]);
        idx += 1;
    }

    String::from_utf8(decoded).unwrap_or_else(|_| path.to_string())
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Pane metadata from a coherent native mux snapshot or CLI JSON listing.
///
/// This struct is designed to tolerate unknown fields and missing optional fields.
/// Required fields (pane_id, tab_id, window_id) will cause parse failure if missing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneInfo {
    /// Unique pane ID (required)
    pub pane_id: u64,
    /// Tab ID containing this pane (required)
    pub tab_id: u64,
    /// Window ID containing this pane (required)
    pub window_id: u64,

    // --- Domain identification ---
    /// Domain ID (if provided)
    #[serde(default)]
    pub domain_id: Option<u64>,
    /// Domain name (prefer this for identification)
    #[serde(default)]
    pub domain_name: Option<String>,
    /// Workspace name
    #[serde(default)]
    pub workspace: Option<String>,

    // --- Size information ---
    /// Pane size (may be nested or flat depending on version)
    #[serde(default)]
    pub size: Option<PaneSize>,
    /// Legacy/flat rows field (fallback if size not present)
    #[serde(default)]
    pub rows: Option<u32>,
    /// Legacy/flat cols field (fallback if size not present)
    #[serde(default)]
    pub cols: Option<u32>,

    // --- Pane content/state ---
    /// Pane title (from shell or application)
    #[serde(default)]
    pub title: Option<String>,
    /// Current working directory as URI
    #[serde(default)]
    pub cwd: Option<String>,
    /// TTY device name (e.g., "/dev/pts/0")
    #[serde(default)]
    pub tty_name: Option<String>,

    // --- Cursor state ---
    /// Cursor column position
    #[serde(default)]
    pub cursor_x: Option<u32>,
    /// Cursor row position
    #[serde(default)]
    pub cursor_y: Option<u32>,
    /// Cursor visibility
    #[serde(default)]
    pub cursor_visibility: Option<CursorVisibility>,

    // --- Layout coordinates ---
    /// Pane's left-column layout coordinate in the tab when supplied by the
    /// direct mux protocol. Legacy CLI sources may omit or reinterpret it.
    #[serde(default)]
    pub left_col: Option<u32>,
    /// Pane's top-row layout coordinate in the tab when supplied by the direct
    /// mux protocol. Legacy CLI sources may omit or reinterpret it.
    #[serde(default)]
    pub top_row: Option<i64>,

    // --- Boolean flags ---
    /// Whether this is the active pane in its tab
    #[serde(default)]
    pub is_active: bool,
    /// Whether this pane is zoomed
    #[serde(default)]
    pub is_zoomed: bool,

    // --- Unknown fields (for forward compatibility) ---
    /// Any additional fields we don't recognize
    #[serde(flatten)]
    pub extra: std::collections::HashMap<String, Value>,
}

/// `PaneInfo::extra` key under which a direct-mux listing reports whether the
/// pane shows its alternate screen.
pub const MUX_ALT_SCREEN_ACTIVE_KEY: &str = "alt_screen_active";

impl PaneInfo {
    /// Alternate-screen state from a direct-mux listing; `None` for sources
    /// (such as `wezterm cli list`) that do not report it.
    #[must_use]
    pub fn mux_alt_screen_active(&self) -> Option<bool> {
        self.extra
            .get(MUX_ALT_SCREEN_ACTIVE_KEY)
            .and_then(Value::as_bool)
    }

    /// Get the explicit domain name. A known but unnamed mux domain remains
    /// unknown; only legacy metadata without any domain identity uses the
    /// historical local fallback.
    #[must_use]
    pub fn effective_domain(&self) -> &str {
        let unnamed = if self.domain_id.is_some() {
            "unknown"
        } else {
            "local"
        };
        self.domain_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(unnamed)
    }

    /// Get the effective number of rows
    #[must_use]
    pub fn effective_rows(&self) -> u32 {
        self.size
            .as_ref()
            .map(|s| s.rows)
            .or(self.rows)
            .unwrap_or(24)
    }

    /// Get the effective number of columns
    #[must_use]
    pub fn effective_cols(&self) -> u32 {
        self.size
            .as_ref()
            .map(|s| s.cols)
            .or(self.cols)
            .unwrap_or(80)
    }

    /// Parse the cwd field into structured components
    #[must_use]
    pub fn parsed_cwd(&self) -> CwdInfo {
        self.cwd.as_deref().map(CwdInfo::parse).unwrap_or_default()
    }

    /// Infer the domain from available information
    ///
    /// Priority:
    /// 1. Explicit `domain_name` field
    /// 2. Numeric label for an explicitly known but unnamed domain
    /// 3. Remote host from `cwd` URI (legacy metadata only)
    /// 4. Default to "local" (legacy metadata only)
    #[must_use]
    pub fn inferred_domain(&self) -> String {
        // First try explicit domain_name
        if let Some(name) = self
            .domain_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            return name.to_string();
        }

        // A mux that supplied an exact domain ID but withheld its name did
        // not delegate name authority to shell-controlled cwd metadata.
        if let Some(domain_id) = self.domain_id {
            return format!("domain:{domain_id}");
        }

        // Try to infer from cwd URI, else default to local
        self.parsed_cwd()
            .domain_alias()
            .unwrap_or_else(|| "local".to_string())
    }

    /// Get the title, with a default fallback
    #[must_use]
    pub fn effective_title(&self) -> &str {
        self.title.as_deref().unwrap_or("")
    }
}

/// Stable tiered scrollback telemetry surfaced by pane backends.
///
/// This intentionally carries only the fields used by runtime maintenance and
/// its health evidence so the `WeztermInterface` can expose it even when the
/// vendored mux types are not compiled in. The cumulative warm-spill counters
/// are part of the evidence contract: dropping them here makes a real
/// hot-to-warm transition impossible to prove outside the mux process.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneTieredScrollbackSummary {
    pub tiering_enabled: bool,
    pub configured_scrollback_rows: usize,
    pub configured_hot_lines: usize,
    pub configured_warm_max_bytes: usize,
    pub visible_rows: usize,
    pub in_memory_scrollback_rows: usize,
    pub warm_resident_lines: usize,
    pub warm_resident_bytes: usize,
    pub warm_spill_lines_total: u64,
    pub warm_spill_bytes_total: u64,
}

/// Bounded, content-free result class for one bulk scrollback-health sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaneTieredScrollbackBatchOutcome {
    Available(PaneTieredScrollbackSummary),
    Unavailable,
    Missing,
    Closed,
    CallbackPanicked,
}

/// One request-ordered result in a bulk scrollback-health response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneTieredScrollbackBatchEntry {
    pub pane_id: u64,
    pub outcome: PaneTieredScrollbackBatchOutcome,
}

/// Maximum pane cardinality of one mux-owned bulk health turn.
pub const PANE_TIERED_SCROLLBACK_BULK_MAX_PANES: usize = 256;

/// Map a mux batch reply (status or eviction) onto the caller's pane IDs, in
/// request order.
#[cfg(all(feature = "vendored", unix))]
fn tiered_scrollback_batch_entries(
    entries: Vec<codec::PaneTieredScrollbackStatusEntryV1>,
    pane_ids: &[u64],
) -> Vec<PaneTieredScrollbackBatchEntry> {
    entries
        .into_iter()
        .zip(pane_ids.iter().copied())
        .map(|(entry, pane_id)| PaneTieredScrollbackBatchEntry {
            pane_id,
            outcome: match entry.outcome {
                codec::PaneTieredScrollbackStatusOutcomeV1::Available(status) => {
                    PaneTieredScrollbackBatchOutcome::Available(status.into())
                }
                codec::PaneTieredScrollbackStatusOutcomeV1::Unavailable => {
                    PaneTieredScrollbackBatchOutcome::Unavailable
                }
                codec::PaneTieredScrollbackStatusOutcomeV1::Missing => {
                    PaneTieredScrollbackBatchOutcome::Missing
                }
                codec::PaneTieredScrollbackStatusOutcomeV1::Closed => {
                    PaneTieredScrollbackBatchOutcome::Closed
                }
                codec::PaneTieredScrollbackStatusOutcomeV1::CallbackPanicked => {
                    PaneTieredScrollbackBatchOutcome::CallbackPanicked
                }
            },
        })
        .collect()
}

pub(crate) fn validate_pane_tiered_scrollback_bulk_request(pane_ids: &[u64]) -> Result<()> {
    if pane_ids.is_empty() {
        return Err(WeztermError::CommandFailed(
            "bulk tiered-scrollback request must contain at least one pane".to_string(),
        )
        .into());
    }
    if pane_ids.len() > PANE_TIERED_SCROLLBACK_BULK_MAX_PANES {
        return Err(WeztermError::CommandFailed(format!(
            "bulk tiered-scrollback request contains {} panes; maximum is {}",
            pane_ids.len(),
            PANE_TIERED_SCROLLBACK_BULK_MAX_PANES,
        ))
        .into());
    }
    let mut unique = std::collections::HashSet::with_capacity(pane_ids.len());
    if let Some(duplicate) = pane_ids
        .iter()
        .copied()
        .find(|pane_id| !unique.insert(*pane_id))
    {
        return Err(WeztermError::CommandFailed(format!(
            "bulk tiered-scrollback request repeats pane {duplicate}",
        ))
        .into());
    }
    Ok(())
}

#[cfg(all(feature = "vendored", unix))]
const _: () = assert!(
    PANE_TIERED_SCROLLBACK_BULK_MAX_PANES == codec::MAX_TIERED_SCROLLBACK_STATUS_BATCH_PANES
);

#[cfg(all(feature = "vendored", unix))]
impl From<mux::renderable::PaneTieredScrollbackStatus> for PaneTieredScrollbackSummary {
    fn from(status: mux::renderable::PaneTieredScrollbackStatus) -> Self {
        Self {
            tiering_enabled: status.tiering_enabled,
            configured_scrollback_rows: status.configured_scrollback_rows,
            configured_hot_lines: status.configured_hot_lines,
            configured_warm_max_bytes: status.configured_warm_max_bytes,
            visible_rows: status.visible_rows,
            in_memory_scrollback_rows: status.in_memory_scrollback_rows,
            warm_resident_lines: status.warm_resident_lines,
            warm_resident_bytes: status.warm_resident_bytes,
            warm_spill_lines_total: status.warm_spill_lines_total,
            warm_spill_bytes_total: status.warm_spill_bytes_total,
        }
    }
}

#[cfg(all(feature = "vendored", unix))]
impl From<codec::PaneTieredScrollbackSummaryV1> for PaneTieredScrollbackSummary {
    fn from(status: codec::PaneTieredScrollbackSummaryV1) -> Self {
        Self {
            tiering_enabled: status.tiering_enabled,
            configured_scrollback_rows: status.configured_scrollback_rows,
            configured_hot_lines: status.configured_hot_lines,
            configured_warm_max_bytes: status.configured_warm_max_bytes,
            visible_rows: status.visible_rows,
            in_memory_scrollback_rows: status.in_memory_scrollback_rows,
            warm_resident_lines: status.warm_resident_lines,
            warm_resident_bytes: status.warm_resident_bytes,
            warm_spill_lines_total: status.warm_spill_lines_total,
            warm_spill_bytes_total: status.warm_spill_bytes_total,
        }
    }
}

/// Convert a `ListPanesResponse` from the mux protocol into a flat `Vec<PaneInfo>`.
///
/// The mux protocol returns a tree of `PaneNode` per tab and a separate
/// floating-pane list. Both pane classes are included in this projection.
#[cfg(all(feature = "vendored", unix))]
pub fn pane_info_from_mux_response(response: &codec::ListPanesResponse) -> Vec<PaneInfo> {
    let mut panes = Vec::new();
    for tab_node in &response.tabs {
        collect_pane_entries(tab_node, &mut panes);
    }
    for floating in &response.floating_panes {
        panes.push(PaneInfo::from(&floating.pane));
    }
    panes
}

/// Retain metadata and native registration from one validated mux observation.
///
/// Domain fields are copied only from the same registration-bound entry as
/// the pane fields. This projection is an observation, not process-custody or
/// shutdown authority. A contended cut is never reported as an empty fleet.
#[cfg(all(feature = "vendored", unix))]
fn pane_observations_from_domain_snapshot(
    response: &codec::ListPanesWithDomainsV1Response,
) -> Result<Vec<PaneDiscoveryObservation>> {
    response
        .validate()
        .map_err(|_| WeztermError::ParseError("invalid mux pane-domain snapshot".to_string()))?;
    let (session_incarnation, entries) = match &response.outcome {
        codec::ListPanesWithDomainsOutcomeV1::Snapshot {
            session_incarnation,
            panes,
            ..
        } => (session_incarnation.as_bytes(), panes),
        codec::ListPanesWithDomainsOutcomeV1::Contended { .. } => {
            return Err(WeztermError::CommandFailed(
                "mux_pane_domain_snapshot_contended".to_string(),
            )
            .into());
        }
        codec::ListPanesWithDomainsOutcomeV1::RevisionExhausted => {
            return Err(WeztermError::CommandFailed(
                "mux_pane_domain_snapshot_revision_exhausted".to_string(),
            )
            .into());
        }
    };
    entries
        .iter()
        .map(|entry| {
            let mut pane = PaneInfo::from(&entry.pane);
            match &entry.domain {
                codec::PaneDomainOutcomeV1::Named {
                    domain_id,
                    domain_name,
                } => {
                    pane.domain_id = Some(*domain_id as u64);
                    pane.domain_name = Some(domain_name.clone());
                }
                codec::PaneDomainOutcomeV1::Unnamed { domain_id } => {
                    pane.domain_id = Some(*domain_id as u64);
                }
                codec::PaneDomainOutcomeV1::Missing => {
                    return Err(WeztermError::ParseError(
                        "missing mux pane-domain snapshot registration".to_string(),
                    )
                    .into());
                }
            }
            let registration =
                MuxPaneRegistration::new(session_incarnation, entry.pane_registration.as_bytes())
                    .ok_or_else(|| {
                    WeztermError::ParseError("invalid mux pane registration".to_string())
                })?;
            Ok(PaneDiscoveryObservation {
                pane,
                registration: Some(registration),
            })
        })
        .collect()
}

#[cfg(all(feature = "vendored", unix))]
fn collect_pane_entries(node: &mux::tab::PaneNode, out: &mut Vec<PaneInfo>) {
    match node {
        mux::tab::PaneNode::Empty => {}
        mux::tab::PaneNode::Split { left, right, .. } => {
            collect_pane_entries(left, out);
            collect_pane_entries(right, out);
        }
        mux::tab::PaneNode::Leaf(entry) => {
            out.push(PaneInfo::from(entry));
        }
    }
}

#[cfg(all(feature = "vendored", unix))]
fn mux_usize_to_u32_saturating(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

#[cfg(all(feature = "vendored", unix))]
fn mux_usize_to_i64_saturating(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

#[cfg(all(feature = "vendored", unix))]
fn mux_stable_row_to_u32_saturating(value: isize) -> u32 {
    u32::try_from(value).unwrap_or(if value < 0 { 0 } else { u32::MAX })
}

/// Record the mux-reported owning domain on each pane of one annotated batch.
/// Entries are positional; one naming a different pane is ignored rather
/// than attributed to its neighbour.
#[cfg(all(feature = "vendored", unix))]
fn apply_pane_domain_entries(panes: &mut [PaneInfo], entries: &[codec::PaneDomainEntryV1]) {
    for (pane, entry) in panes.iter_mut().zip(entries) {
        if pane.domain_id.is_some() || u64::try_from(entry.pane_id).ok() != Some(pane.pane_id) {
            continue;
        }
        match &entry.outcome {
            codec::PaneDomainOutcomeV1::Named {
                domain_id,
                domain_name,
            } => {
                pane.domain_id = u64::try_from(*domain_id).ok();
                pane.domain_name = Some(domain_name.clone());
            }
            codec::PaneDomainOutcomeV1::Unnamed { domain_id } => {
                pane.domain_id = u64::try_from(*domain_id).ok();
                pane.domain_name = None;
            }
            codec::PaneDomainOutcomeV1::Missing => {}
        }
    }
}

#[cfg(all(feature = "vendored", unix))]
impl From<&mux::tab::PaneEntry> for PaneInfo {
    fn from(entry: &mux::tab::PaneEntry) -> Self {
        Self {
            pane_id: entry.pane_id as u64,
            tab_id: entry.tab_id as u64,
            window_id: entry.window_id as u64,
            domain_id: None,
            domain_name: None,
            workspace: Some(entry.workspace.clone()),
            size: Some(PaneSize {
                rows: mux_usize_to_u32_saturating(entry.size.rows),
                cols: mux_usize_to_u32_saturating(entry.size.cols),
                pixel_width: Some(mux_usize_to_u32_saturating(entry.size.pixel_width)),
                pixel_height: Some(mux_usize_to_u32_saturating(entry.size.pixel_height)),
                dpi: Some(entry.size.dpi),
            }),
            rows: None,
            cols: None,
            title: Some(entry.title.clone()),
            cwd: entry.working_dir.as_ref().map(|u| u.as_str().to_string()),
            tty_name: entry.tty_name.clone(),
            cursor_x: Some(mux_usize_to_u32_saturating(entry.cursor_pos.x)),
            cursor_y: Some(mux_stable_row_to_u32_saturating(entry.cursor_pos.y)),
            cursor_visibility: None,
            left_col: Some(mux_usize_to_u32_saturating(entry.left_col)),
            top_row: Some(mux_usize_to_i64_saturating(entry.top_row)),
            is_active: entry.is_active_pane,
            is_zoomed: entry.is_zoomed_pane,
            extra: std::collections::HashMap::from([(
                MUX_ALT_SCREEN_ACTIVE_KEY.to_string(),
                Value::Bool(entry.alt_screen_active),
            )]),
        }
    }
}

/// Control characters that can be sent to panes
pub mod control {
    /// Ctrl+C (SIGINT / interrupt)
    pub const CTRL_C: &str = "\x03";
    /// Ctrl+D (EOF)
    pub const CTRL_D: &str = "\x04";
    /// Ctrl+Z (SIGTSTP / suspend)
    pub const CTRL_Z: &str = "\x1a";
    /// Ctrl+\\ (SIGQUIT)
    pub const CTRL_BACKSLASH: &str = "\x1c";
    /// Enter/Return
    pub const ENTER: &str = "\r";
    /// Escape
    pub const ESCAPE: &str = "\x1b";
}

/// Direction for splitting a pane
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitDirection {
    /// Split to the left
    Left,
    /// Split to the right
    Right,
    /// Split above
    Top,
    /// Split below
    Bottom,
}

/// Normalize a percentage split to the non-degenerate mux range.
///
/// One-percent panes are valid: the mux converts percentage requests to at
/// least one terminal cell and its constraint solver rejects impossible
/// layouts. Keeping the full 1..=99 range is required to reproduce heavily
/// asymmetric saved layouts without silently distorting them to 10..=90.
const fn normalize_split_percent(percent: u8) -> u8 {
    if percent < 1 {
        1
    } else if percent > 99 {
        99
    } else {
        percent
    }
}

/// Target for spawning a new root pane/tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SpawnTarget {
    /// Create the tab in an existing window when provided.
    pub window_id: Option<u64>,
    /// Force creation of a brand-new window.
    pub new_window: bool,
}

/// Direction for pane navigation
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveDirection {
    /// Navigate left
    Left,
    /// Navigate right
    Right,
    /// Navigate up
    Up,
    /// Navigate down
    Down,
}

/// Default command timeout in seconds.
///
/// This is the fallback when no `CliConfig` is provided. The recommended
/// production default is 15s (see `CliConfig::default()`).
// Canonical values in TuningConfig::WeztermTuning.
// To override: set [tuning.wezterm] in ft.toml.
const DEFAULT_TIMEOUT_SECS: u64 = crate::tuning_config::WeztermTuning::DEFAULT_TIMEOUT_SECS;
const DEFAULT_RETRY_ATTEMPTS: u32 = 3;
const DEFAULT_RETRY_DELAY_MS: u64 = crate::tuning_config::WeztermTuning::DEFAULT_RETRY_DELAY_MS;

/// Upper bound on the byte size of a parsed-JSON *metadata* command's stdout
/// (e.g. `wezterm cli list --format json`).
///
/// A hostile or buggy mux can emit unbounded stdout on a metadata call;
/// `serde_json` then builds a parsed tree roughly 2–3× the input size, so an
/// uncapped parse is a memory-amplification DoS. Refusing oversized output
/// before `serde_json::from_str` bounds peak parse memory to ~4× this value.
///
/// Sized generously: a single `cli list` row is well under 2 KiB, so 8 MiB
/// accommodates thousands of panes — far beyond any realistic fleet — while
/// still rejecting pathological multi-hundred-MB output. Bulk-content paths
/// (`get-text`) are intentionally **not** bounded by this metadata cap; large
/// scrollback is legitimate and receives a separate, larger transport bound
/// (see ft-9nmmh).
const MAX_CLI_METADATA_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
/// Finite transport cap for legitimate bulk pane text. This prevents a buggy
/// subprocess from exhausting memory while remaining much larger than the
/// parsed-metadata contract.
const MAX_CLI_BULK_OUTPUT_BYTES: usize = 128 * 1024 * 1024;
/// stderr was historically truncated at the last character boundary within
/// an 8 KiB byte prefix. Enforce that exact byte budget during capture.
const MAX_CLI_ERROR_OUTPUT_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CliCaptureContract {
    stdout_limit: usize,
    output_too_large_command: Option<&'static str>,
}

impl CliCaptureContract {
    fn for_args(args: &[&str]) -> Self {
        use crate::runtime_async::process::DEFAULT_COMMAND_STDOUT_LIMIT_BYTES;

        if matches!(
            args,
            ["cli", "list", "--format", "json"]
                | ["cli", "--no-auto-start", "list", "--format", "json"]
        ) {
            return Self {
                stdout_limit: MAX_CLI_METADATA_OUTPUT_BYTES,
                output_too_large_command: Some("cli list"),
            };
        }
        if matches!(
            args,
            ["cli", "get-text", ..] | ["cli", "--no-auto-start", "get-text", ..]
        ) {
            return Self {
                stdout_limit: MAX_CLI_BULK_OUTPUT_BYTES,
                output_too_large_command: Some("cli get-text"),
            };
        }
        Self {
            stdout_limit: DEFAULT_COMMAND_STDOUT_LIMIT_BYTES,
            output_too_large_command: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CliEffect {
    ReadOnly {
        operation: MuxOperation,
        object: Option<MuxObjectIdentity>,
    },
    Mutation {
        operation: MuxOperation,
        object: Option<MuxObjectIdentity>,
    },
}

impl CliEffect {
    const fn operation(self) -> MuxOperation {
        match self {
            Self::ReadOnly { operation, .. } | Self::Mutation { operation, .. } => operation,
        }
    }

    const fn object(self) -> Option<MuxObjectIdentity> {
        match self {
            Self::ReadOnly { object, .. } | Self::Mutation { object, .. } => object,
        }
    }

    const fn is_mutation(self) -> bool {
        matches!(self, Self::Mutation { .. })
    }
}

/// Private provenance used to settle the CLI circuit breaker exactly once.
///
/// The public error taxonomy intentionally does not expose transport timing,
/// but the breaker must distinguish a caller-cancelled response wait from an
/// authoritative subprocess response that reports a backend/contract failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CliMutationCircuitEvidence {
    /// The CLI transport completed authoritatively. This includes a successful
    /// response and a finite domain rejection such as `PaneNotFound`.
    SuccessfulResponse,
    /// The backend, transport, or completed response contract failed.
    BackendFailure,
    /// No backend-health conclusion is justified (for example, caller
    /// cancellation before admission or while awaiting a response).
    Ignore,
}

#[derive(Debug)]
struct CliMutationOutcome<T> {
    result: Result<T>,
    circuit_evidence: CliMutationCircuitEvidence,
    // Keep the admitted transport alive through parsing and final settlement.
    circuit: Option<Arc<Mutex<CircuitBreaker>>>,
}

struct CachedTransportCircuit {
    key: TransportCircuitKey,
    circuit: Arc<Mutex<CircuitBreaker>>,
}

/// Capture the selectors once, before circuit admission. Retries and result
/// settlement use this same binding even if an override or environment changes
/// while the subprocess is in flight. No Debug implementation exposes paths.
struct CliTransportBinding {
    binary: std::path::PathBuf,
    socket: Option<std::path::PathBuf>,
    path: Option<std::ffi::OsString>,
    directory: std::path::PathBuf,
}

impl CliTransportBinding {
    fn capture(socket: Option<&str>) -> Result<Self> {
        let directory = std::env::current_dir().map_err(|_| {
            WeztermError::CommandFailed("CLI transport directory unavailable".to_string())
        })?;
        let binary = std::path::PathBuf::from(wezterm_binary());
        let binary = if !binary.is_absolute() && binary.components().count() > 1 {
            directory.join(binary)
        } else {
            binary
        };
        let socket = socket
            .map(std::ffi::OsString::from)
            .or_else(|| std::env::var_os("WEZTERM_UNIX_SOCKET"))
            .map(std::path::PathBuf::from)
            .map(|path| {
                if path.as_os_str().is_empty() || path.is_absolute() {
                    path
                } else {
                    directory.join(path)
                }
            });
        Ok(Self {
            binary,
            socket,
            path: std::env::var_os("PATH"),
            directory,
        })
    }

    fn key(&self) -> TransportCircuitKey {
        use std::ffi::OsStr;

        let mut components = vec![
            self.binary.as_os_str(),
            OsStr::new(if self.socket.is_some() {
                "socket"
            } else {
                "implicit"
            }),
            self.socket
                .as_deref()
                .map_or_else(|| OsStr::new(""), std::path::Path::as_os_str),
        ];
        // An absolute executable does not depend on PATH or the working
        // directory. A bare command does, so retain both search selectors.
        if !self.binary.is_absolute() {
            components.push(OsStr::new(if self.path.is_some() {
                "path"
            } else {
                "no-path"
            }));
            components.push(self.path.as_deref().unwrap_or_else(|| OsStr::new("")));
            components.push(self.directory.as_os_str());
        }
        TransportCircuitKey::new(TransportCircuitKind::Cli, &components)
    }
}

/// Mux transport-health evidence is distinct from operation retry authority.
/// A framed remote rejection proves the connection is healthy even though the
/// operation failed, while a caller cancellation or local pre-write rejection
/// says nothing about connection health.
#[cfg(all(feature = "vendored", unix))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MuxCircuitEvidence {
    SuccessfulResponse,
    BackendFailure,
    Ignore,
}

/// Environment variable to override the wezterm binary path.
const WEZTERM_CLI_ENV: &str = "FT_WEZTERM_CLI";

fn wezterm_cli_override_slot() -> &'static Mutex<Option<String>> {
    static SLOT: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Override the wezterm CLI binary path for tests and in-process harnesses.
///
/// While present, this also selects the CLI backend for config-aware clients:
/// a live host mux must not intercept requests intended for the fixture.
/// Clearing the override restores ordinary backend discovery.
///
/// This avoids mutating process-global environment variables in Rust 2024
/// code paths, where `std::env::set_var` is unsafe and forbidden in this
/// workspace.
pub fn set_wezterm_cli_override(path: Option<String>) {
    *wezterm_cli_override_slot()
        .lock()
        .unwrap_or_else(record_poison_and_recover) = path;
}

/// Resolve the wezterm binary path, respecting `FT_WEZTERM_CLI` env var.
pub(crate) fn wezterm_binary() -> String {
    if let Some(path) = wezterm_cli_override_slot()
        .lock()
        .unwrap_or_else(record_poison_and_recover)
        .clone()
    {
        return path;
    }
    std::env::var(WEZTERM_CLI_ENV).unwrap_or_else(|_| "wezterm".to_string())
}

/// Inject `--no-auto-start` after the `cli` subcommand. The flag is a
/// `wezterm cli`-level option, NOT a top-level
/// `wezterm` flag — `wezterm --no-auto-start cli ...` errors with
/// "unexpected argument". When `args` doesn't start with `cli`, the
/// command is rejected before process construction. See
/// ft-dvgzi.1.1.
fn no_auto_start_cli_args<'a>(
    args: &'a [&'a str],
) -> std::result::Result<Vec<&'a str>, WeztermError> {
    match args.split_first() {
        Some((&"cli", ["--no-auto-start", ..])) => Ok(args.to_vec()),
        Some((&"cli", rest)) => {
            let mut out = Vec::with_capacity(args.len() + 1);
            out.push("cli");
            out.push("--no-auto-start");
            out.extend_from_slice(rest);
            Ok(out)
        }
        _ => Err(WeztermError::CommandFailed(
            "refusing non-cli bridge subprocess command".to_string(),
        )),
    }
}

/// WezTerm CLI client for interacting with WezTerm instances
///
/// This client wraps the `wezterm cli` commands and provides a type-safe
/// async interface for:
/// - Listing panes
/// - Reading pane content
/// - Sending text (including control characters)
///
/// # Error Handling
///
/// The client provides stable error variants to help callers distinguish
/// between different failure modes:
/// - `CliNotFound`: wezterm binary not in PATH
/// - `NotRunning`: wezterm process not running
/// - `PaneNotFound`: specified pane ID doesn't exist
/// - `Timeout`: command took too long
#[derive(Clone)]
pub struct WeztermClient {
    /// Optional socket path override (WEZTERM_UNIX_SOCKET)
    socket_path: Option<String>,
    /// Command timeout in seconds
    timeout_secs: u64,
    /// Retry attempts for safe operations
    retry_attempts: u32,
    /// Delay between retries in milliseconds
    retry_delay_ms: u64,
    /// Private CLI fallback, or the exact lease on an operation-bound clone.
    circuit_breaker: Arc<Mutex<CircuitBreaker>>,
    cli_circuit_cache: Arc<Mutex<Option<CachedTransportCircuit>>>,
    cli_binding: Option<Arc<CliTransportBinding>>,
    isolated_cli_circuit: bool,
    /// Circuit breaker for direct mux connection reliability.
    #[cfg(all(feature = "vendored", unix))]
    mux_circuit_breaker: Arc<Mutex<CircuitBreaker>>,
    #[cfg(all(feature = "vendored", unix))]
    mux_circuit_key: Option<TransportCircuitKey>,
    #[cfg(all(feature = "vendored", unix))]
    mux_circuit_cache: Arc<Mutex<Option<Arc<Mutex<CircuitBreaker>>>>>,
    /// Optional mux connection pool for direct socket communication.
    /// When present, operations try the pool first. Implicit-socket clients may
    /// use CLI failover only for canonically replayable transport failures;
    /// pool admission, cancellation, remote rejection, and indeterminate
    /// mutation errors surface directly. Explicit-socket clients keep every
    /// failure hermetic.
    #[cfg(all(feature = "vendored", unix))]
    mux_pool: Option<Arc<crate::vendored::MuxPool>>,
    /// Latched once the implicit socket's peer proves to be a stock WezTerm:
    /// its codec never becomes compatible, so later operations go straight
    /// to the CLI instead of re-dialing a doomed handshake every cooldown.
    #[cfg(all(feature = "vendored", unix))]
    stock_wezterm_peer: Arc<std::sync::atomic::AtomicBool>,
}

impl Default for WeztermClient {
    fn default() -> Self {
        Self::new()
    }
}

impl WeztermClient {
    /// Create a new client with default socket detection.
    ///
    /// CLI fallback always carries
    /// `--no-auto-start`; merely listing or inspecting panes must never launch
    /// a mux server or GUI and steal operator focus.
    #[must_use]
    pub fn new() -> Self {
        Self {
            socket_path: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            retry_attempts: DEFAULT_RETRY_ATTEMPTS,
            retry_delay_ms: DEFAULT_RETRY_DELAY_MS,
            circuit_breaker: Arc::new(Mutex::new(CircuitBreaker::with_name(
                "wezterm_cli.private",
                CircuitBreakerConfig::default(),
            ))),
            cli_circuit_cache: Arc::new(Mutex::new(None)),
            cli_binding: None,
            isolated_cli_circuit: false,
            #[cfg(all(feature = "vendored", unix))]
            mux_circuit_breaker: Arc::new(Mutex::new(CircuitBreaker::with_name(
                "mux_connection.private",
                CircuitBreakerConfig::default(),
            ))),
            #[cfg(all(feature = "vendored", unix))]
            mux_circuit_key: None,
            #[cfg(all(feature = "vendored", unix))]
            mux_circuit_cache: Arc::new(Mutex::new(None)),
            #[cfg(all(feature = "vendored", unix))]
            mux_pool: None,
            #[cfg(all(feature = "vendored", unix))]
            stock_wezterm_peer: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Create a new client with a specific socket path.
    ///
    /// Callers that explicitly choose a socket must not silently fall back to
    /// the user's global mux when that socket is transiently unreachable.
    #[must_use]
    pub fn with_socket(socket_path: impl Into<String>) -> Self {
        Self {
            socket_path: Some(socket_path.into()),
            ..Self::new()
        }
    }

    /// Set the command timeout
    #[must_use]
    pub fn with_timeout(mut self, timeout_secs: u64) -> Self {
        self.timeout_secs = timeout_secs;
        self
    }

    /// Set retry attempts for safe operations
    #[must_use]
    pub fn with_retries(mut self, attempts: u32) -> Self {
        self.retry_attempts = attempts.max(1);
        self
    }

    /// Set retry delay in milliseconds
    #[must_use]
    pub fn with_retry_delay_ms(mut self, delay_ms: u64) -> Self {
        self.retry_delay_ms = delay_ms;
        self
    }

    /// Attach a mux connection pool for direct socket communication.
    ///
    /// When a pool is attached, operations like `list_panes()` and `send_text()`
    /// try the pool first. Read-only and payload-free operations may use CLI
    /// failover for a canonically replayable transport failure. Pane input is
    /// never placed in subprocess argv, so `send_text()` fails closed when the
    /// direct mux transport is unavailable. Pool admission, cancellation,
    /// remote rejection, and indeterminate mutation errors do not fail over;
    /// explicit-socket clients never fail over.
    #[cfg(all(feature = "vendored", unix))]
    #[must_use]
    pub fn with_mux_pool(mut self, pool: Arc<crate::vendored::MuxPool>) -> Self {
        // The pool's actual dial selector governs mux health, independently
        // of the optional CLI socket override on this client.
        self.mux_circuit_key = pool
            .circuit_socket_path()
            .map(|path| TransportCircuitKey::new(TransportCircuitKind::Mux, &[path.as_os_str()]));
        self.mux_circuit_breaker = pool.private_circuit();
        self.mux_circuit_cache = Arc::new(Mutex::new(None));
        self.stock_wezterm_peer = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.mux_pool = Some(pool);
        self
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_pane_id(pane_id: u64, operation: &str) -> Result<usize> {
        pane_id.try_into().map_err(|_| {
            WeztermError::CommandFailed(format!(
                "{operation}: pane id {pane_id} does not fit mux protocol"
            ))
            .into()
        })
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_window_id(target: SpawnTarget) -> Result<Option<usize>> {
        if target.new_window {
            return Ok(None);
        }
        target
            .window_id
            .map(|window_id| {
                window_id.try_into().map_err(|_| {
                    WeztermError::CommandFailed(format!(
                        "spawn: window id {window_id} does not fit mux protocol"
                    ))
                    .into()
                })
            })
            .transpose()
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_domain(domain_name: Option<&str>) -> config::keyassignment::SpawnTabDomain {
        match domain_name {
            Some(domain) => config::keyassignment::SpawnTabDomain::DomainName(domain.to_string()),
            None => config::keyassignment::SpawnTabDomain::DefaultDomain,
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_spawn_request(
        cwd: Option<&str>,
        domain_name: Option<&str>,
        target: SpawnTarget,
    ) -> Result<codec::SpawnV2> {
        Ok(codec::SpawnV2 {
            domain: Self::mux_domain(domain_name),
            window_id: Self::mux_window_id(target)?,
            command: None,
            command_dir: cwd.map(str::to_string),
            size: frankenterm_term::TerminalSize::default(),
            workspace: mux::DEFAULT_WORKSPACE.to_string(),
        })
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_split_request(
        pane_id: u64,
        direction: SplitDirection,
        cwd: Option<&str>,
        percent: Option<u8>,
    ) -> Result<codec::SplitPane> {
        let (direction, target_is_second) = match direction {
            SplitDirection::Left => (mux::tab::SplitDirection::Horizontal, false),
            SplitDirection::Right => (mux::tab::SplitDirection::Horizontal, true),
            SplitDirection::Top => (mux::tab::SplitDirection::Vertical, false),
            SplitDirection::Bottom => (mux::tab::SplitDirection::Vertical, true),
        };
        Ok(codec::SplitPane {
            pane_id: Self::mux_pane_id(pane_id, "split_pane")?,
            split_request: mux::tab::SplitRequest {
                direction,
                target_is_second,
                top_level: false,
                size: percent
                    .map(|pct| mux::tab::SplitSize::Percent(normalize_split_percent(pct)))
                    .unwrap_or_default(),
            },
            command: None,
            command_dir: cwd.map(str::to_string),
            domain: config::keyassignment::SpawnTabDomain::CurrentPaneDomain,
            move_pane_id: None,
        })
    }

    /// Configure circuit breaker settings.
    #[must_use]
    pub fn with_circuit_breaker_config(mut self, config: CircuitBreakerConfig) -> Self {
        self.circuit_breaker = Arc::new(Mutex::new(CircuitBreaker::with_name(
            "wezterm_cli.private",
            config,
        )));
        self.cli_circuit_cache = Arc::new(Mutex::new(None));
        self.cli_binding = None;
        self.isolated_cli_circuit = true;
        self
    }

    /// Bind a CLI invocation before admission. Unresolved auto-discovery stays
    /// private to this client and its clones; it must not acquire a new circuit
    /// on every invocation, or repeated failures would never open it.
    fn for_cli_operation(&self) -> Result<Self> {
        if self.cli_binding.is_some() {
            return Ok(self.clone());
        }
        self.with_cli_binding(CliTransportBinding::capture(self.socket_path.as_deref())?)
    }

    fn with_cli_binding(&self, binding: CliTransportBinding) -> Result<Self> {
        let binding = Arc::new(binding);
        let key = binding.key();
        let circuit = if self.isolated_cli_circuit {
            Arc::clone(&self.circuit_breaker)
        } else {
            let mut cache = self
                .cli_circuit_cache
                .lock()
                .unwrap_or_else(record_poison_and_recover);
            if let Some(cached) = cache.as_ref().filter(|cached| cached.key == key) {
                Arc::clone(&cached.circuit)
            } else {
                let resolved_socket = binding
                    .socket
                    .as_ref()
                    .is_some_and(|path| !path.as_os_str().is_empty());
                let circuit = if resolved_socket {
                    get_or_register_transport_circuit(key)
                        .map_err(|error| WeztermError::CommandFailed(error.as_str().to_string()))?
                } else if cache.is_none() {
                    Arc::clone(&self.circuit_breaker)
                } else {
                    Arc::new(Mutex::new(CircuitBreaker::with_name(
                        "wezterm_cli.private",
                        CircuitBreakerConfig::default(),
                    )))
                };
                *cache = Some(CachedTransportCircuit {
                    key,
                    circuit: Arc::clone(&circuit),
                });
                circuit
            }
        };
        let mut client = self.clone();
        client.circuit_breaker = circuit;
        client.cli_binding = Some(binding);
        Ok(client)
    }

    /// Get the most recently selected CLI transport's circuit status.
    #[must_use]
    pub fn circuit_status(&self) -> CircuitBreakerStatus {
        let circuit = if self.cli_binding.is_some() || self.isolated_cli_circuit {
            Arc::clone(&self.circuit_breaker)
        } else {
            self.cli_circuit_cache
                .lock()
                .unwrap_or_else(record_poison_and_recover)
                .as_ref()
                .map(|cached| Arc::clone(&cached.circuit))
                .unwrap_or_else(|| Arc::clone(&self.circuit_breaker))
        };
        let guard = match circuit.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.status()
    }

    /// List all panes across all windows and tabs
    ///
    /// Returns a vector of `PaneInfo` structs with full metadata about each pane.
    /// When a mux pool is configured, tries direct socket communication first.
    /// An implicit-socket client uses CLI failover only for a canonically
    /// replayable transport failure.
    pub async fn list_panes(&self) -> Result<Vec<PaneInfo>> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.list_panes_with_cx(&cx).await
    }

    /// List all panes bound to the caller's asupersync capability
    /// context (ft-xbnl0.2.3 Cx-first entry point).
    ///
    /// Same semantics as [`list_panes`](Self::list_panes). The native pool
    /// prefers a coherent pane/domain snapshot (codec 73). Only an
    /// explicit older-codec pre-write refusal selects the legacy listing;
    /// invalid snapshots and contention never degrade to weaker observations.
    /// Eligible transport failures retain
    /// CLI fallback, while `run_cli_with_retry_with_cx` keeps subprocess
    /// attempts and retry sleeps on this same caller context. Full `PaneInfo`
    /// contains volatile focus, cursor, cwd, title, viewport, and zoom state,
    /// so completed results are deliberately not retained behind a TTL. A
    /// future coalescing path must share one authoritative in-flight revision,
    /// not reuse temporally stale metadata.
    ///
    /// Most callers (snapshot engine, watchdog, native-events,
    /// discovery loop) go through the mux-pool fast path, so the
    /// Cx-first variant here delivers meaningful cancellation
    /// propagation for the common case.
    ///
    /// The legacy [`list_panes`](Self::list_panes) entry point is
    /// preserved for non-migrated callers; this is strictly additive.
    pub async fn list_panes_with_cx(&self, cx: &crate::cx::Cx) -> Result<Vec<PaneInfo>> {
        self.discover_panes_with_cx(cx).await.map(|panes| {
            panes
                .into_iter()
                .map(|observation| observation.pane)
                .collect()
        })
    }

    /// Retain exact registrations from the coherent native listing. A
    /// legacy capability refusal or CLI fallback remains explicitly without
    /// registration evidence; it cannot preserve a known native incarnation.
    #[cfg(all(feature = "vendored", unix))]
    pub async fn discover_panes_with_cx(
        &self,
        cx: &crate::cx::Cx,
    ) -> Result<Vec<PaneDiscoveryObservation>> {
        if let Some(ref pool) = self.mux_pool {
            if self.mux_circuit_guard()? {
                let legacy_response = match pool.list_panes_with_domains_with_cx(cx).await {
                    Ok(response) => {
                        self.mux_circuit_record_success();
                        return pane_observations_from_domain_snapshot(&response);
                    }
                    Err(crate::vendored::MuxPoolError::Mux(
                        crate::vendored::DirectMuxError::OutboundPduRequiresCodec {
                            pdu: "ListPanesWithDomainsV1",
                            agreed,
                            required,
                        },
                    )) if required == codec::LIST_PANES_WITH_DOMAINS_V1_MIN_CODEC_VERSION
                        && agreed < required =>
                    {
                        pool.list_panes_with_cx(cx).await
                    }
                    Err(error) => Err(error),
                };
                match legacy_response {
                    Ok(response) => {
                        self.mux_circuit_record_success();
                        return Ok(pane_info_from_mux_response(&response)
                            .into_iter()
                            .map(PaneDiscoveryObservation::from)
                            .collect());
                    }
                    Err(e) => {
                        self.mux_circuit_record_error(&e);
                        if !self.mux_error_should_fallback_to_cli_for_client(&e) {
                            return Err(Self::mux_cancelled_error("list_panes_with_cx", e));
                        }
                        tracing::debug!(
                            failure_class = Self::mux_error_public_code(&e),
                            "mux pool list_panes_with_cx failed, falling back to CLI"
                        );
                    }
                }
            }
        }

        let output = self
            .run_cli_with_retry_with_cx(cx, &["cli", "list", "--format", "json"])
            .await?;
        Self::guard_metadata_output_size("cli list", &output)?;
        serde_json::from_str::<Vec<PaneInfo>>(&output)
            .map(|panes| {
                panes
                    .into_iter()
                    .map(PaneDiscoveryObservation::from)
                    .collect()
            })
            .map_err(|e| WeztermError::ParseError(e.to_string()).into())
    }

    /// CLI-only discovery has no native registration authority.
    #[cfg(not(all(feature = "vendored", unix)))]
    pub async fn discover_panes_with_cx(
        &self,
        cx: &crate::cx::Cx,
    ) -> Result<Vec<PaneDiscoveryObservation>> {
        let output = self
            .run_cli_with_retry_with_cx(cx, &["cli", "list", "--format", "json"])
            .await?;
        Self::guard_metadata_output_size("cli list", &output)?;
        serde_json::from_str::<Vec<PaneInfo>>(&output)
            .map(|panes| {
                panes
                    .into_iter()
                    .map(PaneDiscoveryObservation::from)
                    .collect()
            })
            .map_err(|e| WeztermError::ParseError(e.to_string()).into())
    }

    /// Enrich legacy listings from the vendored mux (codec 68, ft-pdawh), one
    /// bounded batch per 256 panes. Coherent listings already carry domains
    /// from the exact metadata cut and must not be overwritten by a later
    /// independently sampled reply. Legacy enrichment remains best effort:
    /// without a mux pool, with the circuit open, or against a pre-v68 mux
    /// (refused before any byte is written) the panes keep their inferred
    /// domain, and the circuit breaker is left untouched.
    #[cfg(all(feature = "vendored", unix))]
    pub async fn annotate_pane_domains_with_cx(&self, cx: &crate::cx::Cx, panes: &mut [PaneInfo]) {
        if panes.iter().all(|pane| pane.domain_id.is_some()) {
            return;
        }
        let Some(pool) = self.mux_pool.as_ref() else {
            return;
        };
        if !self.mux_circuit_guard().unwrap_or(false) {
            return;
        }
        for chunk in panes.chunks_mut(codec::MAX_TIERED_SCROLLBACK_STATUS_BATCH_PANES) {
            let Ok(pane_ids) = chunk
                .iter()
                .map(|pane| Self::mux_pane_id(pane.pane_id, "pane domain annotation"))
                .collect::<Result<Vec<_>>>()
            else {
                return;
            };
            match pool.get_pane_domains_with_cx(cx, pane_ids).await {
                Ok(response) => apply_pane_domain_entries(chunk, &response.entries),
                Err(error) => {
                    tracing::debug!(
                        failure_class = Self::mux_error_public_code(&error),
                        "pane domain annotation unavailable; keeping inferred domains"
                    );
                    return;
                }
            }
        }
    }

    /// Without the vendored mux there is no domain query; panes keep the
    /// domain the listing backend reported or the inferred one.
    #[cfg(not(all(feature = "vendored", unix)))]
    pub async fn annotate_pane_domains_with_cx(
        &self,
        _cx: &crate::cx::Cx,
        _panes: &mut [PaneInfo],
    ) {
    }

    /// Get a specific pane by ID
    ///
    /// Returns the pane info if found, or `WeztermError::PaneNotFound` if not.
    pub async fn get_pane(&self, pane_id: u64) -> Result<PaneInfo> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.get_pane_with_cx(&cx, pane_id).await
    }

    /// Get a specific pane by ID, bound to the caller's asupersync
    /// capability context (ft-xbnl0.2.3 Cx-first entry point).
    ///
    /// Delegates to [`list_panes_with_cx`](Self::list_panes_with_cx)
    /// so the underlying pane listing respects caller Cx, then fills the
    /// pane's owning domain ([`annotate_pane_domains_with_cx`](Self::annotate_pane_domains_with_cx),
    /// one more bounded round trip). A single pane is fetched to act on it:
    /// policy `pane_domains` rules, audit records and robot output must see
    /// the domain the mux reports, not a cwd guess (ft-hr0cw).
    pub async fn get_pane_with_cx(&self, cx: &crate::cx::Cx, pane_id: u64) -> Result<PaneInfo> {
        let panes = self.list_panes_with_cx(cx).await?;
        let mut pane = panes
            .into_iter()
            .find(|p| p.pane_id == pane_id)
            .ok_or(WeztermError::PaneNotFound(pane_id))?;
        self.annotate_pane_domains_with_cx(cx, std::slice::from_mut(&mut pane))
            .await;
        Ok(pane)
    }

    /// Obtain the durable mux UUID and exact current live registration.
    ///
    /// This is a direct-mux-only read: legacy CLI metadata and capture UUIDs
    /// cannot establish live attachment authority. `None` means the backend
    /// has no durable identity; a vanished pane is a `PaneNotFound` error.
    /// The caller supplies authenticated host/route authority separately and
    /// must revalidate this identity at the actual read or effect boundary.
    #[cfg(all(feature = "vendored", unix))]
    pub async fn pane_native_identity_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
    ) -> Result<Option<codec::PaneIdentityV1>> {
        let Some(pool) = self.mux_pool.as_ref() else {
            return Err(WeztermError::CommandFailed(
                "native pane identity requires a direct mux connection".to_string(),
            )
            .into());
        };
        if !self.mux_circuit_guard()? {
            return Err(WeztermError::CircuitOpen { retry_after_ms: 0 }.into());
        }
        match pool.get_pane_identity_with_cx(cx, pane_id).await {
            Ok(response) => {
                self.mux_circuit_record_success();
                match response.outcome {
                    codec::PaneIdentityOutcomeV1::Available { identity, .. } => Ok(Some(identity)),
                    codec::PaneIdentityOutcomeV1::Unavailable => Ok(None),
                    codec::PaneIdentityOutcomeV1::PaneGone => {
                        Err(WeztermError::PaneNotFound(pane_id).into())
                    }
                }
            }
            Err(error) => {
                self.mux_circuit_record_error(&error);
                Err(Self::mux_cancelled_error(
                    "pane_native_identity_with_cx",
                    error,
                ))
            }
        }
    }

    /// Read the existing native pane into one complete browser-protocol image.
    ///
    /// The caller must have a view grant for this authenticated host and exact
    /// registration before calling. The entire read leases one mux connection
    /// and retains the expected identity through every fence; a same-number
    /// replacement cannot become the source. This never spawns a pane,
    /// reparses captured text, or falls back to a different CLI connection.
    #[cfg(all(feature = "web", feature = "vendored", unix))]
    pub async fn terminal_snapshot_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        expected_identity: &codec::PaneIdentityV1,
        scope: frankenterm_terminal_wire::Scope,
        snapshot_id: frankenterm_terminal_wire::WireU64,
    ) -> std::result::Result<
        frankenterm_terminal_wire::FrozenSnapshot,
        crate::web::terminal_projection::TerminalProjectionError,
    > {
        use crate::web::terminal_projection::TerminalProjectionError;

        let pool = self
            .mux_pool
            .as_ref()
            .ok_or(TerminalProjectionError::BackendUnavailable)?;
        if !self
            .mux_circuit_guard()
            .map_err(|_| TerminalProjectionError::BackendUnavailable)?
        {
            return Err(TerminalProjectionError::CircuitOpen);
        }
        match pool
            .get_terminal_snapshot_with_cx(cx, pane_id, expected_identity, scope, snapshot_id)
            .await
        {
            Ok(snapshot) => {
                self.mux_circuit_record_success();
                Ok(snapshot)
            }
            Err(TerminalProjectionError::Native(error)) => {
                let error = crate::vendored::MuxPoolError::Mux(error);
                self.mux_circuit_record_error(&error);
                Err(error.into())
            }
            Err(error) => Err(error),
        }
    }

    /// Get text content from a pane
    ///
    /// # Arguments
    /// * `pane_id` - The pane to read from
    /// * `escapes` - Whether to include escape sequences (useful for capturing color info)
    pub async fn get_text(&self, pane_id: u64, escapes: bool) -> Result<String> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.get_text_with_cx(&cx, pane_id, escapes).await
    }

    /// Get text content from a pane, bound to the caller's asupersync
    /// capability context (ft-xbnl0.2.3 Cx-first entry point).
    ///
    /// The mux-pool fast path leases one connection for a complete source/layout
    /// transaction. Byte-quota refusals reduce chunk size; cancellation remains
    /// bound to the caller and changed snapshots discard all partial text.
    ///
    /// When `escapes == true` the mux path is not used (vendored mux
    /// does not support escape-sequence extraction) and the call
    /// delegates to the explicit-Cx CLI path.
    #[cfg(all(feature = "vendored", unix))]
    pub async fn get_text_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        escapes: bool,
    ) -> Result<String> {
        self.get_text_tail_with_cx(cx, pane_id, escapes, None)
            .await
            .map(|pt| pt.text)
    }

    /// Get text content from a pane, optionally bounded to trailing rows over the wire.
    #[cfg(all(feature = "vendored", unix))]
    pub async fn get_text_tail_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        escapes: bool,
        tail: Option<usize>,
    ) -> Result<MuxPaneText> {
        if let Some(ref pool) = self.mux_pool {
            if escapes {
                tracing::debug!(
                    "mux pool get_text_tail_with_cx does not support escapes; falling back to CLI"
                );
            } else if self.mux_circuit_guard()? {
                use crate::vendored::MuxTextReadResult;
                let capacity_timer = crate::runtime_telemetry::SwarmCapacityStageTimer::start(
                    crate::runtime_telemetry::SwarmCapacityStage::MuxIpc,
                    0,
                );
                let result = pool
                    .get_text_tail_with_cx(cx, pane_id, MAX_CLI_BULK_OUTPUT_BYTES, tail)
                    .await;
                capacity_timer.finish_result(&result);
                match result {
                    Ok(MuxTextReadResult::Text(text)) => {
                        self.mux_circuit_record_success();
                        let original_lines = text.lines().count();
                        let original_bytes = Some(text.len());
                        return Ok(MuxPaneText {
                            text,
                            original_lines,
                            original_bytes,
                            truncated: false,
                        });
                    }
                    Ok(MuxTextReadResult::Bounded {
                        text,
                        original_lines,
                        original_bytes,
                        truncated,
                    }) => {
                        self.mux_circuit_record_success();
                        return Ok(MuxPaneText {
                            text,
                            original_lines,
                            original_bytes,
                            truncated,
                        });
                    }
                    Ok(MuxTextReadResult::OutputTooLarge { len, cap }) => {
                        return Err(WeztermError::OutputTooLarge {
                            command: "mux get-text".to_string(),
                            len,
                            cap,
                        }
                        .into());
                    }
                    Err(error) => {
                        self.mux_circuit_record_error(&error);
                        if !self.mux_error_should_fallback_to_cli_for_client(&error) {
                            return Err(Self::mux_cancelled_error("get_text_tail_with_cx", error));
                        }
                        tracing::debug!(
                            failure_class = Self::mux_error_public_code(&error),
                            "mux pool get_text_tail_with_cx failed; falling back to CLI"
                        );
                    }
                }
            }
        }

        // CLI fallback preserves the caller's Cx through retries and process IO.
        let pane_id_str = pane_id.to_string();
        let mut args = vec!["cli", "get-text", "--pane-id", &pane_id_str];
        if escapes {
            args.push("--escapes");
        }
        let full_text = self
            .run_cli_with_pane_check_retry_with_cx(cx, &args, pane_id)
            .await?;
        Ok(MuxPaneText::from_full_text(full_text, tail))
    }

    /// Stub `get_text_with_cx` for configurations without
    /// vendored+unix+asupersync — delegates to the explicit-Cx CLI path.
    #[cfg(not(all(feature = "vendored", unix)))]
    pub async fn get_text_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        escapes: bool,
    ) -> Result<String> {
        self.get_text_tail_with_cx(cx, pane_id, escapes, None)
            .await
            .map(|pt| pt.text)
    }

    #[cfg(not(all(feature = "vendored", unix)))]
    pub async fn get_text_tail_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        escapes: bool,
        tail: Option<usize>,
    ) -> Result<MuxPaneText> {
        let pane_id_str = pane_id.to_string();
        let mut args = vec!["cli", "get-text", "--pane-id", &pane_id_str];
        if escapes {
            args.push("--escapes");
        }
        let full_text = self
            .run_cli_with_pane_check_retry_with_cx(cx, &args, pane_id)
            .await?;
        Ok(MuxPaneText::from_full_text(full_text, tail))
    }

    /// Get OSC 133 semantic zones from the live mux pane state.
    pub async fn get_semantic_zones(&self, pane_id: u64) -> Result<MuxSemanticSnapshot> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.get_semantic_zones_with_cx(&cx, pane_id).await
    }

    /// Get OSC 133 semantic zones from the live mux pane state.
    #[cfg(all(feature = "vendored", unix))]
    pub async fn get_semantic_zones_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
    ) -> Result<MuxSemanticSnapshot> {
        if let Some(ref pool) = self.mux_pool {
            if !self.mux_circuit_guard()? {
                return Err(WeztermError::CircuitOpen { retry_after_ms: 0 }.into());
            }

            match pool.get_semantic_zones_with_cx(cx, pane_id).await {
                Ok(response) => {
                    if response.zones.len() != response.zone_texts.len() {
                        self.mux_circuit_record_contract_failure();
                        return Err(WeztermError::CommandFailed(format!(
                            "semantic data unavailable for pane {pane_id}: mux returned {} zones but {} texts",
                            response.zones.len(),
                            response.zone_texts.len()
                        ))
                        .into());
                    }
                    let zones = response
                        .zones
                        .into_iter()
                        .zip(response.zone_texts)
                        .map(Into::into)
                        .collect();
                    self.mux_circuit_record_success();
                    return Ok(MuxSemanticSnapshot {
                        zones,
                        last_exit_code: response.last_exit_code,
                    });
                }
                Err(err) => {
                    self.mux_circuit_record_error(&err);
                    if !self.mux_error_should_fallback_to_cli_for_client(&err) {
                        return Err(Self::mux_cancelled_error("get_semantic_zones_with_cx", err));
                    }
                    tracing::debug!(
                        failure_class = Self::mux_error_public_code(&err),
                        "mux pool get_semantic_zones_with_cx failed; no CLI fallback can expose SemanticZone data"
                    );
                }
            }
        }

        Err(WeztermError::CommandFailed(format!(
            "semantic data unavailable for pane {pane_id}: direct mux SemanticZone query is not available"
        ))
        .into())
    }

    /// Stub semantic-zone query for builds without the vendored mux client.
    #[cfg(not(all(feature = "vendored", unix)))]
    #[allow(unknown_lints)]
    #[allow(clippy::unused_async_trait_impl)]
    pub async fn get_semantic_zones_with_cx(
        &self,
        _cx: &crate::cx::Cx,
        pane_id: u64,
    ) -> Result<MuxSemanticSnapshot> {
        Err(WeztermError::CommandFailed(format!(
            "semantic data unavailable for pane {pane_id}: vendored mux support is not enabled"
        ))
        .into())
    }

    /// Read the mux-side tiered scrollback summary for a pane when available.
    ///
    /// This is a best-effort telemetry path used by runtime maintenance. It
    /// deliberately does not fall back to the CLI because `wezterm cli` does
    /// not expose the tiered scrollback status.
    pub async fn pane_tiered_scrollback_summary(
        &self,
        pane_id: u64,
    ) -> Result<PaneTieredScrollbackSummary> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.pane_tiered_scrollback_summary_with_cx(&cx, pane_id)
            .await
    }

    /// Get tiered-scrollback telemetry for a pane under an explicit `&Cx`
    /// (ft-xbnl0.2.3 Cx-first entry point).
    ///
    /// Uses `pool.get_pane_render_changes_with_cx(cx)` so a caller-
    /// cancelled render-changes lookup propagates through to the
    /// underlying `DirectMuxClient::get_pane_render_changes_with_cx`.
    /// Mux circuit-breaker accounting preserved identically.
    ///
    /// Tiered scrollback is a vendored-mux-only capability; the CLI
    /// fallback path surfaces a `CommandFailed` error matching the
    /// legacy [`pane_tiered_scrollback_summary`](Self::pane_tiered_scrollback_summary)
    /// contract.
    #[cfg(all(feature = "vendored", unix))]
    pub async fn pane_tiered_scrollback_summary_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
    ) -> Result<PaneTieredScrollbackSummary> {
        if let Some(ref pool) = self.mux_pool {
            if self.mux_circuit_guard()? {
                match pool.get_pane_render_changes_with_cx(cx, pane_id).await {
                    Ok(changes) => {
                        return self.map_mux_tiered_scrollback_summary(
                            pane_id,
                            changes.tiered_scrollback_status,
                        );
                    }
                    Err(err) => {
                        self.mux_circuit_record_error(&err);
                        if !self.mux_error_should_fallback_to_cli_for_client(&err) {
                            return Err(Self::mux_cancelled_error(
                                "pane_tiered_scrollback_summary_with_cx",
                                err,
                            ));
                        }
                        return Err(Self::mux_tiered_scrollback_unavailable_error(pane_id, &err));
                    }
                }
            }

            return Err(WeztermError::CommandFailed(format!(
                "tiered scrollback telemetry unavailable for pane {pane_id}: vendored mux circuit breaker open and CLI fallback has no tiered scrollback surface"
            ))
            .into());
        }

        // ft-kccj8: keep the "CLI-only backend …" phrase — it is the
        // documented legacy contract (see the doc comment above) and the one
        // stable, greppable diagnostic across vendored and non-vendored
        // builds; the Cx-first refactor had silently dropped it.
        Err(WeztermError::CommandFailed(format!(
            "tiered scrollback telemetry unavailable for pane {pane_id}: CLI-only backend does not expose tiered scrollback status (no mux pool configured)"
        ))
        .into())
    }

    /// Fetch lightweight mux-owned scrollback health for a bounded pane batch.
    ///
    /// The operation avoids `GetPaneRenderChanges` and therefore never
    /// materializes row deltas merely to read health counters. Every currently
    /// compatible peer supports this request; `Ok(None)` is reserved for a
    /// build or platform without a vendored mux pool.
    #[cfg(all(feature = "vendored", unix))]
    pub async fn pane_tiered_scrollback_summaries_bulk_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_ids: &[u64],
    ) -> Result<Option<Vec<PaneTieredScrollbackBatchEntry>>> {
        validate_pane_tiered_scrollback_bulk_request(pane_ids)?;
        let Some(pool) = self.mux_pool.as_ref() else {
            return Ok(None);
        };
        if !self.mux_circuit_guard()? {
            return Err(WeztermError::CircuitOpen { retry_after_ms: 0 }.into());
        }

        let mux_pane_ids = pane_ids
            .iter()
            .map(|pane_id| Self::mux_pane_id(*pane_id, "tiered scrollback bulk status"))
            .collect::<Result<Vec<_>>>()?;
        match pool
            .get_pane_tiered_scrollback_statuses_with_cx(cx, mux_pane_ids)
            .await
        {
            Ok(response) => {
                self.mux_circuit_record_success();
                Ok(Some(tiered_scrollback_batch_entries(
                    response.entries,
                    pane_ids,
                )))
            }
            Err(error) => {
                self.mux_circuit_record_error(&error);
                if !self.mux_error_should_fallback_to_cli_for_client(&error) {
                    return Err(Self::mux_cancelled_error(
                        "pane_tiered_scrollback_summaries_bulk_with_cx",
                        error,
                    ));
                }
                Err(WeztermError::CommandFailed(format!(
                    "tiered scrollback bulk telemetry unavailable: mux failure class {}",
                    Self::mux_error_public_code(&error),
                ))
                .into())
            }
        }
    }

    /// Ask the mux to move a pane batch's resident warm scrollback to the cold
    /// tier. `Ok(None)` when there is no vendored mux pool or the mux predates
    /// the request (codec < 67): the eviction then stays a recommendation.
    #[cfg(all(feature = "vendored", unix))]
    pub async fn evict_warm_scrollback_bulk_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_ids: &[u64],
    ) -> Result<Option<Vec<PaneTieredScrollbackBatchEntry>>> {
        validate_pane_tiered_scrollback_bulk_request(pane_ids)?;
        let Some(pool) = self.mux_pool.as_ref() else {
            return Ok(None);
        };
        if !self.mux_circuit_guard()? {
            return Err(WeztermError::CircuitOpen { retry_after_ms: 0 }.into());
        }
        let mux_pane_ids = pane_ids
            .iter()
            .map(|pane_id| Self::mux_pane_id(*pane_id, "warm scrollback eviction"))
            .collect::<Result<Vec<_>>>()?;
        match pool
            .evict_pane_warm_scrollback_with_cx(cx, mux_pane_ids)
            .await
        {
            Ok(response) => {
                self.mux_circuit_record_success();
                Ok(Some(tiered_scrollback_batch_entries(
                    response.entries,
                    pane_ids,
                )))
            }
            Err(crate::vendored::MuxPoolError::Mux(
                crate::vendored::DirectMuxError::OutboundPduRequiresCodec { .. },
            )) => Ok(None),
            Err(error) => {
                self.mux_circuit_record_error(&error);
                if !self.mux_error_should_fallback_to_cli_for_client(&error) {
                    return Err(Self::mux_cancelled_error(
                        "evict_warm_scrollback_bulk_with_cx",
                        error,
                    ));
                }
                Err(WeztermError::CommandFailed(format!(
                    "warm scrollback eviction failed: mux failure class {}",
                    Self::mux_error_public_code(&error),
                ))
                .into())
            }
        }
    }

    /// Eviction stub for builds without the vendored Unix mux client.
    #[cfg(not(all(feature = "vendored", unix)))]
    #[allow(unknown_lints)]
    #[allow(clippy::unused_async_trait_impl)]
    pub async fn evict_warm_scrollback_bulk_with_cx(
        &self,
        _cx: &crate::cx::Cx,
        pane_ids: &[u64],
    ) -> Result<Option<Vec<PaneTieredScrollbackBatchEntry>>> {
        validate_pane_tiered_scrollback_bulk_request(pane_ids)?;
        Ok(None)
    }

    /// Bulk-status stub for builds without the vendored Unix mux client.
    #[cfg(not(all(feature = "vendored", unix)))]
    #[allow(unknown_lints)]
    #[allow(clippy::unused_async_trait_impl)]
    pub async fn pane_tiered_scrollback_summaries_bulk_with_cx(
        &self,
        _cx: &crate::cx::Cx,
        pane_ids: &[u64],
    ) -> Result<Option<Vec<PaneTieredScrollbackBatchEntry>>> {
        validate_pane_tiered_scrollback_bulk_request(pane_ids)?;
        Ok(None)
    }

    /// Stub `pane_tiered_scrollback_summary_with_cx` for configurations
    /// without vendored+unix+asupersync — delegates to the legacy
    /// method which returns the CLI-unavailable error path.
    #[cfg(not(all(feature = "vendored", unix)))]
    #[allow(unknown_lints)]
    #[allow(clippy::unused_async_trait_impl)]
    pub async fn pane_tiered_scrollback_summary_with_cx(
        &self,
        _cx: &crate::cx::Cx,
        pane_id: u64,
    ) -> Result<PaneTieredScrollbackSummary> {
        Err(WeztermError::CommandFailed(format!(
            "tiered scrollback telemetry unavailable for pane {pane_id}: CLI-only backend does not expose tiered scrollback status"
        ))
        .into())
    }

    /// Send text to a pane using paste mode (default, faster for multi-char input)
    ///
    /// This uses WezTerm's paste mode which is efficient for sending multiple
    /// characters at once. For control characters, use `send_control` instead.
    pub async fn send_text(&self, pane_id: u64, text: &str) -> Result<()> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.send_text_with_cx(&cx, pane_id, text).await
    }

    /// Send text to a pane character by character (no paste mode)
    ///
    /// This is slower but necessary for some applications that don't handle
    /// paste mode well, or for simulating interactive typing.
    pub async fn send_text_no_paste(&self, pane_id: u64, text: &str) -> Result<()> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.send_text_no_paste_with_cx(&cx, pane_id, text).await
    }

    /// Send text with explicit options (paste/newline control).
    ///
    /// Use this when the caller needs to control paste mode and newline behavior
    /// (e.g., `ft send --no-paste --no-newline`).
    pub async fn send_text_with_options(
        &self,
        pane_id: u64,
        text: &str,
        no_paste: bool,
        no_newline: bool,
    ) -> Result<()> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.send_text_with_options_with_cx(&cx, pane_id, text, no_paste, no_newline)
            .await
    }

    /// Send a control character to a pane
    ///
    /// Control characters must be sent with `--no-paste` to work correctly.
    /// Use the constants in the `control` module for common control characters.
    ///
    /// # Example
    /// ```no_run
    /// use frankenterm_core::wezterm::{WeztermClient, control};
    ///
    /// # async fn example() -> frankenterm_core::Result<()> {
    /// let client = WeztermClient::new();
    /// client.send_control(0, control::CTRL_C).await?; // Send interrupt
    /// # Ok(())
    /// # }
    /// ```
    pub async fn send_control(&self, pane_id: u64, control_char: &str) -> Result<()> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.send_control_with_cx(&cx, pane_id, control_char).await
    }

    /// Send Ctrl+C (interrupt) to a pane
    ///
    /// Convenience method for `send_control(pane_id, control::CTRL_C)`.
    pub async fn send_ctrl_c(&self, pane_id: u64) -> Result<()> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.send_ctrl_c_with_cx(&cx, pane_id).await
    }

    /// Send Ctrl+D (EOF) to a pane
    ///
    /// Convenience method for `send_control(pane_id, control::CTRL_D)`.
    pub async fn send_ctrl_d(&self, pane_id: u64) -> Result<()> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.send_ctrl_d_with_cx(&cx, pane_id).await
    }

    /// Cx-first send_text (ft-xbnl0.2.3). Defaults to paste mode + newline.
    /// The mux-pool path uses `pool.send_paste_with_cx(cx)` /
    /// `pool.write_to_pane_with_cx(cx)`. Pane text is never passed through CLI
    /// argv; unavailable direct transport fails closed before mutation.
    pub async fn send_text_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        text: &str,
    ) -> Result<()> {
        self.send_text_impl_with_cx(cx, pane_id, text, false, false)
            .await
    }

    /// Cx-first send_text_no_paste (ft-xbnl0.2.3).
    pub async fn send_text_no_paste_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        text: &str,
    ) -> Result<()> {
        self.send_text_impl_with_cx(cx, pane_id, text, true, false)
            .await
    }

    /// Cx-first send_text_with_options (ft-xbnl0.2.3).
    pub async fn send_text_with_options_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        text: &str,
        no_paste: bool,
        no_newline: bool,
    ) -> Result<()> {
        self.send_text_impl_with_cx(cx, pane_id, text, no_paste, no_newline)
            .await
    }

    /// Cx-first send_control (ft-xbnl0.2.3). Control characters always
    /// use no-paste + no-newline mode.
    pub async fn send_control_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        control_char: &str,
    ) -> Result<()> {
        self.send_text_impl_with_cx(cx, pane_id, control_char, true, true)
            .await
    }

    /// Cx-first send_ctrl_c (ft-xbnl0.2.3).
    pub async fn send_ctrl_c_with_cx(&self, cx: &crate::cx::Cx, pane_id: u64) -> Result<()> {
        self.send_control_with_cx(cx, pane_id, control::CTRL_C)
            .await
    }

    /// Cx-first send_ctrl_d (ft-xbnl0.2.3).
    pub async fn send_ctrl_d_with_cx(&self, cx: &crate::cx::Cx, pane_id: u64) -> Result<()> {
        self.send_control_with_cx(cx, pane_id, control::CTRL_D)
            .await
    }

    // =========================================================================
    // Pane lifecycle commands (wa-4vx.2.3)
    // =========================================================================

    /// Spawn a new root pane/tab using the backend default target.
    ///
    /// # Arguments
    /// * `cwd` - Optional working directory for the new pane
    /// * `domain_name` - Optional domain to spawn in (defaults to local)
    ///
    /// # Returns
    /// The pane ID of the newly spawned pane
    pub async fn spawn(&self, cwd: Option<&str>, domain_name: Option<&str>) -> Result<u64> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.spawn_with_cx(&cx, cwd, domain_name).await
    }

    /// Cx-first [`spawn`] (ft-xbnl0.2.3). Delegates to
    /// [`Self::spawn_targeted_with_cx`] so caller `&Cx` propagates
    /// into the underlying `wezterm cli spawn` invocation.
    pub async fn spawn_with_cx(
        &self,
        cx: &crate::cx::Cx,
        cwd: Option<&str>,
        domain_name: Option<&str>,
    ) -> Result<u64> {
        self.spawn_targeted_with_cx(cx, cwd, domain_name, SpawnTarget::default())
            .await
    }

    /// Spawn a new root pane/tab into a specific window or into a new window.
    pub async fn spawn_targeted(
        &self,
        cwd: Option<&str>,
        domain_name: Option<&str>,
        target: SpawnTarget,
    ) -> Result<u64> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.spawn_targeted_with_cx(&cx, cwd, domain_name, target)
            .await
    }

    /// Cx-first [`spawn_targeted`] (ft-xbnl0.2.3). Threads caller
    /// `&Cx` through [`Self::run_cli_mutation_unsettled_with_cx`] so `wezterm cli spawn`
    /// honors caller cancellation, budget, and virtual time. The argv
    /// construction (window targeting, domain, cwd) is identical to
    /// the legacy path so both variants produce the exact same
    /// command line for the same inputs.
    pub async fn spawn_targeted_with_cx(
        &self,
        cx: &crate::cx::Cx,
        cwd: Option<&str>,
        domain_name: Option<&str>,
        target: SpawnTarget,
    ) -> Result<u64> {
        #[cfg(all(feature = "vendored", unix))]
        if let Some(ref pool) = self.mux_pool {
            // Finish all fallible local request construction before allowing
            // the guard to transition Open -> HalfOpen. A local ID rejection
            // is not a backend probe and must not leave one unsettled.
            let spawn = Self::mux_spawn_request(cwd, domain_name, target)?;
            if self.mux_circuit_guard()? {
                match pool.spawn_v2_with_cx(cx, spawn).await {
                    Ok(response) => {
                        self.mux_circuit_record_success();
                        return Ok(response.pane_id as u64);
                    }
                    Err(e) => {
                        self.mux_circuit_record_error(&e);
                        if !self.mux_error_should_fallback_to_cli_for_client(&e) {
                            return Err(Self::mux_cancelled_error("spawn_targeted_with_cx", e));
                        }
                        tracing::debug!(
                            failure_class = Self::mux_error_public_code(&e),
                            "mux pool spawn_targeted_with_cx failed, falling back to CLI"
                        );
                    }
                }
            }
        }

        let mut args = vec!["cli", "spawn"];

        let window_id_arg;
        if target.new_window {
            args.push("--new-window");
        } else if let Some(window_id) = target.window_id {
            window_id_arg = window_id.to_string();
            args.push("--window-id");
            args.push(&window_id_arg);
        }

        let domain_arg;
        if let Some(domain) = domain_name {
            domain_arg = format!("--domain-name={domain}");
            args.push(&domain_arg);
        }

        let cwd_arg;
        if let Some(dir) = cwd {
            cwd_arg = format!("--cwd={dir}");
            args.push(&cwd_arg);
        }

        let outcome = self
            .run_cli_mutation_unsettled_with_cx(cx, &args, "spawn_targeted")
            .await;
        self.settle_cli_pane_id_mutation("spawn_targeted", outcome)
    }

    /// Split an existing pane
    ///
    /// # Arguments
    /// * `pane_id` - The pane to split from
    /// * `direction` - Direction to split: "left", "right", "top", "bottom"
    /// * `cwd` - Optional working directory for the new pane
    /// * `percent` - Optional percentage of the split (normalized to 1-99)
    ///
    /// # Returns
    /// The pane ID of the newly created pane
    pub async fn split_pane(
        &self,
        pane_id: u64,
        direction: SplitDirection,
        cwd: Option<&str>,
        percent: Option<u8>,
    ) -> Result<u64> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.split_pane_with_cx(&cx, pane_id, direction, cwd, percent)
            .await
    }

    /// Cx-first [`split_pane`] (ft-xbnl0.2.3). Threads caller `&Cx`
    /// through the unsettled mutation runner, pane-error mapping, and final
    /// receipt settlement so `wezterm cli split-pane` honors cancellation,
    /// budget, virtual time, and exactly-once circuit-breaker accounting. The
    /// argv construction (direction flag, cwd, percent normalization to 1-99) is
    /// identical to the legacy path so both variants produce the exact same
    /// command line for the same inputs.
    pub async fn split_pane_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        direction: SplitDirection,
        cwd: Option<&str>,
        percent: Option<u8>,
    ) -> Result<u64> {
        frankenterm_core_replay_types::simulation_guard::SimulationGuard::assert_not_simulating(
            "wezterm::WeztermClient::split_pane_with_cx",
        );
        #[cfg(all(feature = "vendored", unix))]
        if let Some(ref pool) = self.mux_pool {
            // As with spawn, local protocol conversion must settle before the
            // breaker admits a transport probe.
            let split = Self::mux_split_request(pane_id, direction, cwd, percent)?;
            if self.mux_circuit_guard()? {
                match pool.split_pane_with_cx(cx, split).await {
                    Ok(response) => {
                        self.mux_circuit_record_success();
                        return Ok(response.pane_id as u64);
                    }
                    Err(e) => {
                        self.mux_circuit_record_error(&e);
                        if !self.mux_error_should_fallback_to_cli_for_client(&e) {
                            return Err(Self::mux_cancelled_error("split_pane_with_cx", e));
                        }
                        tracing::debug!(
                            failure_class = Self::mux_error_public_code(&e),
                            "mux pool split_pane_with_cx failed, falling back to CLI"
                        );
                    }
                }
            }
        }

        let pane_id_str = pane_id.to_string();
        let mut args = vec!["cli", "split-pane", "--pane-id", &pane_id_str];

        let dir_flag = match direction {
            SplitDirection::Left => "--left",
            SplitDirection::Right => "--right",
            SplitDirection::Top => "--top",
            SplitDirection::Bottom => "--bottom",
        };
        args.push(dir_flag);

        let cwd_arg;
        if let Some(dir) = cwd {
            cwd_arg = format!("--cwd={dir}");
            args.push(&cwd_arg);
        }

        let percent_arg;
        if let Some(pct) = percent {
            let normalized = normalize_split_percent(pct);
            percent_arg = format!("--percent={normalized}");
            args.push(&percent_arg);
        }

        let outcome = self
            .run_cli_mutation_unsettled_with_cx(cx, &args, "split_pane")
            .await;
        debug_assert_eq!(
            Self::cli_object_from_args(&args),
            Some(MuxObjectIdentity {
                kind: MuxObjectKind::Pane,
                id: pane_id,
            })
        );
        self.settle_cli_pane_id_mutation("split_pane", outcome)
    }

    /// Activate (focus) a specific pane
    ///
    /// # Arguments
    /// * `pane_id` - The pane to activate
    pub async fn activate_pane(&self, pane_id: u64) -> Result<()> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.activate_pane_with_cx(&cx, pane_id).await
    }

    /// Cx-first [`activate_pane`] (ft-xbnl0.2.3). Threads caller `&Cx`
    /// through [`Self::run_cli_mutation_with_pane_check_with_cx`] so the
    /// underlying `wezterm cli activate-pane` invocation honors
    /// cancellation, budget, and virtual time from the caller's
    /// context rather than the ambient thread-local one.
    pub async fn activate_pane_with_cx(&self, cx: &crate::cx::Cx, pane_id: u64) -> Result<()> {
        frankenterm_core_replay_types::simulation_guard::SimulationGuard::assert_not_simulating(
            "wezterm::WeztermClient::activate_pane_with_cx",
        );
        let pane_id_str = pane_id.to_string();
        let args = ["cli", "activate-pane", "--pane-id", &pane_id_str];
        self.run_cli_mutation_with_pane_check_with_cx(cx, &args, pane_id, "activate_pane")
            .await?;
        Ok(())
    }

    /// Get the pane ID in a specific direction from the current pane
    ///
    /// # Arguments
    /// * `pane_id` - The reference pane
    /// * `direction` - Direction to look: "left", "right", "up", "down"
    ///
    /// # Returns
    /// The pane ID in the specified direction, or None if no pane exists there
    pub async fn get_pane_direction(
        &self,
        pane_id: u64,
        direction: MoveDirection,
    ) -> Result<Option<u64>> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.get_pane_direction_with_cx(&cx, pane_id, direction)
            .await
    }

    /// Get the pane ID in a specific direction under an explicit `&Cx`
    /// (ft-xbnl0.2.3 Cx-first entry point).
    ///
    /// Uses [`get_pane_with_cx`](Self::get_pane_with_cx) and
    /// [`list_panes_with_cx`](Self::list_panes_with_cx) so the source
    /// pane lookup and full pane enumeration both respect caller Cx.
    /// The neighbor-selection geometry is a pure function
    /// ([`find_neighbor_pane`]) so the legacy and Cx paths produce
    /// bit-for-bit identical neighbor decisions.
    pub async fn get_pane_direction_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        direction: MoveDirection,
    ) -> Result<Option<u64>> {
        let source_pane = self.get_pane_with_cx(cx, pane_id).await?;
        let all_panes = self.list_panes_with_cx(cx).await?;
        Ok(find_neighbor_pane(&source_pane, &all_panes, direction))
    }

    /// Kill (close) a pane
    ///
    /// # Arguments
    /// * `pane_id` - The pane to kill
    pub async fn kill_pane(&self, pane_id: u64) -> Result<()> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.kill_pane_with_cx(&cx, pane_id).await
    }

    /// Cx-first [`kill_pane`] (ft-xbnl0.2.3). Threads caller `&Cx`
    /// through [`Self::run_cli_mutation_with_pane_check_with_cx`] so the
    /// `wezterm cli kill-pane` subprocess honors caller cancellation,
    /// budget, and virtual time.
    pub async fn kill_pane_with_cx(&self, cx: &crate::cx::Cx, pane_id: u64) -> Result<()> {
        frankenterm_core_replay_types::simulation_guard::SimulationGuard::assert_not_simulating(
            "wezterm::WeztermClient::kill_pane_with_cx",
        );
        let pane_id_str = pane_id.to_string();
        let args = ["cli", "kill-pane", "--pane-id", &pane_id_str];
        self.run_cli_mutation_with_pane_check_with_cx(cx, &args, pane_id, "kill_pane")
            .await?;
        Ok(())
    }

    /// Zoom or unzoom a pane
    ///
    /// # Arguments
    /// * `pane_id` - The pane to zoom/unzoom
    /// * `zoom` - Whether to zoom (true) or unzoom (false)
    pub async fn zoom_pane(&self, pane_id: u64, zoom: bool) -> Result<()> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.zoom_pane_with_cx(&cx, pane_id, zoom).await
    }

    /// Cx-first [`zoom_pane`] (ft-xbnl0.2.3). Threads caller `&Cx`
    /// through [`Self::run_cli_mutation_with_pane_check_with_cx`] so the
    /// `wezterm cli zoom-pane` subprocess honors caller cancellation,
    /// budget, and virtual time. The `--unzoom` arg selection logic is
    /// identical to the legacy path.
    pub async fn zoom_pane_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        zoom: bool,
    ) -> Result<()> {
        let pane_id_str = pane_id.to_string();
        let mut args = vec!["cli", "zoom-pane", "--pane-id", &pane_id_str];
        if !zoom {
            args.push("--unzoom");
        }
        self.run_cli_mutation_with_pane_check_with_cx(cx, &args, pane_id, "zoom_pane")
            .await?;
        Ok(())
    }

    /// Parse a pane ID from CLI output
    ///
    /// WezTerm spawn/split-pane returns just the pane ID as a number.
    fn parse_pane_id(output: &str) -> Result<u64> {
        output.trim().parse::<u64>().map_err(|_| {
            // CLI output is an untrusted transport payload. Do not copy it
            // into an error that can reach logs or operator-facing responses.
            WeztermError::ParseError("CLI returned an invalid pane ID".to_string()).into()
        })
    }

    /// Cx-first `send_text_impl` (ft-xbnl0.2.3). The mux-pool path uses
    /// `pool.write_to_pane_with_cx(cx)` / `pool.send_paste_with_cx(cx)`.
    /// The legacy CLI accepts pane text only as a positional argument, which
    /// exposes arbitrary user input in subprocess argv. There is therefore no
    /// CLI fallback for this operation: unavailable direct transport fails
    /// closed with finite `NotApplied` authority and never constructs a child
    /// command containing `text`.
    #[cfg(all(feature = "vendored", unix))]
    async fn send_text_impl_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        text: &str,
        no_paste: bool,
        no_newline: bool,
    ) -> Result<()> {
        frankenterm_core_replay_types::simulation_guard::SimulationGuard::assert_not_simulating(
            "wezterm::WeztermClient::send_text_impl_with_cx",
        );
        if let Some(ref pool) = self.mux_pool {
            if !self.mux_circuit_guard()? {
                tracing::debug!("mux connection circuit open; CLI pane-input fallback disabled");
            } else {
                let data = if no_newline {
                    text.to_string()
                } else {
                    format!("{text}\n")
                };
                let pool_result = if no_paste {
                    pool.write_to_pane_with_cx(cx, pane_id, data.into_bytes())
                        .await
                        .map(|_| ())
                } else {
                    let (body, submit) = split_paste_submit(&data);
                    if !submit {
                        pool.send_paste_with_cx(cx, pane_id, data).await.map(|_| ())
                    } else {
                        // An app with bracketed paste enabled (agent composers,
                        // zsh) inserts a pasted newline instead of submitting,
                        // so paste the body and type the Enter after it. The
                        // paste is acknowledged only once committed to the pane,
                        // which keeps the Enter behind it.
                        let pasted = if body.is_empty() {
                            Ok(())
                        } else {
                            pool.send_paste_with_cx(cx, pane_id, body.to_string())
                                .await
                                .map(|_| ())
                        };
                        match pasted {
                            Ok(()) => {
                                // Claude Code folds an Enter that arrives right
                                // behind a multi-line paste into the paste.
                                pause_before_paste_submit(cx, body, false).await;
                                match pool
                                    .write_to_pane_with_cx(cx, pane_id, b"\r".to_vec())
                                    .await
                                {
                                    Ok(_) => Ok(()),
                                    Err(error) if !body.is_empty() => {
                                        // The body is already in the pane. Even
                                        // a proven refusal of Enter cannot
                                        // certify that this composite send had
                                        // no effect, or authorize replaying it.
                                        // Preserve the original transport's
                                        // health evidence before promoting the
                                        // whole operation's effect certainty.
                                        self.mux_circuit_record_error(&error);
                                        return Err(WeztermError::MuxRejection(
                                            MuxRejection::indeterminate(
                                                MuxOperation::SendText,
                                                Some(MuxObjectIdentity {
                                                    kind: MuxObjectKind::Pane,
                                                    id: pane_id,
                                                }),
                                            ),
                                        )
                                        .into());
                                    }
                                    Err(error) => Err(error),
                                }
                            }
                            Err(e) => Err(e),
                        }
                    }
                };
                match pool_result {
                    Ok(()) => {
                        self.mux_circuit_record_success();
                        return Ok(());
                    }
                    Err(e) => {
                        self.mux_circuit_record_error(&e);
                        if !self.mux_error_should_fallback_to_cli_for_client(&e) {
                            return Err(Self::mux_cancelled_error("send_text_with_cx", e));
                        }
                        tracing::debug!(
                            failure_class = Self::mux_error_public_code(&e),
                            "mux pool send_with_cx failed; CLI pane-input fallback disabled"
                        );
                    }
                }
            }
        }
        Self::reject_cli_pane_input_fallback()
    }

    /// Stub `send_text_impl_with_cx` for configurations without
    /// vendored+unix+asupersync. The legacy CLI cannot carry pane input over
    /// bounded stdin, so this path fails closed before subprocess construction.
    // Keep the receiver identical to the vendored implementation so every
    // public send path has one cfg-invariant, method-call-shaped dispatch.
    #[allow(clippy::unused_self)]
    #[cfg(not(all(feature = "vendored", unix)))]
    fn send_text_impl_with_cx(
        &self,
        _cx: &crate::cx::Cx,
        _pane_id: u64,
        _text: &str,
        _no_paste: bool,
        _no_newline: bool,
    ) -> impl Future<Output = Result<()>> {
        frankenterm_core_replay_types::simulation_guard::SimulationGuard::assert_not_simulating(
            "wezterm::WeztermClient::send_text_impl_with_cx",
        );
        std::future::ready(Self::reject_cli_pane_input_fallback())
    }

    fn reject_cli_pane_input_fallback() -> Result<()> {
        Err(
            WeztermError::MuxRejection(MuxRejection::backend_failure(MuxOperation::SendText))
                .into(),
        )
    }

    /// Run a CLI command with pane-specific error handling under an explicit
    /// capability context. Threads `cx` through [`Self::run_cli_with_cx`] and applies the
    /// same pane-level error mapping so `PaneNotFound` is surfaced
    /// consistently across all callers.
    async fn run_cli_with_pane_check_with_cx(
        &self,
        cx: &crate::cx::Cx,
        args: &[&str],
        pane_id: u64,
    ) -> Result<String> {
        debug_assert_eq!(
            Self::cli_object_from_args(args),
            Some(MuxObjectIdentity {
                kind: MuxObjectKind::Pane,
                id: pane_id,
            })
        );
        self.run_cli_with_cx(cx, args).await
    }

    fn cli_object_from_args(args: &[&str]) -> Option<MuxObjectIdentity> {
        args.windows(2).find_map(|pair| match pair {
            ["--pane-id", value] => value.parse::<u64>().ok().map(|id| MuxObjectIdentity {
                kind: MuxObjectKind::Pane,
                id,
            }),
            _ => None,
        })
    }

    fn cli_read_operation_from_args(args: &[&str]) -> MuxOperation {
        if args.contains(&"list") {
            MuxOperation::ListPanes
        } else if args.contains(&"get-text") {
            MuxOperation::ReadPaneText
        } else {
            MuxOperation::UnknownRequest
        }
    }

    /// Mutation counterpart to [`Self::run_cli_with_pane_check_with_cx`].
    /// Explicit pane rejection remains `PaneNotFound`; every response-loss
    /// class after subprocess admission stays indeterminate and is never
    /// rewritten as retry-safe cancellation.
    async fn run_cli_mutation_with_pane_check_with_cx(
        &self,
        cx: &crate::cx::Cx,
        args: &[&str],
        pane_id: u64,
        operation: &'static str,
    ) -> Result<String> {
        let outcome = self
            .run_cli_mutation_unsettled_with_cx(cx, args, operation)
            .await;
        debug_assert_eq!(
            Self::cli_object_from_args(args),
            Some(MuxObjectIdentity {
                kind: MuxObjectKind::Pane,
                id: pane_id,
            })
        );
        Self::record_cli_mutation_evidence(
            outcome.circuit.as_ref().unwrap_or(&self.circuit_breaker),
            outcome.circuit_evidence,
        );
        outcome.result
    }

    /// Run a WezTerm CLI command with an explicit capability context. Binds
    /// the subprocess timeout to the provided `Cx` via
    /// `Command::output_with_cx_timeout`, so the deadline is owned by the
    /// process supervisor and a timeout cannot return before the child has
    /// been terminated and reaped. Direct cancellation is propagated by the
    /// same call and is re-checked immediately after the await before
    /// subprocess output is admitted.
    ///
    /// Mirrors the pattern in [`crate::cass::CassClient::run_with_cx`] and
    /// [`crate::caut::CautClient::run_with_cx`]. Pre-flight socket-path
    /// check and post-execution error categorization are centralized in
    /// [`Self::finalize_cli_output`].
    async fn run_cli_with_cx(&self, cx: &crate::cx::Cx, args: &[&str]) -> Result<String> {
        let client = self.for_cli_operation()?;
        client
            .run_cli_effect_with_cx(
                cx,
                args,
                CliEffect::ReadOnly {
                    operation: Self::cli_read_operation_from_args(args),
                    object: Self::cli_object_from_args(args),
                },
            )
            .await
            .0
    }

    /// Execute a non-idempotent CLI command without fabricating retry safety.
    ///
    /// A pre-spawn checkpoint, missing socket, missing executable, or denied
    /// executable proves the mutation was not admitted. Once process execution
    /// is admitted, timeout/cancellation/I/O loss and non-authoritative command
    /// failure becomes a finite indeterminate [`WeztermError::MuxRejection`]. A successful
    /// subprocess response is authoritative and is not overwritten by a Cx
    /// cancellation that races after completion.
    async fn run_cli_mutation_unsettled_with_cx(
        &self,
        cx: &crate::cx::Cx,
        args: &[&str],
        operation: &'static str,
    ) -> CliMutationOutcome<String> {
        // Mutation calls are guarded exactly once but never retried. Preserve
        // admission/response provenance so late caller cancellation cannot
        // overwrite an already-authoritative backend failure.
        if cx.checkpoint().is_err() {
            return CliMutationOutcome {
                result: Err(wezterm_cx_error(
                    cx,
                    "wezterm cli mutation",
                    "capability checkpoint failed before circuit admission",
                )),
                circuit_evidence: CliMutationCircuitEvidence::Ignore,
                circuit: None,
            };
        }
        let client = match self.for_cli_operation() {
            Ok(client) => client,
            Err(error) => {
                return CliMutationOutcome {
                    result: Err(error),
                    circuit_evidence: CliMutationCircuitEvidence::Ignore,
                    circuit: None,
                };
            }
        };
        if let Err(error) = client.circuit_guard() {
            return CliMutationOutcome {
                result: Err(error),
                circuit_evidence: CliMutationCircuitEvidence::Ignore,
                circuit: None,
            };
        }
        let (result, circuit_evidence) = client
            .run_cli_effect_with_cx(
                cx,
                args,
                CliEffect::Mutation {
                    operation: MuxOperation::from_cli_operation(operation),
                    object: Self::cli_object_from_args(args),
                },
            )
            .await;
        CliMutationOutcome {
            result,
            // A mutation effect always returns provenance. If a future edit
            // violates that private invariant, fail closed for backend health
            // instead of leaving a half-open probe unsettled.
            circuit_evidence: circuit_evidence
                .unwrap_or(CliMutationCircuitEvidence::BackendFailure),
            circuit: Some(Arc::clone(&client.circuit_breaker)),
        }
    }

    async fn run_cli_effect_with_cx(
        &self,
        cx: &crate::cx::Cx,
        args: &[&str],
        effect: CliEffect,
    ) -> (Result<String>, Option<CliMutationCircuitEvidence>) {
        use crate::runtime_async::process::Command;

        if cx.checkpoint().is_err() {
            return Self::cli_effect_result(
                effect,
                Err(wezterm_cx_error(
                    cx,
                    "wezterm cli",
                    "capability checkpoint failed before subprocess spawn",
                )),
                CliMutationCircuitEvidence::Ignore,
            );
        }
        let capture_contract = CliCaptureContract::for_args(args);
        let guarded_args = match no_auto_start_cli_args(args) {
            Ok(args) => args,
            Err(error) => {
                return Self::cli_effect_result(
                    effect,
                    Err(error.into()),
                    CliMutationCircuitEvidence::Ignore,
                );
            }
        };

        let Some(binding) = self.cli_binding.as_ref() else {
            return Self::cli_effect_result(
                effect,
                Err(WeztermError::CommandFailed(
                    "CLI transport was not bound before admission".to_string(),
                )
                .into()),
                CliMutationCircuitEvidence::Ignore,
            );
        };
        if let Some(ref socket) = self.socket_path {
            if socket.is_empty() || !binding.socket.as_ref().is_some_and(|path| path.exists()) {
                return Self::cli_effect_result(
                    effect,
                    Err(WeztermError::SocketNotFound(socket.clone()).into()),
                    CliMutationCircuitEvidence::BackendFailure,
                );
            }
        }
        let mut cmd = Command::new(&binding.binary);
        // `--no-auto-start` is a subcommand-level flag on `cli`, not a
        // top-level flag; insert it immediately after `cli` (ft-dvgzi.1.1).
        cmd.args(guarded_args);
        cmd.kill_on_drop(true);
        cmd.stdout_limit(capture_contract.stdout_limit);
        cmd.stderr_limit(MAX_CLI_ERROR_OUTPUT_BYTES);

        if let Some(socket) = binding.socket.as_ref() {
            cmd.env("WEZTERM_UNIX_SOCKET", socket);
        } else {
            cmd.env_remove("WEZTERM_UNIX_SOCKET");
        }
        if let Some(path) = binding.path.as_ref() {
            cmd.env("PATH", path);
        } else {
            cmd.env_remove("PATH");
        }
        cmd.current_dir(&binding.directory);

        let timeout_duration = Duration::from_secs(self.timeout_secs);
        // The deadline belongs to the process supervisor, not to an outer
        // timeout. An outer timeout returns as soon as the future is dropped,
        // which leaves the terminate-and-reap to a best-effort cleanup that can
        // give up with the leader unreaped: every timed-out `wezterm cli` call
        // then left a defunct child behind. A watcher whose mux has exited
        // times one out per poll, and nine of them once exhausted the process
        // table on a developer machine (ft-yykm1).
        let output = match cmd.output_with_cx_timeout(cx, timeout_duration).await {
            Ok(output) => output,
            Err(error) if error.kind() != std::io::ErrorKind::TimedOut => {
                if effect.is_mutation() {
                    // NotFound/PermissionDenied are spawn-time failures for
                    // this command surface and prove no backend mutation ran.
                    // Every other I/O failure may follow child admission.
                    if cx.checkpoint().is_ok()
                        && matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                        )
                    {
                        return Self::cli_effect_result(
                            effect,
                            Err(Self::categorize_io_error(&error).into()),
                            CliMutationCircuitEvidence::BackendFailure,
                        );
                    }
                    let circuit_evidence = if cx.checkpoint().is_ok() {
                        CliMutationCircuitEvidence::BackendFailure
                    } else {
                        CliMutationCircuitEvidence::Ignore
                    };
                    return Self::cli_effect_result(
                        effect,
                        Err(WeztermError::MuxRejection(MuxRejection::indeterminate(
                            effect.operation(),
                            effect.object(),
                        ))
                        .into()),
                        circuit_evidence,
                    );
                }
                if cx.checkpoint().is_err() {
                    return Self::cli_effect_result(
                        effect,
                        Err(wezterm_cx_error(
                            cx,
                            "wezterm cli",
                            "capability checkpoint failed while awaiting subprocess",
                        )),
                        CliMutationCircuitEvidence::Ignore,
                    );
                }
                return Self::cli_effect_result(
                    effect,
                    Err(Self::categorize_cli_capture_error(&error, capture_contract).into()),
                    CliMutationCircuitEvidence::Ignore,
                );
            }
            Err(_) => {
                // Timed out: the supervisor has already terminated the process
                // group and settled its cleanup before returning here.
                if effect.is_mutation() {
                    let circuit_evidence = if cx.checkpoint().is_ok() {
                        CliMutationCircuitEvidence::BackendFailure
                    } else {
                        CliMutationCircuitEvidence::Ignore
                    };
                    return Self::cli_effect_result(
                        effect,
                        Err(WeztermError::MuxRejection(MuxRejection::indeterminate(
                            effect.operation(),
                            effect.object(),
                        ))
                        .into()),
                        circuit_evidence,
                    );
                }
                if cx.checkpoint().is_err() {
                    return Self::cli_effect_result(
                        effect,
                        Err(wezterm_cx_error(
                            cx,
                            "wezterm cli",
                            "capability timeout failed while awaiting subprocess",
                        )),
                        CliMutationCircuitEvidence::Ignore,
                    );
                }
                return Self::cli_effect_result(
                    effect,
                    Err(WeztermError::MuxRejection(MuxRejection::deadline_exceeded(
                        effect.operation(),
                    ))
                    .into()),
                    CliMutationCircuitEvidence::Ignore,
                );
            }
        };

        let result = Self::finalize_cli_effect_after_wait(cx, effect, output);
        let circuit_evidence = Self::completed_cli_mutation_circuit_evidence(&result);
        Self::cli_effect_result(effect, result, circuit_evidence)
    }

    fn cli_effect_result(
        effect: CliEffect,
        result: Result<String>,
        mutation_circuit_evidence: CliMutationCircuitEvidence,
    ) -> (Result<String>, Option<CliMutationCircuitEvidence>) {
        let circuit_evidence = match effect {
            CliEffect::ReadOnly { .. } => None,
            CliEffect::Mutation { .. } => Some(mutation_circuit_evidence),
        };
        (result, circuit_evidence)
    }

    fn completed_cli_mutation_circuit_evidence(
        result: &Result<String>,
    ) -> CliMutationCircuitEvidence {
        match result {
            Ok(_) => CliMutationCircuitEvidence::SuccessfulResponse,
            Err(crate::Error::Wezterm(WeztermError::MuxRejection(rejection)))
                if matches!(
                    rejection.code,
                    MuxRejectionCode::BackendFailure
                        | MuxRejectionCode::IndeterminateMutation
                        | MuxRejectionCode::UnknownFuture
                ) =>
            {
                CliMutationCircuitEvidence::BackendFailure
            }
            Err(crate::Error::Wezterm(WeztermError::MuxRejection(_))) => {
                CliMutationCircuitEvidence::SuccessfulResponse
            }
            Err(_) => CliMutationCircuitEvidence::BackendFailure,
        }
    }

    fn finalize_cli_effect_after_wait(
        cx: &crate::cx::Cx,
        effect: CliEffect,
        output: std::process::Output,
    ) -> Result<String> {
        if !effect.is_mutation() {
            cx.checkpoint().map_err(|_| {
                wezterm_cx_error(
                    cx,
                    "wezterm cli",
                    "capability checkpoint failed after subprocess completion",
                )
            })?;
        }

        match effect {
            CliEffect::ReadOnly { .. } => Self::finalize_cli_output(output, effect),
            CliEffect::Mutation { .. } => Self::finalize_cli_mutation_output(output, effect),
        }
    }

    /// Shared post-timeout validation: checks exit status, stderr
    /// (truncated safely on char boundaries), and maps common error
    /// strings to structured variants.
    fn finalize_cli_output(output: std::process::Output, effect: CliEffect) -> Result<String> {
        if !output.status.success() {
            let stderr_full =
                crate::runtime_async::process::decode_captured_bytes_lossy(output.stderr);
            let stderr_str = if stderr_full.len() > MAX_CLI_ERROR_OUTPUT_BYTES {
                // Truncate at a char boundary to avoid splitting multi-byte characters
                let mut end = MAX_CLI_ERROR_OUTPUT_BYTES;
                while !stderr_full.is_char_boundary(end) && end > 0 {
                    end -= 1;
                }
                stderr_full[..end].to_string()
            } else {
                stderr_full
            };

            if let Some(rejection) = Self::parse_cli_mux_rejection(&stderr_str, effect) {
                return Err(WeztermError::MuxRejection(rejection).into());
            }

            if Self::stderr_is_pane_not_found(&stderr_str)
                && let Some(MuxObjectIdentity {
                    kind: MuxObjectKind::Pane,
                    id,
                }) = effect.object()
            {
                return Err(WeztermError::MuxRejection(MuxRejection::pane_not_found(
                    effect.operation(),
                    id,
                ))
                .into());
            }
            let rejection = if effect.is_mutation() {
                MuxRejection::indeterminate(effect.operation(), effect.object())
            } else {
                MuxRejection::backend_failure(effect.operation())
            };
            return Err(WeztermError::MuxRejection(rejection).into());
        }

        Ok(crate::runtime_async::process::decode_captured_bytes_lossy(
            output.stdout,
        ))
    }

    fn parse_cli_mux_rejection(stderr: &str, cli_effect: CliEffect) -> Option<MuxRejection> {
        const PREFIX: &str = "FRANKENTERM_MUX_ERROR_V1";

        let payload = stderr
            .lines()
            .find_map(|line| line.find(PREFIX).map(|start| &line[start..]))?;
        let unknown = || MuxRejection {
            code: MuxRejectionCode::UnknownFuture,
            operation: cli_effect.operation(),
            object: None,
            effect: MuxEffectCertainty::UnknownFuture,
            retry: MuxRetryAuthority::UnknownFuture,
        };
        let parsed = (|| {
            let mut fields = payload.split_ascii_whitespace();
            if fields.next()? != PREFIX {
                return None;
            }
            let request_ident = fields
                .next()?
                .strip_prefix("request_ident=")?
                .parse::<u64>()
                .ok()?;
            let response_request_ident = fields
                .next()?
                .strip_prefix("response_request_ident=")?
                .parse::<u64>()
                .ok()?;
            let operation = fields.next()?.strip_prefix("operation=")?;
            if !Self::cli_mux_method_matches_operation(operation, cli_effect.operation()) {
                return None;
            }
            let code = match fields.next()?.strip_prefix("code=")? {
                "pane_not_found" => MuxRejectionCode::PaneNotFound,
                "tab_not_found" => MuxRejectionCode::TabNotFound,
                "window_not_found" => MuxRejectionCode::WindowNotFound,
                "domain_not_found" => MuxRejectionCode::DomainNotFound,
                "invalid_request" => MuxRejectionCode::InvalidRequest,
                "policy_rejected" => MuxRejectionCode::PolicyRejected,
                "cancelled" => MuxRejectionCode::Cancelled,
                "deadline_exceeded" => MuxRejectionCode::DeadlineExceeded,
                "quota_exceeded" => MuxRejectionCode::QuotaExceeded,
                "backend_failure" => MuxRejectionCode::BackendFailure,
                "indeterminate_mutation" => MuxRejectionCode::IndeterminateMutation,
                "resource_busy" => MuxRejectionCode::ResourceBusy,
                "unknown_future" => MuxRejectionCode::UnknownFuture,
                _ => return None,
            };
            let object = match fields.next()?.strip_prefix("object=")? {
                "none" => None,
                value => {
                    let (kind, id) = value.split_once(':')?;
                    let kind = match kind {
                        "pane" => MuxObjectKind::Pane,
                        "tab" => MuxObjectKind::Tab,
                        "window" => MuxObjectKind::Window,
                        "domain" => MuxObjectKind::Domain,
                        _ => return None,
                    };
                    Some(MuxObjectIdentity {
                        kind,
                        id: id.parse::<u64>().ok()?,
                    })
                }
            };
            let effect = match fields.next()?.strip_prefix("effect=")? {
                "not_applied" => MuxEffectCertainty::NotApplied,
                "indeterminate" => MuxEffectCertainty::Indeterminate,
                "unknown_future" => MuxEffectCertainty::UnknownFuture,
                _ => return None,
            };
            let retry = match fields.next()?.strip_prefix("retry=")? {
                "never" => MuxRetryAuthority::Never,
                "safe_after_backoff" => MuxRetryAuthority::SafeAfterBackoff,
                "reconcile_before_retry" => MuxRetryAuthority::ReconcileBeforeRetry,
                "unknown_future" => MuxRetryAuthority::UnknownFuture,
                _ => return None,
            };
            if fields.next().is_some()
                || request_ident == 0
                || request_ident != response_request_ident
            {
                return None;
            }
            let rejection = MuxRejection {
                code,
                operation: cli_effect.operation(),
                object,
                effect,
                retry,
            };
            rejection.has_consistent_authority().then_some(rejection)
        })();
        Some(parsed.unwrap_or_else(unknown))
    }

    fn cli_mux_method_matches_operation(method: &str, operation: MuxOperation) -> bool {
        matches!(
            (method, operation),
            ("ping", MuxOperation::ProtocolHandshake)
                | (
                    "list_panes"
                        | "list_panes_coherent"
                        | "list_panes_ordered_v1"
                        | "list_panes_tab_stacks",
                    MuxOperation::ListPanes
                )
                | (
                    "get_pane_tiered_scrollback_statuses",
                    MuxOperation::ReadTieredScrollbackStatus
                )
                | ("spawn_v2", MuxOperation::Spawn)
                | ("split_pane", MuxOperation::SplitPane)
                | ("move_pane_to_new_tab", MuxOperation::MovePaneToNewTab)
                | (
                    "get_pane_render_changes" | "get_pane_render_delivery_v1",
                    MuxOperation::ReadRenderChanges
                )
                | (
                    "render_application_result_v1" | "render_application_result",
                    MuxOperation::ReportRenderApplicationResult
                )
                | ("get_lines", MuxOperation::ReadPaneText)
                | (
                    "capture_selection_anchor",
                    MuxOperation::CaptureSelectionAnchor
                )
                | (
                    "resolve_selection_anchor",
                    MuxOperation::ResolveSelectionAnchor
                )
                | (
                    "release_selection_anchor",
                    MuxOperation::ReleaseSelectionAnchor
                )
                | ("get_dimensions", MuxOperation::ReadPaneRenderableDimensions)
                | ("get_semantic_zones", MuxOperation::ReadSemanticZones)
                | ("get_pane_user_vars_v1", MuxOperation::ReadPaneUserVars)
                | ("write_to_pane" | "send_paste", MuxOperation::SendText)
                | ("resize", MuxOperation::ResizePane)
                | ("adjust_pane_size", MuxOperation::AdjustPaneSize)
                | ("create_floating_pane", MuxOperation::CreateFloatingPane)
                | ("move_floating_pane", MuxOperation::MoveFloatingPane)
                | ("set_floating_pane_z", MuxOperation::SetFloatingPaneZ)
                | ("toggle_floating_pane", MuxOperation::ToggleFloatingPane)
                | ("remove_floating_pane", MuxOperation::RemoveFloatingPane)
                | ("swap_to_layout", MuxOperation::SwapLayout)
                | ("set_layout_cycle", MuxOperation::SetLayoutCycle)
                | ("cycle_stack", MuxOperation::CycleStack)
                | ("select_stack_pane", MuxOperation::SelectStackPane)
                | (
                    "update_pane_constraints",
                    MuxOperation::UpdatePaneConstraints
                )
                | (
                    "activate_pane_direction" | "set_focused_pane_id",
                    MuxOperation::ActivatePane
                )
                | ("kill_pane", MuxOperation::KillPane)
                | ("set_zoomed", MuxOperation::SetPaneZoomed)
                | ("set_tab_title", MuxOperation::SetTabTitle)
                | ("set_window_title", MuxOperation::SetWindowTitle)
                | ("set_window_workspace", MuxOperation::SetWindowWorkspace)
                | ("reorder_window_tabs_v1", MuxOperation::ReorderWindowTabs)
                | ("set_active_workspace", MuxOperation::SetActiveWorkspace)
                | ("rename_workspace", MuxOperation::RenameWorkspace)
                | ("erase_scrollback", MuxOperation::EraseScrollback)
                | ("search_scrollback", MuxOperation::SearchScrollback)
                | (
                    "key_down" | "key_up" | "reliable_key_event_v1" | "send_key_down_traced_v1",
                    MuxOperation::KeyInput
                )
                | ("mouse_event", MuxOperation::MouseInput)
                | ("get_image_cell", MuxOperation::ReadImage)
                | ("get_pane_direction", MuxOperation::ReadPaneDirection)
                | ("set_configured_palette_for_pane", MuxOperation::SetPalette)
                | ("list_clients", MuxOperation::ListClients)
                | ("get_tls_creds", MuxOperation::GetTlsCredentials)
                | ("set_client_id", MuxOperation::ClientRegistration)
        )
    }

    fn stderr_is_pane_not_found(stderr: &str) -> bool {
        stderr.contains("pane")
            && (stderr.contains("not found")
                || stderr.contains("does not exist")
                || stderr.contains("no such"))
    }

    fn finalize_cli_mutation_output(
        output: std::process::Output,
        effect: CliEffect,
    ) -> Result<String> {
        debug_assert!(effect.is_mutation());
        Self::finalize_cli_output(output, effect)
    }

    fn parse_mutation_pane_id(operation: &'static str, output: &str) -> Result<u64> {
        Self::parse_pane_id(output).map_err(|_| {
            WeztermError::MuxRejection(MuxRejection::indeterminate(
                MuxOperation::from_cli_operation(operation),
                None,
            ))
            .into()
        })
    }

    fn settle_cli_pane_id_mutation(
        &self,
        operation: &'static str,
        outcome: CliMutationOutcome<String>,
    ) -> Result<u64> {
        let CliMutationOutcome {
            result,
            mut circuit_evidence,
            circuit,
        } = outcome;
        let parsed_result = match result {
            Ok(output) => {
                let result = Self::parse_mutation_pane_id(operation, &output);
                if result.is_err() {
                    circuit_evidence = CliMutationCircuitEvidence::BackendFailure;
                }
                result
            }
            Err(error) => Err(error),
        };
        Self::record_cli_mutation_evidence(
            circuit.as_ref().unwrap_or(&self.circuit_breaker),
            circuit_evidence,
        );
        parsed_result
    }

    /// Guards a parsed-JSON *metadata* command's stdout against
    /// parse-amplification DoS before it reaches `serde_json::from_str`.
    ///
    /// Returns [`WeztermError::OutputTooLarge`] when `output` exceeds
    /// [`MAX_CLI_METADATA_OUTPUT_BYTES`]. `command` is the human-readable
    /// command label surfaced in the error. Bulk-content paths (`get-text`)
    /// must NOT call this — large scrollback is legitimate (ft-9nmmh).
    fn guard_metadata_output_size(command: &str, output: &str) -> Result<()> {
        Self::check_metadata_output_size(command, output.len(), MAX_CLI_METADATA_OUTPUT_BYTES)
    }

    /// Pure size-vs-cap check underlying [`Self::guard_metadata_output_size`],
    /// split out so the boundary behavior is unit-testable without allocating
    /// a multi-megabyte string.
    fn check_metadata_output_size(command: &str, len: usize, cap: usize) -> Result<()> {
        if len > cap {
            return Err(WeztermError::OutputTooLarge {
                command: command.to_string(),
                len,
                cap,
            }
            .into());
        }
        Ok(())
    }

    /// Categorize I/O errors into specific WeztermError variants
    fn categorize_io_error(e: &std::io::Error) -> WeztermError {
        match e.kind() {
            std::io::ErrorKind::NotFound => WeztermError::CliNotFound,
            std::io::ErrorKind::PermissionDenied => {
                WeztermError::CommandFailed("bridge CLI process admission was denied".to_string())
            }
            _ => WeztermError::CommandFailed("bridge CLI I/O failure".to_string()),
        }
    }

    fn categorize_cli_capture_error(
        error: &std::io::Error,
        contract: CliCaptureContract,
    ) -> WeztermError {
        use crate::runtime_async::process::{CommandOutputLimitExceeded, CommandOutputStream};

        if let Some(exceeded) = CommandOutputLimitExceeded::from_io_error(error) {
            if exceeded.stream() == CommandOutputStream::Stdout
                && let Some(command) = contract.output_too_large_command
            {
                return WeztermError::OutputTooLarge {
                    command: command.to_string(),
                    len: exceeded.observed(),
                    cap: exceeded.limit(),
                };
            }
            let stream = match exceeded.stream() {
                CommandOutputStream::Stdout => "stdout",
                CommandOutputStream::Stderr => "stderr",
            };
            return WeztermError::CommandFailed(format!(
                "{stream} capture limit exceeded (observed={} bytes, cap={})",
                exceeded.observed(),
                exceeded.limit()
            ));
        }
        Self::categorize_io_error(error)
    }

    fn circuit_guard(&self) -> Result<()> {
        let mut guard = match self.circuit_breaker.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };

        if guard.allow() {
            Ok(())
        } else {
            let status = guard.status();
            drop(guard); // Release lock before returning
            let retry_after_ms = status.cooldown_remaining_ms.unwrap_or(0);
            Err(WeztermError::CircuitOpen { retry_after_ms }.into())
        }
    }

    fn circuit_record_result(&self, outcome: &Result<String>) {
        let mut guard = match self.circuit_breaker.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };

        match outcome {
            Ok(_) => guard.record_success(),
            Err(err) => {
                if let crate::Error::Wezterm(wez) = err {
                    if wez.is_circuit_breaker_trigger() {
                        guard.record_failure();
                    }
                }
            }
        }
    }

    #[cfg(test)]
    fn circuit_record_mutation_evidence(&self, evidence: CliMutationCircuitEvidence) {
        Self::record_cli_mutation_evidence(&self.circuit_breaker, evidence);
    }

    fn record_cli_mutation_evidence(
        circuit: &Arc<Mutex<CircuitBreaker>>,
        evidence: CliMutationCircuitEvidence,
    ) {
        if matches!(evidence, CliMutationCircuitEvidence::Ignore) {
            return;
        }
        let mut guard = match circuit.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };

        match evidence {
            CliMutationCircuitEvidence::SuccessfulResponse => guard.record_success(),
            CliMutationCircuitEvidence::BackendFailure => guard.record_failure(),
            CliMutationCircuitEvidence::Ignore => unreachable!("handled before locking"),
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_recovery_decision_requires_transport_failover(
        decision: crate::protocol_recovery::MuxRecoveryDecision,
    ) -> bool {
        // `kind` is diagnostic only. Transport failover is admissible exactly
        // when replay is allowed and the failed connection must be discarded;
        // cancellation remains an overriding no-action authority.
        !decision.cancelled
            && decision.retry
            && matches!(
                decision.connection,
                crate::protocol_recovery::MuxConnectionDisposition::Discard
            )
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_error_requires_transport_failover(err: &crate::vendored::MuxPoolError) -> bool {
        match err {
            // Pool admission errors do not establish transport failure. In
            // particular, falling back after `AcquireTimeout` would bypass the
            // pool's bounded concurrency precisely when it is saturated.
            // An indeterminate mutation may already have committed, so replay
            // through the CLI is forbidden regardless of its inner error.
            crate::vendored::MuxPoolError::Pool(_)
            | crate::vendored::MuxPoolError::IndeterminateMutation(_) => false,
            crate::vendored::MuxPoolError::Mux(mux) => {
                let decision = crate::protocol_recovery::mux_recovery_decision(mux);
                Self::mux_recovery_decision_requires_transport_failover(decision)
            }
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    fn direct_mux_error_is_authoritative_response(error: &crate::vendored::DirectMuxError) -> bool {
        matches!(
            error,
            crate::vendored::DirectMuxError::RemoteRejection(_)
                | crate::vendored::DirectMuxError::RemoteRejectionRequestMismatch { .. }
                | crate::vendored::DirectMuxError::AlignedUnexpectedResponse { .. }
                | crate::vendored::DirectMuxError::TextSnapshotChanged { .. }
        )
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_error_circuit_evidence(err: &crate::vendored::MuxPoolError) -> MuxCircuitEvidence {
        match err {
            crate::vendored::MuxPoolError::Pool(_) => MuxCircuitEvidence::Ignore,
            crate::vendored::MuxPoolError::Mux(mux)
            | crate::vendored::MuxPoolError::IndeterminateMutation(mux) => {
                let decision = crate::protocol_recovery::mux_recovery_decision(mux);
                if decision.cancelled {
                    MuxCircuitEvidence::Ignore
                } else if matches!(
                    decision.connection,
                    crate::protocol_recovery::MuxConnectionDisposition::Discard
                ) {
                    MuxCircuitEvidence::BackendFailure
                } else if Self::direct_mux_error_is_authoritative_response(mux) {
                    MuxCircuitEvidence::SuccessfulResponse
                } else {
                    MuxCircuitEvidence::Ignore
                }
            }
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_error_public_code(err: &crate::vendored::MuxPoolError) -> &'static str {
        match err {
            crate::vendored::MuxPoolError::Pool(_) => "mux_pool_failure",
            crate::vendored::MuxPoolError::IndeterminateMutation(_) => "mux_indeterminate_mutation",
            crate::vendored::MuxPoolError::Mux(
                crate::vendored::DirectMuxError::RemoteRejection(response),
            ) => response.code.label(),
            crate::vendored::MuxPoolError::Mux(
                crate::vendored::DirectMuxError::RemoteRejectionRequestMismatch { .. },
            ) => "mux_rejection_request_mismatch",
            crate::vendored::MuxPoolError::Mux(
                crate::vendored::DirectMuxError::AlignedUnexpectedResponse { .. },
            ) => "mux_authoritative_response_mismatch",
            crate::vendored::MuxPoolError::Mux(
                crate::vendored::DirectMuxError::TextSnapshotChanged { .. },
            ) => "mux_text_snapshot_changed",
            crate::vendored::MuxPoolError::Mux(
                crate::vendored::DirectMuxError::IncompatibleCodec { .. },
            ) => "mux_codec_version_skew",
            crate::vendored::MuxPoolError::Mux(_) => "mux_transport_or_protocol_failure",
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_operation_from_request_ident(request_ident: u64) -> MuxOperation {
        match codec::Pdu::pdu_name_for_ident(request_ident) {
            Some("Ping" | "GetCodecVersion") => MuxOperation::ProtocolHandshake,
            Some("SetClientId") => MuxOperation::ClientRegistration,
            Some(
                "ListPanes"
                | "ListPanesCoherent"
                | "ListPanesOrderedV1"
                | "GetPaneDomainsV1"
                | "ListPanesWithDomainsV1",
            ) => MuxOperation::ListPanes,
            Some("GetPaneIdentityV1") => MuxOperation::ReadPaneIdentity,
            Some("GetPaneTieredScrollbackStatusesV1") => MuxOperation::ReadTieredScrollbackStatus,
            Some("EvictPaneWarmScrollbackV1") => MuxOperation::EvictWarmScrollback,
            Some("SpawnV2") => MuxOperation::Spawn,
            Some("SplitPane") => MuxOperation::SplitPane,
            Some("MovePaneToNewTab") => MuxOperation::MovePaneToNewTab,
            Some("GetPaneRenderChanges" | "GetPaneRenderStateV1" | "GetPaneRenderDeliveryV1") => {
                MuxOperation::ReadRenderChanges
            }
            Some("RenderApplicationResultV1" | "RenderApplicationResult") => {
                MuxOperation::ReportRenderApplicationResult
            }
            Some("GetLines" | "GetLinesAtLayout") => MuxOperation::ReadPaneText,
            Some("CaptureSelectionAnchorV1") => MuxOperation::CaptureSelectionAnchor,
            Some("ResolveSelectionAnchorV1") => MuxOperation::ResolveSelectionAnchor,
            Some("ReleaseSelectionAnchorV1") => MuxOperation::ReleaseSelectionAnchor,
            Some("GetPaneRenderableDimensions") => MuxOperation::ReadPaneRenderableDimensions,
            Some("GetSemanticZones") => MuxOperation::ReadSemanticZones,
            Some("GetPaneUserVarsV1") => MuxOperation::ReadPaneUserVars,
            Some("WriteToPane" | "SendPaste" | "SendPasteTracedV1" | "ReliablePaneWriteV1") => {
                MuxOperation::SendText
            }
            Some("Resize" | "ResizePaneConditionalV1") => MuxOperation::ResizePane,
            Some("AdjustPaneSize") => MuxOperation::AdjustPaneSize,
            Some("CreateFloatingPane") => MuxOperation::CreateFloatingPane,
            Some("MoveFloatingPane") => MuxOperation::MoveFloatingPane,
            Some("SetFloatingPaneZ") => MuxOperation::SetFloatingPaneZ,
            Some("ToggleFloatingPane") => MuxOperation::ToggleFloatingPane,
            Some("RemoveFloatingPane") => MuxOperation::RemoveFloatingPane,
            Some("SwapToLayout") => MuxOperation::SwapLayout,
            Some("SetLayoutCycle") => MuxOperation::SetLayoutCycle,
            Some("CycleStack") => MuxOperation::CycleStack,
            Some("SelectStackPane") => MuxOperation::SelectStackPane,
            Some("UpdatePaneConstraints") => MuxOperation::UpdatePaneConstraints,
            Some("ActivatePaneDirection") => MuxOperation::ActivatePane,
            Some("KillPane") => MuxOperation::KillPane,
            Some("SetPaneZoomed") => MuxOperation::SetPaneZoomed,
            Some("SetFocusedPane") => MuxOperation::ActivatePane,
            Some("TabTitleChanged") => MuxOperation::SetTabTitle,
            Some("WindowTitleChanged") => MuxOperation::SetWindowTitle,
            Some("SetWindowWorkspace") => MuxOperation::SetWindowWorkspace,
            Some("ReorderWindowTabsV1") => MuxOperation::ReorderWindowTabs,
            Some("SetActiveWorkspace") => MuxOperation::SetActiveWorkspace,
            Some("RenameWorkspace") => MuxOperation::RenameWorkspace,
            Some("EraseScrollbackRequest") => MuxOperation::EraseScrollback,
            Some("SearchScrollbackRequest") => MuxOperation::SearchScrollback,
            Some(
                "SendKeyDown"
                | "SendKeyUp"
                | "SendKeyDownTracedV1"
                | "ReliableKeyEventV1"
                | "ReliableKeyEventTracedV1",
            ) => MuxOperation::KeyInput,
            Some("SendMouseEvent") => MuxOperation::MouseInput,
            Some("SendPaneInputConditionalV1") => MuxOperation::PasteOrMouseInput,
            Some("GetImageCell") => MuxOperation::ReadImage,
            Some("GetPaneDirection") => MuxOperation::ReadPaneDirection,
            Some("SetPalette") => MuxOperation::SetPalette,
            Some("GetClientList") => MuxOperation::ListClients,
            Some("GetTlsCreds") => MuxOperation::GetTlsCredentials,
            Some("ListPanesTabStacks") => MuxOperation::ListPanes,
            _ => MuxOperation::UnknownRequest,
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_rejection_from_wire(response: &codec::ErrorResponse) -> MuxRejection {
        let operation = Self::mux_operation_from_request_ident(response.request_ident);
        if response.validate().is_err() || operation == MuxOperation::UnknownRequest {
            return MuxRejection {
                code: MuxRejectionCode::UnknownFuture,
                operation,
                object: None,
                effect: MuxEffectCertainty::UnknownFuture,
                retry: MuxRetryAuthority::UnknownFuture,
            };
        }
        let code = match response.code {
            codec::MuxErrorCode::PANE_NOT_FOUND => MuxRejectionCode::PaneNotFound,
            codec::MuxErrorCode::TAB_NOT_FOUND => MuxRejectionCode::TabNotFound,
            codec::MuxErrorCode::WINDOW_NOT_FOUND => MuxRejectionCode::WindowNotFound,
            codec::MuxErrorCode::DOMAIN_NOT_FOUND => MuxRejectionCode::DomainNotFound,
            codec::MuxErrorCode::INVALID_REQUEST => MuxRejectionCode::InvalidRequest,
            codec::MuxErrorCode::POLICY_REJECTED => MuxRejectionCode::PolicyRejected,
            codec::MuxErrorCode::CANCELLED => MuxRejectionCode::Cancelled,
            codec::MuxErrorCode::DEADLINE_EXCEEDED => MuxRejectionCode::DeadlineExceeded,
            codec::MuxErrorCode::QUOTA_EXCEEDED => MuxRejectionCode::QuotaExceeded,
            codec::MuxErrorCode::BACKEND_FAILURE => MuxRejectionCode::BackendFailure,
            codec::MuxErrorCode::INDETERMINATE_MUTATION => MuxRejectionCode::IndeterminateMutation,
            codec::MuxErrorCode::RESOURCE_BUSY => MuxRejectionCode::ResourceBusy,
            _ => MuxRejectionCode::UnknownFuture,
        };
        let object = response.object.map(|object| MuxObjectIdentity {
            kind: match object.kind {
                codec::MuxErrorObjectKind::PANE => MuxObjectKind::Pane,
                codec::MuxErrorObjectKind::TAB => MuxObjectKind::Tab,
                codec::MuxErrorObjectKind::WINDOW => MuxObjectKind::Window,
                codec::MuxErrorObjectKind::DOMAIN => MuxObjectKind::Domain,
                _ => MuxObjectKind::UnknownFuture,
            },
            id: object.id,
        });
        let effect = match response.effect {
            codec::MuxErrorEffect::NOT_APPLIED => MuxEffectCertainty::NotApplied,
            codec::MuxErrorEffect::INDETERMINATE => MuxEffectCertainty::Indeterminate,
            _ => MuxEffectCertainty::UnknownFuture,
        };
        let retry = match response.retry {
            codec::MuxErrorRetry::NEVER => MuxRetryAuthority::Never,
            codec::MuxErrorRetry::SAFE_AFTER_BACKOFF => MuxRetryAuthority::SafeAfterBackoff,
            codec::MuxErrorRetry::RECONCILE_BEFORE_RETRY => MuxRetryAuthority::ReconcileBeforeRetry,
            _ => MuxRetryAuthority::UnknownFuture,
        };
        MuxRejection {
            code,
            operation,
            object,
            effect,
            retry,
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_tiered_scrollback_unavailable_error(
        pane_id: u64,
        err: &crate::vendored::MuxPoolError,
    ) -> crate::Error {
        WeztermError::CommandFailed(format!(
            "failed to read tiered scrollback status for pane {pane_id}: {}",
            Self::mux_error_public_code(err)
        ))
        .into()
    }

    #[cfg(all(test, feature = "vendored", unix))]
    fn mux_error_is_circuit_breaker_trigger(err: &crate::vendored::MuxPoolError) -> bool {
        matches!(
            Self::mux_error_circuit_evidence(err),
            MuxCircuitEvidence::BackendFailure
        )
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_error_should_fallback_to_cli(err: &crate::vendored::MuxPoolError) -> bool {
        Self::mux_error_requires_transport_failover(err) || Self::mux_peer_is_stock_wezterm(err)
    }

    /// The discovered socket belongs to a stock WezTerm (inherited
    /// `WEZTERM_UNIX_SOCKET`, or its default socket), whose codec this build
    /// cannot speak. Its own `wezterm cli` is the compatible client, and the
    /// handshake failed before any request was sent, so every operation may
    /// take the CLI path. Without this, `ft watch` observing a WezTerm pane
    /// failed every listing with a version-skew error. A FrankenTerm peer from
    /// another release stays a typed `VersionSkew` (ft-xxfwy.7).
    #[cfg(all(feature = "vendored", unix))]
    fn mux_peer_is_stock_wezterm(err: &crate::vendored::MuxPoolError) -> bool {
        matches!(
            err,
            crate::vendored::MuxPoolError::Mux(
                crate::vendored::DirectMuxError::IncompatibleCodec { remote_version, .. }
            ) if is_stock_wezterm_version(remote_version)
        )
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_error_should_fallback_to_cli_for_client(
        &self,
        err: &crate::vendored::MuxPoolError,
    ) -> bool {
        if self.socket_path.is_some() {
            return false;
        }
        if Self::mux_peer_is_stock_wezterm(err) {
            self.stock_wezterm_peer
                .store(true, std::sync::atomic::Ordering::Release);
        }
        Self::mux_error_should_fallback_to_cli(err)
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_cancelled_error(op: &'static str, err: crate::vendored::MuxPoolError) -> crate::Error {
        use crate::error::RuntimeOperationSource;
        use crate::runtime_async::LockAcquireError;

        let runtime_failure = |source| crate::Error::RuntimeOperation {
            operation: op,
            source,
        };
        match &err {
            crate::vendored::MuxPoolError::Pool(crate::pool::PoolError::Cancelled) => {
                runtime_failure(RuntimeOperationSource::Cancelled(
                    "mux_pool_context_cancelled".to_string(),
                ))
            }
            crate::vendored::MuxPoolError::Pool(crate::pool::PoolError::DeadlineExceeded) => {
                runtime_failure(RuntimeOperationSource::DeadlineExceeded)
            }
            crate::vendored::MuxPoolError::Pool(crate::pool::PoolError::PollQuotaExhausted) => {
                runtime_failure(RuntimeOperationSource::PollQuotaExhausted)
            }
            crate::vendored::MuxPoolError::Pool(crate::pool::PoolError::CostBudgetExhausted) => {
                runtime_failure(RuntimeOperationSource::CostBudgetExhausted)
            }
            crate::vendored::MuxPoolError::Pool(crate::pool::PoolError::ContextFailure) => {
                runtime_failure(RuntimeOperationSource::ContextFailure)
            }
            crate::vendored::MuxPoolError::Pool(crate::pool::PoolError::LockTimedOut {
                ..
            }) => runtime_failure(RuntimeOperationSource::LockTimedOut),
            crate::vendored::MuxPoolError::Pool(crate::pool::PoolError::PolledAfterCompletion) => {
                runtime_failure(RuntimeOperationSource::PolledAfterCompletion)
            }
            crate::vendored::MuxPoolError::Pool(crate::pool::PoolError::LockAcquire(lock)) => {
                let source = match lock {
                    LockAcquireError::Poisoned => RuntimeOperationSource::LockPoisoned,
                    LockAcquireError::Cancelled => {
                        RuntimeOperationSource::Cancelled("mux_pool_lock_cancelled".to_string())
                    }
                    LockAcquireError::DeadlineExceeded => RuntimeOperationSource::DeadlineExceeded,
                    LockAcquireError::PollQuotaExhausted => {
                        RuntimeOperationSource::PollQuotaExhausted
                    }
                    LockAcquireError::CostBudgetExhausted => {
                        RuntimeOperationSource::CostBudgetExhausted
                    }
                    LockAcquireError::ContextFailure => RuntimeOperationSource::ContextFailure,
                    LockAcquireError::TimedOut { .. } => RuntimeOperationSource::LockTimedOut,
                    LockAcquireError::PolledAfterCompletion => {
                        RuntimeOperationSource::PolledAfterCompletion
                    }
                };
                runtime_failure(source)
            }
            crate::vendored::MuxPoolError::IndeterminateMutation(_) => WeztermError::MuxRejection(
                MuxRejection::indeterminate(MuxOperation::from_cli_operation(op), None),
            )
            .into(),
            crate::vendored::MuxPoolError::Mux(
                crate::vendored::DirectMuxError::RemoteRejection(response),
            ) => WeztermError::MuxRejection(Self::mux_rejection_from_wire(response)).into(),
            crate::vendored::MuxPoolError::Mux(
                crate::vendored::DirectMuxError::RemoteRejectionRequestMismatch {
                    expected_request_ident,
                    ..
                },
            ) => WeztermError::MuxRejection(MuxRejection {
                code: MuxRejectionCode::UnknownFuture,
                operation: Self::mux_operation_from_request_ident(*expected_request_ident),
                object: None,
                effect: MuxEffectCertainty::UnknownFuture,
                retry: MuxRetryAuthority::UnknownFuture,
            })
            .into(),
            crate::vendored::MuxPoolError::Mux(mux) if mux.is_cancelled() => runtime_failure(
                RuntimeOperationSource::Cancelled("mux_transport_context_cancelled".to_string()),
            ),
            // A codec-window mismatch is the "CLI and app are different
            // releases" case. Surface it as its own typed error so callers get
            // the two generations and a pairing hint instead of a generic
            // transport failure (ft-xxfwy.7).
            crate::vendored::MuxPoolError::Mux(
                crate::vendored::DirectMuxError::IncompatibleCodec {
                    local,
                    local_min,
                    remote,
                    remote_min,
                    remote_version,
                },
            ) => WeztermError::VersionSkew {
                local_codec: *local,
                local_min: *local_min,
                remote_codec: *remote,
                remote_min: *remote_min,
                remote_version: remote_version.chars().take(64).collect(),
            }
            .into(),
            _ => WeztermError::CommandFailed(format!(
                "wezterm mux {op} failed without CLI fallback: {}",
                Self::mux_error_public_code(&err)
            ))
            .into(),
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_circuit_for_operation(&self) -> Result<Arc<Mutex<CircuitBreaker>>> {
        let Some(key) = self.mux_circuit_key else {
            return Ok(Arc::clone(&self.mux_circuit_breaker));
        };
        let mut cache = self
            .mux_circuit_cache
            .lock()
            .unwrap_or_else(record_poison_and_recover);
        if let Some(circuit) = cache.as_ref() {
            return Ok(Arc::clone(circuit));
        }
        let circuit = get_or_register_transport_circuit(key)
            .map_err(|error| WeztermError::CommandFailed(error.as_str().to_string()))?;
        *cache = Some(Arc::clone(&circuit));
        Ok(circuit)
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_circuit_guard(&self) -> Result<bool> {
        if self.socket_path.is_none()
            && self
                .stock_wezterm_peer
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(false);
        }
        let circuit = self.mux_circuit_for_operation()?;
        let mut guard = match circuit.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };

        if guard.allow() {
            Ok(true)
        } else if self.socket_path.is_some() {
            let status = guard.status();
            tracing::debug!(
                retry_after_ms = status.cooldown_remaining_ms.unwrap_or(0),
                "mux connection circuit breaker open; explicit socket has no CLI fallback"
            );
            Ok(true)
        } else {
            let status = guard.status();
            tracing::debug!(
                retry_after_ms = status.cooldown_remaining_ms.unwrap_or(0),
                "mux connection circuit breaker open"
            );
            Ok(false)
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_circuit_record_success(&self) {
        self.mux_circuit_record_evidence(MuxCircuitEvidence::SuccessfulResponse);
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_circuit_record_error(&self, err: &crate::vendored::MuxPoolError) {
        self.mux_circuit_record_evidence(Self::mux_error_circuit_evidence(err));
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_circuit_record_evidence(&self, evidence: MuxCircuitEvidence) {
        if matches!(evidence, MuxCircuitEvidence::Ignore) {
            return;
        }

        // Admission cached this exact immutable pool selector. Its Arc stays
        // pinned across the await, and attaching a different pool detaches
        // only that builder's cache.
        let Ok(circuit) = self.mux_circuit_for_operation() else {
            return;
        };
        let mut guard = match circuit.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        match evidence {
            MuxCircuitEvidence::SuccessfulResponse => guard.record_success(),
            MuxCircuitEvidence::BackendFailure => guard.record_failure(),
            MuxCircuitEvidence::Ignore => unreachable!("handled before locking"),
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    fn mux_circuit_record_contract_failure(&self) {
        self.mux_circuit_record_evidence(MuxCircuitEvidence::BackendFailure);
    }

    #[cfg(all(feature = "vendored", unix))]
    fn map_mux_tiered_scrollback_summary(
        &self,
        pane_id: u64,
        status: Option<mux::renderable::PaneTieredScrollbackStatus>,
    ) -> Result<PaneTieredScrollbackSummary> {
        match status {
            Some(status) => {
                self.mux_circuit_record_success();
                Ok(status.into())
            }
            None => {
                self.mux_circuit_record_contract_failure();
                Err(WeztermError::CommandFailed(format!(
                    "tiered scrollback telemetry unavailable for pane {pane_id}: vendored mux returned no tiered scrollback status"
                ))
                .into())
            }
        }
    }

    /// Routes a pane-specific CLI invocation through
    /// `run_cli_with_pane_check_with_cx` and calls
    /// `retry_with_with_cx` so each attempt honours cancellation.
    async fn run_cli_with_pane_check_retry_with_cx(
        &self,
        cx: &crate::cx::Cx,
        args: &[&str],
        pane_id: u64,
    ) -> Result<String> {
        let client = self.for_cli_operation()?;
        client.circuit_guard()?;
        let result = client
            .retry_with_with_cx(cx, || {
                client.run_cli_with_pane_check_with_cx(cx, args, pane_id)
            })
            .await;
        client.circuit_record_result(&result);
        result
    }

    /// Routes the inner CLI invocation through `run_cli_with_cx` and
    /// calls `retry_with_with_cx` so each attempt honours cancellation.
    async fn run_cli_with_retry_with_cx(
        &self,
        cx: &crate::cx::Cx,
        args: &[&str],
    ) -> Result<String> {
        let client = self.for_cli_operation()?;
        client.circuit_guard()?;
        let result = client
            .retry_with_with_cx(cx, || client.run_cli_with_cx(cx, args))
            .await;
        client.circuit_record_result(&result);
        result
    }

    #[cfg(test)]
    async fn retry_with<F, Fut>(&self, mut runner: F) -> Result<String>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<String>>,
    {
        let mut attempt = 0;
        loop {
            attempt = next_retry_attempt(attempt);
            match runner().await {
                Ok(output) => return Ok(output),
                Err(err) => {
                    if attempt >= self.retry_attempts as usize || !is_retryable_error(&err) {
                        return Err(err);
                    }
                    if self.retry_delay_ms > 0 {
                        sleep(Duration::from_millis(self.retry_delay_ms)).await;
                    }
                }
            }
        }
    }

    /// Pre-flight `cx.checkpoint()` on each iteration so a cancelled
    /// context interrupts the retry loop at the earliest boundary,
    /// before the next inner call and before the inter-attempt
    /// sleep. The inner `runner` closure is expected to route through
    /// a cx-first path itself; this helper also re-checks cancellation after
    /// every attempt (including an apparently successful one) and uses a
    /// cx-aware backoff sleep.
    async fn retry_with_with_cx<F, Fut>(&self, cx: &crate::cx::Cx, mut runner: F) -> Result<String>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<String>>,
    {
        let mut attempt = 0;
        loop {
            cx.checkpoint().map_err(|_| {
                wezterm_cx_error(
                    cx,
                    "wezterm retry",
                    "capability checkpoint failed before attempt",
                )
            })?;
            attempt = next_retry_attempt(attempt);
            let attempt_result = runner().await;
            cx.checkpoint().map_err(|_| {
                wezterm_cx_error(
                    cx,
                    "wezterm retry",
                    "capability checkpoint failed after attempt",
                )
            })?;
            match attempt_result {
                Ok(output) => return Ok(output),
                Err(err) => {
                    if attempt >= self.retry_attempts as usize || !is_retryable_error(&err) {
                        return Err(err);
                    }
                    if self.retry_delay_ms > 0 {
                        // `sleep_with_cx` observes budget deadlines but a
                        // direct cancel does not wake it. Reuse the bounded
                        // waiter backoff so a retry delay checks cancellation
                        // at least once per WAIT_CX_CHECK_INTERVAL instead of
                        // remaining asleep for the entire configured delay.
                        wait_backoff_with_cx(cx, Duration::from_millis(self.retry_delay_ms))
                            .await?;
                    }
                }
            }
        }
    }
}

/// Gap between a multi-line paste and the Enter typed to submit it. Measured
/// against Claude Code 2.1.282: an Enter 2 ms after a multi-line paste was
/// absorbed into the composer, one 760 ms later submitted. Single-line pastes
/// submitted with no gap, so they get none.
pub const MULTILINE_PASTE_SUBMIT_GAP_MS: u64 = 750;

/// Wait before typing the Enter that submits `pasted`, when it went out as a
/// multi-line paste (see [`MULTILINE_PASTE_SUBMIT_GAP_MS`]). A cancelled wait
/// returns early; the Enter write that follows observes the same `cx`.
pub async fn pause_before_paste_submit(cx: &crate::cx::Cx, pasted: &str, no_paste: bool) {
    if !no_paste && pasted.contains(['\n', '\r']) {
        let _ = crate::runtime_async::sleep_with_cx(
            cx,
            Duration::from_millis(MULTILINE_PASTE_SUBMIT_GAP_MS),
        )
        .await;
    }
}

/// Split pasted text into the body to paste and whether it ends in a line
/// ending that must be typed as Enter to submit.
#[cfg_attr(not(all(feature = "vendored", unix)), allow(dead_code))]
fn split_paste_submit(data: &str) -> (&str, bool) {
    let body = data.trim_end_matches(['\n', '\r']);
    (body, body.len() != data.len())
}

fn is_retryable_error(err: &crate::Error) -> bool {
    matches!(
        err,
        crate::Error::Wezterm(
            WeztermError::NotRunning | WeztermError::Timeout(_) | WeztermError::CommandFailed(_)
        )
    )
}

/// Find the best-matching neighbor pane in the given direction.
///
/// Pure geometry-based neighbor detection extracted so the legacy
/// [`WeztermClient::get_pane_direction`] and the Cx-first
/// [`WeztermClient::get_pane_direction_with_cx`] share bit-for-bit
/// identical selection logic.
///
/// WezTerm coordinates: `(left_col, top_row)` + `(cols, rows)`.
/// Returns the pane_id of the closest neighbor whose edge aligns with
/// the source pane's corresponding edge and overlaps on the
/// perpendicular axis.
#[must_use]
fn find_neighbor_pane(
    source_pane: &PaneInfo,
    all_panes: &[PaneInfo],
    direction: MoveDirection,
) -> Option<u64> {
    let tab_id = source_pane.tab_id;
    let window_id = source_pane.window_id;
    let tab_panes: Vec<&PaneInfo> = all_panes
        .iter()
        .filter(|p| {
            p.tab_id == tab_id && p.window_id == window_id && p.pane_id != source_pane.pane_id
        })
        .collect();

    if tab_panes.is_empty() {
        return None;
    }

    let src_left = i64::from(source_pane.left_col.unwrap_or(0));
    let src_top = source_pane.top_row.unwrap_or(0);
    let src_width = source_pane
        .size
        .as_ref()
        .map(|s| s.cols)
        .or(source_pane.cols)
        .unwrap_or(0);
    let src_width = i64::from(src_width);
    let src_height = source_pane
        .size
        .as_ref()
        .map(|s| s.rows)
        .or(source_pane.rows)
        .unwrap_or(0);
    let src_height = i64::from(src_height);

    let src_right = src_left + src_width;
    let src_bottom = src_top + src_height;

    let mut best_candidate: Option<u64> = None;
    let mut min_distance = i64::MAX;

    for candidate in tab_panes {
        let cand_left = i64::from(candidate.left_col.unwrap_or(0));
        let cand_top = candidate.top_row.unwrap_or(0);
        let cand_width = candidate
            .size
            .as_ref()
            .map(|s| s.cols)
            .or(candidate.cols)
            .unwrap_or(0);
        let cand_width = i64::from(cand_width);
        let cand_height = candidate
            .size
            .as_ref()
            .map(|s| s.rows)
            .or(candidate.rows)
            .unwrap_or(0);
        let cand_height = i64::from(cand_height);

        let cand_right = cand_left + cand_width;
        let cand_bottom = cand_top + cand_height;

        let is_candidate = match direction {
            MoveDirection::Left => {
                cand_right <= src_left && (cand_top < src_bottom && cand_bottom > src_top)
            }
            MoveDirection::Right => {
                cand_left >= src_right && (cand_top < src_bottom && cand_bottom > src_top)
            }
            MoveDirection::Up => {
                cand_bottom <= src_top && (cand_left < src_right && cand_right > src_left)
            }
            MoveDirection::Down => {
                cand_top >= src_bottom && (cand_left < src_right && cand_right > src_left)
            }
        };

        if is_candidate {
            let distance = match direction {
                MoveDirection::Left => (src_left - cand_right).abs(),
                MoveDirection::Right => (cand_left - src_right).abs(),
                MoveDirection::Up => (src_top - cand_bottom).abs(),
                MoveDirection::Down => (cand_top - src_bottom).abs(),
            };

            if distance < min_distance {
                min_distance = distance;
                best_candidate = Some(candidate.pane_id);
            }
        }
    }

    best_candidate
}

impl WeztermInterface for WeztermClient {
    fn list_panes(&self) -> WeztermFuture<'_, Vec<PaneInfo>> {
        Box::pin(async move { WeztermClient::list_panes(self).await })
    }

    fn list_panes_with_cx<'a>(&'a self, cx: &'a crate::cx::Cx) -> WeztermFuture<'a, Vec<PaneInfo>> {
        Box::pin(async move { WeztermClient::list_panes_with_cx(self, cx).await })
    }

    fn discover_panes_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
    ) -> WeztermFuture<'a, Vec<PaneDiscoveryObservation>> {
        Box::pin(async move { WeztermClient::discover_panes_with_cx(self, cx).await })
    }

    fn annotate_pane_domains_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        panes: &'a mut [PaneInfo],
    ) -> WeztermFuture<'a, ()> {
        Box::pin(async move {
            WeztermClient::annotate_pane_domains_with_cx(self, cx, panes).await;
            Ok(())
        })
    }

    fn get_pane(&self, pane_id: u64) -> WeztermFuture<'_, PaneInfo> {
        Box::pin(async move { WeztermClient::get_pane(self, pane_id).await })
    }

    fn get_pane_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, PaneInfo> {
        Box::pin(async move { WeztermClient::get_pane_with_cx(self, cx, pane_id).await })
    }

    #[cfg(all(feature = "vendored", unix))]
    fn pane_native_identity_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, Option<MuxPaneIdentity>> {
        Box::pin(async move {
            WeztermClient::pane_native_identity_with_cx(self, cx, pane_id)
                .await
                .map(|identity| identity.map(MuxPaneIdentity::from))
        })
    }

    fn get_text(&self, pane_id: u64, escapes: bool) -> WeztermFuture<'_, String> {
        Box::pin(async move { WeztermClient::get_text(self, pane_id, escapes).await })
    }

    fn get_text_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        escapes: bool,
    ) -> WeztermFuture<'a, String> {
        Box::pin(async move { self.get_text_with_cx(cx, pane_id, escapes).await })
    }

    fn get_text_tail_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        escapes: bool,
        tail: Option<usize>,
    ) -> WeztermFuture<'a, MuxPaneText> {
        Box::pin(async move { self.get_text_tail_with_cx(cx, pane_id, escapes, tail).await })
    }

    fn get_semantic_zones(&self, pane_id: u64) -> WeztermFuture<'_, MuxSemanticSnapshot> {
        Box::pin(async move { WeztermClient::get_semantic_zones(self, pane_id).await })
    }

    fn get_semantic_zones_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, MuxSemanticSnapshot> {
        Box::pin(async move { self.get_semantic_zones_with_cx(cx, pane_id).await })
    }

    fn send_text(&self, pane_id: u64, text: &str) -> WeztermFuture<'_, ()> {
        let text = text.to_string();
        Box::pin(async move { WeztermClient::send_text(self, pane_id, &text).await })
    }

    fn send_text_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        text: &str,
    ) -> WeztermFuture<'a, ()> {
        let text = text.to_string();
        Box::pin(async move { WeztermClient::send_text_with_cx(self, cx, pane_id, &text).await })
    }

    fn send_text_no_paste(&self, pane_id: u64, text: &str) -> WeztermFuture<'_, ()> {
        let text = text.to_string();
        Box::pin(async move { WeztermClient::send_text_no_paste(self, pane_id, &text).await })
    }

    fn send_text_no_paste_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        text: &str,
    ) -> WeztermFuture<'a, ()> {
        let text = text.to_string();
        Box::pin(async move {
            WeztermClient::send_text_no_paste_with_cx(self, cx, pane_id, &text).await
        })
    }

    fn send_text_with_options(
        &self,
        pane_id: u64,
        text: &str,
        no_paste: bool,
        no_newline: bool,
    ) -> WeztermFuture<'_, ()> {
        let text = text.to_string();
        Box::pin(async move {
            WeztermClient::send_text_with_options(self, pane_id, &text, no_paste, no_newline).await
        })
    }

    fn send_text_with_options_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        text: &str,
        no_paste: bool,
        no_newline: bool,
    ) -> WeztermFuture<'a, ()> {
        let text = text.to_string();
        Box::pin(async move {
            WeztermClient::send_text_with_options_with_cx(
                self, cx, pane_id, &text, no_paste, no_newline,
            )
            .await
        })
    }

    fn send_control(&self, pane_id: u64, control_char: &str) -> WeztermFuture<'_, ()> {
        let control_char = control_char.to_string();
        Box::pin(async move { WeztermClient::send_control(self, pane_id, &control_char).await })
    }

    fn send_control_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        control_char: &str,
    ) -> WeztermFuture<'a, ()> {
        let control_char = control_char.to_string();
        Box::pin(async move {
            WeztermClient::send_control_with_cx(self, cx, pane_id, &control_char).await
        })
    }

    fn send_ctrl_c(&self, pane_id: u64) -> WeztermFuture<'_, ()> {
        Box::pin(async move { WeztermClient::send_ctrl_c(self, pane_id).await })
    }

    fn send_ctrl_c_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, ()> {
        Box::pin(async move { WeztermClient::send_ctrl_c_with_cx(self, cx, pane_id).await })
    }

    fn send_ctrl_d(&self, pane_id: u64) -> WeztermFuture<'_, ()> {
        Box::pin(async move { WeztermClient::send_ctrl_d(self, pane_id).await })
    }

    fn send_ctrl_d_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, ()> {
        Box::pin(async move { WeztermClient::send_ctrl_d_with_cx(self, cx, pane_id).await })
    }

    fn spawn(&self, cwd: Option<&str>, domain_name: Option<&str>) -> WeztermFuture<'_, u64> {
        let cwd = cwd.map(str::to_string);
        let domain = domain_name.map(str::to_string);
        Box::pin(async move { WeztermClient::spawn(self, cwd.as_deref(), domain.as_deref()).await })
    }

    fn spawn_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        cwd: Option<&'a str>,
        domain_name: Option<&'a str>,
    ) -> WeztermFuture<'a, u64> {
        let cwd = cwd.map(str::to_string);
        let domain = domain_name.map(str::to_string);
        Box::pin(async move {
            WeztermClient::spawn_with_cx(self, cx, cwd.as_deref(), domain.as_deref()).await
        })
    }

    fn spawn_targeted(
        &self,
        cwd: Option<&str>,
        domain_name: Option<&str>,
        target: SpawnTarget,
    ) -> WeztermFuture<'_, u64> {
        let cwd = cwd.map(str::to_string);
        let domain = domain_name.map(str::to_string);
        Box::pin(async move {
            WeztermClient::spawn_targeted(self, cwd.as_deref(), domain.as_deref(), target).await
        })
    }

    fn spawn_targeted_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        cwd: Option<&'a str>,
        domain_name: Option<&'a str>,
        target: SpawnTarget,
    ) -> WeztermFuture<'a, u64> {
        let cwd = cwd.map(str::to_string);
        let domain = domain_name.map(str::to_string);
        Box::pin(async move {
            WeztermClient::spawn_targeted_with_cx(
                self,
                cx,
                cwd.as_deref(),
                domain.as_deref(),
                target,
            )
            .await
        })
    }

    fn split_pane(
        &self,
        pane_id: u64,
        direction: SplitDirection,
        cwd: Option<&str>,
        percent: Option<u8>,
    ) -> WeztermFuture<'_, u64> {
        let cwd = cwd.map(str::to_string);
        Box::pin(async move {
            WeztermClient::split_pane(self, pane_id, direction, cwd.as_deref(), percent).await
        })
    }

    fn split_pane_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        direction: SplitDirection,
        cwd: Option<&'a str>,
        percent: Option<u8>,
    ) -> WeztermFuture<'a, u64> {
        let cwd = cwd.map(str::to_string);
        Box::pin(async move {
            WeztermClient::split_pane_with_cx(self, cx, pane_id, direction, cwd.as_deref(), percent)
                .await
        })
    }

    fn activate_pane(&self, pane_id: u64) -> WeztermFuture<'_, ()> {
        Box::pin(async move { WeztermClient::activate_pane(self, pane_id).await })
    }

    fn activate_pane_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, ()> {
        Box::pin(async move { WeztermClient::activate_pane_with_cx(self, cx, pane_id).await })
    }

    fn get_pane_direction(
        &self,
        pane_id: u64,
        direction: MoveDirection,
    ) -> WeztermFuture<'_, Option<u64>> {
        Box::pin(async move { WeztermClient::get_pane_direction(self, pane_id, direction).await })
    }

    fn get_pane_direction_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        direction: MoveDirection,
    ) -> WeztermFuture<'a, Option<u64>> {
        Box::pin(async move {
            WeztermClient::get_pane_direction_with_cx(self, cx, pane_id, direction).await
        })
    }

    fn kill_pane(&self, pane_id: u64) -> WeztermFuture<'_, ()> {
        Box::pin(async move { WeztermClient::kill_pane(self, pane_id).await })
    }

    fn kill_pane_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, ()> {
        Box::pin(async move { WeztermClient::kill_pane_with_cx(self, cx, pane_id).await })
    }

    fn zoom_pane(&self, pane_id: u64, zoom: bool) -> WeztermFuture<'_, ()> {
        Box::pin(async move { WeztermClient::zoom_pane(self, pane_id, zoom).await })
    }

    fn zoom_pane_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        zoom: bool,
    ) -> WeztermFuture<'a, ()> {
        Box::pin(async move { WeztermClient::zoom_pane_with_cx(self, cx, pane_id, zoom).await })
    }

    fn circuit_status(&self) -> CircuitBreakerStatus {
        WeztermClient::circuit_status(self)
    }

    fn watchdog_warnings(&self) -> WeztermFuture<'_, Vec<String>> {
        Box::pin(async move {
            let status = WeztermClient::circuit_status(self);
            let mut warnings = Vec::new();
            match status.state {
                CircuitStateKind::Closed => {}
                CircuitStateKind::HalfOpen => {
                    warnings.push(format!(
                        "WezTerm circuit half-open (failures: {}/{})",
                        status.consecutive_failures, status.failure_threshold
                    ));
                }
                CircuitStateKind::Open => {
                    warnings.push(format!(
                        "WezTerm circuit open (failures: {}/{})",
                        status.consecutive_failures, status.failure_threshold
                    ));
                }
            }
            Ok(warnings)
        })
    }

    fn pane_tiered_scrollback_summary(
        &self,
        pane_id: u64,
    ) -> WeztermFuture<'_, PaneTieredScrollbackSummary> {
        Box::pin(async move { WeztermClient::pane_tiered_scrollback_summary(self, pane_id).await })
    }

    fn pane_tiered_scrollback_summary_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, PaneTieredScrollbackSummary> {
        Box::pin(async move {
            WeztermClient::pane_tiered_scrollback_summary_with_cx(self, cx, pane_id).await
        })
    }

    fn pane_tiered_scrollback_summaries_bulk_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_ids: &'a [u64],
    ) -> WeztermFuture<'a, Option<Vec<PaneTieredScrollbackBatchEntry>>> {
        Box::pin(async move {
            WeztermClient::pane_tiered_scrollback_summaries_bulk_with_cx(self, cx, pane_ids).await
        })
    }

    fn evict_warm_scrollback_bulk_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_ids: &'a [u64],
    ) -> WeztermFuture<'a, Option<Vec<PaneTieredScrollbackBatchEntry>>> {
        Box::pin(async move {
            WeztermClient::evict_warm_scrollback_bulk_with_cx(self, cx, pane_ids).await
        })
    }
}

impl WeztermInterface for Arc<dyn WeztermInterface> {
    fn backend_selection(&self) -> Option<&BackendSelection> {
        self.as_ref().backend_selection()
    }

    fn list_panes(&self) -> WeztermFuture<'_, Vec<PaneInfo>> {
        self.as_ref().list_panes()
    }

    fn get_pane(&self, pane_id: u64) -> WeztermFuture<'_, PaneInfo> {
        self.as_ref().get_pane(pane_id)
    }

    fn get_text(&self, pane_id: u64, escapes: bool) -> WeztermFuture<'_, String> {
        self.as_ref().get_text(pane_id, escapes)
    }

    fn get_semantic_zones(&self, pane_id: u64) -> WeztermFuture<'_, MuxSemanticSnapshot> {
        self.as_ref().get_semantic_zones(pane_id)
    }

    fn send_text(&self, pane_id: u64, text: &str) -> WeztermFuture<'_, ()> {
        self.as_ref().send_text(pane_id, text)
    }

    fn send_text_no_paste(&self, pane_id: u64, text: &str) -> WeztermFuture<'_, ()> {
        self.as_ref().send_text_no_paste(pane_id, text)
    }

    fn send_text_with_options(
        &self,
        pane_id: u64,
        text: &str,
        no_paste: bool,
        no_newline: bool,
    ) -> WeztermFuture<'_, ()> {
        self.as_ref()
            .send_text_with_options(pane_id, text, no_paste, no_newline)
    }

    fn send_control(&self, pane_id: u64, control_char: &str) -> WeztermFuture<'_, ()> {
        self.as_ref().send_control(pane_id, control_char)
    }

    fn send_ctrl_c(&self, pane_id: u64) -> WeztermFuture<'_, ()> {
        self.as_ref().send_ctrl_c(pane_id)
    }

    fn send_ctrl_d(&self, pane_id: u64) -> WeztermFuture<'_, ()> {
        self.as_ref().send_ctrl_d(pane_id)
    }

    fn spawn(&self, cwd: Option<&str>, domain_name: Option<&str>) -> WeztermFuture<'_, u64> {
        self.as_ref().spawn(cwd, domain_name)
    }

    fn spawn_targeted(
        &self,
        cwd: Option<&str>,
        domain_name: Option<&str>,
        target: SpawnTarget,
    ) -> WeztermFuture<'_, u64> {
        self.as_ref().spawn_targeted(cwd, domain_name, target)
    }

    fn split_pane(
        &self,
        pane_id: u64,
        direction: SplitDirection,
        cwd: Option<&str>,
        percent: Option<u8>,
    ) -> WeztermFuture<'_, u64> {
        self.as_ref().split_pane(pane_id, direction, cwd, percent)
    }

    fn activate_pane(&self, pane_id: u64) -> WeztermFuture<'_, ()> {
        self.as_ref().activate_pane(pane_id)
    }

    fn get_pane_direction(
        &self,
        pane_id: u64,
        direction: MoveDirection,
    ) -> WeztermFuture<'_, Option<u64>> {
        self.as_ref().get_pane_direction(pane_id, direction)
    }

    fn kill_pane(&self, pane_id: u64) -> WeztermFuture<'_, ()> {
        self.as_ref().kill_pane(pane_id)
    }

    fn zoom_pane(&self, pane_id: u64, zoom: bool) -> WeztermFuture<'_, ()> {
        self.as_ref().zoom_pane(pane_id, zoom)
    }

    fn circuit_status(&self) -> CircuitBreakerStatus {
        self.as_ref().circuit_status()
    }

    fn watchdog_warnings(&self) -> WeztermFuture<'_, Vec<String>> {
        self.as_ref().watchdog_warnings()
    }

    fn pane_tiered_scrollback_summary(
        &self,
        pane_id: u64,
    ) -> WeztermFuture<'_, PaneTieredScrollbackSummary> {
        self.as_ref().pane_tiered_scrollback_summary(pane_id)
    }

    // --- ft-xbnl0.2.3: Cx-first overrides for Arc<dyn WeztermInterface> ---
    //
    // Without these explicit overrides, `arc.list_panes_with_cx(cx)` would
    // hit the trait default (which calls `self.list_panes()` — the
    // non-cx method), losing the caller's Cx before reaching the inner
    // impl's `list_panes_with_cx`. These overrides forward `cx` through
    // the Arc boundary so the concrete inner impl's `_with_cx` override
    // (e.g. WeztermClient::list_panes_with_cx routing to
    // MuxPool::list_panes_with_cx) actually runs.

    fn list_panes_with_cx<'a>(&'a self, cx: &'a crate::cx::Cx) -> WeztermFuture<'a, Vec<PaneInfo>> {
        self.as_ref().list_panes_with_cx(cx)
    }

    fn discover_panes_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
    ) -> WeztermFuture<'a, Vec<PaneDiscoveryObservation>> {
        self.as_ref().discover_panes_with_cx(cx)
    }

    fn annotate_pane_domains_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        panes: &'a mut [PaneInfo],
    ) -> WeztermFuture<'a, ()> {
        self.as_ref().annotate_pane_domains_with_cx(cx, panes)
    }

    fn get_pane_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, PaneInfo> {
        self.as_ref().get_pane_with_cx(cx, pane_id)
    }

    fn pane_native_identity_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, Option<MuxPaneIdentity>> {
        self.as_ref().pane_native_identity_with_cx(cx, pane_id)
    }

    fn get_text_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        escapes: bool,
    ) -> WeztermFuture<'a, String> {
        self.as_ref().get_text_with_cx(cx, pane_id, escapes)
    }

    fn get_text_tail_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        escapes: bool,
        tail: Option<usize>,
    ) -> WeztermFuture<'a, MuxPaneText> {
        self.as_ref()
            .get_text_tail_with_cx(cx, pane_id, escapes, tail)
    }

    fn get_semantic_zones_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, MuxSemanticSnapshot> {
        self.as_ref().get_semantic_zones_with_cx(cx, pane_id)
    }

    fn send_text_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        text: &str,
    ) -> WeztermFuture<'a, ()> {
        self.as_ref().send_text_with_cx(cx, pane_id, text)
    }

    fn send_text_no_paste_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        text: &str,
    ) -> WeztermFuture<'a, ()> {
        self.as_ref().send_text_no_paste_with_cx(cx, pane_id, text)
    }

    fn send_text_with_options_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        text: &str,
        no_paste: bool,
        no_newline: bool,
    ) -> WeztermFuture<'a, ()> {
        self.as_ref()
            .send_text_with_options_with_cx(cx, pane_id, text, no_paste, no_newline)
    }

    fn send_control_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        control_char: &str,
    ) -> WeztermFuture<'a, ()> {
        self.as_ref()
            .send_control_with_cx(cx, pane_id, control_char)
    }

    fn send_ctrl_c_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, ()> {
        self.as_ref().send_ctrl_c_with_cx(cx, pane_id)
    }

    fn send_ctrl_d_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, ()> {
        self.as_ref().send_ctrl_d_with_cx(cx, pane_id)
    }

    fn get_pane_direction_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        direction: MoveDirection,
    ) -> WeztermFuture<'a, Option<u64>> {
        self.as_ref()
            .get_pane_direction_with_cx(cx, pane_id, direction)
    }

    fn activate_pane_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, ()> {
        self.as_ref().activate_pane_with_cx(cx, pane_id)
    }

    fn kill_pane_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, ()> {
        self.as_ref().kill_pane_with_cx(cx, pane_id)
    }

    fn zoom_pane_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        zoom: bool,
    ) -> WeztermFuture<'a, ()> {
        self.as_ref().zoom_pane_with_cx(cx, pane_id, zoom)
    }

    fn spawn_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        cwd: Option<&'a str>,
        domain_name: Option<&'a str>,
    ) -> WeztermFuture<'a, u64> {
        self.as_ref().spawn_with_cx(cx, cwd, domain_name)
    }

    fn spawn_targeted_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        cwd: Option<&'a str>,
        domain_name: Option<&'a str>,
        target: SpawnTarget,
    ) -> WeztermFuture<'a, u64> {
        self.as_ref()
            .spawn_targeted_with_cx(cx, cwd, domain_name, target)
    }

    fn split_pane_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        direction: SplitDirection,
        cwd: Option<&'a str>,
        percent: Option<u8>,
    ) -> WeztermFuture<'a, u64> {
        self.as_ref()
            .split_pane_with_cx(cx, pane_id, direction, cwd, percent)
    }

    fn watchdog_warnings_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
    ) -> WeztermFuture<'a, Vec<String>> {
        self.as_ref().watchdog_warnings_with_cx(cx)
    }

    fn pane_tiered_scrollback_summary_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, PaneTieredScrollbackSummary> {
        self.as_ref()
            .pane_tiered_scrollback_summary_with_cx(cx, pane_id)
    }

    fn pane_tiered_scrollback_summaries_bulk_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_ids: &'a [u64],
    ) -> WeztermFuture<'a, Option<Vec<PaneTieredScrollbackBatchEntry>>> {
        self.as_ref()
            .pane_tiered_scrollback_summaries_bulk_with_cx(cx, pane_ids)
    }

    fn evict_warm_scrollback_bulk_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_ids: &'a [u64],
    ) -> WeztermFuture<'a, Option<Vec<PaneTieredScrollbackBatchEntry>>> {
        self.as_ref()
            .evict_warm_scrollback_bulk_with_cx(cx, pane_ids)
    }
}

/// Pane text source backed by a WezTerm handle.
#[derive(Clone)]
pub struct WeztermHandleSource {
    handle: WeztermHandle,
}

impl WeztermHandleSource {
    #[must_use]
    pub fn new(handle: WeztermHandle) -> Self {
        Self { handle }
    }
}

// =============================================================================
// PaneWaiter: shared wait-for logic (substring/regex) with timeout/backoff
// =============================================================================

/// Source of pane text for wait operations.
///
/// This abstraction allows PaneWaiter to be tested without invoking WezTerm.
pub trait PaneTextSource {
    /// Future returned by get_text.
    type Fut<'a>: Future<Output = Result<String>> + Send + 'a
    where
        Self: 'a;

    /// Fetch the complete pane text.
    fn get_text(&self, pane_id: u64, escapes: bool) -> Self::Fut<'_>;

    /// Cx-first sibling of [`get_text`] (ft-xbnl0.2.3 tick 264).
    ///
    /// Default impl delegates to `get_text` (no cancel propagation). Impls
    /// backed by a cx-aware backend (`WeztermClient`, `WeztermHandleSource`)
    /// should override to route through their `_with_cx` siblings so a
    /// caller cx-cancel cleanly aborts the underlying RPC.
    fn get_text_with_cx<'a>(
        &'a self,
        _cx: &'a crate::cx::Cx,
        pane_id: u64,
        escapes: bool,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>
    where
        Self: 'a + Sync,
    {
        Box::pin(async move { self.get_text(pane_id, escapes).await })
    }

    /// Fetch the trailing rows needed by a wait operation.
    ///
    /// Native sources carry this limit to the mux so each poll avoids
    /// hydrating unrelated cold scrollback. Native tails count content rows,
    /// excluding blank screen padding. The default preserves the existing
    /// full-read behavior for sources without a bounded transport, then
    /// slices its result while retaining the caller's capability context.
    /// Zero means empty text and must never become an unbounded backend read.
    fn get_text_tail_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        escapes: bool,
        tail_lines: usize,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>
    where
        Self: 'a + Sync,
    {
        Box::pin(async move {
            if tail_lines == 0 {
                return Ok(String::new());
            }
            let text = self.get_text_with_cx(cx, pane_id, escapes).await?;
            Ok(tail_text(&text, tail_lines).to_string())
        })
    }
}

impl PaneTextSource for WeztermClient {
    type Fut<'a> = Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>;

    fn get_text(&self, pane_id: u64, escapes: bool) -> Self::Fut<'_> {
        Box::pin(async move { self.get_text(pane_id, escapes).await })
    }

    fn get_text_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        escapes: bool,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>
    where
        Self: 'a + Sync,
    {
        Box::pin(async move { self.get_text_with_cx(cx, pane_id, escapes).await })
    }

    fn get_text_tail_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        escapes: bool,
        tail_lines: usize,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>
    where
        Self: 'a + Sync,
    {
        Box::pin(async move {
            // The mux API uses Some(0) for unlimited history; waits use zero
            // for an empty observation and must not forward that sentinel.
            if tail_lines == 0 {
                return Ok(String::new());
            }
            WeztermClient::get_text_tail_with_cx(self, cx, pane_id, escapes, Some(tail_lines))
                .await
                .map(|text| text.text)
        })
    }
}

impl PaneTextSource for WeztermHandleSource {
    type Fut<'a> = WeztermFuture<'a, String>;

    fn get_text(&self, pane_id: u64, escapes: bool) -> Self::Fut<'_> {
        self.handle.get_text(pane_id, escapes)
    }

    fn get_text_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        escapes: bool,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>
    where
        Self: 'a + Sync,
    {
        Box::pin(async move { self.handle.get_text_with_cx(cx, pane_id, escapes).await })
    }

    fn get_text_tail_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        escapes: bool,
        tail_lines: usize,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>
    where
        Self: 'a + Sync,
    {
        Box::pin(async move {
            if tail_lines == 0 {
                return Ok(String::new());
            }
            self.handle
                .get_text_tail_with_cx(cx, pane_id, escapes, Some(tail_lines))
                .await
                .map(|text| text.text)
        })
    }
}

/// Wait matcher kinds for pane text.
#[derive(Debug, Clone)]
pub enum WaitMatcher {
    /// Simple substring match (fast path).
    Substring(String),
    /// Regex match (explicit; use for structured patterns).
    Regex(fancy_regex::Regex),
}

impl WaitMatcher {
    /// Create a substring matcher.
    #[must_use]
    pub fn substring(value: impl Into<String>) -> Self {
        Self::Substring(value.into())
    }

    /// Create a regex matcher from a compiled regex.
    #[must_use]
    pub fn regex(regex: fancy_regex::Regex) -> Self {
        Self::Regex(regex)
    }

    fn matches(&self, haystack: &str) -> Result<bool> {
        match self {
            Self::Substring(needle) => Ok(haystack.contains(needle)),
            Self::Regex(regex) => regex
                .is_match(haystack)
                .map_err(|e| crate::error::PatternError::InvalidRegex(e.to_string()).into()),
        }
    }

    fn description(&self) -> String {
        match self {
            Self::Substring(needle) => format!(
                "substring(len={}, hash={:016x})",
                needle.len(),
                stable_hash(needle.as_bytes())
            ),
            Self::Regex(regex) => {
                let pattern = regex.as_str();
                format!(
                    "regex(len={}, hash={:016x})",
                    pattern.len(),
                    stable_hash(pattern.as_bytes())
                )
            }
        }
    }
}

/// Compile a wait matcher from user-provided pattern parameters.
///
/// This validates regex patterns before any side-effecting send operation
/// begins so higher layers can fail closed on invalid verification input.
pub fn compile_wait_matcher(pattern: &str, regex: bool) -> Result<WaitMatcher> {
    if regex {
        let compiled = fancy_regex::Regex::new(pattern)
            .map_err(|e| crate::error::PatternError::InvalidRegex(e.to_string()))?;
        Ok(WaitMatcher::regex(compiled))
    } else {
        Ok(WaitMatcher::substring(pattern))
    }
}

/// Options for wait-for polling behavior.
#[derive(Debug, Clone)]
pub struct WaitOptions {
    /// Number of tail lines to consider for matching (0 = empty).
    pub tail_lines: usize,
    /// Whether to include escape sequences.
    pub escapes: bool,
    /// Initial polling interval.
    pub poll_initial: Duration,
    /// Maximum polling interval.
    pub poll_max: Duration,
    /// Maximum number of polls before forcing timeout.
    pub max_polls: usize,
}

impl Default for WaitOptions {
    fn default() -> Self {
        Self {
            tail_lines: 200,
            escapes: false,
            poll_initial: Duration::from_millis(50),
            poll_max: Duration::from_secs(1),
            max_polls: 10_000,
        }
    }
}

/// Outcome of a wait-for operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitResult {
    /// Matcher satisfied within timeout.
    Matched { elapsed_ms: u64, polls: usize },
    /// Timeout elapsed (or max_polls reached) without a match.
    TimedOut {
        elapsed_ms: u64,
        polls: usize,
        last_tail_hash: Option<u64>,
    },
    /// The caller's capability context (`Cx`) was cancelled before or
    /// during the wait (ft-xbnl0.2.3). Surfaced only by
    /// [`PaneWaiter::wait_for_with_cx`] when the outer scope abandons
    /// the wait.
    Cancelled {
        /// Human-readable reason for cancellation (matches
        /// `event_stream::WaitResult::Cancelled` shape).
        reason: String,
        /// Number of polls completed before cancellation (0 if
        /// pre-cancelled).
        polls: usize,
    },
}

/// Marker presence snapshot for Codex session summary detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodexSummaryMarkers {
    /// Whether "Token usage:" marker is present.
    pub token_usage: bool,
    /// Whether "codex resume" marker is present.
    pub resume_hint: bool,
}

impl CodexSummaryMarkers {
    #[must_use]
    pub fn complete(self) -> bool {
        self.token_usage && self.resume_hint
    }
}

/// Outcome of waiting for Codex session summary markers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexSummaryWaitResult {
    /// Whether both markers were observed.
    pub matched: bool,
    /// Elapsed time in milliseconds.
    pub elapsed_ms: u64,
    /// Number of polls performed.
    pub polls: usize,
    /// Hash of the last tail observed (for safe debugging).
    pub last_tail_hash: Option<u64>,
    /// Marker snapshot from the last poll.
    pub last_markers: CodexSummaryMarkers,
}

fn wait_deadline_after(start: RuntimeTime, timeout: Duration) -> RuntimeTime {
    start + timeout
}

fn wait_timed_out(deadline: RuntimeTime, now: RuntimeTime) -> bool {
    now >= deadline
}

fn wait_remaining(deadline: RuntimeTime, now: RuntimeTime) -> Duration {
    Duration::from_nanos(deadline.duration_since(now))
}

const WAIT_CX_CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// Project a failed explicit-Cx checkpoint into finite mux/runtime error text.
pub(crate) fn wezterm_cx_error(
    cx: &crate::cx::Cx,
    operation: &'static str,
    fallback: &'static str,
) -> crate::Error {
    use crate::outcome::CancelKind;

    match cx.root_cancel_cause().map(|reason| reason.kind) {
        Some(CancelKind::Deadline | CancelKind::Timeout) => {
            crate::Error::runtime_backend(operation, "capability deadline exceeded")
        }
        Some(CancelKind::PollQuota) => {
            crate::Error::runtime_backend(operation, "capability poll quota exhausted")
        }
        Some(CancelKind::CostBudget) => {
            crate::Error::runtime_backend(operation, "capability cost budget exhausted")
        }
        Some(
            CancelKind::User
            | CancelKind::FailFast
            | CancelKind::RaceLost
            | CancelKind::ParentCancelled
            | CancelKind::ResourceUnavailable
            | CancelKind::Shutdown
            | CancelKind::LinkedExit,
        ) => crate::Error::runtime_cancelled(operation, "capability context cancelled"),
        None => crate::Error::runtime_backend(operation, fallback),
    }
}

fn wezterm_error_is_cancelled(error: &crate::Error) -> bool {
    matches!(
        error,
        crate::Error::Cancelled(_)
            | crate::Error::RuntimeOperation {
                source: crate::error::RuntimeOperationSource::Cancelled(_),
                ..
            }
    )
}

async fn wait_backoff_with_cx(cx: &crate::cx::Cx, duration: Duration) -> Result<()> {
    let deadline = wait_deadline_after(crate::runtime_async::timer_now_with_cx(cx), duration);
    loop {
        cx.checkpoint().map_err(|_| {
            wezterm_cx_error(cx, "wezterm wait backoff", "capability checkpoint failed")
        })?;
        let now = crate::runtime_async::timer_now_with_cx(cx);
        if wait_timed_out(deadline, now) {
            break;
        }
        let remaining = wait_remaining(deadline, now);
        let step = remaining.min(WAIT_CX_CHECK_INTERVAL);
        crate::runtime_async::sleep_with_cx(cx, step)
            .await
            .map_err(|_| wezterm_cx_error(cx, "wezterm wait backoff", "capability timer failed"))?;
    }
    cx.checkpoint()
        .map_err(|_| wezterm_cx_error(cx, "wezterm wait backoff", "capability checkpoint failed"))
}

/// Shared waiter for polling pane text until a matcher succeeds.
pub struct PaneWaiter<'a, S: PaneTextSource + Sync + ?Sized> {
    source: &'a S,
    options: WaitOptions,
}

impl<'a, S: PaneTextSource + Sync + ?Sized> PaneWaiter<'a, S> {
    /// Create a new PaneWaiter with default options.
    #[must_use]
    pub fn new(source: &'a S) -> Self {
        Self {
            source,
            options: WaitOptions::default(),
        }
    }

    /// Override default wait options.
    #[must_use]
    pub fn with_options(mut self, options: WaitOptions) -> Self {
        self.options = options;
        self
    }

    /// Wait for a matcher to appear in the pane within the given timeout.
    pub async fn wait_for(
        &self,
        pane_id: u64,
        matcher: &WaitMatcher,
        timeout: Duration,
    ) -> Result<WaitResult> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.wait_for_with_cx(&cx, pane_id, matcher, timeout).await
    }

    /// Wait for a matcher to appear in the pane, bound to the caller's
    /// asupersync capability context (ft-xbnl0.2.3 Cx-first entry point).
    ///
    /// Semantics mirror [`wait_for`](Self::wait_for) with three
    /// Cx-aware changes:
    ///
    ///   * Pre-flight `cx.checkpoint()` before the first poll. A
    ///     caller-cancelled wait returns `WaitResult::Cancelled`
    ///     immediately without touching the source.
    ///
    ///   * Mid-loop `cx.checkpoint()` immediately after each pane read, before
    ///     matching or the exponential-backoff sleep. A source that completes
    ///     concurrently with cancellation cannot turn abandoned text into a
    ///     successful match.
    ///
    ///   * The between-poll backoff is split into bounded
    ///     [`WAIT_CX_CHECK_INTERVAL`] steps with a checkpoint before and after
    ///     each sleep. Direct cancellation does not wake `sleep_with_cx`
    ///     itself, but is observed no later than the end of the current step.
    ///
    /// The loop invokes `PaneTextSource::get_text_tail_with_cx` with the
    /// configured row limit. Native sources bound the mux read itself; the
    /// default delegates to the source's Cx-aware full read and slices it.
    /// Loop checkpoints and backoff always use the explicit Cx. The ambient
    /// [`wait_for`](Self::wait_for) wrapper delegates here.
    pub async fn wait_for_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        matcher: &WaitMatcher,
        timeout: Duration,
    ) -> Result<WaitResult> {
        if cx.checkpoint().is_err() {
            let error = wezterm_cx_error(
                cx,
                "wezterm pane wait",
                "capability checkpoint failed before wait",
            );
            if wezterm_error_is_cancelled(&error) {
                return Ok(WaitResult::Cancelled {
                    reason: "capability context cancelled before wait".to_string(),
                    polls: 0,
                });
            }
            return Err(error);
        }

        let matcher_desc = matcher.description();
        let start = crate::runtime_async::timer_now_with_cx(cx);
        let deadline = wait_deadline_after(start, timeout);
        let mut polls = 0usize;
        let mut interval = self.options.poll_initial;
        tracing::info!(
            pane_id,
            timeout_ms = ms_u64(timeout),
            matcher = %matcher_desc,
            "wait_for_with_cx start"
        );

        loop {
            polls = next_poll_count(polls);
            let text = self
                .source
                .get_text_tail_with_cx(cx, pane_id, self.options.escapes, self.options.tail_lines)
                .await?;
            if cx.checkpoint().is_err() {
                let error = wezterm_cx_error(
                    cx,
                    "wezterm pane wait",
                    "capability checkpoint failed after pane read",
                );
                if wezterm_error_is_cancelled(&error) {
                    let elapsed_ms = elapsed_ms(cx, start);
                    tracing::info!(
                        pane_id,
                        elapsed_ms,
                        polls,
                        matcher = %matcher_desc,
                        "wait_for_with_cx cancelled after pane read"
                    );
                    return Ok(WaitResult::Cancelled {
                        reason: "capability context cancelled during pane read".to_string(),
                        polls,
                    });
                }
                return Err(error);
            }
            let tail = tail_text(&text, self.options.tail_lines);
            let tail_hash = stable_hash(tail.as_bytes());

            let now = crate::runtime_async::timer_now_with_cx(cx);
            if wait_timed_out(deadline, now) {
                let elapsed_ms = elapsed_ms(cx, start);
                tracing::info!(
                    pane_id,
                    elapsed_ms,
                    polls,
                    matcher = %matcher_desc,
                    "wait_for_with_cx timeout"
                );
                return Ok(WaitResult::TimedOut {
                    elapsed_ms,
                    polls,
                    last_tail_hash: Some(tail_hash),
                });
            }

            if matcher.matches(tail)? {
                let elapsed_ms = elapsed_ms(cx, start);
                tracing::info!(
                    pane_id,
                    elapsed_ms,
                    polls,
                    matcher = %matcher_desc,
                    "wait_for_with_cx matched"
                );
                return Ok(WaitResult::Matched { elapsed_ms, polls });
            }

            if polls >= self.options.max_polls {
                let elapsed_ms = elapsed_ms(cx, start);
                tracing::info!(
                    pane_id,
                    elapsed_ms,
                    polls,
                    matcher = %matcher_desc,
                    "wait_for_with_cx timeout"
                );
                return Ok(WaitResult::TimedOut {
                    elapsed_ms,
                    polls,
                    last_tail_hash: Some(tail_hash),
                });
            }

            if cx.checkpoint().is_err() {
                let error = wezterm_cx_error(
                    cx,
                    "wezterm pane wait",
                    "capability checkpoint failed during wait",
                );
                if wezterm_error_is_cancelled(&error) {
                    let elapsed_ms = elapsed_ms(cx, start);
                    tracing::info!(
                        pane_id,
                        elapsed_ms,
                        polls,
                        matcher = %matcher_desc,
                        "wait_for_with_cx cancelled mid-loop"
                    );
                    return Ok(WaitResult::Cancelled {
                        reason: "capability context cancelled during wait".to_string(),
                        polls,
                    });
                }
                return Err(error);
            }

            let remaining = wait_remaining(deadline, now);
            let sleep_duration = if interval > remaining {
                remaining
            } else {
                interval
            };

            if let Err(error) = wait_backoff_with_cx(cx, sleep_duration).await {
                if wezterm_error_is_cancelled(&error) {
                    let elapsed_ms = elapsed_ms(cx, start);
                    tracing::info!(
                        pane_id,
                        elapsed_ms,
                        polls,
                        matcher = %matcher_desc,
                        "wait_for_with_cx cancelled during sleep"
                    );
                    return Ok(WaitResult::Cancelled {
                        reason: "capability context cancelled during backoff sleep".to_string(),
                        polls,
                    });
                }
                return Err(error);
            }

            interval = interval.saturating_mul(2);
            if interval > self.options.poll_max {
                interval = self.options.poll_max;
            }
        }
    }
}

/// Wait for Codex session summary markers to appear in the pane tail.
///
/// This requires both:
/// - "Token usage:" (summary header)
/// - "codex resume" (resume hint)
///
/// It returns a bounded result with only hashes and marker booleans (no raw text).
pub async fn wait_for_codex_session_summary<S: PaneTextSource + Sync + ?Sized>(
    source: &S,
    pane_id: u64,
    timeout: Duration,
    options: WaitOptions,
) -> Result<CodexSummaryWaitResult> {
    let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
    wait_for_codex_session_summary_with_cx(&cx, source, pane_id, timeout, options).await
}

/// Cx-first `wait_for_codex_session_summary` (ft-xbnl0.2.3).
///
/// Mirrors the legacy function with three Cx-aware changes:
///
///   * Pre-flight `cx.checkpoint()` before the first poll. A
///     caller-cancelled wait returns a typed runtime cancellation error without
///     touching the source.
///
///   * Mid-loop `cx.checkpoint()` immediately after each pane read, before
///     marker evaluation or the exponential-backoff sleep.
///
///   * The between-poll backoff is split into bounded
///     [`WAIT_CX_CHECK_INTERVAL`] steps with explicit checkpoints. Direct
///     cancellation is returned as a typed runtime error rather than a
///     timeout-shaped `matched: false` result.
///
/// The loop invokes `PaneTextSource::get_text_tail_with_cx`, carrying both
/// the configured row limit and caller context to the source. Native sources
/// avoid hydrating unrelated history; sources without a bounded transport
/// fall back to their Cx-aware full read. Loop checkpoints and backoff use `cx`.
pub async fn wait_for_codex_session_summary_with_cx<S: PaneTextSource + Sync + ?Sized>(
    cx: &crate::cx::Cx,
    source: &S,
    pane_id: u64,
    timeout: Duration,
    options: WaitOptions,
) -> Result<CodexSummaryWaitResult> {
    cx.checkpoint().map_err(|_| {
        wezterm_cx_error(
            cx,
            "wezterm wait for Codex summary",
            "capability checkpoint failed before wait",
        )
    })?;

    let start = crate::runtime_async::timer_now_with_cx(cx);
    let deadline = wait_deadline_after(start, timeout);
    let mut polls = 0usize;
    let mut interval = options.poll_initial;

    tracing::info!(
        pane_id,
        timeout_ms = ms_u64(timeout),
        "codex_summary_wait_with_cx start"
    );

    loop {
        polls = next_poll_count(polls);
        let text = source
            .get_text_tail_with_cx(cx, pane_id, options.escapes, options.tail_lines)
            .await?;
        cx.checkpoint().map_err(|_| {
            wezterm_cx_error(
                cx,
                "wezterm wait for Codex summary",
                "capability checkpoint failed after pane read",
            )
        })?;
        let tail = tail_text(&text, options.tail_lines);
        let last_tail_hash = Some(stable_hash(tail.as_bytes()));

        let last_markers = CodexSummaryMarkers {
            token_usage: tail.contains("Token usage:"),
            resume_hint: tail.contains("codex resume"),
        };

        if last_markers.complete() {
            let elapsed_ms = elapsed_ms(cx, start);
            tracing::info!(
                pane_id,
                elapsed_ms,
                polls,
                "codex_summary_wait_with_cx matched"
            );
            return Ok(CodexSummaryWaitResult {
                matched: true,
                elapsed_ms,
                polls,
                last_tail_hash,
                last_markers,
            });
        }

        let now = crate::runtime_async::timer_now_with_cx(cx);
        if wait_timed_out(deadline, now) {
            let elapsed_ms = elapsed_ms(cx, start);
            tracing::info!(
                pane_id,
                elapsed_ms,
                polls,
                "codex_summary_wait_with_cx timeout"
            );
            return Ok(CodexSummaryWaitResult {
                matched: false,
                elapsed_ms,
                polls,
                last_tail_hash,
                last_markers,
            });
        }

        if polls >= options.max_polls {
            let elapsed_ms = elapsed_ms(cx, start);
            tracing::info!(
                pane_id,
                elapsed_ms,
                polls,
                "codex_summary_wait_with_cx timeout"
            );
            return Ok(CodexSummaryWaitResult {
                matched: false,
                elapsed_ms,
                polls,
                last_tail_hash,
                last_markers,
            });
        }

        cx.checkpoint().map_err(|_| {
            wezterm_cx_error(
                cx,
                "wezterm wait for Codex summary",
                "capability checkpoint failed during wait",
            )
        })?;

        let remaining = wait_remaining(deadline, now);
        let sleep_duration = if interval > remaining {
            remaining
        } else {
            interval
        };
        if !sleep_duration.is_zero() {
            wait_backoff_with_cx(cx, sleep_duration).await?;
        }

        interval = interval.saturating_mul(2);
        if interval > options.poll_max {
            interval = options.poll_max;
        }
    }
}

pub(crate) fn elapsed_ms(cx: &crate::cx::Cx, start: RuntimeTime) -> u64 {
    crate::runtime_async::timer_now_with_cx(cx).duration_since(start) / 1_000_000
}

pub(crate) fn next_poll_count(polls: usize) -> usize {
    polls.saturating_add(1)
}

pub(crate) fn next_retry_attempt(attempt: usize) -> usize {
    attempt.saturating_add(1)
}

pub(crate) fn stable_hash(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64; // FNV-1a offset basis
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Return a borrowed suffix containing at most `tail_lines` lines.
///
/// This is called on every pane-wait poll, so retaining a slice avoids copying
/// the hot scrollback tail solely to hash or match it.
pub(crate) fn tail_text(text: &str, tail_lines: usize) -> &str {
    if tail_lines == 0 {
        return "";
    }

    let bytes = text.as_bytes();
    let mut iter = memchr::memrchr_iter(b'\n', bytes);
    let mut cutoff = None;

    // If text ends with \n, that trailing newline is part of the last line,
    // not a separator. We need to skip one extra newline to get the right count.
    let count = if bytes.last() == Some(&b'\n') {
        tail_lines.saturating_add(1)
    } else {
        tail_lines
    };

    for _ in 0..count {
        if let Some(pos) = iter.next() {
            cutoff = Some(pos);
        } else {
            // Not enough lines, return everything
            return text;
        }
    }

    // cutoff points to the newline BEFORE our desired output
    match cutoff {
        Some(pos) if pos + 1 < bytes.len() => &text[pos + 1..],
        _ => text,
    }
}

fn ms_u64(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::Arc;

    #[test]
    fn native_pane_identity_roundtrips_without_accepting_ambiguous_fields() {
        let identity = MuxPaneIdentity {
            session_incarnation: [0x11; 16],
            durable_pane_id: [0x22; 16],
            pane_registration: [0x33; 16],
        };
        let wire = serde_json::to_value(identity).unwrap();
        assert_eq!(
            serde_json::from_value::<MuxPaneIdentity>(wire.clone()).unwrap(),
            identity
        );
        assert!(identity.is_valid());

        let mut unknown = wire.clone();
        unknown["host_identity"] = serde_json::json!("not-a-mux-issued-identity");
        assert!(serde_json::from_value::<MuxPaneIdentity>(unknown).is_err());

        for field in [
            "session_incarnation",
            "durable_pane_id",
            "pane_registration",
        ] {
            let mut missing = wire.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<MuxPaneIdentity>(missing).is_err());

            let mut truncated = wire.clone();
            truncated[field] = serde_json::json!([1, 2, 3]);
            assert!(serde_json::from_value::<MuxPaneIdentity>(truncated).is_err());

            let mut nil = wire.clone();
            nil[field] = serde_json::to_value([0u8; 16]).unwrap();
            let decoded = serde_json::from_value::<MuxPaneIdentity>(nil).unwrap();
            assert!(!decoded.is_valid(), "{field} must not be nil");
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn native_pane_identity_preserves_every_mux_issued_component() {
        let native = codec::PaneIdentityV1 {
            session_incarnation: mux::MuxSessionIncarnation::from_bytes([0x14; 16]),
            durable_pane_id: [0x25; 16],
            pane_registration: codec::ReliablePaneRegistrationIdentityV1::from_bytes([0x36; 16]),
        };
        assert_eq!(
            MuxPaneIdentity::from(native),
            MuxPaneIdentity {
                session_incarnation: [0x14; 16],
                durable_pane_id: [0x25; 16],
                pane_registration: [0x36; 16],
            }
        );
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn native_pane_identity_trait_reaches_the_real_mux_client() {
        run_async_test(async {
            let cx = crate::cx::for_testing();
            let client = isolated_cli_client();
            assert!(client.mux_pool.is_none());
            let error = MuxInterface::pane_native_identity_with_cx(&client, &cx, 7)
                .await
                .expect_err("a native client must not silently use the unsupported default");
            assert!(matches!(
                error,
                crate::Error::Wezterm(WeztermError::CommandFailed(ref detail))
                    if detail == "native pane identity requires a direct mux connection"
            ));
        });
    }

    #[test]
    fn native_pane_identity_and_cancellation_forward_through_arc_and_unified() {
        run_async_test(async {
            let cx = crate::cx::for_testing();
            let mock = Arc::new(MockWezterm::new());
            mock.add_default_pane(7).await;
            let identity = MuxPaneIdentity {
                session_incarnation: [0x11; 16],
                durable_pane_id: [0x22; 16],
                pane_registration: [0x33; 16],
            };
            mock.set_pane_native_identity_with_cx(&cx, 7, Some(identity))
                .await
                .unwrap();
            let handle: MuxHandle = mock;
            let unified = UnifiedClient::from_handle(
                handle.clone(),
                BackendSelection {
                    kind: BackendKind::Cli,
                    reason: "native identity forwarding fixture".to_string(),
                    compatibility: None,
                },
            );
            for backend in [&handle as &dyn MuxInterface, &unified as &dyn MuxInterface] {
                assert_eq!(
                    backend.pane_native_identity_with_cx(&cx, 7).await.unwrap(),
                    Some(identity)
                );
                let observations = backend.discover_panes_with_cx(&cx).await.unwrap();
                assert_eq!(observations.len(), 1);
                assert_eq!(observations[0].pane.pane_id, 7);
                assert_eq!(observations[0].registration, identity.registration());
            }

            cx.cancel_with(
                crate::outcome::CancelKind::User,
                Some("identity read cancelled"),
            );
            for backend in [&handle as &dyn MuxInterface, &unified as &dyn MuxInterface] {
                assert!(backend.pane_native_identity_with_cx(&cx, 7).await.is_err());
                assert!(backend.discover_panes_with_cx(&cx).await.is_err());
            }
        });
    }

    #[test]
    fn cli_metadata_cannot_claim_native_discovery_registration() {
        let session = [1u8; 16];
        let registration = [2u8; 16];
        let pane: PaneInfo = serde_json::from_value(serde_json::json!({
            "pane_id": 7,
            "tab_id": 1,
            "window_id": 1,
            "session_incarnation": session,
            "pane_registration": registration,
            "registration": { "session_incarnation": session, "pane_registration": registration }
        }))
        .unwrap();
        assert!(pane.extra.contains_key("registration"));
        assert!(PaneDiscoveryObservation::from(pane).registration.is_none());
        assert!(MuxPaneRegistration::new([0; 16], [2; 16]).is_none());
        assert!(MuxPaneRegistration::new([1; 16], [0; 16]).is_none());
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn mux_reported_domains_override_the_cwd_guess() {
        let pane = |pane_id: u64, cwd: &str| -> PaneInfo {
            serde_json::from_value(serde_json::json!({
                "pane_id": pane_id,
                "tab_id": 1,
                "window_id": 1,
                "cwd": cwd,
            }))
            .expect("pane fixture")
        };
        // A proxied remote pane whose cwd looks local, a local pane whose cwd
        // names a host, and a pane the mux no longer has.
        let mut panes = vec![
            pane(3, "file:///Users/me"),
            pane(4, "file://build-host/home/me"),
            pane(5, "file:///tmp"),
            pane(6, "file:///tmp"),
        ];
        let named = |pane_id, domain_id, name: &str| codec::PaneDomainEntryV1 {
            pane_id,
            outcome: codec::PaneDomainOutcomeV1::Named {
                domain_id,
                domain_name: name.to_string(),
            },
        };
        apply_pane_domain_entries(
            &mut panes,
            &[
                named(3, 7, "trj"),
                named(4, 0, "local"),
                codec::PaneDomainEntryV1 {
                    pane_id: 5,
                    outcome: codec::PaneDomainOutcomeV1::Unnamed { domain_id: 9 },
                },
                // Misaligned entry: never attributed to pane 6.
                named(99, 1, "elsewhere"),
            ],
        );
        assert_eq!(panes[0].inferred_domain(), "trj");
        assert_eq!(panes[0].domain_id, Some(7));
        assert_eq!(panes[1].inferred_domain(), "local");
        assert_eq!(panes[2].domain_id, Some(9));
        assert_eq!(panes[2].inferred_domain(), "domain:9");
        assert_eq!(panes[2].effective_domain(), "unknown");
        assert_eq!(panes[3].domain_id, None);
        assert_eq!(panes[3].domain_name, None);
    }

    #[cfg(all(feature = "vendored", unix))]
    fn coherent_domain_test_response() -> codec::ListPanesWithDomainsV1Response {
        codec::ListPanesWithDomainsV1Response {
            outcome: codec::ListPanesWithDomainsOutcomeV1::Snapshot {
                session_incarnation: mux::MuxSessionIncarnation::from_bytes([1; 16]),
                snapshot_revision: mux::TopologyRevision::new(42),
                panes: (1..=3)
                    .map(|id| codec::PaneWithDomainV1 {
                        pane: mux::tab::PaneEntry {
                            pane_id: id,
                            tab_id: 4,
                            window_id: 5,
                            title: format!("observed-pane-{id}"),
                            size: frankenterm_term::TerminalSize::default(),
                            working_dir: Some(
                                mux::tab::SerdeUrl::try_from(
                                    if id == 1 {
                                        "file:///looks/local"
                                    } else {
                                        "file://misleading-remote.example/work"
                                    }
                                    .to_owned(),
                                )
                                .unwrap(),
                            ),
                            alt_screen_active: id == 2,
                            is_active_pane: id == 1,
                            is_zoomed_pane: false,
                            workspace: "default".to_string(),
                            cursor_pos: mux::renderable::StableCursorPosition::default(),
                            physical_top: 0,
                            top_row: 0,
                            left_col: 0,
                            tty_name: None,
                        },
                        pane_registration: codec::ReliablePaneRegistrationIdentityV1::from_bytes(
                            [id as u8; 16],
                        ),
                        domain: match id {
                            1 => codec::PaneDomainOutcomeV1::Named {
                                domain_id: 7,
                                domain_name: "remote-build".to_string(),
                            },
                            2 => codec::PaneDomainOutcomeV1::Named {
                                domain_id: 0,
                                domain_name: "local".to_string(),
                            },
                            _ => codec::PaneDomainOutcomeV1::Unnamed { domain_id: 9 },
                        },
                    })
                    .collect(),
            },
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn coherent_pane_domains_keep_metadata_and_domains_in_one_projection() {
        let response = coherent_domain_test_response();
        let observations = pane_observations_from_domain_snapshot(&response).unwrap();
        for observation in &observations {
            assert_eq!(
                observation.registration,
                MuxPaneRegistration::new([1; 16], [observation.pane.pane_id as u8; 16])
            );
        }
        let panes = observations
            .into_iter()
            .map(|observation| observation.pane)
            .collect::<Vec<_>>();
        assert_eq!(panes.len(), 3);
        assert_eq!(panes[0].pane_id, 1);
        assert_eq!(panes[0].title.as_deref(), Some("observed-pane-1"));
        assert_eq!(panes[0].domain_id, Some(7));
        assert_eq!(panes[0].inferred_domain(), "remote-build");
        assert_eq!(panes[1].domain_id, Some(0));
        assert_eq!(panes[1].inferred_domain(), "local");
        assert_eq!(panes[1].mux_alt_screen_active(), Some(true));
        assert_eq!(panes[2].domain_id, Some(9));
        assert_eq!(panes[2].domain_name, None);
        assert_eq!(panes[2].inferred_domain(), "domain:9");
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn legacy_pane_projection_includes_floating_panes() {
        let codec::ListPanesWithDomainsOutcomeV1::Snapshot { mut panes, .. } =
            coherent_domain_test_response().outcome
        else {
            panic!("fixture must be a snapshot");
        };
        let floating = panes.pop().unwrap().pane;
        let response = codec::ListPanesResponse {
            tabs: panes
                .into_iter()
                .map(|entry| mux::tab::PaneNode::Leaf(entry.pane))
                .collect(),
            tab_titles: Vec::new(),
            window_titles: std::collections::HashMap::new(),
            floating_panes: vec![codec::FloatingPaneSnapshotEntry {
                rect: mux::tab::FloatingPaneRect {
                    left: 0,
                    top: 0,
                    width: floating.size.cols,
                    height: floating.size.rows,
                },
                pane: floating,
                z_order: 0,
                visible: true,
                pinned: false,
                opacity: 1.0,
                focused: false,
            }],
        };
        response.validate_floating_panes().unwrap();
        let panes = pane_info_from_mux_response(&response);
        assert_eq!(
            panes.iter().map(|pane| pane.pane_id).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(panes[2].title.as_deref(), Some("observed-pane-3"));
        assert!(panes.iter().all(|pane| pane.domain_id.is_none()));
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn later_domain_annotation_preserves_coherent_entries_in_a_mixed_inventory() {
        let mut panes = pane_observations_from_domain_snapshot(&coherent_domain_test_response())
            .unwrap()
            .into_iter()
            .map(|observation| observation.pane)
            .collect::<Vec<_>>();
        let mut legacy_pane = panes[0].clone();
        legacy_pane.pane_id = 4;
        legacy_pane.domain_id = None;
        legacy_pane.domain_name = None;
        panes.push(legacy_pane);
        let entries = panes
            .iter()
            .map(|pane| codec::PaneDomainEntryV1 {
                pane_id: pane.pane_id as usize,
                outcome: codec::PaneDomainOutcomeV1::Named {
                    domain_id: 100,
                    domain_name: "successor-domain".to_string(),
                },
            })
            .collect::<Vec<_>>();
        apply_pane_domain_entries(&mut panes, &entries);
        assert_eq!(panes[0].inferred_domain(), "remote-build");
        assert_eq!(panes[1].inferred_domain(), "local");
        assert_eq!(panes[2].inferred_domain(), "domain:9");
        assert_eq!(panes[0].domain_id, Some(7));
        assert_eq!(panes[1].domain_id, Some(0));
        assert_eq!(panes[2].domain_id, Some(9));
        assert_eq!(panes[3].domain_id, Some(100));
        assert_eq!(panes[3].inferred_domain(), "successor-domain");
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn coherent_pane_domain_unavailability_never_becomes_an_empty_inventory() {
        for outcome in [
            codec::ListPanesWithDomainsOutcomeV1::Contended {
                attempts: 3,
                first_revision: mux::TopologyRevision::new(10),
                last_revision: mux::TopologyRevision::new(11),
            },
            codec::ListPanesWithDomainsOutcomeV1::RevisionExhausted,
            codec::ListPanesWithDomainsOutcomeV1::Snapshot {
                session_incarnation: mux::MuxSessionIncarnation::from_bytes([0; 16]),
                snapshot_revision: mux::TopologyRevision::new(1),
                panes: Vec::new(),
            },
        ] {
            assert!(
                pane_observations_from_domain_snapshot(&codec::ListPanesWithDomainsV1Response {
                    outcome
                })
                .is_err()
            );
        }
        let empty = codec::ListPanesWithDomainsV1Response {
            outcome: codec::ListPanesWithDomainsOutcomeV1::Snapshot {
                session_incarnation: mux::MuxSessionIncarnation::from_bytes([1; 16]),
                snapshot_revision: mux::TopologyRevision::new(1),
                panes: Vec::new(),
            },
        };
        assert!(
            pane_observations_from_domain_snapshot(&empty)
                .unwrap()
                .is_empty()
        );
    }

    /// Exercise the production WeztermClient -> MuxPool -> DirectMuxClient
    /// path on an isolated Unix socket. The server accepts only the requested
    /// listing dialect; a separate annotation query is a causal test failure.
    #[cfg(all(feature = "vendored", unix))]
    fn coherent_pane_listing_fixture(
        peer_codec: usize,
        response: codec::ListPanesWithDomainsV1Response,
        annotate: bool,
    ) -> (Result<Vec<PaneDiscoveryObservation>>, Vec<&'static str>) {
        use codec::{Pdu, UnitResponse};
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir_in("/tmp").expect("listing fixture directory");
        let socket_path = dir.path().join("list.sock");
        let listener = UnixListener::bind(&socket_path).expect("listing fixture listener");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("listing fixture connection");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buffer = codec::StreamingPduBuffer::new();
            let mut requests = Vec::new();
            loop {
                let mut bytes = [0u8; 4096];
                let count = stream.read(&mut bytes).expect("read listing request");
                if count == 0 {
                    break;
                }
                buffer.extend_from_slice(&bytes[..count]);
                while let Some(decoded) =
                    Pdu::stream_decode(&mut buffer).expect("decode listing request")
                {
                    let reply = match decoded.pdu {
                        Pdu::GetCodecVersion(_) => {
                            Pdu::GetCodecVersionResponse(codec::GetCodecVersionResponse {
                                codec_vers: peer_codec,
                                version_string: "coherent-listing-fixture".to_string(),
                                executable_path: std::path::PathBuf::from("/fixture/ft"),
                                config_file_path: None,
                                min_supported: codec::CODEC_VERSION_MIN_SUPPORTED,
                            })
                        }
                        Pdu::SetClientId(_) => Pdu::UnitResponse(UnitResponse {}),
                        Pdu::ListPanesWithDomainsV1(_) => {
                            assert!(
                                peer_codec >= codec::LIST_PANES_WITH_DOMAINS_V1_MIN_CODEC_VERSION
                            );
                            requests.push("coherent");
                            Pdu::ListPanesWithDomainsV1Response(response.clone())
                        }
                        Pdu::ListPanes(_) => {
                            assert!(
                                peer_codec < codec::LIST_PANES_WITH_DOMAINS_V1_MIN_CODEC_VERSION,
                                "a failed coherent observation must not silently downgrade"
                            );
                            requests.push("legacy");
                            let codec::ListPanesWithDomainsOutcomeV1::Snapshot { panes, .. } =
                                &response.outcome
                            else {
                                panic!("legacy fixture needs pane metadata");
                            };
                            Pdu::ListPanesResponse(codec::ListPanesResponse {
                                tabs: panes
                                    .iter()
                                    .map(|entry| mux::tab::PaneNode::Leaf(entry.pane.clone()))
                                    .collect(),
                                tab_titles: Vec::new(),
                                window_titles: std::collections::HashMap::new(),
                                floating_panes: Vec::new(),
                            })
                        }
                        other => panic!("unexpected listing fixture request: {}", other.pdu_name()),
                    };
                    let mut frame = Vec::new();
                    reply
                        .encode(&mut frame, decoded.serial)
                        .expect("encode listing reply");
                    stream.write_all(&frame).expect("write listing reply");
                }
            }
            requests
        });
        let mut result = None;
        run_async_test(async {
            let pool = Arc::new(crate::vendored::MuxPool::new(
                crate::vendored::MuxPoolConfig {
                    mux: crate::vendored::DirectMuxClientConfig {
                        read_timeout: Duration::from_secs(2),
                        ..crate::vendored::DirectMuxClientConfig::default()
                            .with_socket_path(&socket_path)
                    },
                    ..crate::vendored::MuxPoolConfig::default()
                },
            ));
            let client = isolated_cli_client_with_socket(socket_path.to_string_lossy())
                .with_mux_pool(pool.clone());
            let cx = crate::cx::for_testing();
            let mut listed = client.discover_panes_with_cx(&cx).await;
            if annotate && let Ok(observations) = listed.as_mut() {
                let mut panes = observations
                    .iter()
                    .map(|observation| observation.pane.clone())
                    .collect::<Vec<_>>();
                client.annotate_pane_domains_with_cx(&cx, &mut panes).await;
                for (observation, pane) in observations.iter_mut().zip(panes) {
                    observation.pane = pane;
                }
            }
            result = Some(listed);
            let stats = pool.stats_with_cx(&cx).await.unwrap();
            assert_eq!(stats.connections_created, 1);
            assert_eq!(stats.recovery_attempts, 0);
        });
        (
            result.unwrap(),
            server.join().expect("listing fixture completes"),
        )
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn native_listing_uses_one_coherent_request_without_later_domain_annotation() {
        let (result, requests) = coherent_pane_listing_fixture(
            codec::CODEC_VERSION,
            coherent_domain_test_response(),
            true,
        );
        let panes = result.unwrap();
        assert_eq!(requests, vec!["coherent"]);
        assert_eq!(
            panes
                .iter()
                .map(|observation| observation.pane.inferred_domain())
                .collect::<Vec<_>>(),
            vec!["remote-build", "local", "domain:9"]
        );
        for observation in panes {
            assert_eq!(
                observation.registration,
                MuxPaneRegistration::new([1; 16], [observation.pane.pane_id as u8; 16])
            );
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn native_listing_uses_legacy_metadata_only_after_older_codec_refusal() {
        let (result, requests) =
            coherent_pane_listing_fixture(72, coherent_domain_test_response(), false);
        let panes = result.unwrap();
        assert_eq!(requests, vec!["legacy"]);
        assert_eq!(panes.len(), 3);
        assert!(
            panes
                .iter()
                .all(|observation| observation.pane.domain_id.is_none()
                    && observation.pane.domain_name.is_none()
                    && observation.registration.is_none())
        );
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn native_listing_does_not_downgrade_contended_or_invalid_coherent_inventory() {
        let mut duplicate = coherent_domain_test_response();
        if let codec::ListPanesWithDomainsOutcomeV1::Snapshot { panes, .. } = &mut duplicate.outcome
        {
            panes[1].pane_registration = panes[0].pane_registration;
        }
        for response in [
            codec::ListPanesWithDomainsV1Response {
                outcome: codec::ListPanesWithDomainsOutcomeV1::Contended {
                    attempts: 3,
                    first_revision: mux::TopologyRevision::new(1),
                    last_revision: mux::TopologyRevision::new(2),
                },
            },
            codec::ListPanesWithDomainsV1Response {
                outcome: codec::ListPanesWithDomainsOutcomeV1::RevisionExhausted,
            },
            duplicate,
        ] {
            let (result, requests) =
                coherent_pane_listing_fixture(codec::CODEC_VERSION, response, false);
            assert!(result.is_err());
            assert_eq!(requests, vec!["coherent"]);
        }
    }

    #[test]
    fn pane_text_tail_counts_content_rows_not_blank_screen_padding() {
        // A tall pane that printed two lines tails to its content, whole.
        let mut screen = String::from("marker\n% \n");
        screen.push_str(&"\n".repeat(113));
        let text = MuxPaneText::from_full_text(screen.clone(), Some(50));
        assert!(!text.truncated);
        assert_eq!(text.text, screen);
        assert_eq!(text.original_lines, 115);

        let text = MuxPaneText::from_full_text("a\nb\nc\n\n   \n".to_string(), Some(2));
        assert!(text.truncated);
        assert_eq!(text.text, "b\nc");
        assert_eq!(text.original_lines, 5);

        let full = "a\nb\n".to_string();
        for tail in [None, Some(0), Some(2), Some(9)] {
            let text = MuxPaneText::from_full_text(full.clone(), tail);
            assert!(!text.truncated, "tail {tail:?}");
            assert_eq!(text.text, full);
        }
    }

    #[test]
    fn paste_submit_splits_trailing_line_endings_into_one_enter() {
        assert_eq!(split_paste_submit("hello\n"), ("hello", true));
        assert_eq!(split_paste_submit("refresh\n\n"), ("refresh", true));
        assert_eq!(split_paste_submit("a\nb\r\n"), ("a\nb", true));
        assert_eq!(split_paste_submit("\n"), ("", true));
        assert_eq!(split_paste_submit("no newline"), ("no newline", false));
        assert_eq!(split_paste_submit(""), ("", false));
    }

    #[cfg(all(feature = "vendored", unix))]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum CompositeSendFault {
        None,
        RefusePaste,
        RefuseEnter,
        LoseEnterReply,
        InitialVersionSkew,
        VersionSkewAfterPaste,
    }

    #[cfg(all(feature = "vendored", unix))]
    #[derive(Debug, Default)]
    struct CompositeSendTrace {
        requests: Vec<(&'static str, Vec<u8>)>,
        effects: Vec<(&'static str, Vec<u8>)>,
    }

    /// Exercise the production client, connection pool and codec over an owned
    /// Unix socket. The server records applied effects independently from the
    /// replies it sends, so a lost/refused Enter cannot erase a successful paste.
    #[cfg(all(feature = "vendored", unix))]
    fn composite_send_fixture(
        text: &str,
        no_paste: bool,
        no_newline: bool,
        fault: CompositeSendFault,
    ) -> (Result<()>, CompositeSendTrace, CircuitBreakerStatus) {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use std::time::Instant;

        use crate::vendored::{DirectMuxClientConfig, MuxPool, MuxPoolConfig};
        use codec::{Pdu, PduWireIdent, StreamingPduBuffer, UnitResponse};

        let directory = tempfile::tempdir().expect("composite send socket directory");
        let socket_path = directory.path().join("composite-send.sock");
        let listener = UnixListener::bind(&socket_path).expect("bind composite send fixture");
        listener
            .set_nonblocking(true)
            .expect("bounded fixture accept");
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut trace = CompositeSendTrace::default();
            let connections = if fault == CompositeSendFault::VersionSkewAfterPaste {
                2
            } else {
                1
            };
            for connection in 0..connections {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "fixture connection timed out");
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("fixture accept failed: {error}"),
                    }
                };
                stream
                    .set_nonblocking(false)
                    .expect("blocking fixture stream with bounded I/O");
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .expect("bounded fixture reads");
                stream
                    .set_write_timeout(Some(Duration::from_secs(2)))
                    .expect("bounded fixture writes");
                let mut buffer = StreamingPduBuffer::new();
                loop {
                    let mut bytes = [0u8; 4096];
                    let count = stream.read(&mut bytes).expect("read fixture request");
                    if count == 0 {
                        break;
                    }
                    buffer.extend_from_slice(&bytes[..count]);
                    while let Some(decoded) =
                        Pdu::stream_decode(&mut buffer).expect("decode request")
                    {
                        let response = match decoded.pdu {
                            Pdu::GetCodecVersion(_) => {
                                let skew = fault == CompositeSendFault::InitialVersionSkew
                                    || (fault == CompositeSendFault::VersionSkewAfterPaste
                                        && connection == 1);
                                Pdu::GetCodecVersionResponse(codec::GetCodecVersionResponse {
                                    codec_vers: if skew {
                                        codec::CODEC_VERSION + 1
                                    } else {
                                        codec::CODEC_VERSION
                                    },
                                    version_string: "frankenterm-composite-send-test".to_owned(),
                                    executable_path: std::path::PathBuf::from(
                                        "/fixture/frankenterm",
                                    ),
                                    config_file_path: None,
                                    min_supported: if skew {
                                        codec::CODEC_VERSION + 1
                                    } else {
                                        codec::CODEC_VERSION_MIN_SUPPORTED
                                    },
                                })
                            }
                            Pdu::SetClientId(_) => Pdu::UnitResponse(UnitResponse {}),
                            Pdu::SendPaste(request) => {
                                assert_eq!(request.pane_id, 77);
                                let effect = ("paste", request.data.into_bytes());
                                trace.requests.push(effect.clone());
                                if fault == CompositeSendFault::RefusePaste {
                                    Pdu::ErrorResponse(codec::ErrorResponse::policy_rejected(
                                        <codec::SendPaste as PduWireIdent>::IDENT,
                                    ))
                                } else {
                                    trace.effects.push(effect);
                                    Pdu::UnitResponse(UnitResponse {})
                                }
                            }
                            Pdu::WriteToPane(request) => {
                                assert_eq!(request.pane_id, 77);
                                let effect = ("write", request.data);
                                trace.requests.push(effect.clone());
                                if fault == CompositeSendFault::RefuseEnter {
                                    Pdu::ErrorResponse(codec::ErrorResponse::policy_rejected(
                                        <codec::WriteToPane as PduWireIdent>::IDENT,
                                    ))
                                } else {
                                    trace.effects.push(effect);
                                    if fault == CompositeSendFault::LoseEnterReply {
                                        return trace;
                                    }
                                    Pdu::UnitResponse(UnitResponse {})
                                }
                            }
                            other => panic!("unexpected composite fixture request: {other:?}"),
                        };
                        let mut encoded = Vec::new();
                        response
                            .encode(&mut encoded, decoded.serial)
                            .expect("encode fixture reply");
                        stream.write_all(&encoded).expect("write fixture reply");
                    }
                }
            }
            trace
        });

        let mut result = None;
        let mut circuit_status = None;
        run_async_test(async {
            let pool = Arc::new(MuxPool::new(MuxPoolConfig {
                pool: crate::pool::PoolConfig {
                    max_size: 1,
                    idle_timeout: if fault == CompositeSendFault::VersionSkewAfterPaste {
                        Duration::ZERO
                    } else {
                        Duration::from_secs(60)
                    },
                    acquire_timeout: Duration::from_secs(2),
                },
                mux: DirectMuxClientConfig {
                    connect_timeout: Duration::from_secs(2),
                    read_timeout: Duration::from_secs(2),
                    write_timeout: Duration::from_secs(2),
                    ..DirectMuxClientConfig::default().with_socket_path(&socket_path)
                },
                ..MuxPoolConfig::default()
            }));
            let mut client = isolated_cli_client_with_socket(socket_path.to_string_lossy())
                .with_mux_pool(Arc::clone(&pool));
            // A framed refusal must clear an earlier backend failure, while a
            // lost reply must add one. Effect uncertainty is a separate axis.
            let mut circuit = CircuitBreaker::new(CircuitBreakerConfig::default());
            circuit.record_failure();
            client.mux_circuit_breaker = Arc::new(Mutex::new(circuit));
            client.mux_circuit_key = None;
            let cx = crate::cx::for_testing();
            result = Some(
                client
                    .send_text_with_options_with_cx(&cx, 77, text, no_paste, no_newline)
                    .await,
            );
            circuit_status = Some(client.mux_circuit_breaker.lock().unwrap().status());
            let stats = pool.stats_with_cx(&cx).await.expect("fixture pool stats");
            assert_eq!(
                stats.connections_created,
                u64::from(fault != CompositeSendFault::InitialVersionSkew)
            );
            assert_eq!(
                stats.connections_failed,
                u64::from(matches!(
                    fault,
                    CompositeSendFault::InitialVersionSkew
                        | CompositeSendFault::VersionSkewAfterPaste
                ))
            );
            assert_eq!(stats.recovery_attempts, 0, "mutations must not replay");
            drop(client);
            drop(pool);
        });
        let trace = server.join().expect("composite send fixture completes");
        (result.unwrap(), trace, circuit_status.unwrap())
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn composite_paste_retains_uncertainty_after_the_body_is_applied() {
        for fault in [
            CompositeSendFault::RefuseEnter,
            CompositeSendFault::LoseEnterReply,
        ] {
            let (result, trace, health) = composite_send_fixture("command", false, false, fault);
            let error = result.expect_err("a partial composite send cannot certify failure");
            let crate::Error::Wezterm(WeztermError::MuxRejection(rejection)) = error else {
                panic!("whole-operation uncertainty must retain typed authority");
            };
            assert_eq!(
                rejection,
                MuxRejection::indeterminate(
                    MuxOperation::SendText,
                    Some(MuxObjectIdentity {
                        kind: MuxObjectKind::Pane,
                        id: 77
                    }),
                )
            );
            assert_eq!(
                trace.requests,
                vec![("paste", b"command".to_vec()), ("write", b"\r".to_vec())]
            );
            if fault == CompositeSendFault::RefuseEnter {
                assert_eq!(trace.effects, vec![("paste", b"command".to_vec())]);
                assert_eq!(
                    health.consecutive_failures, 0,
                    "framed refusal proves mux health"
                );
            } else {
                assert_eq!(trace.effects, trace.requests);
                assert_eq!(
                    health.consecutive_failures, 2,
                    "lost reply retains backend failure evidence"
                );
            }
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn composite_paste_preserves_single_operation_refusal_authority() {
        for (text, no_paste, no_newline, fault, request) in [
            (
                "command",
                false,
                false,
                CompositeSendFault::RefusePaste,
                ("paste", b"command".to_vec()),
            ),
            (
                "",
                false,
                false,
                CompositeSendFault::RefuseEnter,
                ("write", b"\r".to_vec()),
            ),
            (
                "command",
                true,
                false,
                CompositeSendFault::RefuseEnter,
                ("write", b"command\n".to_vec()),
            ),
            (
                "command",
                false,
                true,
                CompositeSendFault::RefusePaste,
                ("paste", b"command".to_vec()),
            ),
        ] {
            let (result, trace, health) = composite_send_fixture(text, no_paste, no_newline, fault);
            let error = result.expect_err("server refused before applying any input");
            let crate::Error::Wezterm(WeztermError::MuxRejection(rejection)) = error else {
                panic!("pre-effect refusal must retain typed authority");
            };
            // The pool keeps a validated remote NOT_APPLIED refusal
            // determinate (532db2676), as a single operation reports it:
            // without an acknowledged body, there is no composite promotion.
            assert_eq!(
                rejection,
                MuxRejection {
                    code: MuxRejectionCode::PolicyRejected,
                    operation: MuxOperation::SendText,
                    object: None,
                    effect: MuxEffectCertainty::NotApplied,
                    retry: MuxRetryAuthority::Never,
                },
                "{text:?} no_paste={no_paste} no_newline={no_newline} {fault:?}"
            );
            assert!(rejection.has_consistent_authority());
            assert_eq!(trace.requests, vec![request]);
            assert!(trace.effects.is_empty());
            assert_eq!(health.consecutive_failures, 0);
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn composite_paste_reconnect_failure_cannot_erase_the_applied_body() {
        // The production multiline pause lets the zero-idle-timeout pool
        // replace the acknowledged paste's connection before sending Enter.
        // Version skew proves Enter was never admitted, but the prior paste
        // still makes replaying the entire command unsafe.
        let body = "line one\nline two";
        let (result, trace, health) = composite_send_fixture(
            body,
            false,
            false,
            CompositeSendFault::VersionSkewAfterPaste,
        );
        let error = result.expect_err("reconnecting for Enter failed after paste committed");
        let crate::Error::Wezterm(WeztermError::MuxRejection(rejection)) = error else {
            panic!("second-leg version skew must become whole-send uncertainty");
        };
        assert_eq!(
            rejection,
            MuxRejection::indeterminate(
                MuxOperation::SendText,
                Some(MuxObjectIdentity {
                    kind: MuxObjectKind::Pane,
                    id: 77
                })
            )
        );
        assert_eq!(trace.requests, vec![("paste", body.as_bytes().to_vec())]);
        assert_eq!(trace.effects, trace.requests);
        assert_eq!(health.consecutive_failures, 2);
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn composite_paste_initial_version_skew_preserves_pre_effect_authority() {
        let (result, trace, health) = composite_send_fixture(
            "command",
            false,
            false,
            CompositeSendFault::InitialVersionSkew,
        );
        assert!(matches!(
            result,
            Err(crate::Error::Wezterm(WeztermError::VersionSkew { .. }))
        ));
        assert!(trace.requests.is_empty());
        assert!(trace.effects.is_empty());
        assert_eq!(health.consecutive_failures, 2);
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn composite_paste_success_preserves_body_then_enter_order() {
        let (result, trace, health) =
            composite_send_fixture("command", false, false, CompositeSendFault::None);
        result.expect("both paste and Enter were acknowledged");
        assert_eq!(
            trace.requests,
            vec![("paste", b"command".to_vec()), ("write", b"\r".to_vec())]
        );
        assert_eq!(trace.effects, trace.requests);
        assert_eq!(health.consecutive_failures, 0);
    }

    fn fixture_cli_binding(
        directory: &std::path::Path,
        binary: &str,
        socket: Option<&str>,
    ) -> CliTransportBinding {
        CliTransportBinding {
            binary: directory.join(binary),
            socket: socket.map(|socket| directory.join(socket)),
            path: Some(std::ffi::OsString::from("/captured/search/path")),
            directory: directory.to_path_buf(),
        }
    }

    #[test]
    fn cli_transport_circuits_isolate_sockets_and_binaries_but_share_the_same_target() {
        let directory = tempfile::tempdir().unwrap();
        let bind = |binary, socket| fixture_cli_binding(directory.path(), binary, Some(socket));
        let a = WeztermClient::new()
            .with_cli_binding(bind("wezterm-a", "mux-a"))
            .unwrap();
        let same = WeztermClient::new()
            .with_cli_binding(bind("wezterm-a", "mux-a"))
            .unwrap();
        let other_socket = WeztermClient::new()
            .with_cli_binding(bind("wezterm-a", "mux-b"))
            .unwrap();
        let other_binary = WeztermClient::new()
            .with_cli_binding(bind("wezterm-b", "mux-a"))
            .unwrap();
        assert!(Arc::ptr_eq(&a.circuit_breaker, &same.circuit_breaker));
        for _ in 0..3 {
            a.circuit_record_mutation_evidence(CliMutationCircuitEvidence::BackendFailure);
        }
        assert!(same.circuit_guard().is_err());
        assert!(other_socket.circuit_guard().is_ok());
        assert!(other_binary.circuit_guard().is_ok());
    }

    #[test]
    fn empty_cli_socket_selector_stays_empty_and_private() {
        let captured = CliTransportBinding::capture(Some("")).unwrap();
        assert_eq!(captured.socket.as_deref(), Some(std::path::Path::new("")));
        let directory = tempfile::tempdir().unwrap();
        let bind = || {
            let mut binding = fixture_cli_binding(directory.path(), "wezterm", None);
            binding.socket = Some(std::path::PathBuf::new());
            binding
        };
        assert_ne!(
            bind().key(),
            fixture_cli_binding(directory.path(), "wezterm", None).key()
        );
        let a = WeztermClient::new().with_cli_binding(bind()).unwrap();
        let b = WeztermClient::new().with_cli_binding(bind()).unwrap();
        assert!(!Arc::ptr_eq(&a.circuit_breaker, &b.circuit_breaker));
    }

    #[test]
    fn unresolved_cli_health_persists_for_clones_without_cross_client_contamination() {
        let directory = tempfile::tempdir().unwrap();
        let bind = || fixture_cli_binding(directory.path(), "wezterm", None);
        let client = WeztermClient::new();
        let first = client.with_cli_binding(bind()).unwrap();
        for _ in 0..3 {
            first.circuit_record_mutation_evidence(CliMutationCircuitEvidence::BackendFailure);
        }
        let later = client.clone().with_cli_binding(bind()).unwrap();
        let unrelated = WeztermClient::new().with_cli_binding(bind()).unwrap();
        assert!(Arc::ptr_eq(&first.circuit_breaker, &later.circuit_breaker));
        assert!(!Arc::ptr_eq(
            &first.circuit_breaker,
            &unrelated.circuit_breaker
        ));
        assert!(later.circuit_guard().is_err());
        assert!(unrelated.circuit_guard().is_ok());
    }

    #[test]
    fn mutation_receipt_settles_its_original_transport_after_selector_change() {
        let directory = tempfile::tempdir().unwrap();
        let client = WeztermClient::new();
        let original = client
            .with_cli_binding(fixture_cli_binding(
                directory.path(),
                "wezterm-a",
                Some("mux"),
            ))
            .unwrap();
        let replacement = client
            .with_cli_binding(fixture_cli_binding(
                directory.path(),
                "wezterm-b",
                Some("mux"),
            ))
            .unwrap();
        original.circuit_record_mutation_evidence(CliMutationCircuitEvidence::BackendFailure);
        replacement.circuit_record_mutation_evidence(CliMutationCircuitEvidence::BackendFailure);
        let result = client.settle_cli_pane_id_mutation(
            "spawn_targeted",
            CliMutationOutcome {
                result: Ok("malformed-pane-id".to_string()),
                circuit_evidence: CliMutationCircuitEvidence::SuccessfulResponse,
                circuit: Some(Arc::clone(&original.circuit_breaker)),
            },
        );
        assert!(result.is_err());
        assert_eq!(original.circuit_status().consecutive_failures, 2);
        assert_eq!(replacement.circuit_status().consecutive_failures, 1);
        assert_eq!(client.circuit_status().consecutive_failures, 1);
        let configured = client
            .clone()
            .with_circuit_breaker_config(CircuitBreakerConfig::new(1, 1, Duration::from_secs(60)));
        assert_eq!(configured.circuit_status().failure_threshold, 1);
        assert_eq!(configured.circuit_status().consecutive_failures, 0);
        assert_eq!(client.circuit_status().consecutive_failures, 1);
    }

    #[cfg(unix)]
    #[test]
    fn cli_command_uses_the_binding_that_was_admitted() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let working_directory = directory.path().canonicalize().unwrap();
        let script = working_directory.join("wezterm-a");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' \"$WEZTERM_UNIX_SOCKET\" \"$PATH\" \"$PWD\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let client = WeztermClient::new().with_retries(1);
        let admitted = client
            .with_cli_binding(fixture_cli_binding(
                &working_directory,
                "wezterm-a",
                Some("mux-a"),
            ))
            .unwrap();
        // A later invocation selects another binary/socket before the older
        // invocation runs. The older command and settlement retain their lease.
        let replacement = client
            .with_cli_binding(fixture_cli_binding(
                &working_directory,
                "wezterm-b",
                Some("mux-b"),
            ))
            .unwrap();
        run_async_test(async {
            let cx = crate::cx::for_testing();
            let output = admitted
                .run_cli_with_retry_with_cx(&cx, &["cli", "list"])
                .await
                .unwrap();
            assert_eq!(
                output,
                format!(
                    "{}\n/captured/search/path\n{}\n",
                    working_directory.join("mux-a").display(),
                    working_directory.display(),
                )
            );
        });
        assert!(!Arc::ptr_eq(
            &admitted.circuit_breaker,
            &replacement.circuit_breaker
        ));
        assert_eq!(
            admitted
                .circuit_breaker
                .lock()
                .unwrap()
                .telemetry()
                .snapshot()
                .successes_recorded,
            1,
        );
        assert_eq!(
            replacement
                .circuit_breaker
                .lock()
                .unwrap()
                .telemetry()
                .snapshot()
                .successes_recorded,
            0,
        );
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn mux_health_uses_the_pool_selector_and_detaches_when_the_pool_changes() {
        use crate::vendored::{DirectMuxClientConfig, MuxPool, MuxPoolConfig};

        let directory = tempfile::tempdir().unwrap();
        let pool = |name| {
            Arc::new(MuxPool::new(MuxPoolConfig {
                mux: DirectMuxClientConfig::default().with_socket_path(directory.path().join(name)),
                ..MuxPoolConfig::default()
            }))
        };
        let a = WeztermClient::new().with_mux_pool(pool("mux-a"));
        // A different CLI socket override must not change the selected pool's
        // transport identity.
        let same =
            WeztermClient::with_socket("unrelated-cli-selector").with_mux_pool(pool("mux-a"));
        let a_circuit = a.mux_circuit_for_operation().unwrap();
        assert!(Arc::ptr_eq(
            &a_circuit,
            &same.mux_circuit_for_operation().unwrap()
        ));
        for _ in 0..3 {
            a.mux_circuit_record_evidence(MuxCircuitEvidence::BackendFailure);
        }
        assert!(!a.mux_circuit_guard().unwrap());
        a.stock_wezterm_peer.store(true, Ordering::Release);
        let changed = a.clone().with_mux_pool(pool("mux-b"));
        assert!(changed.mux_circuit_guard().unwrap());
        assert!(!changed.stock_wezterm_peer.load(Ordering::Acquire));
        assert!(a.stock_wezterm_peer.load(Ordering::Acquire));
        assert!(!Arc::ptr_eq(
            &a_circuit,
            &changed.mux_circuit_for_operation().unwrap()
        ));
        assert_eq!(
            a_circuit.lock().unwrap().status().state,
            CircuitStateKind::Open
        );
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn implicit_mux_health_is_shared_only_by_clients_of_the_same_pool() {
        use crate::vendored::{MuxPool, MuxPoolConfig};

        let pool = Arc::new(MuxPool::new(MuxPoolConfig::default()));
        let a = WeztermClient::new().with_mux_pool(Arc::clone(&pool));
        let same = WeztermClient::new().with_mux_pool(pool);
        let other =
            WeztermClient::new().with_mux_pool(Arc::new(MuxPool::new(MuxPoolConfig::default())));
        assert!(Arc::ptr_eq(
            &a.mux_circuit_for_operation().unwrap(),
            &same.mux_circuit_for_operation().unwrap()
        ));
        for _ in 0..3 {
            a.mux_circuit_record_evidence(MuxCircuitEvidence::BackendFailure);
        }
        assert!(!same.mux_circuit_guard().unwrap());
        assert!(other.mux_circuit_guard().unwrap());
    }

    fn isolated_cli_client() -> WeztermClient {
        WeztermClient::new().with_circuit_breaker_config(CircuitBreakerConfig::default())
    }

    fn isolated_cli_client_with_socket(socket_path: impl Into<String>) -> WeztermClient {
        WeztermClient::with_socket(socket_path)
            .with_circuit_breaker_config(CircuitBreakerConfig::default())
    }

    #[cfg(all(feature = "web", feature = "vendored", unix))]
    #[test]
    fn native_identity_and_snapshot_without_pool_refuse_before_cli_fallback() {
        run_async_test(async {
            let cx = crate::cx::for_testing();
            let identity = codec::PaneIdentityV1 {
                session_incarnation: mux::MuxSessionIncarnation::from_bytes([0x11; 16]),
                durable_pane_id: [0x22; 16],
                pane_registration: codec::ReliablePaneRegistrationIdentityV1::from_bytes(
                    [0x33; 16],
                ),
            };
            let scope = crate::web::terminal_projection::scope_for_identity(
                frankenterm_terminal_wire::Id::new("unconfigured-native-fixture").unwrap(),
                &identity,
                frankenterm_terminal_wire::WireU64(1),
            )
            .unwrap();
            for explicit_socket in [false, true] {
                let client = if explicit_socket {
                    isolated_cli_client_with_socket("/tmp/frankenterm-unconfigured-native.sock")
                } else {
                    isolated_cli_client()
                }
                .with_circuit_breaker_config(CircuitBreakerConfig::new(
                    1,
                    1,
                    Duration::from_secs(60),
                ));
                assert!(client.mux_pool.is_none());
                // A mistaken CLI fallback must fail this test without ever
                // launching a subprocess against the operator's environment.
                client.circuit_record_mutation_evidence(CliMutationCircuitEvidence::BackendFailure);
                assert_eq!(client.circuit_status().state, CircuitStateKind::Open);
                let identity_error = client
                    .pane_native_identity_with_cx(&cx, 7)
                    .await
                    .expect_err(
                        "a capture UUID or CLI listing cannot substitute for native identity",
                    );
                assert!(matches!(
                    identity_error,
                    crate::Error::Wezterm(WeztermError::CommandFailed(ref detail))
                        if detail == "native pane identity requires a direct mux connection"
                ));
                assert!(matches!(
                    client.terminal_snapshot_with_cx(
                        &cx, 7, &identity, scope.clone(), frankenterm_terminal_wire::WireU64(1),
                    ).await,
                    Err(crate::web::terminal_projection::TerminalProjectionError::BackendUnavailable)
                ));
                assert_eq!(client.circuit_status().state, CircuitStateKind::Open);
                assert_eq!(client.circuit_status().consecutive_failures, 1);
            }
        });
    }

    #[test]
    fn split_percent_preserves_full_non_degenerate_range() {
        assert_eq!(normalize_split_percent(0), 1);
        assert_eq!(normalize_split_percent(1), 1);
        assert_eq!(normalize_split_percent(7), 7);
        assert_eq!(normalize_split_percent(50), 50);
        assert_eq!(normalize_split_percent(99), 99);
        assert_eq!(normalize_split_percent(100), 99);
        assert_eq!(normalize_split_percent(u8::MAX), 99);
    }

    #[test]
    fn tiered_scrollback_bulk_request_validation_is_uniform_and_bounded() {
        assert!(
            validate_pane_tiered_scrollback_bulk_request(&[])
                .unwrap_err()
                .to_string()
                .contains("at least one pane")
        );
        let maximum = u64::try_from(PANE_TIERED_SCROLLBACK_BULK_MAX_PANES)
            .expect("bulk pane maximum fits u64");
        let oversized = (0..=maximum).collect::<Vec<_>>();
        assert!(
            validate_pane_tiered_scrollback_bulk_request(&oversized)
                .unwrap_err()
                .to_string()
                .contains("maximum is 256")
        );
        assert!(
            validate_pane_tiered_scrollback_bulk_request(&[3, 5, 3])
                .unwrap_err()
                .to_string()
                .contains("repeats pane 3")
        );
        let exact = (0..maximum).collect::<Vec<_>>();
        validate_pane_tiered_scrollback_bulk_request(&exact)
            .expect("the exact unique maximum must remain admissible");
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn mux_split_request_applies_endpoint_normalization_in_every_direction() {
        let directions = [
            (
                SplitDirection::Left,
                mux::tab::SplitDirection::Horizontal,
                false,
            ),
            (
                SplitDirection::Right,
                mux::tab::SplitDirection::Horizontal,
                true,
            ),
            (
                SplitDirection::Top,
                mux::tab::SplitDirection::Vertical,
                false,
            ),
            (
                SplitDirection::Bottom,
                mux::tab::SplitDirection::Vertical,
                true,
            ),
        ];
        let percentages = [(Some(0), 1), (Some(1), 1), (Some(99), 99), (Some(100), 99)];

        for (direction, expected_direction, expected_target_is_second) in directions {
            for (percent, expected_percent) in percentages {
                let request = WeztermClient::mux_split_request(7, direction, None, percent)
                    .expect("bounded pane id must produce a direct split request");
                assert_eq!(request.split_request.direction, expected_direction);
                assert_eq!(
                    request.split_request.target_is_second,
                    expected_target_is_second
                );
                assert_eq!(
                    request.split_request.size,
                    mux::tab::SplitSize::Percent(expected_percent)
                );
            }

            let default_request = WeztermClient::mux_split_request(7, direction, None, None)
                .expect("bounded pane id must produce a default split request");
            assert_eq!(
                default_request.split_request.size,
                mux::tab::SplitSize::Percent(50)
            );
        }
    }

    fn run_async_test<F>(future: F)
    where
        F: std::future::Future<Output = ()>,
    {
        use crate::runtime_async::CompatRuntime;
        let runtime = crate::runtime_async::RuntimeBuilder::current_thread()
            .enable_all()
            .build()
            .expect("failed to build wezterm test runtime");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(future);
        }));
        crate::runtime_async::test_support::finish_test_runtime(runtime, result);
    }

    struct StaticPaneText(&'static str);

    impl PaneTextSource for StaticPaneText {
        type Fut<'a> = Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>;

        fn get_text(&self, _pane_id: u64, _escapes: bool) -> Self::Fut<'_> {
            Box::pin(async move { Ok(self.0.to_string()) })
        }
    }

    struct CancelAfterReadPaneText(&'static str);

    impl PaneTextSource for CancelAfterReadPaneText {
        type Fut<'a> = Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>;

        fn get_text(&self, _pane_id: u64, _escapes: bool) -> Self::Fut<'_> {
            Box::pin(async move { Ok(self.0.to_string()) })
        }

        fn get_text_with_cx<'a>(
            &'a self,
            cx: &'a crate::cx::Cx,
            _pane_id: u64,
            _escapes: bool,
        ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>
        where
            Self: 'a + Sync,
        {
            Box::pin(async move {
                cx.cancel_with(
                    crate::outcome::CancelKind::User,
                    Some("SECRET cancellation during pane read"),
                );
                Ok(self.0.to_string())
            })
        }
    }

    struct TailRecordingPaneText {
        text: &'static str,
        requests: Mutex<Vec<(u64, bool, usize)>>,
    }

    impl TailRecordingPaneText {
        fn new(text: &'static str) -> Self {
            Self {
                text,
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl PaneTextSource for TailRecordingPaneText {
        type Fut<'a> = std::future::Ready<Result<String>>;

        fn get_text(&self, _pane_id: u64, _escapes: bool) -> Self::Fut<'_> {
            panic!("wait polling must not fetch the complete history");
        }

        fn get_text_tail_with_cx<'a>(
            &'a self,
            _cx: &'a crate::cx::Cx,
            pane_id: u64,
            escapes: bool,
            tail_lines: usize,
        ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>
        where
            Self: 'a + Sync,
        {
            self.requests
                .lock()
                .unwrap()
                .push((pane_id, escapes, tail_lines));
            // An over-returning source also exercises the waiter's final
            // defensive slice, independently of transport-side bounds.
            Box::pin(async move { Ok(self.text.to_string()) })
        }
    }

    #[test]
    fn pane_info_deserializes_minimal() {
        let json = r#"{
            "pane_id": 1,
            "tab_id": 2,
            "window_id": 3
        }"#;

        let pane: PaneInfo = serde_json::from_str(json).unwrap();
        assert_eq!(pane.pane_id, 1);
        assert_eq!(pane.tab_id, 2);
        assert_eq!(pane.window_id, 3);
        assert_eq!(pane.effective_domain(), "local");
        assert_eq!(pane.effective_rows(), 24);
        assert_eq!(pane.effective_cols(), 80);
    }

    #[test]
    fn pane_info_deserializes_full() {
        let json = r#"{
            "pane_id": 1,
            "tab_id": 2,
            "window_id": 3,
            "domain_name": "local",
            "domain_id": 0,
            "workspace": "default",
            "title": "zsh",
            "cwd": "file:///home/user",
            "size": {
                "rows": 48,
                "cols": 120,
                "pixel_width": 960,
                "pixel_height": 720,
                "dpi": 96
            },
            "cursor_x": 10,
            "cursor_y": 5,
            "cursor_visibility": "Visible",
            "is_active": true,
            "is_zoomed": false,
            "tty_name": "/dev/pts/0"
        }"#;

        let pane: PaneInfo = serde_json::from_str(json).unwrap();
        assert_eq!(pane.pane_id, 1);
        assert_eq!(pane.effective_domain(), "local");
        assert_eq!(pane.effective_rows(), 48);
        assert_eq!(pane.effective_cols(), 120);
        assert_eq!(pane.effective_title(), "zsh");
        assert!(pane.is_active);
        assert!(!pane.is_zoomed);

        let size = pane.size.as_ref().unwrap();
        assert_eq!(size.pixel_width, Some(960));
        assert_eq!(size.dpi, Some(96));
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn pane_info_from_mux_entry_saturates_large_geometry() {
        let entry = mux::tab::PaneEntry {
            window_id: 1,
            tab_id: 2,
            pane_id: 3,
            title: "large".to_string(),
            size: frankenterm_term::TerminalSize {
                rows: usize::MAX,
                cols: (u32::MAX as usize).saturating_add(1),
                pixel_width: usize::MAX,
                pixel_height: (u32::MAX as usize).saturating_add(1),
                dpi: 96,
            },
            working_dir: None,
            alt_screen_active: false,
            is_active_pane: true,
            is_zoomed_pane: false,
            workspace: "default".to_string(),
            cursor_pos: mux::renderable::StableCursorPosition {
                x: usize::MAX,
                y: isize::MAX,
                ..Default::default()
            },
            physical_top: 0,
            top_row: usize::MAX,
            left_col: usize::MAX,
            tty_name: None,
        };

        let pane = PaneInfo::from(&entry);
        assert_eq!(pane.mux_alt_screen_active(), Some(false));
        let size = pane.size.expect("mux pane info should include size");

        assert_eq!(size.rows, u32::MAX);
        assert_eq!(size.cols, u32::MAX);
        assert_eq!(size.pixel_width, Some(u32::MAX));
        assert_eq!(size.pixel_height, Some(u32::MAX));
        assert_eq!(pane.cursor_x, Some(u32::MAX));
        assert_eq!(pane.cursor_y, Some(u32::MAX));
        assert_eq!(pane.left_col, Some(u32::MAX));
        assert_eq!(pane.top_row, Some(i64::MAX));
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn pane_info_from_mux_entry_reports_alt_screen_and_cli_json_does_not() {
        let entry = mux::tab::PaneEntry {
            window_id: 1,
            tab_id: 2,
            pane_id: 3,
            title: "vim".to_string(),
            size: frankenterm_term::TerminalSize::default(),
            working_dir: None,
            alt_screen_active: true,
            is_active_pane: true,
            is_zoomed_pane: false,
            workspace: "default".to_string(),
            cursor_pos: mux::renderable::StableCursorPosition::default(),
            physical_top: 0,
            top_row: 0,
            left_col: 0,
            tty_name: None,
        };
        let pane = PaneInfo::from(&entry);
        assert_eq!(pane.mux_alt_screen_active(), Some(true));
        // It survives the JSON round trip ft list / IPC use.
        let round_trip: PaneInfo =
            serde_json::from_value(serde_json::to_value(&pane).unwrap()).unwrap();
        assert_eq!(round_trip.mux_alt_screen_active(), Some(true));

        let cli: PaneInfo =
            serde_json::from_str(r#"{"pane_id": 1, "tab_id": 1, "window_id": 1}"#).unwrap();
        assert_eq!(cli.mux_alt_screen_active(), None);
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn pane_info_from_mux_entry_clamps_negative_cursor_row_to_zero() {
        let entry = mux::tab::PaneEntry {
            window_id: 1,
            tab_id: 2,
            pane_id: 3,
            title: "negative".to_string(),
            size: frankenterm_term::TerminalSize::default(),
            working_dir: None,
            alt_screen_active: false,
            is_active_pane: true,
            is_zoomed_pane: false,
            workspace: "default".to_string(),
            cursor_pos: mux::renderable::StableCursorPosition {
                y: -1,
                ..Default::default()
            },
            physical_top: 0,
            top_row: 0,
            left_col: 0,
            tty_name: None,
        };

        let pane = PaneInfo::from(&entry);

        assert_eq!(pane.cursor_y, Some(0));
    }

    #[test]
    fn pane_info_tolerates_unknown_fields() {
        let json = r#"{
            "pane_id": 1,
            "tab_id": 2,
            "window_id": 3,
            "some_future_field": "value",
            "another_new_thing": 42
        }"#;

        let pane: PaneInfo = serde_json::from_str(json).unwrap();
        assert_eq!(pane.pane_id, 1);
        assert_eq!(pane.extra.len(), 2);
        assert_eq!(pane.extra.get("some_future_field").unwrap(), "value");
    }

    #[test]
    fn pane_info_flat_rows_cols_fallback() {
        let json = r#"{
            "pane_id": 1,
            "tab_id": 2,
            "window_id": 3,
            "rows": 30,
            "cols": 100
        }"#;

        let pane: PaneInfo = serde_json::from_str(json).unwrap();
        assert_eq!(pane.effective_rows(), 30);
        assert_eq!(pane.effective_cols(), 100);
    }

    #[test]
    fn cwd_info_parses_local() {
        let cwd = CwdInfo::parse("file:///home/user/projects");
        assert!(!cwd.is_remote);
        assert_eq!(cwd.path, "/home/user/projects");
        assert_eq!(cwd.host, "");
    }

    #[test]
    fn cwd_info_parses_remote() {
        let cwd = CwdInfo::parse("file://remote-server/home/user");
        assert!(cwd.is_remote);
        assert_eq!(cwd.path, "/home/user");
        assert_eq!(cwd.host, "remote-server");
    }

    #[test]
    fn cwd_info_percent_decodes_file_uri_paths() {
        let cwd = CwdInfo::parse("file:///home/user/agent%20workspace/%E2%9C%93");
        assert!(!cwd.is_remote);
        assert_eq!(cwd.path, "/home/user/agent workspace/✓");
        assert_eq!(cwd.raw_uri, "file:///home/user/agent%20workspace/%E2%9C%93");

        let cwd = CwdInfo::parse("file://remote-server/srv/agent%20workspace");
        assert!(cwd.is_remote);
        assert_eq!(cwd.host, "remote-server");
        assert_eq!(cwd.path, "/srv/agent workspace");
    }

    #[test]
    fn cwd_info_treats_file_uri_localhost_as_local() {
        let cwd = CwdInfo::parse("file://localhost/home/user/project");
        assert!(!cwd.is_remote);
        assert_eq!(cwd.host, "");
        assert_eq!(cwd.path, "/home/user/project");

        let cwd = CwdInfo::parse("file://LOCALHOST");
        assert!(!cwd.is_remote);
        assert_eq!(cwd.host, "");
        assert_eq!(cwd.path, "");
    }

    #[test]
    fn cwd_info_domain_alias_names_only_a_remote_host() {
        assert_eq!(
            CwdInfo::parse("file://prod/home/agent").domain_alias(),
            Some("ssh:prod".to_string())
        );
        assert_eq!(CwdInfo::parse("file:///home/agent").domain_alias(), None);
        assert_eq!(
            CwdInfo::parse("file://localhost/home/agent").domain_alias(),
            None
        );
        assert_eq!(CwdInfo::parse("/home/agent").domain_alias(), None);
        assert_eq!(CwdInfo::parse("").domain_alias(), None);
    }

    #[test]
    fn cwd_info_treats_this_machines_hostname_as_local() {
        // OSC 7 reports file://$HOSTNAME/... for every local shell.
        let local = CwdInfo::parse_with_local_hostname(
            "file://mac-mini-max/Users/agent/projects",
            Some("mac-mini-max"),
        );
        assert!(!local.is_remote);
        assert_eq!(local.host, "");
        assert_eq!(local.path, "/Users/agent/projects");
        assert_eq!(local.domain_alias(), None);

        // Case and the short/qualified forms of the same name are local too.
        for (host, hostname) in [
            ("Mac-Mini-Max", "mac-mini-max"),
            ("mac-mini-max", "Mac-mini-max.local"),
            ("mac-mini-max.local", "mac-mini-max"),
        ] {
            let cwd =
                CwdInfo::parse_with_local_hostname(&format!("file://{host}/tmp"), Some(hostname));
            assert!(!cwd.is_remote, "{host} names {hostname}");
        }
        let host_only =
            CwdInfo::parse_with_local_hostname("file://mac-mini-max", Some("mac-mini-max"));
        assert!(!host_only.is_remote);

        // Another machine stays remote, including one sharing a first label.
        for (host, hostname) in [
            ("hetzner1", Some("mac-mini-max")),
            ("db1.prod", Some("db1.dev")),
            ("mac-mini-max", None),
        ] {
            let cwd = CwdInfo::parse_with_local_hostname(&format!("file://{host}/data"), hostname);
            assert!(cwd.is_remote, "{host} vs {hostname:?}");
            assert_eq!(cwd.domain_alias(), Some(format!("ssh:{host}")));
        }
    }

    #[test]
    fn cwd_info_accepts_case_insensitive_file_scheme() {
        let cwd = CwdInfo::parse("FILE://LOCALHOST/home/user/project");
        assert!(!cwd.is_remote);
        assert_eq!(cwd.host, "");
        assert_eq!(cwd.path, "/home/user/project");
        assert_eq!(cwd.raw_uri, "FILE://LOCALHOST/home/user/project");

        let cwd = CwdInfo::parse("File://remote-server/home/user");
        assert!(cwd.is_remote);
        assert_eq!(cwd.host, "remote-server");
        assert_eq!(cwd.path, "/home/user");
    }

    #[test]
    fn cwd_info_preserves_invalid_percent_encoded_file_uri_path() {
        let cwd = CwdInfo::parse("file:///tmp/%FF");
        assert_eq!(cwd.path, "/tmp/%FF");
    }

    #[test]
    fn cwd_info_parses_empty() {
        let cwd = CwdInfo::parse("");
        assert!(!cwd.is_remote);
        assert_eq!(cwd.path, "");
        assert_eq!(cwd.host, "");
    }

    #[test]
    fn cwd_info_parses_raw_path() {
        let cwd = CwdInfo::parse("/home/user");
        assert!(!cwd.is_remote);
        assert_eq!(cwd.path, "/home/user");
        assert_eq!(cwd.host, "");
    }

    #[test]
    fn pane_info_infers_domain_from_cwd() {
        let json = r#"{
            "pane_id": 1,
            "tab_id": 2,
            "window_id": 3,
            "cwd": "file://prod-server/home/deploy"
        }"#;

        let pane: PaneInfo = serde_json::from_str(json).unwrap();
        assert_eq!(pane.inferred_domain(), "ssh:prod-server");
    }

    #[test]
    fn pane_info_explicit_domain_takes_priority() {
        let json = r#"{
            "pane_id": 1,
            "tab_id": 2,
            "window_id": 3,
            "domain_name": "my-ssh-domain",
            "cwd": "file://other-server/home/user"
        }"#;

        let pane: PaneInfo = serde_json::from_str(json).unwrap();
        // Explicit domain_name takes precedence over cwd inference
        assert_eq!(pane.inferred_domain(), "my-ssh-domain");
    }

    #[test]
    fn client_can_be_created() {
        let client = WeztermClient::new();
        assert_eq!(client.timeout_secs, DEFAULT_TIMEOUT_SECS);
        assert_eq!(client.retry_attempts, DEFAULT_RETRY_ATTEMPTS);
    }

    #[test]
    fn client_with_socket() {
        let client = WeztermClient::with_socket("/tmp/test.sock");
        assert_eq!(client.socket_path.as_deref(), Some("/tmp/test.sock"));
    }

    #[test]
    fn client_with_timeout() {
        let client = WeztermClient::new().with_timeout(60);
        assert_eq!(client.timeout_secs, 60);
    }

    #[test]
    fn client_with_retries() {
        let client = WeztermClient::new().with_retries(5).with_retry_delay_ms(10);
        assert_eq!(client.retry_attempts, 5);
        assert_eq!(client.retry_delay_ms, 10);
    }

    /// ft-xbnl0.2.3 Cx-first: `activate_pane_with_cx` must honor the
    /// socket-path pre-check before any async I/O is dispatched. With a
    /// socket path pointing at a guaranteed-nonexistent location, the
    /// Cx-first entry point short-circuits to `SocketNotFound` without
    /// touching cx's timeout budget or spawning wezterm. Pins the
    /// new `run_cli_with_cx` -> `run_cli_with_pane_check_with_cx` ->
    /// `activate_pane_with_cx` call chain (regression guard: if a
    /// future refactor accidentally bypassed the pre-check on the cx
    /// path, this test would surface a different error variant —
    /// CliNotFound, Timeout, or CommandFailed — instead of the
    /// expected SocketNotFound).
    #[test]
    fn activate_pane_with_cx_short_circuits_on_missing_socket() {
        run_async_test(async {
            // Use a path under the temp dir that we guarantee doesn't
            // exist by appending a fresh unique component.
            let bogus = std::env::temp_dir().join(format!(
                "ft-rusticmaple-tick40-no-such-socket-{}-{}.sock",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0),
            ));
            assert!(
                !bogus.exists(),
                "precondition: test socket path must not exist"
            );
            let client = isolated_cli_client_with_socket(bogus.to_string_lossy().into_owned());

            let cx = crate::cx::for_request();
            let err = client
                .activate_pane_with_cx(&cx, 42)
                .await
                .expect_err("missing socket should short-circuit");

            match err {
                crate::Error::Wezterm(WeztermError::SocketNotFound(path)) => {
                    assert_eq!(path, bogus.to_string_lossy());
                }
                other => {
                    panic!("expected Wezterm(SocketNotFound) from cx-first path, got {other:?}")
                }
            }
        });
    }

    /// ft-xbnl0.2.3 Cx-first: `kill_pane_with_cx` follows the same
    /// short-circuit contract as `activate_pane_with_cx` — a missing
    /// socket must surface as `SocketNotFound` via
    /// `run_cli_with_pane_check_with_cx`, not as a subprocess error.
    #[test]
    fn kill_pane_with_cx_short_circuits_on_missing_socket() {
        run_async_test(async {
            let bogus = std::env::temp_dir().join(format!(
                "ft-rusticmaple-tick41-kill-no-such-socket-{}-{}.sock",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0),
            ));
            assert!(
                !bogus.exists(),
                "precondition: test socket path must not exist"
            );
            let client = isolated_cli_client_with_socket(bogus.to_string_lossy().into_owned());

            let cx = crate::cx::for_request();
            let err = client
                .kill_pane_with_cx(&cx, 7)
                .await
                .expect_err("missing socket should short-circuit");

            match err {
                crate::Error::Wezterm(WeztermError::SocketNotFound(path)) => {
                    assert_eq!(path, bogus.to_string_lossy());
                }
                other => {
                    panic!(
                        "expected Wezterm(SocketNotFound) from kill_pane cx-first path, got {other:?}"
                    )
                }
            }
        });
    }

    /// ft-xbnl0.2.3 Cx-first: `zoom_pane_with_cx` follows the same
    /// short-circuit contract, and exercises both `zoom=true` and
    /// `zoom=false` (the `--unzoom` branch) so a regression in arg
    /// construction on the Cx path would be caught.
    #[test]
    fn zoom_pane_with_cx_short_circuits_on_missing_socket() {
        run_async_test(async {
            let bogus = std::env::temp_dir().join(format!(
                "ft-rusticmaple-tick41-zoom-no-such-socket-{}-{}.sock",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0),
            ));
            assert!(
                !bogus.exists(),
                "precondition: test socket path must not exist"
            );
            let client = isolated_cli_client_with_socket(bogus.to_string_lossy().into_owned());
            let cx = crate::cx::for_request();

            // Zoom path (no --unzoom arg).
            let err_zoom = client
                .zoom_pane_with_cx(&cx, 11, true)
                .await
                .expect_err("missing socket should short-circuit zoom");
            match err_zoom {
                crate::Error::Wezterm(WeztermError::SocketNotFound(path)) => {
                    assert_eq!(path, bogus.to_string_lossy());
                }
                other => {
                    panic!("expected Wezterm(SocketNotFound) on zoom=true path, got {other:?}")
                }
            }

            // Unzoom path (appends --unzoom arg).
            let err_unzoom = client
                .zoom_pane_with_cx(&cx, 11, false)
                .await
                .expect_err("missing socket should short-circuit unzoom");
            match err_unzoom {
                crate::Error::Wezterm(WeztermError::SocketNotFound(path)) => {
                    assert_eq!(path, bogus.to_string_lossy());
                }
                other => {
                    panic!(
                        "expected Wezterm(SocketNotFound) on zoom=false (unzoom) path, got {other:?}"
                    )
                }
            }
        });
    }

    /// ft-xbnl0.2.3 Cx-first: `retry_with_with_cx` must honor a
    /// pre-cancelled context on the very first iteration — before
    /// `runner` is invoked, before any inter-attempt sleep. This pins
    /// the cancellation-seam contract for the retry loop and proves
    /// tick 150's sibling trio (`retry_with_with_cx`,
    /// `run_cli_with_retry_with_cx`,
    /// `run_cli_with_pane_check_retry_with_cx`) is wired correctly.
    #[test]
    fn retry_with_with_cx_short_circuits_on_precancelled_cx() {
        run_async_test(async {
            let client = WeztermClient::new();
            let cx = crate::cx::for_testing();
            cx.cancel_with(
                crate::outcome::CancelKind::User,
                Some("SECRET pre-cancel retry loop"),
            );

            let invocations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let invocations_closure = Arc::clone(&invocations);

            let err = client
                .retry_with_with_cx(&cx, move || {
                    let invocations = Arc::clone(&invocations_closure);
                    async move {
                        invocations.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Ok::<_, crate::Error>("unreachable".to_string())
                    }
                })
                .await
                .expect_err("pre-cancelled cx must short-circuit retry loop");

            assert_eq!(
                invocations.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "runner must NOT be invoked when cx is pre-cancelled"
            );
            assert!(wezterm_error_is_cancelled(&err));
            assert!(!err.to_string().contains("SECRET"));
            assert!(!format!("{err:?}").contains("SECRET"));
        });
    }

    #[test]
    fn wezterm_timeout_cancel_kind_is_deadline_exhaustion_not_generic_cancellation() {
        let cx = crate::cx::for_testing();
        cx.cancel_with(
            crate::outcome::CancelKind::Timeout,
            Some("SECRET wezterm timeout classification"),
        );
        let error = wezterm_cx_error(&cx, "wezterm test", "fallback");
        assert!(matches!(
            &error,
            crate::Error::RuntimeOperation {
                source: crate::error::RuntimeOperationSource::Backend(_),
                ..
            }
        ));
        assert!(!wezterm_error_is_cancelled(&error));
        assert!(!error.to_string().contains("SECRET"));
        assert!(!format!("{error:?}").contains("SECRET"));
    }

    #[test]
    fn run_cli_with_cx_short_circuits_before_process_spawn() {
        run_async_test(async {
            let client = WeztermClient::new();
            let cx = crate::cx::for_testing();
            cx.cancel_with(
                crate::outcome::CancelKind::User,
                Some("SECRET pre-cancel wezterm cli"),
            );

            let err = client
                .run_cli_with_cx(&cx, &["cli", "list"])
                .await
                .expect_err("pre-cancelled cx must refuse subprocess spawn");
            assert!(wezterm_error_is_cancelled(&err));
            assert!(!err.to_string().contains("SECRET"));
            assert!(!format!("{err:?}").contains("SECRET"));
        });
    }

    #[test]
    fn retry_with_with_cx_does_not_retry_after_attempt_cancels_cx() {
        run_async_test(async {
            let client = WeztermClient::new();
            let cx = crate::cx::for_testing();
            let runner_cx = cx.clone();
            let invocations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let runner_invocations = Arc::clone(&invocations);

            let err = client
                .retry_with_with_cx(&cx, move || {
                    let runner_cx = runner_cx.clone();
                    let runner_invocations = Arc::clone(&runner_invocations);
                    async move {
                        runner_invocations.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        runner_cx.cancel_with(
                            crate::outcome::CancelKind::User,
                            Some("SECRET cancel during failed cli attempt"),
                        );
                        Err::<String, crate::Error>(WeztermError::Timeout(1).into())
                    }
                })
                .await
                .expect_err("cancellation after a failed attempt must stop retries");

            assert_eq!(
                invocations.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "cancelled retry must not invoke the runner again"
            );
            assert!(wezterm_error_is_cancelled(&err));
            assert!(!err.to_string().contains("SECRET"));
            assert!(!format!("{err:?}").contains("SECRET"));
        });
    }

    #[test]
    fn retry_with_with_cx_rejects_success_returned_after_attempt_cancels() {
        run_async_test(async {
            let client = WeztermClient::new();
            let cx = crate::cx::for_testing();
            let runner_cx = cx.clone();

            let error = client
                .retry_with_with_cx(&cx, move || {
                    let runner_cx = runner_cx.clone();
                    async move {
                        runner_cx.cancel_with(
                            crate::outcome::CancelKind::User,
                            Some("SECRET cancel before successful attempt return"),
                        );
                        Ok::<String, crate::Error>("must not escape".to_string())
                    }
                })
                .await
                .expect_err("a result completed after cancellation must be abandoned");

            assert!(wezterm_error_is_cancelled(&error));
            assert!(!error.to_string().contains("SECRET"));
            assert!(!format!("{error:?}").contains("SECRET"));
        });
    }

    #[test]
    fn retry_with_with_cx_observes_cancel_during_long_backoff() {
        run_async_test(async {
            let client = WeztermClient::new()
                .with_retries(3)
                .with_retry_delay_ms(5_000);
            let cx = crate::cx::for_testing();
            let cancel_cx = cx.clone();
            let invocations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let runner_invocations = Arc::clone(&invocations);

            let cancel_handle = crate::runtime_async::task::spawn(async move {
                crate::runtime_async::sleep(Duration::from_millis(25)).await;
                cancel_cx.cancel_with(
                    crate::outcome::CancelKind::User,
                    Some("SECRET cancel during retry backoff"),
                );
            });

            let retry_result = crate::runtime_async::timeout(
                Duration::from_secs(2),
                client.retry_with_with_cx(&cx, move || {
                    let runner_invocations = Arc::clone(&runner_invocations);
                    async move {
                        runner_invocations.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Err::<String, crate::Error>(WeztermError::Timeout(1).into())
                    }
                }),
            )
            .await
            .expect("bounded cancel-aware backoff must beat the 2 second safety timeout");
            let error = retry_result.expect_err("cancel during backoff must stop retries");
            cancel_handle
                .await
                .expect("cancel trigger task must settle");

            assert_eq!(
                invocations.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "cancellation during backoff must prevent the next attempt"
            );
            assert!(wezterm_error_is_cancelled(&error));
            assert!(!error.to_string().contains("SECRET"));
            assert!(!format!("{error:?}").contains("SECRET"));
        });
    }

    /// ft-xbnl0.2.3 Cx-first: `spawn_with_cx` must honor the
    /// socket-path pre-check. Since `spawn_with_cx` delegates to
    /// `spawn_targeted_with_cx`, this test also transitively covers
    /// the delegation chain (if a future refactor broke the delegate,
    /// a different error variant would surface).
    #[test]
    fn spawn_with_cx_short_circuits_on_missing_socket() {
        run_async_test(async {
            let bogus = std::env::temp_dir().join(format!(
                "ft-rusticmaple-tick42-spawn-no-such-socket-{}-{}.sock",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0),
            ));
            assert!(
                !bogus.exists(),
                "precondition: test socket path must not exist"
            );
            let client = isolated_cli_client_with_socket(bogus.to_string_lossy().into_owned());

            let cx = crate::cx::for_request();
            let err = client
                .spawn_with_cx(&cx, Some("/tmp"), Some("local"))
                .await
                .expect_err("missing socket should short-circuit spawn");

            match err {
                crate::Error::Wezterm(WeztermError::SocketNotFound(path)) => {
                    assert_eq!(path, bogus.to_string_lossy());
                }
                other => {
                    panic!(
                        "expected Wezterm(SocketNotFound) from spawn cx-first path, got {other:?}"
                    )
                }
            }
        });
    }

    /// ft-xbnl0.2.3 Cx-first: `spawn_targeted_with_cx` must honor the
    /// socket-path pre-check across both target variants (existing
    /// window and new window). Exercises the full `SpawnTarget`
    /// parameter surface to catch regressions in argv construction on
    /// the Cx path.
    #[test]
    fn spawn_targeted_with_cx_short_circuits_on_missing_socket() {
        run_async_test(async {
            let bogus = std::env::temp_dir().join(format!(
                "ft-rusticmaple-tick42-spawn-targeted-no-such-socket-{}-{}.sock",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0),
            ));
            assert!(
                !bogus.exists(),
                "precondition: test socket path must not exist"
            );
            let client = isolated_cli_client_with_socket(bogus.to_string_lossy().into_owned());
            let cx = crate::cx::for_request();

            // new_window = true branch (adds --new-window).
            let err_new = client
                .spawn_targeted_with_cx(
                    &cx,
                    None,
                    None,
                    SpawnTarget {
                        new_window: true,
                        window_id: None,
                    },
                )
                .await
                .expect_err("missing socket should short-circuit spawn_targeted(new_window)");
            match err_new {
                crate::Error::Wezterm(WeztermError::SocketNotFound(path)) => {
                    assert_eq!(path, bogus.to_string_lossy());
                }
                other => {
                    panic!("expected Wezterm(SocketNotFound) on new_window path, got {other:?}")
                }
            }

            // window_id branch (adds --window-id <id>).
            let err_wid = client
                .spawn_targeted_with_cx(
                    &cx,
                    Some("/tmp"),
                    Some("local"),
                    SpawnTarget {
                        new_window: false,
                        window_id: Some(7),
                    },
                )
                .await
                .expect_err("missing socket should short-circuit spawn_targeted(window_id)");
            match err_wid {
                crate::Error::Wezterm(WeztermError::SocketNotFound(path)) => {
                    assert_eq!(path, bogus.to_string_lossy());
                }
                other => {
                    panic!("expected Wezterm(SocketNotFound) on window_id path, got {other:?}")
                }
            }
        });
    }

    /// ft-xbnl0.2.3 Cx-first: the `activate_pane_with_cx` trait
    /// extension + wrapper-impl overrides must route through to the
    /// concrete `WeztermClient::activate_pane_with_cx` short-circuit
    /// on the socket pre-check.
    ///
    /// Without the overrides added in tick 44 on `Arc<dyn
    /// WeztermInterface>` and `UnifiedClient`, calling
    /// `arc.activate_pane_with_cx(cx, pane_id)` would fall through to
    /// the trait default which calls `self.activate_pane(pane_id)`
    /// (non-cx) — the wrapper boundary would silently drop cx before
    /// reaching `WeztermClient::activate_pane_with_cx`, and the
    /// subprocess timeout would not honor caller cancellation.
    ///
    /// We can't directly observe "did cx propagate" at the subprocess
    /// call, but we CAN observe the unique error variant from the
    /// concrete `WeztermClient::activate_pane_with_cx` pre-check
    /// (SocketNotFound with the exact bogus path). If the trait
    /// default were used instead, we'd still get SocketNotFound but
    /// via `activate_pane` — observationally equivalent here, but a
    /// future concrete override with different behavior would
    /// diverge. This test pins the invariant that invoking the
    /// trait's `_with_cx` method on Arc<dyn> and UnifiedClient reaches
    /// the concrete impl's Cx-first entry point.
    #[test]
    fn activate_pane_with_cx_forwards_through_arc_and_unified() {
        run_async_test(async {
            let bogus = std::env::temp_dir().join(format!(
                "ft-rusticmaple-tick44-arc-no-such-socket-{}-{}.sock",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0),
            ));
            assert!(
                !bogus.exists(),
                "precondition: test socket path must not exist"
            );

            // Arc<dyn WeztermInterface> wrapper.
            let arc: Arc<dyn WeztermInterface> = Arc::new(isolated_cli_client_with_socket(
                bogus.to_string_lossy().into_owned(),
            ));
            let cx = crate::cx::for_request();
            let err_arc = arc
                .activate_pane_with_cx(&cx, 99)
                .await
                .expect_err("Arc<dyn> activate_pane_with_cx should short-circuit");
            match err_arc {
                crate::Error::Wezterm(WeztermError::SocketNotFound(path)) => {
                    assert_eq!(path, bogus.to_string_lossy());
                }
                other => panic!("Arc<dyn> expected SocketNotFound, got {other:?}"),
            }

            // UnifiedClient wrapper (CLI-backed variant). Build via
            // `from_handle` so the inner WeztermClient uses the bogus
            // socket path.
            let inner_handle: WeztermHandle = Arc::new(isolated_cli_client_with_socket(
                bogus.to_string_lossy().into_owned(),
            ));
            let unified = UnifiedClient::from_handle(
                inner_handle,
                BackendSelection {
                    kind: BackendKind::Cli,
                    reason: "tick 44 regression guard".to_string(),
                    compatibility: None,
                },
            );
            let err_unified = unified
                .activate_pane_with_cx(&cx, 99)
                .await
                .expect_err("UnifiedClient activate_pane_with_cx should short-circuit");
            match err_unified {
                crate::Error::Wezterm(WeztermError::SocketNotFound(path)) => {
                    assert_eq!(path, bogus.to_string_lossy());
                }
                other => panic!("UnifiedClient expected SocketNotFound, got {other:?}"),
            }
        });
    }

    /// ft-xbnl0.2.3 Cx-first: `kill_pane_with_cx` trait extension
    /// must route through Arc<dyn> and UnifiedClient wrappers to the
    /// concrete `WeztermClient::kill_pane_with_cx` short-circuit.
    /// Parallel to tick 44's activate_pane_with_cx trait-path test.
    #[test]
    fn kill_pane_with_cx_forwards_through_arc_and_unified() {
        run_async_test(async {
            let bogus = std::env::temp_dir().join(format!(
                "ft-rusticmaple-tick45-arc-kill-no-such-{}-{}.sock",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0),
            ));
            assert!(
                !bogus.exists(),
                "precondition: test socket path must not exist"
            );

            let arc: Arc<dyn WeztermInterface> = Arc::new(isolated_cli_client_with_socket(
                bogus.to_string_lossy().into_owned(),
            ));
            let cx = crate::cx::for_request();
            let err_arc = arc
                .kill_pane_with_cx(&cx, 42)
                .await
                .expect_err("Arc<dyn> kill_pane_with_cx should short-circuit");
            match err_arc {
                crate::Error::Wezterm(WeztermError::SocketNotFound(path)) => {
                    assert_eq!(path, bogus.to_string_lossy());
                }
                other => panic!("Arc<dyn> expected SocketNotFound (kill), got {other:?}"),
            }

            let inner_handle: WeztermHandle = Arc::new(isolated_cli_client_with_socket(
                bogus.to_string_lossy().into_owned(),
            ));
            let unified = UnifiedClient::from_handle(
                inner_handle,
                BackendSelection {
                    kind: BackendKind::Cli,
                    reason: "tick 45 kill regression guard".to_string(),
                    compatibility: None,
                },
            );
            let err_unified = unified
                .kill_pane_with_cx(&cx, 42)
                .await
                .expect_err("UnifiedClient kill_pane_with_cx should short-circuit");
            match err_unified {
                crate::Error::Wezterm(WeztermError::SocketNotFound(path)) => {
                    assert_eq!(path, bogus.to_string_lossy());
                }
                other => panic!("UnifiedClient expected SocketNotFound (kill), got {other:?}"),
            }
        });
    }

    /// ft-xbnl0.2.3 Cx-first: `zoom_pane_with_cx` trait extension
    /// must route through Arc<dyn> and UnifiedClient wrappers for
    /// both `zoom=true` and `zoom=false` (--unzoom) branches.
    #[test]
    fn zoom_pane_with_cx_forwards_through_arc_and_unified() {
        run_async_test(async {
            let bogus = std::env::temp_dir().join(format!(
                "ft-rusticmaple-tick45-arc-zoom-no-such-{}-{}.sock",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0),
            ));
            assert!(
                !bogus.exists(),
                "precondition: test socket path must not exist"
            );

            let arc: Arc<dyn WeztermInterface> = Arc::new(isolated_cli_client_with_socket(
                bogus.to_string_lossy().into_owned(),
            ));
            let cx = crate::cx::for_request();

            // zoom=true branch
            let err_arc_zoom = arc
                .zoom_pane_with_cx(&cx, 13, true)
                .await
                .expect_err("Arc<dyn> zoom_pane_with_cx(true) should short-circuit");
            match err_arc_zoom {
                crate::Error::Wezterm(WeztermError::SocketNotFound(path)) => {
                    assert_eq!(path, bogus.to_string_lossy());
                }
                other => panic!("Arc<dyn> expected SocketNotFound (zoom=true), got {other:?}"),
            }

            // zoom=false branch (unzoom)
            let err_arc_unzoom = arc
                .zoom_pane_with_cx(&cx, 13, false)
                .await
                .expect_err("Arc<dyn> zoom_pane_with_cx(false) should short-circuit");
            match err_arc_unzoom {
                crate::Error::Wezterm(WeztermError::SocketNotFound(path)) => {
                    assert_eq!(path, bogus.to_string_lossy());
                }
                other => panic!("Arc<dyn> expected SocketNotFound (zoom=false), got {other:?}"),
            }

            // UnifiedClient zoom=true
            let inner_handle: WeztermHandle = Arc::new(isolated_cli_client_with_socket(
                bogus.to_string_lossy().into_owned(),
            ));
            let unified = UnifiedClient::from_handle(
                inner_handle,
                BackendSelection {
                    kind: BackendKind::Cli,
                    reason: "tick 45 zoom regression guard".to_string(),
                    compatibility: None,
                },
            );
            let err_unified = unified
                .zoom_pane_with_cx(&cx, 13, true)
                .await
                .expect_err("UnifiedClient zoom_pane_with_cx should short-circuit");
            match err_unified {
                crate::Error::Wezterm(WeztermError::SocketNotFound(path)) => {
                    assert_eq!(path, bogus.to_string_lossy());
                }
                other => panic!("UnifiedClient expected SocketNotFound (zoom), got {other:?}"),
            }
        });
    }

    /// ft-xbnl0.2.3 Cx-first: `spawn_with_cx`, `spawn_targeted_with_cx`,
    /// `split_pane_with_cx` trait extensions must route through the
    /// Arc<dyn> wrapper to the concrete `WeztermClient` short-circuit.
    /// Covers the final 3 pane-lifecycle methods on the trait surface
    /// (parallel to tick 44's activate and tick 45's kill/zoom).
    #[test]
    fn spawn_split_with_cx_forward_through_arc() {
        run_async_test(async {
            let bogus = std::env::temp_dir().join(format!(
                "ft-rusticmaple-tick46-spawn-split-no-such-{}-{}.sock",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0),
            ));
            assert!(
                !bogus.exists(),
                "precondition: test socket path must not exist"
            );

            let arc: Arc<dyn WeztermInterface> = Arc::new(isolated_cli_client_with_socket(
                bogus.to_string_lossy().into_owned(),
            ));
            let cx = crate::cx::for_request();

            // spawn_with_cx
            let err_spawn = arc
                .spawn_with_cx(&cx, Some("/tmp"), Some("local"))
                .await
                .expect_err("Arc<dyn> spawn_with_cx should short-circuit");
            match err_spawn {
                crate::Error::Wezterm(WeztermError::SocketNotFound(path)) => {
                    assert_eq!(path, bogus.to_string_lossy());
                }
                other => panic!("Arc<dyn> expected SocketNotFound (spawn), got {other:?}"),
            }

            // spawn_targeted_with_cx (new_window branch)
            let err_target = arc
                .spawn_targeted_with_cx(
                    &cx,
                    None,
                    None,
                    SpawnTarget {
                        new_window: true,
                        window_id: None,
                    },
                )
                .await
                .expect_err("Arc<dyn> spawn_targeted_with_cx should short-circuit");
            match err_target {
                crate::Error::Wezterm(WeztermError::SocketNotFound(path)) => {
                    assert_eq!(path, bogus.to_string_lossy());
                }
                other => {
                    panic!("Arc<dyn> expected SocketNotFound (spawn_targeted), got {other:?}")
                }
            }

            // split_pane_with_cx (Top direction, no cwd/percent)
            let err_split = arc
                .split_pane_with_cx(&cx, 21, SplitDirection::Top, None, None)
                .await
                .expect_err("Arc<dyn> split_pane_with_cx should short-circuit");
            match err_split {
                crate::Error::Wezterm(WeztermError::SocketNotFound(path)) => {
                    assert_eq!(path, bogus.to_string_lossy());
                }
                other => panic!("Arc<dyn> expected SocketNotFound (split), got {other:?}"),
            }
        });
    }

    /// ft-xbnl0.2.3 Cx-first: `split_pane_with_cx` must honor the
    /// socket-path pre-check. Exercises the `SplitDirection` enum
    /// variants along with cwd/percent options so a regression in
    /// argv construction on the Cx path surfaces as an error-variant
    /// mismatch rather than silently succeeding the wrong command.
    #[test]
    fn split_pane_with_cx_short_circuits_on_missing_socket() {
        run_async_test(async {
            let bogus = std::env::temp_dir().join(format!(
                "ft-rusticmaple-tick43-split-no-such-socket-{}-{}.sock",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0),
            ));
            assert!(
                !bogus.exists(),
                "precondition: test socket path must not exist"
            );
            let client = isolated_cli_client_with_socket(bogus.to_string_lossy().into_owned());
            let cx = crate::cx::for_request();

            // Exercise Left direction with no cwd/percent.
            let err_left = client
                .split_pane_with_cx(&cx, 11, SplitDirection::Left, None, None)
                .await
                .expect_err("missing socket should short-circuit split_pane(Left)");
            match err_left {
                crate::Error::Wezterm(WeztermError::SocketNotFound(path)) => {
                    assert_eq!(path, bogus.to_string_lossy());
                }
                other => panic!("expected SocketNotFound on Left, got {other:?}"),
            }

            // Exercise Bottom direction with cwd + percent (exercises
            // the two Option<_> append branches on the Cx path).
            let err_bottom = client
                .split_pane_with_cx(&cx, 11, SplitDirection::Bottom, Some("/tmp"), Some(30))
                .await
                .expect_err("missing socket should short-circuit split_pane(Bottom,cwd,pct)");
            match err_bottom {
                crate::Error::Wezterm(WeztermError::SocketNotFound(path)) => {
                    assert_eq!(path, bogus.to_string_lossy());
                }
                other => panic!("expected SocketNotFound on Bottom+cwd+pct, got {other:?}"),
            }
        });
    }

    #[test]
    fn pane_tiered_scrollback_summary_reports_cli_only_blindness() {
        run_async_test(async {
            let client = WeztermClient::new();
            let err = client
                .pane_tiered_scrollback_summary(7)
                .await
                .expect_err("CLI-only mode should report blind telemetry");
            let message = err.to_string();
            assert!(message.contains("CLI-only backend"));
            assert!(message.contains("tiered scrollback"));
        });
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn missing_tiered_scrollback_status_counts_as_mux_circuit_failure() {
        let mut client = WeztermClient::new();
        client.mux_circuit_breaker = Arc::new(Mutex::new(CircuitBreaker::with_name(
            "mux_connection_missing_tiered_scrollback_status_test",
            CircuitBreakerConfig::new(1, 1, std::time::Duration::from_secs(10)),
        )));

        let err = client
            .map_mux_tiered_scrollback_summary(7, None)
            .expect_err("missing vendored tiered scrollback telemetry should be fail-closed");

        assert!(
            err.to_string()
                .contains("vendored mux returned no tiered scrollback status")
        );

        let status = match client.mux_circuit_breaker.lock() {
            Ok(guard) => guard.status(),
            Err(poisoned) => poisoned.into_inner().status(),
        };
        assert_eq!(status.state, CircuitStateKind::Open);
        assert_eq!(status.consecutive_failures, 1);
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn tiered_scrollback_summary_preserves_hot_to_warm_spill_counters() {
        let summary =
            PaneTieredScrollbackSummary::from(mux::renderable::PaneTieredScrollbackStatus {
                warm_spill_lines_total: 41,
                warm_spill_bytes_total: 8_192,
                ..Default::default()
            });

        assert_eq!(summary.warm_spill_lines_total, 41);
        assert_eq!(summary.warm_spill_bytes_total, 8_192);
    }

    #[test]
    fn retry_with_retries_transient_errors() {
        run_async_test(async {
            let client = WeztermClient::new().with_retries(3).with_retry_delay_ms(0);
            let attempts = Cell::new(0);

            let result = client
                .retry_with(|| {
                    attempts.set(attempts.get() + 1);
                    async {
                        if attempts.get() < 2 {
                            Err(WeztermError::NotRunning.into())
                        } else {
                            Ok("ok".to_string())
                        }
                    }
                })
                .await;

            assert_eq!(attempts.get(), 2);
            assert_eq!(result.unwrap(), "ok");
        });
    }

    #[test]
    fn retry_with_stops_on_non_retryable_error() {
        run_async_test(async {
            let client = WeztermClient::new().with_retries(3).with_retry_delay_ms(0);
            let attempts = Cell::new(0);

            let result = client
                .retry_with(|| {
                    attempts.set(attempts.get() + 1);
                    async { Err(WeztermError::PaneNotFound(42).into()) }
                })
                .await;

            assert_eq!(attempts.get(), 1);
            assert!(matches!(
                result,
                Err(crate::Error::Wezterm(WeztermError::PaneNotFound(42)))
            ));
        });
    }

    #[test]
    fn control_characters_are_correct() {
        // Verify control character byte values
        assert_eq!(control::CTRL_C.as_bytes(), &[0x03]);
        assert_eq!(control::CTRL_D.as_bytes(), &[0x04]);
        assert_eq!(control::CTRL_Z.as_bytes(), &[0x1a]);
        assert_eq!(control::CTRL_BACKSLASH.as_bytes(), &[0x1c]);
        assert_eq!(control::ENTER.as_bytes(), &[0x0d]);
        assert_eq!(control::ESCAPE.as_bytes(), &[0x1b]);
    }

    #[test]
    fn cursor_visibility_deserializes() {
        let visible: CursorVisibility = serde_json::from_str(r#""Visible""#).unwrap();
        assert_eq!(visible, CursorVisibility::Visible);

        let hidden: CursorVisibility = serde_json::from_str(r#""Hidden""#).unwrap();
        assert_eq!(hidden, CursorVisibility::Hidden);
    }

    #[test]
    fn pane_list_deserializes() {
        let json = r#"[
            {"pane_id": 0, "tab_id": 0, "window_id": 0, "title": "shell1"},
            {"pane_id": 1, "tab_id": 0, "window_id": 0, "title": "shell2"},
            {"pane_id": 2, "tab_id": 1, "window_id": 0, "title": "editor"}
        ]"#;

        let panes: Vec<PaneInfo> = serde_json::from_str(json).unwrap();
        assert_eq!(panes.len(), 3);
        assert_eq!(panes[0].effective_title(), "shell1");
        assert_eq!(panes[2].tab_id, 1);
    }

    #[test]
    fn categorize_io_error_not_found() {
        let e = std::io::Error::new(std::io::ErrorKind::NotFound, "not found");
        let wez_err = WeztermClient::categorize_io_error(&e);
        assert!(matches!(wez_err, WeztermError::CliNotFound));
    }

    #[test]
    fn categorize_io_error_permission_denied() {
        let e = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        let wez_err = WeztermClient::categorize_io_error(&e);
        assert!(matches!(
            wez_err,
            WeztermError::CommandFailed(message)
                if message == "bridge CLI process admission was denied"
        ));
    }

    #[test]
    fn categorize_io_error_never_echoes_backend_detail() {
        let error = std::io::Error::other("credential-bearing-backend-error-canary");
        let categorized = WeztermClient::categorize_io_error(&error);
        let display = categorized.to_string();
        let debug = format!("{categorized:?}");
        assert_eq!(display, "Command failed: bridge CLI I/O failure");
        assert!(!display.contains("credential-bearing-backend-error-canary"));
        assert!(!debug.contains("credential-bearing-backend-error-canary"));
    }

    #[test]
    fn pane_input_without_direct_mux_fails_closed_without_echoing_payload() {
        run_async_test(async {
            let client = WeztermClient::new();
            let cx = crate::cx::for_request();
            let payload = "argv-secret-canary --token=hunter2\n";

            let errors = [
                client
                    .send_text_with_cx(&cx, 41, payload)
                    .await
                    .expect_err("plain send must reject the unsafe CLI fallback"),
                client
                    .send_text_no_paste_with_cx(&cx, 41, payload)
                    .await
                    .expect_err("no-paste send must reject the unsafe CLI fallback"),
                client
                    .send_text_with_options_with_cx(&cx, 41, payload, true, true)
                    .await
                    .expect_err("optioned send must reject the unsafe CLI fallback"),
            ];

            for error in errors {
                assert!(matches!(
                    &error,
                    crate::Error::Wezterm(WeztermError::MuxRejection(MuxRejection {
                        code: MuxRejectionCode::BackendFailure,
                        operation: MuxOperation::SendText,
                        object: None,
                        effect: MuxEffectCertainty::NotApplied,
                        retry: MuxRetryAuthority::SafeAfterBackoff,
                    }))
                ));
                assert!(!error.to_string().contains(payload));
                assert!(!format!("{error:?}").contains(payload));
            }
        });
    }

    #[test]
    fn metadata_output_size_within_cap_ok() {
        // At-or-below the cap must pass (boundary is inclusive).
        assert!(WeztermClient::check_metadata_output_size("cli list", 0, 10).is_ok());
        assert!(WeztermClient::check_metadata_output_size("cli list", 9, 10).is_ok());
        assert!(WeztermClient::check_metadata_output_size("cli list", 10, 10).is_ok());
    }

    #[test]
    fn metadata_output_size_over_cap_rejected_with_typed_error() {
        let err = WeztermClient::check_metadata_output_size("cli list", 11, 10)
            .expect_err("output one byte over the cap must be rejected");
        match err {
            crate::Error::Wezterm(WeztermError::OutputTooLarge { command, len, cap }) => {
                assert_eq!(command, "cli list");
                assert_eq!(len, 11);
                assert_eq!(cap, 10);
            }
            other => panic!("expected WeztermError::OutputTooLarge, got {other:?}"),
        }
    }

    #[test]
    fn guard_metadata_output_size_uses_real_cap() {
        // A realistic `cli list` payload is far below the cap and must pass.
        let small = r#"[{"pane_id":0,"title":"t"}]"#;
        assert!(WeztermClient::guard_metadata_output_size("cli list", small).is_ok());
        // The cap is generous but finite, so an empty string is trivially fine
        // and the constant itself is a sane positive bound.
        assert!(WeztermClient::guard_metadata_output_size("cli list", "").is_ok());
        assert!(MAX_CLI_METADATA_OUTPUT_BYTES >= 1024 * 1024);
    }

    #[test]
    fn cli_capture_contracts_bound_metadata_bulk_and_stderr_separately() {
        use crate::runtime_async::process::DEFAULT_COMMAND_STDOUT_LIMIT_BYTES;

        let metadata = CliCaptureContract::for_args(&["cli", "list", "--format", "json"]);
        assert_eq!(metadata.stdout_limit, MAX_CLI_METADATA_OUTPUT_BYTES);
        assert_eq!(metadata.output_too_large_command, Some("cli list"));
        assert_eq!(
            CliCaptureContract::for_args(&["cli", "--no-auto-start", "list", "--format", "json"]),
            metadata
        );

        let bulk = CliCaptureContract::for_args(&["cli", "get-text", "--pane-id", "7"]);
        assert_eq!(bulk.stdout_limit, MAX_CLI_BULK_OUTPUT_BYTES);
        assert_eq!(bulk.output_too_large_command, Some("cli get-text"));
        assert!(bulk.stdout_limit > metadata.stdout_limit);

        let mutation = CliCaptureContract::for_args(&["cli", "send-text", "hello"]);
        assert_eq!(mutation.stdout_limit, DEFAULT_COMMAND_STDOUT_LIMIT_BYTES);
        assert_eq!(mutation.output_too_large_command, None);
        assert!(MAX_CLI_ERROR_OUTPUT_BYTES > 0);
        assert!(MAX_CLI_ERROR_OUTPUT_BYTES < usize::MAX);
    }

    #[test]
    fn metadata_and_bulk_capture_overflow_preserve_output_too_large_variant() {
        use crate::runtime_async::process::{CommandOutputLimitExceeded, CommandOutputStream};

        let contract = CliCaptureContract::for_args(&["cli", "list", "--format", "json"]);
        let io_error = CommandOutputLimitExceeded::new(
            CommandOutputStream::Stdout,
            MAX_CLI_METADATA_OUTPUT_BYTES + 1,
            MAX_CLI_METADATA_OUTPUT_BYTES,
        )
        .into_io_error();
        assert!(matches!(
            WeztermClient::categorize_cli_capture_error(&io_error, contract),
            WeztermError::OutputTooLarge {
                command,
                len,
                cap
            } if command == "cli list"
                && len == MAX_CLI_METADATA_OUTPUT_BYTES + 1
                && cap == MAX_CLI_METADATA_OUTPUT_BYTES
        ));

        let bulk_contract = CliCaptureContract::for_args(&["cli", "get-text", "--pane-id", "7"]);
        let bulk_error = CommandOutputLimitExceeded::new(
            CommandOutputStream::Stdout,
            MAX_CLI_BULK_OUTPUT_BYTES + 1,
            MAX_CLI_BULK_OUTPUT_BYTES,
        )
        .into_io_error();
        assert!(matches!(
            WeztermClient::categorize_cli_capture_error(&bulk_error, bulk_contract),
            WeztermError::OutputTooLarge {
                command,
                len,
                cap
            } if command == "cli get-text"
                && len == MAX_CLI_BULK_OUTPUT_BYTES + 1
                && cap == MAX_CLI_BULK_OUTPUT_BYTES
        ));

        let stderr_error = CommandOutputLimitExceeded::new(
            CommandOutputStream::Stderr,
            MAX_CLI_ERROR_OUTPUT_BYTES + 1,
            MAX_CLI_ERROR_OUTPUT_BYTES,
        )
        .into_io_error();
        assert!(matches!(
            WeztermClient::categorize_cli_capture_error(&stderr_error, contract),
            WeztermError::CommandFailed(message)
                if message.contains("stderr capture limit exceeded")
                    && !message.contains("raw-child-output")
        ));
    }

    #[test]
    fn output_too_large_is_not_retryable() {
        // The output won't shrink on retry, so this must be a permanent error.
        let err = crate::Error::Wezterm(WeztermError::OutputTooLarge {
            command: "cli list".to_string(),
            len: 1,
            cap: 0,
        });
        assert!(!crate::retry::is_retryable(&err));
    }

    #[test]
    fn tail_text_limits_lines() {
        let text = "one\ntwo\nthree\nfour\n";
        let tail = tail_text(text, 2);
        assert_eq!(tail, "three\nfour\n");
    }

    // =====================================================================
    // tail_text edge cases
    // =====================================================================

    #[test]
    fn tail_text_zero_lines_returns_empty() {
        let text = "one\ntwo\nthree\n";
        assert_eq!(tail_text(text, 0), "");
    }

    #[test]
    fn tail_text_more_than_available_returns_all() {
        let text = "one\ntwo\n";
        assert_eq!(tail_text(text, 100), "one\ntwo\n");
    }

    #[test]
    fn tail_text_max_lines_with_trailing_newline_does_not_overflow() {
        let text = "one\ntwo\n";
        assert_eq!(tail_text(text, usize::MAX), text);
    }

    #[test]
    fn tail_text_empty_string() {
        assert_eq!(tail_text("", 5), "");
    }

    #[test]
    fn tail_text_no_trailing_newline() {
        let text = "one\ntwo\nthree";
        let tail = tail_text(text, 2);
        assert_eq!(tail, "two\nthree");
    }

    #[test]
    fn tail_text_single_line_no_newline() {
        assert_eq!(tail_text("hello", 1), "hello");
    }

    #[test]
    fn tail_text_single_line_with_newline() {
        assert_eq!(tail_text("hello\n", 1), "hello\n");
    }

    #[test]
    fn tail_text_exact_count() {
        let text = "a\nb\nc\n";
        assert_eq!(tail_text(text, 3), "a\nb\nc\n");
    }

    #[test]
    fn next_poll_count_saturates_at_usize_max() {
        assert_eq!(next_poll_count(0), 1);
        assert_eq!(next_poll_count(usize::MAX), usize::MAX);
    }

    #[test]
    fn next_retry_attempt_saturates_at_usize_max() {
        assert_eq!(next_retry_attempt(0), 1);
        assert_eq!(next_retry_attempt(usize::MAX), usize::MAX);
    }

    #[test]
    fn saturating_increment_u64_refuses_to_wrap() {
        let counter = AtomicU64::new(u64::MAX);

        assert_eq!(saturating_increment_u64(&counter), u64::MAX);
        assert_eq!(counter.load(Ordering::Relaxed), u64::MAX);
    }

    // =====================================================================
    // stable_hash
    // =====================================================================

    #[test]
    fn stable_hash_empty_is_fnv1a_offset() {
        // FNV-1a offset basis
        assert_eq!(stable_hash(b""), 0xcbf2_9ce4_8422_2325);
    }

    #[test]
    fn stable_hash_deterministic() {
        let h1 = stable_hash(b"hello world");
        let h2 = stable_hash(b"hello world");
        assert_eq!(h1, h2);
    }

    #[test]
    fn stable_hash_different_inputs_differ() {
        let h1 = stable_hash(b"hello");
        let h2 = stable_hash(b"world");
        assert_ne!(h1, h2);
    }

    #[test]
    fn stable_hash_single_byte() {
        let h = stable_hash(b"A");
        assert_ne!(h, 0);
        assert_ne!(h, 0xcbf2_9ce4_8422_2325);
    }

    // =====================================================================
    // ms_u64
    // =====================================================================

    #[test]
    fn ms_u64_converts_duration() {
        assert_eq!(ms_u64(Duration::from_millis(42)), 42);
        assert_eq!(ms_u64(Duration::from_secs(1)), 1000);
        assert_eq!(ms_u64(Duration::ZERO), 0);
    }

    // =====================================================================
    // is_retryable_error
    // =====================================================================

    #[test]
    fn is_retryable_not_running() {
        let err: crate::Error = WeztermError::NotRunning.into();
        assert!(is_retryable_error(&err));
    }

    #[test]
    fn is_retryable_timeout() {
        let err: crate::Error = WeztermError::Timeout(30).into();
        assert!(is_retryable_error(&err));
    }

    #[test]
    fn is_retryable_command_failed() {
        let err: crate::Error = WeztermError::CommandFailed("oops".to_string()).into();
        assert!(is_retryable_error(&err));
    }

    #[test]
    fn is_not_retryable_pane_not_found() {
        let err: crate::Error = WeztermError::PaneNotFound(1).into();
        assert!(!is_retryable_error(&err));
    }

    #[test]
    fn is_not_retryable_cli_not_found() {
        let err: crate::Error = WeztermError::CliNotFound.into();
        assert!(!is_retryable_error(&err));
    }

    #[test]
    fn is_not_retryable_circuit_open() {
        let err: crate::Error = WeztermError::CircuitOpen {
            retry_after_ms: 100,
        }
        .into();
        assert!(!is_retryable_error(&err));
    }

    #[test]
    fn is_not_retryable_non_wezterm_error() {
        let err = crate::Error::RuntimeOperation {
            operation: "apply_config_update",
            source: crate::error::RuntimeOperationSource::WatchChannelClosed,
        };
        assert!(!is_retryable_error(&err));
    }

    #[cfg(all(feature = "vendored", unix))]
    fn assert_mux_recovery_axes(
        err: &crate::vendored::MuxPoolError,
        expected_circuit_evidence: MuxCircuitEvidence,
        expected_failover: bool,
    ) {
        assert_eq!(
            WeztermClient::mux_error_requires_transport_failover(err),
            expected_failover,
            "canonical transport-failover predicate disagreed for {err:?}"
        );
        assert_eq!(
            WeztermClient::mux_error_is_circuit_breaker_trigger(err),
            matches!(
                expected_circuit_evidence,
                MuxCircuitEvidence::BackendFailure
            ),
            "circuit-breaker consumer disagreed for {err:?}"
        );
        assert_eq!(
            WeztermClient::mux_error_circuit_evidence(err),
            expected_circuit_evidence,
            "circuit-breaker settlement evidence disagreed for {err:?}"
        );
        assert_eq!(
            WeztermClient::mux_error_should_fallback_to_cli(err),
            expected_failover,
            "CLI-fallback consumer disagreed for {err:?}"
        );
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn mux_pool_cancelled_does_not_trigger_circuit_breaker() {
        let err = crate::vendored::MuxPoolError::Pool(crate::pool::PoolError::Cancelled);
        assert_mux_recovery_axes(&err, MuxCircuitEvidence::Ignore, false);
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn mux_transport_cancellation_does_not_trigger_circuit_breaker() {
        let err = crate::vendored::MuxPoolError::Mux(crate::vendored::DirectMuxError::Io(
            std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "mux response_read_wait cancelled: test cancellation",
            ),
        ));
        assert_mux_recovery_axes(&err, MuxCircuitEvidence::Ignore, false);
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn mux_remote_rejection_records_healthy_framed_response_without_failure() {
        let err =
            crate::vendored::MuxPoolError::Mux(crate::vendored::DirectMuxError::RemoteRejection(
                codec::ErrorResponse::domain_not_found(
                    <codec::SpawnV2 as codec::PduWireIdent>::IDENT,
                    None,
                ),
            ));
        assert_mux_recovery_axes(&err, MuxCircuitEvidence::SuccessfulResponse, false);
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn mux_pool_cancelled_does_not_fallback_to_cli() {
        let err = crate::vendored::MuxPoolError::Pool(crate::pool::PoolError::Cancelled);
        assert_mux_recovery_axes(&err, MuxCircuitEvidence::Ignore, false);
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn mux_transport_cancellation_does_not_fallback_to_cli() {
        let err = crate::vendored::MuxPoolError::Mux(crate::vendored::DirectMuxError::Io(
            std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "mux response_read_wait cancelled: test cancellation",
            ),
        ));
        assert_mux_recovery_axes(&err, MuxCircuitEvidence::Ignore, false);
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn mux_remote_rejection_does_not_fallback_to_cli() {
        let err =
            crate::vendored::MuxPoolError::Mux(crate::vendored::DirectMuxError::RemoteRejection(
                codec::ErrorResponse::domain_not_found(
                    <codec::SpawnV2 as codec::PduWireIdent>::IDENT,
                    None,
                ),
            ));
        assert_mux_recovery_axes(&err, MuxCircuitEvidence::SuccessfulResponse, false);
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn mux_circuit_evidence_distinguishes_framed_response_from_local_rejection() {
        use crate::vendored::{DirectMuxError, MuxPoolError};

        let aligned = MuxPoolError::Mux(DirectMuxError::AlignedUnexpectedResponse {
            expected: "UnitResponse".to_string(),
            got: "PaneResponse".to_string(),
        });
        assert_mux_recovery_axes(&aligned, MuxCircuitEvidence::SuccessfulResponse, false);

        let changed = MuxPoolError::Mux(DirectMuxError::TextSnapshotChanged {
            phase: "final_source",
            attempts: 3,
        });
        assert_mux_recovery_axes(&changed, MuxCircuitEvidence::SuccessfulResponse, false);
        assert_eq!(
            WeztermClient::mux_error_public_code(&changed),
            "mux_text_snapshot_changed"
        );

        let prewrite = MuxPoolError::Mux(DirectMuxError::ProvenPreWriteRejection(Box::new(
            DirectMuxError::RemoteRejection(codec::ErrorResponse::policy_rejected(
                <codec::ListPanes as codec::PduWireIdent>::IDENT,
            )),
        )));
        assert_mux_recovery_axes(&prewrite, MuxCircuitEvidence::Ignore, false);

        let abandoned = MuxPoolError::Mux(DirectMuxError::InFlightScopeAbandoned(Box::new(
            DirectMuxError::RemoteRejection(codec::ErrorResponse::policy_rejected(
                <codec::ListPanes as codec::PduWireIdent>::IDENT,
            )),
        )));
        assert_mux_recovery_axes(&abandoned, MuxCircuitEvidence::BackendFailure, false);
    }

    /// A stock WezTerm socket (its codec is older than any FrankenTerm this
    /// build supports) is served through `wezterm cli`; a FrankenTerm peer of
    /// another release keeps the typed skew error and no fallback.
    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn stock_wezterm_codec_mismatch_falls_back_to_the_cli() {
        use crate::vendored::{DirectMuxError, MuxPoolError};

        assert!(is_stock_wezterm_version("20240203-110809-5046fc22"));
        assert!(is_stock_wezterm_version("20260331-040028-577474d8"));
        assert!(!is_stock_wezterm_version("FrankenTerm 0.15.21 (c3e3c77d0)"));
        assert!(!is_stock_wezterm_version(
            "frankenterm-mux-server 0.15.1 (ced654de8)"
        ));
        assert!(!is_stock_wezterm_version("2024020-110809-5046fc22"));
        assert!(!is_stock_wezterm_version("20240203-110809-"));

        let skew = |remote_version: &str| {
            MuxPoolError::Mux(DirectMuxError::IncompatibleCodec {
                local: 69,
                local_min: 61,
                remote: 45,
                remote_min: 45,
                remote_version: remote_version.to_string(),
            })
        };
        assert!(WeztermClient::mux_error_should_fallback_to_cli(&skew(
            "20260331-040028-577474d8"
        )));
        assert!(!WeztermClient::mux_error_should_fallback_to_cli(&skew(
            "frankenterm-mux-server 0.13.0 (3ebd60566)"
        )));
        // An explicitly configured socket still never falls back.
        let explicit = WeztermClient::with_socket("/tmp/configured.sock".to_string());
        assert!(
            !explicit
                .mux_error_should_fallback_to_cli_for_client(&skew("20260331-040028-577474d8"))
        );
        let implicit = WeztermClient::new();
        assert!(
            implicit.mux_error_should_fallback_to_cli_for_client(&skew("20260331-040028-577474d8"))
        );
        // Once the peer is known to be stock WezTerm, later operations go
        // straight to the CLI instead of re-dialing the handshake every
        // cooldown, and clones (which share the client state) agree.
        assert!(!implicit.mux_circuit_guard().unwrap());
        assert!(!implicit.clone().mux_circuit_guard().unwrap());
        // A FrankenTerm skew never latches the CLI route.
        let frankenterm = WeztermClient::new();
        assert!(
            !frankenterm.mux_error_should_fallback_to_cli_for_client(&skew(
                "FrankenTerm 0.13.0 (3ebd60566)"
            ))
        );
        assert!(
            !frankenterm
                .stock_wezterm_peer
                .load(std::sync::atomic::Ordering::Acquire)
        );
    }

    /// ft-xxfwy.7: a codec-window mismatch (CLI and app from different
    /// releases) must surface as the typed `VersionSkew` error carrying both
    /// generations, not as a generic transport failure, and must never be
    /// classified as retryable.
    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn incompatible_codec_maps_to_typed_version_skew() {
        use crate::vendored::{DirectMuxError, MuxPoolError};

        let err = MuxPoolError::Mux(DirectMuxError::IncompatibleCodec {
            local: 64,
            local_min: 61,
            remote: 58,
            remote_min: 55,
            remote_version: "frankenterm 0.13.0 (3ebd60566)".to_string(),
        });
        assert_eq!(
            WeztermClient::mux_error_public_code(&err),
            "mux_codec_version_skew"
        );

        let mapped = WeztermClient::mux_cancelled_error("list_panes_with_cx", err);
        match &mapped {
            crate::Error::Wezterm(WeztermError::VersionSkew {
                local_codec,
                local_min,
                remote_codec,
                remote_min,
                remote_version,
            }) => {
                assert_eq!((*local_codec, *local_min), (64, 61));
                assert_eq!((*remote_codec, *remote_min), (58, 55));
                assert_eq!(remote_version, "frankenterm 0.13.0 (3ebd60566)");
            }
            other => panic!("expected VersionSkew, got {other:?}"),
        }
        let text = mapped.to_string();
        assert!(text.contains("codec 64"), "{text}");
        assert!(text.contains("codec 58"), "{text}");
        assert!(text.contains("install matching generations"), "{text}");
        assert!(
            !crate::retry::is_retryable(&mapped),
            "version skew must not be retried"
        );

        // Unrelated transport failures keep the generic public code.
        let disconnected = MuxPoolError::Mux(DirectMuxError::Disconnected);
        assert_eq!(
            WeztermClient::mux_error_public_code(&disconnected),
            "mux_transport_or_protocol_failure"
        );
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn framed_mux_rejection_resets_failure_streak_and_closes_half_open_probe() {
        let mut client = WeztermClient::new();
        client.mux_circuit_breaker = Arc::new(Mutex::new(CircuitBreaker::with_name(
            "mux_framed_rejection_settlement_test",
            CircuitBreakerConfig::new(2, 1, Duration::ZERO),
        )));
        let remote =
            crate::vendored::MuxPoolError::Mux(crate::vendored::DirectMuxError::RemoteRejection(
                codec::ErrorResponse::policy_rejected(
                    <codec::ListPanes as codec::PduWireIdent>::IDENT,
                ),
            ));

        client.mux_circuit_record_evidence(MuxCircuitEvidence::BackendFailure);
        client.mux_circuit_record_error(&remote);
        let status = match client.mux_circuit_breaker.lock() {
            Ok(guard) => guard.status(),
            Err(poisoned) => poisoned.into_inner().status(),
        };
        assert_eq!(status.state, CircuitStateKind::Closed);
        assert_eq!(status.consecutive_failures, 0);

        client.mux_circuit_record_evidence(MuxCircuitEvidence::BackendFailure);
        client.mux_circuit_record_evidence(MuxCircuitEvidence::BackendFailure);
        let open_status = match client.mux_circuit_breaker.lock() {
            Ok(guard) => guard.status(),
            Err(poisoned) => poisoned.into_inner().status(),
        };
        assert_eq!(open_status.state, CircuitStateKind::Open);
        // The guard observes the zero cooldown and transitions to HalfOpen
        // while admitting the probe.
        assert!(client.mux_circuit_guard().unwrap());
        client.mux_circuit_record_error(&remote);
        let status = match client.mux_circuit_breaker.lock() {
            Ok(guard) => guard.status(),
            Err(poisoned) => poisoned.into_inner().status(),
        };
        assert_eq!(status.state, CircuitStateKind::Closed);
        assert_eq!(status.consecutive_failures, 0);
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn mux_transport_failover_does_not_infer_one_recovery_axis_from_another() {
        use crate::protocol_recovery::{
            MuxConnectionDisposition, MuxRecoveryDecision, ProtocolErrorKind,
        };

        let cases = [
            (
                MuxRecoveryDecision {
                    kind: ProtocolErrorKind::Permanent,
                    retry: true,
                    connection: MuxConnectionDisposition::Discard,
                    cancelled: false,
                },
                true,
            ),
            (
                MuxRecoveryDecision {
                    kind: ProtocolErrorKind::Recoverable,
                    retry: false,
                    connection: MuxConnectionDisposition::Discard,
                    cancelled: false,
                },
                false,
            ),
            (
                MuxRecoveryDecision {
                    kind: ProtocolErrorKind::Recoverable,
                    retry: true,
                    connection: MuxConnectionDisposition::Reuse,
                    cancelled: false,
                },
                false,
            ),
            (
                MuxRecoveryDecision {
                    kind: ProtocolErrorKind::Recoverable,
                    retry: true,
                    connection: MuxConnectionDisposition::Discard,
                    cancelled: true,
                },
                false,
            ),
        ];

        for (decision, expected) in cases {
            assert_eq!(
                WeztermClient::mux_recovery_decision_requires_transport_failover(decision),
                expected,
                "transport failover inferred one recovery axis from another: {decision:?}"
            );
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn mux_transport_failover_consumes_every_recovery_decision_axis() {
        use crate::protocol_recovery::{MuxConnectionDisposition, ProtocolErrorKind};
        use crate::vendored::DirectMuxError;

        let cases = [
            (
                DirectMuxError::RemoteRejection(codec::ErrorResponse::policy_rejected(
                    <codec::ListPanes as codec::PduWireIdent>::IDENT,
                )),
                ProtocolErrorKind::Permanent,
                false,
                false,
                false,
                false,
                MuxCircuitEvidence::SuccessfulResponse,
            ),
            (
                DirectMuxError::Io(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
                ProtocolErrorKind::Permanent,
                false,
                true,
                false,
                false,
                MuxCircuitEvidence::BackendFailure,
            ),
            (
                DirectMuxError::Io(std::io::Error::from(std::io::ErrorKind::WouldBlock)),
                ProtocolErrorKind::Transient,
                true,
                true,
                false,
                true,
                MuxCircuitEvidence::BackendFailure,
            ),
            (
                DirectMuxError::Disconnected,
                ProtocolErrorKind::Recoverable,
                true,
                true,
                false,
                true,
                MuxCircuitEvidence::BackendFailure,
            ),
            (
                DirectMuxError::Cancelled {
                    phase: "response_read_wait",
                    detail: "test cancellation".to_string(),
                },
                ProtocolErrorKind::Transient,
                false,
                true,
                true,
                false,
                MuxCircuitEvidence::Ignore,
            ),
        ];

        for (error, kind, retry, discard, cancelled, should_fail_over, expected_circuit_evidence) in
            cases
        {
            let decision = crate::protocol_recovery::mux_recovery_decision(&error);
            assert_eq!(decision.kind, kind, "kind disagreed for {error:?}");
            assert_eq!(decision.retry, retry, "retry disagreed for {error:?}");
            assert_eq!(
                matches!(decision.connection, MuxConnectionDisposition::Discard),
                discard,
                "connection disposition disagreed for {error:?}"
            );
            assert_eq!(
                decision.cancelled, cancelled,
                "cancellation disagreed for {error:?}"
            );

            assert_mux_recovery_axes(
                &crate::vendored::MuxPoolError::Mux(error),
                expected_circuit_evidence,
                should_fail_over,
            );
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn mux_pool_admission_errors_do_not_escape_bounded_concurrency() {
        for pool_error in [
            crate::pool::PoolError::AcquireTimeout,
            crate::pool::PoolError::Closed,
            crate::pool::PoolError::Cancelled,
        ] {
            assert_mux_recovery_axes(
                &crate::vendored::MuxPoolError::Pool(pool_error),
                MuxCircuitEvidence::Ignore,
                false,
            );
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn indeterminate_mutation_never_replays_through_another_transport() {
        for (mux_error, expected_circuit_evidence) in [
            (
                crate::vendored::DirectMuxError::Disconnected,
                MuxCircuitEvidence::BackendFailure,
            ),
            (
                crate::vendored::DirectMuxError::UnexpectedResponse {
                    expected: "UnitResponse".to_string(),
                    got: "unexpected".to_string(),
                },
                MuxCircuitEvidence::BackendFailure,
            ),
            (
                crate::vendored::DirectMuxError::Cancelled {
                    phase: "mutation_response_wait",
                    detail: "test cancellation".to_string(),
                },
                MuxCircuitEvidence::Ignore,
            ),
        ] {
            assert_mux_recovery_axes(
                &crate::vendored::MuxPoolError::IndeterminateMutation(mux_error),
                expected_circuit_evidence,
                false,
            );
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn explicit_socket_mux_error_does_not_fallback_to_cli() {
        let client = WeztermClient::with_socket("/tmp/ft-explicit-mux.sock");
        let err = crate::vendored::MuxPoolError::Pool(crate::pool::PoolError::AcquireTimeout);
        assert!(!client.mux_error_should_fallback_to_cli_for_client(&err));
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn explicit_socket_mux_circuit_open_still_allows_direct_attempt() {
        let mut explicit = WeztermClient::with_socket("/tmp/ft-explicit-mux.sock");
        explicit.mux_circuit_breaker = Arc::new(Mutex::new(CircuitBreaker::with_name(
            "mux_connection_explicit_socket_open_test",
            CircuitBreakerConfig::new(1, 1, std::time::Duration::from_secs(60)),
        )));
        {
            let mut guard = explicit
                .mux_circuit_breaker
                .lock()
                .expect("mux circuit lock");
            guard.record_failure();
        }
        assert!(explicit.mux_circuit_guard().unwrap());

        let mut implicit = WeztermClient::new();
        implicit.mux_circuit_breaker = Arc::new(Mutex::new(CircuitBreaker::with_name(
            "mux_connection_implicit_socket_open_test",
            CircuitBreakerConfig::new(1, 1, std::time::Duration::from_secs(60)),
        )));
        {
            let mut guard = implicit
                .mux_circuit_breaker
                .lock()
                .expect("mux circuit lock");
            guard.record_failure();
        }
        assert!(!implicit.mux_circuit_guard().unwrap());
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn mux_cancelled_error_maps_to_cancelled_core_error() {
        let err = crate::vendored::MuxPoolError::Pool(crate::pool::PoolError::Cancelled);
        let mapped = WeztermClient::mux_cancelled_error("list_panes", err);
        assert!(matches!(
            mapped,
            crate::Error::RuntimeOperation {
                operation: "list_panes",
                source: crate::error::RuntimeOperationSource::Cancelled(detail),
            } if detail == "mux_pool_context_cancelled"
        ));
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn indeterminate_mutation_never_becomes_retry_safe_cancellation() {
        let err = crate::vendored::MuxPoolError::IndeterminateMutation(
            crate::vendored::DirectMuxError::Cancelled {
                phase: "mutation_response_wait",
                detail: "test cancellation".to_string(),
            },
        );
        let mapped = WeztermClient::mux_cancelled_error("send_text_with_cx", err);
        assert!(matches!(
            mapped,
            crate::Error::Wezterm(WeztermError::MuxRejection(MuxRejection {
                code: MuxRejectionCode::IndeterminateMutation,
                operation: MuxOperation::SendText,
                effect: MuxEffectCertainty::Indeterminate,
                retry: MuxRetryAuthority::ReconcileBeforeRetry,
                ..
            }))
        ));
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn mux_pool_context_failures_preserve_finite_root_cause() {
        let cases = [
            (
                crate::pool::PoolError::DeadlineExceeded,
                crate::error::RuntimeOperationSource::DeadlineExceeded,
            ),
            (
                crate::pool::PoolError::PollQuotaExhausted,
                crate::error::RuntimeOperationSource::PollQuotaExhausted,
            ),
            (
                crate::pool::PoolError::CostBudgetExhausted,
                crate::error::RuntimeOperationSource::CostBudgetExhausted,
            ),
            (
                crate::pool::PoolError::ContextFailure,
                crate::error::RuntimeOperationSource::ContextFailure,
            ),
            (
                crate::pool::PoolError::LockTimedOut { deadline_nanos: 9 },
                crate::error::RuntimeOperationSource::LockTimedOut,
            ),
            (
                crate::pool::PoolError::PolledAfterCompletion,
                crate::error::RuntimeOperationSource::PolledAfterCompletion,
            ),
            (
                crate::pool::PoolError::LockAcquire(
                    crate::runtime_async::LockAcquireError::Poisoned,
                ),
                crate::error::RuntimeOperationSource::LockPoisoned,
            ),
            (
                crate::pool::PoolError::LockAcquire(
                    crate::runtime_async::LockAcquireError::TimedOut { deadline_nanos: 9 },
                ),
                crate::error::RuntimeOperationSource::LockTimedOut,
            ),
        ];

        for (pool_error, expected_source) in cases {
            let mapped = WeztermClient::mux_cancelled_error(
                "list_panes",
                crate::vendored::MuxPoolError::Pool(pool_error),
            );
            let crate::Error::RuntimeOperation { operation, source } = mapped else {
                panic!("pool context failure must remain a runtime operation");
            };
            assert_eq!(operation, "list_panes");
            assert_eq!(source, expected_source);
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn every_client_request_pdu_has_a_finite_mux_operation_identity() {
        for spec in codec::Pdu::all_wire_specs()
            .iter()
            .filter(|spec| spec.authorizes(codec::PduProducer::Client, codec::PduWireRole::Request))
        {
            assert_ne!(
                WeztermClient::mux_operation_from_request_ident(spec.ident),
                MuxOperation::UnknownRequest,
                "client request PDU {} ({}) lacks a transport-independent operation",
                spec.ident,
                spec.name,
            );
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn traced_reliable_key_rejections_retain_key_input_operation_identity() {
        assert_eq!(
            WeztermClient::mux_operation_from_request_ident(
                <codec::ReliableKeyEventTracedV1 as codec::PduWireIdent>::IDENT,
            ),
            MuxOperation::KeyInput,
        );
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn conditional_pane_input_rejections_never_claim_send_text_identity() {
        // tx_execution treats a NotApplied SendText rejection as proof that a
        // send had no effect; a refused PDU 123 paste or mouse event must not
        // be able to stand in for one.
        let operation = WeztermClient::mux_operation_from_request_ident(
            <codec::SendPaneInputConditionalV1 as codec::PduWireIdent>::IDENT,
        );
        assert_eq!(operation, MuxOperation::PasteOrMouseInput);
        assert_ne!(operation, MuxOperation::SendText);
        assert_eq!(operation.label(), "paste_or_mouse_input");
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn conditional_resize_rejections_preserve_effect_and_retry_authority() {
        let ident = <codec::ResizePaneConditionalV1 as codec::PduWireIdent>::IDENT;
        let pane = Some(MuxObjectIdentity {
            kind: MuxObjectKind::Pane,
            id: 77,
        });
        let cases = [
            (
                codec::ErrorResponse::pane_not_found(ident, 77),
                MuxRejection::pane_not_found(MuxOperation::ResizePane, 77),
            ),
            (
                codec::ErrorResponse::indeterminate_mutation(
                    ident,
                    Some(codec::MuxErrorObject {
                        kind: codec::MuxErrorObjectKind::PANE,
                        id: 77,
                    }),
                ),
                MuxRejection::indeterminate(MuxOperation::ResizePane, pane),
            ),
        ];
        for (response, expected) in cases {
            response.validate().expect("canonical resize rejection");
            let actual = WeztermClient::mux_rejection_from_wire(&response);
            assert_eq!(actual, expected);
            assert!(actual.has_consistent_authority());
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn layout_bound_line_reads_retain_text_operation_identity() {
        assert_eq!(
            WeztermClient::mux_operation_from_request_ident(
                <codec::GetLinesAtLayout as codec::PduWireIdent>::IDENT,
            ),
            MuxOperation::ReadPaneText,
        );
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn selection_anchor_rejections_preserve_operation_effect_retry_and_object_authority() {
        let operations = [
            (
                <codec::CaptureSelectionAnchorV1 as codec::PduWireIdent>::IDENT,
                MuxOperation::CaptureSelectionAnchor,
                "capture_selection_anchor",
            ),
            (
                <codec::ResolveSelectionAnchorV1 as codec::PduWireIdent>::IDENT,
                MuxOperation::ResolveSelectionAnchor,
                "resolve_selection_anchor",
            ),
            (
                <codec::ReleaseSelectionAnchorV1 as codec::PduWireIdent>::IDENT,
                MuxOperation::ReleaseSelectionAnchor,
                "release_selection_anchor",
            ),
        ];
        let pane = Some(MuxObjectIdentity {
            kind: MuxObjectKind::Pane,
            id: 77,
        });
        for (ident, operation, method) in operations {
            assert_ne!(operation, MuxOperation::ReadPaneText);
            assert_eq!(operation.label(), method);
            assert_eq!(MuxOperation::from_cli_operation(method), operation);
            assert_eq!(serde_json::to_value(operation).unwrap(), method);
            let cases = [
                (
                    codec::ErrorResponse::pane_not_found(ident, 77),
                    MuxRejection::pane_not_found(operation, 77),
                ),
                (
                    codec::ErrorResponse::deadline_exceeded(ident),
                    MuxRejection::deadline_exceeded(operation),
                ),
                (
                    codec::ErrorResponse::indeterminate_mutation(
                        ident,
                        Some(codec::MuxErrorObject {
                            kind: codec::MuxErrorObjectKind::PANE,
                            id: 77,
                        }),
                    ),
                    MuxRejection::indeterminate(operation, pane),
                ),
            ];
            for (response, expected) in cases {
                response.validate().expect("canonical selection rejection");
                let direct = WeztermClient::mux_rejection_from_wire(&response);
                assert_eq!(direct, expected, "{method}: {}", response.code.label());
                assert!(direct.has_consistent_authority());
                let object = response.object.map_or_else(
                    || "none".to_string(),
                    |object| format!("{}:{}", object.kind.label(), object.id),
                );
                let cli = WeztermClient::parse_cli_mux_rejection(
                    &format!(
                        "FRANKENTERM_MUX_ERROR_V1 request_ident={ident} response_request_ident={ident} operation={method} code={} object={object} effect={} retry={}",
                        response.code.label(), response.effect.label(), response.retry.label(),
                    ),
                    CliEffect::Mutation { operation, object: pane },
                )
                .expect("selection rejection retains CLI authority");
                assert_eq!(cli, expected);
            }
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn mux_remote_rejection_maps_to_finite_project_rejection() {
        let err =
            crate::vendored::MuxPoolError::Mux(crate::vendored::DirectMuxError::RemoteRejection(
                codec::ErrorResponse::policy_rejected(
                    <codec::SpawnV2 as codec::PduWireIdent>::IDENT,
                ),
            ));
        let mapped = WeztermClient::mux_cancelled_error("spawn_targeted", err);
        let rendered = mapped.to_string();
        let crate::Error::Wezterm(WeztermError::MuxRejection(rejection)) = mapped else {
            panic!("framed remote rejection must map to a finite project rejection");
        };
        assert_eq!(rejection.code, MuxRejectionCode::PolicyRejected);
        assert_eq!(rejection.operation, MuxOperation::Spawn);
        assert_eq!(rejection.object, None);
        assert_eq!(rejection.effect, MuxEffectCertainty::NotApplied);
        assert_eq!(rejection.retry, MuxRetryAuthority::Never);
        assert!(!rendered.contains("credential-bearing-remote-canary"));
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn direct_and_cli_transports_project_identical_mux_authority() {
        let direct = WeztermClient::mux_cancelled_error(
            "spawn_targeted",
            crate::vendored::MuxPoolError::Mux(crate::vendored::DirectMuxError::RemoteRejection(
                codec::ErrorResponse::policy_rejected(
                    <codec::SpawnV2 as codec::PduWireIdent>::IDENT,
                ),
            )),
        );
        let crate::Error::Wezterm(WeztermError::MuxRejection(direct)) = direct else {
            panic!("direct rejection must remain typed");
        };
        let cli = WeztermClient::parse_cli_mux_rejection(
            &format!(
                "FRANKENTERM_MUX_ERROR_V1 request_ident={ident} response_request_ident={ident} operation=spawn_v2 code=policy_rejected object=none effect=not_applied retry=never",
                ident = <codec::SpawnV2 as codec::PduWireIdent>::IDENT,
            ),
            CliEffect::Mutation {
                operation: MuxOperation::Spawn,
                object: None,
            },
        )
        .expect("versioned CLI authority");
        assert_eq!(direct, cli);

        let direct_indeterminate = MuxRejection::indeterminate(
            MuxOperation::SendText,
            Some(MuxObjectIdentity {
                kind: MuxObjectKind::Pane,
                id: 77,
            }),
        );
        let cli_indeterminate = WeztermClient::parse_cli_mux_rejection(
            &format!(
                "FRANKENTERM_MUX_ERROR_V1 request_ident={ident} response_request_ident={ident} operation=write_to_pane code=indeterminate_mutation object=pane:77 effect=indeterminate retry=reconcile_before_retry",
                ident = <codec::WriteToPane as codec::PduWireIdent>::IDENT,
            ),
            CliEffect::Mutation {
                operation: MuxOperation::SendText,
                object: Some(MuxObjectIdentity {
                    kind: MuxObjectKind::Pane,
                    id: 77,
                }),
            },
        )
        .expect("versioned CLI indeterminate authority");
        assert_eq!(direct_indeterminate, cli_indeterminate);
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn every_finite_mux_rejection_has_direct_and_cli_parity() {
        let request_ident = <codec::WriteToPane as codec::PduWireIdent>::IDENT;
        let cases = [
            codec::ErrorResponse::pane_not_found(request_ident, 77),
            codec::ErrorResponse::tab_not_found(request_ident, 2),
            codec::ErrorResponse::window_not_found(request_ident, 3),
            codec::ErrorResponse::domain_not_found(request_ident, Some(4)),
            codec::ErrorResponse::domain_not_found(request_ident, None),
            codec::ErrorResponse::invalid_request(request_ident),
            codec::ErrorResponse::policy_rejected(request_ident),
            codec::ErrorResponse::cancelled(request_ident),
            codec::ErrorResponse::deadline_exceeded(request_ident),
            codec::ErrorResponse::quota_exceeded(request_ident),
            codec::ErrorResponse::backend_failure(request_ident),
            codec::ErrorResponse::resource_busy(request_ident),
            codec::ErrorResponse::indeterminate_mutation(
                request_ident,
                Some(codec::MuxErrorObject {
                    kind: codec::MuxErrorObjectKind::PANE,
                    id: 77,
                }),
            ),
        ];
        let cli_effect = CliEffect::Mutation {
            operation: MuxOperation::SendText,
            object: Some(MuxObjectIdentity {
                kind: MuxObjectKind::Pane,
                id: 77,
            }),
        };

        for response in cases {
            response.validate().expect("canonical wire authority");
            let object = response.object.map_or_else(
                || "none".to_string(),
                |object| format!("{}:{}", object.kind.label(), object.id),
            );
            let cli = WeztermClient::parse_cli_mux_rejection(
                &format!(
                    "FRANKENTERM_MUX_ERROR_V1 request_ident={request_ident} response_request_ident={request_ident} operation=write_to_pane code={} object={object} effect={} retry={}",
                    response.code.label(),
                    response.effect.label(),
                    response.retry.label(),
                ),
                cli_effect,
            )
            .expect("canonical CLI authority");
            let direct = WeztermClient::mux_rejection_from_wire(&response);
            assert_eq!(direct, cli, "wire code {}", response.code.label());
            assert!(direct.has_consistent_authority());
        }
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn contradictory_remote_rejection_loses_all_claimed_authority() {
        let mut response =
            codec::ErrorResponse::backend_failure(<codec::ListPanes as codec::PduWireIdent>::IDENT);
        response.effect = codec::MuxErrorEffect::INDETERMINATE;
        let mapped = WeztermClient::mux_cancelled_error(
            "list_panes",
            crate::vendored::MuxPoolError::Mux(crate::vendored::DirectMuxError::RemoteRejection(
                response,
            )),
        );
        let crate::Error::Wezterm(WeztermError::MuxRejection(rejection)) = mapped else {
            panic!("contradictory remote rejection must remain a typed fail-closed rejection");
        };
        assert_eq!(rejection.code, MuxRejectionCode::UnknownFuture);
        assert_eq!(rejection.operation, MuxOperation::ListPanes);
        assert_eq!(rejection.object, None);
        assert_eq!(rejection.effect, MuxEffectCertainty::UnknownFuture);
        assert_eq!(rejection.retry, MuxRetryAuthority::UnknownFuture);
        assert!(!crate::retry::is_retryable(&crate::Error::Wezterm(
            WeztermError::MuxRejection(rejection)
        )));
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn tiered_scrollback_fallback_error_uses_finite_mux_code() {
        let err = crate::vendored::MuxPoolError::Mux(crate::vendored::DirectMuxError::Io(
            std::io::Error::other("credential-bearing-tiered-scrollback-canary"),
        ));
        let client = WeztermClient::new();
        assert!(
            client.mux_error_should_fallback_to_cli_for_client(&err),
            "the canary must exercise the fallback-eligible transport branch"
        );
        let mapped = WeztermClient::mux_tiered_scrollback_unavailable_error(7, &err);
        let crate::Error::Wezterm(WeztermError::CommandFailed(message)) = mapped else {
            panic!("tiered scrollback fallback must map to a finite command failure");
        };
        assert!(message.contains("pane 7"));
        assert!(message.contains("mux_transport_or_protocol_failure"));
        assert!(!message.contains("credential-bearing-tiered-scrollback-canary"));
    }

    // =====================================================================
    // parse_pane_id
    // =====================================================================

    #[test]
    fn parse_pane_id_valid() {
        assert_eq!(WeztermClient::parse_pane_id("42\n").unwrap(), 42);
    }

    #[test]
    fn parse_pane_id_no_trailing_newline() {
        assert_eq!(WeztermClient::parse_pane_id("7").unwrap(), 7);
    }

    #[test]
    fn parse_pane_id_with_whitespace() {
        assert_eq!(WeztermClient::parse_pane_id("  123  \n").unwrap(), 123);
    }

    fn synthetic_cli_output(success: bool, stdout: &str, stderr: &str) -> std::process::Output {
        // A unix wait status keeps the exit code in its high byte; Windows
        // takes the exit code itself.
        #[cfg(unix)]
        let status = {
            use std::os::unix::process::ExitStatusExt as _;
            std::process::ExitStatus::from_raw(if success { 0 } else { 1 << 8 })
        };
        #[cfg(windows)]
        let status = {
            use std::os::windows::process::ExitStatusExt as _;
            std::process::ExitStatus::from_raw(u32::from(!success))
        };

        std::process::Output {
            status,
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn versioned_cli_mux_errors_preserve_finite_authority_and_fail_closed() {
        let cli_effect = CliEffect::Mutation {
            operation: MuxOperation::SendText,
            object: Some(MuxObjectIdentity {
                kind: MuxObjectKind::Pane,
                id: 77,
            }),
        };
        let cases = [
            (
                "pane_not_found",
                "pane:77",
                "not_applied",
                "never",
                MuxRejectionCode::PaneNotFound,
            ),
            (
                "tab_not_found",
                "tab:2",
                "not_applied",
                "never",
                MuxRejectionCode::TabNotFound,
            ),
            (
                "window_not_found",
                "window:3",
                "not_applied",
                "never",
                MuxRejectionCode::WindowNotFound,
            ),
            (
                "domain_not_found",
                "domain:4",
                "not_applied",
                "never",
                MuxRejectionCode::DomainNotFound,
            ),
            (
                "invalid_request",
                "none",
                "not_applied",
                "never",
                MuxRejectionCode::InvalidRequest,
            ),
            (
                "policy_rejected",
                "none",
                "not_applied",
                "never",
                MuxRejectionCode::PolicyRejected,
            ),
            (
                "cancelled",
                "none",
                "not_applied",
                "never",
                MuxRejectionCode::Cancelled,
            ),
            (
                "deadline_exceeded",
                "none",
                "not_applied",
                "safe_after_backoff",
                MuxRejectionCode::DeadlineExceeded,
            ),
            (
                "quota_exceeded",
                "none",
                "not_applied",
                "safe_after_backoff",
                MuxRejectionCode::QuotaExceeded,
            ),
            (
                "backend_failure",
                "none",
                "not_applied",
                "safe_after_backoff",
                MuxRejectionCode::BackendFailure,
            ),
            (
                "indeterminate_mutation",
                "pane:77",
                "indeterminate",
                "reconcile_before_retry",
                MuxRejectionCode::IndeterminateMutation,
            ),
            (
                "resource_busy",
                "none",
                "not_applied",
                "safe_after_backoff",
                MuxRejectionCode::ResourceBusy,
            ),
            (
                "unknown_future",
                "none",
                "unknown_future",
                "unknown_future",
                MuxRejectionCode::UnknownFuture,
            ),
        ];

        for (code, object, effect, retry, expected_code) in cases {
            let stderr = format!(
                "Error: FRANKENTERM_MUX_ERROR_V1 request_ident=9 response_request_ident=9 operation=write_to_pane code={code} object={object} effect={effect} retry={retry}"
            );
            let rejection = WeztermClient::parse_cli_mux_rejection(&stderr, cli_effect)
                .expect("versioned CLI mux envelope");
            assert_eq!(rejection.code, expected_code, "{stderr}");
            assert_eq!(rejection.operation, MuxOperation::SendText);
            assert!(rejection.has_consistent_authority(), "{stderr}");
        }

        let finalized = WeztermClient::finalize_cli_mutation_output(
            synthetic_cli_output(
                false,
                "",
                "Error: FRANKENTERM_MUX_ERROR_V1 request_ident=9 response_request_ident=9 operation=write_to_pane code=policy_rejected object=none effect=not_applied retry=never",
            ),
            cli_effect,
        )
        .expect_err("typed CLI rejection must escape as an error");
        assert!(matches!(
            finalized,
            crate::Error::Wezterm(WeztermError::MuxRejection(MuxRejection {
                code: MuxRejectionCode::PolicyRejected,
                operation: MuxOperation::SendText,
                effect: MuxEffectCertainty::NotApplied,
                retry: MuxRetryAuthority::Never,
                ..
            }))
        ));

        for malformed in [
            "FRANKENTERM_MUX_ERROR_V1 request_ident=9 response_request_ident=10 operation=write_to_pane code=backend_failure object=none effect=not_applied retry=safe_after_backoff",
            "FRANKENTERM_MUX_ERROR_V1 request_ident=9 response_request_ident=9 operation=write_to_pane code=policy_rejected object=none effect=indeterminate retry=never",
            "FRANKENTERM_MUX_ERROR_V1 request_ident=9 response_request_ident=9 operation=write_to_pane code=policy_rejected object=pane:77 effect=not_applied retry=never",
            "FRANKENTERM_MUX_ERROR_V1 request_ident=9 response_request_ident=9 operation=write_to_pane code=backend_failure object=none effect=not_applied retry=safe_after_backoff extra=forbidden",
            "FRANKENTERM_MUX_ERROR_V1 request_ident=9 response_request_ident=9 operation=list_panes code=backend_failure object=none effect=not_applied retry=safe_after_backoff",
            "FRANKENTERM_MUX_ERROR_V1 request_ident=9 response_request_ident=9 operation=future_operation code=future_code object=none effect=future_effect retry=future_retry",
        ] {
            let rejection = WeztermClient::parse_cli_mux_rejection(malformed, cli_effect)
                .expect("recognized version prefix must fail closed, not fall back to heuristics");
            assert_eq!(rejection.code, MuxRejectionCode::UnknownFuture);
            assert_eq!(rejection.object, None);
            assert_eq!(rejection.effect, MuxEffectCertainty::UnknownFuture);
            assert_eq!(rejection.retry, MuxRetryAuthority::UnknownFuture);
            assert!(!crate::retry::is_retryable(&crate::Error::Wezterm(
                WeztermError::MuxRejection(rejection)
            )));
        }
    }

    #[cfg(unix)]
    #[test]
    fn cli_mutation_success_is_authoritative_after_late_cancellation() {
        let cx = crate::cx::for_testing();
        cx.cancel_with(
            crate::outcome::CancelKind::User,
            Some("SECRET late cancellation after mutation response"),
        );

        let mutation = WeztermClient::finalize_cli_effect_after_wait(
            &cx,
            CliEffect::Mutation {
                operation: MuxOperation::SendText,
                object: None,
            },
            synthetic_cli_output(true, "", ""),
        );
        assert_eq!(mutation.unwrap(), "");

        let read = WeztermClient::finalize_cli_effect_after_wait(
            &cx,
            CliEffect::ReadOnly {
                operation: MuxOperation::ReadPaneText,
                object: None,
            },
            synthetic_cli_output(true, "pane text", ""),
        )
        .expect_err("a read completed after cancellation must not escape");
        assert!(wezterm_error_is_cancelled(&read));
        assert!(!read.to_string().contains("SECRET"));
        assert!(!format!("{read:?}").contains("SECRET"));
    }

    #[cfg(unix)]
    #[test]
    fn cli_mutation_failure_taxonomy_prevents_blind_replay() {
        let pane_rejection = WeztermClient::finalize_cli_mutation_output(
            synthetic_cli_output(false, "", "pane 41 not found"),
            CliEffect::Mutation {
                operation: MuxOperation::KillPane,
                object: Some(MuxObjectIdentity {
                    kind: MuxObjectKind::Pane,
                    id: 41,
                }),
            },
        );
        assert!(matches!(
            pane_rejection,
            Err(crate::Error::Wezterm(WeztermError::MuxRejection(
                MuxRejection {
                    code: MuxRejectionCode::PaneNotFound,
                    operation: MuxOperation::KillPane,
                    object: Some(MuxObjectIdentity {
                        kind: MuxObjectKind::Pane,
                        id: 41,
                    }),
                    effect: MuxEffectCertainty::NotApplied,
                    retry: MuxRetryAuthority::Never,
                }
            )))
        ));

        let not_running = WeztermClient::finalize_cli_mutation_output(
            synthetic_cli_output(false, "", "Connection refused"),
            CliEffect::Mutation {
                operation: MuxOperation::SendText,
                object: None,
            },
        );
        assert!(matches!(
            not_running,
            Err(crate::Error::Wezterm(WeztermError::MuxRejection(
                MuxRejection {
                    code: MuxRejectionCode::IndeterminateMutation,
                    operation: MuxOperation::SendText,
                    effect: MuxEffectCertainty::Indeterminate,
                    retry: MuxRetryAuthority::ReconcileBeforeRetry,
                    ..
                }
            )))
        ));

        let unknown = WeztermClient::finalize_cli_mutation_output(
            synthetic_cli_output(false, "", "remote response was lost after dispatch"),
            CliEffect::Mutation {
                operation: MuxOperation::SendText,
                object: None,
            },
        )
        .expect_err("unproven mutation rejection must be indeterminate");
        assert!(matches!(
            unknown,
            crate::Error::Wezterm(WeztermError::MuxRejection(MuxRejection {
                code: MuxRejectionCode::IndeterminateMutation,
                operation: MuxOperation::SendText,
                effect: MuxEffectCertainty::Indeterminate,
                retry: MuxRetryAuthority::ReconcileBeforeRetry,
                ..
            }))
        ));
        assert!(!unknown.to_string().contains("remote response"));
        assert!(!format!("{unknown:?}").contains("remote response"));
    }

    #[test]
    fn malformed_successful_spawn_receipt_is_indeterminate() {
        let client = isolated_cli_client();
        let error = client
            .settle_cli_pane_id_mutation(
                "spawn_targeted",
                CliMutationOutcome {
                    result: Ok("not-a-pane-id".to_string()),
                    circuit_evidence: CliMutationCircuitEvidence::SuccessfulResponse,
                    circuit: None,
                },
            )
            .expect_err("the pane may exist even when its receipt is malformed");
        assert!(matches!(
            error,
            crate::Error::Wezterm(WeztermError::MuxRejection(MuxRejection {
                code: MuxRejectionCode::IndeterminateMutation,
                operation: MuxOperation::Spawn,
                effect: MuxEffectCertainty::Indeterminate,
                retry: MuxRetryAuthority::ReconcileBeforeRetry,
                ..
            }))
        ));
        assert_eq!(client.circuit_status().consecutive_failures, 1);
    }

    #[test]
    fn malformed_successful_spawn_receipt_reopens_half_open_breaker() {
        let client = WeztermClient::new().with_circuit_breaker_config(CircuitBreakerConfig::new(
            1,
            1,
            Duration::ZERO,
        ));
        client.circuit_record_mutation_evidence(CliMutationCircuitEvidence::BackendFailure);
        assert_eq!(client.circuit_status().state, CircuitStateKind::Open);
        client
            .circuit_guard()
            .expect("zero cooldown must admit one half-open probe");
        assert_eq!(client.circuit_status().state, CircuitStateKind::HalfOpen);

        let error = client
            .settle_cli_pane_id_mutation(
                "spawn_targeted",
                CliMutationOutcome {
                    result: Ok("malformed-receipt".to_string()),
                    circuit_evidence: CliMutationCircuitEvidence::SuccessfulResponse,
                    circuit: None,
                },
            )
            .expect_err("malformed successful receipt must fail the full operation contract");
        assert!(matches!(
            error,
            crate::Error::Wezterm(WeztermError::MuxRejection(MuxRejection {
                code: MuxRejectionCode::IndeterminateMutation,
                operation: MuxOperation::Spawn,
                effect: MuxEffectCertainty::Indeterminate,
                retry: MuxRetryAuthority::ReconcileBeforeRetry,
                ..
            }))
        ));
        assert_eq!(client.circuit_status().state, CircuitStateKind::Open);
    }

    #[test]
    fn explicit_pane_rejection_settles_half_open_transport_probe_as_success() {
        let client = WeztermClient::new().with_circuit_breaker_config(CircuitBreakerConfig::new(
            1,
            1,
            Duration::ZERO,
        ));
        client.circuit_record_mutation_evidence(CliMutationCircuitEvidence::BackendFailure);
        client
            .circuit_guard()
            .expect("zero cooldown must admit one half-open probe");

        let pane_rejection = CliMutationOutcome {
            result: WeztermClient::finalize_cli_mutation_output(
                synthetic_cli_output(false, "", "pane 41 not found"),
                CliEffect::Mutation {
                    operation: MuxOperation::KillPane,
                    object: Some(MuxObjectIdentity {
                        kind: MuxObjectKind::Pane,
                        id: 41,
                    }),
                },
            ),
            circuit_evidence: CliMutationCircuitEvidence::SuccessfulResponse,
            circuit: None,
        };
        client.circuit_record_mutation_evidence(pane_rejection.circuit_evidence);

        assert!(matches!(
            pane_rejection.result,
            Err(crate::Error::Wezterm(WeztermError::MuxRejection(
                MuxRejection {
                    code: MuxRejectionCode::PaneNotFound,
                    object: Some(MuxObjectIdentity { id: 41, .. }),
                    ..
                }
            )))
        ));
        assert_eq!(client.circuit_status().state, CircuitStateKind::Closed);
        assert_eq!(client.circuit_status().consecutive_failures, 0);
    }

    #[cfg(unix)]
    #[test]
    fn cli_mutation_breaker_uses_completion_provenance_not_late_cx_state() {
        let cx = crate::cx::for_testing();
        cx.cancel_with(
            crate::outcome::CancelKind::User,
            Some("late caller cancellation after authoritative failure"),
        );
        let authoritative_failure = WeztermClient::finalize_cli_effect_after_wait(
            &cx,
            CliEffect::Mutation {
                operation: MuxOperation::SendText,
                object: None,
            },
            synthetic_cli_output(false, "", "remote response failed after dispatch"),
        );
        assert!(matches!(
            &authoritative_failure,
            Err(crate::Error::Wezterm(WeztermError::MuxRejection(
                MuxRejection {
                    code: MuxRejectionCode::IndeterminateMutation,
                    operation: MuxOperation::SendText,
                    ..
                }
            )))
        ));
        let evidence =
            WeztermClient::completed_cli_mutation_circuit_evidence(&authoritative_failure);
        assert_eq!(evidence, CliMutationCircuitEvidence::BackendFailure);

        let backend_client = isolated_cli_client();
        backend_client.circuit_record_mutation_evidence(evidence);
        assert_eq!(backend_client.circuit_status().consecutive_failures, 1);

        let caller_cancelled_client = isolated_cli_client();
        caller_cancelled_client
            .circuit_record_mutation_evidence(CliMutationCircuitEvidence::Ignore);
        assert_eq!(
            caller_cancelled_client
                .circuit_status()
                .consecutive_failures,
            0
        );
    }

    #[test]
    fn parse_pane_id_invalid() {
        // ubs:ignore[rust.security.hardcoded-secrets] -- Synthetic redaction input, not a credential.
        let secret = "SECRET invalid-pane-id transport payload";
        let error = WeztermClient::parse_pane_id(secret).expect_err("invalid pane id must fail");
        let rendered = error.to_string();
        assert!(rendered.contains("invalid pane ID"));
        assert!(!rendered.contains(secret));
    }

    #[test]
    fn parse_pane_id_empty() {
        assert!(WeztermClient::parse_pane_id("").is_err());
    }

    #[test]
    fn parse_pane_id_zero() {
        assert_eq!(WeztermClient::parse_pane_id("0\n").unwrap(), 0);
    }

    #[test]
    fn parse_pane_id_large() {
        assert_eq!(
            WeztermClient::parse_pane_id("18446744073709551615\n").unwrap(),
            u64::MAX
        );
    }

    // =====================================================================
    // categorize_io_error catch-all
    // =====================================================================

    #[test]
    fn categorize_io_error_other() {
        let e = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "connection refused");
        let wez_err = WeztermClient::categorize_io_error(&e);
        match wez_err {
            WeztermError::CommandFailed(msg) => assert_eq!(msg, "bridge CLI I/O failure"),
            other => panic!("expected CommandFailed, got {:?}", other),
        }
    }

    // =====================================================================
    // CwdInfo edge cases
    // =====================================================================

    #[test]
    fn cwd_info_whitespace_trimmed() {
        let cwd = CwdInfo::parse("  file:///home/user  ");
        assert!(!cwd.is_remote);
        assert_eq!(cwd.path, "/home/user");
    }

    #[test]
    fn cwd_info_host_only_no_path() {
        let cwd = CwdInfo::parse("file://myhost");
        assert!(cwd.is_remote);
        assert_eq!(cwd.host, "myhost");
        assert_eq!(cwd.path, "");
    }

    #[test]
    fn cwd_info_remote_nested_path() {
        let cwd = CwdInfo::parse("file://server.example.com/var/log/syslog");
        assert!(cwd.is_remote);
        assert_eq!(cwd.host, "server.example.com");
        assert_eq!(cwd.path, "/var/log/syslog");
    }

    #[test]
    fn cwd_info_default_is_empty() {
        let cwd = CwdInfo::default();
        assert_eq!(cwd.raw_uri, "");
        assert_eq!(cwd.path, "");
        assert_eq!(cwd.host, "");
        assert!(!cwd.is_remote);
    }

    // =====================================================================
    // WaitMatcher
    // =====================================================================

    #[test]
    fn wait_matcher_substring_matches_batch2() {
        let m = WaitMatcher::substring("hello");
        assert!(m.matches("say hello world").unwrap());
        assert!(!m.matches("goodbye").unwrap());
    }

    #[test]
    fn wait_matcher_regex_matches_batch2() {
        let re = fancy_regex::Regex::new(r"\d+\.\d+").unwrap();
        let m = WaitMatcher::regex(re);
        assert!(m.matches("version 1.23 released").unwrap());
        assert!(!m.matches("no numbers here").unwrap());
    }

    #[test]
    fn wait_matcher_substring_description() {
        let m = WaitMatcher::substring("test");
        let desc = m.description();
        assert!(desc.starts_with("substring(len=4"));
        assert!(desc.contains("hash="));
    }

    #[test]
    fn wait_matcher_regex_description() {
        let re = fancy_regex::Regex::new(r"\w+").unwrap();
        let m = WaitMatcher::regex(re);
        let desc = m.description();
        assert!(desc.starts_with("regex(len="));
        assert!(desc.contains("hash="));
    }

    #[test]
    fn wait_matcher_substring_empty_needle() {
        let m = WaitMatcher::substring("");
        // Empty substring matches everything
        assert!(m.matches("anything").unwrap());
        assert!(m.matches("").unwrap());
    }

    #[test]
    fn compile_wait_matcher_rejects_invalid_regex() {
        let err = compile_wait_matcher("(", true).expect_err("invalid regex should fail");
        assert!(matches!(
            err,
            crate::Error::Pattern(crate::error::PatternError::InvalidRegex(_))
        ));
    }

    // =====================================================================
    // WaitOptions defaults
    // =====================================================================

    #[test]
    fn wait_options_defaults() {
        let opts = WaitOptions::default();
        assert_eq!(opts.tail_lines, 200);
        assert!(!opts.escapes);
        assert_eq!(opts.poll_initial, Duration::from_millis(50));
        assert_eq!(opts.poll_max, Duration::from_secs(1));
        assert_eq!(opts.max_polls, 10_000);
    }

    // =====================================================================
    // WaitResult traits
    // =====================================================================

    #[test]
    fn wait_result_eq() {
        let r1 = WaitResult::Matched {
            elapsed_ms: 100,
            polls: 5,
        };
        let r2 = WaitResult::Matched {
            elapsed_ms: 100,
            polls: 5,
        };
        assert_eq!(r1, r2);

        let r3 = WaitResult::TimedOut {
            elapsed_ms: 200,
            polls: 10,
            last_tail_hash: Some(42),
        };
        assert_ne!(r1, r3);
    }

    #[test]
    fn wait_result_debug() {
        let r = WaitResult::Matched {
            elapsed_ms: 50,
            polls: 2,
        };
        let dbg = format!("{:?}", r);
        assert!(dbg.contains("Matched"));
        assert!(dbg.contains("50"));
    }

    // =====================================================================
    // CodexSummaryMarkers
    // =====================================================================

    #[test]
    fn codex_markers_complete_when_both_present() {
        let m = CodexSummaryMarkers {
            token_usage: true,
            resume_hint: true,
        };
        assert!(m.complete());
    }

    #[test]
    fn codex_markers_incomplete_missing_token_usage() {
        let m = CodexSummaryMarkers {
            token_usage: false,
            resume_hint: true,
        };
        assert!(!m.complete());
    }

    #[test]
    fn codex_markers_incomplete_missing_resume_hint() {
        let m = CodexSummaryMarkers {
            token_usage: true,
            resume_hint: false,
        };
        assert!(!m.complete());
    }

    #[test]
    fn codex_markers_incomplete_both_missing() {
        let m = CodexSummaryMarkers {
            token_usage: false,
            resume_hint: false,
        };
        assert!(!m.complete());
    }

    #[test]
    fn codex_markers_copy_eq() {
        let m1 = CodexSummaryMarkers {
            token_usage: true,
            resume_hint: false,
        };
        let m2 = m1; // Copy
        assert_eq!(m1, m2);
    }

    // =====================================================================
    // PaneSize defaults
    // =====================================================================

    #[test]
    fn pane_size_default() {
        let size = PaneSize::default();
        assert_eq!(size.rows, 0);
        assert_eq!(size.cols, 0);
        assert!(size.pixel_width.is_none());
        assert!(size.pixel_height.is_none());
        assert!(size.dpi.is_none());
    }

    #[test]
    fn pane_size_serde_roundtrip() {
        let size = PaneSize {
            rows: 24,
            cols: 80,
            pixel_width: Some(640),
            pixel_height: Some(480),
            dpi: Some(96),
        };
        let json = serde_json::to_string(&size).unwrap();
        let back: PaneSize = serde_json::from_str(&json).unwrap();
        assert_eq!(back.rows, 24);
        assert_eq!(back.cols, 80);
        assert_eq!(back.pixel_width, Some(640));
    }

    // =====================================================================
    // CursorVisibility default
    // =====================================================================

    #[test]
    fn cursor_visibility_default_is_visible() {
        assert_eq!(CursorVisibility::default(), CursorVisibility::Visible);
    }

    #[test]
    fn cursor_visibility_serde_roundtrip() {
        let json = serde_json::to_string(&CursorVisibility::Hidden).unwrap();
        assert_eq!(json, r#""Hidden""#);
        let back: CursorVisibility = serde_json::from_str(&json).unwrap();
        assert_eq!(back, CursorVisibility::Hidden);
    }

    // =====================================================================
    // SplitDirection / MoveDirection trait coverage
    // =====================================================================

    #[test]
    fn split_direction_debug_clone_eq() {
        let d = SplitDirection::Left;
        let d2 = d; // Copy
        assert_eq!(d, d2);
        assert_eq!(format!("{:?}", d), "Left");

        assert_ne!(SplitDirection::Left, SplitDirection::Right);
        assert_ne!(SplitDirection::Top, SplitDirection::Bottom);
    }

    #[test]
    fn move_direction_debug_clone_eq() {
        let d = MoveDirection::Up;
        let d2 = d; // Copy
        assert_eq!(d, d2);
        assert_eq!(format!("{:?}", d), "Up");

        assert_ne!(MoveDirection::Left, MoveDirection::Right);
        assert_ne!(MoveDirection::Up, MoveDirection::Down);
    }

    // =====================================================================
    // WeztermClient builder edge cases
    // =====================================================================

    #[test]
    fn client_with_retries_clamps_to_min_one() {
        let client = WeztermClient::new().with_retries(0);
        assert_eq!(client.retry_attempts, 1);
    }

    #[test]
    fn client_default_trait() {
        let client = WeztermClient::default();
        assert_eq!(client.timeout_secs, DEFAULT_TIMEOUT_SECS);
        assert_eq!(client.retry_attempts, DEFAULT_RETRY_ATTEMPTS);
        assert_eq!(client.retry_delay_ms, DEFAULT_RETRY_DELAY_MS);
        assert!(client.socket_path.is_none());
    }

    #[test]
    fn no_auto_start_guard_has_stable_cli_argument_placement() {
        assert_eq!(
            no_auto_start_cli_args(&["cli", "list", "--format", "json"]).unwrap(),
            vec!["cli", "--no-auto-start", "list", "--format", "json"]
        );
        assert_eq!(
            no_auto_start_cli_args(&["cli", "--no-auto-start", "list"]).unwrap(),
            vec!["cli", "--no-auto-start", "list"]
        );
        assert_eq!(
            no_auto_start_cli_args(&["cli", "send-text", "--", "--no-auto-start"]).unwrap(),
            vec![
                "cli",
                "--no-auto-start",
                "send-text",
                "--",
                "--no-auto-start"
            ]
        );
        assert!(matches!(
            no_auto_start_cli_args(&["start", "--always-new-process"]),
            Err(WeztermError::CommandFailed(_))
        ));
    }

    #[test]
    fn client_circuit_status_default_is_closed() {
        // An unbound client starts with private health. Selecting an explicit
        // transport later can acquire that endpoint's existing shared health.
        let client = WeztermClient::new();
        let status = client.circuit_status();
        assert_eq!(status.state, CircuitStateKind::Closed);
    }

    // =====================================================================
    // PaneInfo serialization roundtrip
    // =====================================================================

    #[test]
    fn pane_info_serde_roundtrip() {
        let json = r#"{
            "pane_id": 5,
            "tab_id": 1,
            "window_id": 0,
            "domain_name": "ssh:remote",
            "title": "vim",
            "is_active": true,
            "is_zoomed": false
        }"#;
        let pane: PaneInfo = serde_json::from_str(json).unwrap();
        let back_json = serde_json::to_string(&pane).unwrap();
        let back: PaneInfo = serde_json::from_str(&back_json).unwrap();
        assert_eq!(back.pane_id, 5);
        assert_eq!(back.effective_domain(), "ssh:remote");
        assert_eq!(back.effective_title(), "vim");
        assert!(back.is_active);
    }

    // =====================================================================
    // PaneInfo edge cases
    // =====================================================================

    #[test]
    fn pane_info_effective_title_default() {
        let json = r#"{"pane_id": 0, "tab_id": 0, "window_id": 0}"#;
        let pane: PaneInfo = serde_json::from_str(json).unwrap();
        assert_eq!(pane.effective_title(), "");
    }

    #[test]
    fn pane_info_effective_domain_empty_or_whitespace_defaults_local() {
        let json = r#"{
            "pane_id": 0, "tab_id": 0, "window_id": 0,
            "domain_name": "   "
        }"#;
        let pane: PaneInfo = serde_json::from_str(json).unwrap();
        assert_eq!(pane.effective_domain(), "local");

        let json = r#"{
            "pane_id": 0, "tab_id": 0, "window_id": 0,
            "domain_name": " ssh:remote "
        }"#;
        let pane: PaneInfo = serde_json::from_str(json).unwrap();
        assert_eq!(pane.effective_domain(), "ssh:remote");
    }

    #[test]
    fn pane_info_inferred_domain_empty_domain_name() {
        let json = r#"{
            "pane_id": 0, "tab_id": 0, "window_id": 0,
            "domain_name": ""
        }"#;
        let pane: PaneInfo = serde_json::from_str(json).unwrap();
        // Empty domain_name should fall through to cwd inference → "local"
        assert_eq!(pane.inferred_domain(), "local");
    }

    #[test]
    fn pane_info_inferred_domain_trims_explicit_domain_name() {
        let json = r#"{
            "pane_id": 0, "tab_id": 0, "window_id": 0,
            "domain_name": " ssh:remote ",
            "cwd": "file://ignored-host/home/user"
        }"#;
        let pane: PaneInfo = serde_json::from_str(json).unwrap();
        assert_eq!(pane.inferred_domain(), "ssh:remote");

        let json = r#"{
            "pane_id": 0, "tab_id": 0, "window_id": 0,
            "domain_name": "   ",
            "cwd": "file://fallback-host/home/user"
        }"#;
        let pane: PaneInfo = serde_json::from_str(json).unwrap();
        assert_eq!(pane.inferred_domain(), "ssh:fallback-host");
    }

    #[test]
    fn pane_info_parsed_cwd_none() {
        let json = r#"{"pane_id": 0, "tab_id": 0, "window_id": 0}"#;
        let pane: PaneInfo = serde_json::from_str(json).unwrap();
        let cwd = pane.parsed_cwd();
        assert_eq!(cwd.path, "");
        assert!(!cwd.is_remote);
    }

    #[test]
    fn pane_info_size_overrides_flat_rows_cols() {
        let json = r#"{
            "pane_id": 0, "tab_id": 0, "window_id": 0,
            "rows": 30,
            "cols": 100,
            "size": {"rows": 48, "cols": 120}
        }"#;
        let pane: PaneInfo = serde_json::from_str(json).unwrap();
        // size takes precedence over flat rows/cols
        assert_eq!(pane.effective_rows(), 48);
        assert_eq!(pane.effective_cols(), 120);
    }

    // =====================================================================
    // mock_wezterm_handle / mock_wezterm_handle_failing
    // =====================================================================

    #[test]
    fn mock_handle_returns_empty_panes() {
        run_async_test(async {
            let handle = mock_wezterm_handle();
            let panes = handle.list_panes().await.unwrap();
            assert!(panes.is_empty());
        });
    }

    #[test]
    fn mock_handle_failing_list_errors() {
        run_async_test(async {
            let handle = mock_wezterm_handle_failing();
            let result = handle.list_panes().await;
            assert!(result.is_err());
        });
    }

    #[test]
    fn mock_handle_failing_get_text_errors() {
        run_async_test(async {
            let handle = mock_wezterm_handle_failing();
            let result = handle.get_text(0, false).await;
            assert!(result.is_err());
        });
    }

    #[test]
    fn mock_handle_failing_send_text_errors() {
        run_async_test(async {
            let handle = mock_wezterm_handle_failing();
            let result = handle.send_text(0, "test").await;
            assert!(result.is_err());
        });
    }

    #[test]
    fn mock_handle_failing_spawn_errors() {
        run_async_test(async {
            let handle = mock_wezterm_handle_failing();
            let result = handle.spawn(None, None).await;
            assert!(result.is_err());
        });
    }

    #[test]
    fn mock_handle_failing_circuit_status_default() {
        run_async_test(async {
            let handle = mock_wezterm_handle_failing();
            let status = handle.circuit_status();
            assert_eq!(status.state, CircuitStateKind::Closed);
        });
    }

    // =====================================================================
    // control module constants
    // =====================================================================

    #[test]
    fn control_constants_are_single_byte() {
        assert_eq!(control::CTRL_C.len(), 1);
        assert_eq!(control::CTRL_D.len(), 1);
        assert_eq!(control::CTRL_Z.len(), 1);
        assert_eq!(control::CTRL_BACKSLASH.len(), 1);
        assert_eq!(control::ENTER.len(), 1);
        assert_eq!(control::ESCAPE.len(), 1);
    }

    // =====================================================================
    // CodexSummaryWaitResult
    // =====================================================================

    #[test]
    fn codex_summary_wait_result_debug_eq() {
        let r1 = CodexSummaryWaitResult {
            matched: true,
            elapsed_ms: 100,
            polls: 3,
            last_tail_hash: Some(42),
            last_markers: CodexSummaryMarkers {
                token_usage: true,
                resume_hint: true,
            },
        };
        let r2 = r1.clone();
        assert_eq!(r1, r2);
        let dbg = format!("{:?}", r1);
        assert!(dbg.contains("matched: true"));
    }

    // =====================================================================
    // WeztermHandleSource
    // =====================================================================

    #[test]
    fn wezterm_handle_source_delegates_get_text() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.add_default_pane(0).await;
            mock.inject_output(0, "source test").await.unwrap();

            let handle: WeztermHandle = Arc::new(mock);
            let source = WeztermHandleSource::new(handle);
            let text = source.get_text(0, false).await.unwrap();
            assert_eq!(text, "source test");
        });
    }

    #[test]
    fn pane_text_source_tail_fallback_preserves_unicode_and_line_boundaries() {
        run_async_test(async {
            let source = StaticPaneText("old\n雪\nready\n");
            let cx = crate::cx::for_testing();
            for (limit, expected) in [
                (1, "ready\n"),
                (2, "雪\nready\n"),
                (usize::MAX, "old\n雪\nready\n"),
            ] {
                let text = source
                    .get_text_tail_with_cx(&cx, 7, false, limit)
                    .await
                    .unwrap();
                assert_eq!(text, expected);
            }

            let would_cancel = CancelAfterReadPaneText("must not be read");
            assert!(
                would_cancel
                    .get_text_tail_with_cx(&cx, 7, false, 0)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(cx.checkpoint().is_ok(), "a zero tail must skip the read");
        });
    }

    #[test]
    fn wezterm_handle_source_bounds_tail_and_zero_skips_missing_pane() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.add_default_pane(7).await;
            mock.inject_output(7, "old\n雪\nready").await.unwrap();
            let source = WeztermHandleSource::new(Arc::new(mock));
            let cx = crate::cx::for_testing();

            assert_eq!(
                source
                    .get_text_tail_with_cx(&cx, 7, false, 2)
                    .await
                    .unwrap(),
                "雪\nready"
            );
            assert!(
                source
                    .get_text_tail_with_cx(&cx, 99, false, 0)
                    .await
                    .unwrap()
                    .is_empty(),
                "zero must not become the mux unlimited-history sentinel"
            );
            assert!(
                source
                    .get_text_tail_with_cx(&cx, 99, false, 1)
                    .await
                    .is_err(),
                "nonempty reads must preserve missing-pane errors"
            );
        });
    }

    #[test]
    fn pane_waiter_requests_only_the_configured_tail() {
        run_async_test(async {
            let source = TailRecordingPaneText::new("old\n雪\nready\n");
            let waiter = PaneWaiter::new(&source).with_options(WaitOptions {
                tail_lines: 2,
                escapes: true,
                max_polls: 1,
                ..WaitOptions::default()
            });
            let result = waiter
                .wait_for(7, &WaitMatcher::substring("ready"), Duration::from_secs(5))
                .await
                .unwrap();
            assert!(matches!(result, WaitResult::Matched { polls: 1, .. }));
            assert_eq!(*source.requests.lock().unwrap(), vec![(7, true, 2)]);
        });
    }

    #[test]
    fn pane_waiter_does_not_match_text_outside_the_requested_tail() {
        run_async_test(async {
            for limit in [0, 1] {
                let source = TailRecordingPaneText::new("complete\n雪\nstill running\n");
                let waiter = PaneWaiter::new(&source).with_options(WaitOptions {
                    tail_lines: limit,
                    max_polls: 1,
                    ..WaitOptions::default()
                });
                let result = waiter
                    .wait_for(
                        7,
                        &WaitMatcher::substring("complete"),
                        Duration::from_secs(5),
                    )
                    .await
                    .unwrap();
                assert!(matches!(result, WaitResult::TimedOut { polls: 1, .. }));
                assert_eq!(*source.requests.lock().unwrap(), vec![(7, false, limit)]);
            }
        });
    }

    #[test]
    fn codex_summary_wait_requests_and_respects_the_configured_tail() {
        run_async_test(async {
            for (limit, matched) in [(2, true), (1, false), (0, false)] {
                let source =
                    TailRecordingPaneText::new("old\nToken usage:\nrun codex resume now\n");
                let result = wait_for_codex_session_summary(
                    &source,
                    7,
                    Duration::from_secs(5),
                    WaitOptions {
                        tail_lines: limit,
                        escapes: true,
                        max_polls: 1,
                        ..WaitOptions::default()
                    },
                )
                .await
                .unwrap();
                assert_eq!(result.matched, matched);
                assert_eq!(result.polls, 1);
                assert_eq!(*source.requests.lock().unwrap(), vec![(7, true, limit)]);
            }
        });
    }

    // =====================================================================
    // PaneWaiter with max_polls limit
    // =====================================================================

    #[test]
    fn pane_waiter_handles_unrepresentable_timeout() {
        run_async_test(async {
            let source = StaticPaneText("still running");
            let waiter = PaneWaiter::new(&source).with_options(WaitOptions {
                poll_initial: Duration::ZERO,
                poll_max: Duration::ZERO,
                max_polls: 1,
                ..WaitOptions::default()
            });

            let result = waiter
                .wait_for(1, &WaitMatcher::substring("done"), Duration::MAX)
                .await
                .expect("wait should not panic or fail");

            match result {
                WaitResult::TimedOut { polls, .. } => assert_eq!(polls, 1),
                other => panic!("expected timeout from max_polls, got {other:?}"),
            }
        });
    }

    #[test]
    fn pane_waiter_rejects_match_returned_concurrently_with_cancellation() {
        run_async_test(async {
            let source = CancelAfterReadPaneText("operation complete");
            let waiter = PaneWaiter::new(&source);
            let cx = crate::cx::for_testing();

            let result = waiter
                .wait_for_with_cx(
                    &cx,
                    1,
                    &WaitMatcher::substring("complete"),
                    Duration::from_secs(1),
                )
                .await
                .expect("direct cancellation remains a typed wait outcome");

            assert!(matches!(&result, WaitResult::Cancelled { polls: 1, .. }));
            assert!(!format!("{result:?}").contains("SECRET"));
        });
    }

    #[test]
    fn codex_summary_wait_rejects_markers_returned_after_cancellation() {
        run_async_test(async {
            let source = CancelAfterReadPaneText("Token usage:\nrun codex resume now");
            let cx = crate::cx::for_testing();

            let error = wait_for_codex_session_summary_with_cx(
                &cx,
                &source,
                1,
                Duration::from_secs(1),
                WaitOptions::default(),
            )
            .await
            .expect_err("cancelled pane read must not report completed summary markers");

            assert!(wezterm_error_is_cancelled(&error));
            assert!(!error.to_string().contains("SECRET"));
            assert!(!format!("{error:?}").contains("SECRET"));
        });
    }

    // Batch: DarkBadger wa-1u90p.7.1

    #[test]
    fn pane_size_debug_clone() {
        let s = PaneSize {
            rows: 24,
            cols: 80,
            pixel_width: Some(640),
            pixel_height: None,
            dpi: None,
        };
        let c = s.clone();
        assert_eq!(c.rows, 24);
        assert_eq!(c.cols, 80);
        assert_eq!(c.pixel_width, Some(640));
        let _ = format!("{:?}", s);
    }

    #[test]
    fn cursor_visibility_copy_eq_ne() {
        let a = CursorVisibility::Visible;
        let b = a; // Copy
        assert_eq!(a, b);
        assert_ne!(CursorVisibility::Visible, CursorVisibility::Hidden);
    }

    #[test]
    fn cursor_visibility_serde_pascal_case() {
        let json = serde_json::to_string(&CursorVisibility::Visible).unwrap();
        assert_eq!(json, "\"Visible\"");
        let json = serde_json::to_string(&CursorVisibility::Hidden).unwrap();
        assert_eq!(json, "\"Hidden\"");
    }

    #[test]
    fn cwd_info_default_empty() {
        let c = CwdInfo::default();
        assert_eq!(c.raw_uri, "");
        assert_eq!(c.path, "");
        assert_eq!(c.host, "");
        assert!(!c.is_remote);
    }

    #[test]
    fn cwd_info_parse_local() {
        let c = CwdInfo::parse("file:///home/user");
        assert_eq!(c.path, "/home/user");
        assert_eq!(c.host, "");
        assert!(!c.is_remote);
    }

    #[test]
    fn cwd_info_parse_remote() {
        let c = CwdInfo::parse("file://myhost/var/log");
        assert_eq!(c.path, "/var/log");
        assert_eq!(c.host, "myhost");
        assert!(c.is_remote);
    }

    #[test]
    fn cwd_info_parse_empty() {
        let c = CwdInfo::parse("");
        assert_eq!(c.path, "");
        assert!(!c.is_remote);
    }

    #[test]
    fn cwd_info_parse_plain_path() {
        let c = CwdInfo::parse("/tmp/foo");
        assert_eq!(c.path, "/tmp/foo");
        assert!(!c.is_remote);
    }

    #[test]
    fn cwd_info_parse_host_only() {
        let c = CwdInfo::parse("file://remotehost");
        assert_eq!(c.host, "remotehost");
        assert!(c.is_remote);
        assert_eq!(c.path, "");
    }

    #[test]
    fn cwd_info_debug_clone_serde() {
        let c = CwdInfo::parse("file:///home/user");
        let c2 = c.clone();
        assert_eq!(c.path, c2.path);
        let _ = format!("{:?}", c);
        let json = serde_json::to_string(&c).unwrap();
        let back: CwdInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(back.path, "/home/user");
    }

    #[test]
    fn pane_info_effective_rows_fallback_flat() {
        let json = r#"{"pane_id": 0, "tab_id": 0, "window_id": 0, "rows": 30}"#;
        let p: PaneInfo = serde_json::from_str(json).unwrap();
        assert_eq!(p.effective_rows(), 30);
    }

    #[test]
    fn pane_info_effective_cols_fallback_flat() {
        let json = r#"{"pane_id": 0, "tab_id": 0, "window_id": 0, "cols": 120}"#;
        let p: PaneInfo = serde_json::from_str(json).unwrap();
        assert_eq!(p.effective_cols(), 120);
    }

    #[test]
    fn pane_info_inferred_domain_from_cwd() {
        let json = r#"{
            "pane_id": 0, "tab_id": 0, "window_id": 0,
            "cwd": "file://remotehost/var/log"
        }"#;
        let p: PaneInfo = serde_json::from_str(json).unwrap();
        assert_eq!(p.inferred_domain(), "ssh:remotehost");
    }

    #[test]
    fn pane_info_extra_fields_ignored() {
        let json = r#"{
            "pane_id": 1, "tab_id": 2, "window_id": 3,
            "future_field": "should be captured"
        }"#;
        let p: PaneInfo = serde_json::from_str(json).unwrap();
        assert_eq!(p.pane_id, 1);
        assert!(p.extra.contains_key("future_field"));
    }

    #[test]
    fn split_direction_all_four_variants() {
        let variants = [
            SplitDirection::Left,
            SplitDirection::Right,
            SplitDirection::Top,
            SplitDirection::Bottom,
        ];
        for (i, a) in variants.iter().enumerate() {
            for (j, b) in variants.iter().enumerate() {
                if i == j {
                    assert_eq!(a, b);
                } else {
                    assert_ne!(a, b);
                }
            }
        }
    }

    #[test]
    fn move_direction_all_four_variants() {
        let variants = [
            MoveDirection::Left,
            MoveDirection::Right,
            MoveDirection::Up,
            MoveDirection::Down,
        ];
        for (i, a) in variants.iter().enumerate() {
            for (j, b) in variants.iter().enumerate() {
                if i == j {
                    assert_eq!(a, b);
                } else {
                    assert_ne!(a, b);
                }
            }
        }
    }

    #[test]
    fn wait_matcher_substring_matches_v2() {
        let m = WaitMatcher::substring("hello");
        assert!(m.matches("say hello world").unwrap());
        assert!(!m.matches("goodbye").unwrap());
    }

    #[test]
    fn wait_matcher_regex_matches_v2() {
        let re = fancy_regex::Regex::new(r"\d+\.\d+").unwrap();
        let m = WaitMatcher::regex(re);
        assert!(m.matches("version 1.2").unwrap());
        assert!(!m.matches("no numbers").unwrap());
    }

    #[test]
    fn wait_matcher_description_substring() {
        let m = WaitMatcher::substring("test");
        let desc = m.description();
        assert!(desc.starts_with("substring("));
        assert!(desc.contains("len=4"));
    }

    #[test]
    fn wait_matcher_description_regex() {
        let re = fancy_regex::Regex::new(r"abc").unwrap();
        let m = WaitMatcher::regex(re);
        let desc = m.description();
        assert!(desc.starts_with("regex("));
        assert!(desc.contains("len=3"));
    }

    #[test]
    fn wait_options_default_values() {
        let opts = WaitOptions::default();
        assert_eq!(opts.tail_lines, 200);
        assert!(!opts.escapes);
        assert_eq!(opts.poll_initial, Duration::from_millis(50));
        assert_eq!(opts.poll_max, Duration::from_secs(1));
        assert_eq!(opts.max_polls, 10_000);
        let _ = format!("{:?}", opts);
    }

    #[test]
    fn wait_options_clone() {
        let opts = WaitOptions {
            tail_lines: 50,
            escapes: true,
            poll_initial: Duration::from_millis(100),
            poll_max: Duration::from_secs(5),
            max_polls: 100,
        };
        let c = opts.clone();
        assert_eq!(c.tail_lines, 50);
        assert!(c.escapes);
        assert_eq!(c.max_polls, 100);
    }

    #[test]
    fn wait_result_matched_eq() {
        let a = WaitResult::Matched {
            elapsed_ms: 50,
            polls: 3,
        };
        let b = WaitResult::Matched {
            elapsed_ms: 50,
            polls: 3,
        };
        assert_eq!(a, b);
        let _ = format!("{:?}", a);
    }

    #[test]
    fn wait_result_timed_out_eq() {
        let a = WaitResult::TimedOut {
            elapsed_ms: 1000,
            polls: 10,
            last_tail_hash: Some(42),
        };
        let b = a.clone();
        assert_eq!(a, b);
    }

    #[test]
    fn wait_result_matched_ne_timed_out() {
        let m = WaitResult::Matched {
            elapsed_ms: 50,
            polls: 3,
        };
        let t = WaitResult::TimedOut {
            elapsed_ms: 50,
            polls: 3,
            last_tail_hash: None,
        };
        assert_ne!(m, t);
    }

    #[test]
    fn codex_summary_markers_complete() {
        let m = CodexSummaryMarkers {
            token_usage: true,
            resume_hint: true,
        };
        assert!(m.complete());
    }

    #[test]
    fn codex_summary_markers_debug_clone() {
        let m = CodexSummaryMarkers {
            token_usage: false,
            resume_hint: true,
        };
        let c = m; // Copy
        assert_eq!(m, c);
        let _ = format!("{:?}", m);
    }

    #[test]
    fn codex_summary_wait_result_clone_eq() {
        let r = CodexSummaryWaitResult {
            matched: false,
            elapsed_ms: 200,
            polls: 5,
            last_tail_hash: None,
            last_markers: CodexSummaryMarkers {
                token_usage: false,
                resume_hint: false,
            },
        };
        let c = r.clone();
        assert_eq!(r, c);
        let _ = format!("{:?}", r);
    }

    #[test]
    fn wezterm_handle_source_clone() {
        let mock = MockWezterm::new();
        let handle: WeztermHandle = Arc::new(mock);
        let src = WeztermHandleSource::new(handle);
        let _c = src.clone();
    }
}

// ---------------------------------------------------------------------------
// UnifiedClient: backend-agnostic WezTerm client (wa-nu4.4.1.3)
// ---------------------------------------------------------------------------

/// Which backend the UnifiedClient selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    /// WezTerm CLI subprocess (`wezterm cli ...`).
    Cli,
    /// Vendored direct mux socket connection.
    Vendored,
}

impl std::fmt::Display for BackendKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cli => f.write_str("cli"),
            Self::Vendored => f.write_str("vendored"),
        }
    }
}

/// Describes why a particular backend was selected.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendSelection {
    /// The selected backend.
    pub kind: BackendKind,
    /// Human-readable reason for the selection.
    pub reason: String,
    /// Vendored compatibility report serialized as JSON value.
    /// This avoids a hard dependency on the `vendored` feature for the type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compatibility: Option<serde_json::Value>,
}

/// A WezTerm client that automatically selects the best available backend.
///
/// When the `vendored` feature is enabled, the binary is compiled with
/// vendored WezTerm dependencies, and the local WezTerm version is compatible,
/// the client will use the direct mux socket backend (faster for large
/// scrollback reads). Otherwise it falls back to the CLI subprocess backend.
///
/// The selection decision is captured in [`BackendSelection`] for observability
/// (`ft doctor`, `ft status`, logging).
pub struct UnifiedClient {
    inner: WeztermHandle,
    selection: BackendSelection,
    /// The mux socket discovery outcome that fed backend selection, so
    /// `ft doctor` can say *which* socket the vendored client will dial and
    /// where that path came from.
    mux_socket: Option<DiscoveredMuxSocket>,
}

impl UnifiedClient {
    /// Create a `UnifiedClient` with the CLI backend.
    #[must_use]
    pub fn cli() -> Self {
        Self {
            inner: Arc::new(WeztermClient::new()),
            selection: BackendSelection {
                kind: BackendKind::Cli,
                reason: "explicit CLI backend".to_string(),
                compatibility: None,
            },
            mux_socket: None,
        }
    }

    /// Create a `UnifiedClient` wrapping an existing handle.
    #[must_use]
    pub fn from_handle(handle: WeztermHandle, selection: BackendSelection) -> Self {
        Self {
            inner: handle,
            selection,
            mux_socket: None,
        }
    }

    /// Return the backend selection metadata (for `ft doctor` / logging).
    #[must_use]
    pub fn selection(&self) -> &BackendSelection {
        &self.selection
    }

    /// The mux socket discovered while building this client, if any.
    ///
    /// `None` means no listening socket was found by any source (or the
    /// client was built from an explicit handle); the vendored backend then
    /// falls back to the CLI path or to its own last-resort resolution.
    #[must_use]
    pub fn discovered_socket(&self) -> Option<&DiscoveredMuxSocket> {
        self.mux_socket.as_ref()
    }

    /// Return the inner handle.
    #[must_use]
    pub fn handle(&self) -> &WeztermHandle {
        &self.inner
    }
}

/// Inputs for backend selection logic, decoupled from feature-gated types.
#[derive(Debug, Clone)]
pub struct BackendSelectionInputs {
    /// Whether the `vendored` feature is enabled at compile time.
    pub vendored_feature_enabled: bool,
    /// Whether vendored backend is allowed by compatibility checks.
    pub allow_vendored: bool,
    /// Human-readable compatibility message.
    pub compat_message: String,
    /// Serialized compatibility report (for observability).
    pub compat_json: Option<serde_json::Value>,
    /// Whether a mux socket was discovered.
    pub socket_discovered: bool,
}

/// Evaluate backend selection rules and return a `BackendSelection` describing
/// the outcome. This is a pure function over the provided inputs, suitable for
/// unit testing without filesystem or network side effects.
#[must_use]
pub fn evaluate_backend_selection(inputs: &BackendSelectionInputs) -> BackendSelection {
    if !inputs.vendored_feature_enabled {
        return BackendSelection {
            kind: BackendKind::Cli,
            reason: "vendored feature not enabled at compile time".to_string(),
            compatibility: inputs.compat_json.clone(),
        };
    }

    if !inputs.allow_vendored {
        return BackendSelection {
            kind: BackendKind::Cli,
            reason: format!("vendored backend disallowed: {}", inputs.compat_message),
            compatibility: inputs.compat_json.clone(),
        };
    }

    if !inputs.socket_discovered {
        return BackendSelection {
            kind: BackendKind::Cli,
            reason: "mux socket not discovered; falling back to CLI".to_string(),
            compatibility: inputs.compat_json.clone(),
        };
    }

    BackendSelection {
        kind: BackendKind::Vendored,
        reason: format!("vendored backend selected: {}", inputs.compat_message),
        compatibility: inputs.compat_json.clone(),
    }
}

/// Where a discovered mux socket path came from. Variants are listed in
/// ranking order: the first source that yields a usable socket wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MuxSocketSource {
    /// `[vendored].mux_socket_path` in `ft.toml`.
    ExplicitConfig,
    /// `WEZTERM_UNIX_SOCKET` in the environment.
    Environment,
    /// The `default-<class>` (or `x11-*`/`wayland-*`) symlink a running
    /// FrankenTerm GUI publishes in the runtime directory.
    GuiPublished,
    /// A live `frankenterm-gui-sock-<pid>` socket found by scanning the
    /// runtime directory because the published symlink was missing or stale.
    GuiInstance,
    /// The first `unix_domains` entry of the vendored WezTerm configuration.
    ConfigUnixDomain,
    /// The headless mux-server default (`<runtime dir>/sock`).
    DefaultUnixDomain,
}

impl MuxSocketSource {
    /// Stable snake_case label used in diagnostics and JSON.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExplicitConfig => "explicit_config",
            Self::Environment => "environment",
            Self::GuiPublished => "gui_published",
            Self::GuiInstance => "gui_instance",
            Self::ConfigUnixDomain => "config_unix_domain",
            Self::DefaultUnixDomain => "default_unix_domain",
        }
    }

    /// Every source, in ranking order (what `ft doctor` reports as checked).
    pub const ALL: [Self; 6] = [
        Self::ExplicitConfig,
        Self::Environment,
        Self::GuiPublished,
        Self::GuiInstance,
        Self::ConfigUnixDomain,
        Self::DefaultUnixDomain,
    ];
}

impl std::fmt::Display for MuxSocketSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A mux socket path together with the source that produced it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredMuxSocket {
    /// Filesystem path of the listening socket.
    pub path: std::path::PathBuf,
    /// Which discovery source produced `path`.
    pub source: MuxSocketSource,
}

/// Candidate socket paths per source, already filtered for usability
/// (a socket exists at the path; GUI candidates additionally accept a
/// connection). Pure input to [`rank_mux_socket_candidates`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MuxSocketCandidates {
    /// Usable `[vendored].mux_socket_path`.
    pub explicit_config: Option<std::path::PathBuf>,
    /// Usable `WEZTERM_UNIX_SOCKET`.
    pub environment: Option<std::path::PathBuf>,
    /// Live socket behind the GUI's published symlink.
    pub gui_published: Option<std::path::PathBuf>,
    /// Live per-process GUI sockets, oldest instance first.
    pub gui_instances: Vec<std::path::PathBuf>,
    /// Existing socket of the first configured unix domain.
    pub config_unix_domain: Option<std::path::PathBuf>,
    /// Existing socket at the default unix-domain path.
    pub default_unix_domain: Option<std::path::PathBuf>,
}

/// Pick the highest-ranked candidate. Pure: no filesystem or environment.
#[must_use]
pub fn rank_mux_socket_candidates(candidates: &MuxSocketCandidates) -> Option<DiscoveredMuxSocket> {
    let pick = |path: &Option<std::path::PathBuf>, source: MuxSocketSource| {
        path.as_ref().map(|path| DiscoveredMuxSocket {
            path: path.clone(),
            source,
        })
    };
    pick(&candidates.explicit_config, MuxSocketSource::ExplicitConfig)
        .or_else(|| pick(&candidates.environment, MuxSocketSource::Environment))
        .or_else(|| pick(&candidates.gui_published, MuxSocketSource::GuiPublished))
        .or_else(|| {
            candidates
                .gui_instances
                .first()
                .map(|path| DiscoveredMuxSocket {
                    path: path.clone(),
                    source: MuxSocketSource::GuiInstance,
                })
        })
        .or_else(|| {
            pick(
                &candidates.config_unix_domain,
                MuxSocketSource::ConfigUnixDomain,
            )
        })
        .or_else(|| {
            pick(
                &candidates.default_unix_domain,
                MuxSocketSource::DefaultUnixDomain,
            )
        })
}

/// Discover the mux socket to dial, reporting which source produced it.
///
/// Resolution order (see [`MuxSocketSource`]):
/// 1. `[vendored].mux_socket_path` (if set, non-empty, and a socket)
/// 2. `WEZTERM_UNIX_SOCKET` (if set, non-empty, and a socket)
/// 3. *(vendored feature, unix)* the socket a running FrankenTerm GUI
///    published for the default window class, when it accepts connections
/// 4. *(vendored feature, unix)* any live `frankenterm-gui-sock-<pid>` in the
///    runtime directory, oldest instance first
/// 5. *(vendored feature, unix)* the first configured unix domain
/// 6. *(vendored feature, unix)* the default unix domain (`<runtime dir>/sock`)
///
/// Steps 3 and 4 are what let `ft` find FrankenTerm.app without an external
/// `wezterm` binary: the GUI advertises its mux through the naming contract
/// in `config::gui_socket`, and this is the consumer side of that contract.
#[must_use]
pub fn discover_mux_socket_ranked(config_socket_path: Option<&str>) -> Option<DiscoveredMuxSocket> {
    let candidates = gather_mux_socket_candidates(config_socket_path);
    let chosen = rank_mux_socket_candidates(&candidates);
    tracing::debug!(
        explicit_config = ?candidates.explicit_config,
        environment = ?candidates.environment,
        gui_published = ?candidates.gui_published,
        gui_instances = ?candidates.gui_instances,
        config_unix_domain = ?candidates.config_unix_domain,
        default_unix_domain = ?candidates.default_unix_domain,
        chosen_source = ?chosen.as_ref().map(|socket| socket.source),
        chosen_path = ?chosen.as_ref().map(|socket| &socket.path),
        "mux socket discovery: usable candidates by source"
    );
    chosen
}

/// Discover the mux socket path using all available sources.
///
/// Path-only convenience over [`discover_mux_socket_ranked`]; callers that
/// need to report *why* a socket was chosen should use the ranked form.
#[must_use]
pub fn discover_mux_socket(config_socket_path: Option<&str>) -> Option<std::path::PathBuf> {
    discover_mux_socket_ranked(config_socket_path).map(|socket| socket.path)
}

fn gather_mux_socket_candidates(config_socket_path: Option<&str>) -> MuxSocketCandidates {
    use std::path::{Path, PathBuf};

    let usable_path = |raw: &str| {
        let trimmed = raw.trim();
        (!trimmed.is_empty() && mux_socket_path_is_usable(Path::new(trimmed)))
            .then(|| PathBuf::from(trimmed))
    };

    let candidates = MuxSocketCandidates {
        explicit_config: config_socket_path.and_then(usable_path),
        environment: std::env::var("WEZTERM_UNIX_SOCKET")
            .ok()
            .as_deref()
            .and_then(usable_path),
        ..MuxSocketCandidates::default()
    };

    #[cfg(all(feature = "vendored", unix))]
    let candidates = {
        let mut candidates = candidates;
        let (published, instances) = gui_socket_candidates_in(
            ::config::RUNTIME_DIR.as_path(),
            ::config::gui_socket::DEFAULT_WINDOW_CLASS,
        );
        candidates.gui_published = published;
        candidates.gui_instances = instances;
        candidates.config_unix_domain = crate::vendored::configured_unix_domain_socket()
            .filter(|path| mux_socket_path_is_usable(path));
        candidates.default_unix_domain = crate::vendored::default_unix_domain_socket()
            .filter(|path| mux_socket_path_is_usable(path));
        candidates
    };

    candidates
}

/// Find live FrankenTerm GUI sockets under `runtime_dir`.
///
/// Returns the socket behind the published `class_name` symlink (only when it
/// resolves to a listening socket) and every live per-process GUI socket,
/// oldest instance first. A socket whose owner has exited (connect refused)
/// is never advertised, even if its file lingers.
///
/// Needs the vendored `config` crate for the socket naming contract, so it
/// exists only in `vendored` builds (the same builds that can dial the socket).
#[cfg(all(feature = "vendored", unix))]
#[must_use]
pub fn gui_socket_candidates_in(
    runtime_dir: &std::path::Path,
    class_name: &str,
) -> (Option<std::path::PathBuf>, Vec<std::path::PathBuf>) {
    let published = ::config::gui_socket::resolve_published_gui_sock_in(runtime_dir, class_name)
        .ok()
        .filter(|path| mux_socket_path_is_usable(path) && unix_socket_accepts_connections(path));

    let mut instances: Vec<(std::time::SystemTime, std::path::PathBuf)> =
        ::config::gui_socket::list_gui_socket_entries(runtime_dir)
            .into_iter()
            .filter(|(_, path)| unix_socket_accepts_connections(path))
            .map(|(_, path)| {
                let born = std::fs::symlink_metadata(&path)
                    .ok()
                    .and_then(|meta| meta.created().or_else(|_| meta.modified()).ok())
                    .unwrap_or(std::time::UNIX_EPOCH);
                (born, path)
            })
            .collect();
    instances.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    (
        published,
        instances.into_iter().map(|(_, path)| path).collect(),
    )
}

/// True when a unix socket at `path` currently accepts connections.
///
/// A refused or missing socket means its owner is gone; the connection is
/// dropped immediately, which the mux listener treats as an idle client.
#[cfg(all(feature = "vendored", unix))]
fn unix_socket_accepts_connections(path: &std::path::Path) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_ok()
}

fn mux_socket_path_is_usable(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;

        std::fs::metadata(path)
            .map(|metadata| metadata.file_type().is_socket())
            .unwrap_or(false)
    }

    // A Windows AF_UNIX socket is a reparse point (IO_REPARSE_TAG_AF_UNIX)
    // that is not a name surrogate, so not a link; a regular file has no
    // reparse point. `metadata` cannot open the socket, so do not follow.
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        std::fs::symlink_metadata(path).is_ok_and(|metadata| {
            !metadata.is_dir()
                && !metadata.file_type().is_symlink()
                && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        })
    }

    #[cfg(not(any(unix, windows)))]
    {
        path.exists()
    }
}

#[cfg(feature = "vendored")]
fn compatibility_inputs_for_backend_selection(
    report: &crate::vendored::VendoredCompatibilityReport,
) -> (bool, String, Option<serde_json::Value>) {
    // GH #78: the compatibility report no longer gates the vendored backend
    // on an external `wezterm` binary, so the historical
    // "explicit mux_socket_path overrides missing local CLI" special case is
    // gone — the report's own `allow_vendored` is authoritative and the
    // connect-time codec handshake enforces real compatibility.
    let json = serde_json::to_value(report).ok();
    (report.allow_vendored, report.message.clone(), json)
}

/// A stock WezTerm release identifies itself as `YYYYMMDD-HHMMSS-<commit>`
/// (e.g. `20240203-110809-5046fc22`); FrankenTerm peers report
/// `FrankenTerm <version> (...)` or `frankenterm-mux-server <version> (...)`.
#[must_use]
pub fn is_stock_wezterm_version(version: &str) -> bool {
    let mut parts = version.trim().splitn(3, '-');
    let digits = |part: Option<&str>, len: usize| {
        part.is_some_and(|part| part.len() == len && part.bytes().all(|b| b.is_ascii_digit()))
    };
    digits(parts.next(), 8)
        && digits(parts.next(), 6)
        && parts.next().is_some_and(|commit| {
            (7..=40).contains(&commit.len()) && commit.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

/// Build a `UnifiedClient` by probing the runtime environment.
///
/// An explicit in-process CLI override selects that fixture before any host
/// discovery. Without an override, selection follows the ordinary rules:
///
/// 1. Check if the `vendored` feature is enabled (compile time).
/// 2. Run vendored compatibility checks (when feature available).
/// 3. Attempt mux socket discovery (config → env → canonical defaults).
/// 4. If all pass, use vendored backend; else fall back to CLI.
pub fn build_unified_client(config: &crate::config::Config) -> UnifiedClient {
    let cli_override_active = wezterm_cli_override_slot()
        .lock()
        .unwrap_or_else(record_poison_and_recover)
        .is_some();
    build_unified_client_with_cli_override(config, cli_override_active)
}

fn build_unified_client_with_cli_override(
    config: &crate::config::Config,
    cli_override_active: bool,
) -> UnifiedClient {
    if cli_override_active {
        return UnifiedClient::from_handle(
            Arc::new(WeztermClient::new().with_timeout(config.cli.timeout_seconds)),
            BackendSelection {
                kind: BackendKind::Cli,
                reason: "explicit in-process CLI override".to_string(),
                compatibility: None,
            },
        );
    }
    let vendored_enabled = cfg!(feature = "vendored");
    // Socket discovery: one ranked resolver covers the explicit config path,
    // the environment, the socket a running FrankenTerm GUI publishes, and the
    // headless mux-server defaults (GH #48, ft-xxfwy.5). The discovered path
    // is handed to the direct client below so selection and dialing agree.
    let discovered_socket = discover_mux_socket_ranked(config.vendored.mux_socket_path.as_deref());
    let socket_found = discovered_socket.is_some();

    // Build compatibility inputs depending on feature availability.
    let (allow_vendored, compat_message, compat_json) = if vendored_enabled {
        #[cfg(feature = "vendored")]
        {
            let local_version = crate::vendored::read_local_wezterm_version();
            let report = crate::vendored::compatibility_report(local_version.as_ref());
            compatibility_inputs_for_backend_selection(&report)
        }
        #[cfg(not(feature = "vendored"))]
        {
            (false, "vendored module unavailable".to_string(), None)
        }
    } else {
        (false, "vendored feature not enabled".to_string(), None)
    };

    let inputs = BackendSelectionInputs {
        vendored_feature_enabled: vendored_enabled,
        allow_vendored,
        compat_message,
        compat_json,
        socket_discovered: socket_found,
    };

    let selection = evaluate_backend_selection(&inputs);

    tracing::info!(
        backend = %selection.kind,
        reason = %selection.reason,
        "UnifiedClient backend selection"
    );

    if config.vendored.sharding.enabled && config.vendored.sharding.socket_paths.len() >= 2 {
        let mut shard_handles = Vec::with_capacity(config.vendored.sharding.socket_paths.len());
        for socket_path in &config.vendored.sharding.socket_paths {
            let client = WeztermClient::with_socket(socket_path.clone())
                .with_timeout(config.cli.timeout_seconds);
            #[cfg(all(feature = "vendored", unix))]
            let client = if selection.kind == BackendKind::Vendored {
                let mut mux = crate::vendored::DirectMuxClientConfig::from_wa_config(config);
                mux.socket_path = Some(std::path::PathBuf::from(socket_path));
                let pool = crate::pool::PoolConfig {
                    max_size: config.vendored.mux_pool.max_connections.max(1),
                    idle_timeout: std::time::Duration::from_secs(
                        config.vendored.mux_pool.idle_timeout_seconds,
                    ),
                    acquire_timeout: std::time::Duration::from_secs(
                        config.vendored.mux_pool.acquire_timeout_seconds.max(1),
                    ),
                };
                let pool = crate::vendored::MuxPoolConfig {
                    pool,
                    mux,
                    recovery: crate::vendored::MuxRecoveryConfig::default(),
                    pipeline_depth: config.vendored.mux_pool.pipeline_depth.max(1),
                    pipeline_timeout: std::time::Duration::from_millis(
                        config.vendored.mux_pool.pipeline_timeout_ms.max(1),
                    ),
                };
                let pool = Arc::new(crate::vendored::MuxPool::new(pool));
                client.with_mux_pool(pool)
            } else {
                client
            };

            shard_handles.push(Arc::new(client) as WeztermHandle);
        }

        match crate::sharding::ShardedWeztermClient::from_handles(
            config.vendored.sharding.assignment.clone(),
            shard_handles,
        ) {
            Ok(sharded) => {
                let mut shard_selection = selection.clone();
                shard_selection.reason = format!(
                    "{}; sharding enabled with {} sockets",
                    shard_selection.reason,
                    config.vendored.sharding.socket_paths.len()
                );
                let inner: WeztermHandle = Arc::new(sharded);
                return UnifiedClient {
                    inner,
                    selection: shard_selection,
                    mux_socket: discovered_socket,
                };
            }
            Err(_err) => {
                tracing::warn!(
                    failure_class = "invalid_sharding_configuration",
                    "Failed to construct sharded WezTerm client; falling back to single backend"
                );
            }
        }
    }

    let client = match config.vendored.mux_socket_path.as_deref() {
        Some(path) if !path.trim().is_empty() => WeztermClient::with_socket(path.to_string()),
        _ => WeztermClient::new(),
    }
    .with_timeout(config.cli.timeout_seconds);

    #[cfg(all(feature = "vendored", unix))]
    let client = if selection.kind == BackendKind::Vendored {
        let mut mux = crate::vendored::DirectMuxClientConfig::from_wa_config(config);
        if mux.socket_path.is_none() {
            // Dial the socket discovery actually found (typically the running
            // GUI's) instead of letting the direct client fall back to the
            // headless-server default and miss the app entirely.
            mux.socket_path = discovered_socket.as_ref().map(|socket| socket.path.clone());
        }
        let pool = crate::pool::PoolConfig {
            max_size: config.vendored.mux_pool.max_connections.max(1),
            idle_timeout: std::time::Duration::from_secs(
                config.vendored.mux_pool.idle_timeout_seconds,
            ),
            acquire_timeout: std::time::Duration::from_secs(
                config.vendored.mux_pool.acquire_timeout_seconds.max(1),
            ),
        };
        let pool = crate::vendored::MuxPoolConfig {
            pool,
            mux,
            recovery: crate::vendored::MuxRecoveryConfig::default(),
            pipeline_depth: config.vendored.mux_pool.pipeline_depth.max(1),
            pipeline_timeout: std::time::Duration::from_millis(
                config.vendored.mux_pool.pipeline_timeout_ms.max(1),
            ),
        };
        let pool = Arc::new(crate::vendored::MuxPool::new(pool));
        client.with_mux_pool(pool)
    } else {
        client
    };

    let inner: WeztermHandle = Arc::new(client);

    UnifiedClient {
        inner,
        selection,
        mux_socket: discovered_socket,
    }
}

impl WeztermInterface for UnifiedClient {
    fn backend_selection(&self) -> Option<&BackendSelection> {
        Some(self.selection())
    }

    fn list_panes(&self) -> WeztermFuture<'_, Vec<PaneInfo>> {
        self.inner.list_panes()
    }

    fn get_pane(&self, pane_id: u64) -> WeztermFuture<'_, PaneInfo> {
        self.inner.get_pane(pane_id)
    }

    fn get_text(&self, pane_id: u64, escapes: bool) -> WeztermFuture<'_, String> {
        self.inner.get_text(pane_id, escapes)
    }

    fn get_semantic_zones(&self, pane_id: u64) -> WeztermFuture<'_, MuxSemanticSnapshot> {
        self.inner.get_semantic_zones(pane_id)
    }

    fn send_text(&self, pane_id: u64, text: &str) -> WeztermFuture<'_, ()> {
        self.inner.send_text(pane_id, text)
    }

    fn send_text_no_paste(&self, pane_id: u64, text: &str) -> WeztermFuture<'_, ()> {
        self.inner.send_text_no_paste(pane_id, text)
    }

    fn send_text_with_options(
        &self,
        pane_id: u64,
        text: &str,
        no_paste: bool,
        no_newline: bool,
    ) -> WeztermFuture<'_, ()> {
        self.inner
            .send_text_with_options(pane_id, text, no_paste, no_newline)
    }

    fn send_control(&self, pane_id: u64, control_char: &str) -> WeztermFuture<'_, ()> {
        self.inner.send_control(pane_id, control_char)
    }

    fn send_ctrl_c(&self, pane_id: u64) -> WeztermFuture<'_, ()> {
        self.inner.send_ctrl_c(pane_id)
    }

    fn send_ctrl_d(&self, pane_id: u64) -> WeztermFuture<'_, ()> {
        self.inner.send_ctrl_d(pane_id)
    }

    fn spawn(&self, cwd: Option<&str>, domain_name: Option<&str>) -> WeztermFuture<'_, u64> {
        self.inner.spawn(cwd, domain_name)
    }

    fn spawn_targeted(
        &self,
        cwd: Option<&str>,
        domain_name: Option<&str>,
        target: SpawnTarget,
    ) -> WeztermFuture<'_, u64> {
        self.inner.spawn_targeted(cwd, domain_name, target)
    }

    fn split_pane(
        &self,
        pane_id: u64,
        direction: SplitDirection,
        cwd: Option<&str>,
        percent: Option<u8>,
    ) -> WeztermFuture<'_, u64> {
        self.inner.split_pane(pane_id, direction, cwd, percent)
    }

    fn activate_pane(&self, pane_id: u64) -> WeztermFuture<'_, ()> {
        self.inner.activate_pane(pane_id)
    }

    fn get_pane_direction(
        &self,
        pane_id: u64,
        direction: MoveDirection,
    ) -> WeztermFuture<'_, Option<u64>> {
        self.inner.get_pane_direction(pane_id, direction)
    }

    fn kill_pane(&self, pane_id: u64) -> WeztermFuture<'_, ()> {
        self.inner.kill_pane(pane_id)
    }

    fn zoom_pane(&self, pane_id: u64, zoom: bool) -> WeztermFuture<'_, ()> {
        self.inner.zoom_pane(pane_id, zoom)
    }

    fn circuit_status(&self) -> CircuitBreakerStatus {
        self.inner.circuit_status()
    }

    fn watchdog_warnings(&self) -> WeztermFuture<'_, Vec<String>> {
        self.inner.watchdog_warnings()
    }

    fn pane_tiered_scrollback_summary(
        &self,
        pane_id: u64,
    ) -> WeztermFuture<'_, PaneTieredScrollbackSummary> {
        self.inner.pane_tiered_scrollback_summary(pane_id)
    }

    // --- ft-xbnl0.2.3: Cx-first overrides for UnifiedClient ---
    //
    // Same rationale as the Arc<dyn WeztermInterface> overrides in
    // tick 30. Without explicit _with_cx overrides here, calls would
    // fall through to the trait default which calls non-cx via
    // `self.list_panes()` etc. — losing cx at the UnifiedClient hop.
    // Forward cx through `self.inner._with_cx(cx, ...)` so the
    // underlying Arc<dyn WeztermInterface> (which now also forwards
    // correctly per tick 30) reaches the concrete WeztermClient
    // Cx-first override.

    fn list_panes_with_cx<'a>(&'a self, cx: &'a crate::cx::Cx) -> WeztermFuture<'a, Vec<PaneInfo>> {
        self.inner.list_panes_with_cx(cx)
    }

    fn discover_panes_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
    ) -> WeztermFuture<'a, Vec<PaneDiscoveryObservation>> {
        self.inner.discover_panes_with_cx(cx)
    }

    fn annotate_pane_domains_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        panes: &'a mut [PaneInfo],
    ) -> WeztermFuture<'a, ()> {
        self.inner.annotate_pane_domains_with_cx(cx, panes)
    }

    fn get_pane_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, PaneInfo> {
        self.inner.get_pane_with_cx(cx, pane_id)
    }

    fn pane_native_identity_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, Option<MuxPaneIdentity>> {
        self.inner.pane_native_identity_with_cx(cx, pane_id)
    }

    fn get_text_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        escapes: bool,
    ) -> WeztermFuture<'a, String> {
        self.inner.get_text_with_cx(cx, pane_id, escapes)
    }

    fn get_text_tail_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        escapes: bool,
        tail: Option<usize>,
    ) -> WeztermFuture<'a, MuxPaneText> {
        self.inner.get_text_tail_with_cx(cx, pane_id, escapes, tail)
    }

    fn get_semantic_zones_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, MuxSemanticSnapshot> {
        self.inner.get_semantic_zones_with_cx(cx, pane_id)
    }

    fn send_text_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        text: &str,
    ) -> WeztermFuture<'a, ()> {
        self.inner.send_text_with_cx(cx, pane_id, text)
    }

    fn send_text_no_paste_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        text: &str,
    ) -> WeztermFuture<'a, ()> {
        self.inner.send_text_no_paste_with_cx(cx, pane_id, text)
    }

    fn send_text_with_options_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        text: &str,
        no_paste: bool,
        no_newline: bool,
    ) -> WeztermFuture<'a, ()> {
        self.inner
            .send_text_with_options_with_cx(cx, pane_id, text, no_paste, no_newline)
    }

    fn send_control_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        control_char: &str,
    ) -> WeztermFuture<'a, ()> {
        self.inner.send_control_with_cx(cx, pane_id, control_char)
    }

    fn send_ctrl_c_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, ()> {
        self.inner.send_ctrl_c_with_cx(cx, pane_id)
    }

    fn send_ctrl_d_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, ()> {
        self.inner.send_ctrl_d_with_cx(cx, pane_id)
    }

    fn get_pane_direction_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        direction: MoveDirection,
    ) -> WeztermFuture<'a, Option<u64>> {
        self.inner
            .get_pane_direction_with_cx(cx, pane_id, direction)
    }

    fn activate_pane_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, ()> {
        self.inner.activate_pane_with_cx(cx, pane_id)
    }

    fn kill_pane_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, ()> {
        self.inner.kill_pane_with_cx(cx, pane_id)
    }

    fn zoom_pane_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        zoom: bool,
    ) -> WeztermFuture<'a, ()> {
        self.inner.zoom_pane_with_cx(cx, pane_id, zoom)
    }

    fn spawn_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        cwd: Option<&'a str>,
        domain_name: Option<&'a str>,
    ) -> WeztermFuture<'a, u64> {
        self.inner.spawn_with_cx(cx, cwd, domain_name)
    }

    fn spawn_targeted_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        cwd: Option<&'a str>,
        domain_name: Option<&'a str>,
        target: SpawnTarget,
    ) -> WeztermFuture<'a, u64> {
        self.inner
            .spawn_targeted_with_cx(cx, cwd, domain_name, target)
    }

    fn split_pane_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        direction: SplitDirection,
        cwd: Option<&'a str>,
        percent: Option<u8>,
    ) -> WeztermFuture<'a, u64> {
        self.inner
            .split_pane_with_cx(cx, pane_id, direction, cwd, percent)
    }

    fn watchdog_warnings_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
    ) -> WeztermFuture<'a, Vec<String>> {
        self.inner.watchdog_warnings_with_cx(cx)
    }

    fn pane_tiered_scrollback_summary_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, PaneTieredScrollbackSummary> {
        self.inner
            .pane_tiered_scrollback_summary_with_cx(cx, pane_id)
    }

    fn pane_tiered_scrollback_summaries_bulk_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_ids: &'a [u64],
    ) -> WeztermFuture<'a, Option<Vec<PaneTieredScrollbackBatchEntry>>> {
        self.inner
            .pane_tiered_scrollback_summaries_bulk_with_cx(cx, pane_ids)
    }

    fn evict_warm_scrollback_bulk_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_ids: &'a [u64],
    ) -> WeztermFuture<'a, Option<Vec<PaneTieredScrollbackBatchEntry>>> {
        self.inner.evict_warm_scrollback_bulk_with_cx(cx, pane_ids)
    }
}

// ---------------------------------------------------------------------------
// MockWezterm: in-memory pane state for testing and simulation
// ---------------------------------------------------------------------------

/// In-memory mock of WezTerm for testing, simulation, and demo scenarios.
///
/// Maintains pane state (content, titles, dimensions) and supports
/// event injection (append output, resize, clear) without a running
/// WezTerm instance.
pub struct MockWezterm {
    panes: crate::runtime_async::RwLock<std::collections::HashMap<u64, MockPane>>,
    native_identities:
        crate::runtime_async::RwLock<std::collections::HashMap<u64, MuxPaneIdentity>>,
    next_pane_id: std::sync::atomic::AtomicU64,
    next_window_id: std::sync::atomic::AtomicU64,
    next_tab_id: std::sync::atomic::AtomicU64,
    watchdog_state: crate::runtime_async::RwLock<MockWatchdogState>,
    #[cfg(test)]
    tiered_scrollback_bulk_outcomes:
        Mutex<Option<std::collections::HashMap<u64, PaneTieredScrollbackBatchOutcome>>>,
    #[cfg(test)]
    tiered_scrollback_bulk_calls: AtomicU64,
    /// Post-eviction outcomes the mock mux reports; `None` = cannot evict.
    #[cfg(test)]
    warm_eviction_outcomes:
        Mutex<Option<std::collections::HashMap<u64, PaneTieredScrollbackBatchOutcome>>>,
    #[cfg(test)]
    tiered_scrollback_legacy_calls: AtomicU64,
    #[cfg(test)]
    tiered_scrollback_cancel_after_bulk_calls: AtomicU64,
    /// When set, pane listing fails like an unreachable backend.
    #[cfg(test)]
    list_panes_error: Mutex<Option<String>>,
    /// Explicit live semantic/cursor observations for workflow wait tests.
    #[cfg(test)]
    semantic_observations:
        Mutex<std::collections::HashMap<u64, (MuxSemanticSnapshot, Option<u32>)>>,
}

#[derive(Debug, Default)]
struct MockWatchdogState {
    warnings: Vec<String>,
    error: Option<String>,
}

/// State of a single mock pane.
#[derive(Debug, Clone)]
pub struct MockPane {
    pub pane_id: u64,
    pub window_id: u64,
    pub tab_id: u64,
    pub title: String,
    pub domain: String,
    pub cwd: String,
    pub is_active: bool,
    pub is_zoomed: bool,
    pub cols: u32,
    pub rows: u32,
    /// Accumulated text content (scrollback).
    pub content: String,
}

impl MockPane {
    fn to_pane_info(&self) -> PaneInfo {
        PaneInfo {
            pane_id: self.pane_id,
            window_id: self.window_id,
            tab_id: self.tab_id,
            domain_id: None,
            domain_name: Some(self.domain.clone()),
            workspace: None,
            size: None,
            rows: Some(self.rows),
            cols: Some(self.cols),
            title: Some(self.title.clone()),
            cwd: Some(self.cwd.clone()),
            tty_name: None,
            cursor_x: None,
            cursor_y: None,
            cursor_visibility: None,
            left_col: None,
            top_row: None,
            is_active: self.is_active,
            is_zoomed: self.is_zoomed,
            extra: std::collections::HashMap::new(),
        }
    }
}

/// Injection events for the mock.
#[derive(Debug, Clone)]
pub enum MockEvent {
    /// Append text to a pane's content buffer.
    AppendOutput(String),
    /// Clear a pane's content buffer.
    ClearScreen,
    /// Resize a pane.
    Resize(u32, u32),
    /// Set a pane's title.
    SetTitle(String),
}

fn mark_mock_id_seen(counter: &AtomicU64, id: u64) {
    let _ = counter.fetch_max(id.saturating_add(1), Ordering::SeqCst);
}

fn ensure_mock_id_available(counter: &AtomicU64, label: &str) -> crate::Result<()> {
    let current = counter.load(Ordering::SeqCst);
    if current == u64::MAX {
        return Err(crate::Error::Wezterm(WeztermError::CommandFailed(format!(
            "mock {label} id space exhausted at {current}"
        ))));
    }
    Ok(())
}

fn allocate_mock_id(counter: &AtomicU64, label: &str) -> crate::Result<u64> {
    let mut current = counter.load(Ordering::SeqCst);
    loop {
        let next = current.checked_add(1).ok_or_else(|| {
            crate::Error::Wezterm(WeztermError::CommandFailed(format!(
                "mock {label} id space exhausted at {current}"
            )))
        })?;
        match counter.compare_exchange_weak(current, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return Ok(current),
            Err(observed) => current = observed,
        }
    }
}

fn activate_mock_pane(
    panes: &mut std::collections::HashMap<u64, MockPane>,
    pane_id: u64,
) -> crate::Result<()> {
    let tab_id = panes
        .get(&pane_id)
        .ok_or(crate::Error::Wezterm(WeztermError::PaneNotFound(pane_id)))?
        .tab_id;
    for pane in panes.values_mut().filter(|pane| pane.tab_id == tab_id) {
        pane.is_active = pane.pane_id == pane_id;
    }
    Ok(())
}

fn mock_lock_error(
    _cx: &crate::cx::Cx,
    operation: &'static str,
    error: crate::runtime_async::LockAcquireError,
) -> crate::Error {
    use crate::error::RuntimeOperationSource;
    use crate::runtime_async::LockAcquireError;

    let source = match error {
        LockAcquireError::Cancelled => {
            RuntimeOperationSource::Cancelled("mock_lock_cancelled".to_string())
        }
        LockAcquireError::DeadlineExceeded => RuntimeOperationSource::DeadlineExceeded,
        LockAcquireError::PollQuotaExhausted => RuntimeOperationSource::PollQuotaExhausted,
        LockAcquireError::CostBudgetExhausted => RuntimeOperationSource::CostBudgetExhausted,
        LockAcquireError::ContextFailure => RuntimeOperationSource::ContextFailure,
        LockAcquireError::TimedOut { .. } => RuntimeOperationSource::LockTimedOut,
        LockAcquireError::Poisoned => RuntimeOperationSource::LockPoisoned,
        LockAcquireError::PolledAfterCompletion => RuntimeOperationSource::PolledAfterCompletion,
    };
    crate::Error::RuntimeOperation { operation, source }
}

fn mock_checkpoint(cx: &crate::cx::Cx, operation: &'static str) -> crate::Result<()> {
    cx.checkpoint()
        .map_err(|_| wezterm_cx_error(cx, operation, "capability checkpoint failed"))
}

impl MockWezterm {
    /// Create a new MockWezterm with no panes.
    #[must_use]
    pub fn new() -> Self {
        Self {
            panes: crate::runtime_async::RwLock::new(std::collections::HashMap::new()),
            native_identities: crate::runtime_async::RwLock::new(std::collections::HashMap::new()),
            next_pane_id: std::sync::atomic::AtomicU64::new(0),
            next_window_id: std::sync::atomic::AtomicU64::new(0),
            next_tab_id: std::sync::atomic::AtomicU64::new(0),
            watchdog_state: crate::runtime_async::RwLock::new(MockWatchdogState::default()),
            #[cfg(test)]
            tiered_scrollback_bulk_outcomes: Mutex::new(None),
            #[cfg(test)]
            tiered_scrollback_bulk_calls: AtomicU64::new(0),
            #[cfg(test)]
            warm_eviction_outcomes: Mutex::new(None),
            #[cfg(test)]
            tiered_scrollback_legacy_calls: AtomicU64::new(0),
            #[cfg(test)]
            tiered_scrollback_cancel_after_bulk_calls: AtomicU64::new(0),
            #[cfg(test)]
            list_panes_error: Mutex::new(None),
            #[cfg(test)]
            semantic_observations: Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Make pane listing fail (or succeed again) like an unreachable backend.
    #[cfg(test)]
    pub fn set_list_panes_error(&self, error: Option<String>) {
        *self
            .list_panes_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = error;
    }

    /// Supply or remove semantic/cursor evidence without changing the default
    /// unsupported mock behavior. Native registration changes clear evidence.
    #[cfg(test)]
    pub(crate) fn set_semantic_observation_for_test(
        &self,
        pane_id: u64,
        observation: Option<(MuxSemanticSnapshot, Option<u32>)>,
    ) {
        let mut observations = self
            .semantic_observations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(observation) = observation {
            observations.insert(pane_id, observation);
        } else {
            observations.remove(&pane_id);
        }
    }

    #[cfg(test)]
    fn injected_list_panes_error(&self) -> crate::Result<()> {
        match self
            .list_panes_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            Some(error) => Err(WeztermError::CommandFailed(error).into()),
            None => Ok(()),
        }
    }

    #[cfg(not(test))]
    #[allow(clippy::unused_self, clippy::unnecessary_wraps)]
    fn injected_list_panes_error(&self) -> crate::Result<()> {
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn configure_tiered_scrollback_bulk_for_test(
        &self,
        outcomes: Option<std::collections::HashMap<u64, PaneTieredScrollbackBatchOutcome>>,
    ) {
        *self
            .tiered_scrollback_bulk_outcomes
            .lock()
            .unwrap_or_else(record_poison_and_recover) = outcomes;
        self.tiered_scrollback_bulk_calls
            .store(0, Ordering::Relaxed);
        self.tiered_scrollback_legacy_calls
            .store(0, Ordering::Relaxed);
        self.tiered_scrollback_cancel_after_bulk_calls
            .store(0, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn configure_warm_eviction_for_test(
        &self,
        outcomes: Option<std::collections::HashMap<u64, PaneTieredScrollbackBatchOutcome>>,
    ) {
        *self
            .warm_eviction_outcomes
            .lock()
            .unwrap_or_else(record_poison_and_recover) = outcomes;
    }

    #[cfg(test)]
    pub(crate) fn cancel_after_tiered_scrollback_bulk_calls_for_test(&self, calls: u64) {
        self.tiered_scrollback_cancel_after_bulk_calls
            .store(calls, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn tiered_scrollback_call_counts_for_test(&self) -> (u64, u64) {
        (
            self.tiered_scrollback_bulk_calls.load(Ordering::Relaxed),
            self.tiered_scrollback_legacy_calls.load(Ordering::Relaxed),
        )
    }

    /// Configure the native identity exposed for an existing mock pane.
    ///
    /// Panes have no native identity until one is supplied. Removing a pane
    /// clears its identity so a reused numeric ID cannot inherit it. Both
    /// lock acquisitions and the mutation checkpoint use the caller's Cx.
    pub async fn set_pane_native_identity_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        identity: Option<MuxPaneIdentity>,
    ) -> Result<()> {
        if identity.is_some_and(|identity| !identity.is_valid()) {
            return Err(WeztermError::CommandFailed(
                "native pane identity contains a nil component".to_string(),
            )
            .into());
        }
        let panes = self
            .panes
            .read_with_cx(cx)
            .await
            .map_err(|error| mock_lock_error(cx, "mock set pane identity", error))?;
        if !panes.contains_key(&pane_id) {
            return Err(WeztermError::PaneNotFound(pane_id).into());
        }
        let mut identities = self
            .native_identities
            .write_with_cx(cx)
            .await
            .map_err(|error| mock_lock_error(cx, "mock set pane identity", error))?;
        mock_checkpoint(cx, "mock set pane identity")?;
        #[cfg(test)]
        if identities.get(&pane_id).copied() != identity {
            self.set_semantic_observation_for_test(pane_id, None);
        }
        if let Some(identity) = identity {
            identities.insert(pane_id, identity);
        } else {
            identities.remove(&pane_id);
        }
        Ok(())
    }

    /// Add a pre-configured pane.
    pub async fn add_pane(&self, pane: MockPane) {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.add_pane_with_cx(&cx, pane)
            .await
            .expect("mock pane insertion failed");
    }

    /// ft-xbnl0.2.3 Cx-first sibling of [`MockWezterm::add_pane`]
    /// (tick 203).
    ///
    /// Routes the panes RwLock write-lock acquire through
    /// `write_with_cx(cx)` so a caller-cancelled cx interrupts the
    /// lock wait. Used by `Scenario::setup_with_cx` for the
    /// simulation-harness setup loop.
    pub async fn add_pane_with_cx(&self, cx: &crate::cx::Cx, pane: MockPane) -> crate::Result<()> {
        self.add_panes_with_cx(cx, vec![pane]).await
    }

    /// Atomically add a validated batch of panes under one write-lock acquire.
    ///
    /// Duplicate pane IDs, collisions with existing panes, and more than one
    /// active pane in the same tab are rejected before any mutation. Each tab
    /// independently owns one active-pane marker; selected-tab authority is a
    /// separate mux concern. ID allocation counters advance only after every
    /// pane has been inserted, so cancellation or validation failure leaves
    /// the mock unchanged.
    ///
    /// # Errors
    ///
    /// Returns a typed cancellation/backend error if the write lock cannot be
    /// acquired, or a validation error if committing the batch would violate a
    /// mock-pane invariant.
    pub async fn add_panes_with_cx(
        &self,
        cx: &crate::cx::Cx,
        new_panes: Vec<MockPane>,
    ) -> crate::Result<()> {
        mock_checkpoint(cx, "mock add panes")?;

        let mut batch_ids = std::collections::HashSet::with_capacity(new_panes.len());
        let mut batch_active_tabs = std::collections::HashSet::new();
        for pane in &new_panes {
            if !batch_ids.insert(pane.pane_id) {
                return Err(crate::Error::runtime_backend(
                    "mock add panes",
                    format!("duplicate pane id {} in batch", pane.pane_id),
                ));
            }
            if pane.is_active && !batch_active_tabs.insert(pane.tab_id) {
                return Err(crate::Error::runtime_backend(
                    "mock add panes",
                    format!(
                        "batch contains multiple active panes in tab {}",
                        pane.tab_id
                    ),
                ));
            }
        }

        let mut panes = self
            .panes
            .write_with_cx(cx)
            .await
            .map_err(|error| mock_lock_error(cx, "mock add panes", error))?;
        mock_checkpoint(cx, "mock add panes")?;

        if let Some(collision) = new_panes
            .iter()
            .find(|pane| panes.contains_key(&pane.pane_id))
        {
            return Err(crate::Error::runtime_backend(
                "mock add panes",
                format!("pane id {} already exists", collision.pane_id),
            ));
        }
        let existing_active_tabs = panes
            .values()
            .filter(|pane| pane.is_active)
            .map(|pane| pane.tab_id)
            .collect::<std::collections::HashSet<_>>();
        if let Some(conflicting_tab_id) = batch_active_tabs
            .iter()
            .find(|tab_id| existing_active_tabs.contains(tab_id))
        {
            return Err(crate::Error::runtime_backend(
                "mock add panes",
                format!(
                    "combined mock state would contain multiple active panes in tab {conflicting_tab_id}"
                ),
            ));
        }

        for pane in new_panes {
            let id = pane.pane_id;
            let window_id = pane.window_id;
            let tab_id = pane.tab_id;
            panes.insert(id, pane);
            mark_mock_id_seen(&self.next_pane_id, id);
            mark_mock_id_seen(&self.next_window_id, window_id);
            mark_mock_id_seen(&self.next_tab_id, tab_id);
        }
        Ok(())
    }

    /// Create a simple mock pane with defaults.
    pub async fn add_default_pane(&self, pane_id: u64) -> MockPane {
        // ft-7xbaz: ergonomic wrapper around `add_default_pane_with_cx`.
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.add_default_pane_with_cx(&cx, pane_id)
            .await
            .expect("mock default pane insertion failed")
    }

    /// ft-7xbaz Cx-first sibling of [`Self::add_default_pane`].
    pub async fn add_default_pane_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
    ) -> crate::Result<MockPane> {
        let pane = MockPane {
            pane_id,
            window_id: 0,
            tab_id: 0,
            title: format!("pane-{pane_id}"),
            domain: "local".to_string(),
            cwd: "/home/user".to_string(),
            is_active: pane_id == 0,
            is_zoomed: false,
            cols: 80,
            rows: 24,
            content: String::new(),
        };
        self.add_pane_with_cx(cx, pane.clone()).await?;
        Ok(pane)
    }

    /// Inject an event into a specific pane.
    pub async fn inject(&self, pane_id: u64, event: MockEvent) -> crate::Result<()> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.inject_with_cx(&cx, pane_id, event).await
    }

    /// ft-xbnl0.2.3 Cx-first sibling of [`MockWezterm::inject`].
    ///
    /// Threads the caller's cx through the panes RwLock write-lock
    /// acquire (`write_with_cx`) so a cancelled parent cx interrupts
    /// the lock wait rather than blocking. Unlocks simulation harness
    /// migrations (`TutorialSandbox::trigger_exercise_events_with_cx`
    /// already uses this pattern via `execute_all_with_cx`; the resize
    /// timeline helpers on Scenario can now follow suit).
    pub async fn inject_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        event: MockEvent,
    ) -> crate::Result<()> {
        let mut panes = self
            .panes
            .write_with_cx(cx)
            .await
            .map_err(|error| mock_lock_error(cx, "mock inject", error))?;
        mock_checkpoint(cx, "mock inject")?;
        let pane = panes.get_mut(&pane_id).ok_or(crate::Error::PaneOperation {
            pane_id,
            operation: "inject",
            source: crate::error::PaneOperationSource::PaneNotFound,
        })?;
        match event {
            MockEvent::AppendOutput(text) => pane.content.push_str(&text),
            MockEvent::ClearScreen => pane.content.clear(),
            MockEvent::Resize(cols, rows) => {
                pane.cols = cols;
                pane.rows = rows;
            }
            MockEvent::SetTitle(title) => pane.title = title,
        }
        Ok(())
    }

    /// Inject output text into a pane (convenience wrapper).
    pub async fn inject_output(&self, pane_id: u64, text: &str) -> crate::Result<()> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.inject_output_with_cx(&cx, pane_id, text).await
    }

    /// ft-xbnl0.2.3 Cx-first sibling of [`MockWezterm::inject_output`].
    ///
    /// Routes through `inject_with_cx` so caller cancellation
    /// propagates all the way to the RwLock acquire.
    pub async fn inject_output_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
        text: &str,
    ) -> crate::Result<()> {
        self.inject_with_cx(cx, pane_id, MockEvent::AppendOutput(text.to_string()))
            .await
    }

    /// Get a snapshot of a pane's state.
    pub async fn pane_state(&self, pane_id: u64) -> Option<MockPane> {
        // ft-7xbaz: ergonomic wrapper around `pane_state_with_cx`.
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.pane_state_with_cx(&cx, pane_id)
            .await
            .expect("mock pane-state read failed")
    }

    /// ft-7xbaz Cx-first sibling of [`Self::pane_state`].
    pub async fn pane_state_with_cx(
        &self,
        cx: &crate::cx::Cx,
        pane_id: u64,
    ) -> crate::Result<Option<MockPane>> {
        let panes = self
            .panes
            .read_with_cx(cx)
            .await
            .map_err(|error| mock_lock_error(cx, "mock pane state", error))?;
        mock_checkpoint(cx, "mock pane state")?;
        Ok(panes.get(&pane_id).cloned())
    }

    /// Get the number of panes.
    pub async fn pane_count(&self) -> usize {
        // ft-7xbaz: ergonomic wrapper around `pane_count_with_cx`.
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.pane_count_with_cx(&cx)
            .await
            .expect("mock pane-count read failed")
    }

    /// ft-7xbaz Cx-first sibling of [`Self::pane_count`].
    pub async fn pane_count_with_cx(&self, cx: &crate::cx::Cx) -> crate::Result<usize> {
        let panes = self
            .panes
            .read_with_cx(cx)
            .await
            .map_err(|error| mock_lock_error(cx, "mock pane count", error))?;
        mock_checkpoint(cx, "mock pane count")?;
        Ok(panes.len())
    }

    /// Override watchdog warnings returned by this mock.
    pub async fn set_watchdog_warnings(&self, warnings: Vec<String>) {
        // ft-7xbaz: ergonomic wrapper around `set_watchdog_warnings_with_cx`.
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.set_watchdog_warnings_with_cx(&cx, warnings)
            .await
            .expect("mock watchdog-warning write failed");
    }

    /// ft-7xbaz Cx-first sibling of [`Self::set_watchdog_warnings`].
    pub async fn set_watchdog_warnings_with_cx(
        &self,
        cx: &crate::cx::Cx,
        warnings: Vec<String>,
    ) -> crate::Result<()> {
        let mut state = self
            .watchdog_state
            .write_with_cx(cx)
            .await
            .map_err(|error| mock_lock_error(cx, "mock watchdog warnings", error))?;
        mock_checkpoint(cx, "mock watchdog warnings")?;
        state.warnings = warnings;
        state.error = None;
        Ok(())
    }

    /// Configure watchdog warning probe failure behavior for this mock.
    pub async fn set_watchdog_warning_error(&self, error: Option<String>) {
        // ft-7xbaz: ergonomic wrapper around `set_watchdog_warning_error_with_cx`.
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.set_watchdog_warning_error_with_cx(&cx, error)
            .await
            .expect("mock watchdog-error write failed");
    }

    /// ft-7xbaz Cx-first sibling of [`Self::set_watchdog_warning_error`].
    pub async fn set_watchdog_warning_error_with_cx(
        &self,
        cx: &crate::cx::Cx,
        error: Option<String>,
    ) -> crate::Result<()> {
        let mut state = self
            .watchdog_state
            .write_with_cx(cx)
            .await
            .map_err(|lock_error| mock_lock_error(cx, "mock watchdog error", lock_error))?;
        mock_checkpoint(cx, "mock watchdog error")?;
        state.error = error;
        Ok(())
    }
}

impl Default for MockWezterm {
    fn default() -> Self {
        Self::new()
    }
}

impl WeztermInterface for MockWezterm {
    fn list_panes(&self) -> WeztermFuture<'_, Vec<PaneInfo>> {
        Box::pin(async move {
            self.injected_list_panes_error()?;
            let panes = self.panes.read().await;
            Ok(panes.values().map(MockPane::to_pane_info).collect())
        })
    }

    fn get_pane(&self, pane_id: u64) -> WeztermFuture<'_, PaneInfo> {
        Box::pin(async move {
            let panes = self.panes.read().await;
            panes
                .get(&pane_id)
                .map(MockPane::to_pane_info)
                .ok_or(crate::Error::Wezterm(WeztermError::PaneNotFound(pane_id)))
        })
    }

    fn get_text(&self, pane_id: u64, _escapes: bool) -> WeztermFuture<'_, String> {
        Box::pin(async move {
            let panes = self.panes.read().await;
            panes
                .get(&pane_id)
                .map(|p| p.content.clone())
                .ok_or(crate::Error::Wezterm(WeztermError::PaneNotFound(pane_id)))
        })
    }

    fn send_text(&self, pane_id: u64, text: &str) -> WeztermFuture<'_, ()> {
        let text = text.to_string();
        Box::pin(async move {
            let mut panes = self.panes.write().await;
            let pane = panes
                .get_mut(&pane_id)
                .ok_or(crate::Error::Wezterm(WeztermError::PaneNotFound(pane_id)))?;
            // Echo sent text to content (simulating terminal echo)
            pane.content.push_str(&text);
            Ok(())
        })
    }

    fn send_text_no_paste(&self, pane_id: u64, text: &str) -> WeztermFuture<'_, ()> {
        self.send_text(pane_id, text)
    }

    fn send_text_with_options(
        &self,
        pane_id: u64,
        text: &str,
        _no_paste: bool,
        _no_newline: bool,
    ) -> WeztermFuture<'_, ()> {
        self.send_text(pane_id, text)
    }

    fn send_control(&self, pane_id: u64, _control_char: &str) -> WeztermFuture<'_, ()> {
        Box::pin(async move {
            let panes = self.panes.read().await;
            if !panes.contains_key(&pane_id) {
                return Err(crate::Error::Wezterm(WeztermError::PaneNotFound(pane_id)));
            }
            Ok(())
        })
    }

    fn send_ctrl_c(&self, pane_id: u64) -> WeztermFuture<'_, ()> {
        self.send_control(pane_id, "\x03")
    }

    fn send_ctrl_d(&self, pane_id: u64) -> WeztermFuture<'_, ()> {
        self.send_control(pane_id, "\x04")
    }

    fn spawn(&self, cwd: Option<&str>, domain_name: Option<&str>) -> WeztermFuture<'_, u64> {
        self.spawn_targeted(cwd, domain_name, SpawnTarget::default())
    }

    fn spawn_targeted(
        &self,
        cwd: Option<&str>,
        domain_name: Option<&str>,
        target: SpawnTarget,
    ) -> WeztermFuture<'_, u64> {
        let cwd = cwd.unwrap_or("/home/user").to_string();
        let domain = domain_name.unwrap_or("local").to_string();
        Box::pin(async move {
            let mut panes = self.panes.write().await;
            // Validate the complete allocation before advancing any counter.
            // All counter writers hold the panes write lock, so a later
            // allocation cannot newly overflow after this preflight.
            ensure_mock_id_available(&self.next_pane_id, "pane")?;
            if target.new_window {
                ensure_mock_id_available(&self.next_window_id, "window")?;
            }
            ensure_mock_id_available(&self.next_tab_id, "tab")?;
            let pane_id = allocate_mock_id(&self.next_pane_id, "pane")?;
            let window_id = if target.new_window {
                allocate_mock_id(&self.next_window_id, "window")?
            } else {
                let existing_window_id = target.window_id.unwrap_or(0);
                mark_mock_id_seen(&self.next_window_id, existing_window_id);
                existing_window_id
            };
            let tab_id = allocate_mock_id(&self.next_tab_id, "tab")?;
            let pane = MockPane {
                pane_id,
                window_id,
                tab_id,
                title: format!("pane-{pane_id}"),
                domain,
                cwd,
                is_active: false,
                is_zoomed: false,
                cols: 80,
                rows: 24,
                content: String::new(),
            };
            panes.insert(pane_id, pane);
            Ok(pane_id)
        })
    }

    fn split_pane(
        &self,
        pane_id: u64,
        _direction: SplitDirection,
        cwd: Option<&str>,
        _percent: Option<u8>,
    ) -> WeztermFuture<'_, u64> {
        let cwd = cwd.map(str::to_string);
        Box::pin(async move {
            let mut panes = self.panes.write().await;
            let parent = panes
                .get(&pane_id)
                .cloned()
                .ok_or(crate::Error::Wezterm(WeztermError::PaneNotFound(pane_id)))?;

            let new_pane_id = allocate_mock_id(&self.next_pane_id, "pane")?;
            let pane = MockPane {
                pane_id: new_pane_id,
                window_id: parent.window_id,
                tab_id: parent.tab_id,
                title: format!("pane-{new_pane_id}"),
                domain: parent.domain,
                cwd: cwd.unwrap_or(parent.cwd),
                is_active: false,
                is_zoomed: false,
                cols: parent.cols,
                rows: parent.rows,
                content: String::new(),
            };
            panes.insert(new_pane_id, pane);
            Ok(new_pane_id)
        })
    }

    fn activate_pane(&self, pane_id: u64) -> WeztermFuture<'_, ()> {
        Box::pin(async move {
            let mut panes = self.panes.write().await;
            activate_mock_pane(&mut panes, pane_id)
        })
    }

    fn get_pane_direction(
        &self,
        _pane_id: u64,
        _direction: MoveDirection,
    ) -> WeztermFuture<'_, Option<u64>> {
        Box::pin(async move { Ok(None) })
    }

    fn pane_tiered_scrollback_summary(
        &self,
        pane_id: u64,
    ) -> WeztermFuture<'_, PaneTieredScrollbackSummary> {
        Box::pin(async move {
            Err(WeztermError::CommandFailed(format!(
                "tiered scrollback telemetry unavailable for pane {pane_id}: mock backend does not expose tiered scrollback status"
            ))
            .into())
        })
    }

    fn kill_pane(&self, pane_id: u64) -> WeztermFuture<'_, ()> {
        Box::pin(async move {
            let mut panes = self.panes.write().await;
            let mut identities = self.native_identities.write().await;
            if panes.remove(&pane_id).is_none() {
                return Err(crate::Error::Wezterm(WeztermError::PaneNotFound(pane_id)));
            }
            identities.remove(&pane_id);
            Ok(())
        })
    }

    fn zoom_pane(&self, pane_id: u64, zoom: bool) -> WeztermFuture<'_, ()> {
        Box::pin(async move {
            let mut panes = self.panes.write().await;
            let pane = panes
                .get_mut(&pane_id)
                .ok_or(crate::Error::Wezterm(WeztermError::PaneNotFound(pane_id)))?;
            pane.is_zoomed = zoom;
            Ok(())
        })
    }

    fn list_panes_with_cx<'a>(&'a self, cx: &'a crate::cx::Cx) -> WeztermFuture<'a, Vec<PaneInfo>> {
        Box::pin(async move {
            self.injected_list_panes_error()?;
            let panes = self
                .panes
                .read_with_cx(cx)
                .await
                .map_err(|error| mock_lock_error(cx, "mock list panes", error))?;
            mock_checkpoint(cx, "mock list panes")?;
            Ok(panes.values().map(MockPane::to_pane_info).collect())
        })
    }

    fn discover_panes_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
    ) -> WeztermFuture<'a, Vec<PaneDiscoveryObservation>> {
        Box::pin(async move {
            self.injected_list_panes_error()?;
            let panes = self
                .panes
                .read_with_cx(cx)
                .await
                .map_err(|error| mock_lock_error(cx, "mock discover panes", error))?;
            let identities = self
                .native_identities
                .read_with_cx(cx)
                .await
                .map_err(|error| mock_lock_error(cx, "mock discover panes", error))?;
            mock_checkpoint(cx, "mock discover panes")?;
            Ok(panes
                .values()
                .map(|pane| {
                    let pane = pane.to_pane_info();
                    PaneDiscoveryObservation {
                        registration: identities
                            .get(&pane.pane_id)
                            .and_then(|identity| identity.registration()),
                        pane,
                    }
                })
                .collect())
        })
    }

    fn get_pane_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, PaneInfo> {
        Box::pin(async move {
            let panes = self
                .panes
                .read_with_cx(cx)
                .await
                .map_err(|error| mock_lock_error(cx, "mock get pane", error))?;
            mock_checkpoint(cx, "mock get pane")?;
            let pane = panes
                .get(&pane_id)
                .map(MockPane::to_pane_info)
                .ok_or(crate::Error::Wezterm(WeztermError::PaneNotFound(pane_id)))?;
            #[cfg(test)]
            let pane = {
                let mut pane = pane;
                if let Some((_, cursor_y)) = self
                    .semantic_observations
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&pane_id)
                {
                    pane.cursor_y = *cursor_y;
                }
                pane
            };
            Ok(pane)
        })
    }

    fn pane_native_identity_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, Option<MuxPaneIdentity>> {
        Box::pin(async move {
            let panes = self
                .panes
                .read_with_cx(cx)
                .await
                .map_err(|error| mock_lock_error(cx, "mock pane identity", error))?;
            if !panes.contains_key(&pane_id) {
                return Err(WeztermError::PaneNotFound(pane_id).into());
            }
            let identities = self
                .native_identities
                .read_with_cx(cx)
                .await
                .map_err(|error| mock_lock_error(cx, "mock pane identity", error))?;
            mock_checkpoint(cx, "mock pane identity")?;
            Ok(identities.get(&pane_id).copied())
        })
    }

    fn get_text_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        _escapes: bool,
    ) -> WeztermFuture<'a, String> {
        Box::pin(async move {
            let panes = self
                .panes
                .read_with_cx(cx)
                .await
                .map_err(|error| mock_lock_error(cx, "mock get text", error))?;
            mock_checkpoint(cx, "mock get text")?;
            panes
                .get(&pane_id)
                .map(|pane| pane.content.clone())
                .ok_or(crate::Error::Wezterm(WeztermError::PaneNotFound(pane_id)))
        })
    }

    fn get_semantic_zones_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, MuxSemanticSnapshot> {
        Box::pin(async move {
            mock_checkpoint(cx, "mock semantic zones")?;
            #[cfg(test)]
            if let Some((snapshot, _)) = self
                .semantic_observations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&pane_id)
            {
                return Ok(snapshot.clone());
            }
            Err(WeztermError::CommandFailed(format!(
                "semantic data unavailable for pane {pane_id}: mock backend does not expose SemanticZone data"
            ))
            .into())
        })
    }

    fn send_text_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        text: &str,
    ) -> WeztermFuture<'a, ()> {
        let text = text.to_string();
        Box::pin(async move {
            let mut panes = self
                .panes
                .write_with_cx(cx)
                .await
                .map_err(|error| mock_lock_error(cx, "mock send text", error))?;
            mock_checkpoint(cx, "mock send text")?;
            let pane = panes
                .get_mut(&pane_id)
                .ok_or(crate::Error::Wezterm(WeztermError::PaneNotFound(pane_id)))?;
            pane.content.push_str(&text);
            Ok(())
        })
    }

    fn send_text_no_paste_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        text: &str,
    ) -> WeztermFuture<'a, ()> {
        self.send_text_with_cx(cx, pane_id, text)
    }

    fn send_text_with_options_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        text: &str,
        _no_paste: bool,
        _no_newline: bool,
    ) -> WeztermFuture<'a, ()> {
        self.send_text_with_cx(cx, pane_id, text)
    }

    fn send_control_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        _control_char: &str,
    ) -> WeztermFuture<'a, ()> {
        Box::pin(async move {
            let panes = self
                .panes
                .read_with_cx(cx)
                .await
                .map_err(|error| mock_lock_error(cx, "mock send control", error))?;
            mock_checkpoint(cx, "mock send control")?;
            if !panes.contains_key(&pane_id) {
                return Err(crate::Error::Wezterm(WeztermError::PaneNotFound(pane_id)));
            }
            Ok(())
        })
    }

    fn send_ctrl_c_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, ()> {
        self.send_control_with_cx(cx, pane_id, "\x03")
    }

    fn send_ctrl_d_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, ()> {
        self.send_control_with_cx(cx, pane_id, "\x04")
    }

    fn spawn_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        cwd: Option<&'a str>,
        domain_name: Option<&'a str>,
    ) -> WeztermFuture<'a, u64> {
        self.spawn_targeted_with_cx(cx, cwd, domain_name, SpawnTarget::default())
    }

    fn spawn_targeted_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        cwd: Option<&'a str>,
        domain_name: Option<&'a str>,
        target: SpawnTarget,
    ) -> WeztermFuture<'a, u64> {
        let cwd = cwd.unwrap_or("/home/user").to_string();
        let domain = domain_name.unwrap_or("local").to_string();
        Box::pin(async move {
            let mut panes = self
                .panes
                .write_with_cx(cx)
                .await
                .map_err(|error| mock_lock_error(cx, "mock spawn pane", error))?;
            mock_checkpoint(cx, "mock spawn pane")?;
            // Validate every fallible allocation before advancing any counter;
            // this preserves all-or-nothing mock state on id exhaustion.
            ensure_mock_id_available(&self.next_pane_id, "pane")?;
            if target.new_window {
                ensure_mock_id_available(&self.next_window_id, "window")?;
            }
            ensure_mock_id_available(&self.next_tab_id, "tab")?;
            let pane_id = allocate_mock_id(&self.next_pane_id, "pane")?;
            let window_id = if target.new_window {
                allocate_mock_id(&self.next_window_id, "window")?
            } else {
                let existing_window_id = target.window_id.unwrap_or(0);
                mark_mock_id_seen(&self.next_window_id, existing_window_id);
                existing_window_id
            };
            let tab_id = allocate_mock_id(&self.next_tab_id, "tab")?;
            panes.insert(
                pane_id,
                MockPane {
                    pane_id,
                    window_id,
                    tab_id,
                    title: format!("pane-{pane_id}"),
                    domain,
                    cwd,
                    is_active: false,
                    is_zoomed: false,
                    cols: 80,
                    rows: 24,
                    content: String::new(),
                },
            );
            Ok(pane_id)
        })
    }

    fn split_pane_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        _direction: SplitDirection,
        cwd: Option<&'a str>,
        _percent: Option<u8>,
    ) -> WeztermFuture<'a, u64> {
        let cwd = cwd.map(str::to_string);
        Box::pin(async move {
            let mut panes = self
                .panes
                .write_with_cx(cx)
                .await
                .map_err(|error| mock_lock_error(cx, "mock split pane", error))?;
            mock_checkpoint(cx, "mock split pane")?;
            let parent = panes
                .get(&pane_id)
                .cloned()
                .ok_or(crate::Error::Wezterm(WeztermError::PaneNotFound(pane_id)))?;
            let new_pane_id = allocate_mock_id(&self.next_pane_id, "pane")?;
            panes.insert(
                new_pane_id,
                MockPane {
                    pane_id: new_pane_id,
                    window_id: parent.window_id,
                    tab_id: parent.tab_id,
                    title: format!("pane-{new_pane_id}"),
                    domain: parent.domain,
                    cwd: cwd.unwrap_or(parent.cwd),
                    is_active: false,
                    is_zoomed: false,
                    cols: parent.cols,
                    rows: parent.rows,
                    content: String::new(),
                },
            );
            Ok(new_pane_id)
        })
    }

    fn activate_pane_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, ()> {
        Box::pin(async move {
            let mut panes = self
                .panes
                .write_with_cx(cx)
                .await
                .map_err(|error| mock_lock_error(cx, "mock activate pane", error))?;
            mock_checkpoint(cx, "mock activate pane")?;
            activate_mock_pane(&mut panes, pane_id)
        })
    }

    fn get_pane_direction_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        _pane_id: u64,
        _direction: MoveDirection,
    ) -> WeztermFuture<'a, Option<u64>> {
        Box::pin(async move {
            mock_checkpoint(cx, "mock pane direction")?;
            Ok(None)
        })
    }

    fn kill_pane_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, ()> {
        Box::pin(async move {
            let mut panes = self
                .panes
                .write_with_cx(cx)
                .await
                .map_err(|error| mock_lock_error(cx, "mock kill pane", error))?;
            let mut identities = self
                .native_identities
                .write_with_cx(cx)
                .await
                .map_err(|error| mock_lock_error(cx, "mock kill pane", error))?;
            mock_checkpoint(cx, "mock kill pane")?;
            if panes.remove(&pane_id).is_none() {
                return Err(crate::Error::Wezterm(WeztermError::PaneNotFound(pane_id)));
            }
            identities.remove(&pane_id);
            Ok(())
        })
    }

    fn zoom_pane_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
        zoom: bool,
    ) -> WeztermFuture<'a, ()> {
        Box::pin(async move {
            let mut panes = self
                .panes
                .write_with_cx(cx)
                .await
                .map_err(|error| mock_lock_error(cx, "mock zoom pane", error))?;
            mock_checkpoint(cx, "mock zoom pane")?;
            let pane = panes
                .get_mut(&pane_id)
                .ok_or(crate::Error::Wezterm(WeztermError::PaneNotFound(pane_id)))?;
            pane.is_zoomed = zoom;
            Ok(())
        })
    }

    fn pane_tiered_scrollback_summary_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_id: u64,
    ) -> WeztermFuture<'a, PaneTieredScrollbackSummary> {
        Box::pin(async move {
            mock_checkpoint(cx, "mock tiered scrollback summary")?;
            #[cfg(test)]
            {
                saturating_increment_u64(&self.tiered_scrollback_legacy_calls);
                let outcomes = self
                    .tiered_scrollback_bulk_outcomes
                    .lock()
                    .unwrap_or_else(record_poison_and_recover);
                if let Some(outcomes) = outcomes.as_ref() {
                    return match outcomes.get(&pane_id).copied() {
                        Some(PaneTieredScrollbackBatchOutcome::Available(summary)) => Ok(summary),
                        _ => Err(WeztermError::CommandFailed(
                            "mock tiered scrollback status unavailable".to_string(),
                        )
                        .into()),
                    };
                }
            }
            Err(WeztermError::CommandFailed(format!(
                "tiered scrollback telemetry unavailable for pane {pane_id}: mock backend does not expose tiered scrollback status"
            ))
            .into())
        })
    }

    fn pane_tiered_scrollback_summaries_bulk_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_ids: &'a [u64],
    ) -> WeztermFuture<'a, Option<Vec<PaneTieredScrollbackBatchEntry>>> {
        Box::pin(async move {
            validate_pane_tiered_scrollback_bulk_request(pane_ids)?;
            mock_checkpoint(cx, "mock tiered scrollback bulk summary")?;
            #[cfg(test)]
            {
                let call_number =
                    saturating_increment_u64(&self.tiered_scrollback_bulk_calls).saturating_add(1);
                if self
                    .tiered_scrollback_cancel_after_bulk_calls
                    .load(Ordering::Relaxed)
                    == call_number
                {
                    cx.cancel_with(
                        crate::outcome::CancelKind::User,
                        Some("mock tiered-scrollback bulk cancellation"),
                    );
                }
                let outcomes = self
                    .tiered_scrollback_bulk_outcomes
                    .lock()
                    .unwrap_or_else(record_poison_and_recover);
                if let Some(outcomes) = outcomes.as_ref() {
                    let entries = pane_ids
                        .iter()
                        .copied()
                        .map(|pane_id| PaneTieredScrollbackBatchEntry {
                            pane_id,
                            outcome: outcomes
                                .get(&pane_id)
                                .copied()
                                .unwrap_or(PaneTieredScrollbackBatchOutcome::Missing),
                        })
                        .collect();
                    return Ok(Some(entries));
                }
            }
            Ok(None)
        })
    }

    fn evict_warm_scrollback_bulk_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
        pane_ids: &'a [u64],
    ) -> WeztermFuture<'a, Option<Vec<PaneTieredScrollbackBatchEntry>>> {
        Box::pin(async move {
            validate_pane_tiered_scrollback_bulk_request(pane_ids)?;
            mock_checkpoint(cx, "mock warm scrollback eviction")?;
            #[cfg(test)]
            {
                let outcomes = self
                    .warm_eviction_outcomes
                    .lock()
                    .unwrap_or_else(record_poison_and_recover);
                if let Some(outcomes) = outcomes.as_ref() {
                    return Ok(Some(
                        pane_ids
                            .iter()
                            .copied()
                            .map(|pane_id| PaneTieredScrollbackBatchEntry {
                                pane_id,
                                outcome: outcomes
                                    .get(&pane_id)
                                    .copied()
                                    .unwrap_or(PaneTieredScrollbackBatchOutcome::Missing),
                            })
                            .collect(),
                    ));
                }
            }
            Ok(None)
        })
    }

    fn circuit_status(&self) -> CircuitBreakerStatus {
        CircuitBreakerStatus::default()
    }

    fn watchdog_warnings(&self) -> WeztermFuture<'_, Vec<String>> {
        Box::pin(async move {
            let state = self.watchdog_state.read().await;
            if let Some(error) = &state.error {
                return Err(crate::Error::WatchdogWarningRead {
                    backend: "mock_wezterm",
                    source: crate::error::WatchdogWarningSource::Backend(error.clone()),
                });
            }
            Ok(state.warnings.clone())
        })
    }

    fn watchdog_warnings_with_cx<'a>(
        &'a self,
        cx: &'a crate::cx::Cx,
    ) -> WeztermFuture<'a, Vec<String>> {
        Box::pin(async move {
            let state = self
                .watchdog_state
                .read_with_cx(cx)
                .await
                .map_err(|error| mock_lock_error(cx, "mock watchdog state read", error))?;
            mock_checkpoint(cx, "mock watchdog state read")?;
            if let Some(error) = &state.error {
                return Err(crate::Error::WatchdogWarningRead {
                    backend: "mock_wezterm",
                    source: crate::error::WatchdogWarningSource::Backend(error.clone()),
                });
            }
            Ok(state.warnings.clone())
        })
    }
}

/// Create a mock `WeztermHandle` for testing.
///
/// The mock succeeds on all operations (list_panes returns empty, etc.).
#[cfg(test)]
#[must_use]
pub fn mock_wezterm_handle() -> WeztermHandle {
    Arc::new(MockWezterm::new())
}

/// Mock that always fails for list_panes (simulates unresponsive mux server).
#[cfg(test)]
struct FailingMockWezterm;

#[cfg(test)]
impl WeztermInterface for FailingMockWezterm {
    fn list_panes(&self) -> WeztermFuture<'_, Vec<PaneInfo>> {
        Box::pin(async { Err(crate::Error::Wezterm(WeztermError::Timeout(5))) })
    }
    fn get_pane(&self, pane_id: u64) -> WeztermFuture<'_, PaneInfo> {
        Box::pin(async move { Err(crate::Error::Wezterm(WeztermError::PaneNotFound(pane_id))) })
    }
    fn get_text(&self, _: u64, _: bool) -> WeztermFuture<'_, String> {
        Box::pin(async { Err(crate::Error::Wezterm(WeztermError::Timeout(5))) })
    }
    fn send_text(&self, _: u64, _: &str) -> WeztermFuture<'_, ()> {
        Box::pin(async { Err(crate::Error::Wezterm(WeztermError::Timeout(5))) })
    }
    fn send_text_no_paste(&self, _: u64, _: &str) -> WeztermFuture<'_, ()> {
        Box::pin(async { Err(crate::Error::Wezterm(WeztermError::Timeout(5))) })
    }
    fn send_text_with_options(&self, _: u64, _: &str, _: bool, _: bool) -> WeztermFuture<'_, ()> {
        Box::pin(async { Err(crate::Error::Wezterm(WeztermError::Timeout(5))) })
    }
    fn send_control(&self, _: u64, _: &str) -> WeztermFuture<'_, ()> {
        Box::pin(async { Err(crate::Error::Wezterm(WeztermError::Timeout(5))) })
    }
    fn send_ctrl_c(&self, _: u64) -> WeztermFuture<'_, ()> {
        Box::pin(async { Err(crate::Error::Wezterm(WeztermError::Timeout(5))) })
    }
    fn send_ctrl_d(&self, _: u64) -> WeztermFuture<'_, ()> {
        Box::pin(async { Err(crate::Error::Wezterm(WeztermError::Timeout(5))) })
    }
    fn spawn(&self, _: Option<&str>, _: Option<&str>) -> WeztermFuture<'_, u64> {
        Box::pin(async { Err(crate::Error::Wezterm(WeztermError::Timeout(5))) })
    }
    fn spawn_targeted(
        &self,
        _: Option<&str>,
        _: Option<&str>,
        _: SpawnTarget,
    ) -> WeztermFuture<'_, u64> {
        Box::pin(async { Err(crate::Error::Wezterm(WeztermError::Timeout(5))) })
    }
    fn activate_pane(&self, _: u64) -> WeztermFuture<'_, ()> {
        Box::pin(async { Err(crate::Error::Wezterm(WeztermError::Timeout(5))) })
    }
    fn split_pane(
        &self,
        _: u64,
        _: SplitDirection,
        _: Option<&str>,
        _: Option<u8>,
    ) -> WeztermFuture<'_, u64> {
        Box::pin(async { Err(crate::Error::Wezterm(WeztermError::Timeout(5))) })
    }
    fn get_pane_direction(&self, _: u64, _: MoveDirection) -> WeztermFuture<'_, Option<u64>> {
        Box::pin(async { Err(crate::Error::Wezterm(WeztermError::Timeout(5))) })
    }
    fn kill_pane(&self, _: u64) -> WeztermFuture<'_, ()> {
        Box::pin(async { Err(crate::Error::Wezterm(WeztermError::Timeout(5))) })
    }
    fn zoom_pane(&self, _: u64, _: bool) -> WeztermFuture<'_, ()> {
        Box::pin(async { Err(crate::Error::Wezterm(WeztermError::Timeout(5))) })
    }
    fn circuit_status(&self) -> CircuitBreakerStatus {
        CircuitBreakerStatus::default()
    }

    fn pane_tiered_scrollback_summary(
        &self,
        _pane_id: u64,
    ) -> WeztermFuture<'_, PaneTieredScrollbackSummary> {
        Box::pin(async { Err(crate::Error::Wezterm(WeztermError::Timeout(5))) })
    }
}

/// Create a mock `WeztermHandle` that always fails (for testing failure paths).
#[cfg(test)]
#[must_use]
pub fn mock_wezterm_handle_failing() -> WeztermHandle {
    Arc::new(FailingMockWezterm)
}

#[cfg(test)]
mod cli_supervisor_source_contract {
    /// The CLI subprocess must own its deadline inside the process supervisor.
    ///
    /// Wrapping `output_with_cx` in an outer timeout returns as soon as the
    /// future is dropped and leaves the terminate-and-reap to a best-effort
    /// cleanup that can give up with the child unreaped; the watcher then
    /// leaked one defunct process per poll against a dead mux (ft-yykm1).
    /// `output_with_cx_timeout` terminates the process group, drains the
    /// pipes, and reaps the leader before it settles. This mirrors the guard
    /// on the compatible-client subprocess helper in the `ft` binary.
    #[test]
    fn cli_subprocess_uses_the_cleanup_settled_deadline_api() {
        let source = include_str!("wezterm.rs");
        let start = source
            .find("    async fn run_cli_effect_with_cx(")
            .expect("CLI effect supervisor remains present");
        let end = source[start..]
            .find("    fn cli_effect_result(")
            .map(|offset| start + offset)
            .expect("cli_effect_result follows the CLI effect supervisor");
        let supervisor = &source[start..end];

        assert!(
            supervisor.contains("cmd.output_with_cx_timeout(cx, timeout_duration)"),
            "the CLI subprocess deadline must be owned by the process supervisor"
        );
        assert!(
            !supervisor.contains("timeout_with_cx("),
            "an outer timeout around the subprocess can return with the child unreaped"
        );
    }
}

#[cfg(test)]
mod mock_tests {
    use super::*;

    fn run_async_test<F>(future: F)
    where
        F: std::future::Future<Output = ()>,
    {
        use crate::runtime_async::CompatRuntime;
        let runtime = crate::runtime_async::RuntimeBuilder::current_thread()
            .enable_all()
            .build()
            .expect("failed to build wezterm test runtime");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(future);
        }));
        crate::runtime_async::test_support::finish_test_runtime(runtime, result);
    }

    #[test]
    fn mock_add_and_list_panes() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.add_default_pane(0).await;
            mock.add_default_pane(1).await;

            let panes = mock.list_panes().await.unwrap();
            assert_eq!(panes.len(), 2);
        });
    }

    #[test]
    fn mock_native_identity_is_optional_validated_and_cleared_before_pane_id_reuse() {
        run_async_test(async {
            let cx = crate::cx::for_testing();
            let identity = MuxPaneIdentity {
                session_incarnation: [0x11; 16],
                durable_pane_id: [0x22; 16],
                pane_registration: [0x33; 16],
            };
            for use_cx in [false, true] {
                let mock = MockWezterm::new();
                assert!(
                    mock.set_pane_native_identity_with_cx(&cx, 7, Some(identity))
                        .await
                        .is_err()
                );
                mock.add_default_pane(7).await;
                assert_eq!(
                    mock.pane_native_identity_with_cx(&cx, 7).await.unwrap(),
                    None
                );

                mock.set_pane_native_identity_with_cx(&cx, 7, Some(identity))
                    .await
                    .unwrap();
                assert_eq!(
                    mock.pane_native_identity_with_cx(&cx, 7).await.unwrap(),
                    Some(identity)
                );
                assert!(
                    mock.set_pane_native_identity_with_cx(
                        &cx,
                        7,
                        Some(MuxPaneIdentity {
                            pane_registration: [0; 16],
                            ..identity
                        })
                    )
                    .await
                    .is_err()
                );
                assert_eq!(
                    mock.pane_native_identity_with_cx(&cx, 7).await.unwrap(),
                    Some(identity),
                    "invalid replacement must leave the current identity intact"
                );

                mock.set_pane_native_identity_with_cx(&cx, 7, None)
                    .await
                    .unwrap();
                assert_eq!(
                    mock.pane_native_identity_with_cx(&cx, 7).await.unwrap(),
                    None
                );
                mock.set_pane_native_identity_with_cx(&cx, 7, Some(identity))
                    .await
                    .unwrap();
                if use_cx {
                    mock.kill_pane_with_cx(&cx, 7).await.unwrap();
                } else {
                    mock.kill_pane(7).await.unwrap();
                }
                assert!(matches!(
                    mock.pane_native_identity_with_cx(&cx, 7).await,
                    Err(crate::Error::Wezterm(WeztermError::PaneNotFound(7)))
                ));
                mock.add_default_pane(7).await;
                assert_eq!(
                    mock.pane_native_identity_with_cx(&cx, 7).await.unwrap(),
                    None
                );
            }
        });
    }

    #[test]
    fn mock_native_identity_mutation_honors_explicit_cancellation() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.add_default_pane(7).await;
            let cx = crate::cx::for_testing();
            let identity = MuxPaneIdentity {
                session_incarnation: [0x11; 16],
                durable_pane_id: [0x22; 16],
                pane_registration: [0x33; 16],
            };
            mock.set_pane_native_identity_with_cx(&cx, 7, Some(identity))
                .await
                .unwrap();
            cx.cancel_with(
                crate::outcome::CancelKind::User,
                Some("identity mutation cancelled"),
            );
            assert!(
                mock.set_pane_native_identity_with_cx(&cx, 7, None)
                    .await
                    .is_err()
            );
            let live_cx = crate::cx::for_testing();
            assert_eq!(
                mock.pane_native_identity_with_cx(&live_cx, 7)
                    .await
                    .unwrap(),
                Some(identity)
            );
        });
    }

    #[test]
    fn mock_batch_add_rejects_multiple_active_panes_atomically() {
        run_async_test(async {
            let mock = MockWezterm::new();
            let pane = |pane_id| MockPane {
                pane_id,
                window_id: 0,
                tab_id: 0,
                title: format!("pane-{pane_id}"),
                domain: "local".to_string(),
                cwd: "/tmp".to_string(),
                is_active: true,
                is_zoomed: false,
                cols: 80,
                rows: 24,
                content: String::new(),
            };
            let cx = crate::cx::for_request();

            let error = mock
                .add_panes_with_cx(&cx, vec![pane(7), pane(9)])
                .await
                .expect_err("multiple active panes must reject the whole batch");

            assert!(error.to_string().contains("multiple active panes in tab 0"));
            assert_eq!(mock.pane_count().await, 0);
            assert_eq!(mock.next_pane_id.load(Ordering::SeqCst), 0);
        });
    }

    #[test]
    fn mock_active_pane_authority_is_independent_per_tab() {
        run_async_test(async {
            let mock = MockWezterm::new();
            let pane = |pane_id, tab_id, is_active| MockPane {
                pane_id,
                window_id: 0,
                tab_id,
                title: format!("pane-{pane_id}"),
                domain: "local".to_string(),
                cwd: "/tmp".to_string(),
                is_active,
                is_zoomed: false,
                cols: 80,
                rows: 24,
                content: String::new(),
            };
            let cx = crate::cx::for_request();
            mock.add_panes_with_cx(
                &cx,
                vec![
                    pane(1, 10, true),
                    pane(2, 10, false),
                    pane(3, 20, true),
                    pane(4, 20, false),
                ],
            )
            .await
            .expect("one active pane per tab is valid");

            WeztermInterface::activate_pane(&mock, 2)
                .await
                .expect("activate pane in first tab");

            assert!(!mock.pane_state(1).await.unwrap().is_active);
            assert!(mock.pane_state(2).await.unwrap().is_active);
            assert!(
                mock.pane_state(3).await.unwrap().is_active,
                "activating another tab must not clear this tab's active pane"
            );
            assert!(!mock.pane_state(4).await.unwrap().is_active);
        });
    }

    #[test]
    fn mock_lock_errors_preserve_cancellation_vs_backend_classification() {
        let cancelled_cx = crate::cx::for_testing();
        cancelled_cx.cancel_with(
            crate::outcome::CancelKind::User,
            Some("SECRET mock lock cancellation"),
        );
        let cancelled = mock_lock_error(
            &cancelled_cx,
            "mock classification",
            crate::runtime_async::LockAcquireError::Cancelled,
        );
        assert!(matches!(
            cancelled,
            crate::Error::RuntimeOperation {
                operation: "mock classification",
                source: crate::error::RuntimeOperationSource::Cancelled(_),
            }
        ));
        assert!(!cancelled.to_string().contains("SECRET"));
        assert!(!format!("{cancelled:?}").contains("SECRET"));

        let deadline_cx = crate::cx::for_testing();
        deadline_cx.cancel_with(
            crate::outcome::CancelKind::Timeout,
            Some("SECRET mock lock deadline"),
        );
        let deadline = mock_lock_error(
            &deadline_cx,
            "mock classification",
            crate::runtime_async::LockAcquireError::DeadlineExceeded,
        );
        assert!(matches!(
            deadline,
            crate::Error::RuntimeOperation {
                operation: "mock classification",
                source: crate::error::RuntimeOperationSource::DeadlineExceeded,
            }
        ));
        assert!(!deadline.to_string().contains("SECRET"));
        assert!(!format!("{deadline:?}").contains("SECRET"));

        let active_cx = crate::cx::for_testing();
        let cases = [
            (
                crate::runtime_async::LockAcquireError::PollQuotaExhausted,
                crate::error::RuntimeOperationSource::PollQuotaExhausted,
            ),
            (
                crate::runtime_async::LockAcquireError::CostBudgetExhausted,
                crate::error::RuntimeOperationSource::CostBudgetExhausted,
            ),
            (
                crate::runtime_async::LockAcquireError::ContextFailure,
                crate::error::RuntimeOperationSource::ContextFailure,
            ),
            (
                crate::runtime_async::LockAcquireError::TimedOut { deadline_nanos: 7 },
                crate::error::RuntimeOperationSource::LockTimedOut,
            ),
            (
                crate::runtime_async::LockAcquireError::Poisoned,
                crate::error::RuntimeOperationSource::LockPoisoned,
            ),
            (
                crate::runtime_async::LockAcquireError::PolledAfterCompletion,
                crate::error::RuntimeOperationSource::PolledAfterCompletion,
            ),
        ];
        for (lock_error, expected_source) in cases {
            let mapped = mock_lock_error(&active_cx, "mock classification", lock_error);
            let crate::Error::RuntimeOperation { operation, source } = mapped else {
                panic!("lock failure must remain a runtime operation: {lock_error:?}");
            };
            assert_eq!(operation, "mock classification");
            assert_eq!(source, expected_source, "lock error: {lock_error:?}");
        }
    }

    #[test]
    fn mock_get_text_returns_content() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.add_default_pane(0).await;
            mock.inject_output(0, "hello world\n").await.unwrap();

            let text = mock.get_text(0, false).await.unwrap();
            assert_eq!(text, "hello world\n");
        });
    }

    #[test]
    fn mock_send_text_echoes() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.add_default_pane(0).await;
            mock.send_text(0, "ls -la\n").await.unwrap();

            let text = mock.get_text(0, false).await.unwrap();
            assert_eq!(text, "ls -la\n");
        });
    }

    #[test]
    fn mock_inject_events() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.add_default_pane(0).await;

            mock.inject(0, MockEvent::AppendOutput("line 1\n".to_string()))
                .await
                .unwrap();
            mock.inject(0, MockEvent::SetTitle("New Title".to_string()))
                .await
                .unwrap();
            mock.inject(0, MockEvent::Resize(120, 40)).await.unwrap();

            let state = mock.pane_state(0).await.unwrap();
            assert_eq!(state.content, "line 1\n");
            assert_eq!(state.title, "New Title");
            assert_eq!(state.cols, 120);
            assert_eq!(state.rows, 40);
        });
    }

    #[test]
    fn structured_error_mock_inject_missing_pane_reports_operation_context() {
        run_async_test(async {
            let mock = MockWezterm::new();
            let err = mock
                .inject(99, MockEvent::AppendOutput("line 1\n".to_string()))
                .await
                .expect_err("missing pane should fail");
            match err {
                crate::Error::PaneOperation {
                    pane_id,
                    operation,
                    source: crate::error::PaneOperationSource::PaneNotFound,
                } => {
                    assert_eq!(pane_id, 99);
                    assert_eq!(operation, "inject");
                }
                other => panic!("unexpected error: {other:?}"),
            }
        });
    }

    #[test]
    fn structured_error_mock_watchdog_warning_error_reports_backend_context() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.set_watchdog_warnings(vec!["stale warning".to_string()])
                .await;
            mock.set_watchdog_warning_error(Some("socket closed".to_string()))
                .await;
            let err = mock
                .watchdog_warnings()
                .await
                .expect_err("watchdog warning probe should fail");
            match err {
                crate::Error::WatchdogWarningRead {
                    backend,
                    source: crate::error::WatchdogWarningSource::Backend(source_err),
                } => {
                    assert_eq!(backend, "mock_wezterm");
                    assert_eq!(source_err, "socket closed");
                }
                other => panic!("unexpected error: {other:?}"),
            }

            // Publishing a fresh warning snapshot is also the recovery
            // transition. Warning data and probe-error state share one lock so
            // callers can never observe a new snapshot paired with the stale
            // error (or vice versa).
            mock.set_watchdog_warnings(vec!["recovered".to_string()])
                .await;
            assert_eq!(
                mock.watchdog_warnings()
                    .await
                    .expect("recovered warning read"),
                vec!["recovered".to_string()]
            );
        });
    }

    #[test]
    fn watchdog_warnings_with_cx_forwards_through_arc_and_unified() {
        run_async_test(async {
            let concrete = Arc::new(MockWezterm::new());
            let handle: WeztermHandle = concrete;
            let unified = UnifiedClient::from_handle(
                Arc::clone(&handle),
                BackendSelection {
                    kind: BackendKind::Cli,
                    reason: "watchdog cx forwarding regression guard".to_string(),
                    compatibility: None,
                },
            );
            let cx = crate::cx::for_testing();
            cx.cancel_with(
                crate::outcome::CancelKind::User,
                Some("pre-cancel watchdog wrapper read"),
            );

            let arc_error = handle
                .watchdog_warnings_with_cx(&cx)
                .await
                .expect_err("Arc wrapper must preserve caller cancellation");
            let unified_error = unified
                .watchdog_warnings_with_cx(&cx)
                .await
                .expect_err("UnifiedClient must preserve caller cancellation");

            for error in [arc_error, unified_error] {
                assert!(
                    matches!(
                        &error,
                        crate::Error::RuntimeOperation {
                            source: crate::error::RuntimeOperationSource::Cancelled(_),
                            ..
                        }
                    ),
                    "wrapper must forward cx to the concrete warning reader: {error:?}"
                );
            }
        });
    }

    #[test]
    fn mock_spawn_creates_pane() {
        run_async_test(async {
            let mock = MockWezterm::new();
            let id = mock.spawn(Some("/tmp"), None).await.unwrap();
            assert_eq!(mock.pane_count().await, 1);

            let pane = mock.get_pane(id).await.unwrap();
            assert_eq!(pane.cwd.as_deref(), Some("/tmp"));
        });
    }

    #[test]
    fn mock_kill_pane_removes() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.add_default_pane(0).await;
            assert_eq!(mock.pane_count().await, 1);

            mock.kill_pane(0).await.unwrap();
            assert_eq!(mock.pane_count().await, 0);
        });
    }

    #[test]
    fn mock_activate_pane() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.add_default_pane(0).await;
            mock.add_default_pane(1).await;

            mock.activate_pane(1).await.unwrap();

            let p0 = mock.pane_state(0).await.unwrap();
            let p1 = mock.pane_state(1).await.unwrap();
            assert!(!p0.is_active);
            assert!(p1.is_active);
        });
    }

    #[test]
    fn mock_missing_activation_preserves_active_pane() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.add_default_pane(0).await;
            mock.add_default_pane(1).await;

            mock.activate_pane(99)
                .await
                .expect_err("missing activation target must fail");

            assert!(mock.pane_state(0).await.expect("pane zero").is_active);
            assert!(!mock.pane_state(1).await.expect("pane one").is_active);
        });
    }

    #[test]
    fn mock_zoom_pane() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.add_default_pane(0).await;

            mock.zoom_pane(0, true).await.unwrap();
            let state = mock.pane_state(0).await.unwrap();
            assert!(state.is_zoomed);

            mock.zoom_pane(0, false).await.unwrap();
            let state = mock.pane_state(0).await.unwrap();
            assert!(!state.is_zoomed);
        });
    }

    #[test]
    fn mock_clear_screen() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.add_default_pane(0).await;
            mock.inject_output(0, "some text").await.unwrap();
            mock.inject(0, MockEvent::ClearScreen).await.unwrap();

            let text = mock.get_text(0, false).await.unwrap();
            assert_eq!(text, "");
        });
    }

    #[test]
    fn mock_pane_not_found() {
        run_async_test(async {
            let mock = MockWezterm::new();
            assert!(mock.get_text(99, false).await.is_err());
            assert!(mock.send_text(99, "x").await.is_err());
            assert!(mock.inject_output(99, "x").await.is_err());
        });
    }

    #[test]
    fn mock_explicit_cx_paths_return_cancellation_without_mutation() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.add_default_pane(0).await;
            mock.add_default_pane(1).await;
            mock.inject_output(0, "original").await.expect("seed pane");
            let cx = crate::cx::for_testing();
            cx.cancel_with(
                crate::outcome::CancelKind::User,
                Some("pre-cancel mock lock path test"),
            );

            let errors = vec![
                mock.list_panes_with_cx(&cx)
                    .await
                    .expect_err("cancelled list must fail"),
                mock.get_pane_with_cx(&cx, 0)
                    .await
                    .expect_err("cancelled pane read must fail"),
                mock.get_text_with_cx(&cx, 0, false)
                    .await
                    .expect_err("cancelled text read must fail"),
                mock.get_semantic_zones_with_cx(&cx, 0)
                    .await
                    .expect_err("cancelled semantic read must fail"),
                mock.send_text_with_cx(&cx, 0, "mutated")
                    .await
                    .expect_err("cancelled send must fail"),
                mock.send_text_no_paste_with_cx(&cx, 0, "mutated")
                    .await
                    .expect_err("cancelled no-paste send must fail"),
                mock.send_text_with_options_with_cx(&cx, 0, "mutated", true, true)
                    .await
                    .expect_err("cancelled optioned send must fail"),
                mock.send_control_with_cx(&cx, 0, "\x03")
                    .await
                    .expect_err("cancelled control send must fail"),
                mock.send_ctrl_c_with_cx(&cx, 0)
                    .await
                    .expect_err("cancelled ctrl-c must fail"),
                mock.send_ctrl_d_with_cx(&cx, 0)
                    .await
                    .expect_err("cancelled ctrl-d must fail"),
                mock.spawn_with_cx(&cx, None, None)
                    .await
                    .expect_err("cancelled spawn must fail"),
                mock.spawn_targeted_with_cx(&cx, None, None, SpawnTarget::default())
                    .await
                    .expect_err("cancelled targeted spawn must fail"),
                mock.split_pane_with_cx(&cx, 0, SplitDirection::Right, None, None)
                    .await
                    .expect_err("cancelled split must fail"),
                mock.activate_pane_with_cx(&cx, 1)
                    .await
                    .expect_err("cancelled activation must fail"),
                mock.get_pane_direction_with_cx(&cx, 0, MoveDirection::Right)
                    .await
                    .expect_err("cancelled direction query must fail"),
                mock.kill_pane_with_cx(&cx, 0)
                    .await
                    .expect_err("cancelled pane close must fail"),
                mock.zoom_pane_with_cx(&cx, 0, true)
                    .await
                    .expect_err("cancelled zoom must fail"),
                mock.pane_tiered_scrollback_summary_with_cx(&cx, 0)
                    .await
                    .expect_err("cancelled scrollback summary must fail"),
                mock.watchdog_warnings_with_cx(&cx)
                    .await
                    .expect_err("cancelled warning read must fail"),
                mock.inject_with_cx(&cx, 0, MockEvent::ClearScreen)
                    .await
                    .expect_err("cancelled injection must fail"),
                mock.add_default_pane_with_cx(&cx, 2)
                    .await
                    .expect_err("cancelled pane insertion must fail"),
                mock.pane_state_with_cx(&cx, 0)
                    .await
                    .expect_err("cancelled pane-state read must fail"),
                mock.pane_count_with_cx(&cx)
                    .await
                    .expect_err("cancelled pane-count read must fail"),
                mock.set_watchdog_warnings_with_cx(&cx, vec!["must not publish".to_string()])
                    .await
                    .expect_err("cancelled warning update must fail"),
                mock.set_watchdog_warning_error_with_cx(&cx, Some("must not publish".to_string()))
                    .await
                    .expect_err("cancelled warning-error update must fail"),
            ];

            for error in errors {
                assert!(
                    matches!(
                        &error,
                        crate::Error::RuntimeOperation {
                            source: crate::error::RuntimeOperationSource::Cancelled(_),
                            ..
                        }
                    ),
                    "lock cancellation must remain typed: {error:?}"
                );
            }

            assert_eq!(
                mock.pane_count().await,
                2,
                "cancelled writes must not add or remove panes"
            );
            assert_eq!(
                mock.get_text(0, false)
                    .await
                    .expect("pane remains readable"),
                "original",
                "cancelled send/injection must not mutate pane content"
            );
            let pane_zero = mock.pane_state(0).await.expect("pane zero remains");
            let pane_one = mock.pane_state(1).await.expect("pane one remains");
            assert!(
                pane_zero.is_active,
                "cancelled activation must preserve active pane"
            );
            assert!(
                !pane_zero.is_zoomed,
                "cancelled zoom must preserve zoom state"
            );
            assert!(
                !pane_one.is_active,
                "cancelled activation must not select pane one"
            );
            assert_eq!(
                mock.next_pane_id.load(Ordering::SeqCst),
                2,
                "cancelled spawn/split/add must not consume pane ids"
            );
            assert!(
                mock.watchdog_warnings()
                    .await
                    .expect("warnings remain readable")
                    .is_empty(),
                "cancelled watchdog updates must not publish"
            );
        });
    }

    #[test]
    fn mock_split_pane_creates_new() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.add_default_pane(0).await;

            let new_id = mock
                .split_pane(0, SplitDirection::Right, None, None)
                .await
                .unwrap();
            assert_eq!(mock.pane_count().await, 2);
            assert_ne!(new_id, 0);
        });
    }

    #[test]
    fn mock_manual_max_pane_id_exhausts_future_pane_allocations() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.add_pane(MockPane {
                pane_id: u64::MAX,
                window_id: 0,
                tab_id: 0,
                title: "max".to_string(),
                domain: "local".to_string(),
                cwd: "/home/user".to_string(),
                is_active: false,
                is_zoomed: false,
                cols: 80,
                rows: 24,
                content: String::new(),
            })
            .await;

            assert_eq!(
                mock.next_pane_id.load(std::sync::atomic::Ordering::SeqCst),
                u64::MAX
            );
            let err = mock.spawn(None, None).await.unwrap_err().to_string();
            assert!(
                err.contains("mock pane id space exhausted"),
                "unexpected error: {err}"
            );
        });
    }

    #[test]
    fn mock_existing_max_window_id_exhausts_future_window_allocations() {
        run_async_test(async {
            let mock = MockWezterm::new();

            let pane_id = mock
                .spawn_targeted(
                    None,
                    None,
                    SpawnTarget {
                        window_id: Some(u64::MAX),
                        new_window: false,
                    },
                )
                .await
                .unwrap();
            let pane = mock.pane_state(pane_id).await.unwrap();
            assert_eq!(pane.window_id, u64::MAX);
            assert_eq!(
                mock.next_window_id
                    .load(std::sync::atomic::Ordering::SeqCst),
                u64::MAX
            );

            let err = mock
                .spawn_targeted(
                    None,
                    None,
                    SpawnTarget {
                        window_id: None,
                        new_window: true,
                    },
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("mock window id space exhausted"),
                "unexpected error: {err}"
            );
        });
    }

    #[test]
    fn mock_spawn_id_exhaustion_is_atomic() {
        run_async_test(async {
            let new_window_mock = MockWezterm::new();
            new_window_mock
                .next_tab_id
                .store(u64::MAX, Ordering::SeqCst);
            let cx = crate::cx::for_request();

            let error = new_window_mock
                .spawn_targeted_with_cx(
                    &cx,
                    None,
                    None,
                    SpawnTarget {
                        window_id: None,
                        new_window: true,
                    },
                )
                .await
                .expect_err("tab exhaustion must reject the complete spawn");
            assert!(
                error.to_string().contains("mock tab id space exhausted"),
                "unexpected error: {error}"
            );
            assert_eq!(
                new_window_mock.next_pane_id.load(Ordering::SeqCst),
                0,
                "failed spawn must not consume a pane id"
            );
            assert_eq!(
                new_window_mock.next_window_id.load(Ordering::SeqCst),
                0,
                "failed spawn must not consume a window id"
            );
            assert_eq!(new_window_mock.pane_count().await, 0);

            let existing_window_mock = MockWezterm::new();
            existing_window_mock
                .next_tab_id
                .store(u64::MAX, Ordering::SeqCst);
            existing_window_mock
                .spawn_targeted(
                    None,
                    None,
                    SpawnTarget {
                        window_id: Some(41),
                        new_window: false,
                    },
                )
                .await
                .expect_err("tab exhaustion must reject an existing-window spawn");
            assert_eq!(
                existing_window_mock.next_window_id.load(Ordering::SeqCst),
                0,
                "failed spawn must not mark the requested window id as consumed"
            );
            assert_eq!(
                existing_window_mock.next_pane_id.load(Ordering::SeqCst),
                0,
                "failed spawn must not consume a pane id"
            );
            assert_eq!(existing_window_mock.pane_count().await, 0);
        });
    }

    #[test]
    fn mock_as_wezterm_handle() {
        run_async_test(async {
            // Verify MockWezterm works as a WeztermHandle (Arc<dyn WeztermInterface>)
            let mock = MockWezterm::new();
            mock.add_default_pane(0).await;
            mock.inject_output(0, "test").await.unwrap();

            let handle: WeztermHandle = std::sync::Arc::new(mock);
            let text = handle.get_text(0, false).await.unwrap();
            assert_eq!(text, "test");
        });
    }

    #[test]
    fn mock_pane_content_isolation() {
        run_async_test(async {
            // Content in one pane doesn't leak to another
            let mock = MockWezterm::new();
            mock.add_default_pane(0).await;
            mock.add_default_pane(1).await;

            mock.inject_output(0, "pane-zero-only").await.unwrap();
            mock.inject_output(1, "pane-one-only").await.unwrap();

            let t0 = mock.get_text(0, false).await.unwrap();
            let t1 = mock.get_text(1, false).await.unwrap();
            assert!(t0.contains("pane-zero-only"));
            assert!(!t0.contains("pane-one-only"));
            assert!(t1.contains("pane-one-only"));
            assert!(!t1.contains("pane-zero-only"));
        });
    }

    #[test]
    fn mock_pane_size_via_state() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.add_default_pane(0).await;

            let state = mock.pane_state(0).await.unwrap();
            assert_eq!(state.cols, 80);
            assert_eq!(state.rows, 24);

            // After resize
            mock.inject(0, MockEvent::Resize(200, 50)).await.unwrap();
            let state = mock.pane_state(0).await.unwrap();
            assert_eq!(state.cols, 200);
            assert_eq!(state.rows, 50);
        });
    }

    #[test]
    fn mock_multiple_appends_accumulate() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.add_default_pane(0).await;

            mock.inject_output(0, "a").await.unwrap();
            mock.inject_output(0, "b").await.unwrap();
            mock.inject_output(0, "c").await.unwrap();

            let text = mock.get_text(0, false).await.unwrap();
            assert_eq!(text, "abc");
        });
    }

    #[test]
    fn mock_spawn_multiple_gets_unique_ids() {
        run_async_test(async {
            let mock = MockWezterm::new();
            let id1 = mock.spawn(None, None).await.unwrap();
            let id2 = mock.spawn(None, None).await.unwrap();
            let id3 = mock.spawn(None, None).await.unwrap();

            assert_ne!(id1, id2);
            assert_ne!(id2, id3);
            assert_eq!(mock.pane_count().await, 3);
        });
    }

    #[test]
    fn mock_kill_nonexistent_pane_reports_pane_not_found() {
        run_async_test(async {
            let mock = MockWezterm::new();
            let error = mock
                .kill_pane(99)
                .await
                .expect_err("missing pane close must not claim success");
            assert!(matches!(
                error,
                crate::Error::Wezterm(WeztermError::PaneNotFound(99))
            ));
        });
    }

    #[test]
    fn mock_split_requires_existing_parent() {
        run_async_test(async {
            let mock = MockWezterm::new();
            assert!(
                mock.split_pane(99, SplitDirection::Right, None, None)
                    .await
                    .is_err()
            );
        });
    }

    #[test]
    fn mock_new_window_spawn_does_not_reuse_default_window_id() {
        run_async_test(async {
            let mock = MockWezterm::new();
            let first = mock.spawn(None, None).await.unwrap();
            let second = mock
                .spawn_targeted(
                    None,
                    None,
                    SpawnTarget {
                        window_id: None,
                        new_window: true,
                    },
                )
                .await
                .unwrap();

            let first_state = mock.pane_state(first).await.unwrap();
            let second_state = mock.pane_state(second).await.unwrap();
            assert_ne!(first_state.window_id, second_state.window_id);
        });
    }
}

// ---------------------------------------------------------------------------
// UnifiedClient tests (wa-nu4.4.1.3)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod unified_tests {
    use super::*;
    #[cfg(all(feature = "vendored", unix))]
    use std::os::unix::fs::symlink;
    #[cfg(unix)]
    use std::os::unix::net::UnixListener;

    fn inputs(
        feature_enabled: bool,
        allow: bool,
        message: &str,
        socket: bool,
    ) -> BackendSelectionInputs {
        BackendSelectionInputs {
            vendored_feature_enabled: feature_enabled,
            allow_vendored: allow,
            compat_message: message.to_string(),
            compat_json: Some(serde_json::json!({
                "status": if allow { "matched" } else { "incompatible" },
                "message": message,
            })),
            socket_discovered: socket,
        }
    }

    #[test]
    fn select_vendored_when_all_conditions_met() {
        let inp = inputs(true, true, "commit matches vendored build", true);
        let sel = evaluate_backend_selection(&inp);
        assert_eq!(sel.kind, BackendKind::Vendored);
        assert!(sel.reason.contains("vendored backend selected"));
        assert!(sel.compatibility.is_some());
    }

    #[test]
    fn select_cli_when_feature_disabled() {
        let inp = inputs(false, false, "vendored feature not enabled", true);
        let sel = evaluate_backend_selection(&inp);
        assert_eq!(sel.kind, BackendKind::Cli);
        assert!(sel.reason.contains("not enabled"));
    }

    #[test]
    fn select_cli_when_incompatible() {
        let inp = inputs(
            true,
            false,
            "local commit deadbeef does not match vendored abcdef12",
            true,
        );
        let sel = evaluate_backend_selection(&inp);
        assert_eq!(sel.kind, BackendKind::Cli);
        assert!(sel.reason.contains("disallowed"));
    }

    #[test]
    fn select_cli_when_socket_not_found() {
        let inp = inputs(true, true, "commit matches vendored build", false);
        let sel = evaluate_backend_selection(&inp);
        assert_eq!(sel.kind, BackendKind::Cli);
        assert!(sel.reason.contains("socket not discovered"));
    }

    #[test]
    fn mux_socket_path_rejects_regular_files() {
        let file = tempfile::NamedTempFile::new().expect("temp file");
        assert!(!mux_socket_path_is_usable(file.path()));
        let dir = tempfile::tempdir().expect("temp dir");
        assert!(!mux_socket_path_is_usable(dir.path()));
        assert!(!mux_socket_path_is_usable(&dir.path().join("missing.sock")));
    }

    #[cfg(windows)]
    #[test]
    fn mux_socket_path_accepts_windows_af_unix_socket() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket_path = dir.path().join("mux.sock");
        let _listener = frankenterm_uds::UnixListener::bind(&socket_path).expect("unix socket");
        assert!(mux_socket_path_is_usable(&socket_path));
    }

    #[cfg(unix)]
    #[test]
    fn mux_socket_path_accepts_unix_socket() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket_path = dir.path().join("mux.sock");
        let _listener = UnixListener::bind(&socket_path).expect("unix socket");
        assert!(mux_socket_path_is_usable(&socket_path));
    }

    #[test]
    fn rank_mux_socket_candidates_honors_source_order() {
        use std::path::PathBuf;

        let all = MuxSocketCandidates {
            explicit_config: Some(PathBuf::from("/c")),
            environment: Some(PathBuf::from("/e")),
            gui_published: Some(PathBuf::from("/p")),
            gui_instances: vec![PathBuf::from("/i1"), PathBuf::from("/i2")],
            config_unix_domain: Some(PathBuf::from("/u")),
            default_unix_domain: Some(PathBuf::from("/d")),
        };
        let expect = |candidates: &MuxSocketCandidates, path: &str, source: MuxSocketSource| {
            assert_eq!(
                rank_mux_socket_candidates(candidates),
                Some(DiscoveredMuxSocket {
                    path: PathBuf::from(path),
                    source,
                }),
                "expected {source} to win"
            );
        };

        expect(&all, "/c", MuxSocketSource::ExplicitConfig);
        let mut candidates = all.clone();
        candidates.explicit_config = None;
        expect(&candidates, "/e", MuxSocketSource::Environment);
        candidates.environment = None;
        expect(&candidates, "/p", MuxSocketSource::GuiPublished);
        candidates.gui_published = None;
        expect(&candidates, "/i1", MuxSocketSource::GuiInstance);
        candidates.gui_instances.clear();
        expect(&candidates, "/u", MuxSocketSource::ConfigUnixDomain);
        candidates.config_unix_domain = None;
        expect(&candidates, "/d", MuxSocketSource::DefaultUnixDomain);
        candidates.default_unix_domain = None;
        assert_eq!(rank_mux_socket_candidates(&candidates), None);
        assert_eq!(
            rank_mux_socket_candidates(&MuxSocketCandidates::default()),
            None
        );
    }

    #[test]
    fn rank_mux_socket_candidates_exhaustive_presence_picks_highest_present() {
        use std::path::PathBuf;

        // Every present/absent combination of the single-path sources, with
        // 0..=3 GUI instances: the winner is the first present source in
        // MuxSocketSource::ALL order and its reported path is that source's.
        for mask in 0u8..32 {
            for instances in 0..=3usize {
                let bit = |n: u8| (mask >> n) & 1 == 1;
                let path = |label: &str| Some(PathBuf::from(format!("/{label}")));
                let candidates = MuxSocketCandidates {
                    explicit_config: bit(0).then(|| path("c")).flatten(),
                    environment: bit(1).then(|| path("e")).flatten(),
                    gui_published: bit(2).then(|| path("p")).flatten(),
                    gui_instances: (0..instances)
                        .map(|i| PathBuf::from(format!("/i{i}")))
                        .collect(),
                    config_unix_domain: bit(3).then(|| path("u")).flatten(),
                    default_unix_domain: bit(4).then(|| path("d")).flatten(),
                };
                let present = [
                    (bit(0), "/c", MuxSocketSource::ExplicitConfig),
                    (bit(1), "/e", MuxSocketSource::Environment),
                    (bit(2), "/p", MuxSocketSource::GuiPublished),
                    (instances > 0, "/i0", MuxSocketSource::GuiInstance),
                    (bit(3), "/u", MuxSocketSource::ConfigUnixDomain),
                    (bit(4), "/d", MuxSocketSource::DefaultUnixDomain),
                ];
                let expected = present.iter().find(|(is_present, _, _)| *is_present).map(
                    |(_, path, source)| DiscoveredMuxSocket {
                        path: PathBuf::from(path),
                        source: *source,
                    },
                );
                assert_eq!(
                    rank_mux_socket_candidates(&candidates),
                    expected,
                    "mask {mask:05b}, {instances} gui instance(s)"
                );
            }
        }
    }

    #[test]
    fn mux_socket_source_labels_are_stable_and_ordered() {
        let labels: Vec<&str> = MuxSocketSource::ALL
            .iter()
            .map(|source| source.as_str())
            .collect();
        assert_eq!(
            labels,
            [
                "explicit_config",
                "environment",
                "gui_published",
                "gui_instance",
                "config_unix_domain",
                "default_unix_domain",
            ]
        );
        assert_eq!(
            serde_json::to_value(MuxSocketSource::GuiPublished).expect("serialize"),
            serde_json::json!("gui_published")
        );
        assert_eq!(MuxSocketSource::GuiInstance.to_string(), "gui_instance");
        let socket = DiscoveredMuxSocket {
            path: std::path::PathBuf::from("/tmp/frankenterm-gui-sock-1"),
            source: MuxSocketSource::GuiPublished,
        };
        let round_trip: DiscoveredMuxSocket =
            serde_json::from_value(serde_json::to_value(&socket).expect("serialize"))
                .expect("deserialize");
        assert_eq!(round_trip, socket);
    }

    /// A socket file nobody accepts stream connections on, as a GUI instance
    /// leaves behind when it exits. A dropped stream listener cannot stand in
    /// for it: a child forked by a concurrent test holds a copy of the
    /// listening descriptor until it execs, so the "stale" socket can still
    /// accept a connection. A datagram socket refuses stream connections
    /// whoever holds its descriptor.
    #[cfg(all(feature = "vendored", unix))]
    fn bind_refusing_socket_file(path: &std::path::Path) {
        drop(std::os::unix::net::UnixDatagram::bind(path).expect("bind stale socket file"));
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn gui_socket_candidates_advertise_only_live_sockets() {
        let dir = tempfile::tempdir().expect("temp dir");
        let class = "test.frankenterm.class";
        // Live GUI instance: a listener is bound for the whole test.
        let live = ::config::gui_socket::gui_socket_path_for_pid_in(dir.path(), 4242);
        let _live_listener = UnixListener::bind(&live).expect("bind live");
        // Stale GUI instance: the socket file lingers after its owner exits.
        let stale = ::config::gui_socket::gui_socket_path_for_pid_in(dir.path(), 7);
        bind_refusing_socket_file(&stale);
        assert!(
            stale.exists(),
            "stale socket file must linger for this test"
        );
        // The GUI published the live instance for this class.
        symlink(
            &live,
            ::config::gui_socket::published_gui_sock_path_in(dir.path(), class),
        )
        .expect("publish symlink");

        let (published, instances) = gui_socket_candidates_in(dir.path(), class);
        assert_eq!(published.as_deref(), Some(live.as_path()));
        assert_eq!(instances, vec![live.clone()]);

        let discovered = rank_mux_socket_candidates(&MuxSocketCandidates {
            gui_published: published,
            gui_instances: instances,
            ..MuxSocketCandidates::default()
        })
        .expect("live GUI socket is discoverable");
        assert_eq!(discovered.path, live);
        assert_eq!(discovered.source, MuxSocketSource::GuiPublished);
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn gui_socket_candidates_reject_stale_and_dangling_published_links() {
        let dir = tempfile::tempdir().expect("temp dir");
        let class = "test.frankenterm.class";
        let stale = ::config::gui_socket::gui_socket_path_for_pid_in(dir.path(), 9);
        bind_refusing_socket_file(&stale);
        symlink(
            &stale,
            ::config::gui_socket::published_gui_sock_path_in(dir.path(), class),
        )
        .expect("publish stale symlink");
        symlink(
            dir.path().join("missing"),
            ::config::gui_socket::published_gui_sock_path_in(dir.path(), "other.class"),
        )
        .expect("publish dangling symlink");

        assert_eq!(
            gui_socket_candidates_in(dir.path(), class),
            (None, Vec::new())
        );
        assert_eq!(
            gui_socket_candidates_in(dir.path(), "other.class"),
            (None, Vec::new())
        );
        assert_eq!(
            gui_socket_candidates_in(dir.path(), "never.published"),
            (None, Vec::new())
        );
    }

    #[cfg(all(feature = "vendored", unix))]
    #[test]
    fn gui_socket_candidates_with_long_runtime_dir_resolves_and_discovers() {
        let dir = tempfile::tempdir().expect("temp dir");
        let long_parent = dir
            .path()
            .join("deep_test_nesting_layer_intended_to_simulate_a_long_home_directory_path_exceeding_sun_len");
        let long_runtime = long_parent.join(".local/share/frankenterm");
        let class = "test.frankenterm.long_root_class";

        let live = ::config::gui_socket::gui_socket_path_for_pid_in(&long_runtime, 54321);
        assert!(
            live.as_os_str().len() <= ::config::gui_socket::MAX_SUN_PATH_LEN,
            "bounded live socket path {} must fit within MAX_SUN_PATH_LEN",
            live.display()
        );

        let parent = live.parent().expect("live socket parent dir");
        ::config::create_user_owned_dirs(parent).expect("create bounded parent dir");

        let live_listener =
            UnixListener::bind(&live).expect("bind live listener under bounded dir");

        let pub_path = ::config::gui_socket::published_gui_sock_path_in(&long_runtime, class);
        symlink(&live, &pub_path).expect("publish symlink");

        let (published, instances) = gui_socket_candidates_in(&long_runtime, class);
        assert_eq!(published.as_deref(), Some(live.as_path()));
        assert_eq!(instances, vec![live.clone()]);

        drop(live_listener);
        std::fs::remove_file(&pub_path).ok();
        std::fs::remove_file(&live).ok();
        std::fs::remove_dir(parent).ok();
    }

    #[test]
    fn select_vendored_compatible_with_socket() {
        let inp = inputs(
            true,
            true,
            "local version unavailable; assuming compatible",
            true,
        );
        let sel = evaluate_backend_selection(&inp);
        assert_eq!(sel.kind, BackendKind::Vendored);
    }

    /// GH #78 regression: a stock install with no external WezTerm binary
    /// (only the FrankenTerm build itself) must select the vendored backend
    /// when a mux socket is discovered — no explicit `mux_socket_path`
    /// override is required.
    #[cfg(feature = "vendored")]
    #[test]
    fn missing_local_wezterm_cli_selects_vendored_backend() {
        let report = crate::vendored::compatibility_report_with(
            crate::vendored::VendoredWeztermMetadata {
                commit: Some("abcdef12".to_string()),
                version: Some("frankenterm-test".to_string()),
                source: None,
                enabled: true,
            },
            None,
        );

        let (allow_vendored, compat_message, compat_json) =
            compatibility_inputs_for_backend_selection(&report);

        assert!(allow_vendored);
        assert!(compat_message.contains("no external WezTerm CLI found"));
        let sel = evaluate_backend_selection(&BackendSelectionInputs {
            vendored_feature_enabled: true,
            allow_vendored,
            compat_message,
            compat_json,
            socket_discovered: true,
        });
        assert_eq!(sel.kind, BackendKind::Vendored);
    }

    /// GH #78 regression: a mismatched external `wezterm` CLI no longer
    /// forces the stale CLI backend; the vendored backend is selected and the
    /// connect-time codec handshake is the authoritative compatibility gate.
    #[cfg(feature = "vendored")]
    #[test]
    fn mismatched_external_wezterm_cli_still_selects_vendored_backend() {
        let local = crate::vendored::WeztermVersion::parse("wezterm 20240203-110809-5046fc22");
        let report = crate::vendored::compatibility_report_with(
            crate::vendored::VendoredWeztermMetadata {
                commit: Some("3ebd6056602f9a043ea9da280432b8078c9c4cd0".to_string()),
                version: Some("frankenterm-test".to_string()),
                source: None,
                enabled: true,
            },
            Some(&local),
        );

        let (allow_vendored, compat_message, compat_json) =
            compatibility_inputs_for_backend_selection(&report);

        assert!(allow_vendored);
        let sel = evaluate_backend_selection(&BackendSelectionInputs {
            vendored_feature_enabled: true,
            allow_vendored,
            compat_message,
            compat_json,
            socket_discovered: true,
        });
        assert_eq!(sel.kind, BackendKind::Vendored);
    }

    #[test]
    fn backend_kind_display() {
        assert_eq!(format!("{}", BackendKind::Cli), "cli");
        assert_eq!(format!("{}", BackendKind::Vendored), "vendored");
    }

    #[test]
    fn backend_kind_serde_roundtrip() {
        let json = serde_json::to_string(&BackendKind::Vendored).unwrap();
        assert_eq!(json, r#""vendored""#);
        let back: BackendKind = serde_json::from_str(&json).unwrap();
        assert_eq!(back, BackendKind::Vendored);
    }

    #[test]
    fn backend_selection_serializes() {
        let inp = inputs(true, true, "matched", true);
        let sel = evaluate_backend_selection(&inp);
        let json = serde_json::to_value(&sel).expect("should serialize");
        assert_eq!(json["kind"], "vendored");
        assert!(
            json["reason"]
                .as_str()
                .unwrap()
                .contains("vendored backend selected")
        );
        assert!(json["compatibility"].is_object());
    }

    #[test]
    fn backend_selection_without_compat_json() {
        let inp = BackendSelectionInputs {
            vendored_feature_enabled: false,
            allow_vendored: false,
            compat_message: "no vendored".to_string(),
            compat_json: None,
            socket_discovered: false,
        };
        let sel = evaluate_backend_selection(&inp);
        assert_eq!(sel.kind, BackendKind::Cli);
        // compatibility should be omitted in JSON (skip_serializing_if)
        let json = serde_json::to_value(&sel).unwrap();
        assert!(json.get("compatibility").is_none());
    }

    #[test]
    fn unified_client_cli_delegates_to_mock() {
        let mock = MockWezterm::new();
        let handle: WeztermHandle = Arc::new(mock);
        let sel = BackendSelection {
            kind: BackendKind::Cli,
            reason: "test".to_string(),
            compatibility: None,
        };
        let unified = UnifiedClient::from_handle(handle, sel);
        assert_eq!(unified.selection().kind, BackendKind::Cli);
        assert_eq!(unified.selection().reason, "test");
    }

    fn run_async_test<F>(future: F)
    where
        F: std::future::Future<Output = ()>,
    {
        use crate::runtime_async::CompatRuntime;
        let runtime = crate::runtime_async::RuntimeBuilder::current_thread()
            .enable_all()
            .build()
            .expect("failed to build wezterm test runtime");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(future);
        }));
        crate::runtime_async::test_support::finish_test_runtime(runtime, result);
    }

    #[test]
    fn unified_client_get_text_delegates() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.add_default_pane(0).await;
            mock.inject_output(0, "hello from unified").await.unwrap();

            let handle: WeztermHandle = Arc::new(mock);
            let sel = BackendSelection {
                kind: BackendKind::Cli,
                reason: "test".to_string(),
                compatibility: None,
            };
            let unified = UnifiedClient::from_handle(handle, sel);
            let text = unified.get_text(0, false).await.unwrap();
            assert_eq!(text, "hello from unified");
        });
    }

    #[test]
    fn unified_client_send_text_delegates() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.add_default_pane(0).await;

            let handle: WeztermHandle = Arc::new(mock);
            let sel = BackendSelection {
                kind: BackendKind::Cli,
                reason: "test".to_string(),
                compatibility: None,
            };
            let unified = UnifiedClient::from_handle(handle, sel);
            unified.send_text(0, "cmd\n").await.unwrap();
            let text = unified.get_text(0, false).await.unwrap();
            assert_eq!(text, "cmd\n");
        });
    }

    #[test]
    fn unified_client_list_panes_delegates() {
        run_async_test(async {
            let mock = MockWezterm::new();
            mock.add_default_pane(0).await;
            mock.add_default_pane(1).await;

            let handle: WeztermHandle = Arc::new(mock);
            let sel = BackendSelection {
                kind: BackendKind::Vendored,
                reason: "test".to_string(),
                compatibility: None,
            };
            let unified = UnifiedClient::from_handle(handle, sel);
            let panes = unified.list_panes().await.unwrap();
            assert_eq!(panes.len(), 2);
        });
    }

    #[test]
    fn mock_tiered_scrollback_summary_reports_unavailable() {
        run_async_test(async {
            let mock = MockWezterm::new();
            let err = mock
                .pane_tiered_scrollback_summary(7)
                .await
                .expect_err("mock backend should not silently hide missing telemetry");
            assert!(err.to_string().contains("mock backend"));
        });
    }

    #[test]
    fn failing_mock_tiered_scrollback_summary_times_out() {
        run_async_test(async {
            let mock = FailingMockWezterm;
            let err = mock
                .pane_tiered_scrollback_summary(7)
                .await
                .expect_err("failing mock should preserve timeout semantics");
            assert!(err.to_string().contains("timed out"));
        });
    }

    #[test]
    fn build_unified_client_returns_cli_without_vendored_feature() {
        let config = crate::config::Config::default();
        let client = build_unified_client_with_cli_override(&config, false);
        if !cfg!(feature = "vendored") {
            assert_eq!(client.selection().kind, BackendKind::Cli);
        }
    }

    #[cfg(unix)]
    #[test]
    fn explicit_cli_override_prevents_live_socket_selection_until_cleared() {
        let directory = tempfile::tempdir().expect("socket fixture directory");
        let socket = directory.path().join("mux.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket)
            .expect("bind live mux discovery fixture");
        let mut config = crate::config::Config::default();
        config.vendored.mux_socket_path = Some(socket.to_string_lossy().into_owned());
        // Inject the override snapshot to avoid racing unrelated global-override
        // users in the parallel unit suite. Both branches use production selection.
        let overridden = build_unified_client_with_cli_override(&config, true);
        assert_eq!(overridden.selection().kind, BackendKind::Cli);
        assert!(overridden.discovered_socket().is_none());

        let restored = build_unified_client_with_cli_override(&config, false);
        assert_eq!(
            restored.discovered_socket().map(|selected| &selected.path),
            Some(&socket),
            "clearing the override must restore live socket discovery"
        );
    }

    #[test]
    fn build_unified_client_enables_sharding_when_configured() {
        let mut config = crate::config::Config::default();
        config.vendored.sharding.enabled = true;
        config.vendored.sharding.socket_paths = vec![
            "/tmp/ft-shard-0.sock".to_string(),
            "/tmp/ft-shard-1.sock".to_string(),
        ];

        // This selection-policy test requires no override; unrelated parallel
        // fixtures may install the process-wide CLI override while it runs.
        let client = build_unified_client_with_cli_override(&config, false);
        assert!(
            client
                .selection()
                .reason
                .contains("sharding enabled with 2 sockets")
        );
    }

    #[test]
    fn unified_client_cli_constructor() {
        let unified = UnifiedClient::cli();
        assert_eq!(unified.selection().kind, BackendKind::Cli);
        assert!(unified.selection().reason.contains("explicit CLI"));
    }
}
