use std::sync::Arc;

use axum::{
    body::Body,
    http::{header, HeaderValue, Request, StatusCode},
};
use pokrov_config::rate_limit::{RateLimitEnforcementMode, RateLimitProfile};
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::json;

use crate::codex_test_support::{
    codex_app, codex_headers, codex_request, response_json, send_router, start_codex_provider,
    CodexAppOptions, CodexProviderResponse, BLOCKED_MARKER, GATEWAY_KEY, NATIVE_MODEL,
};

const RESPONSES_PATH: &str = "/backend-api/codex/responses";
const LEGACY_JSON_CONTENT_TYPE: &str = "application/json";

fn native_success(id: &str) -> serde_json::Value {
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

#[tokio::test]
async fn codex_native_charges_large_structured_input_against_token_budget() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider =
        start_codex_provider(vec![CodexProviderResponse::Json {
            status: 200,
            body: native_success("resp-small"),
        }])
        .await;
    let mut options = CodexAppOptions::new(&provider.base_url, metrics.clone());
    options.rate_limit_profile = Some(RateLimitProfile {
        requests_per_minute: 10,
        token_units_per_minute: 64,
        burst_multiplier: 1.0,
        enforcement_mode: RateLimitEnforcementMode::Enforce,
    });
    let app = codex_app(options).await;

    let mut small_headers = codex_headers(GATEWAY_KEY, "oauth-large", "acct-large");
    small_headers.insert(
        "x-request-id",
        HeaderValue::from_static("req-codex-small-structured"),
    );
    let small = send_router(
        &app,
        codex_request(
            RESPONSES_PATH,
            small_headers,
            json!({"model": NATIVE_MODEL, "stream": false, "input": "hello"}),
        ),
    )
    .await;
    assert_eq!(small.status(), StatusCode::OK);
    assert_eq!(response_json(small).await["id"], "resp-small");
    assert_eq!(provider.request_count(), 1);

    let large_text = "x".repeat(2048);
    let mut large_headers = codex_headers(GATEWAY_KEY, "oauth-large", "acct-large");
    large_headers.insert(
        "x-request-id",
        HeaderValue::from_static("req-codex-large-structured"),
    );
    let large = send_router(
        &app,
        codex_request(
            RESPONSES_PATH,
            large_headers,
            json!({
                "model": NATIVE_MODEL,
                "stream": false,
                "input": [{
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": large_text}]
                }],
                "tools": [{
                    "type": "function",
                    "name": "lookup",
                    "description": "structured tool definition",
                    "parameters": {"type": "object", "properties": {"q": {"type": "string"}}}
                }]
            }),
        ),
    )
    .await;
    assert_eq!(large.status(), StatusCode::TOO_MANY_REQUESTS);
    let body = response_json(large).await;
    assert_eq!(body["error"]["code"], "rate_limit_exceeded");
    assert_eq!(provider.request_count(), 1);
    assert_eq!(metrics.snapshot().llm_upstream_4xx_total, 0);
    provider.shutdown().await;
}

#[tokio::test]
async fn codex_only_model_rejects_legacy_requests_as_not_routed_without_oauth() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![CodexProviderResponse::Json {
        status: 200,
        body: native_success("unexpected-native-dispatch"),
    }])
    .await;
    let app = codex_app(CodexAppOptions::new(&provider.base_url, metrics)).await;

    let cases = [
        (
            "/v1/chat/completions",
            json!({
                "model": NATIVE_MODEL,
                "stream": false,
                "messages": [{"role": "user", "content": "hello"}]
            }),
        ),
        (
            "/v1/responses",
            json!({"model": NATIVE_MODEL, "stream": false, "input": "hello"}),
        ),
    ];
    for (index, (path, body)) in cases.into_iter().enumerate() {
        let mut request = Request::builder()
            .method("POST")
            .uri(path)
            .body(Body::from(serde_json::to_vec(&body).expect("legacy body")))
            .expect("legacy request");
        request.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(LEGACY_JSON_CONTENT_TYPE),
        );
        request.headers_mut().insert(
            "x-pokrov-api-key",
            HeaderValue::from_static(GATEWAY_KEY),
        );
        request.headers_mut().insert(
            "x-request-id",
            HeaderValue::from_str(&format!("req-codex-legacy-preflight-{index}"))
                .expect("request id"),
        );
        let response = send_router(&app, request).await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY, "{path}");
        let body = response_json(response).await;
        assert_eq!(body["error"]["code"], "model_not_routed", "{path}");
        assert!(
            !body.to_string().contains("upstream_credential"),
            "{path}: native-only winner must not cause credential preflight failure"
        );
    }
    assert_eq!(provider.request_count(), 0);
    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_upstream_403_and_429_are_not_local_blocks() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![
        CodexProviderResponse::Json {
            status: 403,
            body: json!({"error": {"message": "provider-403"}}),
        },
        CodexProviderResponse::Json {
            status: 429,
            body: json!({"error": {"message": "provider-429"}}),
        },
    ])
    .await;
    let app = codex_app(CodexAppOptions::new(&provider.base_url, metrics.clone())).await;

    for (index, expected) in [StatusCode::FORBIDDEN, StatusCode::TOO_MANY_REQUESTS]
        .into_iter()
        .enumerate()
    {
        let mut headers = codex_headers(GATEWAY_KEY, "oauth-upstream-status", "acct-upstream-status");
        headers.insert(
            "x-request-id",
            HeaderValue::from_str(&format!("req-codex-upstream-status-{index}")).expect("id"),
        );
        let response = send_router(
            &app,
            codex_request(
                RESPONSES_PATH,
                headers,
                json!({"model": NATIVE_MODEL, "stream": false, "input": "hello"}),
            ),
        )
        .await;
        assert_eq!(response.status(), expected);
        assert_eq!(response_json(response).await["error"]["code"], "upstream_error");
    }
    assert_eq!(provider.request_count(), 2);

    let rendered = metrics.render_prometheus().expect("metrics render");
    let native_blocked: Vec<&str> = rendered
        .lines()
        .filter(|line| {
            line.starts_with("pokrov_blocked_total{")
                && line.contains("route=\"/backend-api/codex/responses\"")
        })
        .collect();
    assert!(
        native_blocked.is_empty(),
        "upstream 403/429 must not count as local blocks: {native_blocked:?}"
    );
    assert!(
        rendered.lines().any(|line| {
            line.starts_with("pokrov_requests_total{")
                && line.contains("route=\"/backend-api/codex/responses\"")
                && line.contains("status=\"4xx\"")
                && line.contains("decision=\"errored\"")
        }),
        "native upstream 4xx must classify as errored: {rendered}"
    );
    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_local_policy_and_rate_limit_blocks_are_counted() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![CodexProviderResponse::Json {
        status: 200,
        body: native_success("unused"),
    }])
    .await;
    let mut options = CodexAppOptions::new(&provider.base_url, metrics.clone());
    options.rate_limit_profile = Some(RateLimitProfile {
        requests_per_minute: 2,
        token_units_per_minute: 100_000,
        burst_multiplier: 1.0,
        enforcement_mode: RateLimitEnforcementMode::Enforce,
    });
    let app = codex_app(options).await;

    for index in 0..2 {
        let mut headers = codex_headers(GATEWAY_KEY, "oauth-local-block", "acct-local-block");
        headers.insert(
            "x-request-id",
            HeaderValue::from_str(&format!("req-codex-local-policy-{index}")).expect("id"),
        );
        let response = send_router(
            &app,
            codex_request(
                RESPONSES_PATH,
                headers,
                json!({
                    "model": NATIVE_MODEL,
                    "stream": false,
                    "input": format!("{BLOCKED_MARKER} {index}")
                }),
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response_json(response).await["error"]["code"], "policy_blocked");
    }

    let mut headers = codex_headers(GATEWAY_KEY, "oauth-local-block", "acct-local-block");
    headers.insert(
        "x-request-id",
        HeaderValue::from_static("req-codex-local-rate-limit"),
    );
    let response = send_router(
        &app,
        codex_request(
            RESPONSES_PATH,
            headers,
            json!({"model": NATIVE_MODEL, "stream": false, "input": "hello"}),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response_json(response).await["error"]["code"], "rate_limit_exceeded");
    assert_eq!(provider.request_count(), 0);

    let rendered = metrics.render_prometheus().expect("metrics render");
    for reason in ["policy", "rate_limit"] {
        assert!(
            rendered.lines().any(|line| {
                line.starts_with("pokrov_blocked_total{")
                    && line.contains("route=\"/backend-api/codex/responses\"")
                    && line.contains(&format!("block_reason=\"{reason}\""))
                    && line.contains("policy_profile=\"strict\"")
            }),
            "missing local {reason} block metric: {rendered}"
        );
    }
    assert!(
        rendered.lines().any(|line| {
            line.starts_with("pokrov_requests_total{")
                && line.contains("route=\"/backend-api/codex/responses\"")
                && line.contains("decision=\"blocked\"")
        }),
        "local native blocks must classify as blocked: {rendered}"
    );
    provider.shutdown().await;
}
