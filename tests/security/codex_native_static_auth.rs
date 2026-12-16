use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    body::Body,
    http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode},
};
use futures_util::StreamExt;
use pokrov_api::app::ResolvedApiKeyBinding;
use pokrov_config::{
    model::{LlmConfig, ResponseMetadataMode},
    UpstreamAuthMode,
};
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};
use tokio::time::timeout;

use crate::{
    codex_test_support::{
        audit_records, codex_app, codex_app_with_config, codex_request, read_data_stream,
        response_json, send_router, sse_created, sse_event_frame, sse_events, start_codex_provider,
        wait_for_stream_drop, wait_terminal_audit, CodexAppOptions, CodexProviderResponse,
        BLOCKED_MARKER, COMPACT_PATH, GATEWAY_KEY, NATIVE_MODEL, RESPONSES_PATH,
    },
    llm_proxy_test_support::{captured_logs, install_global_log_capture},
};

const POOL_KEY: &str = "zqxjwvkn";
const CORPORATE_KEY: &str = "mplkjhgf";
const REDACTED_TOKEN: &str = "[REDACTED]";

fn static_options(base_url: &str, metrics: Arc<RuntimeMetricsRegistry>) -> CodexAppOptions {
    let mut options = CodexAppOptions::new(base_url, metrics);
    options.provider_auth_mode = Some(UpstreamAuthMode::Static);
    options.provider_api_key = Some(POOL_KEY.to_string());
    options.corporate_secret = CORPORATE_KEY.to_string();
    options
}

fn keyed_headers(request_id: &str, gateway_key: &str, extra: &[(&str, &str)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    headers.insert("x-pokrov-api-key", HeaderValue::from_str(gateway_key).expect("gateway"));
    headers.insert("x-request-id", HeaderValue::from_str(request_id).expect("request id"));
    for (name, value) in extra {
        headers.insert(HeaderName::from_bytes(name.as_bytes()).expect("header name"),
            HeaderValue::from_str(value).expect("header value"));
    }
    headers
}

fn static_request(request_id: &str, path: &str, body: Value) -> Request<Body> {
    codex_request(path, keyed_headers(request_id, GATEWAY_KEY, &[]), body)
}

fn mixed_request(
    request_id: &str,
    gateway_key: &str,
    model: &str,
    stream: bool,
    input: Value,
    extra: &[(&str, &str)],
) -> Request<Body> {
    codex_request(RESPONSES_PATH, keyed_headers(request_id, gateway_key, extra),
        json!({"model": model, "stream": stream, "input": input}))
}

fn native_payload(stream: bool) -> Value {
    json!({"model": NATIVE_MODEL, "stream": stream, "input": "hello static"})
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect()
}

fn secret_native_response(id: &str, redacted: bool) -> Value {
    let (pool, corporate) =
        if redacted { (REDACTED_TOKEN, REDACTED_TOKEN) } else { (POOL_KEY, CORPORATE_KEY) };
    json!({
        "id": id, "object": "response", "status": "completed",
        "output": [
            {"id": "msg_static", "type": "message", "role": "assistant",
             "content": [{"type": "output_text",
                "text": format!("safe before {pool} and {corporate} safe after")}]},
            {"id": "msg_nested", "type": "message", "role": "assistant",
             "content": [{"type": "output_text", "text": "nested holder"}],
             "metadata": {"pool": pool, "corporate": corporate, "safe": "keep-this"}}
        ]
    })
}

fn secret_compact_response(id: &str, redacted: bool) -> Value {
    let (text, corporate) = if redacted {
        (format!("compact {REDACTED_TOKEN} and {REDACTED_TOKEN} safe"), REDACTED_TOKEN)
    } else {
        (format!("compact {CORPORATE_KEY} and {POOL_KEY} safe"), CORPORATE_KEY)
    };
    json!({
        "id": id, "object": "response.compaction", "status": "completed", "output": [],
        "summary": {"text": text, "nested": {"corporate": corporate, "safe": "neighbor"}}
    })
}

#[tokio::test]
async fn codex_native_static_scrubs_json_and_compact() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![
        CodexProviderResponse::Json { status: 200, body: secret_native_response("resp-secret-json-1", false) },
        CodexProviderResponse::Json { status: 200, body: secret_compact_response("resp-secret-compact-1", false) },
        CodexProviderResponse::Json { status: 200, body: secret_native_response("resp-secret-json-2", false) },
        CodexProviderResponse::Json { status: 200, body: secret_compact_response("resp-secret-compact-2", false) },
    ])
    .await;
    let mut sanitized_options = static_options(&provider.base_url, metrics.clone());
    sanitized_options.output_sanitization = true;
    let sanitized_app = codex_app(sanitized_options).await;
    let plain_app = codex_app(static_options(&provider.base_url, metrics)).await;

    for (app, label, json_id, compact_id) in [
        (&sanitized_app, "enabled", "resp-secret-json-1", "resp-secret-compact-1"),
        (&plain_app, "disabled", "resp-secret-json-2", "resp-secret-compact-2"),
    ] {
        for (path, expected) in [
            (RESPONSES_PATH, secret_native_response(json_id, true)),
            (COMPACT_PATH, secret_compact_response(compact_id, true)),
        ] {
            let request_id = format!("req-static-{label}-{path}");
            let response = send_router(app, static_request(&request_id, path, native_payload(false))).await;
            assert_eq!(response.status(), StatusCode::OK, "{label} {path}");
            let body = response_json(response).await;
            assert_eq!(body, expected, "{label} {path}");
            let rendered = body.to_string();
            assert!(rendered.contains(REDACTED_TOKEN), "{label} {path}");
            assert!(!rendered.contains(POOL_KEY) && !rendered.contains(CORPORATE_KEY), "{label} {path}");
        }
    }
    assert_eq!(provider.request_count(), 4);
    provider.shutdown().await;
}

fn add_secret_split_points(text: &str, secret: &str, points: &mut Vec<usize>) {
    let mut start = 0;
    while let Some(offset) = text[start..].find(secret) {
        let index = start + offset;
        points.push(index + secret.len() / 2);
        start = index + secret.len();
    }
}

async fn wait_static_audit(logs: &Arc<Mutex<Vec<u8>>>, request_id: &str, outcome: &str) -> Value {
    let audit = wait_terminal_audit(logs, request_id).await;
    assert_eq!(audit["fields"]["auth_mode"], "static", "{request_id}");
    assert_eq!(audit["fields"]["credential_origin"], "Config", "{request_id}");
    assert_eq!(audit["fields"]["terminal_outcome"], outcome, "{request_id}");
    audit
}

fn assert_clean_logs(logs: &Arc<Mutex<Vec<u8>>>, audit: &Value, request_id: &str, secrets: &[&str]) {
    let diagnostics = captured_logs(logs);
    let per_request: Vec<&str> =
        diagnostics.lines().filter(|line| line.contains(request_id)).collect();
    assert!(!per_request.is_empty(), "expected captured logs for {request_id}");
    let joined = per_request.join("\n");
    let audit_text = audit.to_string();
    for secret in secrets {
        assert!(!joined.contains(secret), "log leaked {secret}: {joined}");
        assert!(!audit_text.contains(secret), "audit leaked {secret}: {audit_text}");
    }
}

#[tokio::test]
async fn codex_native_static_scrubs_split_sse_credentials() {
    let logs = install_global_log_capture();
    let request_id = "req-static-sse-split";
    let text = format!("safe prefix {POOL_KEY} plus {CORPORATE_KEY} tail");
    let expected = format!("safe prefix {REDACTED_TOKEN} plus {REDACTED_TOKEN} tail");
    let item = json!({
        "id": "msg_static_sse", "type": "message", "role": "assistant",
        "content": [{"type": "output_text", "text": text}]
    });
    let mut stream_text = sse_created(0, "resp-static-sse");
    stream_text.push_str(&sse_event_frame("response.output_item.added",
        json!({"sequence_number": 1, "output_index": 0,
            "item": {"id": "msg_static_sse", "type": "message", "role": "assistant", "content": []}})));
    for (sequence, delta) in [(2u64, "safe prefix zqx"), (3, "jwvkn plus mplk"), (4, "jhgf tail")] {
        stream_text.push_str(&sse_event_frame("response.output_text.delta",
            json!({"sequence_number": sequence, "item_id": "msg_static_sse",
                "output_index": 0, "content_index": 0, "delta": delta})));
    }
    stream_text.push_str(&sse_event_frame("response.output_text.done",
        json!({"sequence_number": 5, "item_id": "msg_static_sse",
            "output_index": 0, "content_index": 0, "text": text})));
    stream_text.push_str(&sse_event_frame("response.output_item.done",
        json!({"sequence_number": 6, "output_index": 0, "item": item.clone()})));
    stream_text.push_str(&sse_event_frame("response.completed",
        json!({"sequence_number": 7,
            "response": {"id": "resp-static-sse", "object": "response",
                "status": "completed", "output": [item]}})));

    let mut points = vec![0, stream_text.len()];
    add_secret_split_points(&stream_text, POOL_KEY, &mut points);
    add_secret_split_points(&stream_text, CORPORATE_KEY, &mut points);
    points.sort_unstable();
    points.dedup();
    let chunks: Vec<String> =
        points.windows(2).map(|window| stream_text[window[0]..window[1]].to_string()).collect();
    assert!(chunks.len() > 2, "transport must be split inside credential spans");

    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![CodexProviderResponse::SseChunksWithHeaders {
        chunks,
        headers: pairs(&[("x-codex-plan-type", "plus")]),
    }])
    .await;
    let app = codex_app(static_options(&provider.base_url, metrics)).await;
    let response = send_router(&app, static_request(request_id, RESPONSES_PATH, native_payload(true))).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(response.headers(), "x-codex-plan-type"), Some("plus"));
    let body = read_data_stream(response.into_body().into_data_stream()).await;
    assert!(!body.contains(POOL_KEY), "pool gateway key survived in SSE stream");
    assert!(!body.contains(CORPORATE_KEY), "corporate key survived in SSE stream");

    let events = sse_events(&body);
    for event in &events {
        let rendered = event.to_string();
        assert!(!rendered.contains(POOL_KEY) && !rendered.contains(CORPORATE_KEY));
    }
    let types: Vec<&str> = events.iter().filter_map(|event| event["type"].as_str()).collect();
    assert_eq!(types.len(), 8);
    assert_eq!(types[0], "response.created");
    assert_eq!(types[1], "response.output_item.added");
    assert_eq!(types[2..5],
        ["response.output_text.delta", "response.output_text.delta", "response.output_text.delta"]);
    assert_eq!(types[5], "response.output_text.done");
    assert_eq!(types[6], "response.output_item.done");
    assert_eq!(types[7], "response.completed");
    let deltas: String = events.iter()
        .filter(|event| event["type"] == "response.output_text.delta")
        .filter_map(|event| event["delta"].as_str())
        .collect();
    assert_eq!(deltas, expected);
    assert_eq!(events[5]["text"], expected);
    assert_eq!(events[6]["item"]["content"][0]["text"], expected);
    assert_eq!(events[7]["response"]["status"], "completed");
    assert_eq!(events[7]["response"]["output"][0]["content"][0]["text"], expected);

    let audit = wait_static_audit(&logs, request_id, "complete").await;
    assert_eq!(audit["fields"]["provider_id"], "Some(\"corporate\")");
    assert_clean_logs(&logs, &audit, request_id, &[POOL_KEY, CORPORATE_KEY]);
    provider.shutdown().await;
}

fn secret_error_body() -> Value {
    let both = format!("{POOL_KEY}_{CORPORATE_KEY}");
    json!({
        "error": {
            "type": format!("usage_limit_{both}"),
            "code": format!("code_{both}"),
            "plan_type": format!("plan_{both}"),
            "message": format!("The usage limit {POOL_KEY} {CORPORATE_KEY} reached"),
            "resets_at": 1797429612, "resets_in_seconds": 5469, "limit_window_minutes": 300
        }
    })
}

fn secret_error_headers() -> Vec<(String, String)> {
    let both = format!("{POOL_KEY}_{CORPORATE_KEY}");
    let secret_name = format!("x-codex-primary-{POOL_KEY}");
    pairs(&[
        ("content-type", "application/json"),
        ("x-codex-plan-type", both.as_str()),
        (secret_name.as_str(), "100"),
        ("x-codex-secondary-used-percent", "12.5"),
        ("x-codex-credits-balance", "7"),
        ("retry-after", "12"),
    ])
}

fn assert_error_metadata(body: &Value, headers: &HeaderMap) {
    assert_eq!(body["error"]["code"], "upstream_error");
    assert_eq!(body["error"]["message"], "upstream request failed");
    assert_eq!(body["error"]["resets_at"], 1797429612);
    assert_eq!(body["error"]["resets_in_seconds"], 5469);
    assert_eq!(body["error"]["limit_window_minutes"], 300);
    assert!(body["error"].get("type").is_none(), "secret type survived: {body}");
    assert!(body["error"].get("plan_type").is_none(), "secret plan_type survived: {body}");
    let rendered = body.to_string();
    assert!(!rendered.contains(POOL_KEY), "pool gateway key survived: {rendered}");
    assert!(!rendered.contains(CORPORATE_KEY), "corporate key survived: {rendered}");
    assert_eq!(header(headers, "x-codex-secondary-used-percent"), Some("12.5"));
    assert_eq!(header(headers, "x-codex-credits-balance"), Some("7"));
    assert_eq!(header(headers, "retry-after"), Some("12"));
    assert_eq!(header(headers, "x-codex-plan-type"), None);
    assert_eq!(header(headers, &format!("x-codex-primary-{POOL_KEY}")), None);
    for value in headers.values().filter_map(|value| value.to_str().ok()) {
        assert!(!value.contains(POOL_KEY) && !value.contains(CORPORATE_KEY));
    }
}

#[tokio::test]
async fn codex_native_static_metadata_errors_do_not_disclose_keys() {
    let logs = install_global_log_capture();
    let secret_type = format!("usage_limit_{POOL_KEY}_{CORPORATE_KEY}");
    let cases = [(401u16, false), (401, true), (403, false), (403, true), (429, false), (429, true)];
    let mut responses: Vec<CodexProviderResponse> = cases
        .iter()
        .map(|(status, _)| CodexProviderResponse::JsonWithHeaders {
            status: *status,
            headers: secret_error_headers(),
            body: secret_error_body(),
        })
        .collect();
    responses.push(CodexProviderResponse::JsonWithHeaders {
        status: 429, headers: secret_error_headers(), body: secret_error_body(),
    });
    let success_secret = format!("{POOL_KEY}_{CORPORATE_KEY}");
    responses.push(CodexProviderResponse::JsonWithHeaders {
        status: 200,
        headers: pairs(&[
            ("x-codex-plan-type", success_secret.as_str()),
            ("x-codex-primary-used-percent", POOL_KEY),
            ("x-codex-secondary-used-percent", "12.5"),
            ("x-codex-credits-balance", "7"),
        ]),
        body: json!({"id": "resp-meta-static-success", "object": "response", "status": "completed", "output": []}),
    });
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(responses).await;
    let app = codex_app(static_options(&provider.base_url, metrics.clone())).await;

    for (status, stream) in cases {
        let request_id = format!("req-meta-static-{status}-{}", if stream { "stream" } else { "json" });
        let body = json!({"model": NATIVE_MODEL, "stream": stream, "input": "hello"});
        let response = send_router(&app, static_request(&request_id, RESPONSES_PATH, body)).await;
        assert_eq!(response.status(), StatusCode::from_u16(status).expect("status"));
        let headers = response.headers().clone();
        let body = response_json(response).await;
        assert_eq!(body["pokrov"]["error_code"], "upstream_error");
        assert_error_metadata(&body, &headers);

        let audit = wait_static_audit(&logs, &request_id, "upstream_rejected").await;
        let expected_status = format!("Some({status})");
        assert_eq!(audit["fields"]["upstream_status"].as_str(), Some(expected_status.as_str()));
        assert!(audit["fields"]["upstream_error_type"].is_null(),
            "removed type must not enter audit: {audit}");
        assert_clean_logs(&logs, &audit, &request_id, &[POOL_KEY, CORPORATE_KEY, secret_type.as_str()]);
        let diagnostics = captured_logs(&logs);
        let status_lines: Vec<&str> = diagnostics.lines()
            .filter(|line| line.contains(&request_id) && line.contains("upstream_status_error"))
            .collect();
        assert_eq!(status_lines.len(), 1, "expected one status warning for {request_id}");
        assert!(!status_lines[0].contains(&secret_type));
    }

    let mut suppressed_options = static_options(&provider.base_url, metrics);
    suppressed_options.response_metadata_mode = ResponseMetadataMode::Suppressed;
    let suppressed_app = codex_app(suppressed_options).await;
    let request_id = "req-meta-static-suppressed";
    let response = send_router(&suppressed_app,
        static_request(request_id, RESPONSES_PATH, native_payload(false))).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let headers = response.headers().clone();
    let body = response_json(response).await;
    assert!(body.get("pokrov").is_none(), "metadata must stay suppressed: {body}");
    assert_error_metadata(&body, &headers);
    let audit = wait_static_audit(&logs, request_id, "upstream_rejected").await;
    assert_clean_logs(&logs, &audit, request_id, &[POOL_KEY, CORPORATE_KEY, secret_type.as_str()]);

    let request_id = "req-meta-static-success";
    let response = send_router(&app, static_request(request_id, RESPONSES_PATH, native_payload(false))).await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    let body = response_json(response).await;
    assert_eq!(body["id"], "resp-meta-static-success");
    assert_eq!(header(&headers, "x-codex-plan-type"), None);
    assert_eq!(header(&headers, "x-codex-primary-used-percent"), None);
    assert_eq!(header(&headers, "x-codex-secondary-used-percent"), Some("12.5"));
    assert_eq!(header(&headers, "x-codex-credits-balance"), Some("7"));
    for value in headers.values().filter_map(|value| value.to_str().ok()) {
        assert!(!value.contains(POOL_KEY) && !value.contains(CORPORATE_KEY));
    }
    let audit = wait_static_audit(&logs, request_id, "complete").await;
    assert_clean_logs(&logs, &audit, request_id, &[POOL_KEY, CORPORATE_KEY, secret_type.as_str()]);
    assert_eq!(provider.request_count(), 8);
    provider.shutdown().await;
}

fn audit_provider(base_url: &str, id: &str, mode: &str, api_key: &str) -> Value {
    json!({
        "id": id, "base_url": base_url, "upstream_path": "/responses",
        "codex_passthrough": true, "upstream_auth_mode": mode,
        "auth": {"api_key": api_key, "headers": {"X-Upstream-Api-Key": "env:UPSTREAM_API_KEY"}},
        "timeout_ms": 5000, "retry_budget": 0, "enabled": true
    })
}

fn mixed_audit_config(base_url: &str) -> LlmConfig {
    serde_json::from_value(json!({
        "providers": [
            audit_provider(base_url, "static", "static", "env:POOL_API_KEY"),
            audit_provider(base_url, "unresolved", "static", "env:POOL_API_KEY"),
            audit_provider(base_url, "passthrough", "passthrough", "")
        ],
        "routes": [
            {"model": "static-model", "provider_id": "static", "output_sanitization": false, "enabled": true},
            {"model": "unresolved-model", "provider_id": "unresolved", "output_sanitization": false, "enabled": true},
            {"model": "passthrough-model", "provider_id": "passthrough", "output_sanitization": false, "enabled": true}
        ],
        "defaults": {"profile_id": "strict", "output_sanitization": false,
            "stream_sanitization_max_buffer_bytes": 1048576}
    }))
    .expect("audit mixed config deserializes")
}

#[tokio::test]
async fn codex_native_static_metadata_single_terminal_audit() {
    let logs = install_global_log_capture();
    let pool_key = "pool-audit-sentinel-9c4f";
    let corporate_key = "corporate-audit-sentinel-2a7b";
    let gateway_key = "gateway-audit-sentinel-8e5d";
    let ignored_oauth = "ignored-oauth-audit-sentinel-4f2a";
    let account_sentinel = "account-audit-sentinel-5d1b";
    let payload_sentinel = "payload-audit-sentinel-7b3c";
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![
        CodexProviderResponse::Json { status: 200, body: secret_native_response("resp-audit-static", true) },
        CodexProviderResponse::Json { status: 429, body: json!({"error": {"message": "provider static rejection"}}) },
        CodexProviderResponse::GatedSse { head: sse_created(0, "resp-audit-cancel"), tail: String::new() },
        CodexProviderResponse::Json { status: 200, body: secret_native_response("resp-audit-passthrough", true) },
    ])
    .await;
    let mut options = CodexAppOptions::new(&provider.base_url, metrics);
    options.upstream_auth_mode = UpstreamAuthMode::Static;
    options.gateway_keys = vec![ResolvedApiKeyBinding {
        key: gateway_key.to_string(), profile: "strict".to_string(),
    }];
    let keys = BTreeMap::from([("static".to_string(), pool_key.to_string())]);
    let corporate = BTreeMap::from([("X-Upstream-Api-Key".to_string(), corporate_key.to_string())]);
    let headers = BTreeMap::from([
        ("static".to_string(), corporate.clone()),
        ("unresolved".to_string(), corporate.clone()),
        ("passthrough".to_string(), corporate),
    ]);
    let app = codex_app_with_config(options, mixed_audit_config(&provider.base_url), keys, headers).await;
    let oauth_header = format!("Bearer {ignored_oauth}");
    let expected_pool = format!("Bearer {pool_key}");
    let expected_oauth = format!("Bearer {ignored_oauth}");

    let request_id = "req-audit-static-success";
    let response = send_router(&app, mixed_request(request_id, gateway_key, "static-model", false,
        json!(format!("static {payload_sentinel}")), &[("authorization", oauth_header.as_str())])).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_json(response).await["id"], "resp-audit-static");
    let captured = provider.captured_requests().await;
    assert_eq!(captured[0].values("authorization"), vec![expected_pool.as_str()]);
    assert_eq!(captured[0].values("x-upstream-api-key"), vec![corporate_key]);
    assert!(captured[0].values("chatgpt-account-id").is_empty());
    wait_static_audit(&logs, request_id, "complete").await;

    let request_id = "req-audit-static-account";
    let response = send_router(&app, mixed_request(request_id, gateway_key, "static-model", false,
        json!(payload_sentinel), &[("chatgpt-account-id", account_sentinel)])).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response_json(response).await["error"]["code"], "invalid_request");
    let audit = wait_static_audit(&logs, request_id, "rejected").await;
    assert_eq!(audit["fields"]["block_reason"], "invalid_request");

    let request_id = "req-audit-unresolved";
    let response = send_router(&app, mixed_request(request_id, gateway_key, "unresolved-model", false,
        json!(payload_sentinel), &[])).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response_json(response).await["error"]["code"], "upstream_unavailable");
    let audit = wait_static_audit(&logs, request_id, "rejected").await;
    assert_eq!(audit["fields"]["block_reason"], "upstream_unavailable");

    let request_id = "req-audit-input-block";
    let response = send_router(&app, mixed_request(request_id, gateway_key, "static-model", false,
        json!(format!("{BLOCKED_MARKER} {payload_sentinel}")), &[])).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(response_json(response).await["error"]["code"], "policy_blocked");
    wait_static_audit(&logs, request_id, "input_blocked").await;

    let request_id = "req-audit-upstream-reject";
    let response = send_router(&app, mixed_request(request_id, gateway_key, "static-model", false,
        json!(payload_sentinel), &[])).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response_json(response).await["error"]["code"], "upstream_error");
    wait_static_audit(&logs, request_id, "upstream_rejected").await;

    let request_id = "req-audit-cancel";
    let response = send_router(&app, mixed_request(request_id, gateway_key, "static-model", true,
        json!(format!("cancel {payload_sentinel}")), &[])).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body_stream = response.into_body().into_data_stream();
    let first = timeout(Duration::from_secs(2), body_stream.next())
        .await.expect("first event arrives").expect("first chunk").expect("first chunk succeeds");
    assert!(String::from_utf8(first.to_vec()).expect("utf-8").contains("response.created"));
    drop(body_stream);
    wait_for_stream_drop(&provider).await;
    let audit = wait_static_audit(&logs, request_id, "client_dropped").await;
    assert_eq!(audit["fields"]["stream"], true);

    let request_id = "req-audit-passthrough";
    let response = send_router(&app, mixed_request(request_id, gateway_key, "passthrough-model", false,
        json!(format!("pass {payload_sentinel}")),
        &[("authorization", oauth_header.as_str()), ("chatgpt-account-id", account_sentinel)])).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_json(response).await["id"], "resp-audit-passthrough");
    let captured = provider.captured_requests().await;
    assert_eq!(captured[3].values("authorization"), vec![expected_oauth.as_str()]);
    assert_eq!(captured[3].values("chatgpt-account-id"), vec![account_sentinel]);
    let audit = wait_terminal_audit(&logs, request_id).await;
    assert_eq!(audit["fields"]["auth_mode"], "passthrough");
    assert_eq!(audit["fields"]["credential_origin"], "Request");
    assert_eq!(audit["fields"]["terminal_outcome"], "complete");
    assert_eq!(provider.request_count(), 4);

    let diagnostics = captured_logs(&logs);
    for request_id in [
        "req-audit-static-success", "req-audit-static-account", "req-audit-unresolved",
        "req-audit-input-block", "req-audit-upstream-reject", "req-audit-cancel",
        "req-audit-passthrough",
    ] {
        let records = audit_records(&diagnostics, request_id);
        assert_eq!(records.len(), 1, "one terminal audit for {request_id}: {records:?}");
        assert!(records[0]["fields"]["terminal_outcome"].as_str().is_some(),
            "missing terminal outcome for {request_id}");
    }
    for sentinel in [pool_key, corporate_key, gateway_key, ignored_oauth, account_sentinel,
        payload_sentinel, BLOCKED_MARKER] {
        assert!(!diagnostics.contains(sentinel), "diagnostic capture leaked sentinel {sentinel}");
    }
    provider.shutdown().await;
}
