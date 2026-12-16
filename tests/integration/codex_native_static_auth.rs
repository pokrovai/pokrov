use std::{collections::BTreeMap, sync::Arc};

use axum::{
    body::Body,
    http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode},
    response::Response,
    Router,
};
use pokrov_config::{
    model::LlmConfig,
    rate_limit::{RateLimitEnforcementMode, RateLimitProfile},
    UpstreamAuthMode,
};
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};

use crate::{
    codex_test_support::{
        codex_app, codex_app_with_config, codex_request, response_json, send_router,
        start_codex_provider, wait_terminal_audit, CodexAppOptions, CapturedCodexRequest,
        CodexProviderResponse, BLOCKED_MARKER, COMPACT_PATH, CORPORATE_SECRET, GATEWAY_KEY,
        NATIVE_MODEL, RESPONSES_PATH,
    },
    llm_proxy_test_support::install_global_log_capture,
};

const POOL_KEY: &str = "pool-static-key-sentinel-5c2a";

fn static_options(base_url: &str, metrics: Arc<RuntimeMetricsRegistry>) -> CodexAppOptions {
    let mut options = CodexAppOptions::new(base_url, metrics);
    options.provider_auth_mode = Some(UpstreamAuthMode::Static);
    options.provider_api_key = Some(POOL_KEY.to_string());
    options
}

fn json_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers
}

fn gateway_key_headers() -> HeaderMap {
    let mut headers = json_headers();
    headers.insert("x-pokrov-api-key", HeaderValue::from_static(GATEWAY_KEY));
    headers
}

fn with_request_id(mut headers: HeaderMap, id: &'static str) -> HeaderMap {
    headers.insert("x-request-id", HeaderValue::from_static(id));
    headers
}

fn response_body(id: &str) -> Value {
    json!({
        "id": id,
        "object": "response",
        "status": "completed",
        "output": [{
            "id": "msg_static",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "static ok"}]
        }]
    })
}

fn compact_body(id: &str) -> Value {
    json!({"id": id, "object": "response.compaction", "status": "completed", "output": []})
}

fn native_payload(stream: bool) -> Value {
    json!({"model": NATIVE_MODEL, "stream": stream, "input": "hello static"})
}

async fn send_and_json(app: &Router, request: Request<Body>) -> (StatusCode, Value, HeaderMap) {
    let response: Response = send_router(app, request).await;
    let status = response.status();
    let headers = response.headers().clone();
    let body = response_json(response).await;
    (status, body, headers)
}

fn assert_static_captured(request: &CapturedCodexRequest) {
    let expected_auth = format!("Bearer {POOL_KEY}");
    assert_eq!(request.values("authorization"), vec![expected_auth.as_str()]);
    assert_eq!(request.values("x-upstream-api-key"), vec![CORPORATE_SECRET]);
    assert!(request.values("chatgpt-account-id").is_empty());
    assert!(request.values("x-pokrov-api-key").is_empty());
}

#[tokio::test]
async fn codex_native_static_gateway_key_only_json_and_compact() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![
        CodexProviderResponse::Json { status: 200, body: response_body("resp-static-json") },
        CodexProviderResponse::Json { status: 200, body: compact_body("resp-static-compact") },
    ])
    .await;
    let app = codex_app(static_options(&provider.base_url, metrics)).await;

    let headers = with_request_id(gateway_key_headers(), "req-static-json");
    let response = send_router(&app, codex_request(RESPONSES_PATH, headers, native_payload(false))).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_json(response).await, response_body("resp-static-json"));
    assert_eq!(provider.request_count(), 1);

    let mut compact_headers = with_request_id(json_headers(), "req-static-compact");
    compact_headers.insert(header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {GATEWAY_KEY}")).expect("gateway bearer value"));
    let response = send_router(&app, codex_request(COMPACT_PATH, compact_headers, native_payload(false))).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_json(response).await, compact_body("resp-static-compact"));
    assert_eq!(provider.request_count(), 2);
    let captured = provider.captured_requests().await;
    assert_eq!(captured.len(), 2);
    for (request, expected_path) in captured.iter().zip(["/v1/responses", "/v1/responses/compact"]) {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, expected_path);
        assert_static_captured(request);
        assert_eq!(request.json_body()["model"], NATIVE_MODEL);
        assert_eq!(request.json_body()["input"], "hello static");
    }
    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_static_gateway_ignores_client_upstream_headers() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![CodexProviderResponse::Json {
        status: 200,
        body: response_body("resp-static-ignored"),
    }])
    .await;
    let app = codex_app(static_options(&provider.base_url, metrics)).await;

    let mut headers = with_request_id(gateway_key_headers(), "req-static-ignored");
    headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer client-oauth-token"));
    headers.insert("x-upstream-api-key", HeaderValue::from_static("hostile-corporate-key"));
    let response = send_router(&app, codex_request(RESPONSES_PATH, headers, native_payload(false))).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_json(response).await, response_body("resp-static-ignored"));
    assert_eq!(provider.request_count(), 1);
    let captured = provider.captured_requests().await;
    assert_static_captured(&captured[0]);
    assert!(!captured[0].values("authorization").join(" ").contains("client-oauth-token"));
    assert!(!captured[0].values("x-upstream-api-key").join(" ").contains("hostile-corporate-key"));
    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_static_rejects_account_and_invalid_gateway() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(Vec::new()).await;
    let app = codex_app(static_options(&provider.base_url, metrics)).await;

    for (id, account) in [
        ("req-account-present", "acct-1"),
        ("req-account-empty", ""),
        ("req-account-blank", "   "),
    ] {
        let mut headers = with_request_id(gateway_key_headers(), id);
        headers.insert("chatgpt-account-id", HeaderValue::from_static(account));
        let (status, body, _) =
            send_and_json(&app, codex_request(RESPONSES_PATH, headers, native_payload(false))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{id}: {body}");
        assert_eq!(body["error"]["code"], "invalid_request", "{id}");
    }
    let mut repeated = with_request_id(gateway_key_headers(), "req-account-repeated");
    repeated.insert("chatgpt-account-id", HeaderValue::from_static("acct-1"));
    repeated.append("chatgpt-account-id", HeaderValue::from_static("acct-2"));
    let (status, body, _) =
        send_and_json(&app, codex_request(RESPONSES_PATH, repeated, native_payload(false))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "invalid_request");

    let mut bearer_account = with_request_id(json_headers(), "req-account-bearer");
    bearer_account.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {GATEWAY_KEY}")).expect("bearer value"),
    );
    bearer_account.insert("chatgpt-account-id", HeaderValue::from_static("acct-bearer"));
    let (status, body, _) =
        send_and_json(&app, codex_request(RESPONSES_PATH, bearer_account, native_payload(false))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "invalid_request");

    let mut wrong = with_request_id(json_headers(), "req-gateway-wrong");
    wrong.insert("x-pokrov-api-key", HeaderValue::from_static("wrong-gateway-key"));
    let missing = with_request_id(json_headers(), "req-gateway-missing");
    let mut duplicate = with_request_id(json_headers(), "req-gateway-duplicate");
    duplicate.insert("x-pokrov-api-key", HeaderValue::from_static(GATEWAY_KEY));
    duplicate.append("x-pokrov-api-key", HeaderValue::from_static(GATEWAY_KEY));
    let mut ambiguous = with_request_id(json_headers(), "req-gateway-ambiguous-bearer");
    ambiguous.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {GATEWAY_KEY}")).expect("bearer value"),
    );
    ambiguous.append(header::AUTHORIZATION, HeaderValue::from_static("Bearer second-bearer"));
    for (id, headers) in [
        ("req-gateway-wrong", wrong),
        ("req-gateway-missing", missing),
        ("req-gateway-duplicate", duplicate),
        ("req-gateway-ambiguous-bearer", ambiguous),
    ] {
        let (status, body, _) =
            send_and_json(&app, codex_request(RESPONSES_PATH, headers, native_payload(false))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{id}: {body}");
        assert_eq!(body["error"]["code"], "gateway_unauthorized", "{id}");
    }

    let malformed_cases = [
        ("req-malformed-wrong", Some("wrong-gateway-key"), false),
        ("req-malformed-missing", None, false),
        ("req-malformed-duplicate", Some(GATEWAY_KEY), true),
    ];
    for (id, key, duplicate) in malformed_cases {
        let mut headers = with_request_id(json_headers(), id);
        if let Some(key) = key {
            headers.insert("x-pokrov-api-key", HeaderValue::from_str(key).expect("gateway key"));
        }
        if duplicate {
            headers.append("x-pokrov-api-key", HeaderValue::from_static(GATEWAY_KEY));
        }
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(RESPONSES_PATH)
            .body(Body::from("{invalid"))
            .expect("request builds");
        *request.headers_mut() = headers;
        let (status, body, _) = send_and_json(&app, request).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{id}: {body}");
        assert_eq!(body["error"]["code"], "gateway_unauthorized", "{id}");
    }
    assert_eq!(provider.request_count(), 0, "rejected requests must not dispatch upstream");
    provider.shutdown().await;
}

fn native_provider(base_url: &str, id: &str, mode: Option<&str>, api_key: &str) -> Value {
    let mut provider = json!({
        "id": id,
        "base_url": base_url,
        "upstream_path": "/responses",
        "codex_passthrough": true,
        "auth": {
            "api_key": api_key,
            "headers": {"X-Upstream-Api-Key": "env:UPSTREAM_API_KEY"}
        },
        "timeout_ms": 5000,
        "retry_budget": 0,
        "enabled": true
    });
    if let Some(mode) = mode {
        provider["upstream_auth_mode"] = json!(mode);
    }
    provider
}

fn native_route(model: &str, provider_id: &str, aliases: &[&str]) -> Value {
    json!({
        "model": model,
        "provider_id": provider_id,
        "aliases": aliases,
        "output_sanitization": false,
        "enabled": true
    })
}

fn native_config_with(providers: Vec<Value>, routes: Vec<Value>) -> LlmConfig {
    serde_json::from_value(json!({
        "providers": providers,
        "routes": routes,
        "defaults": {
            "profile_id": "strict",
            "output_sanitization": false,
            "stream_sanitization_max_buffer_bytes": 1048576
        }
    }))
    .expect("native config deserializes")
}

fn mixed_native_config(provider_base: &str) -> LlmConfig {
    native_config_with(
        vec![
            native_provider(provider_base, "codex-static", Some("static"), "env:POOL_API_KEY"),
            native_provider(provider_base, "codex-passthrough", Some("passthrough"), ""),
        ],
        vec![
            native_route("static-model", "codex-static", &["static-alias"]),
            native_route("static-team/*", "codex-static", &[]),
            native_route("passthrough-model", "codex-passthrough", &["codex/passthrough-model"]),
            native_route("passthrough-team/*", "codex-passthrough", &[]),
        ],
    )
}

fn inherited_native_config(provider_base: &str) -> LlmConfig {
    native_config_with(
        vec![native_provider(provider_base, "codex-inherited", None, "env:POOL_API_KEY")],
        vec![native_route("inherited-model", "codex-inherited", &[])],
    )
}

fn extra_oauth_headers(request_id: &'static str) -> HeaderMap {
    let mut headers = with_request_id(gateway_key_headers(), request_id);
    headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer client-oauth-token"));
    headers
}

fn passthrough_request_headers(request_id: &'static str) -> HeaderMap {
    let mut headers = extra_oauth_headers(request_id);
    headers.insert("chatgpt-account-id", HeaderValue::from_static("client-account-id"));
    headers
}

#[tokio::test]
async fn codex_native_static_provider_override_and_inheritance() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(
        (0..8)
            .map(|index| CodexProviderResponse::Json {
                status: 200,
                body: response_body(&format!("resp-mixed-{index}")),
            })
            .collect(),
    )
    .await;

    let mut options = CodexAppOptions::new(&provider.base_url, metrics.clone());
    options.upstream_auth_mode = UpstreamAuthMode::Static;
    let keys = BTreeMap::from([("codex-static".to_string(), POOL_KEY.to_string())]);
    let headers = BTreeMap::from([
        (
            "codex-static".to_string(),
            BTreeMap::from([("X-Upstream-Api-Key".to_string(), CORPORATE_SECRET.to_string())]),
        ),
        (
            "codex-passthrough".to_string(),
            BTreeMap::from([("X-Upstream-Api-Key".to_string(), CORPORATE_SECRET.to_string())]),
        ),
    ]);
    let app = codex_app_with_config(options, mixed_native_config(&provider.base_url), keys, headers).await;

    for (model, request_id, headers) in [
        ("static-model", "req-mixed-static-exact", gateway_key_headers()),
        ("static-alias", "req-mixed-static-alias", extra_oauth_headers("req-mixed-static-alias")),
        ("static-team/deep", "req-mixed-static-wildcard", gateway_key_headers()),
    ] {
        let request = codex_request(
            RESPONSES_PATH,
            with_request_id(headers, request_id),
            json!({"model": model, "stream": false, "input": "mixed static"}),
        );
        let (status, body, _) = send_and_json(&app, request).await;
        assert_eq!(status, StatusCode::OK, "{model}: {body}");
    }
    for (model, request_id) in [
        ("passthrough-model", "req-mixed-pass-exact"),
        ("codex/passthrough-model", "req-mixed-pass-alias"),
        ("passthrough-team/one", "req-mixed-pass-wildcard"),
    ] {
        let request = codex_request(
            RESPONSES_PATH,
            passthrough_request_headers(request_id),
            json!({"model": model, "stream": false, "input": "mixed passthrough"}),
        );
        let (status, body, _) = send_and_json(&app, request).await;
        assert_eq!(status, StatusCode::OK, "{model}: {body}");
    }
    assert_eq!(provider.request_count(), 6);
    let captured = provider.captured_requests().await;
    for request in &captured[..3] {
        assert_static_captured(request);
    }
    for request in &captured[3..] {
        assert_eq!(request.values("authorization"), vec!["Bearer client-oauth-token"]);
        assert_eq!(request.values("chatgpt-account-id"), vec!["client-account-id"]);
        assert_eq!(request.values("x-upstream-api-key"), vec![CORPORATE_SECRET]);
    }

    let missing_oauth = codex_request(
        RESPONSES_PATH,
        with_request_id(gateway_key_headers(), "req-mixed-pass-missing-oauth"),
        json!({"model": "passthrough-model", "stream": false, "input": "missing oauth"}),
    );
    let (status, body, _) = send_and_json(&app, missing_oauth).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "upstream_credential_missing");

    let mut missing_account = passthrough_request_headers("req-mixed-pass-missing-account");
    missing_account.remove("chatgpt-account-id");
    let request = codex_request(
        RESPONSES_PATH,
        missing_account,
        json!({"model": "passthrough-model", "stream": false, "input": "missing account"}),
    );
    let (status, body, _) = send_and_json(&app, request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "invalid_request");
    assert_eq!(provider.request_count(), 6, "rejected requests must not dispatch");

    let inherit_keys = BTreeMap::from([("codex-inherited".to_string(), POOL_KEY.to_string())]);
    let inherit_headers = BTreeMap::from([(
        "codex-inherited".to_string(),
        BTreeMap::from([("X-Upstream-Api-Key".to_string(), CORPORATE_SECRET.to_string())]),
    )]);
    let mut inherit_options = CodexAppOptions::new(&provider.base_url, metrics.clone());
    inherit_options.upstream_auth_mode = UpstreamAuthMode::Static;
    let inherit_app =
        codex_app_with_config(inherit_options, inherited_native_config(&provider.base_url), inherit_keys, inherit_headers).await;
    let request = codex_request(
        RESPONSES_PATH,
        extra_oauth_headers("req-inherited-static"),
        json!({"model": "inherited-model", "stream": false, "input": "inherited static"}),
    );
    let (status, body, _) = send_and_json(&inherit_app, request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(provider.request_count(), 7);
    assert_static_captured(&provider.captured_requests().await[6]);

    let mut override_options = CodexAppOptions::new(&provider.base_url, metrics);
    override_options.upstream_auth_mode = UpstreamAuthMode::Passthrough;
    override_options.provider_auth_mode = Some(UpstreamAuthMode::Static);
    override_options.provider_api_key = Some(POOL_KEY.to_string());
    let override_app = codex_app(override_options).await;
    let request = codex_request(
        RESPONSES_PATH,
        with_request_id(gateway_key_headers(), "req-static-over-global-passthrough"),
        native_payload(false),
    );
    let (status, body, _) = send_and_json(&override_app, request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(provider.request_count(), 8);
    assert_static_captured(&provider.captured_requests().await[7]);
    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_static_rejects_unresolved_key_without_fallback() {
    let logs = install_global_log_capture();
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(Vec::new()).await;
    let mut options = static_options(&provider.base_url, metrics);
    options.provider_api_key = None;
    let app = codex_app(options).await;
    for (id, stream) in [("req-static-unresolved-json", false), ("req-static-unresolved-stream", true)] {
        let request = codex_request(RESPONSES_PATH, with_request_id(gateway_key_headers(), id), native_payload(stream));
        let (status, body, headers) = send_and_json(&app, request).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body["error"]["code"], "upstream_unavailable");
        assert!(headers.get("www-authenticate").is_none(), "static failure must not emit an OAuth challenge");
    }
    assert_eq!(provider.request_count(), 0, "unresolved configured key must not dispatch");

    for (id, resolved_key, with_audit) in [("req-static-blank-key", "   ", true), ("req-static-invalid-newline", "bad\nkey", false), ("req-static-invalid-control", "bad\u{7f}key", false)] {
        let mut options = static_options(&provider.base_url, Arc::new(RuntimeMetricsRegistry::default())); options.provider_api_key = Some(resolved_key.to_string());
        let app = codex_app(options).await;
        let request = codex_request(RESPONSES_PATH, with_request_id(gateway_key_headers(), id), native_payload(false));
        let (status, body, _) = send_and_json(&app, request).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{id}: {body}");
        assert_eq!(body["error"]["code"], "upstream_unavailable");
        if with_audit {
            let audit = wait_terminal_audit(&logs, id).await; assert_eq!(audit["fields"]["auth_mode"], "static");
            assert_eq!(audit["fields"]["credential_origin"], "Config");
        }
    }
    assert_eq!(provider.request_count(), 0, "blank or invalid resolved keys must not dispatch");
    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_static_legacy_isolation() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(Vec::new()).await;
    let app = codex_app(static_options(&provider.base_url, metrics)).await;
    let chat = codex_request("/v1/chat/completions", with_request_id(gateway_key_headers(), "req-static-legacy-chat"),
        json!({"model": NATIVE_MODEL, "stream": false, "messages": [{"role": "user", "content": "hello"}]}));
    let (status, body, _) = send_and_json(&app, chat).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "model_not_routed");

    let responses = codex_request("/v1/responses", with_request_id(gateway_key_headers(), "req-static-legacy-responses"),
        json!({"model": NATIVE_MODEL, "stream": false, "input": "hello"}));
    let (status, body, _) = send_and_json(&app, responses).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "model_not_routed");

    let mut models_headers = with_request_id(gateway_key_headers(), "req-static-legacy-models");
    models_headers.remove(header::CONTENT_TYPE);
    let mut models = Request::builder()
        .method(Method::GET)
        .uri("/v1/models")
        .body(Body::empty())
        .expect("request builds");
    *models.headers_mut() = models_headers;
    let (status, body, _) = send_and_json(&app, models).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ids: Vec<&str> = body["data"]
        .as_array()
        .expect("catalog data")
        .iter()
        .filter_map(|entry| entry["id"].as_str())
        .collect();
    assert!(ids.is_empty(), "native models must stay out of the ordinary catalog: {ids:?}");
    assert_eq!(provider.request_count(), 0, "legacy traffic must not reach the native provider");
    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_static_gateway_preserves_input_enforcement() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(Vec::new()).await;
    let app = codex_app(static_options(&provider.base_url, metrics)).await;

    let blocked = codex_request(RESPONSES_PATH, with_request_id(gateway_key_headers(), "req-static-blocked"),
        json!({"model": NATIVE_MODEL, "stream": false, "input": format!("please handle {BLOCKED_MARKER}")}));
    let (status, body, _) = send_and_json(&app, blocked).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "policy_blocked");
    assert_eq!(provider.request_count(), 0, "blocked input must not dispatch to the pool gateway");

    let rate_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let rate_provider = start_codex_provider(vec![CodexProviderResponse::Json {
        status: 200,
        body: response_body("resp-static-rate-1"),
    }])
    .await;
    let mut options = static_options(&rate_provider.base_url, rate_metrics);
    options.rate_limit_profile = Some(RateLimitProfile {
        requests_per_minute: 1,
        token_units_per_minute: 10_000,
        burst_multiplier: 1.0,
        enforcement_mode: RateLimitEnforcementMode::Enforce,
    });
    let rate_app = codex_app(options).await;

    let first =
        codex_request(RESPONSES_PATH, with_request_id(gateway_key_headers(), "req-static-rate-1"), native_payload(false));
    let (status, body, _) = send_and_json(&rate_app, first).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(rate_provider.request_count(), 1);

    let second =
        codex_request(RESPONSES_PATH, with_request_id(gateway_key_headers(), "req-static-rate-2"), native_payload(false));
    let (status, body, _) = send_and_json(&rate_app, second).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["code"], "rate_limit_exceeded");
    assert_eq!(rate_provider.request_count(), 1, "rate-limited request must not dispatch");
    provider.shutdown().await;
    rate_provider.shutdown().await;
}
