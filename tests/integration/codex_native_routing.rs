use std::{collections::BTreeMap, sync::Arc, time::Duration};

use axum::{
    body::Body,
    http::{header, HeaderValue, Request, StatusCode},
};
use pokrov_config::model::LlmConfig;
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};

use crate::{
    codex_test_support::{
        codex_app_with_config, codex_headers, codex_request, response_json, send_router,
        start_codex_provider, CodexAppOptions, CodexProviderResponse, CORPORATE_SECRET,
        GATEWAY_KEY, NATIVE_MODEL, RESPONSES_PATH,
    },
    llm_proxy_test_support::{
        ensure_global_log_capture_installed, start_mock_provider, write_key_file,
        write_runtime_config, MockProviderMode,
    },
};

fn native_success(id: &str) -> Value {
    json!({
        "id": id,
        "object": "response",
        "status": "completed",
        "output": [{
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "ok"}]
        }]
    })
}

fn chat_success() -> Value {
    json!({
        "id": "chatcmpl-routing",
        "object": "chat.completion",
        "created": 1,
        "model": "gpt-4o-mini",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "ok"},
            "finish_reason": "stop"
        }]
    })
}

fn chat_request(model: &str) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": model,
                "stream": false,
                "messages": [{"role": "user", "content": "hello"}]
            }))
            .expect("chat body"),
        ))
        .expect("chat request");
    let headers = request.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert("x-pokrov-api-key", HeaderValue::from_static(GATEWAY_KEY));
    request
}

fn native_request(model: &str, request_id: &str) -> Request<Body> {
    let mut headers = codex_headers(GATEWAY_KEY, "oauth-routing", "acct-routing");
    headers.insert(
        "x-request-id",
        HeaderValue::from_str(request_id).expect("request id"),
    );
    codex_request(
        RESPONSES_PATH,
        headers,
        json!({"model": model, "stream": false, "input": "routing"}),
    )
}

fn routing_config(native_base: &str, legacy_base: &str) -> LlmConfig {
    let value = json!({
        "providers": [
            {
                "id": "codex-healthy",
                "base_url": native_base,
                "upstream_path": "/responses",
                "codex_passthrough": true,
                "upstream_auth_mode": "passthrough",
                "auth": {
                    "api_key": "",
                    "headers": {"X-Upstream-Api-Key": "env:CORPORATE"}
                },
                "timeout_ms": 5000,
                "retry_budget": 0,
                "enabled": true
            },
            {
                "id": "codex-unavailable",
                "base_url": "https://unavailable.corp.example/v1",
                "upstream_path": "/responses",
                "codex_passthrough": true,
                "upstream_auth_mode": "passthrough",
                "auth": {
                    "api_key": "",
                    "headers": {
                        "X-Upstream-Api-Key": "env:CORPORATE",
                        "X-Extra-Header": "env:MISSING"
                    }
                },
                "timeout_ms": 5000,
                "retry_budget": 0,
                "enabled": true
            },
            {
                "id": "legacy",
                "base_url": legacy_base,
                "auth": {"api_key": "env:LEGACY"},
                "timeout_ms": 5000,
                "retry_budget": 0,
                "enabled": true
            }
        ],
        "routes": [
            {
                "model": NATIVE_MODEL,
                "provider_id": "codex-healthy",
                "aliases": ["codex/gpt-5.4"],
                "output_sanitization": false,
                "enabled": true
            },
            {
                "model": "native-unavailable-model",
                "provider_id": "codex-unavailable",
                "aliases": ["missing-corporate"],
                "output_sanitization": false,
                "enabled": true
            },
            {
                "model": "team/native-*",
                "provider_id": "codex-unavailable",
                "output_sanitization": false,
                "enabled": true
            },
            {
                "model": "team/*",
                "provider_id": "codex-healthy",
                "output_sanitization": false,
                "enabled": true
            },
            {
                "model": "legacy/native-*",
                "provider_id": "codex-healthy",
                "output_sanitization": false,
                "enabled": true
            },
            {
                "model": "legacy/*",
                "provider_id": "legacy",
                "output_sanitization": false,
                "enabled": true
            },
            {
                "model": "native/special-*",
                "provider_id": "legacy",
                "output_sanitization": false,
                "enabled": true
            },
            {
                "model": "native/*",
                "provider_id": "codex-healthy",
                "output_sanitization": false,
                "enabled": true
            },
            {
                "model": "gpt-4o-mini",
                "provider_id": "legacy",
                "aliases": ["openai/gpt-4o-mini"],
                "output_sanitization": false,
                "enabled": true
            }
        ],
        "defaults": {
            "profile_id": "strict",
            "output_sanitization": false,
            "stream_sanitization_max_buffer_bytes": 1_048_576
        }
    });
    serde_json::from_value(value).expect("routing config deserializes")
}

async fn send_and_json(
    app: &axum::Router,
    request: Request<Body>,
) -> (StatusCode, Value) {
    let response = send_router(app, request).await;
    let status = response.status();
    (status, response_json(response).await)
}

#[tokio::test]
async fn codex_native_routing_isolation_and_secret_failure() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(
        (0..4)
            .map(|index| CodexProviderResponse::Json {
                status: 200,
                body: native_success(&format!("resp-routing-{index}")),
            })
            .collect(),
    )
    .await;
    let legacy_provider = start_mock_provider(MockProviderMode::Json {
        status: 200,
        body: chat_success(),
    })
    .await;
    let config = routing_config(&provider.base_url, &legacy_provider.base_url);
    let resolved_keys = BTreeMap::from([("legacy".to_string(), "legacy-static-key".to_string())]);
    let resolved_headers = BTreeMap::from([
        (
            "codex-healthy".to_string(),
            BTreeMap::from([(
                "X-Upstream-Api-Key".to_string(),
                CORPORATE_SECRET.to_string(),
            )]),
        ),
        (
            "codex-unavailable".to_string(),
            BTreeMap::from([(
                "X-Upstream-Api-Key".to_string(),
                CORPORATE_SECRET.to_string(),
            )]),
        ),
    ]);
    let mut options = CodexAppOptions::new(&provider.base_url, metrics);
    options.provider_base_url = provider.base_url.clone();
    let app = codex_app_with_config(options, config, resolved_keys, resolved_headers).await;

    for (model, request_id) in [
        ("gpt-5.4", "req-route-canonical"),
        ("codex/gpt-5.4", "req-route-alias"),
        ("native/deep-model", "req-route-wildcard"),
        ("legacy/native-1", "req-route-overlap-native"),
    ] {
        let (status, body) = send_and_json(&app, native_request(model, request_id)).await;
        assert_eq!(status, StatusCode::OK, "native {model}: {body}");
        assert_eq!(body["object"], "response");
    }
    assert_eq!(provider.request_count(), 4, "healthy native routes only");
    let captured = provider.captured_requests().await;
    assert_eq!(captured.len(), 4);
    assert_eq!(captured[0].json_body()["model"], NATIVE_MODEL);
    assert_eq!(captured[1].json_body()["model"], NATIVE_MODEL);
    assert_eq!(captured[2].json_body()["model"], "native/deep-model");
    assert_eq!(captured[3].json_body()["model"], "legacy/native-1");
    for request in &captured {
        assert_eq!(request.path, "/v1/responses");
        assert_eq!(
            request.values("x-upstream-api-key"),
            vec![CORPORATE_SECRET]
        );
        assert_eq!(request.values("authorization"), vec!["Bearer oauth-routing"]);
        assert_eq!(request.values("chatgpt-account-id"), vec!["acct-routing"]);
    }

    for (model, request_id, expected_status) in [
        ("native-unavailable-model", "req-route-missing-exact", StatusCode::SERVICE_UNAVAILABLE),
        ("missing-corporate", "req-route-missing-alias", StatusCode::SERVICE_UNAVAILABLE),
        ("team/native-1", "req-route-missing-longest", StatusCode::SERVICE_UNAVAILABLE),
        ("native/special-1", "req-route-overlap-ordinary", StatusCode::UNPROCESSABLE_ENTITY),
        ("legacy/plain-1", "req-route-ordinary-winner", StatusCode::UNPROCESSABLE_ENTITY),
        (
            "unknown-native-sentinel",
            "req-route-unknown-native",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let (status, body) = send_and_json(&app, native_request(model, request_id)).await;
        assert_eq!(status, expected_status, "native {model}: {body}");
        let code = if expected_status == StatusCode::SERVICE_UNAVAILABLE {
            "upstream_unavailable"
        } else {
            "model_not_routed"
        };
        assert_eq!(body["error"]["code"], code, "native {model}");
        assert_eq!(provider.request_count(), 4, "no fallback after native {model}");
        assert_eq!(legacy_provider.request_count(), 0, "no alternate submission for {model}");
    }

    for (model, request_id) in [
        ("gpt-4o-mini", "req-route-chat-exact"),
        ("openai/gpt-4o-mini", "req-route-chat-alias"),
        ("legacy/plain-1", "req-route-chat-wildcard"),
        ("native/special-1", "req-route-chat-longest"),
    ] {
        let (status, body) = send_and_json(&app, {
            let mut request = chat_request(model);
            request.headers_mut().insert(
                "x-request-id",
                HeaderValue::from_str(request_id).expect("request id"),
            );
            request
        })
        .await;
        assert_eq!(status, StatusCode::OK, "ordinary {model}: {body}");
        assert!(body["choices"].is_array());
    }
    assert_eq!(legacy_provider.request_count(), 4, "ordinary legacy routes only");
    assert_eq!(provider.request_count(), 4, "ordinary requests must not reach native");

    for (model, request_id) in [
        ("gpt-5.4", "req-route-chat-native-exact"),
        ("codex/gpt-5.4", "req-route-chat-native-alias"),
        ("native/deep-model", "req-route-chat-native-wildcard"),
        ("legacy/native-1", "req-route-chat-overlap-native"),
        ("team/native-1", "req-route-chat-unavailable-native"),
        ("team/other-1", "req-route-chat-longest-native"),
    ] {
        let (status, body) = send_and_json(&app, {
            let mut request = chat_request(model);
            request.headers_mut().insert(
                "authorization",
                HeaderValue::from_static("Bearer ordinary-oauth-token"),
            );
            request.headers_mut().insert(
                "x-request-id",
                HeaderValue::from_str(request_id).expect("request id"),
            );
            request
        })
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "ordinary {model}: {body}");
        assert_eq!(body["error"]["code"], "model_not_routed", "ordinary {model}");
        assert_eq!(provider.request_count(), 4, "ordinary {model} reached native provider");
        assert_eq!(
            legacy_provider.request_count(),
            4,
            "ordinary {model} reached legacy provider"
        );
    }
    assert_eq!(provider.request_count(), 4, "canonical/alias/wildcard isolation");
    provider.shutdown().await;
    legacy_provider.shutdown().await;
}

fn runtime_config(
    strict_provider_resolution: bool,
    legacy_base: &str,
    gateway_key_path: &std::path::Path,
    legacy_key_path: &std::path::Path,
    missing_header_path: &str,
) -> std::path::PathBuf {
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
  fail_on_unresolved_provider_keys: {strict}
  api_keys:
    - key: file:{gateway_key}
      profile: strict
sanitization:
  enabled: false
llm:
  providers:
    - id: corporate
      base_url: https://codex-gateway.corp.example/v1
      codex_passthrough: true
      upstream_auth_mode: passthrough
      auth:
        api_key: ""
        headers:
          X-Upstream-Api-Key: file:{missing_header}
      enabled: true
    - id: legacy
      base_url: {legacy_base}
      auth:
        api_key: file:{legacy_key}
      enabled: true
  routes:
    - model: native-unavailable
      provider_id: corporate
      aliases: [native-alias]
      output_sanitization: false
      enabled: true
    - model: gpt-4o-mini
      provider_id: legacy
      output_sanitization: false
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
"#,
        strict = strict_provider_resolution,
        gateway_key = gateway_key_path.display(),
        legacy_key = legacy_key_path.display(),
        legacy_base = legacy_base,
        missing_header = missing_header_path,
    ))
}

fn missing_header_path() -> String {
    std::env::temp_dir()
        .join(format!(
            "pokrov-missing-codex-header-{}-{}.key",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ))
        .to_string_lossy()
        .to_string()
}

#[tokio::test]
async fn codex_native_runtime_unresolved_secret_references() {
    ensure_global_log_capture_installed();
    let missing = missing_header_path();
    let gateway_key = write_key_file("runtime-gateway-key");
    let legacy_key = write_key_file("runtime-legacy-key");
    let legacy_provider = start_mock_provider(MockProviderMode::Json {
        status: 200,
        body: chat_success(),
    })
    .await;
    let config_path = runtime_config(
        false,
        &legacy_provider.base_url,
        &gateway_key,
        &legacy_key,
        &missing,
    );
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime starts when strict provider resolution is disabled");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .expect("client builds");
    let base = handle.base_url();

    for (model, request_id) in [
        ("native-unavailable", "req-runtime-native-exact"),
        ("native-alias", "req-runtime-native-alias"),
    ] {
        let response = client
            .post(format!("{base}/backend-api/codex/responses"))
            .header("x-pokrov-api-key", "runtime-gateway-key")
            .header("authorization", "Bearer oauth-runtime")
            .header("chatgpt-account-id", "acct-runtime")
            .header("x-request-id", request_id)
            .json(&json!({"model": model, "stream": false, "input": "hello"}))
            .send()
            .await
            .expect("native request completes");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{model}");
        let body: Value = response.json().await.expect("json error body");
        assert_eq!(body["request_id"], request_id);
        assert_eq!(body["error"]["code"], "upstream_unavailable");
        assert_eq!(legacy_provider.request_count(), 0, "no alternate submission for {model}");
    }

    let response = client
        .post(format!("{base}/backend-api/codex/responses"))
        .header("x-pokrov-api-key", "runtime-gateway-key")
        .header("authorization", "Bearer oauth-runtime")
        .header("chatgpt-account-id", "acct-runtime")
        .header("x-request-id", "req-runtime-native-legacy-model")
        .json(&json!({"model": "gpt-4o-mini", "stream": false, "input": "hello"}))
        .send()
        .await
        .expect("native request completes");
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = response.json().await.expect("json error body");
    assert_eq!(body["error"]["code"], "model_not_routed");
    assert_eq!(legacy_provider.request_count(), 0, "native request must not reach legacy");

    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .header("authorization", "Bearer runtime-gateway-key")
        .json(&json!({
            "model": "gpt-4o-mini",
            "stream": false,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("chat request completes");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(legacy_provider.request_count(), 1);

    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .header("x-pokrov-api-key", "runtime-gateway-key")
        .header("authorization", "Bearer oauth-runtime")
        .json(&json!({
            "model": "native-unavailable",
            "stream": false,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("chat request completes");
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = response.json().await.expect("json error body");
    assert_eq!(body["error"]["code"], "model_not_routed");
    assert_eq!(legacy_provider.request_count(), 1, "no crossover to legacy provider");

    handle.shutdown().await.expect("shutdown succeeds");
    legacy_provider.shutdown().await;

    let strict_gateway_key = write_key_file("strict-runtime-gateway-key");
    let strict_legacy_key = write_key_file("strict-runtime-legacy-key");
    let strict_config = runtime_config(
        true,
        "http://127.0.0.1:9/v1",
        &strict_gateway_key,
        &strict_legacy_key,
        &missing,
    );
    let startup = tokio::time::timeout(
        Duration::from_secs(2),
        pokrov_runtime::bootstrap::run(pokrov_runtime::bootstrap::BootstrapArgs {
            config_path: Some(strict_config),
            release_evidence_output: None,
            release_id: None,
            evidence_artifacts: Vec::new(),
        }),
    )
    .await
    .expect("strict startup resolves quickly");
    let error = startup.expect_err("strict provider resolution must fail for unresolved header");
    assert!(
        error
            .to_string()
            .contains("failed to resolve 1 llm provider header binding(s)"),
        "unexpected startup error: {error}"
    );
}
