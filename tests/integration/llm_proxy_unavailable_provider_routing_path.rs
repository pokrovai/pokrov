use std::{path::PathBuf, time::Duration};

use reqwest::StatusCode;

use super::llm_proxy_test_support::{
    start_mock_provider, write_key_file, write_runtime_config, MockProviderHandle,
    MockProviderMode,
};

fn runtime_config(providers: &str, routes: &str, strict_provider_resolution: bool) -> PathBuf {
    let runtime_key_path = write_key_file("llm-test-key");
    write_runtime_config(&format!(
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
  fail_on_unresolved_provider_keys: {strict_provider_resolution}
  api_keys:
    - key: file:{runtime_key}
      profile: strict
sanitization:
  enabled: false
llm:
  providers:
{providers}
  routes:
{routes}
  defaults:
    profile_id: strict
    output_sanitization: false
"#,
        runtime_key = runtime_key_path.display(),
        strict_provider_resolution = strict_provider_resolution,
        providers = providers,
        routes = routes,
    ))
}

fn missing_key_path(label: &str) -> String {
    std::env::temp_dir()
        .join(format!(
            "pokrov-missing-{label}-{}-{}.key",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock should be after epoch")
                .as_nanos()
        ))
        .to_string_lossy()
        .to_string()
}

fn success_body() -> serde_json::Value {
    serde_json::json!({
        "id": "chatcmpl-unavailable-provider",
        "object": "chat.completion",
        "created": 1,
        "model": "mock",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}}]
    })
}

async fn send_chat(
    client: &reqwest::Client,
    base_url: &str,
    model: &str,
) -> reqwest::Response {
    client
        .post(format!("{base_url}/v1/chat/completions"))
        .header("authorization", "Bearer llm-test-key")
        .json(&serde_json::json!({
            "model": model,
            "stream": false,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("request should complete")
}

async fn assert_unavailable(response: reqwest::Response) {
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: serde_json::Value = response.json().await.expect("json error body expected");
    assert_eq!(body["error"]["code"], "upstream_unavailable");
}

async fn catalog_ids(client: &reqwest::Client, base_url: &str) -> Vec<String> {
    let response = client
        .get(format!("{base_url}/v1/models"))
        .header("authorization", "Bearer llm-test-key")
        .send()
        .await
        .expect("models request should succeed");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await.expect("json catalog expected");
    body["data"]
        .as_array()
        .expect("catalog data should be an array")
        .iter()
        .filter_map(|entry| entry["id"].as_str().map(str::to_string))
        .collect()
}

async fn shutdown_runtime_and_providers(
    handle: pokrov_runtime::bootstrap::RuntimeHandle,
    providers: Vec<MockProviderHandle>,
) {
    handle.shutdown().await.expect("shutdown should succeed");
    for provider in providers {
        provider.shutdown().await;
    }
}

#[tokio::test]
async fn unavailable_provider_streaming_responses_returns_503_without_upstream_hit() {
    let provider =
        start_mock_provider(MockProviderMode::Json { status: 200, body: success_body() }).await;
    let missing_key = missing_key_path("responses-stream-down");

    let providers = format!(
        r#"    - id: responses-down
      base_url: {base}
      auth:
        api_key: file:{missing_key}
      enabled: true
"#,
        base = provider.base_url,
        missing_key = missing_key,
    );
    let routes = r#"    - model: gpt-4o-mini
      provider_id: responses-down
      output_sanitization: false
      enabled: true
"#;

    let config_path = runtime_config(&providers, routes, false);
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start with an unavailable provider");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .expect("client should build");

    let response = client
        .post(format!("{}/v1/responses", handle.base_url()))
        .header("authorization", "Bearer llm-test-key")
        .json(&serde_json::json!({
            "model": "gpt-4o-mini",
            "stream": true,
            "input": "hello"
        }))
        .send()
        .await
        .expect("responses stream request should complete");

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: serde_json::Value = response.json().await.expect("json error body expected");
    assert_eq!(body["error"]["code"], "upstream_unavailable");
    assert_eq!(provider.request_count(), 0, "route-unavailable must not contact upstream");

    shutdown_runtime_and_providers(handle, vec![provider]).await;
}

#[tokio::test]
async fn unavailable_exact_and_alias_routes_keep_precedence_over_healthy_wildcard() {
    let exact_up =
        start_mock_provider(MockProviderMode::Json { status: 200, body: success_body() }).await;
    let wild_up =
        start_mock_provider(MockProviderMode::Json { status: 200, body: success_body() }).await;
    let provider_key_path = write_key_file("provider-up-key");
    let missing_key = missing_key_path("exact-down");

    let providers = format!(
        r#"    - id: exact-down
      base_url: {exact_base}
      auth:
        api_key: file:{missing_key}
      enabled: true
    - id: exact-up
      base_url: {exact_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
    - id: wild-up
      base_url: {wild_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
"#,
        exact_base = exact_up.base_url,
        wild_base = wild_up.base_url,
        missing_key = missing_key,
        provider_key = provider_key_path.display(),
    );
    let routes = r#"    - model: gpt-4o-mini
      provider_id: exact-down
      aliases: [team-mini]
      output_sanitization: false
      enabled: true
    - model: gpt-4.1-mini
      provider_id: exact-up
      aliases: [openai/gpt-4.1-mini]
      output_sanitization: false
      enabled: true
    - model: "*"
      provider_id: wild-up
      output_sanitization: false
      enabled: true
"#;

    let config_path = runtime_config(&providers, routes, false);
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start with an unavailable provider");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .expect("client should build");
    let base_url = handle.base_url();

    assert_unavailable(send_chat(&client, &base_url, "gpt-4o-mini").await).await;
    assert_unavailable(send_chat(&client, &base_url, "TEAM-MINI").await).await;
    assert_eq!(exact_up.request_count(), 0);
    assert_eq!(wild_up.request_count(), 0);

    let healthy_exact = send_chat(&client, &base_url, "gpt-4.1-mini").await;
    assert_eq!(healthy_exact.status(), StatusCode::OK);
    let healthy_wildcard = send_chat(&client, &base_url, "unknown-model").await;
    assert_eq!(healthy_wildcard.status(), StatusCode::OK);
    assert_eq!(exact_up.request_count(), 1);
    assert_eq!(wild_up.request_count(), 1);

    let ids = catalog_ids(&client, &base_url).await;
    assert!(ids.contains(&"gpt-4.1-mini".to_string()));
    assert!(ids.contains(&"openai/gpt-4.1-mini".to_string()));
    assert!(!ids.contains(&"gpt-4o-mini".to_string()));
    assert!(!ids.contains(&"team-mini".to_string()));
    assert!(!ids.contains(&"*".to_string()));

    let ready = client
        .get(format!("{}/ready", &base_url))
        .send()
        .await
        .expect("ready request should succeed");
    assert_eq!(ready.status(), StatusCode::OK);

    shutdown_runtime_and_providers(handle, vec![exact_up, wild_up]).await;
}

#[tokio::test]
async fn unavailable_longer_wildcard_keeps_precedence_over_healthy_shorter_wildcard() {
    let provider =
        start_mock_provider(MockProviderMode::Json { status: 200, body: success_body() }).await;
    let provider_key_path = write_key_file("provider-up-key");
    let missing_key = missing_key_path("wild-down");

    let providers = format!(
        r#"    - id: wild-down
      base_url: {base}
      auth:
        api_key: file:{missing_key}
      enabled: true
    - id: wild-up
      base_url: {base}
      auth:
        api_key: file:{provider_key}
      enabled: true
"#,
        base = provider.base_url,
        missing_key = missing_key,
        provider_key = provider_key_path.display(),
    );
    let routes = r#"    - model: "zai/glm-*"
      provider_id: wild-down
      output_sanitization: false
      enabled: true
    - model: "zai/*"
      provider_id: wild-up
      output_sanitization: false
      enabled: true
"#;

    let config_path = runtime_config(&providers, routes, false);
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start with an unavailable provider");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .expect("client should build");
    let base_url = handle.base_url();

    assert_unavailable(send_chat(&client, &base_url, "zai/glm-5.4").await).await;
    assert_eq!(provider.request_count(), 0, "longer wildcard must not fall back to shorter");

    let healthy = send_chat(&client, &base_url, "zai/other").await;
    assert_eq!(healthy.status(), StatusCode::OK);
    assert_eq!(provider.request_count(), 1);

    let ids = catalog_ids(&client, &base_url).await;
    assert!(ids.is_empty(), "wildcard routes never appear in the catalog");

    let ready = client
        .get(format!("{}/ready", &base_url))
        .send()
        .await
        .expect("ready request should succeed");
    assert_eq!(ready.status(), StatusCode::OK);

    shutdown_runtime_and_providers(handle, vec![provider]).await;
}

#[tokio::test]
async fn missing_header_in_multi_header_set_marks_provider_unavailable() {
    let provider =
        start_mock_provider(MockProviderMode::Json { status: 200, body: success_body() }).await;
    let provider_key_path = write_key_file("provider-key");
    let header_key_path = write_key_file("provider-header-value");
    let missing_header_path = missing_key_path("header");

    let providers = format!(
        r#"    - id: headers-down
      base_url: {base}
      auth:
        api_key: file:{provider_key}
        headers:
          x-api-key: file:{header_key}
          x-extra: file:{missing_header}
      enabled: true
"#,
        base = provider.base_url,
        provider_key = provider_key_path.display(),
        header_key = header_key_path.display(),
        missing_header = missing_header_path,
    );
    let routes = r#"    - model: gpt-4o-mini
      provider_id: headers-down
      output_sanitization: false
      enabled: true
"#;

    let config_path = runtime_config(&providers, routes, false);
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start with an unresolved provider header");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .expect("client should build");
    let base_url = handle.base_url();

    assert_unavailable(send_chat(&client, &base_url, "gpt-4o-mini").await).await;
    assert_eq!(provider.request_count(), 0, "partial header set must never be sent");

    let ids = catalog_ids(&client, &base_url).await;
    assert!(ids.is_empty());
    let ready = client
        .get(format!("{}/ready", &base_url))
        .send()
        .await
        .expect("ready request should succeed");
    assert_eq!(ready.status(), StatusCode::SERVICE_UNAVAILABLE);

    shutdown_runtime_and_providers(handle, vec![provider]).await;
}

#[tokio::test]
async fn invalid_resolved_header_value_marks_provider_unavailable_for_strict_and_nonfatal_startup() {
    let provider =
        start_mock_provider(MockProviderMode::Json { status: 200, body: success_body() }).await;
    let invalid_header_path = write_key_file("bad\nvalue");

    let providers = format!(
        r#"    - id: headers-invalid
      base_url: {base}
      auth:
        headers:
          x-api-key: file:{invalid_header}
      enabled: true
"#,
        base = provider.base_url,
        invalid_header = invalid_header_path.display(),
    );
    let routes = r#"    - model: gpt-4o-mini
      provider_id: headers-invalid
      output_sanitization: false
      enabled: true
"#;

    for strict in [true, false] {
        let config_path = runtime_config(&providers, routes, strict);
        let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "invalid resolved header value must not abort startup (strict={strict}): {error}"
                )
            });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()
            .expect("client should build");
        let base_url = handle.base_url();

        assert_unavailable(send_chat(&client, &base_url, "gpt-4o-mini").await).await;
        assert_eq!(provider.request_count(), 0);

        handle.shutdown().await.expect("shutdown should succeed");
    }

    provider.shutdown().await;
}

#[tokio::test]
async fn all_unavailable_routes_report_not_ready_and_empty_catalog() {
    let provider =
        start_mock_provider(MockProviderMode::Json { status: 200, body: success_body() }).await;
    let missing_a = missing_key_path("all-down-a");
    let missing_b = missing_key_path("all-down-b");

    let providers = format!(
        r#"    - id: down-a
      base_url: {base}
      auth:
        api_key: file:{missing_a}
      enabled: true
    - id: down-b
      base_url: {base}
      auth:
        api_key: file:{missing_b}
      enabled: true
"#,
        base = provider.base_url,
        missing_a = missing_a,
        missing_b = missing_b,
    );
    let routes = r#"    - model: gpt-4o-mini
      provider_id: down-a
      aliases: [team-mini]
      output_sanitization: false
      enabled: true
    - model: gpt-4.1-mini
      provider_id: down-b
      output_sanitization: false
      enabled: true
"#;

    let config_path = runtime_config(&providers, routes, false);
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start with all providers unavailable");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .expect("client should build");
    let base_url = handle.base_url();

    let ids = catalog_ids(&client, &base_url).await;
    assert!(ids.is_empty());
    assert_unavailable(send_chat(&client, &base_url, "gpt-4o-mini").await).await;

    let ready = client
        .get(format!("{}/ready", &base_url))
        .send()
        .await
        .expect("ready request should succeed");
    assert_eq!(ready.status(), StatusCode::SERVICE_UNAVAILABLE);

    assert_eq!(provider.request_count(), 0);
    shutdown_runtime_and_providers(handle, vec![provider]).await;
}
