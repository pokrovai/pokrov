//! Native custom tool call stream tests.

use std::sync::Arc;

use pokrov_core::{
    rehydrate::{rehydrate_text, RehydrationMap, TokenDeriver},
    types::PolicyAction,
    SanitizationEngine,
};
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};

use crate::{
    handler::codex::{
        test_support::{custom_rule, rule_engine, single_event},
        NativeOutputPolicy,
    },
    redaction::SecretScrubber,
};

use super::driver_tests::{
    collect_body, created, delivered_events, event_frame, policy, stream_for, SourceGate,
};

fn custom_policy(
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
    let deriver = TokenDeriver::new(b"codex-custom-key");
    let mut map = RehydrationMap::new();
    let token = map.token_for(&deriver, fragment);
    (map, token)
}

fn expected_text(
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

fn custom_item(item_id: &str, call_id: &str, name: &str, input: &str) -> Value {
    json!({
        "id": item_id,
        "type": "custom_tool_call",
        "call_id": call_id,
        "name": name,
        "input": input,
        "status": "completed"
    })
}

fn custom_added(sequence: u64, index: u64, item_id: &str, input: &str) -> bytes::Bytes {
    event_frame(
        "response.output_item.added",
        json!({
            "sequence_number": sequence,
            "output_index": index,
            "item": {
                "id": item_id,
                "type": "custom_tool_call",
                "call_id": "call_custom",
                "name": "exec",
                "input": input,
                "status": "in_progress"
            }
        }),
    )
}

fn custom_delta(sequence: u64, index: u64, item_id: &str, delta: &str) -> bytes::Bytes {
    event_frame(
        "response.custom_tool_call_input.delta",
        json!({
            "sequence_number": sequence,
            "item_id": item_id,
            "output_index": index,
            "delta": delta,
            "obfuscation": "opaque-obfuscation"
        }),
    )
}

fn custom_done(sequence: u64, index: u64, item_id: &str, input: &str) -> bytes::Bytes {
    event_frame(
        "response.custom_tool_call_input.done",
        json!({
            "sequence_number": sequence,
            "item_id": item_id,
            "output_index": index,
            "input": input
        }),
    )
}

fn custom_item_done(
    sequence: u64,
    index: u64,
    item_id: &str,
    call_id: &str,
    name: &str,
    input: &str,
) -> bytes::Bytes {
    event_frame(
        "response.output_item.done",
        json!({
            "sequence_number": sequence,
            "output_index": index,
            "item": custom_item(item_id, call_id, name, input)
        }),
    )
}

fn completed(sequence: u64, output: Value) -> bytes::Bytes {
    event_frame(
        "response.completed",
        json!({
            "sequence_number": sequence,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "completed",
                "output": output
            }
        }),
    )
}

fn event_types(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| event["type"].as_str())
        .collect()
}

fn delta_text(events: &[Value], item_id: &str) -> String {
    let mut out = String::new();
    for event in events {
        if event["type"] == "response.custom_tool_call_input.delta"
            && event["item_id"] == item_id
        {
            out.push_str(event["delta"].as_str().expect("delta string"));
        }
    }
    out
}

#[tokio::test]
async fn codex_custom_streams_deltas_and_done_in_order() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let item = custom_item("ctc_1", "call_custom", "exec", "const r = 1;");
    let chunks = vec![
        created(1),
        custom_added(2, 0, "ctc_1", ""),
        custom_delta(3, 0, "ctc_1", "const "),
        custom_delta(4, 0, "ctc_1", "r = 1;"),
        custom_done(5, 0, "ctc_1", "const r = 1;"),
        custom_item_done(6, 0, "ctc_1", "call_custom", "exec", "const r = 1;"),
        completed(7, json!([item])),
    ];
    let (stream, receiver) = stream_for(chunks, gate, policy(false), &metrics);
    let events = delivered_events(&collect_body(stream).await);
    assert_eq!(
        event_types(&events),
        vec![
            "response.created",
            "response.output_item.added",
            "response.custom_tool_call_input.delta",
            "response.custom_tool_call_input.delta",
            "response.custom_tool_call_input.done",
            "response.output_item.done",
            "response.completed",
        ]
    );
    assert_eq!(events[2]["delta"], "const ");
    assert_eq!(events[3]["delta"], "r = 1;");
    assert_eq!(events[2]["obfuscation"], "opaque-obfuscation");
    assert_eq!(events[3]["obfuscation"], "opaque-obfuscation");
    assert_eq!(events[4]["input"], "const r = 1;");
    assert_eq!(events[5]["item"]["input"], "const r = 1;");
    assert_eq!(events[6]["response"]["output"][0]["input"], "const r = 1;");
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("complete"));
}

#[tokio::test]
async fn codex_custom_restores_split_marker_across_representations() {
    for enabled in [false, true] {
        let (map, token) = token_map("acme-corp");
        let scrubber = SecretScrubber::new(["corp-secret"]);
        let raw = format!("const q = \"corp-secret {token}\";");
        let approved = expected_text(&scrubber, &map, &raw);
        let third = raw.len() / 3;
        let (first, rest) = raw.split_at(third);
        let (second, third) = rest.split_at(rest.len() / 2);
        let metrics = Arc::new(RuntimeMetricsRegistry::default());
        let gate = SourceGate::new();
        let item = custom_item("ctc_1", "call_custom", "exec", &raw);
        let chunks = vec![
            created(1),
            custom_added(2, 0, "ctc_1", ""),
            custom_delta(3, 0, "ctc_1", first),
            custom_delta(4, 0, "ctc_1", second),
            custom_delta(5, 0, "ctc_1", third),
            custom_done(6, 0, "ctc_1", &raw),
            custom_item_done(7, 0, "ctc_1", "call_custom", "exec", &raw),
            completed(8, json!([item])),
        ];
        let output_policy = custom_policy(
            enabled,
            Some(rule_engine(Vec::new(), None)),
            scrubber,
            map,
        );
        let (stream, receiver) = stream_for(chunks, gate, output_policy, &metrics);
        let body = String::from_utf8(collect_body(stream).await).expect("stream is utf-8");
        let events = delivered_events(body.as_bytes());
        assert!(!body.contains("corp-secret"), "raw secret leaked: {body}");
        assert!(!body.contains("__PKV_"), "raw marker leaked: {body}");
        assert_eq!(delta_text(&events, "ctc_1"), approved, "enabled={enabled}");
        for event in &events {
            match event["type"].as_str().unwrap_or_default() {
                "response.custom_tool_call_input.delta" => {
                    assert_eq!(event["obfuscation"], "opaque-obfuscation");
                }
                "response.custom_tool_call_input.done" => {
                    assert_eq!(event["input"], approved);
                }
                "response.output_item.done" => {
                    assert_eq!(event["item"]["input"], approved);
                }
                "response.completed" => {
                    assert_eq!(event["response"]["output"][0]["input"], approved);
                }
                _ => {}
            }
        }
        let (_, outcome) = single_event(receiver);
        assert_eq!(outcome, Some("complete"));
    }
}

#[tokio::test]
async fn codex_custom_blocks_within_frame_content_once() {
    let engine = rule_engine(
        vec![custom_rule(
            "custom.block",
            "BLOCK_ME",
            PolicyAction::Block,
            None,
        )],
        None,
    );
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let item = custom_item("ctc_1", "call_custom", "exec", "safe BLOCK_ME");
    let chunks = vec![
        created(1),
        custom_added(2, 0, "ctc_1", ""),
        custom_delta(3, 0, "ctc_1", "safe BL"),
        custom_delta(4, 0, "ctc_1", "OCK_ME"),
        custom_done(5, 0, "ctc_1", "safe BLOCK_ME"),
        custom_item_done(6, 0, "ctc_1", "call_custom", "exec", "safe BLOCK_ME"),
        completed(7, json!([item])),
    ];
    let output_policy = custom_policy(
        true,
        Some(engine.clone()),
        SecretScrubber::default(),
        RehydrationMap::new(),
    );
    let (stream, receiver) = stream_for(chunks, gate, output_policy, &metrics);
    let body = String::from_utf8(collect_body(stream).await).expect("stream is utf-8");
    let events = delivered_events(body.as_bytes());
    assert_eq!(delta_text(&events, "ctc_1"), "safe BLOCK_ME");
    let done = events
        .iter()
        .find(|event| event["type"] == "response.custom_tool_call_input.done")
        .expect("done event");
    assert_eq!(done["input"], "safe BLOCK_ME");
    assert_eq!(events.last().map(|event| event["type"].as_str()), Some(Some("response.completed")));
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("complete"));

    let block_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let block_gate = SourceGate::new();
    let block_chunks = vec![
        created(1),
        custom_added(2, 0, "ctc_1", ""),
        custom_delta(3, 0, "ctc_1", "safe BLOCK_ME"),
        custom_done(4, 0, "ctc_1", "safe BLOCK_ME"),
    ];
    let block_policy = custom_policy(
        true,
        Some(engine),
        SecretScrubber::default(),
        RehydrationMap::new(),
    );
    let (block_stream, block_receiver) =
        stream_for(block_chunks, block_gate, block_policy, &block_metrics);
    let block_body =
        String::from_utf8(collect_body(block_stream).await).expect("stream is utf-8");
    let block_events = delivered_events(block_body.as_bytes());
    assert_eq!(
        event_types(&block_events),
        vec![
            "response.created",
            "response.output_item.added",
            "response.failed",
        ]
    );
    assert_eq!(block_events[2]["response"]["status"], "failed");
    assert_eq!(block_events[2]["response"]["error"]["code"], "policy_blocked");
    assert_eq!(
        block_events[2]["response"]["error"]["message"],
        "Stream output blocked by policy."
    );
    assert_eq!(
        block_events.iter().filter(|event| event["type"] == "response.failed").count(),
        1
    );
    assert!(!block_body.contains("BLOCK_ME"));
    assert!(!block_body.contains("safe"));
    let (_, outcome) = single_event(block_receiver);
    assert_eq!(outcome, Some("policy_blocked"));
}

#[tokio::test]
async fn codex_custom_mismatched_done_fails_closed() {
    for enabled in [false, true] {
        let metrics = Arc::new(RuntimeMetricsRegistry::default());
        let gate = SourceGate::new();
        let chunks = vec![
            created(1),
            custom_added(2, 0, "ctc_1", ""),
            custom_delta(3, 0, "ctc_1", "const r = 1;"),
            custom_done(4, 0, "ctc_1", "const r = 2;"),
            completed(5, json!([])),
        ];
        let output_policy = custom_policy(
            enabled,
            Some(rule_engine(Vec::new(), None)),
            SecretScrubber::default(),
            RehydrationMap::new(),
        );
        let (stream, receiver) = stream_for(chunks, gate, output_policy, &metrics);
        let events = delivered_events(&collect_body(stream).await);
        let last = events.last().expect("failure terminal");
        assert_eq!(last["type"], "response.failed");
        assert_eq!(last["response"]["error"]["code"], "upstream_error");
        assert_eq!(last["response"]["error"]["message"], "upstream stream failed");
        assert!(events
            .iter()
            .all(|event| event["type"] != "response.custom_tool_call_input.done"));
        assert!(events
            .iter()
            .all(|event| event["type"] != "response.completed"));
        let (_, outcome) = single_event(receiver);
        assert_eq!(outcome, Some("invalid_frame"));
    }
}

#[tokio::test]
async fn codex_custom_rewrites_item_and_terminal_repeats() {
    let (map, token) = token_map("acme-corp");
    let scrubber = SecretScrubber::new(["corp-secret"]);
    let raw = format!("const q = \"corp-secret {token}\";");
    let approved = expected_text(&scrubber, &map, &raw);
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let item = custom_item("ctc_1", "call_custom", "exec", &raw);
    let chunks = vec![
        created(1),
        custom_added(2, 0, "ctc_1", ""),
        custom_delta(3, 0, "ctc_1", &raw),
        custom_item_done(4, 0, "ctc_1", "call_custom", "exec", &raw),
        completed(5, json!([item])),
    ];
    let output_policy = custom_policy(
        true,
        Some(rule_engine(Vec::new(), None)),
        scrubber,
        map,
    );
    let (stream, receiver) = stream_for(chunks, gate, output_policy, &metrics);
    let body = String::from_utf8(collect_body(stream).await).expect("stream is utf-8");
    let events = delivered_events(body.as_bytes());
    assert_eq!(delta_text(&events, "ctc_1"), approved);
    assert_eq!(events[3]["item"]["input"], approved);
    assert_eq!(events[4]["response"]["output"][0]["input"], approved);
    assert!(!body.contains("corp-secret"));
    assert!(!body.contains("__PKV_"));
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("complete"));

    let conflict_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let conflict_gate = SourceGate::new();
    let conflict_chunks = vec![
        created(1),
        custom_added(2, 0, "ctc_1", ""),
        custom_delta(3, 0, "ctc_1", "const r = 1;"),
        custom_done(4, 0, "ctc_1", "const r = 1;"),
        custom_item_done(5, 0, "ctc_1", "call_custom", "exec", "const r = 2;"),
        completed(6, json!([])),
    ];
    let (conflict_stream, conflict_receiver) = stream_for(
        conflict_chunks,
        conflict_gate,
        policy(false),
        &conflict_metrics,
    );
    let conflict_body =
        String::from_utf8(collect_body(conflict_stream).await).expect("stream is utf-8");
    let conflict_events = delivered_events(conflict_body.as_bytes());
    assert!(
        conflict_events
            .iter()
            .all(|event| event["type"] != "response.output_item.done"),
        "conflicting item repeat must not release"
    );
    let last = conflict_events.last().expect("failure terminal");
    assert_eq!(last["type"], "response.failed");
    assert_eq!(last["response"]["error"]["code"], "upstream_error");
    let (_, outcome) = single_event(conflict_receiver);
    assert_eq!(outcome, Some("invalid_frame"));

    let terminal_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let terminal_gate = SourceGate::new();
    let terminal_chunks = vec![
        created(1),
        custom_added(2, 0, "ctc_1", ""),
        custom_delta(3, 0, "ctc_1", "const r = 1;"),
        custom_done(4, 0, "ctc_1", "const r = 1;"),
        completed(
            5,
            json!([custom_item("ctc_1", "call_custom", "exec", "const r = 2;")]),
        ),
    ];
    let (terminal_stream, terminal_receiver) = stream_for(
        terminal_chunks,
        terminal_gate,
        policy(false),
        &terminal_metrics,
    );
    let terminal_events = delivered_events(&collect_body(terminal_stream).await);
    assert!(terminal_events
        .iter()
        .all(|event| event["type"] != "response.completed"));
    assert_eq!(terminal_events.last().unwrap()["type"], "response.failed");
    let (_, outcome) = single_event(terminal_receiver);
    assert_eq!(outcome, Some("invalid_frame"));
}

#[tokio::test]
async fn codex_custom_structural_remainder_changes_fail_closed() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let scrubbing = custom_policy(
        false,
        None,
        SecretScrubber::new(["exec"]),
        RehydrationMap::new(),
    );
    let chunks = vec![created(1), custom_added(2, 0, "ctc_1", "")];
    let (stream, receiver) = stream_for(chunks, gate, scrubbing, &metrics);
    let events = delivered_events(&collect_body(stream).await);
    assert_eq!(
        event_types(&events),
        vec!["response.created", "response.failed"]
    );
    assert_eq!(events[1]["response"]["error"]["code"], "upstream_error");
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("provider_failed"));

    let policy_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let policy_gate = SourceGate::new();
    let engine = rule_engine(
        vec![custom_rule(
            "custom.rename",
            "call_custom",
            PolicyAction::Replace,
            Some("renamed"),
        )],
        None,
    );
    let mutating = custom_policy(
        true,
        Some(engine),
        SecretScrubber::default(),
        RehydrationMap::new(),
    );
    let chunks = vec![created(1), custom_added(2, 0, "ctc_1", "")];
    let (stream, receiver) = stream_for(chunks, policy_gate, mutating, &policy_metrics);
    let body = String::from_utf8(collect_body(stream).await).expect("stream is utf-8");
    let events = delivered_events(body.as_bytes());
    assert_eq!(
        event_types(&events),
        vec!["response.created", "response.failed"]
    );
    assert_eq!(events[1]["response"]["error"]["code"], "policy_blocked");
    assert!(!body.contains("renamed"));
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("policy_blocked"));
}

mod terminal;

