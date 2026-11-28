use std::time::Duration;

use reqwest::StatusCode;

use super::llm_proxy_test_support::{
    start_mock_provider, write_key_file, write_runtime_config, MockProviderMode,
};

const REHYDRATION_KEY: &str = "wildcard-veto-rehydration-key";

fn veto_config(
    runtime_key: &std::path::Path,
    provider_key: &std::path::Path,
    rehydration_key: &std::path::Path,
    provider_base: &str,
    rule_pattern: &str,
    model: &str,
    aliases: &str,
) -> String {
    format!(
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
      profile: custom
sanitization:
  enabled: true
  default_profile: custom
  rehydration_key: file:{rehydration_key}
  profiles:
    custom:
      mode_default: enforce
      categories:
        secrets: allow
        pii: allow
        corporate_markers: allow
        custom: allow
      mask_visible_suffix: 4
      custom_rules:
        - id: custom.marker
          category: custom
          pattern: '{rule_pattern}'
          action: replace
          replacement: "[PKV_TOKEN]"
          priority: 100
          enabled: true
llm:
  providers:
    - id: mock
      base_url: {provider_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
  routes:
    - model: {model}
      provider_id: mock
      {aliases}
      output_sanitization: false
      enabled: true
  defaults:
    profile_id: custom
    output_sanitization: false
"#,
        runtime_key = runtime_key.display(),
        provider_key = provider_key.display(),
        rehydration_key = rehydration_key.display(),
        provider_base = provider_base,
        rule_pattern = rule_pattern,
        model = model,
        aliases = aliases,
    )
}

fn success_body() -> serde_json::Value {
    serde_json::json!({
        "id": "chatcmpl-wildcard-veto",
        "object": "chat.completion",
        "created": 1,
        "model": "mock",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}}]
    })
}

#[tokio::test]
async fn wildcard_route_blocks_model_transformed_by_policy_without_upstream_call() {
    let provider = start_mock_provider(MockProviderMode::Json { status: 200, body: success_body() })
        .await;
    let runtime_key_path = write_key_file("llm-test-key");
    let provider_key_path = write_key_file("provider-wildcard-key");
    let rehydration_key_path = write_key_file(REHYDRATION_KEY);
    let config_path = write_runtime_config(&veto_config(
        &runtime_key_path,
        &provider_key_path,
        &rehydration_key_path,
        &provider.base_url,
        r"glm-5\.4",
        "\"zai/*\"",
        "",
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
        .expect("request should complete");

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = response.text().await.expect("error body should be readable");
    assert!(body.contains("policy_blocked"), "expected policy_blocked, got {body}");
    assert!(
        body.contains("model field was modified by policy for a wildcard route"),
        "expected wildcard veto message, got {body}"
    );
    assert!(!body.contains("glm-5.4"), "rejected model value must not leak into the error");
    assert_eq!(provider.request_count(), 0, "vetoed wildcard request must not reach upstream");

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn wildcard_route_forwards_unchanged_padded_model_while_message_is_sanitized() {
    let provider = start_mock_provider(MockProviderMode::Json { status: 200, body: success_body() })
        .await;
    let runtime_key_path = write_key_file("llm-test-key");
    let provider_key_path = write_key_file("provider-wildcard-key");
    let rehydration_key_path = write_key_file(REHYDRATION_KEY);
    let config_path = write_runtime_config(&veto_config(
        &runtime_key_path,
        &provider_key_path,
        &rehydration_key_path,
        &provider.base_url,
        "andromeda",
        "\"zai/*\"",
        "",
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
            "model": "  Zai/GLM-5.4  ",
            "stream": false,
            "messages": [{"role": "user", "content": "project andromeda update"}]
        }))
        .send()
        .await
        .expect("request should succeed");

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(provider.request_count(), 1);

    let captured = provider.captured_requests().await;
    assert_eq!(captured.len(), 1);
    assert_eq!(
        captured[0]["model"],
        serde_json::json!("Zai/GLM-5.4"),
        "wildcard model must be forwarded trimmed with original case"
    );
    let upstream_text =
        serde_json::to_string(&captured[0]).expect("captured request should serialize");
    assert!(upstream_text.contains("__PKV_"), "message policy transform must reach upstream");
    assert!(!upstream_text.contains("andromeda"), "raw message marker must not reach upstream");

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn exact_alias_still_forwards_configured_canonical_model() {
    let provider = start_mock_provider(MockProviderMode::Json { status: 200, body: success_body() })
        .await;
    let runtime_key_path = write_key_file("llm-test-key");
    let provider_key_path = write_key_file("provider-wildcard-key");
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
    - id: mock
      base_url: {provider_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: mock
      aliases: [team-default]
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
            "model": "TEAM-DEFAULT",
            "stream": false,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("alias request should succeed");

    assert_eq!(response.status(), StatusCode::OK);
    let captured = provider.captured_requests().await;
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0]["model"], serde_json::json!("gpt-4o-mini"));

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}
