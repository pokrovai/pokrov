use std::time::Duration;

use reqwest::StatusCode;

use super::llm_proxy_test_support::{
    start_mock_provider, write_key_file, write_runtime_config, MockProviderMode,
};

#[tokio::test]
async fn llm_proxy_resolves_unlisted_model_via_wildcard_route() {
    let provider = start_mock_provider(MockProviderMode::Json {
        status: 200,
        body: serde_json::json!({
            "id": "chatcmpl-wildcard",
            "object": "chat.completion",
            "created": 1,
            "model": "zai/glm-5.4",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}}]
        }),
    })
    .await;

    let runtime_key_path = write_key_file("llm-test-key");
    let provider_key_path = write_key_file("provider-zai-key");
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
    - id: zai-gate
      base_url: {provider_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
  routes:
    - model: "zai/*"
      provider_id: zai-gate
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
            "model": "zai/glm-5.4",
            "stream": false,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("wildcard request should succeed");
    assert_eq!(response.status(), StatusCode::OK);

    let captured = provider.captured_requests().await;
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0]["model"], serde_json::json!("zai/glm-5.4"));

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn llm_proxy_wildcard_upstream_failure_does_not_relay_provider_text() {
    const SENTINEL: &str = "provider-sentinel-4c1d";
    let provider = start_mock_provider(MockProviderMode::Json {
        status: 500,
        body: serde_json::json!({
            "error": {
                "type": format!("type-{SENTINEL}"),
                "code": format!("code-{SENTINEL}"),
                "param": format!("param-{SENTINEL}"),
                "message": format!("message-{SENTINEL}")
            }
        }),
    })
    .await;

    let runtime_key_path = write_key_file("llm-test-key");
    let provider_key_path = write_key_file("provider-zai-key");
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
    - id: zai-gate
      base_url: {provider_base}
      auth:
        api_key: file:{provider_key}
      timeout_ms: 1000
      retry_budget: 0
      enabled: true
  routes:
    - model: "zai/*"
      provider_id: zai-gate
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
            "model": "zai/glm-5.4",
            "stream": false,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("wildcard request should complete");

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = response.text().await.expect("error body should be readable");
    assert!(body.contains("upstream_error"), "expected structured upstream_error: {body}");
    assert!(!body.contains(SENTINEL), "provider-controlled text leaked to client: {body}");
    assert_eq!(provider.request_count(), 1);

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn llm_proxy_prefix_alias_forwards_substituted_model() {
    let provider = start_mock_provider(MockProviderMode::Json {
        status: 200,
        body: serde_json::json!({
            "id": "chatcmpl-prefix-alias",
            "object": "chat.completion",
            "created": 1,
            "model": "gpt-6.2-sol",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}}]
        }),
    })
    .await;
    let broken_provider = start_mock_provider(MockProviderMode::Json {
        status: 500,
        body: serde_json::json!({"error": {"message": "unavailable upstream"}}),
    })
    .await;

    let runtime_key_path = write_key_file("llm-test-key");
    let provider_key_path = write_key_file("provider-prefix-alias-key");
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
    - id: gpt-gate
      base_url: {provider_base}
      auth:
        api_key: file:{provider_key}
      timeout_ms: 1000
      retry_budget: 0
      enabled: true
    - id: broken-gate
      base_url: {broken_base}
      auth:
        api_key: file:{provider_key}
      timeout_ms: 1000
      retry_budget: 0
      enabled: true
  routes:
    - model: "gpt-*"
      provider_id: gpt-gate
      aliases: ["pool/gpt-*"]
      output_sanitization: false
      enabled: true
    - model: "special-*"
      provider_id: gpt-gate
      aliases: ["pool/gpt-special-*"]
      output_sanitization: false
      enabled: true
    - model: "exact-model"
      provider_id: gpt-gate
      aliases: ["pool/gpt-exact"]
      output_sanitization: false
      enabled: true
    - model: "*"
      provider_id: gpt-gate
      aliases: ["vendor/*"]
      output_sanitization: false
      enabled: true
    - model: "unavailable-*"
      provider_id: broken-gate
      aliases: ["pool/gpt-unavailable-*"]
      output_sanitization: false
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
"#,
        runtime_key = runtime_key_path.display(),
        provider_key = provider_key_path.display(),
        provider_base = provider.base_url,
        broken_base = broken_provider.base_url,
    ));

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .expect("client should build");

    for (index, model) in [
        "pool/gpt-6.2-sol",
        "POOL/GPT-6.2-Sol",
        "GPT-7-test",
        "pool/gpt-special-topic",
        "pool/gpt-exact",
        "vendor/other-model",
    ]
    .into_iter()
    .enumerate()
    {
        let response = client
            .post(format!("{}/v1/chat/completions", handle.base_url()))
            .header("authorization", "Bearer llm-test-key")
            .header("x-request-id", format!("req-prefix-alias-{index}"))
            .json(&serde_json::json!({
                "model": model,
                "stream": false,
                "messages": [{"role": "user", "content": "hello"}]
            }))
            .send()
            .await
            .expect("prefix alias request should complete");
        assert_eq!(response.status(), StatusCode::OK, "legacy {model}");
    }

    let captured = provider.captured_requests().await;
    let forwarded_models: Vec<&str> = captured
        .iter()
        .map(|request| request["model"].as_str().expect("upstream request carries a model"))
        .collect();
    assert_eq!(
        forwarded_models,
        vec![
            "gpt-6.2-sol",
            "gpt-6.2-Sol",
            "GPT-7-test",
            "special-topic",
            "exact-model",
            "other-model",
        ]
    );

    let response = client
        .post(format!("{}/v1/chat/completions", handle.base_url()))
        .header("authorization", "Bearer llm-test-key")
        .header("x-request-id", "req-prefix-alias-unavailable")
        .json(&serde_json::json!({
            "model": "pool/gpt-unavailable-x",
            "stream": false,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("unavailable prefix alias request should complete");
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        provider.request_count(),
        6,
        "an unavailable longest prefix must not fall through to a shorter prefix"
    );
    let broken = broken_provider.captured_requests().await;
    assert_eq!(broken.len(), 1);
    assert_eq!(broken[0]["model"], "unavailable-x");

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
    broken_provider.shutdown().await;
}
