use std::{collections::BTreeMap, sync::Arc};

use axum::{
    body::Body,
    http::{HeaderValue, Request, StatusCode},
};
use pokrov_config::model::LlmConfig;
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};

use crate::codex_test_support::{
    codex_app_with_config, codex_headers, codex_request, response_json, send_router,
    start_codex_provider, CodexAppOptions, CodexProviderResponse, GATEWAY_KEY, RESPONSES_PATH,
};

const HEALTHY_PROVIDER: &str = "native-healthy";
const UNAVAILABLE_PROVIDER: &str = "native-unavailable";

fn native_success(id: &str) -> Value {
    json!({
        "id": id,
        "object": "response",
        "status": "completed",
        "output": [{
            "id": "msg_prefix_alias",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "ok"}]
        }]
    })
}

fn provider(id: &str, base_url: &str, headers: Value) -> Value {
    json!({
        "id": id,
        "base_url": base_url,
        "upstream_path": "/responses",
        "codex_passthrough": true,
        "upstream_auth_mode": "passthrough",
        "auth": {"api_key": "", "headers": headers},
        "timeout_ms": 5000,
        "retry_budget": 0,
        "enabled": true
    })
}

fn route(model: &str, provider_id: &str, aliases: &[&str]) -> Value {
    json!({
        "model": model,
        "provider_id": provider_id,
        "aliases": aliases,
        "output_sanitization": false,
        "enabled": true
    })
}

fn prefix_alias_config(healthy_base: &str) -> LlmConfig {
    let value = json!({
        "providers": [
            provider(HEALTHY_PROVIDER, healthy_base, json!({})),
            provider(
                UNAVAILABLE_PROVIDER,
                "https://unavailable.corp.example/v1",
                json!({"X-Upstream-Api-Key": "env:MISSING"})
            )
        ],
        "routes": [
            route("gpt-*", HEALTHY_PROVIDER, &["pool/gpt-*"]),
            route("special-*", HEALTHY_PROVIDER, &["pool/gpt-special-*"]),
            route("exact-model", HEALTHY_PROVIDER, &["pool/gpt-exact"]),
            route("*", HEALTHY_PROVIDER, &["vendor/*"]),
            route("unavailable-*", UNAVAILABLE_PROVIDER, &["pool/gpt-unavailable-*"])
        ],
        "defaults": {
            "profile_id": "strict",
            "output_sanitization": false,
            "stream_sanitization_max_buffer_bytes": 1_048_576
        }
    });
    serde_json::from_value(value).expect("prefix alias native config deserializes")
}

fn native_request(model: &str, request_id: &str) -> Request<Body> {
    let mut headers = codex_headers(GATEWAY_KEY, "oauth-prefix-alias", "account-prefix-alias");
    headers.insert(
        "x-request-id",
        HeaderValue::from_str(request_id).expect("request id"),
    );
    codex_request(
        RESPONSES_PATH,
        headers,
        json!({"model": model, "stream": false, "input": "prefix alias routing"}),
    )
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
async fn codex_native_prefix_alias_forwards_substituted_model() {
    let provider = start_codex_provider(
        (0..6)
            .map(|index| CodexProviderResponse::Json {
                status: 200,
                body: native_success(&format!("resp-prefix-alias-{index}")),
            })
            .collect(),
    )
    .await;
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let app = codex_app_with_config(
        CodexAppOptions::new(&provider.base_url, metrics),
        prefix_alias_config(&provider.base_url),
        BTreeMap::new(),
        BTreeMap::new(),
    )
    .await;

    let cases = [
        ("pool/gpt-6.2-sol", "gpt-6.2-sol"),
        ("POOL/GPT-6.2-Sol", "gpt-6.2-Sol"),
        ("GPT-7-test", "GPT-7-test"),
        ("pool/gpt-special-topic", "special-topic"),
        ("pool/gpt-exact", "exact-model"),
        ("vendor/other-model", "other-model"),
    ];
    for (index, (model, _)) in cases.into_iter().enumerate() {
        let (status, body) = send_and_json(
            &app,
            native_request(model, &format!("req-prefix-alias-{index}")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "native {model}: {body}");
        assert_eq!(body["id"], format!("resp-prefix-alias-{index}"));
    }

    let captured = provider.captured_requests().await;
    assert_eq!(captured.len(), 6);
    let forwarded_models: Vec<&str> = captured
        .iter()
        .map(|request| {
            request
                .json_body()
                .get("model")
                .and_then(Value::as_str)
                .expect("upstream request carries a model")
        })
        .collect();
    let expected_models: Vec<&str> =
        cases.iter().map(|(_, expected_model)| *expected_model).collect();
    assert_eq!(forwarded_models, expected_models);

    let (status, body) = send_and_json(
        &app,
        native_request("pool/gpt-unavailable-x", "req-prefix-alias-unavailable"),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "upstream_unavailable");
    assert_eq!(
        provider.request_count(),
        6,
        "an unavailable longest prefix must not fall through to a shorter prefix"
    );

    provider.shutdown().await;
}
