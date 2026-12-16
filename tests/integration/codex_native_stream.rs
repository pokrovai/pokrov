use std::{sync::Arc, time::Duration};

use axum::http::StatusCode;
use futures_util::StreamExt;
use pokrov_core::types::{CustomRule, DetectionCategory, PolicyAction};
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};
use tokio::time::timeout;

use crate::{
    codex_test_support::{
        codex_app, read_data_stream, send_router, sse_created, sse_event_frame, sse_events,
        start_codex_provider, stream_codex_request, wait_for_stream_drop, wait_terminal_audit,
        CodexAppOptions, CodexProviderResponse, BLOCKED_MARKER, NATIVE_MODEL,
    },
    llm_proxy_test_support::install_global_log_capture,
};

fn message_item(id: &str, text: &str) -> Value {
    json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "content": [{"type": "output_text", "text": text}]
    })
}

fn reasoning_item(id: &str, text: &str) -> Value {
    json!({
        "id": id,
        "type": "reasoning",
        "summary": [{"type": "summary_text", "text": text}]
    })
}

fn ordered_tail_frames() -> String {
    let mut out = String::new();
    out.push_str(&sse_event_frame(
        "response.output_item.added",
        json!({
            "sequence_number": 2,
            "output_index": 0,
            "item": {"id": "msg_1", "type": "message", "role": "assistant", "content": []}
        }),
    ));
    out.push_str(&sse_event_frame(
        "response.output_text.delta",
        json!({
            "sequence_number": 3, "item_id": "msg_1", "output_index": 0,
            "content_index": 0, "delta": "hello "
        }),
    ));
    out.push_str(&sse_event_frame(
        "response.output_item.added",
        json!({
            "sequence_number": 4,
            "output_index": 1,
            "item": {"id": "rs_1", "type": "reasoning", "summary": []}
        }),
    ));
    out.push_str(&sse_event_frame(
        "response.reasoning_summary_text.delta",
        json!({
            "sequence_number": 5, "item_id": "rs_1", "output_index": 1,
            "summary_index": 0, "delta": "think "
        }),
    ));
    out.push_str(&sse_event_frame(
        "response.reasoning_summary_text.delta",
        json!({
            "sequence_number": 6, "item_id": "rs_1", "output_index": 1,
            "summary_index": 0, "delta": "carefully"
        }),
    ));
    out.push_str(&sse_event_frame(
        "response.output_text.delta",
        json!({
            "sequence_number": 7, "item_id": "msg_1", "output_index": 0,
            "content_index": 0, "delta": "world"
        }),
    ));
    out.push_str(&sse_event_frame(
        "response.output_text.done",
        json!({
            "sequence_number": 8, "item_id": "msg_1", "output_index": 0,
            "content_index": 0, "text": "hello world"
        }),
    ));
    out.push_str(&sse_event_frame(
        "response.reasoning_summary_text.done",
        json!({
            "sequence_number": 9, "item_id": "rs_1", "output_index": 1,
            "summary_index": 0, "text": "think carefully"
        }),
    ));
    out.push_str(&sse_event_frame(
        "response.output_item.done",
        json!({
            "sequence_number": 10, "output_index": 0,
            "item": message_item("msg_1", "hello world")
        }),
    ));
    out.push_str(&sse_event_frame(
        "response.output_item.done",
        json!({
            "sequence_number": 11, "output_index": 1,
            "item": reasoning_item("rs_1", "think carefully")
        }),
    ));
    out.push_str(&sse_event_frame(
        "response.completed",
        json!({
            "sequence_number": 12,
            "response": {
                "id": "resp_stream_ordered", "object": "response", "status": "completed",
                "output": [
                    message_item("msg_1", "hello world"),
                    reasoning_item("rs_1", "think carefully")
                ]
            }
        }),
    ));
    out
}

fn late_block_tail(id: &str) -> String {
    let text = format!("late {BLOCKED_MARKER}");
    let mut out = String::new();
    out.push_str(&sse_event_frame(
        "response.output_item.added",
        json!({
            "sequence_number": 2,
            "output_index": 0,
            "item": {"id": "msg_1", "type": "message", "role": "assistant", "content": []}
        }),
    ));
    out.push_str(&sse_event_frame(
        "response.output_text.delta",
        json!({
            "sequence_number": 3, "item_id": "msg_1", "output_index": 0,
            "content_index": 0, "delta": text
        }),
    ));
    out.push_str(&sse_event_frame(
        "response.output_text.done",
        json!({
            "sequence_number": 4, "item_id": "msg_1", "output_index": 0,
            "content_index": 0, "text": text
        }),
    ));
    out.push_str(&sse_event_frame(
        "response.completed",
        json!({
            "sequence_number": 5,
            "response": {
                "id": id, "object": "response", "status": "completed",
                "output": [message_item("msg_1", &text)]
            }
        }),
    ));
    out
}

fn stream_request(request_id: &str, input: &str) -> axum::http::Request<axum::body::Body> {
    stream_codex_request(
        request_id,
        "oauth-stream-test",
        "acct-stream-test",
        json!({"model": NATIVE_MODEL, "stream": true, "input": input}),
    )
}

fn assert_failed_stream(text: &str) -> Value {
    let events = sse_events(text);
    let last = events
        .last()
        .unwrap_or_else(|| panic!("terminal failure event missing in: {text:?}"))
        .clone();
    assert_eq!(last["type"], "response.failed");
    assert_eq!(last["response"]["status"], "failed");
    assert_eq!(last["response"]["error"]["code"], "upstream_error");
    assert_eq!(last["response"]["error"]["message"], "upstream stream failed");
    last
}

#[tokio::test]
async fn codex_native_stream_first_allowed_event_and_late_failure() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![
        CodexProviderResponse::GatedSse {
            head: sse_created(1, "resp_stream_ordered"),
            tail: ordered_tail_frames(),
        },
        CodexProviderResponse::GatedSse {
            head: sse_created(1, "resp_stream_blocked"),
            tail: late_block_tail("resp_stream_blocked"),
        },
        CodexProviderResponse::SseChunks {
            chunks: vec![
                "event: response.output_text.delta\ndata: {malformed-stream-sentinel\n\n"
                    .to_string(),
            ],
            abort: false,
        },
    ])
    .await;
    let mut options = CodexAppOptions::new(&provider.base_url, metrics);
    options.output_sanitization = true;
    options.provider_retry_budget = 2;
    let app = codex_app(options).await;
    let logs = install_global_log_capture();

    let response = send_router(&app, stream_request("req-stream-ordered", "ordered")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );
    let mut body_stream = response.into_body().into_data_stream();
    let first = timeout(Duration::from_secs(2), body_stream.next())
        .await
        .expect("first approved event arrives while gate is closed")
        .expect("stream yields the first chunk")
        .expect("first chunk succeeds");
    let first_events = sse_events(&String::from_utf8(first.to_vec()).expect("utf-8"));
    assert_eq!(first_events.len(), 1);
    assert_eq!(first_events[0]["type"], "response.created");
    assert_eq!(provider.request_count(), 1);
    provider.release_stream();
    let tail_text = read_data_stream(body_stream).await;
    let events = sse_events(&tail_text);
    let types: Vec<&str> = events
        .iter()
        .filter_map(|event| event["type"].as_str())
        .collect();
    assert_eq!(
        types,
        vec![
            "response.output_item.added",
            "response.output_text.delta",
            "response.output_item.added",
            "response.reasoning_summary_text.delta",
            "response.reasoning_summary_text.delta",
            "response.output_text.delta",
            "response.output_text.done",
            "response.reasoning_summary_text.done",
            "response.output_item.done",
            "response.output_item.done",
            "response.completed",
        ]
    );
    let text_deltas = format!(
        "{}{}",
        events[1]["delta"].as_str().expect("delta"),
        events[5]["delta"].as_str().expect("delta")
    );
    assert_eq!(text_deltas, "hello world");
    let reasoning_deltas = format!(
        "{}{}",
        events[3]["delta"].as_str().expect("delta"),
        events[4]["delta"].as_str().expect("delta")
    );
    assert_eq!(reasoning_deltas, "think carefully");
    assert_eq!(events[6]["text"], "hello world");
    assert_eq!(events[7]["text"], "think carefully");
    assert_eq!(events[10]["response"]["status"], "completed");
    assert_eq!(
        events[10]["response"]["output"][0]["content"][0]["text"],
        "hello world"
    );
    assert_eq!(
        events[10]["response"]["output"][1]["summary"][0]["text"],
        "think carefully"
    );
    assert!(!tail_text.contains("[DONE]"));
    let audit = wait_terminal_audit(&logs, "req-stream-ordered").await;
    assert_eq!(audit["fields"]["terminal_outcome"], "complete");
    assert_eq!(audit["fields"]["upstream_status"], "Some(200)");

    let response = send_router(&app, stream_request("req-stream-late-block", "late block")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body_stream = response.into_body().into_data_stream();
    let first = timeout(Duration::from_secs(2), body_stream.next())
        .await
        .expect("first approved event arrives")
        .expect("first chunk")
        .expect("first chunk succeeds");
    assert_eq!(
        sse_events(&String::from_utf8(first.to_vec()).expect("utf-8"))[0]["type"],
        "response.created"
    );
    assert_eq!(provider.request_count(), 2);
    provider.release_stream();
    let late_text = read_data_stream(body_stream).await;
    let late_events = sse_events(&late_text);
    let late_types: Vec<&str> = late_events
        .iter()
        .filter_map(|event| event["type"].as_str())
        .collect();
    assert!(!late_types.contains(&"response.completed"));
    assert_eq!(late_types.last().copied(), Some("response.failed"));
    let failed = late_events.last().expect("terminal failure event");
    assert_eq!(failed["response"]["status"], "failed");
    assert_eq!(failed["response"]["error"]["code"], "policy_blocked");
    assert!(!late_text.contains(BLOCKED_MARKER));
    let audit = wait_terminal_audit(&logs, "req-stream-late-block").await;
    assert_eq!(audit["fields"]["terminal_outcome"], "policy_blocked");

    let response = send_router(&app, stream_request("req-stream-malformed", "malformed")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let malformed_text = read_data_stream(
        response.into_body().into_data_stream(),
    )
    .await;
    assert!(!malformed_text.contains("malformed-stream-sentinel"));
    let events = sse_events(&malformed_text);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "response.failed");
    assert_eq!(events[0]["response"]["error"]["code"], "upstream_error");
    assert_eq!(events[0]["response"]["error"]["message"], "upstream stream failed");
    assert_eq!(provider.request_count(), 3, "no retry after body handoff");
    let audit = wait_terminal_audit(&logs, "req-stream-malformed").await;
    assert_eq!(audit["fields"]["terminal_outcome"], "invalid_frame");

    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_stream_cancel_and_limit() {
    let logs = install_global_log_capture();

    let cancel_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let cancel_provider = start_codex_provider(vec![CodexProviderResponse::GatedSse {
        head: sse_created(1, "resp_cancel"),
        tail: sse_event_frame(
            "response.completed",
            json!({
                "sequence_number": 2,
                "response": {
                    "id": "resp_cancel", "object": "response", "status": "completed", "output": []
                }
            }),
        ),
    }])
    .await;
    let mut cancel_options = CodexAppOptions::new(&cancel_provider.base_url, cancel_metrics);
    cancel_options.output_sanitization = true;
    let cancel_app = codex_app(cancel_options).await;
    let response = send_router(&cancel_app, stream_request("req-stream-cancel", "cancel")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body_stream = response.into_body().into_data_stream();
    let first = timeout(Duration::from_secs(2), body_stream.next())
        .await
        .expect("first event arrives")
        .expect("first chunk")
        .expect("first chunk succeeds");
    assert_eq!(
        sse_events(&String::from_utf8(first.to_vec()).expect("utf-8"))[0]["type"],
        "response.created"
    );
    drop(body_stream);
    wait_for_stream_drop(&cancel_provider).await;
    let audit = wait_terminal_audit(&logs, "req-stream-cancel").await;
    assert_eq!(audit["fields"]["terminal_outcome"], "client_dropped");
    assert_eq!(audit["fields"]["blocked"], false);
    cancel_provider.shutdown().await;

    let limit_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let limit_provider = start_codex_provider(vec![
        CodexProviderResponse::SseChunks {
            chunks: vec![
                sse_created(1, "resp_partial"),
                "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\""
                    .to_string(),
            ],
            abort: false,
        },
        CodexProviderResponse::GatedAbort {
            head: sse_created(1, "resp_abort"),
        },
        CodexProviderResponse::SseChunks {
            chunks: vec![
                sse_created(1, "resp_oversized"),
                sse_event_frame(
                    "response.output_text.delta",
                    json!({
                        "sequence_number": 2, "item_id": "msg_1", "output_index": 0,
                        "content_index": 0, "delta": "x".repeat(3000)
                    }),
                ),
            ],
            abort: false,
        },
    ])
    .await;
    let mut limit_options = CodexAppOptions::new(&limit_provider.base_url, limit_metrics);
    limit_options.stream_sanitization_max_buffer_bytes = 1024;
    let limit_app = codex_app(limit_options).await;

    let response = send_router(&limit_app, stream_request("req-stream-partial", "partial")).await;
    let partial_text = read_data_stream(
        response.into_body().into_data_stream(),
    )
    .await;
    assert_failed_stream(&partial_text);
    assert!(!partial_text.contains("response.output_text.delta"));
    let audit = wait_terminal_audit(&logs, "req-stream-partial").await;
    assert_eq!(audit["fields"]["terminal_outcome"], "invalid_frame");

    let response = send_router(&limit_app, stream_request("req-stream-abort", "abort")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut abort_stream = response.into_body().into_data_stream();
    let first = timeout(Duration::from_secs(2), abort_stream.next())
        .await
        .expect("first event arrives before abort")
        .expect("first chunk")
        .expect("first chunk succeeds");
    assert_eq!(
        sse_events(&String::from_utf8(first.to_vec()).expect("utf-8"))[0]["type"],
        "response.created"
    );
    limit_provider.release_stream();
    let abort_text = read_data_stream(abort_stream).await;
    assert_failed_stream(&abort_text);
    assert!(!abort_text.contains("\"type\":\"response.created\""));
    let audit = wait_terminal_audit(&logs, "req-stream-abort").await;
    assert_eq!(audit["fields"]["terminal_outcome"], "transport_error");

    let response = send_router(&limit_app, stream_request("req-stream-oversized", "oversized")).await;
    let oversized_text = read_data_stream(
        response.into_body().into_data_stream(),
    )
    .await;
    assert_failed_stream(&oversized_text);
    assert!(!oversized_text.contains(&"x".repeat(100)));
    assert!(oversized_text.contains("\"type\":\"response.created\""));
    let audit = wait_terminal_audit(&logs, "req-stream-oversized").await;
    assert_eq!(audit["fields"]["terminal_outcome"], "input_limit");
    limit_provider.shutdown().await;

    let growth_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let growth_provider = start_codex_provider(vec![CodexProviderResponse::SseChunks {
        chunks: vec![
            sse_created(1, "resp_growth"),
            sse_event_frame(
                "response.output_text.delta",
                json!({
                    "sequence_number": 2, "item_id": "msg_1", "output_index": 0,
                    "content_index": 0, "delta": "Q"
                }),
            ),
            sse_event_frame(
                "response.output_text.done",
                json!({
                    "sequence_number": 3, "item_id": "msg_1", "output_index": 0,
                    "content_index": 0, "text": "Q"
                }),
            ),
        ],
        abort: false,
    }])
    .await;
    let mut growth_options = CodexAppOptions::new(&growth_provider.base_url, growth_metrics);
    growth_options.output_sanitization = true;
    growth_options.strict_rules = vec![CustomRule {
        rule_id: "custom.growth".to_string(),
        category: DetectionCategory::Custom,
        pattern: "Q".to_string(),
        action: PolicyAction::Replace,
        priority: 100,
        replacement_template: Some("X".repeat(100_000)),
        enabled: true,
        deterministic: None,
    }];
    let growth_app = codex_app(growth_options).await;
    let response = send_router(&growth_app, stream_request("req-stream-growth", "growth")).await;
    let growth_text = read_data_stream(
        response.into_body().into_data_stream(),
    )
    .await;
    assert_failed_stream(&growth_text);
    assert!(!growth_text.contains(&"X".repeat(100)));
    let audit = wait_terminal_audit(&logs, "req-stream-growth").await;
    assert_eq!(audit["fields"]["terminal_outcome"], "evaluation_error");
    growth_provider.shutdown().await;

    let block_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let block_provider = start_codex_provider(vec![CodexProviderResponse::SseChunks {
        chunks: vec![
            sse_created(1, "resp_policy_block"),
            sse_event_frame(
                "response.output_text.done",
                json!({
                    "sequence_number": 2, "item_id": "msg_1", "output_index": 0,
                    "content_index": 0, "text": format!("block {BLOCKED_MARKER}")
                }),
            ),
        ],
        abort: false,
    }])
    .await;
    let mut block_options = CodexAppOptions::new(&block_provider.base_url, block_metrics);
    block_options.output_sanitization = true;
    let block_app = codex_app(block_options).await;
    let response =
        send_router(&block_app, stream_request("req-stream-policy-block", "block")).await;
    let block_text = read_data_stream(
        response.into_body().into_data_stream(),
    )
    .await;
    assert!(!block_text.contains(BLOCKED_MARKER));
    let events = sse_events(&block_text);
    assert_eq!(
        events.last().expect("terminal event")["response"]["error"]["code"],
        "policy_blocked"
    );
    let audit = wait_terminal_audit(&logs, "req-stream-policy-block").await;
    assert_eq!(audit["fields"]["terminal_outcome"], "policy_blocked");
    block_provider.shutdown().await;
}
