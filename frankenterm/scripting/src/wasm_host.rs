//! Host function definitions for WASM extensions.
//!
//! These functions form the FrankenTerm API that WASM extensions can call.
//! When registered via [`register_host_functions`], each dispatches through the
//! per-extension [`SandboxEnforcer`] (constructed from the extension manifest's
//! `[permissions]`) for permission checks and audit logging before executing
//! any terminal side effect.

use crate::audit::AuditOutcome;
use crate::sandbox::SandboxEnforcer;
use crate::types::Action;
use std::collections::BTreeMap;
use std::sync::Arc;
use wasmtime::{Caller, Linker, StoreLimits};
use wasmtime_wasi::p2::pipe::MemoryOutputPipe;

/// State accessible to host functions from within a WASM call.
pub struct HostState {
    /// Sandbox enforcer for permission checks.
    pub enforcer: Arc<SandboxEnforcer>,
    /// WASI context for preview1 support.
    pub wasi: wasmtime_wasi::p1::WasiP1Ctx,
    /// Optional captured stdout pipe for `_start` config/event outputs.
    pub stdout: Option<MemoryOutputPipe>,
    /// Per-store resource limiter enforcing the memory cap.
    pub limits: StoreLimits,
    /// Buffer for data returned from host to WASM.
    pub return_buffer: Vec<u8>,
    /// Log messages collected during this invocation.
    pub log_messages: Vec<(i32, String)>,
    /// Authorized terminal actions emitted by permission-checked host calls.
    pub emitted_actions: Vec<Action>,
}

impl HostState {
    /// Create new host state with the given enforcer and WASI context.
    pub fn new(enforcer: Arc<SandboxEnforcer>, wasi: wasmtime_wasi::p1::WasiP1Ctx) -> Self {
        Self {
            enforcer,
            wasi,
            stdout: None,
            limits: StoreLimits::default(),
            return_buffer: Vec::new(),
            log_messages: Vec::new(),
            emitted_actions: Vec::new(),
        }
    }

    /// Create host state with captured stdout and enforced memory limits for [`crate::WasmEngine`].
    pub fn with_engine_state(
        enforcer: Arc<SandboxEnforcer>,
        wasi: wasmtime_wasi::p1::WasiP1Ctx,
        stdout: MemoryOutputPipe,
        limits: StoreLimits,
    ) -> Self {
        Self {
            enforcer,
            wasi,
            stdout: Some(stdout),
            limits,
            return_buffer: Vec::new(),
            log_messages: Vec::new(),
            emitted_actions: Vec::new(),
        }
    }

    /// Access the WASI context mutably (for p1 linker integration).
    pub fn wasi_ctx(&mut self) -> &mut wasmtime_wasi::p1::WasiP1Ctx {
        &mut self.wasi
    }
}

/// Register all FrankenTerm host functions with the given linker.
pub fn register_host_functions(linker: &mut Linker<HostState>) -> anyhow::Result<()> {
    // ft_log(level: i32, msg_ptr: i32, msg_len: i32)
    linker.func_wrap(
        "frankenterm",
        "ft_log",
        |mut caller: Caller<'_, HostState>, level: i32, msg_ptr: i32, msg_len: i32| {
            let msg = read_wasm_string(&mut caller, msg_ptr, msg_len).unwrap_or_default();
            caller.data_mut().log_messages.push((level, msg.clone()));
            caller.data().enforcer.record_call(
                "ft_log",
                &format!("level={level} msg={}", truncate(&msg, 80)),
                AuditOutcome::Ok,
            );
        },
    )?;

    // ft_get_env(key_ptr: i32, key_len: i32) -> i32
    // Returns length of value written to return_buffer, or -1 if denied/missing.
    linker.func_wrap(
        "frankenterm",
        "ft_get_env",
        |mut caller: Caller<'_, HostState>, key_ptr: i32, key_len: i32| -> i32 {
            let key = match read_wasm_string(&mut caller, key_ptr, key_len) {
                Some(k) => k,
                None => return -1,
            };

            if caller.data().enforcer.check_env_var(&key).is_err() {
                return -1;
            }

            match std::env::var(&key) {
                Ok(val) => {
                    let bytes = val.into_bytes();
                    let len = bytes.len() as i32;
                    caller.data_mut().return_buffer = bytes;
                    len
                }
                Err(_) => -1,
            }
        },
    )?;

    // ft_return_buffer_read(out_ptr: i32, out_len: i32) -> i32
    // Copy data from host return_buffer into WASM memory.
    // Returns bytes actually written.
    linker.func_wrap(
        "frankenterm",
        "ft_return_buffer_read",
        |mut caller: Caller<'_, HostState>, out_ptr: i32, out_len: i32| -> i32 {
            let Ok(start) = usize::try_from(out_ptr) else {
                return -1;
            };
            let Ok(max_len) = usize::try_from(out_len) else {
                return -1;
            };

            let buf = caller.data().return_buffer.clone();
            let to_write = buf.len().min(max_len);
            if to_write == 0 {
                return 0;
            }

            let memory = match caller.get_export("memory") {
                Some(wasmtime::Extern::Memory(m)) => m,
                _ => return -1,
            };

            let data = memory.data_mut(&mut caller);
            let Some(end) = start.checked_add(to_write) else {
                return -1;
            };
            if end > data.len() {
                return -1;
            }

            data[start..end].copy_from_slice(&buf[..to_write]);
            to_write as i32
        },
    )?;

    // ft_send_pane_input(pane_id: i64, ptr: i32, len: i32) -> i32
    // Sends UTF-8 input to `pane_id` iff the extension manifest grants `pane_access`.
    // Returns bytes accepted, or -1 if denied/invalid (with zero side effect).
    linker.func_wrap(
        "frankenterm",
        "ft_send_pane_input",
        |mut caller: Caller<'_, HostState>, pane_id: i64, ptr: i32, len: i32| -> i32 {
            let Ok(pane_id_u64) = u64::try_from(pane_id) else {
                return -1;
            };
            let Some(text) = read_wasm_string(&mut caller, ptr, len) else {
                return -1;
            };
            if caller
                .data()
                .enforcer
                .check_pane_access(pane_id_u64)
                .is_err()
            {
                return -1;
            }
            let accepted = i32::try_from(text.len()).unwrap_or(i32::MAX);
            caller.data().enforcer.record_call(
                "ft_send_pane_input",
                &format!("pane_id={pane_id_u64} len={}", text.len()),
                AuditOutcome::Ok,
            );
            caller.data_mut().emitted_actions.push(Action::SendInput {
                pane_id: Some(pane_id_u64),
                text,
            });
            accepted
        },
    )?;

    // ft_set_user_var(pane_id: i64, key_ptr: i32, key_len: i32, val_ptr: i32, val_len: i32) -> i32
    // Emits a `set_user_var` action iff the extension manifest grants `pane_access`.
    linker.func_wrap(
        "frankenterm",
        "ft_set_user_var",
        |mut caller: Caller<'_, HostState>,
         pane_id: i64,
         key_ptr: i32,
         key_len: i32,
         val_ptr: i32,
         val_len: i32|
         -> i32 {
            let Ok(pane_id_u64) = u64::try_from(pane_id) else {
                return -1;
            };
            let Some(key) = read_wasm_string(&mut caller, key_ptr, key_len) else {
                return -1;
            };
            let Some(value) = read_wasm_string(&mut caller, val_ptr, val_len) else {
                return -1;
            };
            if caller
                .data()
                .enforcer
                .check_pane_access(pane_id_u64)
                .is_err()
            {
                return -1;
            }
            caller.data().enforcer.record_call(
                "ft_set_user_var",
                &format!("pane_id={pane_id_u64} key={}", truncate(&key, 64)),
                AuditOutcome::Ok,
            );
            let mut map = BTreeMap::new();
            map.insert(
                frankenterm_dynamic::Value::String("pane_id".to_string()),
                frankenterm_dynamic::Value::U64(pane_id_u64),
            );
            map.insert(
                frankenterm_dynamic::Value::String("key".to_string()),
                frankenterm_dynamic::Value::String(key),
            );
            map.insert(
                frankenterm_dynamic::Value::String("value".to_string()),
                frankenterm_dynamic::Value::String(value),
            );
            caller.data_mut().emitted_actions.push(Action::Custom {
                name: "set_user_var".to_string(),
                payload: frankenterm_dynamic::Value::Object(map.into()),
            });
            0
        },
    )?;

    Ok(())
}

/// Read a UTF-8 string from WASM linear memory.
fn read_wasm_string(caller: &mut Caller<'_, HostState>, ptr: i32, len: i32) -> Option<String> {
    if ptr < 0 || len < 0 {
        return None;
    }
    if len == 0 {
        return Some(String::new());
    }

    let memory = match caller.get_export("memory") {
        Some(wasmtime::Extern::Memory(m)) => m,
        _ => return None,
    };

    let start = usize::try_from(ptr).ok()?;
    let len = usize::try_from(len).ok()?;
    let end = start.checked_add(len)?;
    let data = memory.data(caller);

    if end > data.len() {
        return None;
    }

    std::str::from_utf8(&data[start..end])
        .ok()
        .map(String::from)
}

fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }

    let end = s
        .char_indices()
        .map(|(idx, _)| idx)
        .take_while(|idx| *idx <= max)
        .last()
        .unwrap_or(0);
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::AuditTrail;
    use crate::manifest::ExtensionPermissions;
    use crate::sandbox::SandboxConfig;

    fn test_enforcer() -> Arc<SandboxEnforcer> {
        let config = SandboxConfig::from_permissions(
            "test-ext".to_string(),
            ExtensionPermissions {
                environment: vec!["TERM".to_string(), "HOME".to_string()],
                ..Default::default()
            },
        );
        let audit = Arc::new(AuditTrail::new(100));
        Arc::new(SandboxEnforcer::new(config, audit))
    }

    #[test]
    fn host_state_creates() {
        let enforcer = test_enforcer();
        let wasi = wasmtime_wasi::WasiCtxBuilder::new().build_p1();
        let state = HostState::new(enforcer, wasi);
        assert!(state.return_buffer.is_empty());
        assert!(state.log_messages.is_empty());
    }

    #[test]
    fn register_functions_succeeds() {
        let mut config = wasmtime::Config::new();
        config.consume_fuel(true);
        config.wasm_component_model(true);
        let engine = wasmtime::Engine::new(&config).unwrap();
        let mut linker = Linker::new(&engine);

        // Should not panic
        register_host_functions(&mut linker).unwrap();
    }

    #[test]
    fn truncate_short_string() {
        assert_eq!(truncate("hello", 10), "hello");
    }

    #[test]
    fn truncate_long_string() {
        assert_eq!(truncate("hello world", 5), "hello");
    }

    #[test]
    fn truncate_does_not_split_utf8() {
        assert_eq!(truncate("éclair", 1), "");
        assert_eq!(truncate("éclair", 2), "é");
        assert_eq!(truncate("éclair", 3), "éc");
    }
}
