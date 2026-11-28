//! End-to-end restoration evidence for the opt-in `preserve-pkv` guard.
//!
//! These tests prove that guard delivery is independent of whether a request
//! minted reversible tokens, that exact request-scoped echoes restore, and
//! that mutated, truncated or encoded tokens are never guessed. They also pin
//! the two retention boundaries: buffered Responses SSE drops projected-out
//! reasoning bytes before restoration, and chat JSON reasoning leaves reach
//! restoration only with a nonempty request map.

use reqwest::StatusCode;
use serde_json::{json, Value};

use crate::llm_proxy_test_support::{
    captured_logs, install_global_log_capture, metrics_body, start_mock_provider,
    write_key_file, write_runtime_config, MockProviderMode, MockProviderStep,
};
use crate::prompt_guard_restoration_test_support::{
    guard_message, runtime_config, token_for, FRAGMENT, RUNTIME_KEY,
};
use crate::sse_tool_argument_test_support::counter_value;

fn chat_completion(content: &str) -> Value {
    json!({
        "id": "chatcmpl-restoration",
        "object": "chat.completion",
        "created": 1,
        "model": "gpt-4o-mini",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }]
    })
}

fn sse_completion(content: &str) -> String {
    let payload = json!({
        "id": "chatcmpl-restoration",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "gpt-4o-mini",
        "choices": [{"index": 0, "delta": {"content": content}, "finish_reason": null}]
    });
    format!("data: {payload}\n\ndata: [DONE]\n\n")
}

fn terminal_audit(logs: &std::sync::Arc<std::sync::Mutex<Vec<u8>>>, request_id: &str) -> Value {
    let events: Vec<Value> = captured_logs(logs)
        .lines()
        .filter(|line| line.contains(request_id))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| {
            event["fields"]["action"].as_str() == Some("audit")
                && event["fields"]["request_id"].as_str() == Some(request_id)
        })
        .collect();
    assert_eq!(events.len(), 1, "expected one terminal audit for {request_id}: {events:?}");
    events[0]["fields"].clone()
}

fn assert_restoration_audit(
    logs: &std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    request_id: &str,
    restored: u64,
    unrestored: u64,
) {
    let fields = terminal_audit(logs, request_id);
    assert_eq!(fields["rehydrated_tokens_total"].as_u64(), Some(restored), "{fields}");
    assert_eq!(fields["unrestored_tokens_total"].as_u64(), Some(unrestored), "{fields}");
}

async fn token_counters(client: &reqwest::Client, base_url: &str) -> [u64; 2] {
    let metrics = metrics_body(client, base_url).await;
    [
        counter_value(&metrics, "pokrov_rehydrated_tokens_total").unwrap_or(0),
        counter_value(&metrics, "pokrov_unrestored_tokens_total").unwrap_or(0),
    ]
}

async fn post(
    client: &reqwest::Client,
    base_url: &str,
    endpoint: &str,
    request_id: &str,
    body: &Value,
) -> reqwest::Response {
    client
        .post(format!("{base_url}{endpoint}"))
        .bearer_auth(RUNTIME_KEY)
        .header("x-request-id", request_id)
        .json(body)
        .send()
        .await
        .expect("request should complete")
}

#[tokio::test]
async fn prompt_guard_policy_path() {
    let token = token_for(FRAGMENT);
    assert!(token.starts_with("__PKV_"), "fixture must mint a reversible token");
    let hex_body = &token["__PKV_".len()..token.len() - 2];
    let mutated = format!("__PKV_{}__", "0123456789abcdef".repeat(4));
    assert_ne!(mutated, token);
    let truncated = &token[..token.len() - 8];
    let encoded = format!("&#95;&#95;PKV_{hex_body}__");

    let json_provider = start_mock_provider(MockProviderMode::Scripted {
        steps: vec![
            MockProviderStep::json(200, chat_completion(&format!("use {token}::init"))),
            MockProviderStep::json(200, chat_completion("plain answer")),
            MockProviderStep::json(200, chat_completion(&format!("answer about {token}"))),
            MockProviderStep::json(
                200,
                chat_completion(&format!(
                    "mutated {mutated} truncated {truncated} encoded {encoded}"
                )),
            ),
        ],
    })
    .await;
    let sse_provider = start_mock_provider(MockProviderMode::Sse {
        status: 200,
        body: sse_completion(&format!("use {token}::init")),
    })
    .await;
    let provider_key = write_key_file("prompt-guard-restoration-provider-key");
    let config_path = write_runtime_config(&runtime_config(
        &json_provider.base_url,
        &sse_provider.base_url,
        &provider_key.display().to_string(),
    ));
    let logs = install_global_log_capture();

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .expect("client should build");
    let base_url = handle.base_url();

    // A request that mints a token and one that does not send byte-identical
    // static guard wording; only client content differs.
    let minted = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "messages": [{"role": "user", "content": "refactor acme-corp-utils"}]
    });
    let before = token_counters(&client, &base_url).await;
    let response = post(&client, &base_url, "/v1/chat/completions", "t059-minted", &minted).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<Value>().await.expect("json body expected");
    let client_text = body.to_string();
    assert!(client_text.contains(&format!("use {FRAGMENT}::init")));
    assert!(!client_text.contains("__PKV_"), "client must not see a raw token");
    assert_restoration_audit(&logs, "t059-minted", 1, 0);
    let after_minted = token_counters(&client, &base_url).await;
    assert_eq!(after_minted[0] - before[0], 1);
    assert_eq!(after_minted[1], before[1]);

    let unminted = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "messages": [{"role": "user", "content": "plain answer please"}]
    });
    let response = post(&client, &base_url, "/v1/chat/completions", "t059-unminted", &unminted).await;
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.json::<Value>().await.expect("json body expected");
    assert_restoration_audit(&logs, "t059-unminted", 0, 0);
    let after_unminted = token_counters(&client, &base_url).await;
    assert_eq!(after_unminted, after_minted);

    let captures = json_provider.captured_requests().await;
    assert_eq!(captures.len(), 2);
    assert_eq!(
        captures[0]["messages"][0],
        guard_message(),
        "minted request must carry the fixed guard wording"
    );
    assert_eq!(
        captures[1]["messages"][0],
        guard_message(),
        "unminted request must carry the same fixed guard wording"
    );
    assert_eq!(
        captures[0]["messages"][1]["content"].as_str(),
        Some(format!("refactor {token}-utils").as_str())
    );
    assert_eq!(
        captures[1]["messages"][1]["content"].as_str(),
        Some("plain answer please"),
        "an unminted request must keep the sanitized client text unchanged"
    );

    // A Responses instruction is materialized exactly once behind the guard
    // message, never as a root wire field.
    let responses = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "instructions": "explain acme-corp usage",
        "input": "hello"
    });
    let before = token_counters(&client, &base_url).await;
    let response = post(&client, &base_url, "/v1/responses", "t059-instructions", &responses).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<Value>().await.expect("json body expected");
    let client_text = body.to_string();
    assert!(client_text.contains(&format!("answer about {FRAGMENT}")));
    assert!(!client_text.contains("__PKV_"));
    assert_restoration_audit(&logs, "t059-instructions", 1, 0);
    let after = token_counters(&client, &base_url).await;
    assert_eq!(after[0] - before[0], 1);

    let captures = json_provider.captured_requests().await;
    let responses_capture = &captures[2];
    assert!(responses_capture.get("instructions").is_none(), "no root wire instructions");
    assert_eq!(responses_capture["messages"][0], guard_message());
    assert_eq!(
        responses_capture["messages"][1],
        json!({"role": "system", "content": format!("explain {token} usage")})
    );
    assert_eq!(responses_capture["messages"][2], json!({"role": "user", "content": "hello"}));
    let instruction_mentions = responses_capture["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|message| {
            message["content"].as_str().is_some_and(|content| content.contains("explain "))
        })
        .count();
    assert_eq!(instruction_mentions, 1, "the synthesized instruction must appear exactly once");

    // Mutated and truncated tokens stay visible and are counted; an encoded
    // spelling without the marker prefix is never guessed or counted.
    let variants = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "messages": [{"role": "user", "content": "acme-corp"}]
    });
    let before = token_counters(&client, &base_url).await;
    let response = post(&client, &base_url, "/v1/chat/completions", "t059-variants", &variants).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<Value>().await.expect("json body expected");
    let client_text = body.to_string();
    assert!(client_text.contains(&mutated), "mutated token must stay visible unchanged");
    assert!(client_text.contains(truncated), "truncated token must stay visible unchanged");
    assert!(client_text.contains(&encoded), "encoded token must stay visible unchanged");
    assert!(!client_text.contains(FRAGMENT), "no variant may be guessed into the original");
    assert_restoration_audit(&logs, "t059-variants", 0, 2);
    let after = token_counters(&client, &base_url).await;
    assert_eq!(after[0], before[0]);
    assert_eq!(after[1] - before[1], 2);

    // Live Responses SSE restores the same exact token and keeps one
    // synthesized instruction.
    let live = json!({
        "model": "gpt-4o-mini-live",
        "stream": true,
        "instructions": "explain acme-corp usage",
        "input": "acme-corp"
    });
    let before = token_counters(&client, &base_url).await;
    let response = post(&client, &base_url, "/v1/responses", "t059-live-sse", &live).await;
    assert_eq!(response.status(), StatusCode::OK);
    let stream = response.text().await.expect("stream body expected");
    assert!(stream.contains(&format!("use {FRAGMENT}::init")), "{stream}");
    assert!(!stream.contains("__PKV_"), "{stream}");
    assert_restoration_audit(&logs, "t059-live-sse", 1, 0);
    let after = token_counters(&client, &base_url).await;
    assert_eq!(after[0] - before[0], 1);

    // Buffered Responses SSE restores after projection and keeps one
    // synthesized instruction behind the guard message.
    let buffered = json!({
        "model": "gpt-4o-mini-buffered",
        "stream": true,
        "instructions": "explain acme-corp usage",
        "input": "hello"
    });
    let before = token_counters(&client, &base_url).await;
    let response = post(&client, &base_url, "/v1/responses", "t059-buffered-sse", &buffered).await;
    assert_eq!(response.status(), StatusCode::OK);
    let stream = response.text().await.expect("stream body expected");
    assert!(stream.contains("response.output_text.delta"), "{stream}");
    assert!(stream.contains(&format!("use {FRAGMENT}::init")), "{stream}");
    assert!(!stream.contains("__PKV_"), "{stream}");
    assert_restoration_audit(&logs, "t059-buffered-sse", 1, 0);
    let after = token_counters(&client, &base_url).await;
    assert_eq!(after[0] - before[0], 1);

    let captures = sse_provider.captured_requests().await;
    assert_eq!(captures.len(), 2);
    for capture in &captures {
        assert!(capture.get("instructions").is_none(), "no root wire instructions");
        assert_eq!(capture["messages"][0], guard_message());
        assert_eq!(
            capture["messages"][1],
            json!({"role": "system", "content": format!("explain {token} usage")})
        );
        let instruction_mentions = capture["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .filter(|message| {
                message["content"].as_str().is_some_and(|content| content.contains("explain "))
            })
            .count();
        assert_eq!(instruction_mentions, 1);
    }

    handle.shutdown().await.expect("shutdown should succeed");
    json_provider.shutdown().await;
    sse_provider.shutdown().await;
}

fn unmatched_marker() -> String {
    format!("__PKV_{}__", "a".repeat(64))
}

#[tokio::test]
async fn prompt_guard_buffered_responses_reasoning_echo_is_not_counted() {
    let marker = unmatched_marker();
    let reasoning_event = json!({
        "id": "chatcmpl-reasoning",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "gpt-4o-mini-buffered",
        "choices": [{
            "index": 0,
            "delta": {"reasoning_content": marker},
            "finish_reason": null
        }]
    });
    let content_event = json!({
        "id": "chatcmpl-content",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "gpt-4o-mini-buffered",
        "choices": [{"index": 0, "delta": {"content": marker}, "finish_reason": null}]
    });
    let provider = start_mock_provider(MockProviderMode::Scripted {
        steps: vec![
            MockProviderStep::sse(200, format!("data: {reasoning_event}\n\ndata: [DONE]\n\n")),
            MockProviderStep::sse(200, format!("data: {content_event}\n\ndata: [DONE]\n\n")),
        ],
    })
    .await;
    let provider_key = write_key_file("prompt-guard-buffered-provider-key");
    let config_path = write_runtime_config(&runtime_config(
        &provider.base_url,
        &provider.base_url,
        &provider_key.display().to_string(),
    ));
    let logs = install_global_log_capture();

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .expect("client should build");
    let base_url = handle.base_url();

    // The request mints a token, so the request map is nonempty for both
    // cases; only the retained stream field differs.
    let reasoning = json!({
        "model": "gpt-4o-mini-buffered",
        "stream": true,
        "input": "describe acme-corp"
    });
    let before = token_counters(&client, &base_url).await;
    let response = post(&client, &base_url, "/v1/responses", "t060-reasoning", &reasoning).await;
    assert_eq!(response.status(), StatusCode::OK);
    let stream = response.text().await.expect("stream body expected");
    assert!(
        !stream.contains(&marker),
        "projected-out reasoning bytes must never reach the client: {stream}"
    );
    assert_restoration_audit(&logs, "t060-reasoning", 0, 0);
    let after = token_counters(&client, &base_url).await;
    assert_eq!(after, before, "dropped reasoning bytes must not change token counters");

    let content = json!({
        "model": "gpt-4o-mini-buffered",
        "stream": true,
        "input": "describe acme-corp"
    });
    let before = token_counters(&client, &base_url).await;
    let response = post(&client, &base_url, "/v1/responses", "t060-content", &content).await;
    assert_eq!(response.status(), StatusCode::OK);
    let stream = response.text().await.expect("stream body expected");
    // Restoration may split a trailing `__` into a synthetic tail event, so
    // client-visible text is the concatenation of retained deltas.
    let visible: String = stream
        .lines()
        .filter_map(|line| line.strip_prefix("data:").map(str::trim))
        .filter_map(|payload| serde_json::from_str::<Value>(payload).ok())
        .filter_map(|event| event["delta"].as_str().map(str::to_string))
        .collect();
    assert_eq!(visible, marker, "retained content bytes must stay visible unchanged: {stream}");
    assert_restoration_audit(&logs, "t060-content", 0, 1);
    let after = token_counters(&client, &base_url).await;
    assert_eq!(after[0], before[0]);
    assert_eq!(after[1] - before[1], 1);

    assert_eq!(provider.captured_requests().await.len(), 2);
    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn prompt_guard_chat_json_reasoning_echo_reaching_restoration_is_counted() {
    let marker = unmatched_marker();
    let mut body = chat_completion("ok");
    body["choices"][0]["message"]["reasoning_content"] = json!(marker);
    let provider = start_mock_provider(MockProviderMode::Json { status: 200, body }).await;
    let provider_key = write_key_file("prompt-guard-reasoning-provider-key");
    let config_path = write_runtime_config(&runtime_config(
        &provider.base_url,
        &provider.base_url,
        &provider_key.display().to_string(),
    ));
    let logs = install_global_log_capture();

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .expect("client should build");
    let base_url = handle.base_url();

    // A nonempty request map reaches the retained reasoning leaf: the
    // unmatched marker stays unchanged and counts once.
    let minted = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "messages": [{"role": "user", "content": "acme-corp"}]
    });
    let before = token_counters(&client, &base_url).await;
    let response = post(&client, &base_url, "/v1/chat/completions", "t061-minted", &minted).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<Value>().await.expect("json body expected");
    assert_eq!(body["choices"][0]["message"]["reasoning_content"].as_str(), Some(marker.as_str()));
    assert!(!body.to_string().contains(FRAGMENT), "no marker may be guessed");
    assert_restoration_audit(&logs, "t061-minted", 0, 1);
    let after = token_counters(&client, &base_url).await;
    assert_eq!(after[0], before[0]);
    assert_eq!(after[1] - before[1], 1);

    // An empty request map leaves the identical leaf untouched and adds no
    // counter delta.
    let plain = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "messages": [{"role": "user", "content": "hello"}]
    });
    let before = token_counters(&client, &base_url).await;
    let response = post(&client, &base_url, "/v1/chat/completions", "t061-empty", &plain).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<Value>().await.expect("json body expected");
    assert_eq!(body["choices"][0]["message"]["reasoning_content"].as_str(), Some(marker.as_str()));
    assert_restoration_audit(&logs, "t061-empty", 0, 0);
    let after = token_counters(&client, &base_url).await;
    assert_eq!(after, before, "an empty request map must not count foreign markers");

    assert_eq!(provider.captured_requests().await.len(), 2);
    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}
