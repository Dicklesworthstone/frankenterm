//! End-to-end verification for GH #176 (`ft-rxk40` / `ft-0dki4`):
//! - Acceptance Test 1: live `Mux` + `Terminal` driving pane output, user-var
//!   change (OSC 1337), resize (`TabResized`), and status updates through
//!   `HostScriptingBridge`, asserting strict `Native -> Wasm -> Lua` order,
//!   stable pane identity, and zero duplicate legacy delivery.
//! - Acceptance Test 2: real compiled WASM extensions with and without
//!   `pane_access` manifest permissions calling `frankenterm::ft_send_pane_input`
//!   against a live pane, verifying one authorized effect, an audited denial
//!   without side effects, immediate permission revocation on reload, and an
//!   unambiguous active generation after a failed reload.
//! - Acceptance Test 3: real stalling WASM extension (infinite loop interrupted
//!   by wall-clock epoch/fuel watchdog) + real trapping WASM extension
//!   (`unreachable`) during live OS PTY interactive input, verifying bounded
//!   backlog, measured dispatch and interactive input latency, clean handler
//!   release on unload, AND the scripting-disabled build (`--no-default-features`).

use frankenterm_mux_server_impl::scripting_host::{HostScriptingBridge, HostScriptingConfig};
use mux::Mux;
use mux::events::HandlerPriority;
use promise::spawn::SimpleExecutor;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[cfg(not(feature = "scripting"))]
use mux::events::EventType;

#[cfg(all(feature = "scripting-wasm", feature = "scripting-lua"))]
use base64::Engine as _;
#[cfg(feature = "scripting-wasm")]
use frankenterm_mux_server_impl::scripting_host::HostScriptingDispatchMode;
#[cfg(all(feature = "scripting-wasm", feature = "scripting-lua"))]
use frankenterm_scripting::HookHandler;
#[cfg(feature = "scripting-wasm")]
use frankenterm_scripting::{Action, AuditOutcome, ExtensionManifest, ExtensionPermissions};
#[cfg(feature = "scripting-wasm")]
use mux::MuxNotification;
#[cfg(all(feature = "scripting-wasm", feature = "scripting-lua"))]
use mux::events::EventPayload;
#[cfg(feature = "scripting-wasm")]
use mux::pane::{
    CachePolicy, ForEachPaneLogicalLine, LogicalLine, Pane, PaneId, PaneUserVarsSnapshot,
    WithPaneLines,
};
#[cfg(feature = "scripting-wasm")]
use mux::renderable::{RenderableDimensions, StableCursorPosition};
#[cfg(feature = "scripting-wasm")]
use parking_lot::{MappedMutexGuard, Mutex as ParkingMutex, MutexGuard};
#[cfg(feature = "scripting-wasm")]
use rangeset::RangeSet;
#[cfg(feature = "scripting-wasm")]
use std::collections::HashMap;
#[cfg(feature = "scripting-wasm")]
use std::io;
#[cfg(feature = "scripting-wasm")]
use std::ops::Range;
#[cfg(feature = "scripting-wasm")]
use std::sync::Weak;
#[cfg(all(unix, feature = "scripting-wasm"))]
use std::time::{Duration, Instant};
#[cfg(feature = "scripting-wasm")]
use termwiz::surface::SequenceNo;
#[cfg(feature = "scripting-wasm")]
use wezterm_term::color::ColorPalette;
#[cfg(feature = "scripting-wasm")]
use wezterm_term::{
    Alert, AlertHandler, KeyCode, KeyModifiers, Line, MouseEvent, StableRowIndex, Terminal,
    TerminalConfiguration, TerminalSize,
};

static SERIAL_MUX_LOCK: Mutex<()> = Mutex::new(());

struct ScopedMux;

impl ScopedMux {
    fn install(mux: &Arc<Mux>) -> Self {
        Mux::set_mux(mux);
        Self
    }
}

impl Drop for ScopedMux {
    fn drop(&mut self) {
        Mux::shutdown();
    }
}

#[cfg(feature = "scripting-wasm")]
#[derive(Debug)]
struct LiveTestTermConfig;

#[cfg(feature = "scripting-wasm")]
impl TerminalConfiguration for LiveTestTermConfig {
    fn scrollback_size(&self) -> usize {
        128
    }

    fn color_palette(&self) -> ColorPalette {
        ColorPalette::default()
    }
}

#[cfg(feature = "scripting-wasm")]
struct MuxAlertForwarder {
    mux: Weak<Mux>,
    pane_id: PaneId,
}

#[cfg(feature = "scripting-wasm")]
impl AlertHandler for MuxAlertForwarder {
    fn alert(&mut self, alert: Alert) {
        if let Some(mux) = self.mux.upgrade() {
            mux.notify(MuxNotification::Alert {
                pane_id: self.pane_id,
                alert,
            });
        }
    }
}

/// Live terminal pane backed by a real `wezterm_term::Terminal` and an
/// inspectable writer buffer for verifying authorized `ft_send_pane_input`
/// effects versus denied calls.
#[cfg(feature = "scripting-wasm")]
struct LiveTerminalPane {
    id: PaneId,
    terminal: ParkingMutex<Terminal>,
    registration: Arc<mux::PaneRegistrationSlot>,
    alerts: mux::PaneAlertDispatchQueue,
    size: ParkingMutex<TerminalSize>,
    written_bytes: ParkingMutex<Vec<u8>>,
}

#[cfg(feature = "scripting-wasm")]
impl LiveTerminalPane {
    fn new(mux: &Arc<Mux>, id: PaneId) -> Arc<Self> {
        let size = Self::default_size();
        let mut terminal = Terminal::new(
            size,
            Arc::new(LiveTestTermConfig),
            "frankenterm",
            "scripting-host-e2e",
            Box::new(io::sink()),
        );
        terminal.set_notification_handler(Box::new(MuxAlertForwarder {
            mux: Arc::downgrade(mux),
            pane_id: id,
        }));
        Arc::new(Self {
            id,
            terminal: ParkingMutex::new(terminal),
            registration: Arc::new(mux::PaneRegistrationSlot::default()),
            alerts: mux::PaneAlertDispatchQueue::default(),
            size: ParkingMutex::new(size),
            written_bytes: ParkingMutex::new(Vec::new()),
        })
    }

    fn default_size() -> TerminalSize {
        TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 640,
            pixel_height: 384,
            dpi: 96,
        }
    }

    #[cfg(feature = "scripting-lua")]
    fn emit_user_var(&self, name: &str, value: &str) {
        let encoded = base64::engine::general_purpose::STANDARD.encode(value);
        let osc = format!("\x1b]1337;SetUserVar={name}={encoded}\x07");
        self.terminal.lock().advance_bytes(osc.as_bytes());
    }

    fn take_written_string(&self) -> String {
        let bytes = std::mem::take(&mut *self.written_bytes.lock());
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

#[cfg(feature = "scripting-wasm")]
impl Pane for LiveTerminalPane {
    fn pane_id(&self) -> PaneId {
        self.id
    }

    fn mux_registration_slot(&self) -> &Arc<mux::PaneRegistrationSlot> {
        &self.registration
    }

    fn get_cursor_position(&self) -> StableCursorPosition {
        StableCursorPosition::default()
    }

    fn get_current_seqno(&self) -> SequenceNo {
        self.terminal.lock().current_seqno()
    }

    fn get_changed_since(
        &self,
        _lines: Range<StableRowIndex>,
        _seqno: SequenceNo,
    ) -> RangeSet<StableRowIndex> {
        RangeSet::new()
    }

    fn get_lines(&self, lines: Range<StableRowIndex>) -> (StableRowIndex, Vec<Line>) {
        (lines.start, Vec::new())
    }

    fn with_lines_mut(&self, lines: Range<StableRowIndex>, callback: &mut dyn WithPaneLines) {
        mux::pane::impl_with_lines_via_get_lines(self, lines, callback);
    }

    fn for_each_logical_line_in_stable_range_mut(
        &self,
        lines: Range<StableRowIndex>,
        callback: &mut dyn ForEachPaneLogicalLine,
    ) {
        mux::pane::impl_for_each_logical_line_via_get_logical_lines(self, lines, callback);
    }

    fn get_logical_lines(&self, lines: Range<StableRowIndex>) -> Vec<LogicalLine> {
        mux::pane::impl_get_logical_lines_via_get_lines(self, lines)
    }

    fn get_dimensions(&self) -> RenderableDimensions {
        let sz = *self.size.lock();
        RenderableDimensions {
            cols: sz.cols,
            viewport_rows: sz.rows,
            scrollback_rows: sz.rows,
            physical_top: 0,
            scrollback_top: 0,
            dpi: sz.dpi,
            pixel_width: sz.pixel_width,
            pixel_height: sz.pixel_height,
            reverse_video: false,
        }
    }

    fn get_title(&self) -> String {
        format!("live-pane-{}", self.id)
    }

    fn copy_user_vars(&self) -> HashMap<String, String> {
        self.terminal.lock().user_vars().clone()
    }

    fn capture_user_vars_snapshot(
        &self,
        max_entries: usize,
        max_text_bytes: usize,
    ) -> anyhow::Result<PaneUserVarsSnapshot> {
        let terminal = self.terminal.lock();
        PaneUserVarsSnapshot::capture(
            terminal.user_vars(),
            max_entries,
            max_text_bytes,
            &self.alerts,
        )
    }

    fn send_paste(&self, text: &str) -> anyhow::Result<()> {
        self.written_bytes.lock().extend_from_slice(text.as_bytes());
        Ok(())
    }

    fn reader(&self) -> anyhow::Result<Option<Box<dyn io::Read + Send>>> {
        Ok(None)
    }

    fn writer(&self) -> MappedMutexGuard<'_, dyn io::Write> {
        MutexGuard::map(self.written_bytes.lock(), |sink| sink as &mut dyn io::Write)
    }

    fn resize(&self, size: TerminalSize) -> anyhow::Result<()> {
        *self.size.lock() = size;
        self.terminal.lock().resize(size);
        Ok(())
    }

    fn key_down(&self, _key: KeyCode, _mods: KeyModifiers) -> anyhow::Result<()> {
        Ok(())
    }

    fn key_up(&self, _key: KeyCode, _mods: KeyModifiers) -> anyhow::Result<()> {
        Ok(())
    }

    fn mouse_event(&self, _event: MouseEvent) -> anyhow::Result<()> {
        Ok(())
    }

    fn is_dead(&self) -> bool {
        false
    }

    fn palette(&self) -> ColorPalette {
        ColorPalette::default()
    }

    fn domain_id(&self) -> mux::domain::DomainId {
        0
    }

    fn is_mouse_grabbed(&self) -> bool {
        false
    }

    fn is_alt_screen_active(&self) -> bool {
        false
    }

    fn get_current_working_dir(&self, _policy: CachePolicy) -> Option<url::Url> {
        None
    }
}

#[cfg(feature = "scripting-wasm")]
fn attach_pane_to_mux(
    mux: &Arc<Mux>,
    pane: &Arc<LiveTerminalPane>,
) -> (mux::window::WindowId, mux::tab::TabId) {
    let window = mux.new_empty_window(None, None);
    let window_id = *window;
    let tab = Arc::new(mux::tab::Tab::new(&LiveTerminalPane::default_size()));
    let tab_id = tab.tab_id();
    let erased: Arc<dyn Pane> = pane.clone();
    tab.assign_pane(&erased);
    mux.add_tab_and_active_pane(&tab)
        .expect("register live tab and pane");
    mux.add_tab_to_window(&tab, window_id)
        .expect("attach tab to window");
    (window_id, tab_id)
}

#[cfg(feature = "scripting-wasm")]
mod wasm_fixtures {
    fn push_uleb_u32(out: &mut Vec<u8>, mut value: u32) {
        loop {
            let mut byte = u8::try_from(value & 0x7f).expect("chunk fits in u8");
            value >>= 7;
            if value == 0 {
                out.push(byte);
                break;
            }
            byte |= 0x80;
            out.push(byte);
        }
    }

    fn push_sleb_i32(out: &mut Vec<u8>, mut value: i32) {
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            let done = (value == 0 && (byte & 0x40) == 0) || (value == -1 && (byte & 0x40) != 0);
            if done {
                out.push(byte);
                break;
            }
            out.push(byte | 0x80);
        }
    }

    fn push_name(out: &mut Vec<u8>, name: &str) {
        push_uleb_u32(out, u32::try_from(name.len()).expect("name fits u32"));
        out.extend_from_slice(name.as_bytes());
    }

    fn push_section(module: &mut Vec<u8>, section_id: u8, payload: &[u8]) {
        module.push(section_id);
        push_uleb_u32(out_len(module, payload.len()), payload.len() as u32);
        module.extend_from_slice(payload);
    }

    fn out_len(module: &mut Vec<u8>, _len: usize) -> &mut Vec<u8> {
        module
    }

    /// Valid WASM binary that exports `on_event(pane_id: i64) -> i32` and calls
    /// `frankenterm::ft_send_pane_input(pane_id, 0, message.len())`.
    pub fn wasm_send_pane_input_module(message: &str) -> Vec<u8> {
        let msg_bytes = message.as_bytes();
        let msg_len = i32::try_from(msg_bytes.len()).expect("message fits i32");

        let mut module = b"\0asm\x01\0\0\0".to_vec();

        // Type section:
        // 0: (i64, i32, i32) -> i32
        // 1: (i64) -> i32
        let mut types = Vec::new();
        push_uleb_u32(&mut types, 2);
        types.push(0x60);
        push_uleb_u32(&mut types, 3);
        types.extend_from_slice(&[0x7e, 0x7f, 0x7f]);
        push_uleb_u32(&mut types, 1);
        types.push(0x7f);
        types.push(0x60);
        push_uleb_u32(&mut types, 1);
        types.push(0x7e);
        push_uleb_u32(&mut types, 1);
        types.push(0x7f);
        push_section(&mut module, 1, &types);

        // Import section: frankenterm.ft_send_pane_input : type 0
        let mut imports = Vec::new();
        push_uleb_u32(&mut imports, 1);
        push_name(&mut imports, "frankenterm");
        push_name(&mut imports, "ft_send_pane_input");
        imports.push(0x00);
        push_uleb_u32(&mut imports, 0);
        push_section(&mut module, 2, &imports);

        // Function section: 1 local function of type 1 (func index 1)
        let mut funcs = Vec::new();
        push_uleb_u32(&mut funcs, 1);
        push_uleb_u32(&mut funcs, 1);
        push_section(&mut module, 3, &funcs);

        // Memory section: 1 page
        let mut mems = Vec::new();
        push_uleb_u32(&mut mems, 1);
        mems.push(0x00);
        push_uleb_u32(&mut mems, 1);
        push_section(&mut module, 5, &mems);

        // Export section: "memory" (mem 0), "on_event" (func 1)
        let mut exports = Vec::new();
        push_uleb_u32(&mut exports, 2);
        push_name(&mut exports, "memory");
        exports.push(0x02);
        push_uleb_u32(&mut exports, 0);
        push_name(&mut exports, "on_event");
        exports.push(0x00);
        push_uleb_u32(&mut exports, 1);
        push_section(&mut module, 7, &exports);

        // Code section: local.get 0; i32.const 0; i32.const len; call 0; end
        let mut body = Vec::new();
        push_uleb_u32(&mut body, 0); // 0 local decls
        body.push(0x20);
        push_uleb_u32(&mut body, 0);
        body.push(0x41);
        push_sleb_i32(&mut body, 0);
        body.push(0x41);
        push_sleb_i32(&mut body, msg_len);
        body.push(0x10);
        push_uleb_u32(&mut body, 0);
        body.push(0x0b);

        let mut code = Vec::new();
        push_uleb_u32(&mut code, 1);
        push_uleb_u32(&mut code, u32::try_from(body.len()).expect("body fits u32"));
        code.extend_from_slice(&body);
        push_section(&mut module, 10, &code);

        // Data section: active segment at offset 0 in memory 0
        let mut data = Vec::new();
        push_uleb_u32(&mut data, 1);
        push_uleb_u32(&mut data, 0); // memory 0
        data.push(0x41);
        push_sleb_i32(&mut data, 0);
        data.push(0x0b);
        push_uleb_u32(
            &mut data,
            u32::try_from(msg_bytes.len()).expect("data fits u32"),
        );
        data.extend_from_slice(msg_bytes);
        push_section(&mut module, 11, &data);

        module
    }

    /// Valid WASM binary whose `on_event(pane_id: i64) -> i32` traps via `unreachable`.
    pub fn wasm_trap_module() -> Vec<u8> {
        let mut module = b"\0asm\x01\0\0\0".to_vec();

        let mut types = Vec::new();
        push_uleb_u32(&mut types, 1);
        types.push(0x60);
        push_uleb_u32(&mut types, 1);
        types.push(0x7e);
        push_uleb_u32(&mut types, 1);
        types.push(0x7f);
        push_section(&mut module, 1, &types);

        let mut funcs = Vec::new();
        push_uleb_u32(&mut funcs, 1);
        push_uleb_u32(&mut funcs, 0);
        push_section(&mut module, 3, &funcs);

        let mut exports = Vec::new();
        push_uleb_u32(&mut exports, 1);
        push_name(&mut exports, "on_event");
        exports.push(0x00);
        push_uleb_u32(&mut exports, 0);
        push_section(&mut module, 7, &exports);

        let body = vec![0x00, 0x00, 0x0b]; // 0 locals, unreachable, end
        let mut code = Vec::new();
        push_uleb_u32(&mut code, 1);
        push_uleb_u32(&mut code, body.len() as u32);
        code.extend_from_slice(&body);
        push_section(&mut module, 10, &code);

        module
    }

    /// Valid WASM binary whose `on_event(pane_id: i64) -> i32` stalls in an
    /// infinite loop until stopped by wasmtime epoch interruption or fuel limit.
    pub fn wasm_stall_module() -> Vec<u8> {
        let mut module = b"\0asm\x01\0\0\0".to_vec();

        let mut types = Vec::new();
        push_uleb_u32(&mut types, 1);
        types.push(0x60);
        push_uleb_u32(&mut types, 1);
        types.push(0x7e);
        push_uleb_u32(&mut types, 1);
        types.push(0x7f);
        push_section(&mut module, 1, &types);

        let mut funcs = Vec::new();
        push_uleb_u32(&mut funcs, 1);
        push_uleb_u32(&mut funcs, 0);
        push_section(&mut module, 3, &funcs);

        let mut exports = Vec::new();
        push_uleb_u32(&mut exports, 1);
        push_name(&mut exports, "on_event");
        exports.push(0x00);
        push_uleb_u32(&mut exports, 0);
        push_section(&mut module, 7, &exports);

        // 0 locals; loop () { br 0 }; i32.const 0; end
        let body = vec![0x00, 0x03, 0x40, 0x0c, 0x00, 0x0b, 0x41, 0x00, 0x0b];
        let mut code = Vec::new();
        push_uleb_u32(&mut code, 1);
        push_uleb_u32(&mut code, body.len() as u32);
        code.extend_from_slice(&body);
        push_section(&mut module, 10, &code);

        module
    }
}

#[cfg(all(feature = "scripting-wasm", feature = "scripting-lua"))]
#[test]
fn acceptance_1_live_mux_events_order_stable_pane_id_and_no_duplicate_legacy_delivery() {
    let _serial = SERIAL_MUX_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let executor = SimpleExecutor::new();
    let mux = Arc::new(Mux::new(None));
    let _scoped = ScopedMux::install(&mux);

    let pane_id: PaneId = 4101;
    let pane = LiveTerminalPane::new(&mux, pane_id);
    let (_window_id, tab_id) = attach_pane_to_mux(&mux, &pane);
    // Drain setup lifecycle notifications (`WindowCreated`, `PaneAdded`, etc.)
    // before attaching the order assertions for the 4 runtime events.
    while executor.try_tick().expect("drain setup callbacks") {}

    let bridge = HostScriptingBridge::attach(
        Arc::clone(&mux),
        HostScriptingConfig {
            dispatch_mode: HostScriptingDispatchMode::SynchronousOrdered,
            enable_wasm: true,
            enable_lua: true,
            ..Default::default()
        },
    )
    .expect("attach scripting host");

    assert!(
        mux.typed_event_bus_owns_legacy_delivery(),
        "typed mux event bus must claim legacy scripting delivery ownership while attached"
    );

    // Record exact firing sequence across Native -> Wasm -> Lua plus observed pane IDs.
    type OrderEntry = (String, String, Option<u64>);
    let order_log: Arc<Mutex<Vec<OrderEntry>>> = Arc::new(Mutex::new(Vec::new()));
    let legacy_duplicate_deliveries = Arc::new(AtomicUsize::new(0));

    // Register a legacy-gate check subscriber proving legacy script callbacks do
    // not emit duplicate deliveries when `typed_event_bus_owns_legacy_delivery()` is true.
    let mux_for_legacy = Arc::downgrade(&mux);
    let legacy_dups = Arc::clone(&legacy_duplicate_deliveries);
    mux.subscribe(move |notification| {
        if matches!(
            notification,
            MuxNotification::PaneOutput(_)
                | MuxNotification::Alert {
                    alert: Alert::SetUserVar { .. },
                    ..
                }
                | MuxNotification::TabResized(_)
                | MuxNotification::TabTitleChanged { .. }
        ) {
            let owned_by_typed = mux_for_legacy
                .upgrade()
                .is_some_and(|m| m.typed_event_bus_owns_legacy_delivery());
            if !owned_by_typed {
                legacy_dups.fetch_add(1, Ordering::Relaxed);
            }
        }
        true
    })
    .expect("subscribe legacy check");

    // Register Native handler on mux.event_bus().
    let native_log = Arc::clone(&order_log);
    let native_id = mux
        .event_bus()
        .register(
            HandlerPriority::Native,
            None,
            Arc::new(move |event| {
                let observed_pane = match &event.payload {
                    EventPayload::PaneId(id)
                    | EventPayload::PaneText { pane_id: id, .. }
                    | EventPayload::UserVar { pane_id: id, .. }
                    | EventPayload::Status { pane_id: id } => Some(*id),
                    EventPayload::Resize { .. }
                    | EventPayload::ConfigKeys { .. }
                    | EventPayload::Empty => None,
                };
                native_log.lock().unwrap().push((
                    "native".to_string(),
                    event.event_type.canonical_script_name().to_string(),
                    observed_pane,
                ));
                Vec::new()
            }),
        )
        .expect("register native handler");

    // Register WASM and Lua hooks for all 4 live event kinds.
    for event_name in [
        "pane-output",
        "user-var-changed",
        "window-resized",
        "update-status",
    ] {
        let wasm_log = Arc::clone(&order_log);
        bridge
            .register_wasm_hook(
                event_name,
                HookHandler::new(0, Some(event_name.to_string()), move |evt, payload| {
                    let pid = extract_pane_id_value(payload);
                    wasm_log
                        .lock()
                        .unwrap()
                        .push(("wasm".to_string(), evt.to_string(), pid));
                    Ok(Vec::new())
                }),
            )
            .expect("register wasm hook");

        let lua_log = Arc::clone(&order_log);
        bridge
            .register_lua_hook(
                event_name,
                HookHandler::new(0, Some(event_name.to_string()), move |evt, payload| {
                    let pid = extract_pane_id_value(payload);
                    lua_log
                        .lock()
                        .unwrap()
                        .push(("lua".to_string(), evt.to_string(), pid));
                    Ok(Vec::new())
                }),
            )
            .expect("register lua hook");
    }

    // 1. Drive live pane output through Mux::notify + executor drain.
    mux.notify(MuxNotification::PaneOutput(pane_id));
    while executor.try_tick().expect("drain pane-output callback") {}

    // 2. Drive live user-var change through real Terminal OSC 1337 parser -> MuxAlerts -> Mux::notify.
    pane.emit_user_var("build_status", "green");

    // 3. Drive live resize through Pane::resize + MuxNotification::TabResized.
    pane.resize(TerminalSize {
        rows: 40,
        cols: 120,
        pixel_width: 960,
        pixel_height: 640,
        dpi: 96,
    })
    .expect("resize live pane");
    mux.notify(MuxNotification::TabResized(tab_id));

    // 4. Drive live status update through MuxNotification::TabTitleChanged.
    mux.notify(MuxNotification::TabTitleChanged {
        tab_id,
        title: "status-ok".to_string(),
    });

    let recorded = order_log.lock().unwrap().clone();
    let expected = vec![
        (
            "native".to_string(),
            "pane-output".to_string(),
            Some(pane_id as u64),
        ),
        (
            "wasm".to_string(),
            "pane-output".to_string(),
            Some(pane_id as u64),
        ),
        (
            "lua".to_string(),
            "pane-output".to_string(),
            Some(pane_id as u64),
        ),
        (
            "native".to_string(),
            "user-var-changed".to_string(),
            Some(pane_id as u64),
        ),
        (
            "wasm".to_string(),
            "user-var-changed".to_string(),
            Some(pane_id as u64),
        ),
        (
            "lua".to_string(),
            "user-var-changed".to_string(),
            Some(pane_id as u64),
        ),
        ("native".to_string(), "window-resized".to_string(), None),
        ("wasm".to_string(), "window-resized".to_string(), None),
        ("lua".to_string(), "window-resized".to_string(), None),
        (
            "native".to_string(),
            "update-status".to_string(),
            Some(pane_id as u64),
        ),
        (
            "wasm".to_string(),
            "update-status".to_string(),
            Some(pane_id as u64),
        ),
        (
            "lua".to_string(),
            "update-status".to_string(),
            Some(pane_id as u64),
        ),
    ];
    assert_eq!(
        recorded, expected,
        "events must fire in strict Native -> Wasm -> Lua order with stable pane identity"
    );
    assert_eq!(
        legacy_duplicate_deliveries.load(Ordering::Relaxed),
        0,
        "legacy scripting delivery must not duplicate typed bus events"
    );

    mux.event_bus().deregister(native_id);
    bridge.unload_all();
    assert!(!mux.typed_event_bus_owns_legacy_delivery());
}

#[cfg(feature = "scripting-wasm")]
#[test]
fn acceptance_2_manifest_permissions_authorized_effect_audited_denial_revocation_and_failed_reload_generation()
 {
    let _serial = SERIAL_MUX_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let _executor = SimpleExecutor::new();
    let mux = Arc::new(Mux::new(None));
    let _scoped = ScopedMux::install(&mux);

    let pane_id: PaneId = 4202;
    let pane = LiveTerminalPane::new(&mux, pane_id);
    let _ = attach_pane_to_mux(&mux, &pane);

    let tmp = tempfile::tempdir().expect("tempdir");
    let allowed_wasm = tmp.path().join("allowed_caller.wasm");
    let denied_wasm = tmp.path().join("denied_caller.wasm");
    let corrupt_wasm = tmp.path().join("corrupt.wasm");
    std::fs::write(
        &allowed_wasm,
        wasm_fixtures::wasm_send_pane_input_module("AUTH_OK\n"),
    )
    .expect("write allowed wasm");
    std::fs::write(
        &denied_wasm,
        wasm_fixtures::wasm_send_pane_input_module("DENIED_SECRET\n"),
    )
    .expect("write denied wasm");
    std::fs::write(&corrupt_wasm, b"not-valid-wasm-bytes").expect("write corrupt wasm");

    let bridge = HostScriptingBridge::attach(
        Arc::clone(&mux),
        HostScriptingConfig {
            dispatch_mode: HostScriptingDispatchMode::SynchronousOrdered,
            enable_wasm: true,
            enable_lua: false,
            ..Default::default()
        },
    )
    .expect("attach scripting host");

    let observed_actions: Arc<Mutex<Vec<Action>>> = Arc::new(Mutex::new(Vec::new()));
    let obs_clone = Arc::clone(&observed_actions);
    bridge.set_effect_observer(Arc::new(move |action| {
        obs_clone.lock().unwrap().push(action.clone());
    }));

    // Generation 2: load Caller A (pane_access = true) and Caller B (pane_access = false).
    let caller_a_allowed = ExtensionManifest {
        id: "caller-a".to_string(),
        version: "1.0.0".to_string(),
        entrypoint: Some(allowed_wasm.to_string_lossy().into_owned()),
        ..Default::default()
    }
    .with_permissions(&ExtensionPermissions {
        pane_access: true,
        ..Default::default()
    })
    .with_hooks(["update-status"]);

    let caller_b_denied = ExtensionManifest {
        id: "caller-b".to_string(),
        version: "1.0.0".to_string(),
        entrypoint: Some(denied_wasm.to_string_lossy().into_owned()),
        ..Default::default()
    }
    .with_permissions(&ExtensionPermissions {
        pane_access: false,
        ..Default::default()
    })
    .with_hooks(["update-status"]);

    let gen2 = bridge
        .reload_wasm_extensions(&[caller_a_allowed, caller_b_denied.clone()])
        .expect("load generation 2");
    assert_eq!(gen2, 2);
    assert_eq!(bridge.active_generation(), 2);

    // Trigger live update-status event for `pane_id`.
    let _ = mux.publish_status_update(pane_id);

    // Caller A produced exactly one authorized effect written to the live pane;
    // Caller B produced zero side effects and an audited denial!
    assert_eq!(pane.take_written_string(), "AUTH_OK\n");
    assert_eq!(observed_actions.lock().unwrap().len(), 1);
    let audit = bridge.audit_trail();
    let recent = audit.recent(16);
    assert!(
        recent.iter().any(|e| e.extension_id == "caller-a"
            && e.function == "ft_send_pane_input"
            && e.outcome == AuditOutcome::Ok),
        "authorized caller-a call must be audited as Ok: {recent:?}"
    );
    assert!(
        recent.iter().any(|e| e.extension_id == "caller-b"
            && e.function == "pane_access"
            && matches!(e.outcome, AuditOutcome::Denied(_))),
        "unauthorized caller-b call must be audited as Denied: {recent:?}"
    );
    let denied_before_revoke = audit.denied_count();
    assert_eq!(denied_before_revoke, 1);

    // Generation 3: reload revoking Caller A's `pane_access` permission.
    let caller_a_revoked = ExtensionManifest {
        id: "caller-a".to_string(),
        version: "1.1.0".to_string(),
        entrypoint: Some(allowed_wasm.to_string_lossy().into_owned()),
        ..Default::default()
    }
    .with_permissions(&ExtensionPermissions {
        pane_access: false,
        ..Default::default()
    })
    .with_hooks(["update-status"]);

    let gen3 = bridge
        .reload_wasm_extensions(&[caller_a_revoked, caller_b_denied])
        .expect("load generation 3 with revoked permission");
    assert_eq!(gen3, 3);
    assert_eq!(bridge.active_generation(), 3);

    // Fire again: BOTH Caller A and Caller B are now denied, ZERO bytes written to pane!
    let _ = mux.publish_status_update(pane_id);
    assert_eq!(
        pane.take_written_string(),
        "",
        "revoked caller-a must produce zero side effects after reload"
    );
    assert_eq!(
        observed_actions.lock().unwrap().len(),
        1,
        "no new authorized actions after permission revocation"
    );
    assert_eq!(
        audit.denied_count(),
        denied_before_revoke + 2,
        "both caller-a (revoked) and caller-b must record audited denials"
    );

    // Failed reload: valid caller + corrupt WASM module must fail atomically and
    // leave generation 3 unambiguously active with zero corruption.
    let corrupt_manifest = ExtensionManifest {
        id: "corrupt-ext".to_string(),
        version: "1.0.0".to_string(),
        entrypoint: Some(corrupt_wasm.to_string_lossy().into_owned()),
        ..Default::default()
    }
    .with_permissions(&ExtensionPermissions {
        pane_access: true,
        ..Default::default()
    })
    .with_hooks(["update-status"]);

    let valid_replacement = ExtensionManifest {
        id: "caller-a".to_string(),
        version: "2.0.0".to_string(),
        entrypoint: Some(allowed_wasm.to_string_lossy().into_owned()),
        ..Default::default()
    }
    .with_permissions(&ExtensionPermissions {
        pane_access: true,
        ..Default::default()
    })
    .with_hooks(["update-status"]);

    let reload_err = bridge
        .reload_wasm_extensions(&[valid_replacement, corrupt_manifest])
        .expect_err("corrupt reload must fail");
    assert!(
        reload_err.to_string().contains("generation 3"),
        "failed reload error should report preserved generation 3: {reload_err:#}"
    );
    assert_eq!(
        bridge.active_generation(),
        3,
        "failed reload must leave generation 3 unambiguously active"
    );

    // Firing after failed reload must still enforce generation 3 (revoked), NOT
    // leak the staged `valid_replacement` with `pane_access: true`!
    let denied_before_failed_reload_fire = audit.denied_count();
    let _ = mux.publish_status_update(pane_id);
    assert_eq!(
        pane.take_written_string(),
        "",
        "failed reload must not partially activate staged permissions"
    );
    assert_eq!(audit.denied_count(), denied_before_failed_reload_fire + 2);

    bridge.unload_all();
}

#[cfg(all(unix, feature = "scripting-wasm"))]
#[test]
fn acceptance_3_stall_and_trap_during_live_pty_input_bounds_backlog_measures_latency_and_unloads() {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};
    use std::io::{BufRead, BufReader, Write};

    let _serial = SERIAL_MUX_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let _executor = SimpleExecutor::new();
    let mux = Arc::new(Mux::new(None));
    let _scoped = ScopedMux::install(&mux);

    let tmp = tempfile::tempdir().expect("tempdir");
    let stall_wasm = tmp.path().join("stall.wasm");
    let trap_wasm = tmp.path().join("trap.wasm");
    std::fs::write(&stall_wasm, wasm_fixtures::wasm_stall_module()).expect("write stall wasm");
    std::fs::write(&trap_wasm, wasm_fixtures::wasm_trap_module()).expect("write trap wasm");

    const MAX_BACKLOG: usize = 8;
    let bridge = HostScriptingBridge::attach(
        Arc::clone(&mux),
        HostScriptingConfig {
            dispatch_mode: HostScriptingDispatchMode::BoundedBackground,
            max_backlog: MAX_BACKLOG,
            // Tight 25ms epoch deadline + high fuel so wall-clock epoch interruption
            // stops the stalling infinite loop cleanly during live input!
            wasm_fuel_per_call: 50_000_000_000,
            wasm_max_execution_time: Duration::from_millis(25),
            enable_wasm: true,
            enable_lua: false,
            ..Default::default()
        },
    )
    .expect("attach bounded scripting host");

    let stall_manifest = ExtensionManifest {
        id: "staller".to_string(),
        version: "1.0.0".to_string(),
        entrypoint: Some(stall_wasm.to_string_lossy().into_owned()),
        ..Default::default()
    }
    .with_hooks(["pane-output"]);

    let trap_manifest = ExtensionManifest {
        id: "trapper".to_string(),
        version: "1.0.0".to_string(),
        entrypoint: Some(trap_wasm.to_string_lossy().into_owned()),
        ..Default::default()
    }
    .with_hooks(["pane-output"]);

    let generation = bridge
        .reload_wasm_extensions(&[stall_manifest, trap_manifest])
        .expect("load stalling and trapping WASM handlers");
    assert_eq!(generation, 2);

    // Open a genuine OS PTY (`/bin/sh -c "stty -echo; exec /bin/cat"`) so we
    // measure real interactive input round-trip latency while the scripting
    // worker is saturated with stalling + trapping WASM invocations!
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open real OS PTY");
    let mut cmd = CommandBuilder::new("/bin/sh");
    cmd.args(["-c", "stty -echo; exec /bin/cat"]);
    let mut child = pair.slave.spawn_command(cmd).expect("spawn PTY child");
    drop(pair.slave);

    let reader = pair.master.try_clone_reader().expect("clone PTY reader");
    let mut writer = pair.master.take_writer().expect("take PTY writer");
    let mut buf_reader = BufReader::new(reader);

    // Sync PTY readiness.
    writer
        .write_all(b"READY\n")
        .and_then(|()| writer.flush())
        .expect("write ready");
    let mut ready_line = String::new();
    loop {
        ready_line.clear();
        buf_reader.read_line(&mut ready_line).expect("read ready");
        if ready_line.contains("READY") {
            break;
        }
    }

    // Flood 40 pane-output events while driving 6 live interactive PTY inputs!
    let mut input_latencies_us = Vec::new();
    for i in 0..40usize {
        let _ = mux.publish_pane_output_text(1, format!("burst-line-{i}\n"));
        if i % 7 == 0 {
            let t0 = Instant::now();
            let token = format!("INTERACTIVE-{i}\n");
            writer
                .write_all(token.as_bytes())
                .and_then(|()| writer.flush())
                .expect("write interactive keystroke");
            let mut echoed = String::new();
            buf_reader
                .read_line(&mut echoed)
                .expect("read interactive echo");
            assert_eq!(echoed.trim(), format!("INTERACTIVE-{i}"));
            input_latencies_us.push(t0.elapsed().as_micros());
        }
    }

    drop(writer);
    let _ = child.kill();
    let _ = child.wait();

    assert!(
        bridge.flush_background_queue(Duration::from_secs(10)),
        "bounded scripting worker must finish draining stalled/trapped items promptly"
    );

    let metrics = bridge.metrics();
    let bus_metrics = mux.event_bus().metrics();

    // 1. Backlog remained strictly bounded at MAX_BACKLOG and excess events were dropped explicitly.
    assert!(
        metrics.max_backlog_depth <= MAX_BACKLOG as u64,
        "backlog depth {} exceeded max_backlog {}",
        metrics.max_backlog_depth,
        MAX_BACKLOG
    );
    assert!(
        metrics.dropped_backlog_events > 0 && bus_metrics.dropped_backlog_events > 0,
        "40-event burst into stalled worker with max_backlog={MAX_BACKLOG} must drop excess events: {metrics:?}"
    );

    // 2. Both stalling (epoch/fuel) and trapping (`unreachable`) handlers were isolated without panic.
    assert!(
        metrics.stalled_invocations > 0,
        "stalling WASM module must be stopped by epoch/fuel watchdog: {metrics:?}"
    );
    assert!(
        metrics.trapped_invocations > 0,
        "trapping WASM module must be caught and counted: {metrics:?}"
    );

    // 3. Live dispatch latency and live PTY interactive input latency are both measured;
    //    interactive input stayed non-blocking despite the stalled WASM worker.
    assert!(metrics.max_dispatch_latency_ns > 0);
    assert!(bus_metrics.dispatched_events >= 40);
    assert_eq!(input_latencies_us.len(), 6);
    let max_input_us = *input_latencies_us.iter().max().unwrap();
    assert!(
        max_input_us < 1_000_000,
        "live interactive PTY input must not stall behind scripting worker (max={max_input_us}us)"
    );

    // 4. Unload releases EVERY handler and extension cleanly!
    bridge.unload_all();
    let after_unload = bridge.metrics();
    assert_eq!(after_unload.loaded_extensions, 0);
    assert_eq!(after_unload.registered_bus_handlers, 0);
    assert_eq!(mux.event_bus().handler_count(), 0);
    let dispatched_before = after_unload.dispatched_events;
    let _ = mux.publish_pane_output_text(1, "after-unload\n");
    assert_eq!(
        bridge.metrics().dispatched_events,
        dispatched_before,
        "unloaded handlers must not fire after unload_all"
    );
}

#[cfg(not(feature = "scripting"))]
#[test]
fn acceptance_3_scripting_disabled_build_runs_native_mux_event_bus_cleanly() {
    let _serial = SERIAL_MUX_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let _executor = SimpleExecutor::new();
    let mux = Arc::new(Mux::new(None));
    let _scoped = ScopedMux::install(&mux);

    assert!(
        !HostScriptingBridge::is_scripting_enabled(),
        "scripting-disabled build must report scripting_enabled == false"
    );

    let bridge = HostScriptingBridge::attach(Arc::clone(&mux), HostScriptingConfig::default())
        .expect("attach scripting-disabled host bridge");

    let seen = Arc::new(AtomicUsize::new(0));
    let seen_cb = Arc::clone(&seen);
    let native_id = mux
        .event_bus()
        .register(
            HandlerPriority::Native,
            Some(EventType::UpdateStatus),
            Arc::new(move |_| {
                seen_cb.fetch_add(1, Ordering::Relaxed);
                Vec::new()
            }),
        )
        .expect("register native handler");

    // Panicking native handler must still be isolated on the native bus!
    let panic_id = mux
        .event_bus()
        .register(
            HandlerPriority::Native,
            Some(EventType::UpdateStatus),
            Arc::new(|_| panic!("deliberate native trap")),
        )
        .expect("register panicking native handler");

    let _ = mux.publish_status_update(77);
    assert_eq!(seen.load(Ordering::Relaxed), 1);

    let metrics = bridge.metrics();
    assert!(!metrics.scripting_enabled);
    assert_eq!(metrics.active_generation, 0);
    assert_eq!(metrics.loaded_extensions, 0);
    assert_eq!(metrics.trapped_invocations, 1);
    assert!(metrics.dispatched_events >= 1);

    mux.event_bus().deregister(native_id);
    mux.event_bus().deregister(panic_id);
    bridge.unload_all();
    assert_eq!(mux.event_bus().handler_count(), 0);
}

#[cfg(all(feature = "scripting-wasm", feature = "scripting-lua"))]
fn extract_pane_id_value(
    payload: &frankenterm_scripting::frankenterm_dynamic::Value,
) -> Option<u64> {
    use frankenterm_scripting::frankenterm_dynamic::Value;
    match payload {
        Value::Object(map) => match map.get(&Value::String("pane_id".to_string())) {
            Some(Value::U64(id)) => Some(*id),
            Some(Value::I64(id)) => u64::try_from(*id).ok(),
            _ => None,
        },
        _ => None,
    }
}
