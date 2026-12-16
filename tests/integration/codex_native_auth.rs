use std::{collections::BTreeMap, sync::Arc, time::Duration};

use axum::{
    body::Body,
    http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode},
    response::Response,
    Router,
};
use pokrov_config::rate_limit::{RateLimitEnforcementMode, RateLimitProfile};
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::codex_test_support::{
    codex_app, start_codex_provider, CodexAppOptions, CodexProviderHandle, CodexProviderResponse,
    BLOCKED_MARKER, CORPORATE_SECRET, GATEWAY_KEY, NATIVE_MODEL,
};

const RESPONSES_PATH: &str = "/backend-api/codex/responses";
const COMPACT_PATH: &str = "/backend-api/codex/responses/compact";

fn auth_headers(bearer: &str, account: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert("x-pokrov-api-key", HeaderValue::from_static(GATEWAY_KEY));
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {bearer}")).expect("authorization value"),
    );
    headers.insert(
        "chatgpt-account-id",
        HeaderValue::from_str(account).expect("account header value"),
    );
    headers
}

fn json_request(path: &str, headers: HeaderMap, body: Value) -> Request<Body> {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .body(Body::from(serde_json::to_vec(&body).expect("request body encodes")))
        .expect("request builds");
    *request.headers_mut() = headers;
    request
}

async fn send(app: &Router, request: Request<Body>) -> Response {
    app.clone().oneshot(request).await.expect("router request completes")
}

async fn json_response(response: Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("body decodes");
    serde_json::from_slice(&bytes).expect("response body must be JSON")
}

async fn assert_error(
    app: &Router,
    provider: &CodexProviderHandle,
    request: Request<Body>,
    expected_status: StatusCode,
    expected_code: &str,
    expected_request_id: &str,
) -> Value {
    let before = provider.request_count();
    let response = send(app, request).await;
    assert_eq!(response.status(), expected_status);
    assert_eq!(
        response.headers().get("x-request-id").and_then(|value| value.to_str().ok()),
        Some(expected_request_id)
    );
    let body = json_response(response).await;
    assert_eq!(body["request_id"], expected_request_id);
    assert_eq!(body["error"]["code"], expected_code);
    assert_eq!(provider.request_count(), before, "rejected request must not dispatch upstream");
    body
}

async fn assert_headers_error(
    app: &Router,
    provider: &CodexProviderHandle,
    id: &str,
    expected_status: StatusCode,
    expected_code: &str,
    mut headers: HeaderMap,
    body: &Value,
) -> Value {
    headers.insert("x-request-id", HeaderValue::from_str(id).expect("request id"));
    assert_error(app, provider, json_request(RESPONSES_PATH, headers, body.clone()), expected_status, expected_code, id).await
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

fn event_frame(event_type: &str, mut value: Value) -> String {
    value["type"] = Value::String(event_type.to_string());
    format!("event: {event_type}\ndata: {}\n\n", serde_json::to_string(&value).expect("event"))
}

fn sse_head() -> String {
    let created = event_frame("response.created", json!({
        "sequence_number": 1,
        "response": {"id": "resp_stream_1", "object": "response", "status": "in_progress", "output": []}
    }));
    let added = event_frame("response.output_item.added", json!({
        "sequence_number": 2,
        "output_index": 0,
        "item": {"id": "msg_1", "type": "message", "role": "assistant", "content": []}
    }));
    let delta = event_frame("response.output_text.delta", json!({
        "sequence_number": 3, "item_id": "msg_1", "output_index": 0,
        "content_index": 0, "delta": "hello native"
    }));
    created + &added + &delta
}

fn sse_tail() -> String {
    let text_item = json!({
        "id": "msg_1", "type": "message", "role": "assistant",
        "content": [{"type": "output_text", "text": "hello native"}]
    });
    let done = event_frame("response.output_text.done", json!({
        "sequence_number": 4, "item_id": "msg_1", "output_index": 0,
        "content_index": 0, "text": "hello native"
    }));
    let item_done = event_frame("response.output_item.done", json!({
        "sequence_number": 5, "output_index": 0, "item": text_item
    }));
    let completed = event_frame("response.completed", json!({
        "sequence_number": 6,
        "response": {
            "id": "resp_stream_1", "object": "response", "status": "completed", "output": [text_item]
        }
    }));
    done + &item_done + &completed
}

fn sse_events(text: &str) -> Vec<Value> {
    text.split("\n\n")
        .filter_map(|frame| {
            frame
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .and_then(|data| serde_json::from_str(data).ok())
        })
        .collect()
}

#[tokio::test]
async fn codex_native_auth_exact_paths_and_zero_dispatch_failures() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![
        CodexProviderResponse::Json { status: 200, body: native_success("resp-1") },
        CodexProviderResponse::Json {
            status: 200,
            body: json!({"id": "resp-compact-1", "object": "response.compaction", "status": "completed", "output": []}),
        },
        CodexProviderResponse::Json { status: 401, body: json!({"error": {"message": "provider-401-secret-detail"}}) },
        CodexProviderResponse::Json { status: 403, body: json!({"error": {"message": "provider-403-secret-detail"}}) },
        CodexProviderResponse::Json { status: 429, body: json!({"error": {"message": "provider-429-secret-detail"}}) },
        CodexProviderResponse::GatedSse { head: sse_head(), tail: sse_tail() },
        CodexProviderResponse::Json { status: 429, body: json!({"error": {"message": "provider-stream-429-secret"}}) },
        CodexProviderResponse::Redirect { location: "/v1/redirect-target".to_string() },
    ])
    .await;
    let app = codex_app(CodexAppOptions::new(&provider.base_url, metrics.clone())).await;
    let payload = json!({"model": NATIVE_MODEL, "stream": false, "input": "hello"});

    let mut headers = auth_headers("oauth-token-a", "acct-1");
    headers.insert("x-upstream-api-key", HeaderValue::from_static("inbound-corporate-ignored"));
    headers.insert("x-request-id", HeaderValue::from_static("req-codex-json"));
    let response = send(&app, json_request(RESPONSES_PATH, headers, payload.clone())).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("x-request-id").and_then(|v| v.to_str().ok()), Some("req-codex-json"));
    assert_eq!(json_response(response).await, native_success("resp-1"));
    assert_eq!(provider.request_count(), 1);
    let captured = provider.captured_requests().await;
    let first = &captured[0];
    assert_eq!(first.method, "POST");
    assert_eq!(first.path, "/v1/responses");
    assert_eq!(first.values("authorization"), vec!["Bearer oauth-token-a"]);
    assert_eq!(first.values("chatgpt-account-id"), vec!["acct-1"]);
    assert_eq!(first.values("x-upstream-api-key"), vec![CORPORATE_SECRET]);
    assert!(first.values("x-pokrov-api-key").is_empty());
    assert_eq!(first.json_body()["input"], "hello");
    assert_eq!(first.json_body()["model"], NATIVE_MODEL);

    let response = send(
        &app,
        json_request(COMPACT_PATH, auth_headers("oauth-token-b", "acct-2"), json!({"model": NATIVE_MODEL, "stream": false, "input": "compact me"})),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_response(response).await["id"], "resp-compact-1");
    assert_eq!(provider.request_count(), 2);
    let captured = provider.captured_requests().await;
    let compact = &captured[1];
    assert_eq!(compact.path, "/v1/responses/compact");
    assert_eq!(compact.values("authorization"), vec!["Bearer oauth-token-b"]);
    assert_eq!(compact.values("chatgpt-account-id"), vec!["acct-2"]);
    assert_eq!(compact.values("x-upstream-api-key"), vec![CORPORATE_SECRET]);
    assert!(compact.values("x-pokrov-api-key").is_empty());

    let unapproved = send(&app, json_request("/v1/codex/responses", auth_headers("oauth-token-x", "acct-x"), payload.clone())).await;
    assert_eq!(unapproved.status(), StatusCode::NOT_FOUND);
    assert_eq!(provider.request_count(), 2);

    let mut no_gateway = HeaderMap::new();
    no_gateway.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    assert_headers_error(&app, &provider, "req-codex-no-gateway", StatusCode::UNAUTHORIZED, "gateway_unauthorized", no_gateway, &payload).await;

    let mut bad_gateway = auth_headers("oauth-token-c", "acct-3");
    bad_gateway.insert("x-pokrov-api-key", HeaderValue::from_static("wrong-gateway-key"));
    assert_headers_error(&app, &provider, "req-codex-bad-gateway", StatusCode::UNAUTHORIZED, "gateway_unauthorized", bad_gateway, &payload).await;

    let mut duplicate_gateway = auth_headers("oauth-token-c", "acct-3");
    duplicate_gateway.append("x-pokrov-api-key", HeaderValue::from_static(GATEWAY_KEY));
    assert_headers_error(&app, &provider, "req-codex-dup-gateway", StatusCode::UNAUTHORIZED, "gateway_unauthorized", duplicate_gateway, &payload).await;

    let mut missing_oauth = auth_headers("unused", "acct-4");
    missing_oauth.remove(header::AUTHORIZATION);
    assert_headers_error(&app, &provider, "req-codex-no-oauth", StatusCode::UNPROCESSABLE_ENTITY, "upstream_credential_missing", missing_oauth, &payload).await;

    let mut malformed_oauth = auth_headers("unused", "acct-5");
    malformed_oauth.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic abc"));
    assert_headers_error(&app, &provider, "req-codex-bad-oauth", StatusCode::UNPROCESSABLE_ENTITY, "upstream_credential_invalid", malformed_oauth, &payload).await;

    let mut punctuated_oauth = auth_headers("unused", "acct-5");
    punctuated_oauth.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer abc?def"));
    assert_headers_error(&app, &provider, "req-codex-punctuated-oauth", StatusCode::UNPROCESSABLE_ENTITY, "upstream_credential_invalid", punctuated_oauth, &payload).await;

    let same_key_oauth = auth_headers(GATEWAY_KEY, "acct-same-key");
    let same_key_body = assert_headers_error(
        &app,
        &provider,
        "req-codex-same-key-oauth",
        StatusCode::UNPROCESSABLE_ENTITY,
        "upstream_credential_invalid",
        same_key_oauth,
        &payload,
    )
    .await;
    assert!(!same_key_body.to_string().contains(GATEWAY_KEY));

    let mut duplicate_oauth = auth_headers("oauth-1", "acct-6");
    duplicate_oauth.append(header::AUTHORIZATION, HeaderValue::from_static("Bearer oauth-2"));
    assert_headers_error(&app, &provider, "req-codex-dup-oauth", StatusCode::UNPROCESSABLE_ENTITY, "upstream_credential_invalid", duplicate_oauth, &payload).await;

    let mut missing_account = auth_headers("oauth-token-d", "unused");
    missing_account.remove("chatgpt-account-id");
    assert_headers_error(&app, &provider, "req-codex-no-account", StatusCode::BAD_REQUEST, "invalid_request", missing_account, &payload).await;

    for (id, account) in [("req-codex-ambiguous-account", "acct-a, acct-b"), ("req-codex-blank-account", "   ")] {
        let mut headers = auth_headers("oauth-token-e", "unused");
        headers.insert("chatgpt-account-id", HeaderValue::from_str(account).expect("account"));
        assert_headers_error(&app, &provider, id, StatusCode::BAD_REQUEST, "invalid_request", headers, &payload).await;
    }

    let mut duplicate_account = auth_headers("oauth-token-e", "acct-a");
    duplicate_account.append("chatgpt-account-id", HeaderValue::from_static("acct-b"));
    assert_headers_error(&app, &provider, "req-codex-two-accounts", StatusCode::BAD_REQUEST, "invalid_request", duplicate_account, &payload).await;

    let mut malformed_body = auth_headers("oauth-token-f", "acct-f");
    malformed_body.insert("x-request-id", HeaderValue::from_static("req-codex-bad-json"));
    let mut request = Request::builder().method(Method::POST).uri(RESPONSES_PATH).body(Body::from("{invalid")).expect("request");
    *request.headers_mut() = malformed_body;
    let response = send(&app, request).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json_response(response).await;
    assert_eq!(body["request_id"], "req-codex-bad-json");
    assert_eq!(body["error"]["code"], "invalid_request");
    assert_eq!(body["error"]["message"], "invalid request body");
    assert_eq!(provider.request_count(), 2);

    let mut oversized_headers = auth_headers("oauth-token-f", "acct-f");
    oversized_headers.insert("x-request-id", HeaderValue::from_static("req-codex-oversized"));
    let mut oversized = Request::builder().method(Method::POST).uri(RESPONSES_PATH).body(Body::from(vec![b'a'; 4 * 1024 * 1024 + 1])).expect("request");
    *oversized.headers_mut() = oversized_headers;
    let response = send(&app, oversized).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = json_response(response).await;
    assert_eq!(body["request_id"], "req-codex-oversized");
    assert_eq!(body["error"]["code"], "invalid_request");
    assert_eq!(body["error"]["message"], "request body exceeds configured size limit");
    assert_eq!(provider.request_count(), 2);

    let unknown_body = assert_headers_error(
        &app,
        &provider,
        "req-codex-unknown",
        StatusCode::UNPROCESSABLE_ENTITY,
        "model_not_routed",
        auth_headers("oauth-token-g", "acct-g"),
        &json!({"model": "unknown-model-sentinel", "stream": false, "input": "hello"}),
    )
    .await;
    assert!(!unknown_body.to_string().contains("unknown-model-sentinel"));

    for (status, sentinel) in [(401, "provider-401-secret-detail"), (403, "provider-403-secret-detail"), (429, "provider-429-secret-detail")] {
        let id = format!("req-codex-upstream-{status}");
        let mut headers = auth_headers("oauth-token-upstream", "acct-upstream");
        headers.insert("x-request-id", HeaderValue::from_str(&id).expect("id"));
        let before = provider.request_count();
        let response = send(&app, json_request(RESPONSES_PATH, headers, payload.clone())).await;
        assert_eq!(response.status(), StatusCode::from_u16(status).expect("status"));
        let body = json_response(response).await;
        assert_eq!(body["request_id"], id);
        assert_eq!(body["error"]["code"], "upstream_error");
        assert_eq!(body["error"]["message"], "upstream request failed");
        assert!(!body.to_string().contains(sentinel));
        assert_eq!(provider.request_count(), before + 1);
    }

    let mut stream_headers = auth_headers("oauth-stream", "acct-stream");
    stream_headers.insert("x-request-id", HeaderValue::from_static("req-codex-stream"));
    let stream_request = json_request(RESPONSES_PATH, stream_headers, json!({"model": NATIVE_MODEL, "stream": true, "input": "hello stream"}));
    let response = tokio::time::timeout(Duration::from_secs(3), send(&app, stream_request)).await.expect("headers must return before upstream completes");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()), Some("text/event-stream"));
    assert_eq!(response.headers().get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()), Some("no-cache"));
    assert_eq!(provider.request_count(), 6);
    provider.release_stream();
    let bytes = tokio::time::timeout(Duration::from_secs(3), axum::body::to_bytes(response.into_body(), usize::MAX)).await.expect("stream completes").expect("stream body");
    let text = String::from_utf8(bytes.to_vec()).expect("stream utf-8");
    let events = sse_events(&text);
    let types: Vec<&str> = events.iter().filter_map(|value| value["type"].as_str()).collect();
    assert_eq!(types, vec!["response.created", "response.output_item.added", "response.output_text.delta", "response.output_text.done", "response.output_item.done", "response.completed"]);
    assert_eq!(events[2]["delta"], "hello native");
    assert_eq!(events[5]["response"]["status"], "completed");
    assert!(!text.contains("[DONE]"));

    let mut pre_commit = auth_headers("oauth-stream-429", "acct-stream-429");
    pre_commit.insert("x-request-id", HeaderValue::from_static("req-codex-stream-429"));
    let before = provider.request_count();
    let response = send(&app, json_request(RESPONSES_PATH, pre_commit, json!({"model": NATIVE_MODEL, "stream": true, "input": "hello"}))).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let body = json_response(response).await;
    assert_eq!(body["request_id"], "req-codex-stream-429");
    assert_eq!(body["error"]["code"], "upstream_error");
    assert_eq!(body["error"]["message"], "upstream request failed");
    assert!(!body.to_string().contains("provider-stream-429-secret"));
    assert_eq!(provider.request_count(), before + 1);

    let mut redirect_headers = auth_headers("oauth-redirect", "acct-redirect");
    redirect_headers.insert("x-request-id", HeaderValue::from_static("req-codex-redirect"));
    let before = provider.request_count();
    let response = send(&app, json_request(RESPONSES_PATH, redirect_headers, payload.clone())).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = json_response(response).await;
    assert_eq!(body["request_id"], "req-codex-redirect");
    assert_eq!(body["error"]["code"], "upstream_error");
    assert!(!body.to_string().contains("redirect-body-must-not-be-relayed"));
    assert_eq!(provider.request_count(), before + 1);
    assert_eq!(provider.redirect_target_request_count(), 0);

    let mut single_bearer_options = CodexAppOptions::new(&provider.base_url, metrics.clone());
    single_bearer_options.allow_single_bearer_passthrough = true;
    let single_bearer_app = codex_app(single_bearer_options).await;
    let mut single_bearer = HeaderMap::new();
    single_bearer.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    single_bearer.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {GATEWAY_KEY}")).expect("bearer"),
    );
    single_bearer.insert("chatgpt-account-id", HeaderValue::from_static("acct-bearer"));
    assert_headers_error(
        &single_bearer_app,
        &provider,
        "req-codex-single-bearer",
        StatusCode::UNAUTHORIZED,
        "passthrough_requires_api_key_gateway_auth",
        single_bearer,
        &payload,
    )
    .await;

    let rendered = metrics.render_prometheus().expect("metrics should render");
    assert!(rendered.contains("route=\"/backend-api/codex/responses\""));
    assert!(rendered.contains("route=\"/backend-api/codex/responses/compact\""));
    assert!(!rendered.contains(CORPORATE_SECRET));
    assert!(!rendered.contains("oauth-token-a"));

    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_auth_reuses_identity_and_rate_limit() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![
        CodexProviderResponse::Json { status: 200, body: native_success("resp-a") },
        CodexProviderResponse::Json { status: 200, body: native_success("resp-c") },
    ])
    .await;
    let mut options = CodexAppOptions::new(&provider.base_url, metrics.clone());
    options.identity_profile_bindings = BTreeMap::from([
        ("tenant-a".to_string(), "minimal".to_string()),
        ("tenant-b".to_string(), "strict".to_string()),
        ("tenant-c".to_string(), "minimal".to_string()),
    ]);
    options.rate_limit_profile = Some(RateLimitProfile {
        requests_per_minute: 1,
        token_units_per_minute: 10000,
        burst_multiplier: 1.0,
        enforcement_mode: RateLimitEnforcementMode::Enforce,
    });
    let app = codex_app(options).await;

    let marker_payload = json!({"model": NATIVE_MODEL, "stream": false, "input": format!("hello {BLOCKED_MARKER} world")});
    let mut first_headers = auth_headers("oauth-tenant", "acct-tenant");
    first_headers.insert("x-pokrov-client-id", HeaderValue::from_static("tenant-a"));
    first_headers.insert("x-request-id", HeaderValue::from_static("req-tenant-a-1"));
    let first = send(&app, json_request(RESPONSES_PATH, first_headers, marker_payload.clone())).await;
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(json_response(first).await["id"], "resp-a");
    assert_eq!(provider.request_count(), 1);

    let mut second_headers = auth_headers("oauth-tenant", "acct-tenant");
    second_headers.insert("x-pokrov-client-id", HeaderValue::from_static("tenant-a"));
    second_headers.insert("x-request-id", HeaderValue::from_static("req-tenant-a-2"));
    let second = send(&app, json_request(RESPONSES_PATH, second_headers, marker_payload.clone())).await;
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(second.headers().get("x-request-id").and_then(|v| v.to_str().ok()), Some("req-tenant-a-2"));
    let second_body = json_response(second).await;
    assert_eq!(second_body["request_id"], "req-tenant-a-2");
    assert_eq!(second_body["error"]["code"], "rate_limit_exceeded");
    assert!(second_body["retry_after_ms"].as_u64().unwrap_or(0) > 0);
    assert!(second_body["limit"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(provider.request_count(), 1);

    let mut blocked_headers = auth_headers("oauth-tenant", "acct-tenant");
    blocked_headers.insert("x-pokrov-client-id", HeaderValue::from_static("tenant-b"));
    blocked_headers.insert("x-request-id", HeaderValue::from_static("req-tenant-b-1"));
    let blocked = send(&app, json_request(RESPONSES_PATH, blocked_headers, marker_payload.clone())).await;
    assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
    assert_eq!(blocked.headers().get("x-request-id").and_then(|v| v.to_str().ok()), Some("req-tenant-b-1"));
    let blocked_body = json_response(blocked).await;
    assert_eq!(blocked_body["request_id"], "req-tenant-b-1");
    assert_eq!(blocked_body["error"]["code"], "policy_blocked");
    assert_eq!(blocked_body["error"]["message"], "Request blocked by policy");
    assert_eq!(provider.request_count(), 1);

    let mut fourth_headers = auth_headers("oauth-tenant", "acct-tenant");
    fourth_headers.insert("x-pokrov-client-id", HeaderValue::from_static("tenant-c"));
    fourth_headers.insert("x-request-id", HeaderValue::from_static("req-tenant-c-1"));
    let fourth = send(&app, json_request(RESPONSES_PATH, fourth_headers, marker_payload)).await;
    assert_eq!(fourth.status(), StatusCode::OK);
    assert_eq!(json_response(fourth).await["id"], "resp-c");
    assert_eq!(provider.request_count(), 2);

    let captured = provider.captured_requests().await;
    assert_eq!(captured.len(), 2);
    for request in &captured {
        assert_eq!(request.path, "/v1/responses");
        assert_eq!(request.values("authorization"), vec!["Bearer oauth-tenant"]);
        assert_eq!(request.values("chatgpt-account-id"), vec!["acct-tenant"]);
        assert_eq!(request.values("x-upstream-api-key"), vec![CORPORATE_SECRET]);
        assert!(request.values("x-pokrov-api-key").is_empty());
    }
    assert_eq!(captured[0].json_body()["input"].as_str(), Some("hello FORBIDDEN_MARKER world"));

    let rendered = metrics.render_prometheus().expect("metrics should render");
    assert!(rendered.contains("pokrov_rate_limit_events_total"));
    assert!(rendered.contains("route=\"/backend-api/codex/responses\""));
    assert!(rendered.contains("policy_profile=\"strict\""));

    provider.shutdown().await;
}
