//! Pinned `ft robot` JSON Schema catalog embedded directly from `docs/json-schema/`.
//!
//! Downstream embedders (such as FrankenOS services) consume these pinned schemas
//! and their SHA-256 digests without touching host filesystems or ambient tooling.

use sha2::{Digest, Sha256};

/// Metadata and raw Draft 2020-12 JSON Schema text for one pinned robot contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PinnedRobotSchema {
    pub name: &'static str,
    pub schema_id: &'static str,
    pub raw_json: &'static str,
}

pub const SCHEMA_ENVELOPE: PinnedRobotSchema = PinnedRobotSchema {
    name: "wa-robot-envelope.json",
    schema_id: "https://wezterm-automata.dev/schemas/wa-robot-envelope.json",
    raw_json: include_str!("../../../docs/json-schema/wa-robot-envelope.json"),
};

pub const SCHEMA_WAIT_FOR: PinnedRobotSchema = PinnedRobotSchema {
    name: "wa-robot-wait-for.json",
    schema_id: "https://wezterm-automata.dev/schemas/wa-robot-wait-for.json",
    raw_json: include_str!("../../../docs/json-schema/wa-robot-wait-for.json"),
};

pub const SCHEMA_GET_TEXT: PinnedRobotSchema = PinnedRobotSchema {
    name: "wa-robot-get-text.json",
    schema_id: "https://wezterm-automata.dev/schemas/wa-robot-get-text.json",
    raw_json: include_str!("../../../docs/json-schema/wa-robot-get-text.json"),
};

pub const SCHEMA_SEND: PinnedRobotSchema = PinnedRobotSchema {
    name: "wa-robot-send.json",
    schema_id: "https://wezterm-automata.dev/schemas/wa-robot-send.json",
    raw_json: include_str!("../../../docs/json-schema/wa-robot-send.json"),
};

pub const SCHEMA_STATE: PinnedRobotSchema = PinnedRobotSchema {
    name: "wa-robot-state.json",
    schema_id: "https://wezterm-automata.dev/schemas/wa-robot-state.json",
    raw_json: include_str!("../../../docs/json-schema/wa-robot-state.json"),
};

pub const SCHEMA_EVENTS: PinnedRobotSchema = PinnedRobotSchema {
    name: "wa-robot-events.json",
    schema_id: "https://wezterm-automata.dev/schemas/wa-robot-events.json",
    raw_json: include_str!("../../../docs/json-schema/wa-robot-events.json"),
};

pub const SCHEMA_SEARCH: PinnedRobotSchema = PinnedRobotSchema {
    name: "wa-robot-search.json",
    schema_id: "https://wezterm-automata.dev/schemas/wa-robot-search.json",
    raw_json: include_str!("../../../docs/json-schema/wa-robot-search.json"),
};

/// Complete pinned catalog exported by `frankenterm-robot-contracts`.
pub const PINNED_ROBOT_SCHEMAS: &[PinnedRobotSchema] = &[
    SCHEMA_ENVELOPE,
    SCHEMA_WAIT_FOR,
    SCHEMA_GET_TEXT,
    SCHEMA_SEND,
    SCHEMA_STATE,
    SCHEMA_EVENTS,
    SCHEMA_SEARCH,
];

/// Look up a pinned schema by canonical filename (e.g., `"wa-robot-wait-for.json"`).
#[must_use]
pub fn pinned_schema_by_name(name: &str) -> Option<PinnedRobotSchema> {
    PINNED_ROBOT_SCHEMAS
        .iter()
        .copied()
        .find(|s| s.name == name)
}

/// Compute lowercase SHA-256 hex digest of arbitrary bytes.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Compute lowercase SHA-256 hex digest of a single pinned schema.
#[must_use]
pub fn pinned_schema_digest_sha256(schema: PinnedRobotSchema) -> String {
    sha256_hex(schema.raw_json.as_bytes())
}

/// Deterministic SHA-256 fingerprint across the entire pinned schema catalog.
#[must_use]
pub fn catalog_digest_sha256() -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"ft.robot-schema-catalog.v1\0");
    for schema in PINNED_ROBOT_SCHEMAS {
        hasher.update(schema.name.as_bytes());
        hasher.update(b"\0");
        hasher.update(schema.raw_json.as_bytes());
        hasher.update(b"\0");
    }
    hex::encode(hasher.finalize())
}
