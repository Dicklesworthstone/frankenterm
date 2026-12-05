//! Native parity: this crate's build of the engine against the repository's
//! golden detection corpus (crates/frankenterm-core/tests/corpus), the corpus
//! frankenterm-core's own `pattern_corpus` test and the site's facts.ts read.
//!
//! Three checks per fixture:
//! 1. `PatternEngine::new().detect()` serialised and canonicalised, compared
//!    with the fixture's `.expect.json` exactly as `pattern_corpus.rs` does.
//! 2. The rule ids alone, in order.
//! 3. The site's `detect` operation (`api::handle`, the code the WebAssembly
//!    export runs) gives the same rule ids, matched text and extracted values.
//!
//! Run with `--nocapture` to see the counts.

use std::fs;
use std::path::{Path, PathBuf};

use ft_site_engine::api::{self, Op};
use ft_site_engine::patterns::PatternEngine;
use serde_json::Value;

fn corpus_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../crates/frankenterm-core/tests/corpus")
}

fn collect_txt_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_txt_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "txt") {
            out.push(path);
        }
    }
}

/// Copied from frankenterm-core/tests/pattern_corpus.rs.
fn canonicalize(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(canonicalize).collect()),
        Value::Object(map) => {
            let mut sorted = std::collections::BTreeMap::new();
            for (key, val) in map {
                sorted.insert(key.clone(), canonicalize(val));
            }
            let mut out = serde_json::Map::new();
            for (key, val) in sorted {
                out.insert(key, val);
            }
            Value::Object(out)
        }
        _ => value.clone(),
    }
}

fn ids(value: &Value, key: &str) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get(key).and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// (rule_id, matched_text, extracted) triples, in order.
fn triples(value: &Value, id_key: &str) -> Vec<(Value, Value, Value)> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    let extracted = match item.get("extracted") {
                        // `Detection.extracted` is `{}` when a rule has no captures.
                        None | Some(Value::Null) => Value::Object(serde_json::Map::new()),
                        Some(v) => canonicalize(v),
                    };
                    (
                        item.get(id_key).cloned().unwrap_or(Value::Null),
                        item.get("matched_text").cloned().unwrap_or(Value::Null),
                        extracted,
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn corpus_fixtures_match_expected_natively() {
    let base_dir = corpus_dir();
    let mut fixtures = Vec::new();
    collect_txt_files(&base_dir, &mut fixtures);
    fixtures.sort();
    assert!(
        fixtures.len() >= 100,
        "only {} fixtures under {}",
        fixtures.len(),
        base_dir.display()
    );

    let engine = PatternEngine::new();
    let total = fixtures.len();
    let mut full_json = 0;
    let mut rule_ids = 0;
    let mut site_api = 0;
    let mut expected_detections = 0;
    let mut failures = Vec::new();

    for fixture in &fixtures {
        let rel = fixture.strip_prefix(&base_dir).unwrap_or(fixture).display().to_string();
        let input = fs::read_to_string(fixture).expect("read fixture");
        let expected: Value = serde_json::from_str(
            &fs::read_to_string(fixture.with_extension("expect.json")).expect("read expect"),
        )
        .expect("parse expect");
        let expected = canonicalize(&expected);
        expected_detections += expected.as_array().map_or(0, Vec::len);

        // 1. Full JSON, as pattern_corpus.rs compares it.
        let detections = engine.detect(&input);
        let actual = canonicalize(&serde_json::to_value(&detections).expect("serialize"));
        if actual == expected {
            full_json += 1;
        } else {
            failures.push(format!(
                "{rel}: full JSON differs\n  expected {}\n  actual   {}",
                expected, actual
            ));
        }

        // 2. Rule ids.
        let expected_ids = ids(&expected, "rule_id");
        if ids(&actual, "rule_id") == expected_ids {
            rule_ids += 1;
        } else {
            failures.push(format!(
                "{rel}: rule ids differ: expected {expected_ids:?}, actual {:?}",
                ids(&actual, "rule_id")
            ));
        }

        // 3. The site's detect operation.
        let request = serde_json::json!({ "text": input }).to_string();
        let response: Value =
            serde_json::from_str(&api::handle(Op::Detect, request.as_bytes())).expect("response");
        let site = response.get("detections").cloned().unwrap_or(Value::Null);
        if triples(&site, "rule_id") == triples(&expected, "rule_id") {
            site_api += 1;
        } else {
            failures.push(format!(
                "{rel}: site detect differs: expected {expected_ids:?}, site {:?} ({})",
                ids(&site, "rule_id"),
                response
            ));
        }
    }

    println!("corpus fixtures:            {total}");
    println!("expected detections:        {expected_detections}");
    println!("full JSON match:            {full_json}/{total}");
    println!("rule-id match:              {rule_ids}/{total}");
    println!("site detect (api) match:    {site_api}/{total}");
    for failure in &failures {
        println!("MISMATCH {failure}");
    }
    assert!(failures.is_empty(), "{} corpus mismatches", failures.len());
}

#[test]
fn rules_list_is_the_builtin_library() {
    let response: Value = serde_json::from_str(&api::handle(Op::Rules, b"{}")).expect("rules");
    let rules = response["rules"].as_array().expect("rules array");
    let engine = PatternEngine::new();
    let expected: Vec<&str> = engine.rules().iter().map(|r| r.id.as_str()).collect();
    let actual: Vec<&str> = rules.iter().filter_map(|r| r["id"].as_str()).collect();
    println!("builtin rules: {}", actual.len());
    assert_eq!(actual, expected);
}

#[test]
fn redact_and_toon_answer() {
    // Assembled at run time so no token-shaped literal sits in the source.
    let probe = ["sk-", "ant-", "api03-", "abcdefghijklmnopqrstuvwxyz", "12345678901234567890"].concat();
    let request = serde_json::json!({ "text": format!("export KEY={probe}\nok") }).to_string();
    let response: Value =
        serde_json::from_str(&api::handle(Op::Redact, request.as_bytes())).expect("redact");
    let text = response["text"].as_str().expect("text");
    assert!(!text.contains(&probe), "{response}");
    assert_eq!(text, frankenterm_redactor::redact_for_output(&format!("export KEY={probe}\nok")));
    assert!(response["count"].as_u64().unwrap_or(0) >= 1, "{response}");

    let request = serde_json::json!({ "json": r#"{"ok":true,"data":{"panes":[{"id":1,"title":"a"},{"id":2,"title":"b"}]}}"# }).to_string();
    let response: Value =
        serde_json::from_str(&api::handle(Op::Toon, request.as_bytes())).expect("toon");
    let value: Value = serde_json::from_str(r#"{"ok":true,"data":{"panes":[{"id":1,"title":"a"},{"id":2,"title":"b"}]}}"#).expect("value");
    assert_eq!(response["toon"].as_str(), Some(toon_rust::encode(value, None).as_str()));
}
