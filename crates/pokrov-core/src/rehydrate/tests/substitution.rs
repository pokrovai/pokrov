//! Generic response-path restoration of substitution variants: byte-exact
//! text, mutated aliases, JSON string leaves, request scope, and transport
//! chunk invariance.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use super::super::{
    rehydrate_text, rehydrate_value, CompiledSubstitution, RehydrationMap, SseStreamRehydrator,
};
use crate::{
    rehydrate::substitution::compile_dictionary_rule,
    types::{DetectionCategory, DictionaryRule},
};

const KEY: &str = "secret";
const VALUE: &str = "с3кр3т";
const UPPER_VALUE: &str = "С3КР3Т";

/// Compiles one entry and registers its variants by substituting every given
/// occurrence, the request-side step that activates the request-scoped map.
fn map_with(value: &str, occurrences: &[&str]) -> (RehydrationMap, Vec<CompiledSubstitution>) {
    let rule = DictionaryRule {
        rule_id: "custom.words".to_string(),
        category: DetectionCategory::Custom,
        priority: 100,
        enabled: true,
        words: BTreeMap::from([(KEY.to_string(), value.to_string())]),
    };
    let compiled = compile_dictionary_rule(&rule, "p", 0).expect("substitution entry compiles");
    let mut map = RehydrationMap::new();
    for occurrence in occurrences {
        compiled[0].substitute(occurrence, &mut map);
    }
    (map, compiled)
}

#[test]
fn rehydrate_text_restores_variants_byte_exactly() {
    let (map, _) = map_with(VALUE, &[KEY]);

    let text = format!("use {UPPER_VALUE}_KEY and {VALUE}");
    let (restored, report) = rehydrate_text(&text, &map);

    assert_eq!(restored, "use SECRET_KEY and secret");
    assert_eq!(report.restored, 2);
    assert_eq!(report.unrestored, 0);
}

#[test]
fn rehydrate_text_ignores_mutated_aliases() {
    let (map, _) = map_with(VALUE, &[KEY]);

    // Mutations keep the alias shape but never its exact bytes: two Latin
    // lookalikes, a truncated tail, and an extra character inserted inside.
    let text = "cekpet c3kp3t с3кр3 с3кр33т";
    let (restored, report) = rehydrate_text(text, &map);

    assert_eq!(restored, text);
    assert_eq!(report.restored, 0);
    assert_eq!(report.unrestored, 0);
}

#[test]
fn rehydrate_value_restores_variants_in_string_leaves_only() {
    let (map, _) = map_with(VALUE, &[KEY]);

    let mut object = serde_json::Map::new();
    object.insert(VALUE.to_string(), json!(format!("use {UPPER_VALUE} and {VALUE}")));
    object.insert("plain".to_string(), json!("no alias here"));
    let (restored, report) = rehydrate_value(Value::Object(object), &map);

    assert_eq!(restored[VALUE], "use SECRET and secret");
    assert_eq!(restored["plain"], "no alias here");
    assert_eq!(report.restored, 2);
    assert_eq!(report.unrestored, 0);
}

#[test]
fn alias_absent_from_request_is_left_alone() {
    let map = RehydrationMap::new();

    let (restored, report) = rehydrate_text(VALUE, &map);

    assert_eq!(restored, VALUE);
    assert_eq!(report.restored, 0);
    assert_eq!(report.unrestored, 0);
}

#[test]
fn passthrough_driver_is_partition_invariant() {
    let (map, _) = map_with(VALUE, &[KEY]);
    let line = format!("data: before {VALUE} after\n\n");
    let whole = {
        let mut driver = SseStreamRehydrator::new(map.clone());
        let mut out = driver.feed(line.as_bytes());
        out.extend(driver.finish());
        out
    };
    assert_eq!(
        String::from_utf8(whole.clone()).expect("restored line stays valid UTF-8"),
        "data: before secret after\n\n"
    );

    // Transport chunking, including cuts inside multi-byte characters, must
    // never change the emitted bytes.
    for split in 0..=line.len() {
        let (left, right) = line.as_bytes().split_at(split);
        let mut driver = SseStreamRehydrator::new(map.clone());
        let mut out = driver.feed(left);
        out.extend(driver.feed(right));
        out.extend(driver.finish());
        assert_eq!(out, whole, "split at byte {split}");
    }
}
