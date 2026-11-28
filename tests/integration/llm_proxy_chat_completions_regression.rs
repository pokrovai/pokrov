use std::time::Duration;

use reqwest::StatusCode;

use crate::llm_proxy_test_support::{
    captured_logs, install_global_log_capture, start_mock_provider, write_key_file,
    write_runtime_config, MockProviderMode,
};

#[tokio::test]
async fn chat_completions_behavior_remains_backward_compatible_after_responses_support() {
    let provider = start_mock_provider(MockProviderMode::Json {
        status: 200,
        body: serde_json::json!({
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "created": 1,
            "model": "gpt-4o-mini",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"
            }]
        }),
    })
    .await;

    let runtime_key_path = write_key_file("llm-test-key");
    let provider_key_path = write_key_file("provider-test-key");
    let config_path = write_runtime_config(&format!(
        r#"
server:
  host: 127.0.0.1
  port: 0
logging:
  level: info
  format: json
shutdown:
  drain_timeout_ms: 300
  grace_period_ms: 900
security:
  api_keys:
    - key: file:{runtime_key}
      profile: strict
sanitization:
  enabled: false
llm:
  providers:
    - id: openai
      base_url: {provider_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: openai
      output_sanitization: false
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
"#,
        runtime_key = runtime_key_path.display(),
        provider_key = provider_key_path.display(),
        provider_base = provider.base_url,
    ));

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .expect("client should build");

    let response = client
        .post(format!("{}/v1/chat/completions", handle.base_url()))
        .header("authorization", "Bearer llm-test-key")
        .json(&serde_json::json!({
            "model": "gpt-4o-mini",
            "stream": false,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("request should complete");

    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.headers().get("x-request-id").is_some(),
        "chat completion response must include x-request-id"
    );
    let body: serde_json::Value = response.json().await.expect("json body expected");
    assert!(body["choices"].is_array());
    assert!(body["pokrov"].is_object());
    assert_eq!(body["pokrov"]["action"], "allow");

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn prompt_guard_disabled_chat_captured_wire_parity() {
    let provider = start_mock_provider(MockProviderMode::Json {
        status: 200,
        body: serde_json::json!({
            "id": "chatcmpl-parity",
            "object": "chat.completion",
            "created": 1,
            "model": "gpt-4o-mini",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"
            }]
        }),
    })
    .await;

    let runtime_key_path = write_key_file("llm-test-key");
    let provider_key_path = write_key_file("provider-test-key");
    let config_path = write_runtime_config(&format!(
        r#"
server:
  host: 127.0.0.1
  port: 0
logging:
  level: info
  format: json
shutdown:
  drain_timeout_ms: 300
  grace_period_ms: 900
security:
  api_keys:
    - key: file:{runtime_key}
      profile: strict
sanitization:
  enabled: false
llm:
  providers:
    - id: openai
      base_url: {provider_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: openai
      aliases: [team-mini]
      output_sanitization: false
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
"#,
        runtime_key = runtime_key_path.display(),
        provider_key = provider_key_path.display(),
        provider_base = provider.base_url,
    ));

    let logs = install_global_log_capture();
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .expect("client should build");

    let request = serde_json::json!({
        "model": "team-mini",
        "stream": false,
        "messages": [
            {"role": "system", "content": "baseline instruction"},
            {"role": "user", "content": [{"type": "text", "text": "structured question"}]},
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "lookup", "arguments": "{\"q\":\"x\"}"}
                }]
            },
            {"role": "tool", "tool_call_id": "call_1", "content": "{\"answer\":42}"}
        ]
    });
    let response = client
        .post(format!("{}/v1/chat/completions", handle.base_url()))
        .header("authorization", "Bearer llm-test-key")
        .header("x-request-id", "t019-parity")
        .json(&request)
        .send()
        .await
        .expect("request should complete");
    assert_eq!(response.status(), StatusCode::OK);

    let captures = provider.captured_requests().await;
    assert_eq!(captures.len(), 1);
    let expected = serde_json::json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "messages": [
            {"role": "system", "content": "baseline instruction"},
            {"role": "user", "content": [{"type": "text", "text": "structured question"}]},
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "lookup", "arguments": "{\"q\":\"x\"}"}
                }]
            },
            {"role": "tool", "tool_call_id": "call_1", "content": "{\"answer\":42}"}
        ]
    });
    assert_eq!(captures[0], expected, "guard-disabled chat wire must be unchanged");

    let metrics = client
        .get(format!("{}/metrics", handle.base_url()))
        .send()
        .await
        .expect("metrics should respond")
        .text()
        .await
        .expect("metrics body should decode");
    assert!(
        metrics
            .lines()
            .filter(|line| line.starts_with("pokrov_prompt_guard"))
            .filter_map(|line| line.rsplit_once(' '))
            .filter_map(|(_, value)| value.trim().parse::<f64>().ok())
            .all(|value| value == 0.0),
        "guard-free chat must not increment guard metrics"
    );

    let logs = captured_logs(&logs);
    assert!(
        !logs.lines().any(|line| line.contains("\"guard_dispatch\"")
            && line.contains("\"t019-parity\"")),
        "guard-free chat must emit no guard dispatch events"
    );

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}
