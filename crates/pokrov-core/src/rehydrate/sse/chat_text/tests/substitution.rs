//! Chat text carry restoration of substitution variants: every split
//! boundary, boundary-complete aliases, held prefixes, unindexed choices,
//! non-carry fields, Responses text, and oversize frames.

use std::collections::BTreeMap;

use super::*;
use crate::{
    rehydrate::{
        substitution::compile_dictionary_rule, CompiledSubstitution, MAX_EVENT_BUFFER_BYTES,
    },
    types::{DetectionCategory, DictionaryRule},
};

const KEY: &str = "secret";
const VALUE: &str = "с3кр3т";
const UPPER_KEY: &str = "SECRET";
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

fn collected_text(output: &str, field: &str) -> String {
    payloads(output)
        .iter()
        .flat_map(|event| field_texts(std::slice::from_ref(event), field))
        .collect()
}

fn unindexed_field_event(field: &str, text: &str) -> String {
    let mut choice = choice_entry(0, field, text);
    choice.as_object_mut().expect("choice object").remove("index");
    format!("data: {}", json!({"object": "chat.completion.chunk", "choices": [choice]}))
}

fn responses_delta_event(content: &str) -> String {
    format!("data: {}", json!({"type": "response.output_text.delta", "delta": content}))
}

#[test]
fn restores_variant_split_at_every_character_boundary() {
    let (map, _) = map_with(VALUE, &[KEY]);
    for (variant, original) in [(VALUE, KEY), (UPPER_VALUE, UPPER_KEY)] {
        for cut in (0..=variant.len()).filter(|cut| variant.is_char_boundary(*cut)) {
            let (first, second) = variant.split_at(cut);
            for mode in MODES {
                for field in FIELDS {
                    let mut rehydrator = mode.rehydrator(map.clone());
                    let first_out = rehydrator.rehydrate_event(&field_event(0, field, first));
                    let second_out = rehydrator.rehydrate_event(&field_event(0, field, second));
                    let flushed = rehydrator.finish().join("\n\n");
                    let text = format!(
                        "{}{}{}",
                        collected_text(&first_out, field),
                        collected_text(&second_out, field),
                        collected_text(&flushed, field)
                    );
                    assert_eq!(text, original, "{mode:?} {field} {variant:?} cut {cut}");
                    assert_eq!(
                        rehydrator.report().restored,
                        1,
                        "{mode:?} {field} {variant:?} cut {cut}"
                    );
                    assert_eq!(
                        rehydrator.report().unrestored,
                        0,
                        "{mode:?} {field} {variant:?} cut {cut}"
                    );
                }
            }
        }
    }
}

#[test]
fn variant_prefix_beats_a_trailing_token_prefix_hold() {
    let value = "top_secret";
    let (mut map, _) = map_with(value, &[KEY]);
    // A minted token makes a trailing `_` a proper `__PKV_` prefix.
    map.token_for(&deriver(), "decoy-fragment");
    let (head, tail) = value.split_once('_').expect("value has the hold point");

    for mode in MODES {
        for field in FIELDS {
            let mut rehydrator = mode.rehydrator(map.clone());
            let out = rehydrator.rehydrate_event(&field_event(0, field, &format!("visit {head}_")));
            assert_eq!(collected_text(&out, field), "visit ", "{mode:?} {field}");

            let out = rehydrator.rehydrate_event(&field_event(0, field, tail));
            assert_eq!(collected_text(&out, field), KEY, "{mode:?} {field}");
            assert_eq!(rehydrator.report().restored, 1, "{mode:?} {field}");
            assert_eq!(rehydrator.report().unrestored, 0, "{mode:?} {field}");
            assert!(rehydrator.finish().is_empty(), "{mode:?} {field}");
        }
    }
}

#[test]
fn variant_prefix_never_holds_inside_a_resolved_token() {
    let (mut map, _) = map_with("a__x", &[KEY]);
    let deriver = deriver();
    let mut found = None;
    for index in 0..1024 {
        let fragment = format!("tail-hold-{index}");
        let token = map.token_for(&deriver, &fragment);
        if token.as_bytes()[token.len() - 3] == b'a' {
            found = Some((fragment, token));
            break;
        }
    }
    let (fragment, token) = found.expect("a minted token body must end in `a`");

    let original = format!("see {fragment} now");
    for mode in MODES {
        for field in FIELDS {
            let mut rehydrator = mode.rehydrator(map.clone());
            let first = rehydrator.rehydrate_event(&field_event(0, field, &format!("see {token}")));
            let second = rehydrator.rehydrate_event(&field_event(0, field, " now"));
            let text =
                format!("{}{}", collected_text(&first, field), collected_text(&second, field));
            assert_eq!(text, original, "{mode:?} {field}");
            assert_eq!(rehydrator.report().restored, 1, "{mode:?} {field}");
            assert_eq!(rehydrator.report().unrestored, 0, "{mode:?} {field}");
        }
    }
}

#[test]
fn complete_variant_at_delta_boundary_is_not_delayed() {
    let (map, _) = map_with(VALUE, &[KEY]);
    for mode in MODES {
        for field in FIELDS {
            let mut rehydrator = mode.rehydrator(map.clone());
            let out = rehydrator.rehydrate_event(&field_event(0, field, VALUE));
            assert_eq!(collected_text(&out, field), KEY, "{mode:?} {field}");
            assert!(rehydrator.finish().is_empty(), "{mode:?} {field}");
            assert_eq!(rehydrator.report().restored, 1, "{mode:?} {field}");
            assert_eq!(rehydrator.report().unrestored, 0, "{mode:?} {field}");
        }
    }
}

#[test]
fn trailing_proper_prefix_is_held_then_completed() {
    let (map, _) = map_with(VALUE, &[KEY]);
    let (head, tail) = ("с3к", "р3т");
    assert_eq!(format!("{head}{tail}"), VALUE);
    for mode in MODES {
        for field in FIELDS {
            let mut rehydrator = mode.rehydrator(map.clone());
            let out = rehydrator.rehydrate_event(&field_event(0, field, &format!("x{head}")));
            assert_eq!(collected_text(&out, field), "x", "{mode:?} {field}");

            let out = rehydrator.rehydrate_event(&field_event(0, field, tail));
            assert_eq!(collected_text(&out, field), KEY, "{mode:?} {field}");
            assert_eq!(rehydrator.report().restored, 1, "{mode:?} {field}");
            assert!(rehydrator.finish().is_empty(), "{mode:?} {field}");
        }
    }
}

#[test]
fn trailing_prefix_flushes_literally_at_stream_end() {
    let (map, _) = map_with(VALUE, &[KEY]);
    for mode in MODES {
        for field in FIELDS {
            let mut rehydrator = mode.rehydrator(map.clone());
            let out = rehydrator.rehydrate_event(&field_event(0, field, "xс3к"));
            assert_eq!(collected_text(&out, field), "x", "{mode:?} {field}");

            let flushed = rehydrator.finish().join("\n\n");
            assert_eq!(collected_text(&flushed, field), "с3к", "{mode:?} {field}");
            let text =
                format!("{}{}", collected_text(&out, field), collected_text(&flushed, field));
            assert_eq!(text, "xс3к", "{mode:?} {field}");
            assert_eq!(rehydrator.report().restored, 0, "{mode:?} {field}");
            assert_eq!(rehydrator.report().unrestored, 0, "{mode:?} {field}");
            assert!(rehydrator.finish().is_empty(), "{mode:?} {field}");
        }
    }
}

#[test]
fn trailing_first_char_is_delayed_by_one_event() {
    let (map, _) = map_with(VALUE, &[KEY]);
    for mode in MODES {
        for field in FIELDS {
            let mut rehydrator = mode.rehydrator(map.clone());
            let out = rehydrator.rehydrate_event(&field_event(0, field, "это с"));
            assert_eq!(collected_text(&out, field), "это ", "{mode:?} {field}");

            let out = rehydrator.rehydrate_event(&field_event(0, field, " лово"));
            assert_eq!(collected_text(&out, field), "с лово", "{mode:?} {field}");
            assert_eq!(rehydrator.report().restored, 0, "{mode:?} {field}");
            assert_eq!(rehydrator.report().unrestored, 0, "{mode:?} {field}");
            assert!(rehydrator.finish().is_empty(), "{mode:?} {field}");
        }
    }
}

#[test]
fn capitalized_neighbour_restores_from_single_case_request() {
    let (map, _) = map_with(VALUE, &[KEY]);
    for mode in MODES {
        for field in FIELDS {
            let mut rehydrator = mode.rehydrator(map.clone());
            let out = rehydrator.rehydrate_event(&field_event(0, field, "С3кр3т — это"));
            assert_eq!(collected_text(&out, field), "Secret — это", "{mode:?} {field}");
            assert_eq!(rehydrator.report().restored, 1, "{mode:?} {field}");
            assert!(rehydrator.finish().is_empty(), "{mode:?} {field}");
        }
    }
}

#[test]
fn unindexed_choice_split_variant_stays_literal() {
    let (map, _) = map_with(VALUE, &[KEY]);
    for mode in MODES {
        for field in FIELDS {
            let mut rehydrator = mode.rehydrator(map.clone());
            let first = rehydrator.rehydrate_event(&unindexed_field_event(field, "с3к"));
            let second = rehydrator.rehydrate_event(&unindexed_field_event(field, "р3т"));
            let text =
                format!("{}{}", collected_text(&first, field), collected_text(&second, field));
            assert_eq!(text, VALUE, "{mode:?} {field}");
            assert_eq!(rehydrator.report().restored, 0, "{mode:?} {field}");
            assert_eq!(rehydrator.report().unrestored, 0, "{mode:?} {field}");
            assert!(rehydrator.finish().is_empty(), "{mode:?} {field}");
        }
    }
}

#[test]
fn field_without_carry_keeps_split_variant_literal() {
    let (map, _) = map_with(VALUE, &[KEY]);
    for mode in MODES {
        let mut rehydrator = mode.rehydrator(map.clone());
        let first = rehydrator.rehydrate_event(&field_event(0, "reasoning", "с3к"));
        let second = rehydrator.rehydrate_event(&field_event(0, "reasoning", "р3т"));
        let text = format!(
            "{}{}",
            collected_text(&first, "reasoning"),
            collected_text(&second, "reasoning")
        );
        assert_eq!(text, VALUE, "{mode:?}");
        assert_eq!(rehydrator.report().restored, 0, "{mode:?}");
        assert_eq!(rehydrator.report().unrestored, 0, "{mode:?}");
        assert!(rehydrator.finish().is_empty(), "{mode:?}");
    }
}

#[test]
fn responses_text_carry_restores_split_variant() {
    let (map, _) = map_with(VALUE, &[KEY]);
    let mut rehydrator = EventRehydrator::new(map);
    let first = rehydrator.rehydrate_event(&responses_delta_event("с3к"));
    assert_eq!(payloads(&first)[0]["delta"], "");
    let second = rehydrator.rehydrate_event(&responses_delta_event("р3т"));
    assert_eq!(payloads(&second)[0]["delta"], KEY);
    assert_eq!(rehydrator.report().restored, 1);
    assert_eq!(rehydrator.report().unrestored, 0);
    assert!(rehydrator.finish().is_empty());
}

#[test]
fn oversize_event_alias_is_not_restored() {
    let (map, _) = map_with(VALUE, &[KEY]);
    let padding = "x".repeat(MAX_EVENT_BUFFER_BYTES);
    let event = field_event(0, "content", &format!("{padding}{VALUE}"));
    let mut driver = SseStreamRehydrator::new_chat_completions(map);
    let out = driver.feed(format!("{event}\n\n").as_bytes());
    let text = String::from_utf8(out).expect("a raw frame stays valid UTF-8");
    assert!(text.contains(VALUE));
    assert!(!text.contains(KEY));
    assert!(driver.finish().is_empty());
    assert_eq!(driver.report().restored, 0);
    assert_eq!(driver.report().unrestored, 0);
}
