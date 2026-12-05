//! FrankenTerm's shipped pattern engine, secret redactor and TOON encoder, built
//! for the browser.
//!
//! Nothing here re-implements the engine. `patterns.rs` and
//! `misra_gries_top_k.rs` are compiled from frankenterm-core's own source files
//! with `#[path]`, the way crates/frankenterm-redactor includes `redactor.rs`.
//! The redactor is the real `frankenterm-redactor` crate (by path), the
//! `PatternsTuning` constants come from the real
//! `frankenterm-core-config-types` crate, and TOON is the same `toon_rust`
//! revision `ft robot --format toon` links.
//!
//! What this crate supplies is the handful of `crate::` items `patterns.rs`
//! names that live elsewhere in frankenterm-core:
//!
//! | `patterns.rs` uses                    | real definition                         | here                         |
//! |---------------------------------------|-----------------------------------------|------------------------------|
//! | `crate::Result`, `crate::error::PatternError` | frankenterm-core/src/error.rs     | `error` (copied enum)        |
//! | `crate::config::{PatternsConfig, PackOverride}` | frankenterm-core/src/config.rs  | `config` (copied structs)    |
//! | `crate::policy::Redactor`             | re-export of `crate::redactor::Redactor` | re-export of frankenterm-redactor's |
//! | `crate::tuning_config`                | re-export of frankenterm-core-config-types | the same re-export        |
//! | `crate::deserialize_finite_f64`, `crate::try_update_atomic_u64` | frankenterm-core/src/lib.rs | copied below      |
//!
//! `api` turns JSON requests into JSON responses; `abi` exports it to
//! WebAssembly as a plain C ABI (no wasm-bindgen).

// The only `unsafe` in this crate is the `#[unsafe(no_mangle)]` attribute on
// the exports in `abi`, which allows it locally. There is no raw-pointer code.
#![deny(unsafe_code)]

pub mod config;
pub mod error;

pub use error::{Error, Result};

/// `frankenterm_core::tuning_config` is this same re-export.
pub use frankenterm_core_config_types::tuning_config;

/// `frankenterm_core::policy` re-exports `crate::redactor::Redactor`; the
/// redactor crate compiles that same `redactor.rs`.
pub mod policy {
    pub use frankenterm_redactor::Redactor;
}

/// Copied from frankenterm-core/src/lib.rs.
///
/// Decode finite numeric fields even when Serde's tagged/untagged enum
/// buffering receives serde_json's arbitrary-precision number representation.
pub fn deserialize_finite_f64<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<f64, D::Error> {
    let number = <serde_json::Number as serde::Deserialize>::deserialize(deserializer)?;
    number
        .as_f64()
        .filter(|value| value.is_finite())
        .ok_or_else(|| serde::de::Error::custom("expected a finite f64"))
}

/// Copied from frankenterm-core/src/lib.rs.
///
/// Explicit checked-CAS update shared by counters with fail-closed semantics.
#[inline]
pub(crate) fn try_update_atomic_u64(
    counter: &std::sync::atomic::AtomicU64,
    set_order: std::sync::atomic::Ordering,
    fetch_order: std::sync::atomic::Ordering,
    mut update: impl FnMut(u64) -> Option<u64>,
) -> std::result::Result<u64, u64> {
    let mut current = counter.load(fetch_order);
    loop {
        let Some(next) = update(current) else {
            return Err(current);
        };
        match counter.compare_exchange_weak(current, next, set_order, fetch_order) {
            Ok(previous) => return Ok(previous),
            Err(observed) => current = observed,
        }
    }
}

#[path = "../../../../crates/frankenterm-core/src/misra_gries_top_k.rs"]
pub mod misra_gries_top_k;

#[allow(dead_code, clippy::all, clippy::pedantic)]
#[path = "../../../../crates/frankenterm-core/src/patterns.rs"]
pub mod patterns;

pub mod api;

mod abi;
