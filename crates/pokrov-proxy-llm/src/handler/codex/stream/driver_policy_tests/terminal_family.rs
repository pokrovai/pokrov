//! Regression tests for item identity, family and snapshot edges.

use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::StreamExt;
use pokrov_core::rehydrate::TokenDeriver;

use crate::handler::codex::stream::driver::ItemFamily;
use crate::handler::codex::stream::{NativeFrame, NativeTextState, PendingEvents};
use crate::stream::{SourceFrame, SourceFrameKind};

use super::super::driver_tests::stream_with_limit;
use super::*;

#[tokio::test]
async fn codex_stream_terminal_rejects_replaced_empty_item() {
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
                    "content": []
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
async fn codex_stream_terminal_rejects_replaced_item_without_known_parts() {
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
                    "content": [{"type": "input_image", "image_url": "x"}]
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
async fn codex_stream_reasoning_content_and_summary_repeats_match_deltas() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let reasoning_item = json!({
        "id": "rs_1", "type": "reasoning",
        "summary": [{"type": "summary_text", "text": "sum mary"}],
        "content": [{"type": "reasoning_text", "text": "think more"}]
    });
    let chunks = vec![
        created(1),
        event_frame(
            "response.reasoning_text.delta",
            json!({"sequence_number": 2, "item_id": "rs_1", "output_index": 0,
                   "content_index": 0, "delta": "think "}),
        ),
        event_frame(
            "response.reasoning_text.delta",
            json!({"sequence_number": 3, "item_id": "rs_1", "output_index": 0,
                   "content_index": 0, "delta": "more"}),
        ),
        event_frame(
            "response.reasoning_summary_text.delta",
            json!({"sequence_number": 4, "item_id": "rs_1", "output_index": 0,
                   "summary_index": 0, "delta": "sum "}),
        ),
        event_frame(
            "response.reasoning_summary_text.delta",
            json!({"sequence_number": 5, "item_id": "rs_1", "output_index": 0,
                   "summary_index": 0, "delta": "mary"}),
        ),
        event_frame(
            "response.output_item.done",
            json!({"sequence_number": 6, "output_index": 0, "item": reasoning_item.clone()}),
        ),
        event_frame(
            "response.completed",
            json!({
                "sequence_number": 7,
                "response": {
                    "id": "resp_stream_1", "object": "response", "status": "completed",
                    "output": [reasoning_item]
                }
            }),
        ),
    ];
    let gate = SourceGate::new();
    let (stream, receiver) = stream_for(chunks, Arc::clone(&gate), policy(false), &metrics);
    let events = delivered_events(&collect_body(stream).await);
    assert_eq!(events.len(), 7);
    let released_content: String = events
        .iter()
        .filter(|event| event["type"] == "response.reasoning_text.delta")
        .filter_map(|event| event["delta"].as_str())
        .collect();
    let released_summary: String = events
        .iter()
        .filter(|event| event["type"] == "response.reasoning_summary_text.delta")
        .filter_map(|event| event["delta"].as_str())
        .collect();
    assert_eq!(released_content, "think more");
    assert_eq!(released_summary, "sum mary");
    assert_eq!(events[5]["type"], "response.output_item.done");
    assert_eq!(
        events[5]["item"]["content"][0]["text"],
        released_content.as_str()
    );
    assert_eq!(
        events[5]["item"]["summary"][0]["text"],
        released_summary.as_str()
    );
    assert_eq!(events[6]["type"], "response.completed");
    assert_eq!(
        events[6]["response"]["output"][0]["content"][0]["text"],
        released_content.as_str()
    );
    assert_eq!(
        events[6]["response"]["output"][0]["summary"][0]["text"],
        released_summary.as_str()
    );
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("complete"));
}

#[tokio::test]
async fn codex_stream_terminal_rejects_conflicting_content_part_kind() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let delta = event_frame(
        "response.output_text.delta",
        json!({"sequence_number": 2, "item_id": "msg_1", "output_index": 0,
               "content_index": 0, "delta": "safe"}),
    );
    let completed = event_frame(
        "response.completed",
        json!({
            "sequence_number": 3,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "completed",
                "output": [{
                    "id": "msg_1", "type": "message", "role": "assistant",
                    "content": [{"type": "refusal", "refusal": "safe"}]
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
async fn codex_stream_snapshot_releases_held_token_prefix_tail() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let deriver = TokenDeriver::new(b"codex-terminal-snapshot-key");
    let mut map = RehydrationMap::new();
    let token = map.token_for(&deriver, "acme-corp");
    let prefix = token[..8].to_string();
    let raw = format!("start {prefix}");
    let held_policy = NativeOutputPolicy {
        evaluator: Arc::new(allow_engine()),
        request_id: "req-codex-stream".to_string(),
        profile_id: "strict".to_string(),
        enabled: false,
        scrubber: SecretScrubber::default(),
        rehydration: map,
    };
    let item = json!({
        "id": "msg_1", "type": "message", "role": "assistant",
        "content": [{"type": "output_text", "text": raw}]
    });
    let chunks = vec![
        created(1),
        event_frame(
            "response.output_text.delta",
            json!({"sequence_number": 2, "item_id": "msg_1", "output_index": 0,
                   "content_index": 0, "delta": "start "}),
        ),
        event_frame(
            "response.output_text.delta",
            json!({"sequence_number": 3, "item_id": "msg_1", "output_index": 0,
                   "content_index": 0, "delta": prefix.clone()}),
        ),
        event_frame(
            "response.output_item.done",
            json!({"sequence_number": 4, "output_index": 0, "item": item.clone()}),
        ),
        event_frame(
            "response.completed",
            json!({
                "sequence_number": 5,
                "response": {
                    "id": "resp_stream_1", "object": "response", "status": "completed",
                    "output": [item]
                }
            }),
        ),
    ];
    let gate = SourceGate::new();
    let (stream, receiver) = stream_for(chunks, Arc::clone(&gate), held_policy, &metrics);
    let events = delivered_events(&collect_body(stream).await);
    let delivered: String = events
        .iter()
        .filter(|event| event["type"] == "response.output_text.delta")
        .filter_map(|event| event["delta"].as_str())
        .collect();
    assert_eq!(delivered, raw);
    let item_done = events
        .iter()
        .find(|event| event["type"] == "response.output_item.done")
        .expect("item done event");
    assert_eq!(
        item_done["item"]["content"][0]["text"].as_str(),
        Some(delivered.as_str())
    );
    let completed = events.last().expect("completed event");
    assert_eq!(completed["type"], "response.completed");
    assert_eq!(
        completed["response"]["output"][0]["content"][0]["text"].as_str(),
        Some(delivered.as_str())
    );
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("complete"));
}

#[tokio::test]
async fn codex_stream_repeated_same_id_item_done_family_lookup_is_bounded() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let mut chunks = vec![created(1)];
    for offset in 0..128u64 {
        let id = format!("a{offset:03}");
        let call_id = format!("call_{offset}");
        let output_index = offset + 1;
        chunks.push(event_frame(
            "response.output_item.added",
            json!({"output_index": output_index, "item": {
                "id": id.as_str(), "type": "custom_tool_call",
                "call_id": call_id.as_str(), "name": "exec", "input": ""
            }}),
        ));
        chunks.push(event_frame(
            "response.custom_tool_call_input.done",
            json!({"item_id": id.as_str(), "output_index": output_index, "input": "z"}),
        ));
        chunks.push(event_frame(
            "response.output_item.done",
            json!({"output_index": output_index, "item": {
                "id": id.as_str(), "type": "custom_tool_call",
                "call_id": call_id.as_str(), "name": "exec", "input": "z"
            }}),
        ));
    }
    for offset in 128..255u64 {
        let id = format!("a{offset:03}");
        let output_index = offset + 1;
        chunks.push(event_frame(
            "response.output_text.done",
            json!({"item_id": id.as_str(), "output_index": output_index,
                   "content_index": 0, "text": "x"}),
        ));
        chunks.push(event_frame(
            "response.output_item.done",
            json!({"output_index": output_index, "item": {
                "id": id.as_str(), "type": "message", "role": "assistant", "content": []
            }}),
        ));
    }
    chunks.push(event_frame(
        "response.output_text.done",
        json!({"item_id": "a000", "output_index": 1, "content_index": 0, "text": "x"}),
    ));
    for offset in 0..128u64 {
        chunks.push(event_frame(
            "response.output_text.delta",
            json!({"item_id": format!("a{offset:03}"), "output_index": offset + 1,
                   "content_index": 1, "delta": "y"}),
        ));
    }
    let repeated: Bytes = Bytes::from_static(
        b"data: {\"type\":\"response.output_item.done\",\"output_index\":0,\
\"item\":{\"id\":\"z\",\"type\":\"function_call\",\"call_id\":\"c\",\"name\":\"f\",\
\"arguments\":\"{}\"}}\n\n",
    );
    let repeats = 8usize;
    chunks.extend(std::iter::repeat_n(repeated, repeats));
    chunks.push(event_frame(
        "response.completed",
        json!({"response": {
            "id": "resp_stream_1", "object": "response", "status": "completed", "output": []
        }}),
    ));
    let gate = SourceGate::new();
    let (mut stream, receiver) = stream_with_limit(
        chunks,
        Arc::clone(&gate),
        policy(false),
        &metrics,
        16 * 1024 * 1024,
    );
    let mut last = Bytes::new();
    while let Some(chunk) = stream.next().await {
        last = chunk.expect("driver yields ordinary Ok bytes");
    }
    let (_, outcome) = single_event(receiver);
    assert_eq!(
        outcome,
        Some("complete"),
        "rendered tail: {}",
        String::from_utf8_lossy(&last)
    );
    assert!(
        std::str::from_utf8(&last)
            .expect("rendered stream is utf-8")
            .contains("response.completed")
    );

    let parse = |bytes: Bytes| {
        NativeFrame::parse(SourceFrame {
            bytes,
            start: 0,
            kind: SourceFrameKind::Complete,
            continuation: Bytes::new(),
        })
        .expect("parses")
        .expect("application frame")
    };
    let policy = policy(false);
    let limit = 16 * 1024 * 1024;
    let mut state = NativeTextState::new(limit);
    let mut pending = PendingEvents::new(limit);
    for offset in 0..255u64 {
        let id = format!("a{offset:03}");
        state
            .bind_item_identity(&id, offset + 1, ItemFamily::Text)
            .expect("preloads a family marker");
    }
    for offset in 0..128u64 {
        let id = format!("a{offset:03}");
        let call_id = format!("call_{offset}");
        let output_index = offset + 1;
        let added = parse(event_frame(
            "response.output_item.added",
            json!({"output_index": output_index, "item": {
                "id": id.as_str(), "type": "custom_tool_call",
                "call_id": call_id.as_str(), "name": "exec", "input": ""
            }}),
        ));
        state
            .accept_custom_item_added(added, &mut pending, &policy)
            .expect("preloads a custom binding");
        let _ = pending.drain_ready();
        let custom_done = parse(event_frame(
            "response.custom_tool_call_input.done",
            json!({"item_id": id.as_str(), "output_index": output_index, "input": "z"}),
        ));
        let source_bytes = custom_done.source_bytes();
        state
            .accept(custom_done, source_bytes, &mut pending, &policy)
            .expect("preloads a custom completion");
        let _ = pending.drain_ready();
        let text_done = parse(event_frame(
            "response.output_text.done",
            json!({"item_id": id.as_str(), "output_index": output_index,
                   "content_index": 0, "text": "x"}),
        ));
        let source_bytes = text_done.source_bytes();
        state
            .accept(text_done, source_bytes, &mut pending, &policy)
            .expect("preloads a completed text field");
        let _ = pending.drain_ready();
        let text_delta = parse(event_frame(
            "response.output_text.delta",
            json!({"item_id": id.as_str(), "output_index": output_index,
                   "content_index": 1, "delta": "y"}),
        ));
        let source_bytes = text_delta.source_bytes();
        state
            .accept(text_delta, source_bytes, &mut pending, &policy)
            .expect("preloads an open text field");
        let _ = pending.drain_ready();
    }
    // The previous linear implementation scanned ~896 keys per repeated
    // binding (markers, completed fields and custom maps); 300k bindings is
    // ~2.7e8 debug comparisons, well over 10 s, while ordered lookups stay
    // under a second. The bound is generous for slower debug runners.
    let repeats = 300_000usize;
    let started = Instant::now();
    for _ in 0..repeats {
        state
            .bind_item_identity("z", 0, ItemFamily::Text)
            .expect("repeated item binding succeeds");
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "repeated same-id item bindings took {elapsed:?}"
    );
}
