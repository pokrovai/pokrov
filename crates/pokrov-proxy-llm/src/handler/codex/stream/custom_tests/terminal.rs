//! Custom tool call item-repeat, terminal and shape tests.

use super::super::driver_tests::stream_with_limit;
use super::*;

fn added_with_call(
    sequence: u64,
    index: u64,
    item_id: &str,
    call_id: &str,
    name: &str,
    input: &str,
) -> bytes::Bytes {
    event_frame(
        "response.output_item.added",
        json!({
            "sequence_number": sequence,
            "output_index": index,
            "item": {
                "id": item_id,
                "type": "custom_tool_call",
                "call_id": call_id,
                "name": name,
                "input": input,
                "status": "in_progress"
            }
        }),
    )
}

fn incomplete(sequence: u64, output: Value) -> bytes::Bytes {
    event_frame(
        "response.incomplete",
        json!({
            "sequence_number": sequence,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"},
                "output": output
            }
        }),
    )
}

#[tokio::test]
async fn codex_custom_added_non_empty_input_is_first_representation() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let raw = "const r = 1;";
    let chunks = vec![
        created(1),
        custom_added(2, 0, "ctc_1", raw),
        custom_done(3, 0, "ctc_1", raw),
        custom_item_done(4, 0, "ctc_1", "call_custom", "exec", raw),
        completed(
            5,
            json!([custom_item("ctc_1", "call_custom", "exec", raw)]),
        ),
    ];
    let (stream, receiver) = stream_for(chunks, gate, policy(true), &metrics);
    let events = delivered_events(&collect_body(stream).await);
    assert_eq!(events[1]["item"]["input"], raw);
    assert_eq!(events[2]["input"], raw);
    assert_eq!(events[3]["item"]["input"], raw);
    assert_eq!(events[4]["response"]["output"][0]["input"], raw);
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("complete"));

    let delta_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let delta_gate = SourceGate::new();
    let delta_chunks = vec![
        created(1),
        custom_added(2, 0, "ctc_1", raw),
        custom_delta(3, 0, "ctc_1", "more"),
    ];
    let (delta_stream, delta_receiver) =
        stream_for(delta_chunks, delta_gate, policy(false), &delta_metrics);
    let delta_events = delivered_events(&collect_body(delta_stream).await);
    assert_eq!(delta_events.last().unwrap()["type"], "response.failed");
    let (_, outcome) = single_event(delta_receiver);
    assert_eq!(outcome, Some("invalid_frame"));

    let conflict_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let conflict_gate = SourceGate::new();
    let conflict_chunks = vec![
        created(1),
        custom_added(2, 0, "ctc_1", raw),
        custom_done(3, 0, "ctc_1", "const r = 2;"),
    ];
    let (conflict_stream, conflict_receiver) = stream_for(
        conflict_chunks,
        conflict_gate,
        policy(false),
        &conflict_metrics,
    );
    let conflict_events = delivered_events(&collect_body(conflict_stream).await);
    assert_eq!(conflict_events.last().unwrap()["type"], "response.failed");
    let (_, outcome) = single_event(conflict_receiver);
    assert_eq!(outcome, Some("invalid_frame"));
}

#[tokio::test]
async fn codex_custom_unsuccessful_terminal_discards_unfinished_input() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let chunks = vec![
        created(1),
        custom_added(2, 0, "ctc_1", ""),
        custom_delta(3, 0, "ctc_1", "partial"),
        incomplete(4, json!([custom_item("ctc_1", "call_custom", "exec", "partial")])),
    ];
    let (stream, receiver) = stream_for(chunks, gate, policy(true), &metrics);
    let events = delivered_events(&collect_body(stream).await);
    let types = event_types(&events);
    assert_eq!(
        types,
        vec![
            "response.created",
            "response.output_item.added",
            "response.custom_tool_call_input.delta",
            "response.incomplete",
        ]
    );
    assert_eq!(events[2]["delta"], "partial");
    assert!(events[3]["response"]["output"][0].get("input").is_none());
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("provider_incomplete"));

    let (map, token) = token_map("acme-corp");
    let scrubber = SecretScrubber::new(["corp-secret"]);
    let raw = format!("const q = \"corp-secret {token}\";");
    let approved = expected_text(&scrubber, &map, &raw);
    let completed_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let completed_gate = SourceGate::new();
    let completed_chunks = vec![
        created(1),
        custom_added(2, 0, "ctc_1", ""),
        custom_delta(3, 0, "ctc_1", &raw),
        custom_done(4, 0, "ctc_1", &raw),
        incomplete(
            5,
            json!([custom_item("ctc_1", "call_custom", "exec", &raw)]),
        ),
    ];
    let output_policy = custom_policy(
        true,
        Some(rule_engine(Vec::new(), None)),
        scrubber,
        map,
    );
    let (completed_stream, completed_receiver) =
        stream_for(completed_chunks, completed_gate, output_policy, &completed_metrics);
    let body =
        String::from_utf8(collect_body(completed_stream).await).expect("stream is utf-8");
    let events = delivered_events(body.as_bytes());
    assert_eq!(events.last().unwrap()["type"], "response.incomplete");
    assert_eq!(events.last().unwrap()["response"]["output"][0]["input"], approved);
    assert!(!body.contains("corp-secret"));
    assert!(!body.contains("__PKV_"));
    let (_, outcome) = single_event(completed_receiver);
    assert_eq!(outcome, Some("provider_incomplete"));

    let conflict_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let conflict_gate = SourceGate::new();
    let conflict_chunks = vec![
        created(1),
        custom_added(2, 0, "ctc_1", ""),
        custom_delta(3, 0, "ctc_1", "const r = 1;"),
        custom_done(4, 0, "ctc_1", "const r = 1;"),
        incomplete(
            5,
            json!([custom_item("ctc_1", "call_custom", "exec", "const r = 2;")]),
        ),
    ];
    let (conflict_stream, conflict_receiver) = stream_for(
        conflict_chunks,
        conflict_gate,
        policy(true),
        &conflict_metrics,
    );
    let conflict_events = delivered_events(&collect_body(conflict_stream).await);
    assert!(conflict_events
        .iter()
        .all(|event| event["type"] != "response.incomplete"));
    assert_eq!(conflict_events.last().unwrap()["type"], "response.failed");
    let (_, outcome) = single_event(conflict_receiver);
    assert_eq!(outcome, Some("invalid_frame"));
}

#[tokio::test]
async fn codex_custom_unknown_shapes_fail_closed() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let chunks = vec![
        created(1),
        event_frame(
            "response.unknown_tool_item.delta",
            json!({"item_id": "ctc_9", "output_index": 0, "delta": "sentinel"}),
        ),
    ];
    let (stream, receiver) = stream_for(chunks, gate, policy(false), &metrics);
    let body = String::from_utf8(collect_body(stream).await).expect("stream is utf-8");
    let events = delivered_events(body.as_bytes());
    assert_eq!(events.last().unwrap()["type"], "response.failed");
    assert_eq!(events.last().unwrap()["response"]["error"]["code"], "upstream_error");
    assert!(!body.contains("sentinel"));
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("invalid_frame"));

    let shape_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let shape_gate = SourceGate::new();
    let shape_chunks = vec![
        created(1),
        event_frame(
            "response.output_item.added",
            json!({
                "sequence_number": 2,
                "output_index": 0,
                "item": {
                    "id": "ctc_bad",
                    "type": "custom_tool_call",
                    "call_id": "call_bad",
                    "name": "exec",
                    "input": 42
                }
            }),
        ),
    ];
    let (shape_stream, shape_receiver) =
        stream_for(shape_chunks, shape_gate, policy(true), &shape_metrics);
    let shape_events = delivered_events(&collect_body(shape_stream).await);
    assert_eq!(shape_events.last().unwrap()["type"], "response.failed");
    let (_, outcome) = single_event(shape_receiver);
    assert_eq!(outcome, Some("invalid_frame"));

    let binding_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let binding_gate = SourceGate::new();
    let binding_chunks = vec![
        created(1),
        custom_added(2, 0, "ctc_1", ""),
        custom_delta(3, 0, "ctc_1", "const r = 1;"),
        custom_done(4, 0, "ctc_1", "const r = 1;"),
        custom_item_done(5, 0, "ctc_1", "call_other", "exec", "const r = 1;"),
    ];
    let (binding_stream, binding_receiver) = stream_for(
        binding_chunks,
        binding_gate,
        policy(false),
        &binding_metrics,
    );
    let binding_events = delivered_events(&collect_body(binding_stream).await);
    assert_eq!(binding_events.last().unwrap()["type"], "response.failed");
    assert!(binding_events
        .iter()
        .all(|event| event["type"] != "response.output_item.done"));
    let (_, outcome) = single_event(binding_receiver);
    assert_eq!(outcome, Some("invalid_frame"));
}

#[tokio::test]
async fn codex_custom_completes_after_many_completed_text_fields() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let mut chunks = vec![created(1)];
    for index in 0..128u64 {
        chunks.push(event_frame(
            "response.output_text.done",
            json!({
                "sequence_number": index + 2,
                "item_id": format!("msg_{index}"),
                "output_index": index,
                "content_index": 0,
                "text": "x"
            }),
        ));
    }
    chunks.push(custom_added(130, 128, "ctc_1", ""));
    chunks.push(custom_delta(131, 128, "ctc_1", "const r = 1;"));
    chunks.push(custom_done(132, 128, "ctc_1", "const r = 1;"));
    chunks.push(completed(133, json!([])));
    let (stream, receiver) = stream_for(chunks, gate, policy(true), &metrics);
    let events = delivered_events(&collect_body(stream).await);
    assert_eq!(events.last().unwrap()["type"], "response.completed");
    assert_eq!(events.last().unwrap()["response"]["status"], "completed");
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("complete"));
}

#[tokio::test]
async fn codex_custom_completion_bound_fails_closed() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let mut chunks = vec![created(1)];
    for index in 0..129u64 {
        chunks.push(event_frame(
            "response.custom_tool_call_input.done",
            json!({
                "sequence_number": index + 2,
                "item_id": format!("ctc_{index}"),
                "output_index": index,
                "input": "x"
            }),
        ));
    }
    let (stream, receiver) = stream_for(chunks, gate, policy(false), &metrics);
    let events = delivered_events(&collect_body(stream).await);
    let last = events.last().expect("failure terminal");
    assert_eq!(last["type"], "response.failed");
    assert_eq!(last["response"]["error"]["code"], "upstream_error");
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("input_limit"));
}

#[tokio::test]
async fn codex_custom_reused_call_id_is_invalid_frame() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let chunks = vec![
        created(1),
        added_with_call(2, 0, "ctc_a", "call_shared", "exec", ""),
        added_with_call(3, 1, "ctc_b", "call_shared", "exec", ""),
    ];
    let (stream, receiver) = stream_for(chunks, gate, policy(false), &metrics);
    let events = delivered_events(&collect_body(stream).await);
    let last = events.last().expect("failure terminal");
    assert_eq!(last["type"], "response.failed");
    assert_eq!(last["response"]["error"]["code"], "upstream_error");
    assert!(events.iter().all(|event| {
        !(event["type"] == "response.output_item.added"
            && event["item"]["id"] == "ctc_b")
    }));
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("invalid_frame"));
}

#[tokio::test]
async fn codex_custom_binding_capacity_is_input_limit() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let mut chunks = vec![created(1)];
    for index in 0..257u64 {
        chunks.push(added_with_call(
            index + 2,
            index,
            &format!("i{index}"),
            &format!("c{index}"),
            "e",
            "",
        ));
    }
    let (stream, receiver) =
        stream_with_limit(chunks, gate, policy(false), &metrics, 1_048_576);
    let events = delivered_events(&collect_body(stream).await);
    let last = events.last().expect("failure terminal");
    assert_eq!(last["type"], "response.failed");
    assert_eq!(last["response"]["error"]["code"], "upstream_error");
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("input_limit"));
}

#[tokio::test]
async fn codex_custom_failed_terminal_keeps_completed_and_discards_unfinished() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let raw = "const r = 1;";
    let chunks = vec![
        created(1),
        custom_added(2, 0, "ctc_1", ""),
        custom_delta(3, 0, "ctc_1", raw),
        custom_done(4, 0, "ctc_1", raw),
        event_frame(
            "response.failed",
            json!({
                "sequence_number": 5,
                "response": {
                    "id": "resp_stream_1",
                    "object": "response",
                    "status": "failed",
                    "error": {"code": "server_error", "message": "provider-failed-sentinel"},
                    "output": [custom_item("ctc_1", "call_custom", "exec", raw)]
                }
            }),
        ),
    ];
    let (stream, receiver) = stream_for(chunks, gate, policy(true), &metrics);
    let body = String::from_utf8(collect_body(stream).await).expect("stream is utf-8");
    let events = delivered_events(body.as_bytes());
    let last = events.last().expect("provider failed terminal");
    assert_eq!(last["type"], "response.failed");
    assert_eq!(last["response"]["status"], "failed");
    assert_eq!(last["response"]["output"][0]["input"], raw);
    assert!(!body.contains("provider-failed-sentinel"));
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("provider_failed"));

    let unfinished_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let unfinished_gate = SourceGate::new();
    let chunks = vec![
        created(1),
        custom_added(2, 0, "ctc_1", ""),
        custom_delta(3, 0, "ctc_1", "partial"),
        event_frame(
            "response.failed",
            json!({
                "sequence_number": 4,
                "response": {
                    "id": "resp_stream_1",
                    "object": "response",
                    "status": "failed",
                    "output": [custom_item("ctc_1", "call_custom", "exec", "partial")]
                }
            }),
        ),
    ];
    let (stream, receiver) =
        stream_for(chunks, unfinished_gate, policy(true), &unfinished_metrics);
    let events = delivered_events(&collect_body(stream).await);
    let last = events.last().expect("provider failed terminal");
    assert_eq!(last["type"], "response.failed");
    assert_eq!(last["response"]["status"], "failed");
    assert!(last["response"]["output"][0].get("input").is_none());
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("provider_failed"));
}

#[tokio::test]
async fn codex_custom_item_done_first_representation_restores_token() {
    let (map, token) = token_map("acme-corp");
    let scrubber = SecretScrubber::new(["corp-secret"]);
    let raw = format!("const q = \"corp-secret {token}\";");
    let approved = expected_text(&scrubber, &map, &raw);
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let chunks = vec![
        created(1),
        custom_item_done(2, 0, "ctc_1", "call_custom", "exec", &raw),
        completed(3, json!([custom_item("ctc_1", "call_custom", "exec", &raw)])),
    ];
    let output_policy = custom_policy(false, None, scrubber, map);
    let (stream, receiver) = stream_for(chunks, gate, output_policy, &metrics);
    let body = String::from_utf8(collect_body(stream).await).expect("stream is utf-8");
    let events = delivered_events(body.as_bytes());
    assert_eq!(events[1]["item"]["input"], approved);
    assert_eq!(events[2]["response"]["output"][0]["input"], approved);
    assert!(!body.contains("corp-secret"));
    assert!(!body.contains("__PKV_"));
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("complete"));
}
