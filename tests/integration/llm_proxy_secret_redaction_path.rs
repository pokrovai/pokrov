use std::time::Duration;

use reqwest::StatusCode;

use super::llm_proxy_test_support::{
    captured_logs, install_global_log_capture, start_mock_provider, write_key_file,
    write_runtime_config, MockProviderMode,
};

const GATEWAY_KEY: &str = "secret-redaction-gateway-key";
const PROVIDER_KEY: &str = "secret-redaction-provider-key-8f31";
const PROVIDER_HEADER: &str = "secret-redaction-provider-header-4c72";
const CLIENT_PASSTHROUGH_KEY: &str = "secret-redaction-client-key-9d15";

fn static_config(
    runtime_key: &std::path::Path,
    provider_key: &std::path::Path,
    provider_header_key: &std::path::Path,
    provider_base: &str,
    output_sanitization: bool,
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
      profile: strict
auth:
  upstream_auth_mode: static
sanitization:
  enabled: false
llm:
  providers:
    - id: echo
      base_url: {provider_base}
      auth:
        api_key: file:{provider_key}
        headers:
          x-api-key: file:{provider_header_key}
      timeout_ms: 1000
      retry_budget: 0
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: echo
      output_sanitization: {output_sanitization}
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: {output_sanitization}
"#,
        runtime_key = runtime_key.display(),
        provider_key = provider_key.display(),
        provider_header_key = provider_header_key.display(),
        provider_base = provider_base,
        output_sanitization = output_sanitization,
    )
}

fn passthrough_config(
    runtime_key: &std::path::Path,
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
      profile: strict
auth:
  upstream_auth_mode: passthrough
sanitization:
  enabled: false
llm:
  providers:
    - id: echo
      base_url: {provider_base}
      timeout_ms: 1000
      retry_budget: 0
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: echo
      output_sanitization: false
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
"#,
        runtime_key = runtime_key.display(),
        provider_base = provider_base,
    )
}

fn passthrough_with_header_config(
    runtime_key: &std::path::Path,
    provider_header_key: &std::path::Path,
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
      profile: strict
auth:
  upstream_auth_mode: passthrough
sanitization:
  enabled: false
llm:
  providers:
    - id: echo
      base_url: {provider_base}
      auth:
        headers:
          x-api-key: file:{provider_header_key}
      timeout_ms: 1000
      retry_budget: 0
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: echo
      output_sanitization: false
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
"#,
        runtime_key = runtime_key.display(),
        provider_header_key = provider_header_key.display(),
        provider_base = provider_base,
    )
}

fn test_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .expect("client should build")
}

fn assert_no_static_secrets(text: &str, label: &str) {
    assert!(!text.contains(PROVIDER_KEY), "{label} leaked the resolved API key: {text}");
    assert!(!text.contains(PROVIDER_HEADER), "{label} leaked a configured header: {text}");
    assert!(text.contains("[REDACTED]"), "{label} should show the redaction token: {text}");
}

#[tokio::test]
async fn static_provider_json_echo_is_redacted_for_client_and_logs() {
    let provider =
        start_mock_provider(MockProviderMode::EchoAuth { status: 200, stream: false }).await;

    let runtime_key_path = write_key_file(GATEWAY_KEY);
    let provider_key_path = write_key_file(PROVIDER_KEY);
    let provider_header_key_path = write_key_file(PROVIDER_HEADER);
    let config_path = write_runtime_config(&static_config(
        &runtime_key_path,
        &provider_key_path,
        &provider_header_key_path,
        &provider.base_url,
        false,
    ));

    let logs = install_global_log_capture();
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = test_client();

    let response = client
        .post(format!("{}/v1/chat/completions", handle.base_url()))
        .header("authorization", format!("Bearer {GATEWAY_KEY}"))
        .json(&serde_json::json!({
            "model": "gpt-4o-mini",
            "stream": false,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("request should complete");

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("json body expected");
    assert_no_static_secrets(&body, "client JSON body");

    let logs = captured_logs(&logs);
    assert!(!logs.contains(PROVIDER_KEY), "ordinary logs leaked the resolved API key");
    assert!(!logs.contains(PROVIDER_HEADER), "ordinary logs leaked a configured header");

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn static_provider_live_sse_echo_is_redacted_for_client_and_logs() {
    let provider =
        start_mock_provider(MockProviderMode::EchoAuth { status: 200, stream: true }).await;

    let runtime_key_path = write_key_file(GATEWAY_KEY);
    let provider_key_path = write_key_file(PROVIDER_KEY);
    let provider_header_key_path = write_key_file(PROVIDER_HEADER);
    let config_path = write_runtime_config(&static_config(
        &runtime_key_path,
        &provider_key_path,
        &provider_header_key_path,
        &provider.base_url,
        false,
    ));

    let logs = install_global_log_capture();
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = test_client();

    let response = client
        .post(format!("{}/v1/chat/completions", handle.base_url()))
        .header("authorization", format!("Bearer {GATEWAY_KEY}"))
        .json(&serde_json::json!({
            "model": "gpt-4o-mini",
            "stream": true,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("request should complete");

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("sse body expected");
    assert_no_static_secrets(&body, "client live SSE body");
    assert!(body.contains("data: [DONE]"), "SSE framing must survive scrubbing: {body}");

    let logs = captured_logs(&logs);
    assert!(!logs.contains(PROVIDER_KEY), "ordinary logs leaked the resolved API key");
    assert!(!logs.contains(PROVIDER_HEADER), "ordinary logs leaked a configured header");

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn sanitized_chat_without_evaluator_fails_closed_without_leaking_secrets() {
    let provider =
        start_mock_provider(MockProviderMode::EchoAuth { status: 200, stream: true }).await;

    let runtime_key_path = write_key_file(GATEWAY_KEY);
    let provider_key_path = write_key_file(PROVIDER_KEY);
    let provider_header_key_path = write_key_file(PROVIDER_HEADER);
    let config_path = write_runtime_config(&static_config(
        &runtime_key_path,
        &provider_key_path,
        &provider_header_key_path,
        &provider.base_url,
        true,
    ));

    let logs = install_global_log_capture();
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = test_client();

    let response = client
        .post(format!("{}/v1/chat/completions", handle.base_url()))
        .header("authorization", format!("Bearer {GATEWAY_KEY}"))
        .json(&serde_json::json!({
            "model": "gpt-4o-mini",
            "stream": true,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("request should complete");

    assert_eq!(
        response.status(),
        StatusCode::BAD_GATEWAY,
        "sanitized Chat must fail closed when no evaluator is configured"
    );
    let body = response.text().await.expect("json error body expected");
    assert!(body.contains("\"code\":\"upstream_error\""), "bounded setup error expected: {body}");
    assert!(!body.contains(PROVIDER_KEY), "the fail-closed body leaked the provider key");
    assert!(!body.contains(PROVIDER_HEADER), "the fail-closed body leaked a header value");
    assert!(!body.contains("[DONE]"), "a setup failure must not commit SSE success");

    let logs = captured_logs(&logs);
    assert!(!logs.contains(PROVIDER_KEY), "ordinary logs leaked the resolved API key");
    assert!(!logs.contains(PROVIDER_HEADER), "ordinary logs leaked a configured header");

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn passthrough_echo_body_is_unchanged_but_logs_hide_the_client_key() {
    let provider =
        start_mock_provider(MockProviderMode::EchoAuth { status: 200, stream: false }).await;

    let runtime_key_path = write_key_file(GATEWAY_KEY);
    let config_path =
        write_runtime_config(&passthrough_config(&runtime_key_path, &provider.base_url));

    let logs = install_global_log_capture();
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = test_client();

    let response = client
        .post(format!("{}/v1/chat/completions", handle.base_url()))
        .header("x-pokrov-api-key", GATEWAY_KEY)
        .header("authorization", format!("Bearer {CLIENT_PASSTHROUGH_KEY}"))
        .json(&serde_json::json!({
            "model": "gpt-4o-mini",
            "stream": false,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("request should complete");

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("json body expected");
    assert!(
        body.contains(CLIENT_PASSTHROUGH_KEY),
        "passthrough response bodies belong to the client and must stay unchanged: {body}"
    );
    assert!(!body.contains("[REDACTED]"), "passthrough bodies must not be rewritten: {body}");

    let logs = captured_logs(&logs);
    assert!(
        !logs.contains(CLIENT_PASSTHROUGH_KEY),
        "ordinary logs leaked the passthrough credential"
    );

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn passthrough_route_header_echo_is_redacted_while_client_key_survives() {
    let provider =
        start_mock_provider(MockProviderMode::EchoAuth { status: 200, stream: false }).await;

    let runtime_key_path = write_key_file(GATEWAY_KEY);
    let provider_header_key_path = write_key_file(PROVIDER_HEADER);
    let config_path = write_runtime_config(&passthrough_with_header_config(
        &runtime_key_path,
        &provider_header_key_path,
        &provider.base_url,
    ));

    let logs = install_global_log_capture();
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = test_client();

    let response = client
        .post(format!("{}/v1/chat/completions", handle.base_url()))
        .header("x-pokrov-api-key", GATEWAY_KEY)
        .header("authorization", format!("Bearer {CLIENT_PASSTHROUGH_KEY}"))
        .json(&serde_json::json!({
            "model": "gpt-4o-mini",
            "stream": false,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("request should complete");

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("json body expected");
    assert!(
        body.contains(CLIENT_PASSTHROUGH_KEY),
        "the client credential must stay unchanged in the response: {body}"
    );
    assert!(
        !body.contains(PROVIDER_HEADER),
        "a configured route header leaked to the client: {body}"
    );
    assert!(body.contains("[REDACTED]"), "the route header should be redacted: {body}");

    let logs = captured_logs(&logs);
    assert!(!logs.contains(PROVIDER_HEADER), "ordinary logs leaked the configured header");
    assert!(
        !logs.contains(CLIENT_PASSTHROUGH_KEY),
        "ordinary logs leaked the passthrough credential"
    );

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}
