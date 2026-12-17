//! Native function-call argument assembly and consistency tests.

use std::sync::Arc;

use bytes::Bytes;
use pokrov_core::{
    rehydrate::{RehydrationMap, TokenDeriver},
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
    NativeArguments, NativeFrame, NativeStreamFailureKind, PendingEvents,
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
    let deriver = TokenDeriver::new(b"codex-arguments-key");
    let mut map = RehydrationMap::new();
    let token = map.token_for(&deriver, fragment);
    (map, token)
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

fn added_frame(item_id: &str, output: u64, call_id: &str, name: &str) -> NativeFrame {
    event_frame(
        "response.output_item.added",
        json!({
            "output_index": output,
            "item": {
                "type": "function_call",
                "id": item_id,
                "call_id": call_id,
                "name": name,
                "arguments": "",
            },
        }),
    )
}

fn delta_frame(item_id: &str, output: u64, delta: &str) -> NativeFrame {
    event_frame(
        "response.function_call_arguments.delta",
        json!({"item_id": item_id, "output_index": output, "delta": delta}),
    )
}

fn done_frame(item_id: &str, output: u64, arguments: &str) -> NativeFrame {
    event_frame(
        "response.function_call_arguments.done",
        json!({"item_id": item_id, "output_index": output, "arguments": arguments}),
    )
}

fn call_item(item_id: &str, call_id: &str, name: &str, arguments: &str) -> Value {
    json!({
        "type": "function_call",
        "id": item_id,
        "call_id": call_id,
        "name": name,
        "arguments": arguments,
    })
}

fn item_done_frame(
    item_id: &str,
    output: u64,
    call_id: &str,
    name: &str,
    arguments: &str,
) -> NativeFrame {
    event_frame(
        "response.output_item.done",
        json!({
            "output_index": output,
            "item": call_item(item_id, call_id, name, arguments),
        }),
    )
}

fn accept_ok(
    state: &mut NativeArguments,
    frame: NativeFrame,
    pending: &mut PendingEvents,
    policy: &NativeOutputPolicy,
) {
    state.accept(frame, pending, policy).expect("event accepted");
}

fn delta_text(frames: &[NativeFrame], item_id: &str) -> String {
    let mut out = String::new();
    for frame in frames {
        if frame.event_type() == "response.function_call_arguments.delta"
            && frame.value()["item_id"] == item_id
        {
            out.push_str(frame.value()["delta"].as_str().expect("delta string"));
        }
    }
    out
}

#[test]
fn codex_arguments_wait_for_complete_json() {
    let plain = policy(false, None, SecretScrubber::default(), RehydrationMap::new());
    let mut state = NativeArguments::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);

    accept_ok(&mut state, added_frame("fc_a", 0, "call_a", "lookup"), &mut pending, &plain);
    let frames = pending.drain_ready();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].value()["item"]["arguments"], "");

    let full = r#"{"query":"caf\u00e9","limit":2}"#;
    accept_ok(&mut state, delta_frame("fc_a", 0, r#"{"query":"caf"#), &mut pending, &plain);
    assert!(pending.drain_ready().is_empty(), "no argument bytes before completion");
    accept_ok(&mut state, delta_frame("fc_a", 0, r#"\u00e9","limit":2}"#), &mut pending, &plain);
    assert!(pending.drain_ready().is_empty(), "incomplete JSON stays buffered");

    state
        .accept(done_frame("fc_a", 0, full), &mut pending, &plain)
        .expect("done accepted");
    let frames = pending.drain_ready();
    assert_eq!(frames.len(), 3, "two deltas and one done release");
    let approved = delta_text(&frames, "fc_a");
    let parsed: Value = serde_json::from_str(&approved).expect("approved JSON");
    assert_eq!(parsed, json!({"query": "café", "limit": 2}));
    assert_eq!(frames[2].value()["arguments"], approved);
    assert!(!approved.contains("__PKV_"));
}

#[test]
fn codex_arguments_parallel_calls_do_not_mix() {
    let plain = policy(false, None, SecretScrubber::default(), RehydrationMap::new());
    let mut state = NativeArguments::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);

    state
        .accept(added_frame("fc_a", 0, "call_a", "alpha"), &mut pending, &plain)
        .expect("alpha added");
    state
        .accept(added_frame("fc_b", 1, "call_b", "beta"), &mut pending, &plain)
        .expect("beta added");
    pending.drain_ready();

    state
        .accept(delta_frame("fc_b", 1, r#"{"b":"t"#), &mut pending, &plain)
        .expect("beta delta");
    state
        .accept(delta_frame("fc_a", 0, r#"{"a":"o"#), &mut pending, &plain)
        .expect("alpha delta");
    state
        .accept(delta_frame("fc_a", 0, r#"ne"}"#), &mut pending, &plain)
        .expect("alpha tail");
    state
        .accept(delta_frame("fc_b", 1, r#"wo"}"#), &mut pending, &plain)
        .expect("beta tail");
    assert!(pending.drain_ready().is_empty());

    state
        .accept(done_frame("fc_a", 0, r#"{"a":"one"}"#), &mut pending, &plain)
        .expect("alpha done");
    state
        .accept(done_frame("fc_b", 1, r#"{"b":"two"}"#), &mut pending, &plain)
        .expect("beta done");
    let frames = pending.drain_ready();
    let alpha: Value = serde_json::from_str(&delta_text(&frames, "fc_a")).expect("alpha JSON");
    let beta: Value = serde_json::from_str(&delta_text(&frames, "fc_b")).expect("beta JSON");
    assert_eq!(alpha, json!({"a": "one"}));
    assert_eq!(beta, json!({"b": "two"}));
}

#[test]
fn codex_arguments_restore_only_string_values() {
    let (map, token) = token_map("acme-corp");
    let scrubber = SecretScrubber::new(["corp-secret"]);
    let plain = policy(false, None, scrubber, map);
    let mut state = NativeArguments::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    let raw = format!(
        r#"{{"note":"corp-secret {token} end","nested":{{"ok":true,"n":1.5,"list":[1,"{token}",false]}},"{token}":"keep-key"}}"#
    );
    accept_ok(&mut state, added_frame("fc_r", 0, "call_r", "read"), &mut pending, &plain);
    pending.drain_ready();
    accept_ok(&mut state, delta_frame("fc_r", 0, &raw), &mut pending, &plain);
    accept_ok(&mut state, done_frame("fc_r", 0, &raw), &mut pending, &plain);
    let frames = pending.drain_ready();
    let approved = delta_text(&frames, "fc_r");
    let parsed: Value = serde_json::from_str(&approved).expect("approved JSON");
    assert_eq!(parsed["note"], "[REDACTED] acme-corp end");
    assert_eq!(parsed["nested"]["ok"], true);
    assert_eq!(parsed["nested"]["n"], 1.5);
    assert_eq!(parsed["nested"]["list"], json!([1, "acme-corp", false]));
    assert_eq!(parsed.get(token.as_str()), Some(&json!("keep-key")));
    assert!(parsed.get("acme-corp").is_none(), "object keys are not restored");
    assert_eq!(frames.last().unwrap().value()["arguments"].as_str(), Some(approved.as_str()));
    assert!(!approved.contains("corp-secret"));
    state.finish().expect("complete call approved");
}

#[test]
fn codex_arguments_rewrite_every_representation() {
    let (map, token) = token_map("acme-corp");
    let scrubber = SecretScrubber::new(["corp-secret"]);
    let plain = policy(false, None, scrubber, map.clone());
    let mut state = NativeArguments::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);

    let raw_a = format!(
        r#"{{"q":"caf\u00e9 corp-secret {token}","arr":[1,2,3],"nested":{{"ok":true,"n":1.5}},"{token}":"literal"}}"#
    );
    let split = raw_a.find(r"\u00e9").expect("escape index") + 1;
    let (a1, a2) = raw_a.split_at(split);
    let raw_b = format!(
        r#"{{"b":[true,false,null],"s":"{token}","deep":{{"x":[{{"k":7}}]}}}}"#
    );
    let (b1, b2) = raw_b.split_at(raw_b.len() / 2);

    state
        .accept(added_frame("fc_a", 0, "call_a", "alpha"), &mut pending, &plain)
        .expect("alpha added");
    state
        .accept(added_frame("fc_b", 1, "call_b", "beta"), &mut pending, &plain)
        .expect("beta added");
    pending.drain_ready();
    accept_ok(&mut state, delta_frame("fc_a", 0, a1), &mut pending, &plain);
    accept_ok(&mut state, delta_frame("fc_b", 1, b1), &mut pending, &plain);
    accept_ok(&mut state, delta_frame("fc_a", 0, a2), &mut pending, &plain);
    accept_ok(&mut state, delta_frame("fc_b", 1, b2), &mut pending, &plain);
    assert!(pending.drain_ready().is_empty());

    let mut done_a_value = json!({
        "q": format!("café corp-secret {token}"),
        "arr": [1, 2, 3],
        "nested": {"ok": true, "n": 1.5},
    });
    done_a_value[token.as_str()] = json!("literal");
    let done_a = serde_json::to_string(&done_a_value).expect("done serializes");
    accept_ok(&mut state, done_frame("fc_a", 0, &done_a), &mut pending, &plain);
    accept_ok(&mut state, item_done_frame("fc_b", 1, "call_b", "beta", &raw_b), &mut pending, &plain);
    state
        .accept(item_done_frame("fc_a", 0, "call_a", "alpha", &done_a), &mut pending, &plain)
        .expect("alpha item done replay");
    state
        .accept(done_frame("fc_b", 1, &raw_b), &mut pending, &plain)
        .expect("beta done replay");

    let mut completed = json!({
        "type": "response.completed",
        "response": {
            "id": "resp_1",
            "output": [
                call_item("fc_a", "call_a", "alpha", &done_a),
                call_item("fc_b", "call_b", "beta", &raw_b),
            ],
        },
    });
    for (index, item) in completed["response"]["output"]
        .as_array_mut()
        .expect("output array")
        .iter_mut()
        .enumerate()
    {
        state
            .rewrite_item(item, index as u64, &plain, &mut pending)
            .expect("terminal snapshot item");
    }

    let args_c = format!(r#"{{"c":"{token}"}}"#);
    state
        .accept(added_frame("fc_c", 2, "call_c", "gamma"), &mut pending, &plain)
        .expect("gamma added");
    state
        .accept(item_done_frame("fc_c", 2, "call_c", "gamma", &args_c), &mut pending, &plain)
        .expect("gamma item done without deltas");
    let mut item_d = call_item("fc_d", "call_d", "delta", r#"{"d":[1,2]}"#);
    state.rewrite_item(&mut item_d, 3, &plain, &mut pending).expect("terminal-only call");

    let frames = pending.drain_ready();
    let approved_a = delta_text(&frames, "fc_a");
    let approved_b = delta_text(&frames, "fc_b");
    assert_eq!(approved_a, frames.iter().find(|frame| {
        frame.event_type() == "response.function_call_arguments.done"
            && frame.value()["item_id"] == "fc_a"
    }).unwrap().value()["arguments"].as_str().unwrap());
    assert_eq!(approved_b, frames.iter().find(|frame| {
        frame.event_type() == "response.function_call_arguments.done"
            && frame.value()["item_id"] == "fc_b"
    }).unwrap().value()["arguments"].as_str().unwrap());
    let expected: [(&str, Option<&str>); 3] =
        [("fc_a", Some(approved_a.as_str())), ("fc_b", Some(approved_b.as_str())), ("fc_c", None)];
    for (item_id, expected) in expected {
        let item_done = frames.iter().find(|frame| {
            frame.event_type() == "response.output_item.done"
                && frame.value()["item"]["id"] == item_id
        });
        if let Some(frame) = item_done {
            let arguments = frame.value()["item"]["arguments"].as_str().unwrap();
            if let Some(expected) = expected {
                assert_eq!(arguments, expected, "item done matches approved {item_id}");
            } else {
                assert_eq!(serde_json::from_str::<Value>(arguments).unwrap(), json!({"c": "acme-corp"}));
            }
        }
    }
    assert_eq!(completed["response"]["output"][0]["arguments"], approved_a);
    assert_eq!(completed["response"]["output"][1]["arguments"], approved_b);
    assert_eq!(item_d["arguments"], r#"{"d":[1,2]}"#);
    let parsed_a: Value = serde_json::from_str(&approved_a).unwrap();
    assert_eq!(parsed_a["q"], "café [REDACTED] acme-corp");
    assert_eq!(parsed_a[token.as_str()], "literal");
    assert_eq!(serde_json::from_str::<Value>(&approved_b).unwrap()["s"], "acme-corp");
    assert!(!approved_a.contains("corp-secret"));
    state.finish().expect("all calls approved");
    assert!(state.observations().restoration.restored >= 3);
}

#[test]
fn codex_arguments_reject_conflicts_and_overflow() {
    let plain = policy(false, None, SecretScrubber::default(), RehydrationMap::new());

    let mut state = NativeArguments::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    state
        .accept(added_frame("fc_m", 0, "call_m", "tool"), &mut pending, &plain)
        .expect("added");
    pending.drain_ready();
    state
        .accept(delta_frame("fc_m", 0, r#"{"a":"#), &mut pending, &plain)
        .expect("partial delta");
    let failure = state
        .accept(done_frame("fc_m", 0, r#"{"a":"#), &mut pending, &plain)
        .expect_err("malformed arguments fail");
    assert_eq!(failure.kind(), NativeStreamFailureKind::InvalidFrame);
    assert!(pending.drain_ready().is_empty(), "malformed fragments never release");
    assert!(pending.slot_count() >= 2);
    assert_eq!(state.finish().expect_err("unfinished").kind(), NativeStreamFailureKind::InvalidFrame);

    let mut state = NativeArguments::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    state
        .accept(added_frame("fc_n", 0, "call_n", "tool"), &mut pending, &plain)
        .expect("added");
    pending.drain_ready();
    let failure = state
        .accept(done_frame("fc_n", 0, "{not json"), &mut pending, &plain)
        .expect_err("malformed complete arguments fail");
    assert_eq!(failure.kind(), NativeStreamFailureKind::InvalidFrame);
    let failure = state
        .accept(delta_frame("missing", 9, "x"), &mut pending, &plain)
        .expect_err("unknown call fails");
    assert_eq!(failure.kind(), NativeStreamFailureKind::InvalidFrame);

    let mut state = NativeArguments::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    state
        .accept(added_frame("fc_a", 0, "call_a", "tool"), &mut pending, &plain)
        .expect("added");
    for frame in [
        added_frame("fc_a", 1, "call_b", "tool"),
        added_frame("fc_b", 0, "call_b", "tool"),
        added_frame("fc_c", 2, "call_a", "tool"),
    ] {
        let failure = state.accept(frame, &mut pending, &plain).expect_err("identity reuse");
        assert_eq!(failure.kind(), NativeStreamFailureKind::InvalidFrame);
    }
    state
        .accept(added_frame("fc_c", 2, "call_c", "tool"), &mut pending, &plain)
        .expect("new identity");
    let failure = state
        .accept(
            item_done_frame("fc_c", 2, "other", "tool", r#"{"x":1}"#),
            &mut pending,
            &plain,
        )
        .expect_err("binding mismatch");
    assert_eq!(failure.kind(), NativeStreamFailureKind::InvalidFrame);

    let mut state = NativeArguments::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    state
        .accept(added_frame("fc_x", 0, "call_x", "tool"), &mut pending, &plain)
        .expect("added");
    pending.drain_ready();
    state
        .accept(delta_frame("fc_x", 0, r#"{"a":"one"}"#), &mut pending, &plain)
        .expect("delta");
    let failure = state
        .accept(done_frame("fc_x", 0, r#"{"a":"two"}"#), &mut pending, &plain)
        .expect_err("changed later arguments fail");
    assert_eq!(failure.kind(), NativeStreamFailureKind::InvalidFrame);
    assert!(pending.drain_ready().is_empty());

    let mut state = NativeArguments::new(64 * 1024);
    let mut item = call_item("fc_y", "call_y", "tool", r#"{"a":"one"}"#);
    let mut pending = PendingEvents::new(64 * 1024);
    state.rewrite_item(&mut item, 0, &plain, &mut pending).expect("item args approved");
    let failure = state
        .accept(delta_frame("fc_y", 0, "x"), &mut pending, &plain)
        .expect_err("delta after approval fails");
    assert_eq!(failure.kind(), NativeStreamFailureKind::InvalidFrame);
    let mut changed = item.clone();
    changed["arguments"] = json!(r#"{"a":"two"}"#);
    let failure = state.rewrite_item(&mut changed, 0, &plain, &mut pending).expect_err("changed snapshot fails");
    assert_eq!(failure.kind(), NativeStreamFailureKind::InvalidFrame);
    assert_eq!(changed["arguments"], r#"{"a":"two"}"#, "changed snapshot is not repaired");
    let mut malformed = item.clone();
    malformed["arguments"] = json!("{bad");
    let failure = state.rewrite_item(&mut malformed, 0, &plain, &mut pending).expect_err("malformed snapshot fails");
    assert_eq!(failure.kind(), NativeStreamFailureKind::InvalidFrame);
    assert_eq!(malformed["arguments"], "{bad");
    let failure = state
        .accept(done_frame("fc_y", 0, r#"{"a":"two"}"#), &mut pending, &plain)
        .expect_err("changed done fails");
    assert_eq!(failure.kind(), NativeStreamFailureKind::InvalidFrame);

    let block_policy = policy(
        true,
        Some(rule_engine(
            vec![custom_rule("custom.block", "BLOCK-ME", PolicyAction::Block, None)],
            None,
        )),
        SecretScrubber::default(),
        RehydrationMap::new(),
    );
    let mut state = NativeArguments::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    state
        .accept(added_frame("fc_b", 0, "call_b", "tool"), &mut pending, &block_policy)
        .expect("added");
    pending.drain_ready();
    state
        .accept(delta_frame("fc_b", 0, r#"{"v":"safe BLOCK-"#), &mut pending, &block_policy)
        .expect("delta one");
    state
        .accept(delta_frame("fc_b", 0, r#"ME value"}"#), &mut pending, &block_policy)
        .expect("delta two");
    assert!(pending.drain_ready().is_empty());
    let failure = state
        .accept(done_frame("fc_b", 0, r#"{"v":"safe BLOCK-ME value"}"#), &mut pending, &block_policy)
        .expect_err("blocked arguments fail");
    assert_eq!(failure.kind(), NativeStreamFailureKind::PolicyBlocked);
    assert_eq!(failure.observations().final_action, PolicyAction::Block);
    assert!(failure.observations().rule_hits_total >= 1);
    assert!(pending.drain_ready().is_empty(), "blocked arguments never release");

    let mut state = NativeArguments::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    state
        .accept(added_frame("fc_u", 0, "call_u", "tool"), &mut pending, &plain)
        .expect("added");
    pending.drain_ready();
    state
        .accept(delta_frame("fc_u", 0, r#"{"u":1"#), &mut pending, &plain)
        .expect("partial delta");
    assert!(pending.drain_ready().is_empty());
    let mut item = call_item("fc_u", "call_u", "tool", r#"{"u":1}"#);
    let failure = state.rewrite_item(&mut item, 0, &plain, &mut pending).expect_err("buffered fragments");
    assert_eq!(failure.kind(), NativeStreamFailureKind::InvalidFrame);
    assert_eq!(item["arguments"], r#"{"u":1}"#);
    assert_eq!(state.finish().expect_err("unfinished").kind(), NativeStreamFailureKind::InvalidFrame);
    drop(state);
    drop(pending);

    let mut state = NativeArguments::new(24);
    let mut pending = PendingEvents::new(1024);
    state
        .accept(added_frame("fc_o", 0, "c1", "t"), &mut pending, &plain)
        .expect("added");
    let failure = state
        .accept(delta_frame("fc_o", 0, &"x".repeat(40)), &mut pending, &plain)
        .expect_err("per-call overflow");
    assert_eq!(failure.kind(), NativeStreamFailureKind::InputLimit);

    let mut state = NativeArguments::new(50);
    let mut pending = PendingEvents::new(4096);
    state
        .accept(added_frame("fc_1", 0, "c1", "t"), &mut pending, &plain)
        .expect("added one");
    pending.drain_ready();
    state
        .accept(added_frame("fc_2", 1, "c2", "t"), &mut pending, &plain)
        .expect("added two");
    pending.drain_ready();
    state
        .accept(delta_frame("fc_1", 0, &"x".repeat(30)), &mut pending, &plain)
        .expect("first call delta");
    let failure = state
        .accept(delta_frame("fc_2", 1, &"y".repeat(30)), &mut pending, &plain)
        .expect_err("aggregate overflow");
    assert_eq!(failure.kind(), NativeStreamFailureKind::InputLimit);

    let mut state = NativeArguments::new(1024);
    let mut pending = PendingEvents::new(16);
    let failure = state
        .accept(added_frame("fc_p", 0, "call_p", "tool"), &mut pending, &plain)
        .expect_err("pending overflow");
    assert_eq!(failure.kind(), NativeStreamFailureKind::InputLimit);

    let mut state = NativeArguments::new(1024 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    for index in 0..128u64 {
        let item_id = format!("fc_{index}");
        let call_id = format!("call_{index}");
        state
            .accept(added_frame(&item_id, index, &call_id, "t"), &mut pending, &plain)
            .expect("call within cap");
        pending.drain_ready();
    }
    let failure = state
        .accept(added_frame("fc_over", 128, "call_over", "t"), &mut pending, &plain)
        .expect_err("call count overflow");
    assert_eq!(failure.kind(), NativeStreamFailureKind::InputLimit);
}
mod budget;
