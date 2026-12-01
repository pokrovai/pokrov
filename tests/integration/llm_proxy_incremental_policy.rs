//! Incremental Chat output-policy evidence through the real runtime endpoint.

#[path = "llm_proxy_incremental_policy/support.rs"]
mod support;
/// Shared terminal-audit contract used by the incremental policy tests.
#[path = "llm_proxy_incremental_policy/audit.rs"]
mod audit;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use bytes::Bytes;
use futures_util::StreamExt;
use pokrov_core::rehydrate::event_boundary_end;
use reqwest::{header::CONTENT_TYPE, StatusCode};
use serde_json::{json, Value};
use crate::llm_proxy_test_support::{
    captured_logs, install_global_log_capture,
};
use audit::*;
use support::*;
fn count_complete_frames(bytes: &[u8]) -> usize {
    let mut cursor = 0usize;
    let mut count = 0usize;
    while let Some(offset) = event_boundary_end(&bytes[cursor..]) {
        cursor += offset;
        count += 1;
    }
    count
}

async fn read_until_complete_frames(
    stream: &mut (impl futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Unpin),
    buffer: &mut Vec<u8>,
    count: usize,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while count_complete_frames(buffer) < count {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let chunk = tokio::time::timeout(remaining, stream.next())
            .await
            .expect("timed out waiting for an incremental frame")
            .expect("stream ended before the required frames")
            .expect("SSE chunk should be readable");
        buffer.extend_from_slice(&chunk);
    }
}

async fn drain_stream(
    stream: &mut (impl futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Unpin),
    buffer: &mut Vec<u8>,
) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(chunk) = stream.next().await {
            buffer.extend_from_slice(&chunk.expect("SSE chunk should be readable"));
        }
    })
    .await
    .expect("timed out draining the SSE stream");
}

#[tokio::test]
async fn live_frames_arrive_before_eof_with_and_without_tokens() {
    for tokenized in [false, true] {
        let token_a = token_for(FRAGMENT_A);
        let (content, expected_content, expected_reasoning) = if tokenized {
            (
                format!("redact-me {token_a}"),
                format!("[REDACTED] {FRAGMENT_A}"),
                format!("********1234 {FRAGMENT_A}"),
            )
        } else {
            (
                "redact-me".to_string(),
                "[REDACTED]".to_string(),
                "********1234".to_string(),
            )
        };
        let reasoning = if tokenized {
            format!("mask-me-1234 {token_a}")
        } else {
            "mask-me-1234".to_string()
        };
        let prefix = format!("{}{}", content_event(&content), reasoning_event(&reasoning));
        let provider = TestProvider::start(ProviderMode::gated(prefix, done_event())).await;
        let runtime = start_runtime(&provider.base_url, 1024 * 1024).await;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("client should build");
        let request_content = if tokenized {
            format!("token {FRAGMENT_A} here")
        } else {
            "no token here".to_string()
        };
        let response = client
            .post(format!("{}/v1/chat/completions", runtime.base_url()))
            .header("authorization", format!("Bearer {RUNTIME_KEY}"))
            .json(&chat_request(&request_content, true))
            .send()
            .await
            .expect("request should complete");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(CONTENT_TYPE).and_then(|value| value.to_str().ok()),
            Some("text/event-stream")
        );
        let mut stream = response.bytes_stream();
        let mut buffer = Vec::new();
        read_until_complete_frames(&mut stream, &mut buffer, 2).await;
        let prefix_text = String::from_utf8(buffer.clone()).expect("prefix is utf-8");
        assert_no_done(&prefix_text);
        assert_eq!(content_values(&prefix_text, "content"), expected_content);
        assert_eq!(content_values(&prefix_text, "reasoning_content"), expected_reasoning);
        provider.release();
        drain_stream(&mut stream, &mut buffer).await;
        let body = String::from_utf8(buffer).expect("whole body is utf-8");
        assert_single_done(&body);
        assert_eq!(content_values(&body, "content"), expected_content);
        assert_eq!(content_values(&body, "reasoning_content"), expected_reasoning);
        runtime.shutdown().await.expect("runtime should stop cleanly");
        provider.shutdown().await;
    }
}

#[tokio::test]
async fn live_frames_and_totals_match_the_buffered_policy_reference() {
    let token_a = token_for(FRAGMENT_A);
    let token_b = token_for(FRAGMENT_B);
    let token_c = token_for(FRAGMENT_C);
    let split = 12;
    let mut body = String::new();
    body.push_str(&content_event("allow start "));
    body.push_str(&content_event(&token_a[..split]));
    body.push_str(&content_event(&token_a[split..]));
    body.push_str(&content_event("mask-me-1234 redact-me replace-me"));
    body.push_str(&content_event("redact-"));
    body.push_str(&content_event("me"));
    body.push_str(&sse_event(&json!({
        "choices": [{
            "index": 1,
            "delta": {"content": "choice-one mask-me-1234"},
            "finish_reason": null
        }]
    })));
    body.push_str(&sse_event(&json!({
        "choices": [{"index": 0, "delta": {
            "reasoning_content": format!("reason {}{} done", &token_b[..split], &token_b[split..])
        }, "finish_reason": null}]
    })));
    body.push_str(&tool_event(&format!("{{\"q\":\"{}", &token_c[..split])));
    body.push_str(&tool_event(&format!("{}\"}}", &token_c[split..])));
    body.push_str(&sse_event(&json!({"meta": {"deep": "redact-me"}})));
    body.push_str(&done_event());
    let request_content = format!("token {FRAGMENT_A} {FRAGMENT_B} {FRAGMENT_C}");
    let engine = parity_engine();
    let input = input_policy_summary(&engine, &request_content);
    let buffered = pokrov_proxy_llm::stream::sanitize_sse_stream(
        "req-buffered",
        PROFILE,
        &body,
        &engine,
    )
    .expect("buffered policy reference should succeed");
    let expected_hits = input.0.saturating_add(buffered.rule_hits_total);
    let expected_final = if buffered.final_action.strictness_rank()
        > input.1.strictness_rank()
    {
        buffered.final_action
    } else {
        input.1
    };
    let provider = TestProvider::start(ProviderMode::chunked(body, 17)).await;
    let logs = install_global_log_capture();
    let runtime = start_runtime(&provider.base_url, 1024 * 1024).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("client should build");
    let request_id = "req-incremental-parity";
    let response = client
        .post(format!("{}/v1/chat/completions", runtime.base_url()))
        .header("authorization", format!("Bearer {RUNTIME_KEY}"))
        .header("x-request-id", request_id)
        .json(&chat_request(&request_content, true))
        .send()
        .await
        .expect("request should complete");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("stream body should be readable");
    let expected_content = format!(
        "allow start {FRAGMENT_A}********1234 [REDACTED] REPLACEDredact-me"
    );
    let choice_content = content_for_choice(&body, 0, "content");
    assert_eq!(choice_content, expected_content);
    assert_eq!(
        content_for_choice(&body, 0, "reasoning_content"),
        format!("reason {FRAGMENT_B} done")
    );
    assert_eq!(content_for_choice(&body, 1, "content"), "choice-one ********1234");
    let arguments: Value = serde_json::from_str(&tool_arguments_for_choice(&body, 0))
        .expect("restored tool arguments JSON");
    assert_eq!(arguments["q"], FRAGMENT_C);
    let nested = frame_values(&body)
        .into_iter()
        .find_map(|payload| payload.get("meta").cloned())
        .expect("nested field frame");
    assert_eq!(nested["deep"], "[REDACTED]");
    assert!(!body.contains("__PKV_"));
    assert!(!body.contains("redact-me"), "the negative split control must not leak: {body}");
    assert_eq!(body.matches("[REDACTED]").count(), 2);
    assert_single_done(&body);
    let logs = captured_logs(&logs);
    let audits = audit_events(&logs, request_id);
    assert_eq!(audits.len(), 1, "one terminal audit record expected: {logs}");
    let fields = &audits[0]["fields"];
    assert_eq!(fields["terminal_outcome"].as_str(), Some("complete"));
    assert_eq!(fields["final_action"].as_str(), Some(format!("{expected_final:?}").as_str()));
    assert_eq!(fields["rule_hits_total"].as_u64(), Some(expected_hits as u64));
    assert_eq!(fields["upstream_status"].as_str(), Some("Some(200)"));
    assert_eq!(fields["rehydrated_tokens_total"].as_u64(), Some(3));
    assert_eq!(fields["unrestored_tokens_total"].as_u64(), Some(0));
    assert_eq!(fields["tokenized_spans_total"].as_u64(), Some(input.2 as u64));
    runtime.shutdown().await.expect("runtime should stop cleanly");
    provider.shutdown().await;
}

#[tokio::test]
async fn live_policy_redacts_escaped_provider_credentials_without_auditing_payloads() {
    let escaped_key = PROVIDER_KEY.replace('-', "\\u002d");
    let content_json = format!("\"credential {escaped_key} {AUDIT_PAYLOAD_SENTINEL}\"");
    let body = format!(
        "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{content_json}}}}}]}}\n\n{}",
        done_event()
    );
    let provider = TestProvider::start(ProviderMode::chunked(body, 11)).await;
    let logs = install_global_log_capture();
    let runtime = start_runtime(&provider.base_url, 1024 * 1024).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("client should build");
    let request_id = "req-incremental-credential";
    let response = client
        .post(format!("{}/v1/chat/completions", runtime.base_url()))
        .header("authorization", format!("Bearer {RUNTIME_KEY}"))
        .header("x-request-id", request_id)
        .json(&chat_request("clean input", true))
        .send()
        .await
        .expect("request should complete");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("stream body should be readable");
    assert!(!body.contains(PROVIDER_KEY), "provider credential leaked to client: {body}");
    assert!(!body.contains(&escaped_key), "escaped provider credential leaked: {body}");
    assert!(body.contains("[REDACTED]"));
    assert_single_done(&body);
    let logs = captured_logs(&logs);
    assert!(!logs.contains(PROVIDER_KEY), "audit/logs leaked the provider credential");
    assert!(!logs.contains(AUDIT_PAYLOAD_SENTINEL), "audit/logs leaked payload text");
    let audits = audit_events(&logs, request_id);
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0]["fields"]["terminal_outcome"].as_str(), Some("complete"));
    runtime.shutdown().await.expect("runtime should stop cleanly");
    provider.shutdown().await;
}

async fn start_case(
    mode: ProviderMode,
    max_buffer_bytes: usize,
) -> (
    TestProvider,
    pokrov_runtime::bootstrap::RuntimeHandle,
    Arc<Mutex<Vec<u8>>>,
    reqwest::Client,
) {
    let provider = TestProvider::start(mode).await;
    let logs = install_global_log_capture();
    let runtime = start_runtime(&provider.base_url, max_buffer_bytes).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("client should build");
    (provider, runtime, logs, client)
}

async fn post_live(
    client: &reqwest::Client,
    runtime: &pokrov_runtime::bootstrap::RuntimeHandle,
    request_id: &str,
    content: &str,
) -> reqwest::Response {
    client
        .post(format!("{}/v1/chat/completions", runtime.base_url()))
        .header("authorization", format!("Bearer {RUNTIME_KEY}"))
        .header("x-request-id", request_id)
        .json(&chat_request(content, true))
        .send()
        .await
        .expect("request should complete")
}

fn fields(audit: &Value) -> &Value {
    &audit["fields"]
}

#[tokio::test]
async fn malformed_and_invalid_utf8_fail_with_invalid_frame_audit() {
    let cases = [
        ("req-invalid-json", ProviderMode::static_body(b"data: not-json\n\n".to_vec())),
        (
            "req-invalid-utf8",
            ProviderMode::static_body(b"data: \xff\xfe\n\n".to_vec()),
        ),
    ];
    for (request_id, mode) in cases {
        let (provider, runtime, logs, client) = start_case(mode, 1024 * 1024).await;
        let content = format!("token {FRAGMENT_A} {AUDIT_PAYLOAD_SENTINEL}");
        let response = post_live(&client, &runtime, request_id, &content).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(CONTENT_TYPE).and_then(|value| value.to_str().ok()),
            Some("text/event-stream")
        );
        let body = response.text().await.expect("stream body should be readable");
        assert_eq!(body, UPSTREAM_ERROR_FRAME);
        assert_no_done(&body);
        let logs = captured_logs(&logs);
        assert_terminal_audit(&logs, request_id, expected("invalid_frame", 1, 1, 0, 0), &[]);
        runtime.shutdown().await.expect("runtime should stop cleanly");
        provider.shutdown().await;
    }
}

#[tokio::test]
async fn cumulative_small_frame_overflow_keeps_prefix_then_limit_frame() {
    let mut provider_frames = Vec::new();
    for index in 0..32 {
        provider_frames.push(content_event(&format!("part-{index}")));
    }
    provider_frames.push(content_event(&format!("after-limit {POST_LIMIT_SENTINEL}")));
    let provider_body = provider_frames.concat();
    let (provider, runtime, logs, client) =
        start_case(ProviderMode::chunked(provider_body, 31), 1024).await;
    let content = format!("token {FRAGMENT_A}");
    let response = post_live(&client, &runtime, "req-input-limit", &content).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("stream body should be readable");
    let (frames, tail) = split_frames(&body);
    assert!(tail.is_empty(), "limit body has an unconsumed tail: {tail:?}");
    assert_eq!(frames.last().copied(), Some(INPUT_LIMIT_FRAME));
    let mut accepted = Vec::new();
    let mut used = 0usize;
    for frame in &provider_frames {
        if used + frame.len() > 1024 {
            break;
        }
        used += frame.len();
        accepted.push(frame.as_str());
    }
    assert!(accepted.len() < provider_frames.len(), "the late frame must be unreachable");
    assert_eq!(frames.len(), accepted.len() + 1);
    assert_eq!(&frames[..accepted.len()], &accepted[..]);
    assert_eq!(body, format!("{}{}", accepted.concat(), INPUT_LIMIT_FRAME));
    assert_no_done(&body);
    assert!(!body.contains(POST_LIMIT_SENTINEL));
    let logs = captured_logs(&logs);
    assert_terminal_audit(
        &logs, "req-input-limit", expected("input_limit", 1, 1, 0, 0), &[POST_LIMIT_SENTINEL],
    );
    runtime.shutdown().await.expect("runtime should stop cleanly");
    provider.shutdown().await;
}

#[tokio::test]
async fn transport_failure_with_partial_frame_keeps_only_approved_prefix() {
    let token_a = token_for(FRAGMENT_A);
    let partial = format!("data: {{\"choices\":{}", TRANSPORT_PARTIAL_SENTINEL);
    let body = format!("{}{}", content_event(&token_a), partial);
    let (provider, runtime, logs, client) =
        start_case(ProviderMode::aborted(body.clone(), body.len()), 1024 * 1024).await;
    let content = format!("token {FRAGMENT_A}");
    let response = post_live(&client, &runtime, "req-transport-partial", &content).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("stream body should be readable");
    let (frames, tail) = split_frames(&body);
    assert!(tail.is_empty(), "transport body has an unconsumed tail: {tail:?}");
    assert_eq!(frames.len(), 2, "prefix plus one terminal frame: {body:?}");
    assert_eq!(content_for_choice(frames[0], 0, "content"), FRAGMENT_A);
    assert_eq!(frames[1], UPSTREAM_ERROR_FRAME);
    assert_eq!(body, format!("{}{}", frames[0], UPSTREAM_ERROR_FRAME));
    assert_no_done(&body);
    assert!(!body.contains(TRANSPORT_PARTIAL_SENTINEL));
    let logs = captured_logs(&logs);
    assert_terminal_audit(
        &logs, "req-transport-partial", expected("transport_error", 1, 1, 1, 0),
        &[TRANSPORT_PARTIAL_SENTINEL],
    );
    runtime.shutdown().await.expect("runtime should stop cleanly");
    provider.shutdown().await;
}

#[tokio::test]
async fn late_block_keeps_restored_prefix_and_has_no_success_marker() {
    let token_a = token_for(FRAGMENT_A);
    let body = format!(
        "{}{}{}",
        content_event(&token_a),
        content_event(&format!("block-me {LATE_BLOCK_SENTINEL}")),
        done_event()
    );
    let (provider, runtime, logs, client) =
        start_case(ProviderMode::static_body(body), 1024 * 1024).await;
    let content = format!("token {FRAGMENT_A}");
    let response = post_live(&client, &runtime, "req-late-block", &content).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("stream body should be readable");
    let (frames, tail) = split_frames(&body);
    assert!(tail.is_empty(), "blocked body has an unconsumed tail: {tail:?}");
    assert_eq!(frames.len(), 2, "restored prefix plus policy terminal frame: {body:?}");
    assert_eq!(content_for_choice(frames[0], 0, "content"), FRAGMENT_A);
    assert_eq!(frames[1], POLICY_BLOCKED_FRAME);
    assert_eq!(body, format!("{}{}", frames[0], POLICY_BLOCKED_FRAME));
    assert_no_done(&body);
    assert!(!body.contains(LATE_BLOCK_SENTINEL));
    let logs = captured_logs(&logs);
    let audit = assert_terminal_audit(
        &logs, "req-late-block", expected("policy_blocked", 2, 1, 1, 0), &[LATE_BLOCK_SENTINEL],
    );
    let fields = fields(&audit);
    assert_eq!(fields["blocked"].as_bool(), Some(true));
    assert_eq!(fields["block_reason"].as_str(), Some("output_policy_blocked"));
    runtime.shutdown().await.expect("runtime should stop cleanly");
    provider.shutdown().await;
}

#[tokio::test]
async fn client_drop_records_bounded_cancellation() {
    let token_a = token_for(FRAGMENT_A);
    let prefix = content_event(&token_a);
    let (provider, runtime, logs, client) =
        start_case(ProviderMode::gated(prefix, done_event()), 1024 * 1024).await;
    let content = format!("token {FRAGMENT_A}");
    let response = post_live(&client, &runtime, "req-client-drop", &content).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.bytes_stream();
    let mut buffer = Vec::new();
    read_until_complete_frames(&mut stream, &mut buffer, 1).await;
    assert_no_done(&String::from_utf8_lossy(&buffer));
    drop(stream);
    provider.release();
    let logs = wait_for_audit(&logs, "req-client-drop").await;
    let audit = assert_terminal_audit(
        &logs, "req-client-drop", expected("client_dropped", 1, 1, 1, 0), &[],
    );
    let fields = fields(&audit);
    assert_eq!(fields["blocked"].as_bool(), Some(false));
    runtime.shutdown().await.expect("runtime should stop cleanly");
    provider.shutdown().await;
}

#[tokio::test]
async fn clean_tail_and_ambiguous_frames_stay_policy_evaluated() {
    let tail = content_event("redact-me");
    let tail = tail.trim_end_matches('\n');
    let (provider, runtime, _logs, client) =
        start_case(ProviderMode::static_body(tail), 1024 * 1024).await;
    let response = post_live(&client, &runtime, "req-clean-tail", "clean").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("stream body should be readable");
    let payload: Value = serde_json::from_str(
        body.strip_prefix("data: ").expect("unterminated data line"),
    )
    .expect("tail payload should stay JSON");
    assert_eq!(payload["choices"][0]["delta"]["content"], "[REDACTED]", "{body:?}");
    assert!(!body.ends_with("\n\n"), "{body:?}");
    assert_no_done(&body);
    runtime.shutdown().await.expect("runtime should stop cleanly");
    provider.shutdown().await;
    let ambiguous = concat!(
        "data: {\"choices\":[{\"index\":0,\"index\":0,",
        "\"delta\":{\"content\":\"redact-me\"}}]}\n\ndata: [DONE]\n\n"
    );
    let (provider, runtime, _logs, client) =
        start_case(ProviderMode::static_body(ambiguous), 1024 * 1024).await;
    let response = post_live(&client, &runtime, "req-ambiguous", "clean").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("stream body should be readable");
    assert_eq!(content_for_choice(&body, 0, "content"), "[REDACTED]");
    assert!(!body.contains("\"index\":0,\"index\":0"));
    runtime.shutdown().await.expect("runtime should stop cleanly");
    provider.shutdown().await;
}

#[tokio::test]
async fn responses_and_non_stream_json_keep_their_existing_paths() {
    let provider = TestProvider::start(ProviderMode::static_body(format!(
        "{}{}",
        content_event("redact-me"),
        done_event()
    )))
    .await;
    let runtime = start_runtime(&provider.base_url, 1024 * 1024).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("client should build");
    let response = client
        .post(format!("{}/v1/responses", runtime.base_url()))
        .header("authorization", format!("Bearer {RUNTIME_KEY}"))
        .header("x-request-id", "req-responses-regression")
        .json(&json!({"model": MODEL, "stream": true, "input": "hello"}))
        .send()
        .await
        .expect("responses request should complete");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(CONTENT_TYPE).and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );
    let body = response.text().await.expect("responses body should be readable");
    assert!(body.contains("[REDACTED]"), "buffered Responses policy must run: {body}");
    assert!(body.contains("[DONE]"));
    runtime.shutdown().await.expect("runtime should stop cleanly");
    provider.shutdown().await;
    let json_provider = crate::llm_proxy_test_support::start_mock_provider(
        crate::llm_proxy_test_support::MockProviderMode::Json {
            status: 200,
            body: json!({"choices": [{"index": 0, "message": {"content": "redact-me"}}]}),
        },
    )
    .await;
    let runtime = start_runtime(&json_provider.base_url, 1024 * 1024).await;
    let response = client
        .post(format!("{}/v1/chat/completions", runtime.base_url()))
        .header("authorization", format!("Bearer {RUNTIME_KEY}"))
        .header("x-request-id", "req-json-regression")
        .json(&chat_request("hello", false))
        .send()
        .await
        .expect("JSON request should complete");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("JSON response body");
    assert!(body.to_string().contains("[REDACTED]"), "non-stream policy must run: {body}");
    runtime.shutdown().await.expect("runtime should stop cleanly");
    json_provider.shutdown().await;
}
