use std::time::Duration;

use reqwest::StatusCode;
use serde_json::Value;

use crate::llm_proxy_test_support::{
    start_mock_provider, write_key_file, write_runtime_config, MockProviderMode,
};

const MODEL: &str = "gpt-4o-mini";

fn success_body() -> Value {
    serde_json::json!({
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "created": 1,
        "model": MODEL,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "ok"},
            "finish_reason": "stop"
        }]
    })
}

async fn post_endpoint(
    client: &reqwest::Client,
    base_url: &str,
    responses: bool,
    gateway_key: Option<&str>,
    provider_bearer: Option<&str>,
) -> reqwest::Response {
    let path = if responses { "/v1/responses" } else { "/v1/chat/completions" };
    let payload = if responses {
        serde_json::json!({"model": MODEL, "stream": false, "input": "hello"})
    } else {
        serde_json::json!({
            "model": MODEL,
            "stream": false,
            "messages": [{"role": "user", "content": "hello"}]
        })
    };
    let mut request = client.post(format!("{base_url}{path}")).json(&payload);
    if let Some(key) = gateway_key {
        request = request.header("x-pokrov-api-key", key);
    }
    if let Some(bearer) = provider_bearer {
        request = request.header("authorization", format!("Bearer {bearer}"));
    }
    request.send().await.expect("request should complete")
}

#[tokio::test]
async fn provider_auth_override_mixed_modes_use_independent_credentials() {
    {
        let provider =
            start_mock_provider(MockProviderMode::Json { status: 200, body: success_body() })
                .await;
        let gateway_key_path = write_key_file("gateway-static-global-key");
        let provider_key_path = write_key_file("provider-static-fallback-key");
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
    - key: file:{gateway_key}
      profile: strict
auth:
  upstream_auth_mode: static
sanitization:
  enabled: false
llm:
  providers:
    - id: openai
      base_url: {provider_base}
      upstream_auth_mode: passthrough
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
            gateway_key = gateway_key_path.display(),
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
        let base_url = handle.base_url().to_string();
        let mut expected_auth = Vec::new();

        for (responses, bearer) in [
            (false, "provider-request-chat-token"),
            (true, "provider-request-responses-token"),
        ] {
            let response = post_endpoint(
                &client,
                &base_url,
                responses,
                Some("gateway-static-global-key"),
                Some(bearer),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body: Value = response.json().await.expect("success json body expected");
            if responses {
                assert!(body["output"].is_array());
            } else {
                assert!(body["choices"].is_array());
            }
            expected_auth.push(Some(format!("Bearer {bearer}")));

            let missing = post_endpoint(
                &client,
                &base_url,
                responses,
                Some("gateway-static-global-key"),
                None,
            )
            .await;
            assert_eq!(missing.status(), StatusCode::UNPROCESSABLE_ENTITY);
            let body: Value = missing.json().await.expect("missing credential json body expected");
            assert_eq!(body["error"]["code"], "upstream_credential_missing");
            assert_eq!(
                provider.request_count(),
                expected_auth.len(),
                "missing provider credential must not dispatch upstream"
            );

            let gateway_failure = post_endpoint(
                &client,
                &base_url,
                responses,
                Some("wrong-gateway-key"),
                Some(bearer),
            )
            .await;
            assert_eq!(gateway_failure.status(), StatusCode::UNAUTHORIZED);
            let body: Value =
                gateway_failure.json().await.expect("gateway failure json body expected");
            assert_eq!(body["error"]["code"], "gateway_unauthorized");
            assert_eq!(
                provider.request_count(),
                expected_auth.len(),
                "gateway authentication failure must not dispatch upstream"
            );
        }

        let captured = provider.captured_authorization_headers().await;
        assert_eq!(captured, expected_auth);

        handle.shutdown().await.expect("shutdown should succeed");
        provider.shutdown().await;
    }

    {
        let provider =
            start_mock_provider(MockProviderMode::Json { status: 200, body: success_body() })
                .await;
        let gateway_key_path = write_key_file("gateway-inherit-global-key");
        let provider_key_path = write_key_file("provider-static-override-key");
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
    - key: file:{gateway_key}
      profile: strict
auth:
  upstream_auth_mode: passthrough
sanitization:
  enabled: false
llm:
  providers:
    - id: openai
      base_url: {provider_base}
      upstream_auth_mode: static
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
            gateway_key = gateway_key_path.display(),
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
        let base_url = handle.base_url().to_string();
        let mut expected_auth = Vec::new();

        for (responses, bearer) in [
            (false, None),
            (true, Some("inbound-provider-token-must-be-ignored")),
        ] {
            let response = post_endpoint(
                &client,
                &base_url,
                responses,
                Some("gateway-inherit-global-key"),
                bearer,
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body: Value = response.json().await.expect("success json body expected");
            if responses {
                assert!(body["output"].is_array());
            } else {
                assert!(body["choices"].is_array());
            }
            expected_auth.push(Some("Bearer provider-static-override-key".to_string()));

            let gateway_failure = post_endpoint(
                &client,
                &base_url,
                responses,
                Some("wrong-gateway-key"),
                bearer,
            )
            .await;
            assert_eq!(gateway_failure.status(), StatusCode::UNAUTHORIZED);
            let body: Value =
                gateway_failure.json().await.expect("gateway failure json body expected");
            assert_eq!(body["error"]["code"], "gateway_unauthorized");
            assert_eq!(
                provider.request_count(),
                expected_auth.len(),
                "gateway authentication failure must not dispatch upstream"
            );
        }

        let captured = provider.captured_authorization_headers().await;
        assert_eq!(captured, expected_auth);

        handle.shutdown().await.expect("shutdown should succeed");
        provider.shutdown().await;
    }
}
