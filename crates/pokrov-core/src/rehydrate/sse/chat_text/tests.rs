//! Shared Chat text restoration tests: split tokens in `content` and
//! `reasoning_content`, choice and field isolation, termination flushes, the
//! shared carry cap, and marker counter behavior.

use serde_json::{json, Value};

use super::*;
use crate::rehydrate::{EventRehydrator, RehydrationMap, SseStreamRehydrator, TokenDeriver};

mod abbreviation;
mod substitution;

const FIELDS: [&str; 2] = ["content", "reasoning_content"];

#[derive(Clone, Copy, Debug)]
enum Mode {
    Generic,
    ToolArguments,
}

impl Mode {
    fn rehydrator(self, map: RehydrationMap) -> EventRehydrator {
        match self {
            Self::Generic => EventRehydrator::new(map),
            Self::ToolArguments => EventRehydrator::new_chat_completions(map),
        }
    }
}

const MODES: [Mode; 2] = [Mode::Generic, Mode::ToolArguments];

fn deriver() -> TokenDeriver {
    TokenDeriver::new(b"task-one-chat-text")
}

fn map_for(fragments: &[&str]) -> (RehydrationMap, Vec<String>) {
    let deriver = deriver();
    let mut map = RehydrationMap::new();
    let tokens = fragments.iter().map(|fragment| map.token_for(&deriver, fragment)).collect();
    (map, tokens)
}

/// Flips the last hex digit of a real token so the result keeps the minted
/// shape but resolves to no map entry.
fn mutated_token(token: &str) -> String {
    let mut bytes = token.as_bytes().to_vec();
    let last_hex = bytes.len() - 3;
    bytes[last_hex] = if bytes[last_hex] == b'0' { b'1' } else { b'0' };
    String::from_utf8(bytes).expect("tokens are ASCII")
}

fn choice_entry(index: i64, field: &str, text: &str) -> Value {
    let mut delta = serde_json::Map::new();
    delta.insert(field.to_string(), Value::String(text.to_string()));
    json!({"index": index, "delta": delta})
}

fn choices_event(choices: &[(i64, &str, &str)]) -> String {
    let entries: Vec<Value> = choices
        .iter()
        .map(|(index, field, text)| choice_entry(*index, field, text))
        .collect();
    format!("data: {}", json!({"object": "chat.completion.chunk", "choices": entries}))
}

fn field_event(index: i64, field: &str, text: &str) -> String {
    choices_event(&[(index, field, text)])
}

fn both_event(index: i64, content: &str, reasoning: &str) -> String {
    let mut delta = serde_json::Map::new();
    delta.insert("content".to_string(), Value::String(content.to_string()));
    delta.insert("reasoning_content".to_string(), Value::String(reasoning.to_string()));
    format!(
        "data: {}",
        json!({"object": "chat.completion.chunk", "choices": [{"index": index, "delta": delta}]})
    )
}

fn finish_event(index: i64) -> String {
    format!(
        "data: {}",
        json!({"choices": [{"index": index, "delta": {}, "finish_reason": "stop"}]})
    )
}

fn finish_with_content_event(index: i64, content: &str) -> String {
    format!(
        "data: {}",
        json!({
            "choices": [{"index": index, "delta": {"content": content}, "finish_reason": "stop"}]
        })
    )
}

fn payloads(output: &str) -> Vec<Value> {
    output
        .split("\n\n")
        .filter(|block| !block.is_empty())
        .map(|block| {
            let data = block
                .strip_prefix("data: ")
                .unwrap_or_else(|| panic!("unexpected SSE block: {block:?}"));
            serde_json::from_str(data).unwrap_or_else(|error| panic!("invalid payload: {error}"))
        })
        .collect()
}

fn delta_of<'a>(event: &'a Value, index: i64, field: &str) -> Option<&'a str> {
    event["choices"]
        .as_array()?
        .iter()
        .find(|choice| choice["index"].as_i64() == Some(index))
        .and_then(|choice| choice["delta"].get(field))
        .and_then(Value::as_str)
}

fn field_texts(events: &[Value], field: &str) -> Vec<String> {
    events
        .iter()
        .flat_map(|event| event["choices"].as_array().into_iter().flatten())
        .filter_map(|choice| choice["delta"].get(field).and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

#[test]
fn restores_splits_before_inside_and_after_the_token_prefix() {
    let (map, tokens) = map_for(&["split-fragment"]);
    let token = &tokens[0];
    let cuts = [1usize, 2, 4, 5, 6, 7, token.len() - 1];
    for mode in MODES {
        for cut in cuts {
            for field in FIELDS {
                let other = if field == "content" { "reasoning_content" } else { "content" };
                let (first, second) = token.split_at(cut);
                let mut rehydrator = mode.rehydrator(map.clone());
                let out = rehydrator.rehydrate_event(&field_event(0, field, first));
                let events = payloads(&out);
                assert_eq!(field_texts(&events, field), [""], "{mode:?} {field} cut {cut}");
                assert!(field_texts(&events, other).is_empty());
                assert_eq!(rehydrator.report().restored, 0);

                let out = rehydrator.rehydrate_event(&field_event(0, field, second));
                let events = payloads(&out);
                assert_eq!(
                    field_texts(&events, field),
                    ["split-fragment"],
                    "{mode:?} {field} cut {cut}"
                );
                assert!(field_texts(&events, other).is_empty());
                assert_eq!(rehydrator.report().restored, 1);
                assert!(rehydrator.finish().is_empty());
            }
        }
    }
}

#[test]
fn restores_a_three_event_split_exactly_once() {
    let (map, tokens) = map_for(&["three-part-fragment"]);
    let token = &tokens[0];
    for mode in MODES {
        for field in FIELDS {
            let mut rehydrator = mode.rehydrator(map.clone());
            for part in [&token[..2], &token[2..12]] {
                let out = rehydrator.rehydrate_event(&field_event(0, field, part));
                assert_eq!(field_texts(&payloads(&out), field), [""]);
                assert_eq!(rehydrator.report().restored, 0);
            }
            let out = rehydrator.rehydrate_event(&field_event(0, field, &token[12..]));
            let events = payloads(&out);
            assert_eq!(field_texts(&events, field), ["three-part-fragment"]);
            assert_eq!(rehydrator.report().restored, 1);
            assert!(rehydrator.finish().is_empty());
        }
    }
}

#[test]
fn keeps_interleaved_choices_isolated_across_reordered_positions() {
    let (map, tokens) = map_for(&["zero-token", "one-token"]);
    let (zero, one) = (&tokens[0], &tokens[1]);
    let (zero_head, zero_tail) = zero.split_at(12);
    let (one_head, one_tail) = one.split_at(12);
    for mode in MODES {
        let mut rehydrator = mode.rehydrator(map.clone());
        // Choice 1 occupies array position 0 and choice 0 position 1.
        let out = rehydrator.rehydrate_event(&choices_event(&[
            (1, "content", one_head),
            (0, "content", zero_head),
        ]));
        let events = payloads(&out);
        assert_eq!(delta_of(&events[0], 0, "content"), Some(""));
        assert_eq!(delta_of(&events[0], 1, "content"), Some(""));
        assert_eq!(rehydrator.report().restored, 0);

        // The next event reverses the array order again.
        let out = rehydrator.rehydrate_event(&choices_event(&[
            (0, "content", zero_tail),
            (1, "content", one_tail),
        ]));
        let events = payloads(&out);
        assert_eq!(delta_of(&events[0], 0, "content"), Some("zero-token"));
        assert_eq!(delta_of(&events[0], 1, "content"), Some("one-token"));
        assert!(field_texts(&events, "reasoning_content").is_empty());
        assert_eq!(rehydrator.report().restored, 2);
        assert!(rehydrator.finish().is_empty());
    }
}

#[test]
fn restores_both_fields_of_one_choice_without_crossing() {
    let (map, tokens) = map_for(&["visible-fragment", "hidden-fragment"]);
    let (visible, hidden) = (&tokens[0], &tokens[1]);
    for mode in MODES {
        let mut rehydrator = mode.rehydrator(map.clone());
        let out = rehydrator.rehydrate_event(&both_event(3, &visible[..20], &hidden[..8]));
        let events = payloads(&out);
        assert_eq!(delta_of(&events[0], 3, "content"), Some(""));
        assert_eq!(delta_of(&events[0], 3, "reasoning_content"), Some(""));

        let out = rehydrator.rehydrate_event(&both_event(3, &visible[20..], &hidden[8..]));
        let events = payloads(&out);
        assert_eq!(delta_of(&events[0], 3, "content"), Some("visible-fragment"));
        assert_eq!(delta_of(&events[0], 3, "reasoning_content"), Some("hidden-fragment"));
        assert_eq!(rehydrator.report().restored, 2);
        assert!(rehydrator.finish().is_empty());
    }
}

#[test]
fn finish_reason_flushes_both_fields_of_only_that_choice() {
    let (map, tokens) = map_for(&["finish-visible", "finish-hidden", "other-token"]);
    let (visible, hidden, other) = (&tokens[0], &tokens[1], &tokens[2]);
    for mode in MODES {
        let mut rehydrator = mode.rehydrator(map.clone());
        rehydrator.rehydrate_event(&both_event(0, &visible[..12], &hidden[..12]));
        rehydrator.rehydrate_event(&field_event(1, "content", &other[..12]));

        let out = rehydrator.rehydrate_event(&finish_event(0));
        let events = payloads(&out);
        assert_eq!(events.len(), 2, "held suffix precedes the finishing frame");
        let synthetic = &events[0];
        assert_eq!(synthetic["object"], "chat.completion.chunk");
        assert_eq!(synthetic["choices"].as_array().unwrap().len(), 1);
        assert_eq!(synthetic["choices"][0]["index"], 0);
        assert_eq!(delta_of(synthetic, 0, "content"), Some(&visible[..12]));
        assert_eq!(delta_of(synthetic, 0, "reasoning_content"), Some(&hidden[..12]));
        assert_eq!(events[1]["choices"][0]["finish_reason"], "stop");
        assert_eq!(rehydrator.report().unrestored, 2);

        // Choice 1's carry is untouched by choice 0's termination.
        let tail = rehydrator.finish();
        assert_eq!(tail.len(), 1);
        let flushed = payloads(&tail[0]);
        assert_eq!(delta_of(&flushed[0], 1, "content"), Some(&other[..12]));
        assert!(field_texts(&flushed, "reasoning_content").is_empty());
        assert_eq!(rehydrator.report().unrestored, 3);
        assert!(rehydrator.finish().is_empty());
    }
}

#[test]
fn done_flushes_every_carry_grouped_by_choice() {
    let (map, tokens) = map_for(&["zero-visible", "zero-hidden", "one-visible"]);
    let (visible, hidden, one) = (&tokens[0], &tokens[1], &tokens[2]);
    for mode in MODES {
        let mut rehydrator = mode.rehydrator(map.clone());
        rehydrator.rehydrate_event(&both_event(0, &visible[..12], &hidden[..12]));
        rehydrator.rehydrate_event(&field_event(1, "content", &one[..12]));

        let out = rehydrator.rehydrate_event("data: [DONE]");
        let (flush, done) = out.split_once("\n\n").expect("carry flush precedes [DONE]");
        assert_eq!(done, "data: [DONE]");
        let events = payloads(flush);
        assert_eq!(events.len(), 1);
        let choices = events[0]["choices"].as_array().unwrap();
        assert_eq!(choices.len(), 2, "one entry per choice");
        assert_eq!(choices[0]["index"], 0);
        assert_eq!(choices[1]["index"], 1);
        assert_eq!(delta_of(&events[0], 0, "content"), Some(&visible[..12]));
        assert_eq!(delta_of(&events[0], 0, "reasoning_content"), Some(&hidden[..12]));
        assert_eq!(delta_of(&events[0], 1, "content"), Some(&one[..12]));
        assert!(delta_of(&events[0], 1, "reasoning_content").is_none());
        assert_eq!(rehydrator.report().unrestored, 3);
        assert_eq!(rehydrator.report().restored, 0);
        assert!(rehydrator.finish().is_empty());
    }
}

#[test]
fn clean_eof_flushes_reasoning_only_into_its_field() {
    let (map, tokens) = map_for(&["eof-hidden"]);
    let prefix = &tokens[0][..12];
    let makers: [fn(RehydrationMap) -> SseStreamRehydrator; 2] =
        [SseStreamRehydrator::new, SseStreamRehydrator::new_chat_completions];
    for make in makers {
        let mut driver = make(map.clone());
        let event = field_event(0, "reasoning_content", prefix);
        let out = driver.feed(format!("{event}\n\n").as_bytes());
        let text = String::from_utf8(out).unwrap();
        assert_eq!(field_texts(&payloads(&text), "reasoning_content"), [""]);

        let out = driver.finish();
        let events = payloads(&String::from_utf8(out).unwrap());
        assert_eq!(delta_of(&events[0], 0, "reasoning_content"), Some(prefix));
        assert!(field_texts(&events, "content").is_empty());
        assert_eq!(driver.report().unrestored, 1);
        assert!(driver.finish().is_empty());
        assert_eq!(driver.report().unrestored, 1);
    }
}

#[test]
fn finishing_event_with_text_orders_text_then_suffix_then_finish() {
    let (map, tokens) = map_for(&["finish-fragment"]);
    let token = &tokens[0];
    for mode in MODES {
        let mut rehydrator = mode.rehydrator(map.clone());
        let content = format!("hello {}", &token[..20]);
        let out = rehydrator.rehydrate_event(&finish_with_content_event(0, &content));
        let events = payloads(&out);
        assert_eq!(events.len(), 3, "last text, held suffix, finish notification: {out}");

        assert_eq!(delta_of(&events[0], 0, "content"), Some("hello "));
        assert!(events[0]["choices"][0]["finish_reason"].is_null());
        assert_eq!(delta_of(&events[1], 0, "content"), Some(&token[..20]));
        assert_eq!(events[1]["object"], "chat.completion.chunk");
        assert_eq!(events[1]["choices"].as_array().unwrap().len(), 1);
        assert_eq!(events[2]["choices"][0]["index"], 0);
        assert_eq!(events[2]["choices"][0]["finish_reason"], "stop");
        assert_eq!(events[2]["choices"][0]["delta"], json!({}));

        // Neither the text, the held prefix nor the terminal is duplicated.
        assert_eq!(out.matches("hello ").count(), 1);
        assert_eq!(out.matches(&token[..20]).count(), 1);
        assert_eq!(out.matches("\"stop\"").count(), 1);
        assert_eq!(rehydrator.report().unrestored, 1);
        assert!(rehydrator.finish().is_empty());
    }
}

#[test]
fn stream_driver_frames_finishing_text_before_suffix_and_finish() {
    let (map, tokens) = map_for(&["stream-finish-fragment"]);
    let token = &tokens[0];
    let content = format!("done {}", &token[..12]);
    let event = finish_with_content_event(0, &content);
    let makers: [fn(RehydrationMap) -> SseStreamRehydrator; 2] =
        [SseStreamRehydrator::new, SseStreamRehydrator::new_chat_completions];
    for make in makers {
        let mut driver = make(map.clone());
        let out = driver.feed(format!("{event}\n\n").as_bytes());
        let text = String::from_utf8(out).unwrap();
        assert!(text.ends_with("\n\n"), "the frame keeps its blank-line terminator: {text}");
        let events = payloads(&text);
        assert_eq!(events.len(), 3, "text body, held suffix, finish notification: {text}");
        assert_eq!(delta_of(&events[0], 0, "content"), Some("done "));
        assert!(events[0]["choices"][0]["finish_reason"].is_null());
        assert_eq!(delta_of(&events[1], 0, "content"), Some(&token[..12]));
        assert_eq!(events[2]["choices"][0]["finish_reason"], "stop");
        assert_eq!(driver.report().unrestored, 1);
        assert!(driver.finish().is_empty());
    }
}

#[test]
fn finishing_event_with_completed_token_keeps_the_original_frame() {
    let (map, tokens) = map_for(&["completed-fragment"]);
    let token = &tokens[0];
    for mode in MODES {
        let mut rehydrator = mode.rehydrator(map.clone());
        rehydrator.rehydrate_event(&field_event(0, "content", &token[..20]));
        let out = rehydrator.rehydrate_event(&finish_with_content_event(0, &token[20..]));
        let events = payloads(&out);
        assert_eq!(events.len(), 1, "a completed token leaves no suffix to flush");
        assert_eq!(delta_of(&events[0], 0, "content"), Some("completed-fragment"));
        assert_eq!(events[0]["choices"][0]["finish_reason"], "stop");
        assert_eq!(rehydrator.report().restored, 1);
        assert_eq!(rehydrator.report().unrestored, 0);
    }
}

#[test]
fn leaves_foreign_and_mutated_tokens_literal_in_their_field() {
    let (map, tokens) = map_for(&["known-fragment"]);
    let mutated = mutated_token(&tokens[0]);
    let foreign = "__PKV_not-a-token";
    for mode in MODES {
        let mut rehydrator = mode.rehydrator(map.clone());
        let (head, tail) = mutated.split_at(10);
        let out = rehydrator.rehydrate_event(&field_event(0, "reasoning_content", head));
        assert_eq!(field_texts(&payloads(&out), "reasoning_content"), [""]);

        // The trailing literal keeps the final `__` from being held as a
        // possible token prefix, so the whole mutated marker is emitted.
        let second = format!("{tail} tail");
        let out = rehydrator.rehydrate_event(&field_event(0, "reasoning_content", &second));
        let expected = format!("{mutated} tail");
        let events = payloads(&out);
        assert_eq!(field_texts(&events, "reasoning_content"), [expected.as_str()]);
        assert!(field_texts(&events, "content").is_empty());
        assert_eq!(rehydrator.report().restored, 0);
        assert_eq!(rehydrator.report().unrestored, 1);

        let out = rehydrator.rehydrate_event(&field_event(0, "content", foreign));
        let events = payloads(&out);
        assert_eq!(delta_of(&events[0], 0, "content"), Some(foreign));
        assert_eq!(rehydrator.report().unrestored, 2);
        assert!(rehydrator.finish().is_empty());
        assert_eq!(rehydrator.report().unrestored, 2);
    }
}

#[test]
fn does_not_rescan_a_mapped_original_containing_another_token() {
    let deriver = deriver();
    let mut map = RehydrationMap::new();
    let inner = map.token_for(&deriver, "inner-fragment");
    let outer = map.token_for(&deriver, &format!("pre{inner}post"));
    let expected = format!("pre{inner}post");
    let (head, tail) = outer.split_at(12);
    for mode in MODES {
        let mut rehydrator = mode.rehydrator(map.clone());
        rehydrator.rehydrate_event(&field_event(0, "reasoning_content", head));
        let out = rehydrator.rehydrate_event(&field_event(0, "reasoning_content", tail));
        let events = payloads(&out);
        assert_eq!(field_texts(&events, "reasoning_content"), [expected.as_str()]);
        assert!(!out.contains("inner-fragment"), "restored originals must not be re-scanned");
        assert!(field_texts(&events, "content").is_empty());
        assert_eq!(rehydrator.report().restored, 1);
        assert_eq!(rehydrator.report().unrestored, 0);
    }
}

#[test]
fn escapes_a_restored_reasoning_fragment_inside_json() {
    let (map, tokens) = map_for(&["acme\"corp\\line\nnext"]);
    let token = &tokens[0];
    let (head, tail) = token.split_at(12);
    for mode in MODES {
        let mut rehydrator = mode.rehydrator(map.clone());
        rehydrator.rehydrate_event(&field_event(0, "reasoning_content", head));
        let out = rehydrator.rehydrate_event(&field_event(0, "reasoning_content", tail));
        assert!(!out.contains('\n'), "restored text must stay escaped: {out}");
        assert!(out.contains("\\n"), "the newline is JSON-escaped: {out}");
        let events = payloads(&out);
        assert_eq!(
            delta_of(&events[0], 0, "reasoning_content"),
            Some("acme\"corp\\line\nnext")
        );
        assert!(field_texts(&events, "content").is_empty());
        assert_eq!(rehydrator.report().restored, 1);
    }
}

#[test]
fn bounds_one_carry_map_across_mixed_text_fields() {
    let (map, tokens) = map_for(&["cap-token", "late-token"]);
    let (cap_token, late_token) = (&tokens[0], &tokens[1]);
    for mode in MODES {
        let mut rehydrator = mode.rehydrator(map.clone());
        for choice in 0..(MAX_CARRY_KEYS as i64 / 2) {
            rehydrator.rehydrate_event(&both_event(choice, &cap_token[..12], &cap_token[..12]));
        }
        assert_eq!(rehydrator.delta_carry.len(), MAX_CARRY_KEYS);

        // A complete token on a new leg restores without starting a carry.
        let out = rehydrator.rehydrate_event(&field_event(64, "content", cap_token));
        let events = payloads(&out);
        assert_eq!(delta_of(&events[0], 64, "content"), Some("cap-token"));
        assert_eq!(rehydrator.delta_carry.len(), MAX_CARRY_KEYS);

        // A split token on a new leg stays literal and is counted.
        let event = field_event(64, "reasoning_content", &late_token[..12]);
        let out = rehydrator.rehydrate_event(&event);
        let events = payloads(&out);
        assert_eq!(delta_of(&events[0], 64, "reasoning_content"), Some(&late_token[..12]));
        assert_eq!(rehydrator.report().restored, 1);
        assert_eq!(rehydrator.report().unrestored, 1);

        // Admitted carries still complete after the cap was reached.
        let out = rehydrator.rehydrate_event(&both_event(0, &cap_token[12..], &cap_token[12..]));
        let events = payloads(&out);
        assert_eq!(delta_of(&events[0], 0, "content"), Some("cap-token"));
        assert_eq!(delta_of(&events[0], 0, "reasoning_content"), Some("cap-token"));
        assert_eq!(rehydrator.report().restored, 3);
        assert_eq!(rehydrator.delta_carry.len(), MAX_CARRY_KEYS - 2);
    }
}

#[test]
fn counts_literal_suffix_markers_once_when_a_carry_flushes() {
    let (map, _) = map_for(&["known-fragment"]);
    for mode in MODES {
        let mut rehydrator = mode.rehydrator(map.clone());
        let out = rehydrator.rehydrate_event(&field_event(0, "reasoning_content", "gone __PKV_"));
        let events = payloads(&out);
        assert_eq!(delta_of(&events[0], 0, "reasoning_content"), Some("gone "));
        assert_eq!(rehydrator.report().restored, 0);
        assert_eq!(rehydrator.report().unrestored, 0);

        let out = rehydrator.finish();
        assert_eq!(out.len(), 1);
        let events = payloads(&out[0]);
        assert_eq!(delta_of(&events[0], 0, "reasoning_content"), Some("__PKV_"));
        assert!(field_texts(&events, "content").is_empty());
        assert_eq!(rehydrator.report().unrestored, 1);
        assert!(rehydrator.finish().is_empty());
        assert_eq!(rehydrator.report().unrestored, 1);

        // A literal marker that cannot prefix a token is emitted in-event
        // once, still counted, and never joins a carry.
        let out = rehydrator.rehydrate_event(&field_event(0, "content", "__PKV_zz"));
        let events = payloads(&out);
        assert_eq!(delta_of(&events[0], 0, "content"), Some("__PKV_zz"));
        assert_eq!(rehydrator.report().unrestored, 2);
        assert!(rehydrator.delta_carry.is_empty());
    }
}

#[test]
fn no_carry_delta_holds_only_the_split_suffix() {
    let (map, tokens) = map_for(&["in-place-fragment"]);
    let token = &tokens[0];
    for mode in MODES {
        let mut rehydrator = mode.rehydrator(map.clone());
        let ordinary = format!("plain {token} end");
        let out = rehydrator.rehydrate_event(&field_event(0, "content", &ordinary));
        let events = payloads(&out);
        assert_eq!(field_texts(&events, "content"), ["plain in-place-fragment end"]);
        assert_eq!(rehydrator.report().restored, 1);
        assert!(rehydrator.delta_carry.is_empty());

        let out = rehydrator.rehydrate_event(&field_event(0, "content", &token[..12]));
        assert_eq!(field_texts(&payloads(&out), "content"), [""]);
        assert_eq!(rehydrator.delta_carry.len(), 1);
        let out = rehydrator.rehydrate_event(&field_event(0, "content", &token[12..]));
        assert_eq!(field_texts(&payloads(&out), "content"), ["in-place-fragment"]);
        assert_eq!(rehydrator.report().restored, 2);
        assert!(rehydrator.delta_carry.is_empty());
    }
}
