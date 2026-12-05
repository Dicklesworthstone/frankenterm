//! The slice of `frankenterm_core::error` that `patterns.rs` uses.
//!
//! `PatternError` is a copy of the enum in crates/frankenterm-core/src/error.rs
//! (same variants, same `Display` text). The real `Error` has some thirty
//! variants for storage, workflows, wezterm and so on; the engine only ever
//! builds `Error::Pattern` (via `PatternError::..(..).into()`), so that is the
//! one variant kept, with the real message prefix. The real
//! `PatternError::remediation()` is CLI advice and is left out.

use thiserror::Error;

/// Result alias matching `frankenterm_core::Result`.
pub type Result<T> = std::result::Result<T, Error>;

/// Main error type (the pattern-engine subset of `frankenterm_core::Error`).
#[derive(Error, Debug)]
pub enum Error {
    /// Pattern matching errors
    #[error("Pattern error: {0}")]
    Pattern(#[from] PatternError),
}

/// Pattern-specific errors
#[derive(Error, Debug)]
pub enum PatternError {
    #[error("Invalid rule: {0}")]
    InvalidRule(String),

    #[error("Invalid regex: {0}")]
    InvalidRegex(String),

    #[error("Pack not found: {0}")]
    PackNotFound(String),

    #[error("Match timeout")]
    MatchTimeout,
}
