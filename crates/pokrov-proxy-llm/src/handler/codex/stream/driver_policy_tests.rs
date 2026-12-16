//! Driver tests for late policy decisions and provider terminal events.

use std::sync::{atomic::Ordering, Arc};

use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::json;

use pokrov_core::{
    rehydrate::RehydrationMap,
    types::PolicyAction,
};

use crate::{
    handler::codex::{
        test_support::{
            allow_engine, assert_single_dispatch, custom_rule, handle_native_stream,
            message_output, native_handler, native_response_body, request_payload, rule_engine,
            single_event, spawn_responding_provider, ResponseScript,
        },
        NativeOutputPolicy,
    },
    redaction::SecretScrubber,
    types::{CodexEndpoint, LLMProxyBody},
};

use super::driver_tests::{
    blocking_policy, collect_body, created, delivered_events, event_frame, policy, stream_for,
    SourceGate,
};

#[tokio::test]
async fn codex_stream_late_block_emits_failed_and_stops() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let block = event_frame(
        "response.content_part.added",
        json!({
            "sequence_number": 2, "item_id": "msg_1", "output_index": 0,
            "content_index": 0, "part": {"type": "output_text", "text": "block-me"}
        }),
    );
    let trailing = event_frame(
        "response.output_text.delta",
        json!({"sequence_number": 3, "item_id": "msg_1", "output_index": 0,
               "content_index": 0, "delta": "trailing-sentinel"}),
    );
    let (stream, receiver) = stream_for(
        vec![created(1), block, trailing],
        Arc::clone(&gate),
        blocking_policy(),
        &metrics,
    );
    let text = String::from_utf8(collect_body(stream).await).expect("stream is utf-8");
    assert!(!text.contains("block-me"), "blocked content leaked: {text}");
    assert!(!text.contains("trailing-sentinel"));
    assert_eq!(gate.polls.load(Ordering::SeqCst), 2, "source polling stops after the failure");
    assert_eq!(gate.drops(), 1);
    let events = delivered_events(text.as_bytes());
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["type"], "response.created");
    assert_eq!(events[1]["type"], "response.failed");
    assert_eq!(events[1]["response"]["id"], "resp_stream_1");
    assert_eq!(events[1]["sequence_number"], 2);
    assert_eq!(events[1]["response"]["error"]["code"], "policy_blocked");
    assert_eq!(
        events[1]["response"]["error"]["message"],
        "Stream output blocked by policy."
    );
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("policy_blocked"));
}

#[tokio::test]
async fn codex_stream_standalone_error_event_is_bounded_failure() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let error_event = event_frame(
        "error",
        json!({
            "sequence_number": 2,
            "code": "server_error",
            "message": "provider-error-sentinel-3f6a",
            "param": "provider-param-sentinel-8b2c"
        }),
    );
    let trailing = event_frame(
        "response.output_text.delta",
        json!({"sequence_number": 3, "item_id": "msg_1", "output_index": 0,
               "content_index": 0, "delta": "trailing-sentinel"}),
    );
    let (stream, receiver) = stream_for(
        vec![created(1), error_event, trailing],
        Arc::clone(&gate),
        policy(false),
        &metrics,
    );
    let text = String::from_utf8(collect_body(stream).await).expect("stream is utf-8");
    assert!(!text.contains("provider-error-sentinel-3f6a"));
    assert!(!text.contains("provider-param-sentinel-8b2c"));
    assert!(!text.contains("trailing-sentinel"));
    let events = delivered_events(text.as_bytes());
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["type"], "response.created");
    assert_eq!(events[1]["type"], "response.failed");
    assert_eq!(events[1]["response"]["status"], "failed");
    assert_eq!(events[1]["response"]["error"]["code"], "upstream_error");
    assert_eq!(events[1]["response"]["error"]["message"], "upstream stream failed");
    assert_eq!(events[1]["response"]["id"], "resp_stream_1");
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("provider_failed"));
}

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
    assert_eq!(events[3]["response"]["error"]["code"], "policy_blocked");
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("policy_blocked"));
}

#[tokio::test]
async fn codex_stream_provider_terminals_are_distinct() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let incomplete = event_frame(
        "response.incomplete",
        json!({
            "sequence_number": 4,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"},
                "output": [{
                    "id": "msg_1", "type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": "fine"}]
                }]
            }
        }),
    );
    let delta = event_frame(
        "response.output_text.delta",
        json!({"sequence_number": 2, "item_id": "msg_1", "output_index": 0,
               "content_index": 0, "delta": "fine"}),
    );
    let done = event_frame(
        "response.output_text.done",
        json!({"sequence_number": 3, "item_id": "msg_1", "output_index": 0,
               "content_index": 0, "text": "fine"}),
    );
    let item_done = event_frame(
        "response.output_item.done",
        json!({
            "sequence_number": 4, "output_index": 0,
            "item": {
                "id": "msg_1", "type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "fine"}]
            }
        }),
    );
    let (stream, receiver) = stream_for(
        vec![created(1), delta, done, item_done, incomplete],
        Arc::clone(&gate),
        policy(false),
        &metrics,
    );
    let events = delivered_events(&collect_body(stream).await);
    let last = events.last().expect("incomplete terminal");
    assert_eq!(last["type"], "response.incomplete");
    assert_eq!(last["response"]["status"], "incomplete");
    assert_eq!(last["response"]["incomplete_details"]["reason"], "max_output_tokens");
    assert!(events.iter().all(|value| value["type"] != "response.failed"));
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("provider_incomplete"));

    let failed_gate = SourceGate::new();
    let sentinel = "provider-sentinel-diagnostic";
    let failed = event_frame(
        "response.failed",
        json!({
            "sequence_number": 2,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "failed",
                "output": [],
                "error": {"code": "server_error", "message": sentinel, "detail": sentinel}
            }
        }),
    );
    let (stream, receiver) = stream_for(
        vec![created(1), failed],
        Arc::clone(&failed_gate),
        policy(false),
        &metrics,
    );
    let text = String::from_utf8(collect_body(stream).await).expect("stream is utf-8");
    assert!(!text.contains(sentinel), "provider diagnostics leaked: {text}");
    let events = delivered_events(text.as_bytes());
    assert_eq!(events.len(), 2);
    assert_eq!(events[1]["type"], "response.failed");
    assert_eq!(events[1]["response"]["status"], "failed");
    assert_eq!(events[1]["response"]["error"]["code"], "server_error");
    assert_eq!(
        events[1]["response"]["error"]["message"],
        "upstream provider reported a failed response"
    );
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("provider_failed"));
}

#[tokio::test]
async fn codex_stream_handler_dispatches_and_validates_upstream() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let created = json!({
        "type": "response.created", "sequence_number": 1,
        "response": {"id": "resp_handler_1", "object": "response", "status": "in_progress", "output": []}
    });
    let completed = json!({
        "type": "response.completed", "sequence_number": 2,
        "response": {"id": "resp_handler_1", "object": "response", "status": "completed", "output": []}
    });
    let sse = format!(
        "event: response.created\ndata: {created}\n\nevent: response.completed\ndata: {completed}\n\n"
    );
    let provider = spawn_responding_provider(move |_| ResponseScript::event_stream(sse));
    let handler = native_handler(&provider.base_url, Some(allow_engine()), false, metrics.clone());
    let mut payload = request_payload("hello native stream");
    payload["stream"] = json!(true);
    let (result, receiver) = handle_native_stream(
        &handler,
        &metrics,
        "req-handler-sse",
        CodexEndpoint::Responses,
        payload.clone(),
        "oauth-stream",
        "acct-stream",
    )
    .await;
    let response = result.expect("native SSE handler returns the live stream");
    assert_eq!(response.status, http::StatusCode::OK);
    let LLMProxyBody::SseStream(stream) = response.body else {
        panic!("native SSE handler must return a stream body");
    };
    let events = delivered_events(&collect_body(stream).await);
    let types: Vec<&str> = events.iter().filter_map(|value| value["type"].as_str()).collect();
    assert_eq!(types, vec!["response.created", "response.completed"]);
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("complete"));
    assert_single_dispatch(&provider, "/responses", "oauth-stream", "acct-stream");

    let invalid = spawn_responding_provider(|_| {
        ResponseScript::json(json!({"error": "provider-body-sentinel"}).to_string())
    });
    let handler = native_handler(&invalid.base_url, Some(allow_engine()), false, metrics.clone());
    let (result, receiver) = handle_native_stream(
        &handler,
        &metrics,
        "req-handler-invalid",
        CodexEndpoint::Responses,
        payload.clone(),
        "oauth-invalid",
        "acct-invalid",
    )
    .await;
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("non-event-stream success must be rejected"),
    };
    assert_eq!(error.message(), "upstream request failed");
    assert!(!error.message().contains("provider-body-sentinel"));
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("provider_failed"));
    assert_single_dispatch(&invalid, "/responses", "oauth-invalid", "acct-invalid");

    let precommit = spawn_responding_provider(|_| {
        ResponseScript::status(
            429,
            "Too Many Requests",
            json!({"error": "precommit-sentinel"}).to_string(),
        )
    });
    let handler = native_handler(&precommit.base_url, Some(allow_engine()), false, metrics.clone());
    let (result, receiver) = handle_native_stream(
        &handler,
        &metrics,
        "req-handler-precommit",
        CodexEndpoint::Responses,
        payload,
        "oauth-precommit",
        "acct-precommit",
    )
    .await;
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("pre-commit HTTP error must be preserved"),
    };
    assert_eq!(error.upstream_status(), Some(429));
    assert!(!error.message().contains("precommit-sentinel"));
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("upstream_rejected"));
    assert_single_dispatch(&precommit, "/responses", "oauth-precommit", "acct-precommit");
}

#[tokio::test]
async fn codex_stream_handler_delegates_native_json() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let body = native_response_body(
        "resp_handler_json",
        "response",
        "completed",
        json!([message_output("hello native json")]),
    );
    let provider = spawn_responding_provider(move |_| ResponseScript::json(body.to_string()));
    let handler = native_handler(&provider.base_url, Some(allow_engine()), false, metrics.clone());
    let payload = request_payload("hello native json");
    let (result, receiver) = handle_native_stream(
        &handler,
        &metrics,
        "req-handler-json",
        CodexEndpoint::Responses,
        payload,
        "oauth-json",
        "acct-json",
    )
    .await;
    let response = result.expect("native JSON handler succeeds");
    assert_eq!(response.status, http::StatusCode::OK);
    let LLMProxyBody::Json(body) = response.body else {
        panic!("non-streaming native request must use the JSON path");
    };
    assert_eq!(body["status"], "completed");
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("complete"));
    assert_single_dispatch(&provider, "/responses", "oauth-json", "acct-json");
}

fn replacement_policy() -> NativeOutputPolicy {
    NativeOutputPolicy {
        evaluator: Arc::new(rule_engine(
            vec![custom_rule(
                "custom.city",
                "Paris",
                PolicyAction::Replace,
                Some("Lyon"),
            )],
            None,
        )),
        request_id: "req-codex-stream".to_string(),
        profile_id: "strict".to_string(),
        enabled: true,
        scrubber: SecretScrubber::default(),
        rehydration: RehydrationMap::new(),
    }
}

#[tokio::test]
async fn codex_stream_interleaves_content_and_calls() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let chunks = vec![
        created(1),
        event_frame(
            "response.output_item.added",
            json!({
                "sequence_number": 2, "output_index": 1,
                "item": {
                    "id": "fc_1", "type": "function_call", "call_id": "call_1",
                    "name": "lookup", "arguments": ""
                }
            }),
        ),
        event_frame(
            "response.output_item.added",
            json!({
                "sequence_number": 3, "output_index": 0,
                "item": {"id": "msg_1", "type": "message", "role": "assistant", "content": []}
            }),
        ),
        event_frame(
            "response.function_call_arguments.delta",
            json!({"sequence_number": 4, "item_id": "fc_1", "output_index": 1,
                   "delta": "{\"city\":"}),
        ),
        event_frame(
            "response.output_text.delta",
            json!({"sequence_number": 5, "item_id": "msg_1", "output_index": 0,
                   "content_index": 0, "delta": "hello "}),
        ),
        event_frame(
            "response.function_call_arguments.delta",
            json!({"sequence_number": 6, "item_id": "fc_1", "output_index": 1,
                   "delta": "\"Paris\"}"}),
        ),
        event_frame(
            "response.function_call_arguments.done",
            json!({"sequence_number": 7, "item_id": "fc_1", "output_index": 1,
                   "arguments": "{\"city\":\"Paris\"}"}),
        ),
        event_frame(
            "response.output_text.delta",
            json!({"sequence_number": 8, "item_id": "msg_1", "output_index": 0,
                   "content_index": 0, "delta": "world"}),
        ),
        event_frame(
            "response.output_text.done",
            json!({"sequence_number": 9, "item_id": "msg_1", "output_index": 0,
                   "content_index": 0, "text": "hello world"}),
        ),
        event_frame(
            "response.output_item.done",
            json!({
                "sequence_number": 10, "output_index": 1,
                "item": {
                    "id": "fc_1", "type": "function_call", "call_id": "call_1",
                    "name": "lookup", "arguments": "{\"city\":\"Paris\"}"
                }
            }),
        ),
        event_frame(
            "response.output_item.done",
            json!({
                "sequence_number": 11, "output_index": 0,
                "item": {
                    "id": "msg_1", "type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": "hello world"}]
                }
            }),
        ),
        event_frame(
            "response.completed",
            json!({
                "sequence_number": 12,
                "response": {
                    "id": "resp_stream_1", "object": "response", "status": "completed",
                    "output": [
                        {
                            "id": "msg_1", "type": "message", "role": "assistant",
                            "content": [{"type": "output_text", "text": "hello world"}]
                        },
                        {
                            "id": "fc_1", "type": "function_call", "call_id": "call_1",
                            "name": "lookup", "arguments": "{\"city\":\"Paris\"}"
                        }
                    ]
                }
            }),
        ),
    ];
    let (stream, receiver) =
        stream_for(chunks, Arc::clone(&gate), replacement_policy(), &metrics);
    let text = String::from_utf8(collect_body(stream).await).expect("stream is utf-8");
    assert!(!text.contains("Paris"), "unsanitized arguments leaked: {text}");
    let events = delivered_events(text.as_bytes());
    let types: Vec<&str> = events.iter().filter_map(|value| value["type"].as_str()).collect();
    assert_eq!(
        types,
        vec![
            "response.created",
            "response.output_item.added",
            "response.output_item.added",
            "response.function_call_arguments.delta",
            "response.output_text.delta",
            "response.function_call_arguments.delta",
            "response.function_call_arguments.done",
            "response.output_text.delta",
            "response.output_text.done",
            "response.output_item.done",
            "response.output_item.done",
            "response.completed",
        ]
    );
    let completed = events.last().expect("completed event");
    assert_eq!(
        completed["response"]["output"][1]["arguments"],
        "{\"city\":\"Lyon\"}"
    );
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("complete"));
}
