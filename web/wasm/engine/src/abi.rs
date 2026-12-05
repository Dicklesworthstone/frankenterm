//! The WebAssembly exports: a plain C ABI, no wasm-bindgen.
//!
//! ```text
//! alloc(len) -> ptr              reserve `len` bytes for a request
//! dealloc(ptr, len)              release a request or a response
//! detect|rules|redact|toon|bench(ptr, len) -> ptr
//! ```
//!
//! The caller writes a UTF-8 JSON request into the bytes `alloc` returned and
//! passes `(ptr, len)`. The returned pointer addresses a response laid out as a
//! little-endian `u32` byte length followed by that many bytes of UTF-8 JSON;
//! the caller reads it and calls `dealloc(ptr, 4 + length)`.
//!
//! Every buffer handed out is a `Vec<u8>` kept in a table keyed by its address,
//! so this module never turns an address back into a reference: requests are
//! read from the table, and an address the table does not hold is answered
//! with `{"error": ...}`. The only `unsafe` is the `#[unsafe(no_mangle)]`
//! attribute that gives each export its plain name.
#![allow(unsafe_code)]

use std::cell::RefCell;
use std::collections::HashMap;

use crate::api::{self, Op};

thread_local! {
    static BUFFERS: RefCell<HashMap<usize, Vec<u8>>> = RefCell::new(HashMap::new());
}

fn keep(buffer: Vec<u8>) -> usize {
    let ptr = buffer.as_ptr() as usize;
    BUFFERS.with(|buffers| buffers.borrow_mut().insert(ptr, buffer));
    ptr
}

fn call(op: Op, ptr: usize, len: usize) -> usize {
    let response = BUFFERS.with(|buffers| match buffers.borrow().get(&ptr) {
        Some(request) if len <= request.len() => api::handle(op, &request[..len]),
        Some(_) => api::error_json("request length exceeds its allocation"),
        None => api::error_json("request pointer was not returned by alloc"),
    });
    let length = u32::try_from(response.len()).unwrap_or(u32::MAX);
    let mut framed = Vec::with_capacity(4 + response.len());
    framed.extend_from_slice(&length.to_le_bytes());
    framed.extend_from_slice(response.as_bytes());
    keep(framed)
}

/// Reserve `len` zeroed bytes and return their address.
#[unsafe(no_mangle)]
pub extern "C" fn alloc(len: usize) -> usize {
    // At least one byte, so every live buffer has its own address.
    keep(vec![0; len.max(1)])
}

/// Release a buffer returned by `alloc` or by an operation.
#[unsafe(no_mangle)]
pub extern "C" fn dealloc(ptr: usize, _len: usize) {
    BUFFERS.with(|buffers| buffers.borrow_mut().remove(&ptr));
}

/// `{text, agent?}` -> `{detections, bytes, elapsed_us}`
#[unsafe(no_mangle)]
pub extern "C" fn detect(ptr: usize, len: usize) -> usize {
    call(Op::Detect, ptr, len)
}

/// (request ignored) -> `{rules, packs, engine_init_us}`
#[unsafe(no_mangle)]
pub extern "C" fn rules(ptr: usize, len: usize) -> usize {
    call(Op::Rules, ptr, len)
}

/// `{text}` -> `{text, count, patterns, spans, elapsed_us}`
#[unsafe(no_mangle)]
pub extern "C" fn redact(ptr: usize, len: usize) -> usize {
    call(Op::Redact, ptr, len)
}

/// `{json}` or `{value}` -> `{toon, json, json_tokens, toon_tokens, savings_pct, elapsed_us}`
#[unsafe(no_mangle)]
pub extern "C" fn toon(ptr: usize, len: usize) -> usize {
    call(Op::Toon, ptr, len)
}

/// `{text, iterations, op, agent?}` -> `{op, iterations, bytes, elapsed_us, mb_per_s, found}`
#[unsafe(no_mangle)]
pub extern "C" fn bench(ptr: usize, len: usize) -> usize {
    call(Op::Bench, ptr, len)
}
