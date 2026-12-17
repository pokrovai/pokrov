//! Terminal snapshot consistency and fresh-field policy tests.

use pokrov_core::rehydrate::TokenDeriver;

use super::*;

#[tokio::test]
async fn codex_stream_rechecks_terminal_response() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let delta = event_frame(
        "response.output_text.delta",
        json!({"sequence_number": 2, "item_id": "msg_1", "output_index": 0,
               "content_index": 0, "delta": "safe"}),
    );
    let done = event_frame(
        "response.output_text.done",
        json!({"sequence_number": 3, "item_id": "msg_1", "output_index": 0,
               "content_index": 0, "text": "safe"}),
    );
    let completed = event_frame(
        "response.completed",
        json!({
            "sequence_number": 4,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "completed",
                "output": [{
                    "id": "msg_1", "type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": "block-me"}]
                }]
            }
        }),
    );
    let gate = SourceGate::new();
    let (stream, receiver) = stream_for(
        vec![created(1), delta, done, completed],
        Arc::clone(&gate),
        blocking_policy(),
        &metrics,
    );
    let text = String::from_utf8(collect_body(stream).await).expect("stream is utf-8");
    assert!(!text.contains("block-me"), "hostile terminal leaked: {text}");
    let events = delivered_events(text.as_bytes());
    let types: Vec<&str> = events.iter().filter_map(|value| value["type"].as_str()).collect();
    assert_eq!(
        types,
        vec![
            "response.created",
            "response.output_text.delta",
            "response.output_text.done",
            "response.failed"
        ]
    );
    assert_eq!(events[3]["response"]["error"]["code"], "upstream_error");
    assert_eq!(
        events[3]["response"]["error"]["message"],
        "upstream stream failed"
    );
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("invalid_frame"));
}

#[tokio::test]
async fn codex_stream_terminal_fresh_field_blocks() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let completed = event_frame(
        "response.completed",
        json!({
            "sequence_number": 2,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "completed",
                "output": [{
                    "id": "msg_fresh", "type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": "block-me"}]
                }]
            }
        }),
    );
    let gate = SourceGate::new();
    let (stream, receiver) = stream_for(
        vec![created(1), completed],
        Arc::clone(&gate),
        blocking_policy(),
        &metrics,
    );
    let text = String::from_utf8(collect_body(stream).await).expect("stream is utf-8");
    assert!(!text.contains("block-me"), "blocked fresh terminal leaked: {text}");
    let events = delivered_events(text.as_bytes());
    let types: Vec<&str> = events.iter().filter_map(|value| value["type"].as_str()).collect();
    assert_eq!(types, vec!["response.created", "response.failed"]);
    assert_eq!(events[1]["response"]["error"]["code"], "policy_blocked");
    assert_eq!(
        events[1]["response"]["error"]["message"],
        "Stream output blocked by policy."
    );
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("policy_blocked"));
}

#[tokio::test]
async fn codex_stream_terminal_rejects_rebound_item_index() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let delta = event_frame(
        "response.output_text.delta",
        json!({"sequence_number": 2, "item_id": "msg_a", "output_index": 0,
               "content_index": 0, "delta": "safe"}),
    );
    let completed = event_frame(
        "response.completed",
        json!({
            "sequence_number": 3,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "completed",
                "output": [
                    {"id": "msg_placeholder", "type": "message", "role": "assistant",
                     "content": []},
                    {"id": "msg_a", "type": "message", "role": "assistant",
                     "content": [{"type": "output_text", "text": "safe"}]}
                ]
            }
        }),
    );
    let gate = SourceGate::new();
    let (stream, receiver) = stream_for(
        vec![created(1), delta, completed],
        Arc::clone(&gate),
        policy(false),
        &metrics,
    );
    let events = delivered_events(&collect_body(stream).await);
    let types: Vec<&str> = events.iter().filter_map(|value| value["type"].as_str()).collect();
    assert_eq!(
        types,
        vec![
            "response.created",
            "response.output_text.delta",
            "response.failed"
        ]
    );
    assert_eq!(events[2]["response"]["error"]["code"], "upstream_error");
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("invalid_frame"));
}

#[tokio::test]
async fn codex_stream_terminal_rejects_replaced_item_id() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let delta = event_frame(
        "response.output_text.delta",
        json!({"sequence_number": 2, "item_id": "msg_a", "output_index": 0,
               "content_index": 0, "delta": "safe"}),
    );
    let completed = event_frame(
        "response.completed",
        json!({
            "sequence_number": 3,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "completed",
                "output": [{
                    "id": "msg_b", "type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": "safe"}]
                }]
            }
        }),
    );
    let gate = SourceGate::new();
    let (stream, receiver) = stream_for(
        vec![created(1), delta, completed],
        Arc::clone(&gate),
        policy(false),
        &metrics,
    );
    let events = delivered_events(&collect_body(stream).await);
    let types: Vec<&str> = events.iter().filter_map(|value| value["type"].as_str()).collect();
    assert_eq!(
        types,
        vec![
            "response.created",
            "response.output_text.delta",
            "response.failed"
        ]
    );
    assert_eq!(events[2]["response"]["error"]["code"], "upstream_error");
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("invalid_frame"));
}

#[tokio::test]
async fn codex_stream_policy_transformed_repeats_match_released_delta() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let transform_policy = NativeOutputPolicy {
        evaluator: Arc::new(rule_engine(
            vec![custom_rule(
                "custom.expand",
                "alpha",
                PolicyAction::Replace,
                Some("beta alpha"),
            )],
            None,
        )),
        request_id: "req-codex-stream".to_string(),
        profile_id: "strict".to_string(),
        enabled: true,
        scrubber: SecretScrubber::default(),
        rehydration: RehydrationMap::new(),
    };
    let delta = event_frame(
        "response.output_text.delta",
        json!({"sequence_number": 2, "item_id": "msg_a", "output_index": 0,
               "content_index": 0, "delta": "alpha"}),
    );
    let item_done = event_frame(
        "response.output_item.done",
        json!({
            "sequence_number": 3, "output_index": 0,
            "item": {
                "id": "msg_a", "type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "alpha"}]
            }
        }),
    );
    let completed = event_frame(
        "response.completed",
        json!({
            "sequence_number": 4,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "completed",
                "output": [{
                    "id": "msg_a", "type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": "alpha"}]
                }]
            }
        }),
    );
    let gate = SourceGate::new();
    let (stream, receiver) = stream_for(
        vec![created(1), delta, item_done, completed],
        Arc::clone(&gate),
        transform_policy,
        &metrics,
    );
    let events = delivered_events(&collect_body(stream).await);
    assert_eq!(events.len(), 4);
    let released = events[1]["delta"].as_str().expect("released delta");
    assert_eq!(released, "beta alpha");
    assert_eq!(
        events[2]["item"]["content"][0]["text"].as_str(),
        Some(released)
    );
    assert_eq!(
        events[3]["response"]["output"][0]["content"][0]["text"].as_str(),
        Some(released)
    );
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("complete"));
}

#[tokio::test]
async fn codex_stream_terminal_conflict_with_held_tail_is_invalid_frame() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let deriver = TokenDeriver::new(b"codex-terminal-snapshot-key");
    let mut map = RehydrationMap::new();
    let token = map.token_for(&deriver, "acme-corp");
    let prefix = token[..8].to_string();
    let held_policy = NativeOutputPolicy {
        evaluator: Arc::new(rule_engine(
            vec![custom_rule(
                "custom.block",
                "BLOCK_ME_",
                PolicyAction::Block,
                None,
            )],
            None,
        )),
        request_id: "req-codex-stream".to_string(),
        profile_id: "strict".to_string(),
        enabled: true,
        scrubber: SecretScrubber::new([token]),
        rehydration: map,
    };
    let delta = event_frame(
        "response.output_text.delta",
        json!({"sequence_number": 2, "item_id": "msg_a", "output_index": 0,
               "content_index": 0, "delta": format!("BLOCK_ME_ {prefix}")}),
    );
    let completed = event_frame(
        "response.completed",
        json!({
            "sequence_number": 3,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "completed",
                "output": [{
                    "id": "msg_a", "type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": "provider-snapshot"}]
                }]
            }
        }),
    );
    let gate = SourceGate::new();
    let (stream, receiver) = stream_for(
        vec![created(1), delta, completed],
        Arc::clone(&gate),
        held_policy,
        &metrics,
    );
    let events = delivered_events(&collect_body(stream).await);
    let types: Vec<&str> = events.iter().filter_map(|value| value["type"].as_str()).collect();
    assert_eq!(types, vec!["response.created", "response.failed"]);
    assert_eq!(events[1]["response"]["error"]["code"], "upstream_error");
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("invalid_frame"));
}
