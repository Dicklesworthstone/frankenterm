//! Host mux event bus and permission-checked scripting bridge (GH #176 / ft-rxk40).
//!
//! Connects a running [`mux::Mux`] instance and [`config`] reload lifecycle to
//! `frankenterm-scripting` (`ScriptingDispatcher`, `WasmEngine`, `LuaEngine`)
//! while keeping the portable `mux` crate itself independent of host discovery
//! and scripting runtimes.
//!
//! Key guarantees:
//! - **Native → WASM → Lua priority ordering**: native Rust handlers registered
//!   on `mux.event_bus()` run at [`mux::events::HandlerPriority::Native`],
//!   followed by WASM (`HandlerPriority::Wasm`) and Lua (`HandlerPriority::Lua`).
//! - **No duplicate legacy delivery**: while attached, `mux` marks
//!   `typed_event_bus_owns_legacy_delivery(true)` so legacy script callback paths
//!   do not deliver duplicate events.
//! - **Manifest-derived capability enforcement**: every WASM extension gets a
//!   per-extension `SandboxEnforcer` constructed from its manifest `[permissions]`
//!   before `frankenterm::ft_*` host calls are registered; denied calls record
//!   audited denials with zero terminal side effects.
//! - **Transactional generation reload**: `reload_wasm_extensions` stages and
//!   validates every manifest and WASM module before swapping generations; a
//!   failed reload leaves the previous `active_generation` unambiguously intact.
//! - **Bounded backlog and stall/trap isolation**: in `BoundedBackground` mode
//!   (the production default), scripting dispatch runs on a dedicated worker fed
//!   by a bounded queue so stalling or trapping handlers never block live PTY
//!   input or grow memory unboundedly.
//! - **Scripting-disabled builds**: when compiled without the `scripting`
//!   feature, [`HostScriptingBridge`] compiles with zero `frankenterm-scripting`
//!   dependency while keeping native `mux.event_bus()` and config-reload wiring
//!   operational.

use anyhow::Result;
use mux::Mux;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

#[cfg(feature = "scripting")]
use anyhow::Context;
#[cfg(feature = "scripting-lua")]
use frankenterm_scripting::LuaEngine;
#[cfg(feature = "scripting")]
use frankenterm_scripting::{
    Action, AuditTrail, ScriptingDispatcher, ScriptingEngine, frankenterm_dynamic::Value,
};
#[cfg(feature = "scripting-wasm")]
use frankenterm_scripting::{ExtensionId, ExtensionManifest, WasmEngine, WasmEngineConfig};
#[cfg(any(feature = "scripting-wasm", feature = "scripting-lua"))]
use frankenterm_scripting::{HookHandler, HookId};

#[cfg(feature = "scripting-wasm")]
use std::collections::HashSet;
#[cfg(feature = "scripting")]
use std::collections::{BTreeMap, VecDeque};
#[cfg(feature = "scripting")]
use std::sync::{Condvar, Mutex};
#[cfg(feature = "scripting")]
use std::thread::JoinHandle;
#[cfg(feature = "scripting")]
use std::time::Instant;

/// How scripting tiers execute relative to `mux.event_bus().fire(...)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostScriptingDispatchMode {
    /// Invoke WASM (`HandlerPriority::Wasm`) then Lua (`HandlerPriority::Lua`)
    /// synchronously in strict priority order on the typed mux event bus.
    SynchronousOrdered,
    /// Enqueue onto a bounded host worker queue (`max_backlog`) so stalling or
    /// trapping script handlers never block live interactive PTY input.
    BoundedBackground,
}

/// Configuration for [`HostScriptingBridge`].
#[derive(Clone, Debug)]
pub struct HostScriptingConfig {
    pub dispatch_mode: HostScriptingDispatchMode,
    /// Maximum queued events in `BoundedBackground` mode before excess events
    /// are dropped with explicit telemetry.
    pub max_backlog: usize,
    pub wasm_max_memory_bytes: usize,
    pub wasm_fuel_per_call: u64,
    pub wasm_max_execution_time: Duration,
    pub enable_wasm: bool,
    pub enable_lua: bool,
}

impl Default for HostScriptingConfig {
    fn default() -> Self {
        Self {
            dispatch_mode: HostScriptingDispatchMode::BoundedBackground,
            max_backlog: 64,
            wasm_max_memory_bytes: 64 * 1024 * 1024,
            wasm_fuel_per_call: 1_000_000_000,
            wasm_max_execution_time: Duration::from_secs(10),
            enable_wasm: true,
            enable_lua: true,
        }
    }
}

/// Live observability snapshot for [`HostScriptingBridge`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostScriptingMetrics {
    pub scripting_enabled: bool,
    pub active_generation: u64,
    pub loaded_extensions: usize,
    pub registered_bus_handlers: usize,
    pub dispatched_events: u64,
    pub dropped_backlog_events: u64,
    pub active_backlog_depth: u64,
    pub max_backlog_depth: u64,
    pub trapped_invocations: u64,
    pub stalled_invocations: u64,
    pub last_dispatch_latency_ns: u64,
    pub max_dispatch_latency_ns: u64,
    pub authorized_effects_applied: u64,
    pub denied_capability_calls: usize,
}

#[cfg(feature = "scripting")]
pub type EffectObserver = Arc<dyn Fn(&Action) + Send + Sync>;

#[cfg(feature = "scripting")]
struct SharedCounters {
    dispatched_events: AtomicU64,
    dropped_backlog_events: AtomicU64,
    active_backlog_depth: AtomicU64,
    max_backlog_depth: AtomicU64,
    last_dispatch_latency_ns: AtomicU64,
    max_dispatch_latency_ns: AtomicU64,
    authorized_effects_applied: AtomicU64,
    trapped_hook_invocations: AtomicU64,
}

#[cfg(feature = "scripting")]
impl Default for SharedCounters {
    fn default() -> Self {
        Self {
            dispatched_events: AtomicU64::new(0),
            dropped_backlog_events: AtomicU64::new(0),
            active_backlog_depth: AtomicU64::new(0),
            max_backlog_depth: AtomicU64::new(0),
            last_dispatch_latency_ns: AtomicU64::new(0),
            max_dispatch_latency_ns: AtomicU64::new(0),
            authorized_effects_applied: AtomicU64::new(0),
            trapped_hook_invocations: AtomicU64::new(0),
        }
    }
}

#[cfg(feature = "scripting")]
struct BoundedQueueState {
    queue: VecDeque<(String, Value)>,
    in_flight: bool,
    closed: bool,
}

#[cfg(feature = "scripting")]
struct BoundedWorker {
    state: Arc<(Mutex<BoundedQueueState>, Condvar)>,
    max_backlog: usize,
    handle: Mutex<Option<JoinHandle<()>>>,
}

#[cfg(feature = "scripting")]
impl BoundedWorker {
    fn spawn(
        mux: Arc<Mux>,
        max_backlog: usize,
        #[cfg(feature = "scripting-wasm")] wasm_engine: Option<Arc<WasmEngine>>,
        #[cfg(feature = "scripting-lua")] lua_engine: Option<Arc<LuaEngine>>,
        effect_observer: Arc<Mutex<Option<EffectObserver>>>,
        counters: Arc<SharedCounters>,
    ) -> Result<Self> {
        let max_backlog = max_backlog.max(1);
        let state = Arc::new((
            Mutex::new(BoundedQueueState {
                queue: VecDeque::with_capacity(max_backlog.min(256)),
                in_flight: false,
                closed: false,
            }),
            Condvar::new(),
        ));
        let worker_state = Arc::clone(&state);
        let handle = std::thread::Builder::new()
            .name("ft-mux-scripting-dispatch".to_string())
            .spawn(move || {
                let (lock, cvar) = &*worker_state;
                loop {
                    let item = {
                        let mut guard = match lock.lock() {
                            Ok(g) => g,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        while guard.queue.is_empty() && !guard.closed {
                            guard.in_flight = false;
                            cvar.notify_all();
                            guard = match cvar.wait(guard) {
                                Ok(g) => g,
                                Err(poisoned) => poisoned.into_inner(),
                            };
                        }
                        if guard.closed && guard.queue.is_empty() {
                            guard.in_flight = false;
                            cvar.notify_all();
                            break;
                        }
                        let next = guard.queue.pop_front();
                        let depth = guard.queue.len() as u64;
                        guard.in_flight = next.is_some();
                        counters
                            .active_backlog_depth
                            .store(depth, Ordering::Relaxed);
                        mux.event_bus().record_backlog_depth(depth);
                        next
                    };

                    if let Some((event_name, payload)) = item {
                        let start = Instant::now();
                        #[cfg(feature = "scripting-wasm")]
                        if let Some(wasm) = wasm_engine.as_ref() {
                            dispatch_single_engine(
                                &mux,
                                wasm.as_ref(),
                                &event_name,
                                &payload,
                                &effect_observer,
                                &counters,
                            );
                        }
                        #[cfg(feature = "scripting-lua")]
                        if let Some(lua) = lua_engine.as_ref() {
                            dispatch_single_engine(
                                &mux,
                                lua.as_ref(),
                                &event_name,
                                &payload,
                                &effect_observer,
                                &counters,
                            );
                        }
                        record_latency(&counters, start.elapsed());
                        let mut guard = match lock.lock() {
                            Ok(g) => g,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        guard.in_flight = false;
                        if guard.queue.is_empty() {
                            cvar.notify_all();
                        }
                    }
                }
            })
            .context("spawn host scripting dispatch worker")?;

        Ok(Self {
            state,
            max_backlog,
            handle: Mutex::new(Some(handle)),
        })
    }

    fn try_enqueue(
        &self,
        mux: &Mux,
        counters: &SharedCounters,
        event_name: String,
        payload: Value,
    ) {
        let (lock, cvar) = &*self.state;
        let mut guard = match lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.closed {
            return;
        }
        if guard.queue.len() >= self.max_backlog {
            counters
                .dropped_backlog_events
                .fetch_add(1, Ordering::Relaxed);
            mux.event_bus().record_backlog_dropped();
            return;
        }
        guard.queue.push_back((event_name, payload));
        let depth = guard.queue.len() as u64;
        counters
            .active_backlog_depth
            .store(depth, Ordering::Relaxed);
        counters
            .max_backlog_depth
            .fetch_max(depth, Ordering::Relaxed);
        mux.event_bus().record_backlog_depth(depth);
        cvar.notify_one();
    }

    fn flush(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let (lock, cvar) = &*self.state;
        let mut guard = match lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        while (!guard.queue.is_empty() || guard.in_flight) && !guard.closed {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (next_guard, wait_res) = match cvar.wait_timeout(guard, remaining) {
                Ok(res) => res,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard = next_guard;
            if wait_res.timed_out() && (!guard.queue.is_empty() || guard.in_flight) {
                return false;
            }
        }
        true
    }

    fn shutdown(&self) {
        let (lock, cvar) = &*self.state;
        {
            let mut guard = match lock.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.closed = true;
            guard.queue.clear();
            cvar.notify_all();
        }
        let handle = match self.handle.lock() {
            Ok(mut g) => g.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        if let Some(join) = handle {
            let _ = join.join();
        }
    }
}

/// Live bridge connecting a running [`Mux`] and [`config`] reload lifecycle to
/// the typed mux event bus and permission-checked scripting engines.
pub struct HostScriptingBridge {
    mux: Arc<Mux>,
    _config_subscription: config::ConfigSubscription,
    active_generation: AtomicU64,
    #[cfg(feature = "scripting")]
    audit: Arc<AuditTrail>,
    #[cfg(feature = "scripting")]
    dispatcher: Option<Arc<ScriptingDispatcher>>,
    #[cfg(feature = "scripting-wasm")]
    wasm_engine: Option<Arc<WasmEngine>>,
    #[cfg(feature = "scripting-lua")]
    lua_engine: Option<Arc<LuaEngine>>,
    #[cfg(feature = "scripting")]
    registered_bus_handlers: Mutex<Vec<mux::events::HandlerId>>,
    #[cfg(feature = "scripting-wasm")]
    active_wasm_extensions: Mutex<Vec<ExtensionId>>,
    #[cfg(feature = "scripting-wasm")]
    reload_lock: Mutex<()>,
    #[cfg(feature = "scripting")]
    effect_observer: Arc<Mutex<Option<EffectObserver>>>,
    #[cfg(feature = "scripting")]
    counters: Arc<SharedCounters>,
    #[cfg(feature = "scripting")]
    worker: Option<Arc<BoundedWorker>>,
}

impl HostScriptingBridge {
    /// Whether this binary was compiled with scripting engine support enabled.
    #[must_use]
    pub const fn is_scripting_enabled() -> bool {
        cfg!(feature = "scripting")
    }

    /// Attach the host scripting bridge to a running [`Mux`] and subscribe to
    /// live configuration reloads.
    pub fn attach(mux: Arc<Mux>, config: HostScriptingConfig) -> Result<Self> {
        let reload_mux = Arc::downgrade(&mux);
        let config_subscription = config::subscribe_to_config_reload(move || {
            if let Some(live_mux) = reload_mux.upgrade() {
                let _ = live_mux.publish_config_reloaded(vec!["config".to_string()]);
                true
            } else {
                false
            }
        });

        #[cfg(not(feature = "scripting"))]
        {
            let _ = config;
            Ok(Self {
                mux,
                _config_subscription: config_subscription,
                active_generation: AtomicU64::new(0),
            })
        }

        #[cfg(feature = "scripting")]
        {
            let audit = Arc::new(AuditTrail::new(2048));
            let counters = Arc::new(SharedCounters::default());
            let effect_observer: Arc<Mutex<Option<EffectObserver>>> = Arc::new(Mutex::new(None));

            let mut engines: Vec<Arc<dyn ScriptingEngine>> = Vec::new();

            #[cfg(feature = "scripting-wasm")]
            let wasm_engine = if config.enable_wasm {
                let engine = Arc::new(
                    WasmEngine::with_audit_trail(
                        WasmEngineConfig {
                            max_memory_bytes: config.wasm_max_memory_bytes,
                            fuel_per_call: config.wasm_fuel_per_call,
                            max_execution_time: config.wasm_max_execution_time,
                        },
                        Arc::clone(&audit),
                    )
                    .context("initialize WasmEngine for host scripting bridge")?,
                );
                engines.push(Arc::clone(&engine) as Arc<dyn ScriptingEngine>);
                Some(engine)
            } else {
                None
            };

            #[cfg(feature = "scripting-lua")]
            let lua_engine = if config.enable_lua {
                let engine = Arc::new(LuaEngine::new());
                engines.push(Arc::clone(&engine) as Arc<dyn ScriptingEngine>);
                Some(engine)
            } else {
                None
            };

            let dispatcher = if engines.is_empty() {
                None
            } else {
                Some(Arc::new(
                    ScriptingDispatcher::new(engines, 0)
                        .context("create ScriptingDispatcher for host mux")?,
                ))
            };

            let mut handler_ids = Vec::new();
            let worker = match config.dispatch_mode {
                HostScriptingDispatchMode::SynchronousOrdered => {
                    #[cfg(feature = "scripting-wasm")]
                    if let Some(wasm) = wasm_engine.as_ref() {
                        let wasm_cb = Arc::clone(wasm);
                        let mux_cb = Arc::downgrade(&mux);
                        let obs_cb = Arc::clone(&effect_observer);
                        let cnt_cb = Arc::clone(&counters);
                        let id = mux
                            .event_bus()
                            .register(
                                mux::events::HandlerPriority::Wasm,
                                None,
                                Arc::new(move |event| {
                                    let Some(live_mux) = mux_cb.upgrade() else {
                                        return Vec::new();
                                    };
                                    let start = Instant::now();
                                    let event_name = event.event_type.canonical_script_name();
                                    let payload = mux_event_to_dynamic(event);
                                    let actions = dispatch_single_engine(
                                        &live_mux,
                                        wasm_cb.as_ref(),
                                        event_name,
                                        &payload,
                                        &obs_cb,
                                        &cnt_cb,
                                    );
                                    record_latency(&cnt_cb, start.elapsed());
                                    actions
                                        .into_iter()
                                        .filter_map(script_action_to_mux_action)
                                        .collect()
                                }),
                            )
                            .context("register WASM tier handler on mux EventBus")?;
                        handler_ids.push(id);
                    }

                    #[cfg(feature = "scripting-lua")]
                    if let Some(lua) = lua_engine.as_ref() {
                        let lua_cb = Arc::clone(lua);
                        let mux_cb = Arc::downgrade(&mux);
                        let obs_cb = Arc::clone(&effect_observer);
                        let cnt_cb = Arc::clone(&counters);
                        let id = mux
                            .event_bus()
                            .register(
                                mux::events::HandlerPriority::Lua,
                                None,
                                Arc::new(move |event| {
                                    let Some(live_mux) = mux_cb.upgrade() else {
                                        return Vec::new();
                                    };
                                    let start = Instant::now();
                                    let event_name = event.event_type.canonical_script_name();
                                    let payload = mux_event_to_dynamic(event);
                                    let actions = dispatch_single_engine(
                                        &live_mux,
                                        lua_cb.as_ref(),
                                        event_name,
                                        &payload,
                                        &obs_cb,
                                        &cnt_cb,
                                    );
                                    record_latency(&cnt_cb, start.elapsed());
                                    actions
                                        .into_iter()
                                        .filter_map(script_action_to_mux_action)
                                        .collect()
                                }),
                            )
                            .context("register Lua tier handler on mux EventBus")?;
                        handler_ids.push(id);
                    }
                    None
                }
                HostScriptingDispatchMode::BoundedBackground => {
                    let worker = Arc::new(BoundedWorker::spawn(
                        Arc::clone(&mux),
                        config.max_backlog,
                        #[cfg(feature = "scripting-wasm")]
                        wasm_engine.clone(),
                        #[cfg(feature = "scripting-lua")]
                        lua_engine.clone(),
                        Arc::clone(&effect_observer),
                        Arc::clone(&counters),
                    )?);
                    let worker_cb = Arc::clone(&worker);
                    let mux_cb = Arc::downgrade(&mux);
                    let cnt_cb = Arc::clone(&counters);
                    let id = mux
                        .event_bus()
                        .register(
                            mux::events::HandlerPriority::Wasm,
                            None,
                            Arc::new(move |event| {
                                if let Some(live_mux) = mux_cb.upgrade() {
                                    let event_name =
                                        event.event_type.canonical_script_name().to_string();
                                    let payload = mux_event_to_dynamic(event);
                                    worker_cb.try_enqueue(&live_mux, &cnt_cb, event_name, payload);
                                }
                                Vec::new()
                            }),
                        )
                        .context("register bounded scripting worker ingress on mux EventBus")?;
                    handler_ids.push(id);
                    Some(worker)
                }
            };

            mux.set_typed_event_bus_owns_legacy_delivery(true);

            Ok(Self {
                mux,
                _config_subscription: config_subscription,
                active_generation: AtomicU64::new(1),
                audit,
                dispatcher,
                #[cfg(feature = "scripting-wasm")]
                wasm_engine,
                #[cfg(feature = "scripting-lua")]
                lua_engine,
                registered_bus_handlers: Mutex::new(handler_ids),
                #[cfg(feature = "scripting-wasm")]
                active_wasm_extensions: Mutex::new(Vec::new()),
                #[cfg(feature = "scripting-wasm")]
                reload_lock: Mutex::new(()),
                effect_observer,
                counters,
                worker,
            })
        }
    }

    /// Current unambiguous active scripting generation.
    #[must_use]
    pub fn active_generation(&self) -> u64 {
        self.active_generation.load(Ordering::Acquire)
    }

    /// Reference to the bound [`Mux`].
    #[must_use]
    pub fn mux(&self) -> &Arc<Mux> {
        &self.mux
    }

    /// Access the shared [`AuditTrail`] recording permission checks and traps.
    #[cfg(feature = "scripting")]
    #[must_use]
    pub fn audit_trail(&self) -> Arc<AuditTrail> {
        Arc::clone(&self.audit)
    }

    /// Access the combined [`ScriptingDispatcher`].
    #[cfg(feature = "scripting")]
    #[must_use]
    pub fn dispatcher(&self) -> Option<&Arc<ScriptingDispatcher>> {
        self.dispatcher.as_ref()
    }

    /// Register an observer notified whenever an authorized terminal effect is applied.
    #[cfg(feature = "scripting")]
    pub fn set_effect_observer(&self, observer: EffectObserver) {
        let mut guard = match self.effect_observer.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = Some(observer);
    }

    /// Register a hook directly on the WASM tier engine.
    #[cfg(feature = "scripting-wasm")]
    pub fn register_wasm_hook(&self, event: &str, handler: HookHandler) -> Result<HookId> {
        let wasm = self
            .wasm_engine
            .as_ref()
            .context("WASM scripting engine is not enabled")?;
        wasm.register_hook(event, handler)
    }

    /// Register a hook directly on the Lua tier engine.
    #[cfg(feature = "scripting-lua")]
    pub fn register_lua_hook(&self, event: &str, handler: HookHandler) -> Result<HookId> {
        let lua = self
            .lua_engine
            .as_ref()
            .context("Lua scripting engine is not enabled")?;
        lua.register_hook(event, handler)
    }

    /// Atomically validate and swap the active WASM extension generation.
    ///
    /// Every manifest and WASM module is validated and compiled before any
    /// active extension is unloaded or `active_generation` advances. If any
    /// entry fails validation or compilation, the previous active generation
    /// and all of its handlers/permissions remain unambiguously in effect.
    #[cfg(feature = "scripting-wasm")]
    pub fn reload_wasm_extensions(&self, manifests: &[ExtensionManifest]) -> Result<u64> {
        let _reload_guard = match self.reload_lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let wasm = self
            .wasm_engine
            .as_ref()
            .context("WASM scripting engine is not enabled")?;

        // Phase 1: Validate every manifest and compile every module without
        // mutating the live generation.
        let mut seen_ids = HashSet::with_capacity(manifests.len());
        for manifest in manifests {
            if !seen_ids.insert(manifest.id.clone()) {
                anyhow::bail!(
                    "duplicate extension id '{}' in reload generation",
                    manifest.id
                );
            }
            wasm.validate_extension(manifest).with_context(|| {
                format!(
                    "staging validation failed for extension '{}'; keeping generation {}",
                    manifest.id,
                    self.active_generation()
                )
            })?;
        }

        // Phase 2: Load every staged extension; roll back staged IDs if any fails.
        let mut staged_ids = Vec::with_capacity(manifests.len());
        for manifest in manifests {
            match wasm.load_extension(manifest) {
                Ok(id) => staged_ids.push(id),
                Err(err) => {
                    for rollback_id in staged_ids {
                        let _ = wasm.unload_extension(rollback_id);
                    }
                    return Err(err).with_context(|| {
                        format!(
                            "failed to activate staged extension '{}'; rolled back to generation {}",
                            manifest.id,
                            self.active_generation()
                        )
                    });
                }
            }
        }

        // Phase 3: Swap active generation and unload previous extensions so any
        // revoked permissions take immediate effect.
        let previous_ids = {
            let mut active = match self.active_wasm_extensions.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            std::mem::replace(&mut *active, staged_ids)
        };
        let next_gen = self.active_generation.fetch_add(1, Ordering::AcqRel) + 1;
        for old_id in previous_ids {
            let _ = wasm.unload_extension(old_id);
        }
        Ok(next_gen)
    }

    /// Wait for the bounded background dispatch worker (if enabled) to drain.
    #[cfg(feature = "scripting")]
    pub fn flush_background_queue(&self, timeout: Duration) -> bool {
        match self.worker.as_ref() {
            Some(worker) => worker.flush(timeout),
            None => true,
        }
    }

    /// Unload all extensions, deregister all bus handlers, stop any background
    /// dispatch worker, and release legacy-delivery ownership on `mux`.
    pub fn unload_all(&self) {
        self.mux.set_typed_event_bus_owns_legacy_delivery(false);

        #[cfg(feature = "scripting")]
        {
            let ids = {
                let mut guard = match self.registered_bus_handlers.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                std::mem::take(&mut *guard)
            };
            for id in ids {
                self.mux.event_bus().deregister(id);
            }

            if let Some(worker) = self.worker.as_ref() {
                worker.shutdown();
            }

            #[cfg(feature = "scripting-wasm")]
            if let Some(wasm) = self.wasm_engine.as_ref() {
                let ext_ids = {
                    let mut guard = match self.active_wasm_extensions.lock() {
                        Ok(g) => g,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    std::mem::take(&mut *guard)
                };
                for ext_id in ext_ids {
                    let _ = wasm.unload_extension(ext_id);
                }
            }
        }
    }

    /// Snapshot live dispatch, backlog, stall/trap, and capability metrics.
    #[must_use]
    pub fn metrics(&self) -> HostScriptingMetrics {
        #[cfg(not(feature = "scripting"))]
        {
            let bus_metrics = self.mux.event_bus().metrics();
            HostScriptingMetrics {
                scripting_enabled: false,
                active_generation: self.active_generation(),
                loaded_extensions: 0,
                registered_bus_handlers: 0,
                dispatched_events: bus_metrics.dispatched_events,
                dropped_backlog_events: bus_metrics.dropped_backlog_events,
                active_backlog_depth: bus_metrics.active_backlog_depth,
                max_backlog_depth: bus_metrics.max_backlog_seen,
                trapped_invocations: bus_metrics.trapped_handlers,
                stalled_invocations: 0,
                last_dispatch_latency_ns: bus_metrics.last_dispatch_latency_ns,
                max_dispatch_latency_ns: bus_metrics.max_dispatch_latency_ns,
                authorized_effects_applied: 0,
                denied_capability_calls: 0,
            }
        }

        #[cfg(feature = "scripting")]
        {
            #[cfg(feature = "scripting-wasm")]
            let (wasm_traps, wasm_stalls, loaded_extensions) = self
                .wasm_engine
                .as_ref()
                .map(|w| {
                    let s = w.stats();
                    (s.traps, s.stalls, s.loaded_extensions)
                })
                .unwrap_or((0, 0, 0));
            #[cfg(not(feature = "scripting-wasm"))]
            let (wasm_traps, wasm_stalls, loaded_extensions) = (0u64, 0u64, 0usize);

            let registered_bus_handlers = match self.registered_bus_handlers.lock() {
                Ok(g) => g.len(),
                Err(poisoned) => poisoned.into_inner().len(),
            };
            HostScriptingMetrics {
                scripting_enabled: true,
                active_generation: self.active_generation(),
                loaded_extensions,
                registered_bus_handlers,
                dispatched_events: self.counters.dispatched_events.load(Ordering::Relaxed),
                dropped_backlog_events: self
                    .counters
                    .dropped_backlog_events
                    .load(Ordering::Relaxed),
                active_backlog_depth: self.counters.active_backlog_depth.load(Ordering::Relaxed),
                max_backlog_depth: self.counters.max_backlog_depth.load(Ordering::Relaxed),
                trapped_invocations: wasm_traps.saturating_add(
                    self.counters
                        .trapped_hook_invocations
                        .load(Ordering::Relaxed),
                ),
                stalled_invocations: wasm_stalls,
                last_dispatch_latency_ns: self
                    .counters
                    .last_dispatch_latency_ns
                    .load(Ordering::Relaxed),
                max_dispatch_latency_ns: self
                    .counters
                    .max_dispatch_latency_ns
                    .load(Ordering::Relaxed),
                authorized_effects_applied: self
                    .counters
                    .authorized_effects_applied
                    .load(Ordering::Relaxed),
                denied_capability_calls: self.audit.denied_count(),
            }
        }
    }
}

impl Drop for HostScriptingBridge {
    fn drop(&mut self) {
        self.unload_all();
    }
}

#[cfg(feature = "scripting")]
fn record_latency(counters: &SharedCounters, elapsed: Duration) {
    let ns = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
    counters.dispatched_events.fetch_add(1, Ordering::Relaxed);
    counters
        .last_dispatch_latency_ns
        .store(ns, Ordering::Relaxed);
    counters
        .max_dispatch_latency_ns
        .fetch_max(ns, Ordering::Relaxed);
}

#[cfg(feature = "scripting")]
fn dispatch_single_engine(
    mux: &Mux,
    engine: &dyn ScriptingEngine,
    event_name: &str,
    payload: &Value,
    effect_observer: &Arc<Mutex<Option<EffectObserver>>>,
    counters: &SharedCounters,
) -> Vec<Action> {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        engine.fire_event(event_name, payload)
    }));
    match result {
        Ok(Ok(actions)) => {
            apply_authorized_actions(mux, &actions, effect_observer, counters);
            actions
        }
        Ok(Err(err)) => {
            counters
                .trapped_hook_invocations
                .fetch_add(1, Ordering::Relaxed);
            mux.event_bus().record_trapped_handler();
            log::warn!(
                "scripting engine {} failed handling '{}': {err:#}",
                engine.engine_name(),
                event_name
            );
            Vec::new()
        }
        Err(_) => {
            counters
                .trapped_hook_invocations
                .fetch_add(1, Ordering::Relaxed);
            mux.event_bus().record_trapped_handler();
            log::error!(
                "scripting engine {} panicked handling '{}'",
                engine.engine_name(),
                event_name
            );
            Vec::new()
        }
    }
}

#[cfg(feature = "scripting")]
fn apply_authorized_actions(
    mux: &Mux,
    actions: &[Action],
    effect_observer: &Arc<Mutex<Option<EffectObserver>>>,
    counters: &SharedCounters,
) {
    let observer = match effect_observer.lock() {
        Ok(g) => g.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    for action in actions {
        match action {
            Action::SendInput {
                pane_id: Some(pid),
                text,
            } => {
                if let Ok(pane_id_usize) = usize::try_from(*pid)
                    && let Some(pane) = mux.get_pane(pane_id_usize)
                {
                    let _ = pane.writer().write_all(text.as_bytes());
                }
                counters
                    .authorized_effects_applied
                    .fetch_add(1, Ordering::Relaxed);
            }
            Action::Custom { name, .. } if name == "set_user_var" => {
                counters
                    .authorized_effects_applied
                    .fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
        if let Some(obs) = observer.as_ref() {
            obs(action);
        }
    }
}

#[cfg(feature = "scripting")]
fn mux_event_to_dynamic(event: &mux::events::Event) -> Value {
    let mut map = BTreeMap::new();
    map.insert(
        Value::String("event".to_string()),
        Value::String(event.event_type.canonical_script_name().to_string()),
    );
    map.insert(
        Value::String("monotonic_ns".to_string()),
        Value::U64(event.timestamp.monotonic_ns),
    );
    match &event.payload {
        mux::events::EventPayload::Empty => {}
        mux::events::EventPayload::PaneId(pane_id) => {
            map.insert(Value::String("pane_id".to_string()), Value::U64(*pane_id));
        }
        mux::events::EventPayload::PaneText { pane_id, text } => {
            map.insert(Value::String("pane_id".to_string()), Value::U64(*pane_id));
            map.insert(
                Value::String("text".to_string()),
                Value::String(text.to_string()),
            );
        }
        mux::events::EventPayload::Resize {
            window_id,
            rows,
            cols,
        } => {
            map.insert(
                Value::String("window_id".to_string()),
                Value::U64(*window_id),
            );
            map.insert(
                Value::String("rows".to_string()),
                Value::U64(u64::from(*rows)),
            );
            map.insert(
                Value::String("cols".to_string()),
                Value::U64(u64::from(*cols)),
            );
        }
        mux::events::EventPayload::UserVar {
            pane_id,
            key,
            value,
        } => {
            map.insert(Value::String("pane_id".to_string()), Value::U64(*pane_id));
            map.insert(Value::String("key".to_string()), Value::String(key.clone()));
            map.insert(
                Value::String("value".to_string()),
                Value::String(value.clone()),
            );
        }
        mux::events::EventPayload::Status { pane_id } => {
            map.insert(Value::String("pane_id".to_string()), Value::U64(*pane_id));
        }
        mux::events::EventPayload::ConfigKeys { keys } => {
            map.insert(
                Value::String("keys".to_string()),
                Value::Array(
                    keys.iter()
                        .cloned()
                        .map(Value::String)
                        .collect::<Vec<_>>()
                        .into(),
                ),
            );
        }
    }
    Value::Object(map.into())
}

#[cfg(feature = "scripting")]
fn script_action_to_mux_action(action: Action) -> Option<mux::events::EventAction> {
    match action {
        Action::SetConfig { key, value } => Some(mux::events::EventAction::SetConfig {
            key,
            value: format!("{value:?}"),
        }),
        Action::SendInput {
            pane_id: Some(pane_id),
            text,
        } => Some(mux::events::EventAction::SendInput { pane_id, text }),
        Action::SendInput { pane_id: None, .. } => None,
        Action::Log { message, .. } => Some(mux::events::EventAction::Log { message }),
        Action::Custom { name, payload } => Some(mux::events::EventAction::Custom {
            name,
            data: format!("{payload:?}"),
        }),
    }
}
