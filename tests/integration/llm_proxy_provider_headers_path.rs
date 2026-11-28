use std::time::Duration;

use reqwest::StatusCode;

use super::llm_proxy_test_support::{
    start_mock_provider, write_key_file, write_runtime_config, MockProviderMode,
};

const REHYDRATION_KEY: &str = "provider-headers-rehydration-key";

fn provider_headers_config(
    runtime_key: &std::path::Path,
    provider_key: &std::path::Path,
    provider_header_key: &std::path::Path,
    rehydration_key: &std::path::Path,
    provider_base: &str,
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
auth:
  upstream_auth_mode: static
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
        - id: custom.acme_marker
          category: custom
          pattern: "(?i)acme"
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
        headers:
          x-api-key: file:{provider_header_key}
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: mock
      output_sanitization: true
      enabled: true
  defaults:
    profile_id: custom
    output_sanitization: true
"#,
        runtime_key = runtime_key.display(),
        provider_key = provider_key.display(),
        provider_header_key = provider_header_key.display(),
        rehydration_key = rehydration_key.display(),
        provider_base = provider_base,
    )
}

#[tokio::test]
async fn llm_provider_headers_forwarded_upstream_and_tokens_restored() {
    let provider = start_mock_provider(MockProviderMode::EchoJson { status: 200 }).await;

    let runtime_key_path = write_key_file("gateway-test-key");
    let provider_key_path = write_key_file("provider-key");
    let provider_header_key_path = write_key_file("provider-header-key");
    let rehydration_key_path = write_key_file(REHYDRATION_KEY);
    let config_path = write_runtime_config(&provider_headers_config(
        &runtime_key_path,
        &provider_key_path,
        &provider_header_key_path,
        &rehydration_key_path,
        &provider.base_url,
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
        .header("authorization", "Bearer gateway-test-key")
        .json(&serde_json::json!({
            "model": "gpt-4o-mini",
            "stream": false,
            "messages": [{
                "role": "user",
                "content": "ACME and acme"
            }]
        }))
        .send()
        .await
        .expect("request should complete");

    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await.expect("json body expected");
    let content = body["choices"][0]["message"]["content"]
        .as_str()
        .expect("assistant content should be a string");
    assert!(content.contains("ACME"), "client must see the restored original word");
    assert!(content.contains("acme"), "client must see the restored original word");
    assert!(!content.contains("__PKV_"), "client must not see raw tokens");

    let captured = provider.captured_requests().await;
    assert_eq!(captured.len(), 1);
    let captured_text =
        serde_json::to_string(&captured[0]).expect("captured request should serialize");
    assert!(captured_text.contains("__PKV_"), "upstream must see deterministic tokens");
    assert!(!captured_text.contains("ACME"), "upstream must not see the raw marker");
    assert!(!captured_text.contains("acme"), "upstream must not see the raw marker");

    assert_eq!(
        provider.captured_authorization_headers().await,
        vec![Some("Bearer provider-key".to_string())]
    );
    assert_eq!(
        provider.captured_x_api_key_headers().await,
        vec![Some("provider-header-key".to_string())]
    );

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn llm_provider_headers_never_reach_client_error_responses() {
    let provider = start_mock_provider(MockProviderMode::EchoHeaderError {
        status: 400,
        header_name: "x-api-key".to_string(),
    })
    .await;

    let header_secret = "provider-header-error-sentinel-9a4d";
    let runtime_key_path = write_key_file("gateway-test-key");
    let provider_key_path = write_key_file("provider-key");
    let provider_header_key_path = write_key_file(header_secret);
    let rehydration_key_path = write_key_file(REHYDRATION_KEY);
    let config_path = write_runtime_config(&provider_headers_config(
        &runtime_key_path,
        &provider_key_path,
        &provider_header_key_path,
        &rehydration_key_path,
        &provider.base_url,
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
        .header("authorization", "Bearer gateway-test-key")
        .json(&serde_json::json!({
            "model": "gpt-4o-mini",
            "stream": false,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("request should complete");

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body_text = response.text().await.expect("error body expected");
    assert!(
        !body_text.contains(header_secret),
        "client error body leaked the provider header secret: {body_text}"
    );
    let body: serde_json::Value =
        serde_json::from_str(&body_text).expect("json error body expected");
    assert_eq!(body["error"]["code"], "upstream_error");
    assert_eq!(body["error"]["message"], "upstream request failed");

    assert_eq!(
        provider.captured_x_api_key_headers().await,
        vec![Some(header_secret.to_string())],
        "the exact route must forward the configured static header"
    );
    assert_eq!(provider.request_count(), 1, "client errors must not be retried");

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}
