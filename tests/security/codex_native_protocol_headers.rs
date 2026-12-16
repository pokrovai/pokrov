use std::sync::Arc;

use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use pokrov_config::UpstreamAuthMode;
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};

use crate::{
    codex_test_support::{
        codex_app, codex_request, response_json, send_router, start_codex_provider,
        wait_terminal_audit, CodexAppOptions, CodexProviderResponse, GATEWAY_KEY, NATIVE_MODEL,
        RESPONSES_PATH,
    },
    llm_proxy_test_support::{captured_logs, install_global_log_capture},
};

const POOL_KEY: &str = "protocol-security-pool-key";
const PROTOCOL_SENTINEL: &str = "protocol-header-value-sentinel-9f2a";
const FORBIDDEN_SENTINEL: &str = "forbidden-header-value-sentinel-4c7b";
const INVALID_SENTINEL: &str = "invalid-header-value-sentinel-6d1e";

fn native_success(id: &str) -> Value {
    json!({
        "id": id,
        "object": "response",
        "status": "completed",
        "output": [{
            "id": "msg_sec_protocol",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "ok"}]
        }]
    })
}

fn base_headers(request_id: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert("x-pokrov-api-key", HeaderValue::from_static(GATEWAY_KEY));
    headers.insert("x-request-id", HeaderValue::from_static(request_id));
    headers
}

#[tokio::test]
async fn codex_native_protocol_headers_never_log_values() {
    let logs = install_global_log_capture();
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![CodexProviderResponse::Json {
        status: 200,
        body: native_success("resp-security-protocol"),
    }])
    .await;
    let mut options = CodexAppOptions::new(&provider.base_url, metrics);
    options.provider_auth_mode = Some(UpstreamAuthMode::Static);
    options.provider_api_key = Some(POOL_KEY.to_string());
    let app = codex_app(options).await;

    let mut valid = base_headers("req-sec-protocol-valid");
    valid.insert("x-upstream-api-key", HeaderValue::from_static(FORBIDDEN_SENTINEL));
    valid.insert("session_id", HeaderValue::from_static(PROTOCOL_SENTINEL));
    let request = codex_request(
        RESPONSES_PATH,
        valid,
        json!({"model": NATIVE_MODEL, "stream": false, "input": "hello"}),
    );
    let response = send_router(&app, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response_json(response).await,
        native_success("resp-security-protocol")
    );
    let audit = wait_terminal_audit(&logs, "req-sec-protocol-valid").await;
    let diagnostics = captured_logs(&logs);
    for sentinel in [PROTOCOL_SENTINEL, FORBIDDEN_SENTINEL] {
        assert!(!diagnostics.contains(sentinel), "logs leaked {sentinel}");
        assert!(!audit.to_string().contains(sentinel), "audit leaked {sentinel}");
    }
    let fields = audit["fields"].as_object().expect("audit fields");
    for key in fields.keys() {
        assert!(
            !key.contains("header") && !key.contains("protocol"),
            "unexpected audit field {key}"
        );
    }
    let captured = provider.captured_requests().await;
    assert_eq!(captured[0].values("session_id"), vec![PROTOCOL_SENTINEL]);
    assert!(!captured[0].contains_value(FORBIDDEN_SENTINEL));

    let mut invalid = base_headers("req-sec-protocol-invalid");
    invalid.insert("user-agent", HeaderValue::from_str(INVALID_SENTINEL).expect("value"));
    invalid.append("user-agent", HeaderValue::from_static("second-invalid-sentinel"));
    let request = codex_request(
        RESPONSES_PATH,
        invalid,
        json!({"model": NATIVE_MODEL, "stream": false, "input": "hello"}),
    );
    let response = send_router(&app, request).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response_json(response).await;
    assert_eq!(body["error"]["code"], "invalid_request");
    assert_eq!(body["request_id"], "req-sec-protocol-invalid");
    assert!(!body.to_string().contains(INVALID_SENTINEL));
    let audit = wait_terminal_audit(&logs, "req-sec-protocol-invalid").await;
    assert_eq!(audit["fields"]["block_reason"], "invalid_request");
    let diagnostics = captured_logs(&logs);
    assert!(!diagnostics.contains(INVALID_SENTINEL));
    assert!(!audit.to_string().contains(INVALID_SENTINEL));
    assert_eq!(provider.request_count(), 1, "invalid header must not dispatch");
    provider.shutdown().await;
}
