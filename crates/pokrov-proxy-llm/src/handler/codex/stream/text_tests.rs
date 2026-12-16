//! Native text and reasoning processing tests.

use std::sync::Arc;

use bytes::Bytes;
use pokrov_core::{
    rehydrate::{rehydrate_text, RehydrationMap, TokenDeriver},
    types::PolicyAction,
    SanitizationEngine,
};
use serde_json::{json, Value};

use crate::{
    handler::codex::{
        test_support::{custom_rule, rule_engine},
        NativeOutputPolicy,
    },
    redaction::SecretScrubber,
    stream::{SourceFrame, SourceFrameKind},
};

use super::{
    staging_output_cap, NativeFrame, NativeStreamFailureKind, NativeTextState, PendingEvents,
    TextKind,
};

fn policy(
    enabled: bool,
    engine: Option<SanitizationEngine>,
    scrubber: SecretScrubber,
    rehydration: RehydrationMap,
) -> NativeOutputPolicy {
    NativeOutputPolicy {
        evaluator: Arc::new(engine.unwrap_or_else(|| rule_engine(Vec::new(), None))),
        request_id: "req".to_string(),
        profile_id: "strict".to_string(),
        enabled,
        scrubber,
        rehydration,
    }
}

fn token_map(fragment: &str) -> (RehydrationMap, String) {
    let deriver = TokenDeriver::new(b"codex-text-key");
    let mut map = RehydrationMap::new();
    let token = map.token_for(&deriver, fragment);
    (map, token)
}

fn parse_payload(data: &str) -> NativeFrame {
    let frame = SourceFrame {
        bytes: Bytes::from(format!("data: {data}\n\n")),
        start: 0,
        kind: SourceFrameKind::Complete,
        continuation: Bytes::new(),
    };
    NativeFrame::parse(frame).expect("frame parses").expect("application frame")
}

fn event_frame(event_type: &str, mut value: Value) -> NativeFrame {
    value["type"] = Value::String(event_type.to_string());
    let data = serde_json::to_string(&value).expect("event serializes");
    let frame = SourceFrame {
        bytes: Bytes::from(format!("event: {event_type}\ndata: {data}\n\n")),
        start: 0,
        kind: SourceFrameKind::Complete,
        continuation: Bytes::new(),
    };
    NativeFrame::parse(frame).expect("frame parses").expect("application frame")
}

fn delta_type(kind: TextKind) -> &'static str {
    match kind {
        TextKind::OutputText => "response.output_text.delta",
        TextKind::Refusal => "response.refusal.delta",
        TextKind::ReasoningText => "response.reasoning_text.delta",
        TextKind::ReasoningSummaryText => "response.reasoning_summary_text.delta",
        TextKind::CustomToolInput => "response.custom_tool_call_input.delta",
    }
}

fn done_type(kind: TextKind) -> &'static str {
    match kind {
        TextKind::OutputText => "response.output_text.done",
        TextKind::Refusal => "response.refusal.done",
        TextKind::ReasoningText => "response.reasoning_text.done",
        TextKind::ReasoningSummaryText => "response.reasoning_summary_text.done",
        TextKind::CustomToolInput => "response.custom_tool_call_input.done",
    }
}

fn index_field(kind: TextKind) -> &'static str {
    if kind == TextKind::ReasoningSummaryText { "summary_index" } else { "content_index" }
}

fn delta_frame(
    kind: TextKind,
    item: &str,
    output: u64,
    content: u64,
    delta: &str,
) -> NativeFrame {
    let mut value = json!({
        "item_id": item,
        "output_index": output,
        "delta": delta,
    });
    value[index_field(kind)] = json!(content);
    event_frame(delta_type(kind), value)
}

fn done_frame(
    kind: TextKind,
    item: &str,
    output: u64,
    content: u64,
    text: Value,
) -> NativeFrame {
    let mut value = json!({
        "item_id": item,
        "output_index": output,
        "text": text,
    });
    value[index_field(kind)] = json!(content);
    if kind == TextKind::Refusal {
        if let Some(text) = value.as_object_mut().and_then(|obj| obj.remove("text")) {
            value["refusal"] = text;
        }
    }
    event_frame(done_type(kind), value)
}

fn drain(pending: &mut PendingEvents) -> Vec<NativeFrame> {
    pending.drain_ready()
}

fn delta_text(frames: &[NativeFrame]) -> String {
    let mut out = String::new();
    for frame in frames {
        if frame.event_type().ends_with(".delta") {
            out.push_str(
                frame.value().get("delta").and_then(Value::as_str).expect("delta string"),
            );
        }
    }
    out
}

fn ordered_scrub_restore(
    scrubber: &SecretScrubber,
    map: &RehydrationMap,
    text: &str,
) -> String {
    let scrubbed = scrubber.redact_str(text);
    if map.is_empty() {
        scrubbed.into_owned()
    } else {
        rehydrate_text(&scrubbed, map).0
    }
}

#[test]
fn codex_text_parses_and_bounds_native_frames() {
    let raw = "\u{feff}: keepalive\r\nevent: response.created\r\nretry: 5\r\ndata: {\"type\":\"response.created\",\r\ndata: \"sequence_number\":1}\r\n\r\n";
    let frame = SourceFrame {
        bytes: Bytes::from(raw.to_string()),
        start: 0,
        kind: SourceFrameKind::Complete,
        continuation: Bytes::new(),
    };
    let parsed = NativeFrame::parse(frame).expect("parses").expect("application frame");
    assert_eq!(parsed.event_type(), "response.created");
    assert!(parsed.event_named());
    assert_eq!(parsed.sequence_number(), Some(1));
    assert_eq!(parsed.value()["sequence_number"], 1);
    let cap = staging_output_cap(raw.len()).expect("cap");
    let encoded = parsed.encode(cap).expect("bounded encode");
    assert!(encoded.starts_with(b"event: response.created\ndata: "));
    assert!(encoded.ends_with(b"\n\n"));
    let again = NativeFrame::parse(SourceFrame {
        bytes: encoded,
        start: 0,
        kind: SourceFrameKind::Complete,
        continuation: Bytes::new(),
    })
    .expect("reparses")
    .expect("application frame");
    assert_eq!(again.value(), parsed.value());
    assert_eq!(
        parsed.encode(8).expect_err("tiny cap fails").kind(),
        NativeStreamFailureKind::InputLimit
    );

    let control = SourceFrame {
        bytes: Bytes::from_static(b": ping\r\n\r\n"),
        start: 0,
        kind: SourceFrameKind::Complete,
        continuation: Bytes::new(),
    };
    assert!(NativeFrame::parse(control).expect("control frame").is_none());
    let done = SourceFrame {
        bytes: Bytes::from_static(b"data: [DONE]\r\r"),
        start: 0,
        kind: SourceFrameKind::Complete,
        continuation: Bytes::new(),
    };
    assert_eq!(
        NativeFrame::parse(done).expect_err("done is not a native event").kind(),
        NativeStreamFailureKind::InvalidFrame
    );
    let mismatch = SourceFrame {
        bytes: Bytes::from_static(
            b"event: response.created\ndata: {\"type\":\"response.completed\"}\n\n",
        ),
        start: 0,
        kind: SourceFrameKind::Complete,
        continuation: Bytes::new(),
    };
    assert_eq!(
        NativeFrame::parse(mismatch).expect_err("event name mismatch").kind(),
        NativeStreamFailureKind::InvalidFrame
    );
    let malformed = SourceFrame {
        bytes: Bytes::from_static(b"data: {not json}\n\n"),
        start: 0,
        kind: SourceFrameKind::Complete,
        continuation: Bytes::new(),
    };
    assert_eq!(
        NativeFrame::parse(malformed).expect_err("malformed JSON").kind(),
        NativeStreamFailureKind::InvalidFrame
    );
    let tail = SourceFrame {
        bytes: Bytes::from_static(
            b"data: {\"type\":\"response.completed\"}",
        ),
        start: 0,
        kind: SourceFrameKind::CleanEofTail,
        continuation: Bytes::new(),
    };
    assert_eq!(
        NativeFrame::parse(tail).expect_err("unterminated application tail").kind(),
        NativeStreamFailureKind::InvalidFrame
    );
}

#[test]
fn codex_text_interleaves_items_and_reasoning() {
    let policy = policy(false, None, SecretScrubber::default(), RehydrationMap::new());
    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    let inputs = [
        (TextKind::OutputText, "msg_a", 0, 0, "alpha "),
        (TextKind::OutputText, "msg_b", 1, 0, "same "),
        (TextKind::ReasoningText, "msg_a", 0, 0, "think "),
        (TextKind::OutputText, "msg_a", 0, 1, "second "),
        (TextKind::ReasoningSummaryText, "msg_b", 1, 0, "summary "),
        (TextKind::Refusal, "msg_a", 0, 2, "no "),
        (TextKind::OutputText, "msg_a", 0, 0, "beta"),
    ];
    for (kind, item, output, content, text) in inputs {
        state
            .accept(delta_frame(kind, item, output, content, text), &mut pending, &policy)
            .expect("delta accepted");
    }
    let frames = drain(&mut pending);
    let types: Vec<&str> = frames.iter().map(NativeFrame::event_type).collect();
    let expected_types: Vec<&str> = inputs.iter().map(|(kind, ..)| delta_type(*kind)).collect();
    assert_eq!(types, expected_types, "source order and event families preserved");
    let collect = |kind: TextKind, item: &str, content: u64| -> String {
        let mut out = String::new();
        for frame in &frames {
            if frame.event_type() == delta_type(kind)
                && frame.value()["item_id"] == item
                && frame.value()[index_field(kind)] == content
            {
                out.push_str(frame.value()["delta"].as_str().unwrap());
            }
        }
        out
    };
    assert_eq!(collect(TextKind::OutputText, "msg_a", 0), "alpha beta");
    assert_eq!(collect(TextKind::OutputText, "msg_a", 1), "second ");
    assert_eq!(collect(TextKind::ReasoningText, "msg_a", 0), "think ");
    assert_eq!(collect(TextKind::Refusal, "msg_a", 2), "no ");
    assert_eq!(collect(TextKind::OutputText, "msg_b", 0), "same ");
    assert_eq!(collect(TextKind::ReasoningSummaryText, "msg_b", 0), "summary ");
    assert_eq!(frames[0].value()["item_id"], "msg_a");
    assert_eq!(frames[1].value()["item_id"], "msg_b");
    state
        .finish_item("msg_a", 0, &mut pending, &policy)
        .expect("item finishes");
    assert!(drain(&mut pending).is_empty(), "finish emits no duplicate");
}

#[test]
fn codex_text_rechecks_full_done_values() {
    let (map, token) = token_map("acme-corp");
    let scrubber = SecretScrubber::new(["corp-secret"]);
    let plain = policy(false, None, SecretScrubber::default(), RehydrationMap::new());
    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    state
        .accept(delta_frame(TextKind::OutputText, "msg", 0, 0, "safe "), &mut pending, &plain)
        .unwrap();
    let failure = state
        .accept(done_frame(TextKind::OutputText, "msg", 0, 0, json!("safe but different")), &mut pending, &plain)
        .expect_err("changed done value must fail");
    assert_eq!(failure.kind(), NativeStreamFailureKind::InvalidFrame);
    let released = drain(&mut pending);
    assert!(released.iter().all(|frame| !frame.event_type().ends_with(".done")));
    let failed_slot = pending.slot_count();
    assert_eq!(failed_slot, 1, "rejected done slot never releases");

    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    let failure = state
        .accept(
            done_frame(TextKind::ReasoningText, "msg", 0, 0, json!(42)),
            &mut pending,
            &plain,
        )
        .expect_err("numeric done value must fail");
    assert_eq!(failure.kind(), NativeStreamFailureKind::InvalidFrame);
    assert!(pending.is_empty());

    let raw = format!("prefix corp-secret {token} end");
    let expected = ordered_scrub_restore(&scrubber, &map, &raw);
    let policy = policy(false, None, scrubber.clone(), map.clone());
    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    state
        .accept(done_frame(TextKind::OutputText, "msg", 2, 0, json!(raw)), &mut pending, &policy)
        .unwrap();
    let frames = drain(&mut pending);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].event_type(), "response.output_text.done");
    assert_eq!(frames[0].value()["text"], expected);
    assert!(!frames[0].value().to_string().contains("corp-secret"));
    assert!(!frames[0].value().to_string().contains("__PKV_"));

    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    state
        .accept(delta_frame(TextKind::OutputText, "msg", 3, 0, &raw), &mut pending, &policy)
        .unwrap();
    state
        .accept(done_frame(TextKind::OutputText, "msg", 3, 0, json!(raw)), &mut pending, &policy)
        .unwrap();
    let frames = drain(&mut pending);
    assert_eq!(frames.len(), 2);
    assert_eq!(delta_text(&frames), expected);
    assert_eq!(frames[1].value()["text"], expected);
}

#[test]
fn codex_text_preserves_order_and_bounds_pending_state() {
    let (map, token) = token_map("split-me");
    let (first_half, second_half) = token.split_at(token.len() / 2);
    let policy = policy(false, None, SecretScrubber::default(), map);
    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    state
        .accept(
            delta_frame(TextKind::OutputText, "msg_a", 0, 0, first_half),
            &mut pending,
            &policy,
        )
        .unwrap();
    assert!(drain(&mut pending).is_empty(), "pending field blocks release");
    assert!(pending.retained_bytes() > 0);
    assert!(state.retained_bytes() >= first_half.len());
    state
        .accept(delta_frame(TextKind::OutputText, "msg_b", 1, 0, "visible"), &mut pending, &policy)
        .unwrap();
    assert_eq!(pending.ready_count(), 1);
    assert!(drain(&mut pending).is_empty(), "later ready slot waits for head");
    state
        .accept(
            delta_frame(TextKind::OutputText, "msg_a", 0, 0, second_half),
            &mut pending,
            &policy,
        )
        .unwrap();
    let frames = drain(&mut pending);
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0].value()["item_id"], "msg_a");
    assert_eq!(frames[0].value()["delta"], "");
    assert_eq!(frames[1].value()["item_id"], "msg_b");
    assert_eq!(frames[1].value()["delta"], "visible");
    assert_eq!(frames[2].value()["item_id"], "msg_a");
    assert_eq!(frames[2].value()["delta"], "split-me");
    assert_eq!(pending.retained_bytes(), 0);
    assert!(pending.is_empty());

    let mut tight_pending = PendingEvents::new(32);
    let big = delta_frame(TextKind::OutputText, "msg", 0, 0, &"x".repeat(200));
    let failure = tight_pending.push(big).expect_err("oversized frame rejected");
    assert_eq!(failure.kind(), NativeStreamFailureKind::InputLimit);
    assert_eq!(tight_pending.retained_bytes(), 0);
    assert_eq!(tight_pending.slot_count(), 0);

    let mut tight_state = NativeTextState::new(32);
    let mut pending = PendingEvents::new(64 * 1024);
    let failure = tight_state
        .accept(
            delta_frame(TextKind::OutputText, "msg", 0, 0, &"y".repeat(100)),
            &mut pending,
            &policy,
        )
        .expect_err("field overflow rejected");
    assert_eq!(failure.kind(), NativeStreamFailureKind::InputLimit);

    let mut slots = PendingEvents::new(64 * 1024);
    let first = slots
        .push(delta_frame(TextKind::OutputText, "a", 0, 0, "one"))
        .expect("first slot");
    let second = slots
        .push(delta_frame(TextKind::OutputText, "b", 1, 0, "two"))
        .expect("second slot");
    assert!(second.id() > first.id(), "slot identities are monotonic");
    slots.approve(first).unwrap();
    slots.approve(second).unwrap();
    assert_eq!(slots.drain_ready().len(), 2);
}

#[test]
fn codex_text_scrubs_every_secret_split() {
    let (map, token) = token_map("acme-corp");
    let scrubber = SecretScrubber::new(["corp-secret-extended", "corp-secret"]);
    let text = format!("前缀 corp-secret-extended café {token} 🙂 corp-secret end");
    let expected = ordered_scrub_restore(&scrubber, &map, &text);
    let engine = rule_engine(Vec::new(), None);
    for cut in (0..=text.len()).filter(|cut| text.is_char_boundary(*cut)) {
        let (first, second) = text.split_at(cut);
        let policy = policy(false, Some(engine.clone()), scrubber.clone(), map.clone());
        let mut state = NativeTextState::new(64 * 1024);
        let mut pending = PendingEvents::new(64 * 1024);
        state
            .accept(delta_frame(TextKind::OutputText, "msg", 0, 0, first), &mut pending, &policy)
            .expect("first delta");
        state
            .accept(delta_frame(TextKind::OutputText, "msg", 0, 0, second), &mut pending, &policy)
            .expect("second delta");
        state.finish_item("msg", 0, &mut pending, &policy).expect("finish");
        let frames = drain(&mut pending);
        let output = delta_text(&frames);
        assert_eq!(output, expected, "split at {cut}");
        assert!(!output.contains("corp-secret"), "secret leaked at {cut}");
        assert!(!output.contains("__PKV_"), "token leaked at {cut}");
    }
    assert_eq!(expected.matches("[REDACTED]").count(), 2);

    let marker_scrubber = SecretScrubber::new(["__PKV_"]);
    let overlap = format!("A {token} B");
    let overlap_expected = ordered_scrub_restore(&marker_scrubber, &map, &overlap);
    let marker_policy = policy(false, Some(engine.clone()), marker_scrubber, map.clone());
    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    let (first, second) = overlap.split_at(overlap.len() / 2);
    state.accept(delta_frame(TextKind::OutputText, "msg", 0, 0, first), &mut pending, &marker_policy).unwrap();
    state.accept(delta_frame(TextKind::OutputText, "msg", 0, 0, second), &mut pending, &marker_policy).unwrap();
    state.finish_item("msg", 0, &mut pending, &marker_policy).unwrap();
    let output = delta_text(&drain(&mut pending));
    assert_eq!(output, overlap_expected);
    assert!(!output.contains("__PKV_"));

    let escaped = parse_payload(
        r#"{"type":"response.output_text.delta","item_id":"msg","output_index":0,"content_index":0,"delta":"caf\u00e9 \ud83d\ude42"}"#,
    );
    let escaped_policy = policy(false, None, SecretScrubber::default(), RehydrationMap::new());
    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    let expected = escaped.value()["delta"].as_str().unwrap().to_string();
    assert_eq!(expected, "café 🙂");
    state.accept(escaped, &mut pending, &escaped_policy).unwrap();
    state.finish_item("msg", 0, &mut pending, &escaped_policy).unwrap();
    assert_eq!(delta_text(&drain(&mut pending)), expected);
}

#[test]
fn codex_text_holds_unproven_policy_context() {
    let engine = rule_engine(
        vec![custom_rule("custom.block", "HIDDEN-[0-9]+", PolicyAction::Block, None)],
        None,
    );
    let block_policy =
        policy(true, Some(engine.clone()), SecretScrubber::default(), RehydrationMap::new());
    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    state
        .accept(delta_frame(TextKind::OutputText, "msg", 0, 0, "safe HID"), &mut pending, &block_policy)
        .unwrap();
    assert!(drain(&mut pending).is_empty(), "unproven policy prefix held");
    assert!(!pending.drain_ready().iter().any(|frame| frame.event_type().ends_with(".delta")));
    let full = "safe HIDDEN-42 danger";
    state
        .accept(delta_frame(TextKind::OutputText, "msg", 0, 0, "DEN-42 danger"), &mut pending, &block_policy)
        .unwrap();
    assert!(pending.ready_count() == 0);
    let failure = state
        .accept(done_frame(TextKind::OutputText, "msg", 0, 0, json!(full)), &mut pending, &block_policy)
        .expect_err("cross-delta block must fail");
    assert_eq!(failure.kind(), NativeStreamFailureKind::PolicyBlocked);
    assert_eq!(failure.observations().final_action, PolicyAction::Block);
    assert!(failure.observations().rule_hits_total >= 1);
    assert!(drain(&mut pending).is_empty(), "blocked field released nothing");

    let allow_policy = policy(true, Some(engine), SecretScrubber::default(), RehydrationMap::new());
    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    state
        .accept(delta_frame(TextKind::OutputText, "msg", 0, 0, "safe "), &mut pending, &allow_policy)
        .unwrap();
    state
        .accept(delta_frame(TextKind::OutputText, "msg", 0, 0, "text"), &mut pending, &allow_policy)
        .unwrap();
    assert!(drain(&mut pending).is_empty(), "enabled policy holds until completion");
    state
        .accept(done_frame(TextKind::OutputText, "msg", 0, 0, json!("safe text")), &mut pending, &allow_policy)
        .unwrap();
    let frames = drain(&mut pending);
    assert_eq!(frames.len(), 3);
    assert_eq!(delta_text(&frames), "safe text");
    assert_eq!(frames[2].value()["text"], "safe text");

    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    state
        .accept(delta_frame(TextKind::OutputText, "msg", 1, 0, "safe "), &mut pending, &allow_policy)
        .unwrap();
    state
        .accept(delta_frame(TextKind::OutputText, "msg", 1, 0, "text"), &mut pending, &allow_policy)
        .unwrap();
    state.finish_item("msg", 1, &mut pending, &allow_policy).unwrap();
    let frames = drain(&mut pending);
    assert_eq!(frames.len(), 2);
    assert_eq!(delta_text(&frames), "safe text");
}
