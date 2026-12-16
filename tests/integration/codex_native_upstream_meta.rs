//! Native Codex upstream error and quota metadata forwarding.

use std::sync::Arc;

use axum::{
    body::Body,
    http::{HeaderMap, HeaderValue, Request, StatusCode},
};
use pokrov_config::model::ResponseMetadataMode;
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};

use crate::codex_test_support::{
    codex_app, codex_headers, codex_request, read_data_stream, response_json, send_router,
    sse_created, sse_event_frame, sse_events, start_codex_provider, CodexAppOptions,
    CodexProviderResponse, CORPORATE_SECRET, GATEWAY_KEY, NATIVE_MODEL,
};

const RESPONSES_PATH: &str = "/backend-api/codex/responses";

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect()
}

fn native_request(request_id: &str, bearer: &str, account: &str, stream: bool) -> Request<Body> {
    let mut headers = codex_headers(GATEWAY_KEY, bearer, account);
    headers.insert(
        "x-request-id",
        HeaderValue::from_str(request_id).expect("request id"),
    );
    codex_request(
        RESPONSES_PATH,
        headers,
        json!({"model": NATIVE_MODEL, "stream": stream, "input": "hello"}),
    )
}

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

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

#[tokio::test]
async fn codex_native_429_forwards_real_usage_limit_metadata() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![CodexProviderResponse::JsonWithHeaders {
        status: 429,
        headers: pairs(&[
            ("content-type", "application/json"),
            ("retry-after", "12"),
            ("x-codex-plan-type", "plus"),
            ("x-codex-primary-used-percent", "100"),
            ("x-codex-primary-reset-after-seconds", "5470"),
            ("x-codex-turn-state", "turn-state-must-not-forward"),
        ]),
        body: json!({
            "error": {
                "type": "usage_limit_reached",
                "message": "The usage limit has been reached",
                "plan_type": "plus",
                "resets_at": 1797429612,
                "eligible_promo": null,
                "limit_window_minutes": 300,
                "resets_in_seconds": 5469
            }
        }),
    }])
    .await;
    let app = codex_app(CodexAppOptions::new(&provider.base_url, metrics)).await;

    let response = send_router(&app, native_request("req-meta-429", "oauth-meta-429", "acct-meta-429", false)).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let headers = response.headers().clone();
    let body = response_json(response).await;

    assert_eq!(body["error"]["type"], "usage_limit_reached");
    assert_eq!(body["error"]["plan_type"], "plus");
    assert_eq!(body["error"]["resets_at"], 1797429612);
    assert_eq!(body["error"]["resets_in_seconds"], 5469);
    assert_eq!(body["error"]["limit_window_minutes"], 300);
    assert_eq!(body["error"]["message"], "The usage limit has been reached");
    assert_eq!(body["error"]["code"], "upstream_error");
    assert_eq!(body["pokrov"]["error_code"], "upstream_error");
    assert!(body["error"].get("eligible_promo").is_none());

    assert_eq!(header(&headers, "x-codex-plan-type"), Some("plus"));
    assert_eq!(header(&headers, "x-codex-primary-used-percent"), Some("100"));
    assert_eq!(header(&headers, "x-codex-primary-reset-after-seconds"), Some("5470"));
    assert_eq!(header(&headers, "retry-after"), Some("12"));
    assert_eq!(header(&headers, "x-codex-turn-state"), None);
    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_429_drops_hostile_error_fields_and_headers() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![CodexProviderResponse::JsonWithHeaders {
        status: 429,
        headers: pairs(&[
            ("x-codex-plan-type", "plus extra"),
            ("x-codex-primary-used-percent", "100%"),
            ("retry-after", "Wed, 21 Oct 2015 07:28:00 GMT"),
            ("x-codex-turn-state", "turn-secret"),
        ]),
        body: json!({
            "error": {
                "message": "token sk-abc123 see http://x/y a@b.c",
                "code": "UPPER-CASE!",
                "type": "Bad-Type",
                "plan_type": "Plus",
                "resets_at": "1797429612",
                "resets_in_seconds": -1,
                "limit_window_minutes": 1.5,
                "secret": "sk-abc123"
            }
        }),
    }])
    .await;
    let app = codex_app(CodexAppOptions::new(&provider.base_url, metrics)).await;

    let response = send_router(&app, native_request("req-meta-hostile", "oauth-hostile", "acct-hostile", false)).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let headers = response.headers().clone();
    let body = response_json(response).await;

    assert_eq!(body["error"]["code"], "upstream_error");
    assert_eq!(body["error"]["message"], "upstream request failed");
    assert_eq!(body["pokrov"]["error_code"], "upstream_error");
    assert_eq!(body["error"].as_object().expect("error object").len(), 2, "{body}");
    for name in ["type", "plan_type", "resets_at", "resets_in_seconds", "limit_window_minutes", "secret"] {
        assert!(body["error"].get(name).is_none(), "field {name} must be dropped: {body}");
    }
    let rendered = body.to_string();
    for secret in ["sk-abc123", "http://x/y", "a@b.c"] {
        assert!(!rendered.contains(secret), "response leaked {secret}: {rendered}");
    }
    for name in ["x-codex-plan-type", "x-codex-primary-used-percent", "retry-after", "x-codex-turn-state"] {
        assert_eq!(header(&headers, name), None, "header {name} must be dropped");
    }
    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_401_forwards_validated_authentication_type_and_message() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![CodexProviderResponse::JsonWithHeaders {
        status: 401,
        headers: Vec::new(),
        body: json!({
            "error": {
                "type": "authentication_error",
                "message": "Your authentication is expired"
            }
        }),
    }])
    .await;
    let app = codex_app(CodexAppOptions::new(&provider.base_url, metrics)).await;

    let response = send_router(&app, native_request("req-meta-401", "oauth-expired", "acct-expired", false)).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = response_json(response).await;
    assert_eq!(body["error"]["type"], "authentication_error");
    assert_eq!(body["error"]["message"], "Your authentication is expired");
    assert_eq!(body["error"]["code"], "upstream_error");
    assert_eq!(body["pokrov"]["error_code"], "upstream_error");
    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_500_keeps_generic_error_without_metadata() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![CodexProviderResponse::JsonWithHeaders {
        status: 500,
        headers: pairs(&[
            ("x-codex-plan-type", "plus"),
            ("x-codex-primary-used-percent", "100"),
        ]),
        body: json!({
            "error": {
                "type": "authentication_error",
                "message": "Your authentication is expired"
            }
        }),
    }])
    .await;
    let app = codex_app(CodexAppOptions::new(&provider.base_url, metrics)).await;

    let response = send_router(&app, native_request("req-meta-500", "oauth-500", "acct-500", false)).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let headers = response.headers().clone();
    let body = response_json(response).await;
    assert_eq!(body["error"]["code"], "upstream_error");
    assert_eq!(body["error"]["message"], "upstream request failed");
    assert_eq!(body["error"].as_object().expect("error object").len(), 2, "{body}");
    assert!(body["error"].get("type").is_none());
    assert!(!body.to_string().contains("Your authentication is expired"));
    assert_eq!(header(&headers, "x-codex-plan-type"), None);
    assert_eq!(header(&headers, "x-codex-primary-used-percent"), None);
    provider.shutdown().await;
}

fn assert_success_quota_headers(headers: &HeaderMap) {
    assert_eq!(header(headers, "x-codex-plan-type"), Some("plus"));
    assert_eq!(header(headers, "x-codex-primary-used-percent"), Some("100"));
    assert_eq!(header(headers, "x-codex-secondary-used-percent"), Some("12.5"));
    for excluded in [
        "x-codex-turn-state",
        "x-codex-window-id",
        "set-cookie",
        "x-provider-extra",
    ] {
        assert_eq!(header(headers, excluded), None, "header {excluded} must be dropped");
    }
}

#[tokio::test]
async fn codex_native_success_json_and_sse_forward_only_quota_headers() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let common_headers = pairs(&[
        ("x-codex-plan-type", "plus"),
        ("x-codex-primary-used-percent", "100"),
        ("x-codex-secondary-used-percent", "12.5"),
        ("x-codex-turn-state", "turn-secret"),
        ("x-codex-window-id", "window-secret"),
        ("set-cookie", "session=secret"),
        ("x-provider-extra", "extra-secret"),
    ]);
    let provider = start_codex_provider(vec![
        CodexProviderResponse::JsonWithHeaders {
            status: 200,
            headers: common_headers.clone(),
            body: native_success("resp-meta-json"),
        },
        CodexProviderResponse::SseChunksWithHeaders {
            chunks: vec![
                sse_created(0, "resp-meta-stream"),
                sse_event_frame(
                    "response.completed",
                    json!({
                        "sequence_number": 1,
                        "response": {
                            "id": "resp-meta-stream",
                            "object": "response",
                            "status": "completed",
                            "output": []
                        }
                    }),
                ),
            ],
            headers: common_headers,
        },
    ])
    .await;
    let app = codex_app(CodexAppOptions::new(&provider.base_url, metrics)).await;

    let response = send_router(&app, native_request("req-meta-success-json", "oauth-json", "acct-json", false)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    assert_success_quota_headers(&headers);
    assert_eq!(response_json(response).await["id"], "resp-meta-json");

    let response = send_router(&app, native_request("req-meta-success-sse", "oauth-sse", "acct-sse", true)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    assert_success_quota_headers(&headers);
    let body = read_data_stream(response.into_body().into_data_stream()).await;
    let events = sse_events(&body);
    let types: Vec<&str> = events
        .iter()
        .filter_map(|event| event["type"].as_str())
        .collect();
    assert_eq!(types, vec!["response.created", "response.completed"]);
    assert_eq!(provider.request_count(), 2);
    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_429_oversized_error_body_drops_fields_but_keeps_headers() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![CodexProviderResponse::JsonWithHeaders {
        status: 429,
        headers: pairs(&[("x-codex-plan-type", "plus")]),
        body: json!({
            "error": {
                "type": "usage_limit_reached",
                "message": "The usage limit has been reached",
                "detail": "x".repeat(9000)
            }
        }),
    }])
    .await;
    let app = codex_app(CodexAppOptions::new(&provider.base_url, metrics)).await;

    let response = send_router(&app, native_request("req-meta-oversized", "oauth-oversized", "acct-oversized", false)).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let headers = response.headers().clone();
    let body = response_json(response).await;
    assert_eq!(body["error"]["code"], "upstream_error");
    assert_eq!(body["error"]["message"], "upstream request failed");
    assert_eq!(body["error"].as_object().expect("error object").len(), 2, "{body}");
    assert_eq!(header(&headers, "x-codex-plan-type"), Some("plus"));
    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_429_never_exposes_request_credentials() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![CodexProviderResponse::JsonWithHeaders {
        status: 429,
        headers: pairs(&[
            ("x-codex-plan-type", "plus"),
            ("x-codex-primary-used-percent", "100"),
        ]),
        body: json!({
            "error": {
                "type": "usage_limit_reached",
                "message": "The usage limit has been reached",
                "plan_type": "plus",
                "resets_at": 1797429612
            }
        }),
    }])
    .await;
    let app = codex_app(CodexAppOptions::new(&provider.base_url, metrics)).await;
    let bearer = "oauth-bearer-meta-sentinel";
    let account = "acct-meta-sentinel";

    let response = send_router(&app, native_request("req-meta-429-secret", bearer, account, false)).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(header(response.headers(), "authorization"), None);
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body");
    let body = String::from_utf8(bytes.to_vec()).expect("utf-8");
    let header_values: String = headers
        .iter()
        .filter_map(|(name, value)| {
            value.to_str().ok().map(|value| format!("{name}: {value}"))
        })
        .collect::<Vec<_>>()
        .join("\n");
    for secret in [bearer, account, GATEWAY_KEY, CORPORATE_SECRET] {
        assert!(!body.contains(secret), "client body leaked {secret}: {body}");
        assert!(
            !header_values.contains(secret),
            "client headers leaked {secret}: {header_values}"
        );
    }
    assert!(!body.contains("Bearer"));
    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_403_forwards_validated_error_type() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![CodexProviderResponse::JsonWithHeaders {
        status: 403,
        headers: Vec::new(),
        body: json!({"error": {"type": "permission_denied"}}),
    }])
    .await;
    let app = codex_app(CodexAppOptions::new(&provider.base_url, metrics)).await;

    let response = send_router(
        &app,
        native_request("req-meta-403", "oauth-403", "acct-403", false),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = response_json(response).await;
    assert_eq!(body["error"]["type"], "permission_denied");
    assert_eq!(body["error"]["code"], "upstream_error");
    assert_eq!(body["error"]["message"], "upstream request failed");
    assert_eq!(body["pokrov"]["error_code"], "upstream_error");
    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_429_non_json_body_is_generic_but_keeps_headers() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![CodexProviderResponse::RawWithHeaders {
        status: 429,
        headers: pairs(&[
            ("content-type", "text/html"),
            ("retry-after", "7"),
            ("x-codex-plan-type", "plus"),
            ("x-codex-primary-used-percent", "100"),
        ]),
        body: "<html><body>provider html sentinel</body></html>".to_string(),
    }])
    .await;
    let app = codex_app(CodexAppOptions::new(&provider.base_url, metrics)).await;

    let response = send_router(
        &app,
        native_request("req-meta-html", "oauth-html", "acct-html", false),
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let headers = response.headers().clone();
    let body = response_json(response).await;
    assert_eq!(body["error"]["code"], "upstream_error");
    assert_eq!(body["error"]["message"], "upstream request failed");
    assert_eq!(body["error"].as_object().expect("error object").len(), 2, "{body}");
    assert!(!body.to_string().contains("provider html sentinel"));
    assert_eq!(header(&headers, "retry-after"), Some("7"));
    assert_eq!(header(&headers, "x-codex-plan-type"), Some("plus"));
    assert_eq!(header(&headers, "x-codex-primary-used-percent"), Some("100"));
    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_suppressed_metadata_keeps_forwarded_fields() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![CodexProviderResponse::JsonWithHeaders {
        status: 429,
        headers: pairs(&[("x-codex-plan-type", "plus")]),
        body: json!({
            "error": {
                "type": "usage_limit_reached",
                "message": "The usage limit has been reached",
                "plan_type": "plus",
                "resets_at": 1797429612
            }
        }),
    }])
    .await;
    let mut options = CodexAppOptions::new(&provider.base_url, metrics);
    options.response_metadata_mode = ResponseMetadataMode::Suppressed;
    let app = codex_app(options).await;

    let response = send_router(
        &app,
        native_request("req-meta-suppressed", "oauth-suppressed", "acct-suppressed", false),
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(header(response.headers(), "x-codex-plan-type"), Some("plus"));
    let body = response_json(response).await;
    assert_eq!(body["error"]["type"], "usage_limit_reached");
    assert_eq!(body["error"]["plan_type"], "plus");
    assert_eq!(body["error"]["resets_at"], 1797429612);
    assert_eq!(body["error"]["message"], "The usage limit has been reached");
    assert_eq!(body["error"]["code"], "upstream_error");
    assert!(body.get("pokrov").is_none(), "metadata must stay suppressed: {body}");
    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_retry_forwards_only_final_attempt_metadata() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![
        CodexProviderResponse::JsonWithHeaders {
            status: 429,
            headers: pairs(&[("retry-after", "0"), ("x-codex-plan-type", "pro")]),
            body: json!({
                "error": {
                    "type": "first_attempt_type",
                    "message": "First attempt message"
                }
            }),
        },
        CodexProviderResponse::JsonWithHeaders {
            status: 429,
            headers: pairs(&[("x-codex-plan-type", "plus")]),
            body: json!({
                "error": {
                    "type": "second_attempt_type",
                    "message": "Second attempt message"
                }
            }),
        },
    ])
    .await;
    let mut options = CodexAppOptions::new(&provider.base_url, metrics);
    options.provider_retry_budget = 1;
    let app = codex_app(options).await;

    let response = send_router(
        &app,
        native_request("req-meta-retry", "oauth-retry", "acct-retry", false),
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(header(response.headers(), "x-codex-plan-type"), Some("plus"));
    let body = response_json(response).await;
    assert_eq!(body["error"]["type"], "second_attempt_type");
    assert_eq!(body["error"]["message"], "Second attempt message");
    assert_eq!(provider.request_count(), 2);
    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_429_drops_message_matching_scrubber_secret() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let bearer = "securetokenletters";
    let provider = start_codex_provider(vec![CodexProviderResponse::JsonWithHeaders {
        status: 429,
        headers: pairs(&[("x-codex-plan-type", "plus")]),
        body: json!({
            "error": {
                "type": "usage_limit_reached",
                "message": format!("The usage limit {} has been reached", bearer),
                "plan_type": "plus",
                "resets_at": 1797429612
            }
        }),
    }])
    .await;
    let app = codex_app(CodexAppOptions::new(&provider.base_url, metrics)).await;

    let response = send_router(
        &app,
        native_request("req-meta-scrub", bearer, "acct-scrub", false),
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let headers = response.headers().clone();
    let body = response_json(response).await;
    assert_eq!(body["error"]["type"], "usage_limit_reached");
    assert_eq!(body["error"]["plan_type"], "plus");
    assert_eq!(body["error"]["resets_at"], 1797429612);
    assert_eq!(body["error"]["message"], "upstream request failed");
    assert!(!body.to_string().contains(bearer));
    assert_eq!(header(&headers, "x-codex-plan-type"), Some("plus"));
    provider.shutdown().await;
}
