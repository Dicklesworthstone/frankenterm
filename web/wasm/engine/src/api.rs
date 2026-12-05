//! JSON in, JSON out: the operations frankenterm.com calls.
//!
//! The WebAssembly exports (`abi`), the native parity test and the native CLI
//! all go through [`handle`], so the browser and the native checks run the same
//! code path. Every response is a JSON object; a bad request answers
//! `{"error": "..."}` instead of trapping.

use std::hint::black_box;
use std::sync::OnceLock;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::PatternsConfig;
use crate::patterns::{AgentType, Detection, DetectionContext, PatternEngine, Severity};
use crate::policy::Redactor;

/// The operations the module exports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Detect,
    Rules,
    Redact,
    Toon,
    Bench,
}

impl Op {
    /// Every operation, in export order.
    pub const ALL: [Op; 5] = [Op::Detect, Op::Rules, Op::Redact, Op::Toon, Op::Bench];

    /// The export / request name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Op::Detect => "detect",
            Op::Rules => "rules",
            Op::Redact => "redact",
            Op::Toon => "toon",
            Op::Bench => "bench",
        }
    }

    /// Parse an export / request name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|op| op.name() == name)
    }
}

/// Run one operation on a UTF-8 JSON request and return the JSON response.
#[must_use]
pub fn handle(op: Op, request: &[u8]) -> String {
    let result = match op {
        Op::Detect => parse(request).and_then(detect),
        Op::Rules => rules(),
        Op::Redact => parse(request).and_then(redact),
        Op::Toon => parse(request).and_then(toon),
        Op::Bench => parse(request).and_then(bench),
    };
    result.unwrap_or_else(|message| error_json(&message))
}

/// [`handle`] by operation name.
#[must_use]
pub fn handle_named(name: &str, request: &[u8]) -> String {
    match Op::from_name(name) {
        Some(op) => handle(op, request),
        None => error_json(&format!("unknown operation '{name}'")),
    }
}

/// `{"error": message}`.
#[must_use]
pub fn error_json(message: &str) -> String {
    serde_json::json!({ "error": message }).to_string()
}

type OpResult = std::result::Result<String, String>;

fn parse<T: for<'de> Deserialize<'de>>(request: &[u8]) -> std::result::Result<T, String> {
    serde_json::from_slice(request).map_err(|err| format!("invalid request: {err}"))
}

fn respond<T: Serialize>(response: &T) -> OpResult {
    serde_json::to_string(response).map_err(|err| format!("could not encode response: {err}"))
}

fn micros(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1_000_000.0
}

/* ---------- The engine, built once ---------- */

struct Engine {
    patterns: PatternEngine,
    init_us: f64,
}

/// The production construction path (`PatternEngine::from_config_with_root`
/// with the default `PatternsConfig`: the five builtin packs, quick-reject
/// off), minus user-pack discovery, which would read the visitor's (or the
/// build machine's) config directory. The index is compiled here rather than
/// inside the first `detect`, so a detect's `elapsed_us` is a scan.
fn engine() -> std::result::Result<&'static Engine, String> {
    static ENGINE: OnceLock<std::result::Result<Engine, String>> = OnceLock::new();
    ENGINE
        .get_or_init(|| {
            let start = Instant::now();
            let config = PatternsConfig {
                user_packs_enabled: false,
                ..PatternsConfig::default()
            };
            let patterns = PatternEngine::from_config_with_root(&config, None)
                .map_err(|err| format!("pattern engine: {err}"))?;
            // First use compiles the anchor automaton and the rule regexes.
            black_box(patterns.detect("ft"));
            Ok(Engine {
                patterns,
                init_us: micros(start),
            })
        })
        .as_ref()
        .map_err(Clone::clone)
}

fn redactor() -> &'static Redactor {
    static REDACTOR: OnceLock<Redactor> = OnceLock::new();
    REDACTOR.get_or_init(|| {
        let redactor = Redactor::new();
        // The secret regexes and their RegexSet compile on first use; do it
        // here so a redact's `elapsed_us` is a scan, not a compile.
        black_box(redactor.redact("ft"));
        black_box(redactor.contains_secrets("ft"));
        redactor
    })
}

/// Byte offsets of one text turned into UTF-16 offsets (JavaScript string
/// indices). It moves from the last offset it was asked for, so spans in text
/// order cost one pass over the text in all; counting from the start for each
/// span made a text with thousands of secrets quadratic.
struct Utf16Offsets<'a> {
    text: &'a str,
    byte: usize,
    unit: usize,
}

impl<'a> Utf16Offsets<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            byte: 0,
            unit: 0,
        }
    }

    /// `None` unless `byte` is a char boundary within the text.
    fn offset(&mut self, byte: usize) -> Option<usize> {
        if byte >= self.byte {
            self.unit += self.text.get(self.byte..byte)?.encode_utf16().count();
        } else {
            self.unit -= self.text.get(byte..self.byte)?.encode_utf16().count();
        }
        self.byte = byte;
        Some(self.unit)
    }

    /// UTF-16 offsets of a byte span, for highlighting in a JavaScript string.
    fn span(&mut self, start: usize, end: usize) -> Option<[usize; 2]> {
        if start > end {
            return None;
        }
        Some([self.offset(start)?, self.offset(end)?])
    }
}

/* ---------- detect ---------- */

#[derive(Deserialize)]
struct DetectRequest {
    text: String,
    /// With an agent, detection runs as it does for a pane of that agent:
    /// `detect_with_context` with a fresh `DetectionContext::with_agent_type`.
    /// Without one, `PatternEngine::detect` (what `ft robot rules test` runs).
    #[serde(default)]
    agent: Option<AgentType>,
}

#[derive(Serialize)]
struct DetectionOut<'a> {
    rule_id: &'a str,
    pack: Option<&'a str>,
    agent: AgentType,
    event_type: &'a str,
    severity: Severity,
    confidence: f64,
    matched_text: &'a str,
    extracted: &'a Value,
    /// Byte offsets into the request text.
    span: [usize; 2],
    /// The same span in UTF-16 code units (JavaScript string indices).
    span_utf16: Option<[usize; 2]>,
}

#[derive(Serialize)]
struct DetectResponse<'a> {
    detections: Vec<DetectionOut<'a>>,
    bytes: usize,
    elapsed_us: f64,
}

fn run_detect(engine: &PatternEngine, text: &str, agent: Option<AgentType>) -> Vec<Detection> {
    match agent {
        Some(agent) => {
            let mut context = DetectionContext::with_agent_type(agent);
            engine.detect_with_context(text, &mut context)
        }
        None => engine.detect(text),
    }
}

fn detect(request: DetectRequest) -> OpResult {
    let engine = engine()?;
    let start = Instant::now();
    let detections = run_detect(&engine.patterns, &request.text, request.agent);
    let elapsed_us = micros(start);
    let text = request.text.as_str();
    let mut utf16 = Utf16Offsets::new(text);
    let detections = detections
        .iter()
        .map(|d| DetectionOut {
            rule_id: &d.rule_id,
            pack: engine.patterns.pack_for_rule(&d.rule_id),
            agent: d.agent_type,
            event_type: &d.event_type,
            severity: d.severity,
            confidence: d.confidence,
            matched_text: &d.matched_text,
            extracted: &d.extracted,
            span: [d.span.0, d.span.1],
            span_utf16: utf16.span(d.span.0, d.span.1),
        })
        .collect();
    respond(&DetectResponse {
        detections,
        bytes: text.len(),
        elapsed_us,
    })
}

/* ---------- rules ---------- */

#[derive(Serialize)]
struct RuleOut<'a> {
    id: &'a str,
    pack: Option<&'a str>,
    agent: AgentType,
    event_type: &'a str,
    severity: Severity,
    workflow: Option<&'a str>,
    description: &'a str,
    anchors: &'a [String],
    regex: Option<&'a str>,
    remediation: Option<&'a str>,
}

#[derive(Serialize)]
struct PackOut<'a> {
    name: &'a str,
    version: &'a str,
    rules: usize,
}

#[derive(Serialize)]
struct RulesResponse<'a> {
    rules: Vec<RuleOut<'a>>,
    packs: Vec<PackOut<'a>>,
    /// Time to load the packs and compile the index, in this runtime.
    engine_init_us: f64,
}

fn rules() -> OpResult {
    let engine = engine()?;
    let patterns = &engine.patterns;
    let rules = patterns
        .rules()
        .iter()
        .map(|rule| RuleOut {
            id: &rule.id,
            pack: patterns.pack_for_rule(&rule.id),
            agent: rule.agent_type,
            event_type: &rule.event_type,
            severity: rule.severity,
            workflow: rule.workflow.as_deref(),
            description: &rule.description,
            anchors: &rule.anchors,
            regex: rule.regex.as_deref(),
            remediation: rule.remediation.as_deref(),
        })
        .collect();
    let packs = patterns
        .packs()
        .iter()
        .map(|pack| PackOut {
            name: &pack.name,
            version: &pack.version,
            rules: pack.rules.len(),
        })
        .collect();
    respond(&RulesResponse {
        rules,
        packs,
        engine_init_us: engine.init_us,
    })
}

/* ---------- redact ---------- */

#[derive(Deserialize)]
struct RedactRequest {
    text: String,
}

#[derive(Serialize)]
struct SecretSpan {
    pattern: &'static str,
    span: [usize; 2],
    span_utf16: Option<[usize; 2]>,
}

#[derive(Serialize)]
struct RedactResponse {
    /// `Redactor::new().redact(text)`: what `redact_for_output` returns.
    text: String,
    /// Secrets found by `Redactor::detect` (overlaps resolved by priority).
    count: usize,
    /// Distinct pattern names hit, in order of first appearance.
    patterns: Vec<&'static str>,
    spans: Vec<SecretSpan>,
    elapsed_us: f64,
}

fn redact(request: RedactRequest) -> OpResult {
    let redactor = redactor();
    let start = Instant::now();
    let redacted = redactor.redact(&request.text);
    let elapsed_us = micros(start);
    let found = redactor.detect(&request.text);
    let mut patterns: Vec<&'static str> = Vec::new();
    for (name, _, _) in &found {
        if !patterns.contains(name) {
            patterns.push(name);
        }
    }
    let mut utf16 = Utf16Offsets::new(&request.text);
    let spans = found
        .iter()
        .map(|&(pattern, start, end)| SecretSpan {
            pattern,
            span: [start, end],
            span_utf16: utf16.span(start, end),
        })
        .collect();
    respond(&RedactResponse {
        text: redacted,
        count: found.len(),
        patterns,
        spans,
        elapsed_us,
    })
}

/* ---------- toon ---------- */

#[derive(Deserialize)]
struct ToonRequest {
    /// JSON text to encode.
    #[serde(default)]
    json: Option<String>,
    /// Or a JSON value already parsed.
    #[serde(default)]
    value: Option<Value>,
}

#[derive(Serialize)]
struct ToonResponse {
    toon: String,
    /// Compact JSON, the form `ft --stats` counts.
    json: String,
    json_tokens: usize,
    toon_tokens: usize,
    savings_pct: i64,
    elapsed_us: f64,
}

/// `estimate_tokens` from crates/frankenterm/src/main.rs (`--stats`).
#[must_use]
pub fn estimate_tokens(s: &str) -> usize {
    let chars = s.len();
    let words = s.split_whitespace().count();
    std::cmp::max(chars / 4, words)
}

/// The savings figure `emit_toon_stats` prints.
#[must_use]
pub fn savings_pct(json_tokens: usize, toon_tokens: usize) -> i64 {
    if json_tokens == 0 {
        return 0;
    }
    let json = i64::try_from(json_tokens).unwrap_or(i64::MAX);
    let toon = i64::try_from(toon_tokens).unwrap_or(i64::MAX);
    100_i64 - toon.saturating_mul(100) / json
}

fn toon(request: ToonRequest) -> OpResult {
    let value = match (request.json, request.value) {
        (Some(text), _) => {
            serde_json::from_str::<Value>(&text).map_err(|err| format!("invalid JSON: {err}"))?
        }
        (None, Some(value)) => value,
        (None, None) => return Err("toon needs \"json\" (JSON text) or \"value\"".to_string()),
    };
    let json = serde_json::to_string(&value).map_err(|err| err.to_string())?;
    let start = Instant::now();
    // As `ft robot --format toon` calls it: default options.
    let toon = toon_rust::encode(value, None);
    let elapsed_us = micros(start);
    let json_tokens = estimate_tokens(&json);
    let toon_tokens = estimate_tokens(&toon);
    respond(&ToonResponse {
        savings_pct: savings_pct(json_tokens, toon_tokens),
        toon,
        json,
        json_tokens,
        toon_tokens,
        elapsed_us,
    })
}

/* ---------- bench ---------- */

#[derive(Deserialize, Serialize, Clone, Copy, Default)]
#[serde(rename_all = "snake_case")]
enum BenchOp {
    #[default]
    Detect,
    Redact,
}

fn one() -> u32 {
    1
}

#[derive(Deserialize)]
struct BenchRequest {
    text: String,
    #[serde(default = "one")]
    iterations: u32,
    #[serde(default)]
    op: BenchOp,
    #[serde(default)]
    agent: Option<AgentType>,
}

#[derive(Serialize)]
struct BenchResponse {
    op: BenchOp,
    iterations: u32,
    /// Bytes scanned: text length times iterations.
    bytes: u64,
    elapsed_us: f64,
    /// Decimal megabytes per second.
    mb_per_s: f64,
    /// Detections (or secrets) found by the last iteration.
    found: usize,
}

const MAX_BENCH_ITERATIONS: u32 = 1_000_000;

fn bench(request: BenchRequest) -> OpResult {
    let iterations = request.iterations.clamp(1, MAX_BENCH_ITERATIONS);
    let text = request.text.as_str();
    let mut found = 0;
    let elapsed_us = match request.op {
        BenchOp::Detect => {
            let engine = engine()?;
            let start = Instant::now();
            for _ in 0..iterations {
                found = black_box(run_detect(&engine.patterns, black_box(text), request.agent)).len();
            }
            micros(start)
        }
        BenchOp::Redact => {
            let redactor = redactor();
            let start = Instant::now();
            for _ in 0..iterations {
                black_box(redactor.redact(black_box(text)));
            }
            let elapsed = micros(start);
            found = redactor.detect(text).len();
            elapsed
        }
    };
    let bytes = u64::try_from(text.len())
        .unwrap_or(u64::MAX)
        .saturating_mul(u64::from(iterations));
    #[allow(clippy::cast_precision_loss)]
    let mb_per_s = if elapsed_us > 0.0 {
        bytes as f64 / elapsed_us
    } else {
        0.0
    };
    respond(&BenchResponse {
        op: request.op,
        iterations,
        bytes,
        elapsed_us,
        mb_per_s,
        found,
    })
}
