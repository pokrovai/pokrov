//! Tests for scrub, policy and restoration of non-assembled frame members.

use std::sync::Arc;

use bytes::Bytes;
use pokrov_core::{
    rehydrate::RehydrationMap,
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
    NativeArguments, NativeFrame, NativeStreamFailure, NativeStreamFailureKind, NativeTextState,
    PendingEvents,
};

fn policy(
    enabled: bool,
    engine: Option<SanitizationEngine>,
    scrubber: SecretScrubber,
) -> NativeOutputPolicy {
    NativeOutputPolicy {
        evaluator: Arc::new(engine.unwrap_or_else(|| rule_engine(Vec::new(), None))),
        request_id: "req-remainder".to_string(),
        profile_id: "strict".to_string(),
        enabled,
        scrubber,
        rehydration: RehydrationMap::new(),
    }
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

fn accept_text(
    state: &mut NativeTextState,
    frame: NativeFrame,
    pending: &mut PendingEvents,
    policy: &NativeOutputPolicy,
) -> Result<(), NativeStreamFailure> {
    let frame_source_bytes = frame.source_bytes();
    state.accept(frame, frame_source_bytes, pending, policy)
}

fn added_function_call(name: &str) -> NativeFrame {
    event_frame(
        "response.output_item.added",
        json!({
            "output_index": 0,
            "item": {
                "id": "fc_1",
                "type": "function_call",
                "call_id": "call_1",
                "name": name,
                "arguments": ""
            }
        }),
    )
}

#[test]
fn codex_remainder_rejects_credential_in_item_name() {
    let scrubber = SecretScrubber::new(["credential-secret-91f2"]);
    let plain = policy(false, None, scrubber);
    let mut state = NativeArguments::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    let failure = state
        .accept(
            added_function_call("tool credential-secret-91f2"),
            &mut pending,
            &plain,
        )
        .expect_err("credential corruption of a protocol identity must fail closed");
    assert_eq!(failure.kind(), NativeStreamFailureKind::ProviderFailed);
    assert!(pending.drain_ready().is_empty(), "no frame may release");
}

#[test]
fn codex_remainder_maps_policy_structural_conflict_to_policy_blocked() {
    let engine = rule_engine(
        vec![custom_rule(
            "custom.rename",
            "lookup",
            PolicyAction::Replace,
            Some("renamed"),
        )],
        None,
    );
    let rewriting = policy(true, Some(engine), SecretScrubber::default());
    let mut state = NativeArguments::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    let failure = state
        .accept(added_function_call("lookup"), &mut pending, &rewriting)
        .expect_err("policy corruption of a protocol identity must fail closed");
    assert_eq!(failure.kind(), NativeStreamFailureKind::PolicyBlocked);
    assert!(pending.drain_ready().is_empty(), "no frame may release");
}

#[test]
fn codex_remainder_blocks_side_field_on_empty_argument_item_added() {
    let engine = rule_engine(
        vec![custom_rule(
            "custom.block",
            "BLOCK-ME",
            PolicyAction::Block,
            None,
        )],
        None,
    );
    let blocking = policy(true, Some(engine), SecretScrubber::default());
    let mut state = NativeArguments::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    let failure = state
        .accept(added_function_call("tool BLOCK-ME"), &mut pending, &blocking)
        .expect_err("policy-blocked item name must fail");
    assert_eq!(failure.kind(), NativeStreamFailureKind::PolicyBlocked);
    assert!(pending.drain_ready().is_empty());
}

#[test]
fn codex_remainder_drops_logprobs_before_emission() {
    let plain = policy(false, None, SecretScrubber::default());
    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    let delta = event_frame(
        "response.output_text.delta",
        json!({
            "item_id": "msg_1",
            "output_index": 0,
            "content_index": 0,
            "delta": "safe",
            "logprobs": [{
                "token": "safe",
                "bytes": [115, 101, 99, 114, 101, 116],
                "logprob": -0.1
            }]
        }),
    );
    accept_text(&mut state, delta, &mut pending, &plain).expect("delta is accepted");
    let done = event_frame(
        "response.output_text.done",
        json!({
            "item_id": "msg_1",
            "output_index": 0,
            "content_index": 0,
            "text": "safe",
            "logprobs": [{"token": "safe", "bytes": [115, 101, 99, 114, 101, 116]}]
        }),
    );
    accept_text(&mut state, done, &mut pending, &plain).expect("done is accepted");
    let frames = pending.drain_ready();
    assert_eq!(frames.len(), 2);
    for frame in &frames {
        let encoded = frame.encode(64 * 1024).expect("frame encodes");
        let text = String::from_utf8(encoded.to_vec()).expect("frame is utf-8");
        assert!(!text.contains("\"logprobs\""), "logprobs leaked: {text}");
        assert!(!text.contains("\"bytes\""), "logprobs bytes leaked: {text}");
    }
    assert_eq!(frames[0].value()["delta"], "safe");
    assert_eq!(frames[1].value()["text"], "safe");
}

#[test]
fn codex_remainder_drops_logprobs_before_scrub_renames_key() {
    let scrubber = SecretScrubber::new(["logp"]);
    let plain = policy(false, None, scrubber);
    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    let delta = event_frame(
        "response.output_text.delta",
        json!({
            "item_id": "msg_1",
            "output_index": 0,
            "content_index": 0,
            "delta": "safe",
            "logprobs": [{"token": "safe", "bytes": [108, 111, 103, 112]}]
        }),
    );
    accept_text(&mut state, delta, &mut pending, &plain).expect("delta is accepted");
    let frames = pending.drain_ready();
    assert_eq!(frames.len(), 1);
    let encoded = frames[0].encode(64 * 1024).expect("frame encodes");
    let text = String::from_utf8(encoded.to_vec()).expect("frame is utf-8");
    assert!(!text.contains("logprobs"), "logprobs leaked: {text}");
    assert!(!text.contains("bytes"), "logprobs bytes leaked: {text}");
    assert!(!text.contains("[REDACTED]obs"), "renamed logprobs leaked: {text}");
}

#[test]
fn codex_output_preserves_metadata_logprobs_and_removes_protocol_logprobs() {
    let plain = policy(false, None, SecretScrubber::default());
    let snapshot = json!({
        "id": "resp_1",
        "object": "response",
        "status": "completed",
        "metadata": {
            "logprobs": {"keep": [1, 2, 3]},
            "nested": {"logprobs": "keep-nested"}
        },
        "logprobs": [{"token": "top", "bytes": [1, 2]}],
        "output": [{
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "logprobs": [{"token": "item", "bytes": [3]}],
            "content": [{
                "type": "output_text",
                "text": "safe",
                "logprobs": [{"token": "content", "bytes": [4]}]
            }]
        }]
    });
    let approved = plain.process_value(snapshot, Some(64 * 1024)).expect("snapshot is approved");
    assert!(approved.value.get("logprobs").is_none());
    assert!(approved.value["output"][0].get("logprobs").is_none());
    assert_eq!(approved.value["metadata"]["logprobs"], json!({"keep": [1, 2, 3]}));
    assert_eq!(approved.value["metadata"]["nested"]["logprobs"], "keep-nested");
    assert!(approved.value["output"][0]["content"][0].get("logprobs").is_none());

    let event = json!({
        "type": "response.output_item.added",
        "item": {
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "logprobs": [{"token": "item", "bytes": [5]}],
            "content": [{
                "type": "output_text",
                "text": "safe",
                "logprobs": [{"token": "part", "bytes": [7]}]
            }]
        },
        "response": {
            "id": "resp_1",
            "logprobs": [{"token": "snapshot", "bytes": [6]}],
            "metadata": {"logprobs": "keep"}
        }
    });
    let approved = plain.process_value(event, Some(64 * 1024)).expect("event is approved");
    assert!(approved.value["item"].get("logprobs").is_none());
    assert!(approved.value["item"]["content"][0].get("logprobs").is_none());
    assert!(approved.value["response"].get("logprobs").is_none());
    assert_eq!(approved.value["response"]["metadata"]["logprobs"], "keep");

    let part_event = json!({
        "type": "response.content_part.added",
        "item_id": "msg_1",
        "output_index": 0,
        "content_index": 0,
        "part": {
            "type": "output_text",
            "text": "safe",
            "logprobs": [{"token": "part", "bytes": [8]}]
        }
    });
    let approved = plain
        .process_value(part_event, Some(64 * 1024))
        .expect("part event is approved");
    assert!(approved.value["part"].get("logprobs").is_none());
    assert_eq!(approved.value["part"]["text"], "safe");
}

#[test]
fn codex_remainder_preserves_logprobs_inside_tool_arguments() {
    let plain = policy(false, None, SecretScrubber::default());
    let mut state = NativeArguments::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    state
        .accept(added_function_call("lookup"), &mut pending, &plain)
        .expect("item added is accepted");
    let done = event_frame(
        "response.function_call_arguments.done",
        json!({
            "item_id": "fc_1",
            "output_index": 0,
            "arguments": "{\"logprobs\":[1,2],\"query\":\"safe\"}"
        }),
    );
    state
        .accept(done, &mut pending, &plain)
        .expect("arguments done is accepted");
    let frames = pending.drain_ready();
    assert_eq!(frames.len(), 2);
    let arguments = frames[1].value()["arguments"]
        .as_str()
        .expect("arguments string");
    assert!(arguments.contains("\"logprobs\""), "tool argument lost: {arguments}");
    assert!(frames[1].value().get("logprobs").is_none());
}

#[test]
fn codex_remainder_blocks_side_field_on_text_delta() {
    let engine = rule_engine(
        vec![custom_rule(
            "custom.block",
            "BLOCK-ME",
            PolicyAction::Block,
            None,
        )],
        None,
    );
    let blocking = policy(true, Some(engine), SecretScrubber::default());
    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    let delta = event_frame(
        "response.output_text.delta",
        json!({
            "item_id": "msg_1",
            "output_index": 0,
            "content_index": 0,
            "delta": "safe",
            "provider_extra": "BLOCK-ME"
        }),
    );
    let failure = accept_text(&mut state, delta, &mut pending, &blocking)
        .expect_err("blocked side field must fail at the delta frame");
    assert_eq!(failure.kind(), NativeStreamFailureKind::PolicyBlocked);
    assert!(pending.drain_ready().is_empty(), "no frame may release");
}
