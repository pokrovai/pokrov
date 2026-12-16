use std::{collections::BTreeMap, sync::Arc};

use axum::{
    body::Body,
    http::{header, HeaderMap, HeaderValue, Request, StatusCode},
    Router,
};
use pokrov_config::model::LlmConfig;
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};

use crate::codex_test_support::{
    codex_app_with_config, codex_request, response_json, send_router, start_codex_provider,
    CodexAppOptions, CodexProviderResponse, GATEWAY_KEY, RESPONSES_PATH,
};

const STATIC_PROVIDER: &str = "native-static";
const PASSTHROUGH_PROVIDER: &str = "native-passthrough";
const STATIC_KEY: &str = "dual-static-key-sentinel-4c1a";
const STATIC_HEADER_VALUE: &str = "dual-static-header-sentinel-7d2b";
const PASSTHROUGH_HEADER_VALUE: &str = "dual-passthrough-header-sentinel-9e3c";
const DUAL_MODEL: &str = "dual-model";
const DUAL_ALIAS: &str = "shared/dual-alias";
const STATIC_ONLY_MODEL: &str = "static-only-model";
const PASSTHROUGH_ONLY_MODEL: &str = "passthrough-only-model";
const INVALID_ACCOUNT_MESSAGE: &str =
    "Chatgpt-Account-Id header must be present exactly once with a non-empty value";
const STATIC_ACCOUNT_FORBIDDEN_MESSAGE: &str =
    "Chatgpt-Account-Id header must not be sent when upstream_auth_mode is static";

#[path = "codex_native_dual_auth/credential_shapes.rs"]
mod credential_shapes;
#[path = "codex_native_dual_auth/prefix_slots.rs"]
mod prefix_slots;

fn provider(base_url: &str, id: &str, mode: &str, api_key_ref: &str) -> Value {
    json!({
        "id": id,
        "base_url": base_url,
        "upstream_path": "/responses",
        "codex_passthrough": true,
        "upstream_auth_mode": mode,
        "auth": {
            "api_key": api_key_ref,
            "headers": {"X-Dual-Provider-Header": "env:DUAL_PROVIDER_HEADER"}
        },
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

fn config(providers: Vec<Value>, routes: Vec<Value>) -> LlmConfig {
    serde_json::from_value(json!({
        "providers": providers,
        "routes": routes,
        "defaults": {
            "profile_id": "strict",
            "output_sanitization": false,
            "stream_sanitization_max_buffer_bytes": 1_048_576
        }
    }))
    .expect("dual credential config deserializes")
}

fn dual_providers(static_base: &str, passthrough_base: &str) -> Vec<Value> {
    vec![
        provider(static_base, STATIC_PROVIDER, "static", "env:DUAL_STATIC_KEY"),
        provider(passthrough_base, PASSTHROUGH_PROVIDER, "passthrough", ""),
    ]
}

fn dual_config(static_base: &str, passthrough_base: &str) -> LlmConfig {
    config(
        dual_providers(static_base, passthrough_base),
        vec![
            route(DUAL_MODEL, STATIC_PROVIDER, &[]),
            route(DUAL_MODEL, PASSTHROUGH_PROVIDER, &[]),
            route("dual-alias-static", STATIC_PROVIDER, &[DUAL_ALIAS]),
            route("dual-alias-passthrough", PASSTHROUGH_PROVIDER, &[DUAL_ALIAS]),
            route(STATIC_ONLY_MODEL, STATIC_PROVIDER, &[]),
            route(PASSTHROUGH_ONLY_MODEL, PASSTHROUGH_PROVIDER, &[]),
        ],
    )
}

fn wildcard_config(static_base: &str, passthrough_base: &str) -> LlmConfig {
    config(
        dual_providers(static_base, passthrough_base),
        vec![
            route("team/*", STATIC_PROVIDER, &[]),
            route("team/alpha-*", PASSTHROUGH_PROVIDER, &[]),
            route("shared-team/*", STATIC_PROVIDER, &[]),
            route("shared-team/*", PASSTHROUGH_PROVIDER, &[]),
        ],
    )
}

fn resolved_keys() -> BTreeMap<String, String> {
    BTreeMap::from([(STATIC_PROVIDER.to_string(), STATIC_KEY.to_string())])
}

fn resolved_headers() -> BTreeMap<String, BTreeMap<String, String>> {
    BTreeMap::from([
        (
            STATIC_PROVIDER.to_string(),
            BTreeMap::from([(
                "X-Dual-Provider-Header".to_string(),
                STATIC_HEADER_VALUE.to_string(),
            )]),
        ),
        (
            PASSTHROUGH_PROVIDER.to_string(),
            BTreeMap::from([(
                "X-Dual-Provider-Header".to_string(),
                PASSTHROUGH_HEADER_VALUE.to_string(),
            )]),
        ),
    ])
}

fn options(base_url: &str, metrics: Arc<RuntimeMetricsRegistry>) -> CodexAppOptions {
    CodexAppOptions::new(base_url, metrics)
}

fn native_success(id: &str) -> Value {
    json!({
        "id": id,
        "object": "response",
        "status": "completed",
        "output": [{
            "id": "msg_dual",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": format!("ok {id}")}]
        }]
    })
}

fn payload(model: &str) -> Value {
    json!({"model": model, "stream": false, "input": "dual credential routing"})
}

fn base_headers(request_id: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        "x-request-id",
        HeaderValue::from_str(request_id).expect("request id"),
    );
    headers
}

fn gateway_key_headers(request_id: &str) -> HeaderMap {
    let mut headers = base_headers(request_id);
    headers.insert("x-pokrov-api-key", HeaderValue::from_static(GATEWAY_KEY));
    headers
}

fn with_oauth(mut headers: HeaderMap, token: &str) -> HeaderMap {
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).expect("authorization header"),
    );
    headers
}

fn with_raw_authorization(mut headers: HeaderMap, value: &str) -> HeaderMap {
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(value).expect("authorization header"),
    );
    headers
}

fn with_account(mut headers: HeaderMap, account: &str) -> HeaderMap {
    headers.insert(
        "chatgpt-account-id",
        HeaderValue::from_str(account).expect("account header"),
    );
    headers
}

fn with_inbound_corporate(mut headers: HeaderMap, value: &str) -> HeaderMap {
    headers.insert(
        "x-dual-provider-header",
        HeaderValue::from_str(value).expect("corporate header"),
    );
    headers
}

async fn send_status_body(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = send_router(app, request).await;
    let status = response.status();
    (status, response_json(response).await)
}

fn assert_api_error(body: &Value, code: &str, message: &str) {
    assert_eq!(body["error"]["code"], code, "{body}");
    assert_eq!(body["error"]["message"], message, "{body}");
}
