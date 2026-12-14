//! Streamed tool-argument restoration of substitution variants: every split
//! boundary, inner-JSON keys, escaped aliases, maximum-length values, and
//! mixed token/variant arguments.

use std::collections::BTreeMap;

use super::*;
use crate::{
    rehydrate::{
        substitution::compile_dictionary_rule, CompiledSubstitution, MAX_SUBSTITUTION_BYTES,
    },
    types::{DetectionCategory, DictionaryRule},
};

const KEY: &str = "secret";
const VALUE: &str = "с3кр3т";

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
fn arguments_restore_variant_split_at_every_byte_boundary() {
    let (map, _) = map_with(VALUE, &[KEY]);
    let whole = format!("{{\"path\":\"src/{VALUE}.rs\"}}");
    let expected = "{\"path\":\"src/secret.rs\"}";
    for split in (0..=whole.len()).filter(|split| whole.is_char_boundary(*split)) {
        let (left, right) = whole.split_at(split);
        let (text, report) =
            feed_all(&map, &[event(0, &[(0, left)], false), event(0, &[(0, right)], false)], 0, 0);
        assert_eq!(text, expected, "split {split}");
        assert_eq!(report.restored, 1, "split {split}");
        assert_eq!(report.unrestored, 0, "split {split}");
    }
}

#[test]
fn variant_in_inner_json_key_is_not_restored() {
    let (map, _) = map_with(VALUE, &[KEY]);
    let inner = format!("{{\"{VALUE}\":\"x\"}}");
    let (text, report) = feed_all(&map, &[event(0, &[(0, &inner)], false)], 0, 0);
    assert_eq!(text, inner);
    assert_eq!(report.restored, 0);
    assert_eq!(report.unrestored, 0);
}

#[test]
fn inner_escaped_alias_stays_literal_and_valid() {
    let (map, _) = map_with(VALUE, &[KEY]);
    let inner = "{\"p\":\"\\u04413\\u043a\"}";
    let (text, report) = feed_all(&map, &[event(0, &[(0, inner)], false)], 0, 0);
    assert_eq!(text, inner);
    assert!(serde_json::from_str::<Value>(text.as_str()).is_ok());
    assert_eq!(report.restored, 0);
    assert_eq!(report.unrestored, 0);
}

#[test]
fn max_length_value_prefix_is_held() {
    let value = "z".repeat(MAX_SUBSTITUTION_BYTES);
    let (map, _) = map_with(&value, &[KEY]);
    let whole = format!("{{\"v\":\"{value}\"}}");
    // Split one byte before the widest configured value ends.
    let cut = "{\"v\":\"".len() + MAX_SUBSTITUTION_BYTES - 1;
    let (left, right) = whole.split_at(cut);
    let (text, report) =
        feed_all(&map, &[event(0, &[(0, left)], false), event(0, &[(0, right)], false)], 0, 0);
    assert_eq!(text, "{\"v\":\"secret\"}");
    assert_eq!(report.restored, 1);
    assert_eq!(report.unrestored, 0);
}

#[test]
fn mixed_token_and_variant_arguments_restore_together() {
    let (mut map, _) = map_with(VALUE, &[KEY]);
    let deriver = deriver();
    let token = map.token_for(&deriver, "mixed-file");
    let inner = format!("{{\"a\":\"{token}\",\"b\":\"{VALUE}\"}}");
    let (text, report) = feed_all(&map, &[event(0, &[(0, &inner)], false)], 0, 0);
    assert_eq!(text, format!("{{\"a\":\"mixed-file\",\"b\":\"{KEY}\"}}"));
    assert_eq!(report.restored, 2);
    assert_eq!(report.unrestored, 0);
}
