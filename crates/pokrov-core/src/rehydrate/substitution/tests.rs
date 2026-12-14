use std::collections::BTreeMap;

use super::compile_dictionary_rule;
use crate::{
    rehydrate::{
        rehydrate_text, CompiledSubstitution, RehydrationMap, TokenDeriver, MAX_SUBSTITUTION_BYTES,
    },
    types::{DetectionCategory, DictionaryRule, EvaluateError, PolicyAction},
};

fn rule_with_words(words: BTreeMap<String, String>) -> DictionaryRule {
    DictionaryRule {
        rule_id: "custom.words".to_string(),
        category: DetectionCategory::Custom,
        priority: 900,
        enabled: true,
        words,
    }
}

fn dictionary_rule(words: &[(&str, &str)]) -> DictionaryRule {
    rule_with_words(
        words.iter().map(|(word, stand_in)| (word.to_string(), stand_in.to_string())).collect(),
    )
}

fn compile_rule(rule: &DictionaryRule) -> Vec<CompiledSubstitution> {
    compile_dictionary_rule(rule, "p", 0).expect("dictionary rule should compile")
}

fn invalid_profile_message(error: EvaluateError) -> String {
    match error {
        EvaluateError::InvalidProfile(message) => message,
        other => panic!("expected InvalidProfile, got {other:?}"),
    }
}

fn compiled_entry(key: &str, value: &str) -> CompiledSubstitution {
    let mut entries = compile_rule(&dictionary_rule(&[(key, value)]));
    assert_eq!(entries.len(), 1);
    entries.pop().expect("compiled entry should exist")
}

#[test]
fn equal_length_value_carries_lower_upper_and_capitalized_case() {
    let entry = compiled_entry("secret", "с3кр3т");
    let mut map = RehydrationMap::new();

    assert_eq!(entry.substitute("secret", &mut map), "с3кр3т");
    assert_eq!(entry.substitute("Secret", &mut map), "С3кр3т");
    assert_eq!(entry.substitute("SECRET", &mut map), "С3КР3Т");

    assert_eq!(rehydrate_text("с3кр3т", &map).0, "secret");
    assert_eq!(rehydrate_text("С3кр3т", &map).0, "Secret");
    assert_eq!(rehydrate_text("С3КР3Т", &map).0, "SECRET");
    assert_eq!(map.spans_total(), 3);
}

#[test]
fn equal_length_value_carries_mixed_case_per_character() {
    let entry = compiled_entry("secret", "с3кр3т");
    let mut map = RehydrationMap::new();

    assert_eq!(entry.substitute("sECReT", &mut map), "с3КР3Т");
    assert_eq!(rehydrate_text("с3КР3Т", &map).0, "sECReT");
    assert_eq!(map.spans_total(), 1);
}

#[test]
fn unequal_length_value_uses_three_case_classes() {
    let entry = compiled_entry("secret", "проходка");
    let mut map = RehydrationMap::new();

    assert_eq!(entry.substitute("secret", &mut map), "проходка");
    assert_eq!(entry.substitute("Secret", &mut map), "Проходка");
    assert_eq!(entry.substitute("SECRET", &mut map), "ПРОХОДКА");
    assert_eq!(entry.substitute("SeCrEt", &mut map), "SeCrEt");

    assert_eq!(rehydrate_text("проходка", &map).0, "secret");
    assert_eq!(rehydrate_text("Проходка", &map).0, "Secret");
    assert_eq!(rehydrate_text("ПРОХОДКА", &map).0, "SECRET");
    assert_eq!(map.spans_total(), 3);
}

#[test]
fn activation_registers_canonical_neighbours_once() {
    let entry = compiled_entry("secret", "с3кр3т");
    let mut map = RehydrationMap::new();

    assert_eq!(entry.substitute("secret", &mut map), "с3кр3т");
    let (restored, report) = rehydrate_text("С3кр3т и С3КР3Т", &map);
    assert_eq!(restored, "Secret и SECRET");
    assert_eq!(report.restored, 2);
    assert_eq!(map.spans_total(), 1);
}

#[test]
fn actual_occurrence_overrides_synthetic_neighbour() {
    let entry = compiled_entry("secret", "с3кр3т");
    let mut map = RehydrationMap::new();

    assert_eq!(entry.substitute("Secret secret", &mut map), "С3кр3т с3кр3т");
    assert_eq!(rehydrate_text("С3кр3т", &map).0, "Secret");
    assert_eq!(rehydrate_text("с3кр3т", &map).0, "secret");
    assert_eq!(map.spans_total(), 2);
}

#[test]
fn variant_collision_leaves_second_occurrence_verbatim() {
    let entry = compiled_entry("secret", "1");
    let mut map = RehydrationMap::new();

    assert_eq!(entry.substitute("Secret secret", &mut map), "1 secret");
    assert_eq!(rehydrate_text("1", &map).0, "Secret");
    assert_eq!(map.spans_total(), 1);
}

#[test]
fn value_without_cased_characters_cannot_carry_case() {
    let entry = compiled_entry("secret", "123456");
    let mut map = RehydrationMap::new();

    assert_eq!(entry.substitute("SECRET secret", &mut map), "123456 secret");
    assert_eq!(rehydrate_text("123456", &map).0, "SECRET");
    assert_eq!(map.spans_total(), 1);
}

#[test]
fn template_round_trip() {
    assert_eq!(CompiledSubstitution::template(7), "[PKV_SUBST:7]");
    assert_eq!(CompiledSubstitution::template_index("[PKV_SUBST:7]"), Some(7));
    assert_eq!(CompiledSubstitution::template_index("[PKV_TOKEN]"), None);
    assert_eq!(CompiledSubstitution::template_index("literal"), None);
    assert_eq!(CompiledSubstitution::template_index("[PKV_SUBST:x]"), None);
    assert_eq!(CompiledSubstitution::template_index("[PKV_SUBST:]"), None);
}

#[test]
fn rule_carries_operator_attributes() {
    let entry = compiled_entry("secret", "с3кр3т");
    let rule = entry.substitution_rule();

    assert_eq!(rule.rule_id, "custom.words");
    assert_eq!(rule.category, DetectionCategory::Custom);
    assert_eq!(rule.action, PolicyAction::Replace);
    assert_eq!(rule.priority, 900);
    assert_eq!(rule.replacement_template.as_deref(), Some("[PKV_SUBST:0]"));
    assert!(rule.matcher.is_match("Secret"));
    assert!(rule.matcher.is_match("my_secret_key"));
    assert!(!rule.matcher.is_match("secrt"));
}

#[test]
fn generated_rule_ids_are_the_operators() {
    let compiled = compile_rule(&dictionary_rule(&[("alpha", "з1"), ("beta", "з2")]));
    let rule_ids =
        compiled.iter().map(|entry| entry.substitution_rule().rule_id).collect::<Vec<_>>();

    assert_eq!(rule_ids, vec!["custom.words".to_string(), "custom.words".to_string()]);
}

#[test]
fn debug_and_errors_name_entries_by_index_only() {
    let entry = compiled_entry("secret", "с3кр3т");
    let debug = format!("{entry:?}");
    assert!(debug.contains("***"), "debug: {debug}");
    assert!(!debug.contains("secret"), "debug: {debug}");
    assert!(!debug.contains("с3кр3т"), "debug: {debug}");

    let rule = dictionary_rule(&[("alpha", "з1"), ("beta", "")]);
    let message = invalid_profile_message(
        compile_dictionary_rule(&rule, "p", 0).expect_err("empty stand-in must be rejected"),
    );
    assert!(message.contains("profile 'p'"), "message: {message}");
    assert!(
        message.contains("dictionary rule 'custom.words' entry [1] value must not be empty"),
        "message: {message}"
    );
    assert!(!message.contains("alpha"), "message: {message}");
    assert!(!message.contains("beta"), "message: {message}");
    assert!(!message.contains("з1"), "message: {message}");
}

#[test]
fn debug_output_contains_no_key_or_value() {
    let entry = compiled_entry("secret", "с3кр3т");
    let mut map = RehydrationMap::new();
    assert_eq!(entry.substitute("secret", &mut map), "с3кр3т");

    for debug in [format!("{entry:?}"), format!("{map:?}")] {
        assert!(!debug.contains("secret"), "debug output leaked the key: {debug}");
        assert!(!debug.contains("с3кр3т"), "debug output leaked the value: {debug}");
    }
}

#[test]
fn compile_rejects_empty_value_without_echoing_it() {
    let entries = BTreeMap::from([
        ("alpha".to_string(), String::new()),
        ("secret".to_string(), "hidden-value".to_string()),
    ]);

    let error = compile_dictionary_rule(&rule_with_words(entries), "p", 0)
        .expect_err("empty value must be rejected");
    let message = invalid_profile_message(error);

    assert!(
        message.contains("dictionary rule 'custom.words' entry [0] value must not be empty"),
        "message: {message}"
    );
    assert!(message.contains("profile 'p'"), "message: {message}");
    assert!(message.contains("value"), "message: {message}");
    assert!(!message.contains("alpha"), "message: {message}");
    assert!(!message.contains("secret"), "message: {message}");
    assert!(!message.contains("hidden-value"), "message: {message}");
}

#[test]
fn mixed_tokens_and_variants_restore_in_position_order() {
    let entry = compiled_entry("secret", "с3кр3т");
    let deriver = TokenDeriver::new(b"mixed-test-key");
    let mut map = RehydrationMap::new();
    let variant = entry.substitute("secret", &mut map);
    let first = map.token_for(&deriver, "first fragment");
    let second = map.token_for(&deriver, "second fragment");

    let text = format!("{first} {variant} {second}");
    let (restored, report) = rehydrate_text(&text, &map);

    assert_eq!(restored, "first fragment secret second fragment");
    assert_eq!(report.restored, 3);
    assert_eq!(report.unrestored, 0);
}

#[test]
fn compile_rejects_empty_key_without_echoing_it() {
    let entries = BTreeMap::from([
        (String::new(), "hidden-value".to_string()),
        ("other_key".to_string(), "other-value".to_string()),
    ]);

    let error = compile_dictionary_rule(&rule_with_words(entries), "p", 0)
        .expect_err("empty key must be rejected");
    let message = invalid_profile_message(error);

    assert!(
        message.contains("dictionary rule 'custom.words' entry [0] key must not be empty"),
        "message: {message}"
    );
    assert!(message.contains("profile 'p'"), "message: {message}");
    assert!(!message.contains("hidden-value"), "message: {message}");
    assert!(!message.contains("other_key"), "message: {message}");
    assert!(!message.contains("other-value"), "message: {message}");
}

#[test]
fn compile_rejects_value_whose_case_mapped_form_exceeds_the_bound() {
    // U+0390 is two bytes and upper-cases to six bytes, so 32 copies stay
    // within the configured byte bound while the variant cannot fit it.
    let value = "\u{0390}".repeat(MAX_SUBSTITUTION_BYTES / 2);
    assert_eq!(value.len(), MAX_SUBSTITUTION_BYTES);
    assert!(value.to_uppercase().len() > MAX_SUBSTITUTION_BYTES);

    let entries = BTreeMap::from([("secret".to_string(), value)]);
    let error = compile_dictionary_rule(&rule_with_words(entries), "p", 0)
        .expect_err("case-expanding value must be rejected");
    let message = invalid_profile_message(error);

    assert!(
        message.contains(
            "dictionary rule 'custom.words' entry [0] value case-mapped form exceeds 64 bytes"
        ),
        "message: {message}"
    );
    assert!(message.contains("profile 'p'"), "message: {message}");
    assert!(message.contains("value"), "message: {message}");
    assert!(!message.contains("secret"), "message: {message}");
    assert!(!message.contains('\u{0390}'), "message: {message}");
}
