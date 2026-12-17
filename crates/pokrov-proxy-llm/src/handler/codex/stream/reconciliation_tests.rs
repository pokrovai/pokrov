//! Terminal reconciliation tests for buffered argument fragments.

use std::sync::{atomic::Ordering, Arc};

use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};

use futures_util::StreamExt;
use pokrov_core::rehydrate::{RehydrationMap, TokenDeriver};

use crate::{
    handler::codex::{
        test_support::{allow_engine, single_event},
        NativeOutputPolicy,
    },
    redaction::SecretScrubber,
};

use super::driver_tests::{
    collect_body, created, delivered_events, event_frame, policy, stream_for, SourceGate,
};

fn call_added(sequence: u64, item_id: &str, call_id: &str) -> bytes::Bytes {
    event_frame(
        "response.output_item.added",
        json!({
            "sequence_number": sequence,
            "output_index": 0,
            "item": {
                "id": item_id,
                "type": "function_call",
                "call_id": call_id,
                "name": "lookup",
                "arguments": ""
            }
        }),
    )
}

fn call_delta(sequence: u64, item_id: &str, delta: &str) -> bytes::Bytes {
    event_frame(
        "response.function_call_arguments.delta",
        json!({
            "sequence_number": sequence,
            "item_id": item_id,
            "output_index": 0,
            "delta": delta
        }),
    )
}

fn call_item(item_id: &str, call_id: &str, arguments: &str) -> Value {
    json!({
        "id": item_id,
        "type": "function_call",
        "call_id": call_id,
        "name": "lookup",
        "arguments": arguments
    })
}

#[tokio::test]
async fn codex_stream_marker_echo_overflow_is_controlled_limit() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let deriver = TokenDeriver::new(b"codex-stream-budget-key");
    let mut map = RehydrationMap::new();
    let fragment = "A".repeat(1024);
    let token = map.token_for(&deriver, &fragment);
    let echoed = token.repeat(100);
    let budget_policy = NativeOutputPolicy {
        evaluator: Arc::new(allow_engine()),
        request_id: "req-budget".to_string(),
        profile_id: "strict".to_string(),
        enabled: false,
        scrubber: SecretScrubber::default(),
        rehydration: map,
    };
    let chunks = vec![
        created(1),
        event_frame(
            "response.output_item.added",
            json!({
                "sequence_number": 2, "output_index": 0,
                "item": {"id": "msg_1", "type": "message", "role": "assistant", "content": []}
            }),
        ),
        event_frame(
            "response.output_text.done",
            json!({
                "sequence_number": 3, "item_id": "msg_1", "output_index": 0,
                "content_index": 0, "text": echoed
            }),
        ),
    ];
    let (stream, receiver) = stream_for(chunks, Arc::clone(&gate), budget_policy, &metrics);
    let text = String::from_utf8(collect_body(stream).await).expect("stream is utf-8");
    assert!(!text.contains(&"A".repeat(100)), "restored content must not escape");
    let events = delivered_events(text.as_bytes());
    let types: Vec<&str> = events.iter().filter_map(|event| event["type"].as_str()).collect();
    assert_eq!(
        types,
        vec![
            "response.created",
            "response.output_item.added",
            "response.failed",
        ]
    );
    assert_eq!(events[2]["response"]["error"]["code"], "upstream_error");
    assert_eq!(events[2]["response"]["error"]["message"], "upstream stream failed");
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("input_limit"));
}

#[tokio::test]
async fn codex_stream_part_done_matches_released_deltas() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let chunks = vec![
        created(1),
        event_frame(
            "response.output_item.added",
            json!({
                "sequence_number": 2, "output_index": 0,
                "item": {"id": "msg_1", "type": "message", "role": "assistant", "content": []}
            }),
        ),
        event_frame(
            "response.output_text.delta",
            json!({"sequence_number": 3, "item_id": "msg_1", "output_index": 0,
                   "content_index": 0, "delta": "hello "}),
        ),
        event_frame(
            "response.output_text.delta",
            json!({"sequence_number": 4, "item_id": "msg_1", "output_index": 0,
                   "content_index": 0, "delta": "world"}),
        ),
        event_frame(
            "response.content_part.done",
            json!({
                "sequence_number": 5, "item_id": "msg_1", "output_index": 0,
                "content_index": 0,
                "part": {"type": "output_text", "text": "hello world"}
            }),
        ),
    ];
    let (mut stream, receiver) = stream_for(chunks, Arc::clone(&gate), policy(true), &metrics);
    let expected_types = [
        "response.created",
        "response.output_item.added",
        "response.output_text.delta",
        "response.output_text.delta",
        "response.content_part.done",
    ];
    let mut events = Vec::new();
    for (index, expected) in expected_types.iter().enumerate() {
        let item = tokio::time::timeout(std::time::Duration::from_secs(1), stream.next())
            .await
            .expect("approved frame arrives while the source is open")
            .expect("stream yields the approved frame")
            .expect("driver yields bytes");
        let yielded = delivered_events(&item);
        assert_eq!(yielded.len(), 1, "one source frame yields one event");
        assert_eq!(yielded[0]["type"], *expected);
        assert_eq!(
            gate.polls.load(Ordering::SeqCst),
            index + 1,
            "frame {index} releases without pulling later source frames"
        );
        events.extend(yielded);
    }
    let released: String = events
        .iter()
        .filter(|event| event["type"] == "response.output_text.delta")
        .filter_map(|event| event["delta"].as_str())
        .collect();
    assert_eq!(released, "hello world");
    assert_eq!(events[4]["part"]["text"], released);
    drop(stream);
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("client_dropped"));
}

#[tokio::test]
async fn codex_stream_completed_snapshot_approves_buffered_arguments() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let arguments = r#"{"city":"Paris"}"#;
    let chunks = vec![
        created(1),
        call_added(2, "fc_1", "call_1"),
        call_delta(3, "fc_1", r#"{"city":"#),
        call_delta(4, "fc_1", r#""Paris"}"#),
        event_frame(
            "response.completed",
            json!({
                "sequence_number": 5,
                "response": {
                    "id": "resp_stream_1", "object": "response", "status": "completed",
                    "output": [call_item("fc_1", "call_1", arguments)]
                }
            }),
        ),
    ];
    let (stream, receiver) = stream_for(chunks, Arc::clone(&gate), policy(true), &metrics);
    let events = delivered_events(&collect_body(stream).await);
    let types: Vec<&str> = events.iter().filter_map(|event| event["type"].as_str()).collect();
    assert_eq!(
        types,
        vec![
            "response.created",
            "response.output_item.added",
            "response.function_call_arguments.delta",
            "response.function_call_arguments.delta",
            "response.completed",
        ]
    );
    let deltas: String = events[2..4]
        .iter()
        .filter_map(|event| event["delta"].as_str())
        .collect();
    assert_eq!(deltas, arguments);
    assert_eq!(events[4]["response"]["output"][0]["arguments"], arguments);
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("complete"));
}

#[tokio::test]
async fn codex_stream_unsuccessful_terminal_preserves_completed_arguments() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let arguments = r#"{"city":"Paris"}"#;
    let completed_done = event_frame(
        "response.function_call_arguments.done",
        json!({
            "sequence_number": 5,
            "item_id": "fc_1",
            "output_index": 0,
            "arguments": arguments
        }),
    );
    let chunks = vec![
        created(1),
        call_added(2, "fc_1", "call_1"),
        call_delta(3, "fc_1", r#"{"city":"#),
        call_delta(4, "fc_1", r#""Paris"}"#),
        completed_done.clone(),
        event_frame(
            "response.incomplete",
            json!({
                "sequence_number": 6,
                "response": {
                    "id": "resp_stream_1", "object": "response", "status": "incomplete",
                    "incomplete_details": {"reason": "max_output_tokens"},
                    "output": [call_item("fc_1", "call_1", arguments)]
                }
            }),
        ),
    ];
    let (stream, receiver) = stream_for(chunks, Arc::clone(&gate), policy(true), &metrics);
    let events = delivered_events(&collect_body(stream).await);
    let last = events.last().expect("incomplete terminal");
    assert_eq!(last["type"], "response.incomplete");
    assert_eq!(last["response"]["output"][0]["arguments"], arguments);
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("provider_incomplete"));

    let conflict_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let conflict_gate = SourceGate::new();
    let chunks = vec![
        created(1),
        call_added(2, "fc_1", "call_1"),
        call_delta(3, "fc_1", r#"{"city":"#),
        call_delta(4, "fc_1", r#""Paris"}"#),
        completed_done,
        event_frame(
            "response.incomplete",
            json!({
                "sequence_number": 6,
                "response": {
                    "id": "resp_stream_1", "object": "response", "status": "incomplete",
                    "output": [call_item("fc_1", "call_1", r#"{"city":"Lyon"}"#)]
                }
            }),
        ),
    ];
    let (conflict_stream, conflict_receiver) = stream_for(
        chunks,
        Arc::clone(&conflict_gate),
        policy(true),
        &conflict_metrics,
    );
    let conflict_events = delivered_events(&collect_body(conflict_stream).await);
    let last = conflict_events.last().expect("failure terminal");
    assert_eq!(last["type"], "response.failed");
    assert!(conflict_events
        .iter()
        .all(|event| event["type"] != "response.incomplete"));
    let (_, conflict_outcome) = single_event(conflict_receiver);
    assert_eq!(conflict_outcome, Some("invalid_frame"));
}

#[tokio::test]
async fn codex_stream_unsuccessful_terminals_discard_unfinished_calls() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let partial = r#"{"query":"par"#;
    let chunks = vec![
        created(1),
        call_added(2, "fc_1", "call_1"),
        call_delta(3, "fc_1", partial),
        event_frame(
            "response.incomplete",
            json!({
                "sequence_number": 4,
                "response": {
                    "id": "resp_stream_1", "object": "response", "status": "incomplete",
                    "incomplete_details": {"reason": "max_output_tokens"},
                    "output": [call_item("fc_1", "call_1", partial)]
                }
            }),
        ),
    ];
    let (stream, receiver) = stream_for(chunks, Arc::clone(&gate), policy(true), &metrics);
    let events = delivered_events(&collect_body(stream).await);
    let types: Vec<&str> = events.iter().filter_map(|event| event["type"].as_str()).collect();
    assert_eq!(
        types,
        vec![
            "response.created",
            "response.output_item.added",
            "response.incomplete",
        ]
    );
    assert_eq!(events[2]["response"]["status"], "incomplete");
    assert!(events[2]["response"]["output"][0].get("arguments").is_none());
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("provider_incomplete"));

    let failed_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let failed_gate = SourceGate::new();
    let failed_chunks = vec![
        created(1),
        call_added(2, "fc_1", "call_1"),
        call_delta(3, "fc_1", partial),
        event_frame(
            "response.failed",
            json!({
                "sequence_number": 4,
                "response": {
                    "id": "resp_stream_1", "object": "response", "status": "failed",
                    "output": [],
                    "error": {
                        "code": "server_error",
                        "message": "provider-failed-sentinel-7c2d"
                    }
                }
            }),
        ),
    ];
    let (failed_stream, failed_receiver) =
        stream_for(failed_chunks, Arc::clone(&failed_gate), policy(true), &failed_metrics);
    let failed_text =
        String::from_utf8(collect_body(failed_stream).await).expect("stream is utf-8");
    assert!(!failed_text.contains("provider-failed-sentinel-7c2d"));
    let failed_events = delivered_events(failed_text.as_bytes());
    let failed_types: Vec<&str> = failed_events
        .iter()
        .filter_map(|event| event["type"].as_str())
        .collect();
    assert_eq!(
        failed_types,
        vec![
            "response.created",
            "response.output_item.added",
            "response.failed",
        ]
    );
    assert_eq!(failed_events[2]["response"]["error"]["code"], "server_error");
    let (_, failed_outcome) = single_event(failed_receiver);
    assert_eq!(failed_outcome, Some("provider_failed"));
}
