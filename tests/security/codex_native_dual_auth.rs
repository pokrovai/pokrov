use std::{collections::BTreeMap, sync::Arc};

use axum::{
    http::{header, HeaderMap, HeaderValue, Request, StatusCode},
    Router,
};
use pokrov_api::app::ResolvedApiKeyBinding;
use pokrov_config::model::LlmConfig;
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};

use crate::{
    codex_test_support::{
        audit_records, codex_app_with_config, codex_request, response_json, send_router,
        start_codex_provider, wait_terminal_audit, CodexAppOptions, CodexProviderResponse,
        RESPONSES_PATH,
    },
    llm_proxy_test_support::{captured_logs, install_global_log_capture},
};

const STATIC_PROVIDER: &str = "audit-static";
const PASSTHROUGH_PROVIDER: &str = "audit-passthrough";
const STATIC_KEY: &str = "dual-audit-static-key-sentinel-4c2d";
const STATIC_HEADER: &str = "dual-audit-static-header-sentinel-7e3f";
const PASSTHROUGH_HEADER: &str = "dual-audit-passthrough-header-sentinel-5b4c";
const GATEWAY_KEY: &str = "dual-audit-gateway-sentinel-9a1b";
const CLIENT_OAUTH: &str = "dual-audit-oauth-sentinel-6d8f";
const CLIENT_ACCOUNT: &str = "dual-audit-account-sentinel-8c3e";
const IGNORED_OAUTH: &str = "dual-audit-ignored-oauth-sentinel-2f7a";
const INBOUND_CORPORATE: &str = "dual-audit-inbound-corporate-sentinel-3e5b";
const PAYLOAD_SENTINEL: &str = "dual-audit-payload-sentinel-1a9d";
const REDACTED_TOKEN: &str = "[REDACTED]";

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

fn dual_audit_config(static_base: &str, passthrough_base: &str) -> LlmConfig {
    serde_json::from_value(json!({
        "providers": [
            provider(static_base, STATIC_PROVIDER, "static", "env:AUDIT_STATIC_KEY"),
            provider(passthrough_base, PASSTHROUGH_PROVIDER, "passthrough", "")
        ],
        "routes": [
            {"model": "dual-model", "provider_id": STATIC_PROVIDER,
             "output_sanitization": false, "enabled": true},
            {"model": "dual-model", "provider_id": PASSTHROUGH_PROVIDER,
             "output_sanitization": false, "enabled": true}
        ],
        "defaults": {
            "profile_id": "strict",
            "output_sanitization": false,
            "stream_sanitization_max_buffer_bytes": 1_048_576
        }
    }))
    .expect("dual audit config deserializes")
}

fn resolved_headers() -> BTreeMap<String, BTreeMap<String, String>> {
    BTreeMap::from([
        (
            STATIC_PROVIDER.to_string(),
            BTreeMap::from([("X-Dual-Provider-Header".to_string(), STATIC_HEADER.to_string())]),
        ),
        (
            PASSTHROUGH_PROVIDER.to_string(),
            BTreeMap::from([("X-Dual-Provider-Header".to_string(), PASSTHROUGH_HEADER.to_string())]),
        ),
    ])
}

fn marker_response(id: &str, text: &str) -> Value {
    json!({
        "id": id,
        "object": "response",
        "status": "completed",
        "output": [{
            "id": "msg_dual_audit",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": text}]
        }]
    })
}

fn request_with(request_id: &str, body: Value, headers: HeaderMap) -> Request<axum::body::Body> {
    let mut headers = headers;
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert("x-pokrov-api-key", HeaderValue::from_static(GATEWAY_KEY));
    headers.insert("x-request-id", HeaderValue::from_str(request_id).expect("request id"));
    codex_request(RESPONSES_PATH, headers, body)
}

fn native_payload() -> Value {
    json!({"model": "dual-model", "stream": false,
           "input": format!("dual credential audit {PAYLOAD_SENTINEL}")})
}

fn header_bearer(mut headers: HeaderMap, token: &str) -> HeaderMap {
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).expect("authorization"),
    );
    headers
}

fn header_account(mut headers: HeaderMap, account: &str) -> HeaderMap {
    headers.insert(
        "chatgpt-account-id",
        HeaderValue::from_str(account).expect("account"),
    );
    headers
}

fn header_inbound_corporate(mut headers: HeaderMap) -> HeaderMap {
    headers.insert(
        "x-dual-provider-header",
        HeaderValue::from_static(INBOUND_CORPORATE),
    );
    headers
}

async fn send_json(app: &Router, request: Request<axum::body::Body>) -> (StatusCode, Value) {
    let response = send_router(app, request).await;
    let status = response.status();
    (status, response_json(response).await)
}

#[tokio::test]
async fn codex_native_dual_single_terminal_audit_and_no_secret_leak() {
    let logs = install_global_log_capture();
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let static_provider = start_codex_provider(vec![CodexProviderResponse::Json {
        status: 200,
        body: marker_response(
            "resp-dual-audit-static",
            &format!(
                "static selected {STATIC_KEY} {STATIC_HEADER} \
                 unselected {PASSTHROUGH_HEADER} ignored {IGNORED_OAUTH}"
            ),
        ),
    }])
    .await;
    let passthrough_provider = start_codex_provider(vec![CodexProviderResponse::Json {
        status: 200,
        body: marker_response(
            "resp-dual-audit-passthrough",
            &format!(
                "passthrough selected {CLIENT_OAUTH} {CLIENT_ACCOUNT} {PASSTHROUGH_HEADER} \
                 unselected {STATIC_KEY} {STATIC_HEADER}"
            ),
        ),
    }])
    .await;
    let mut options = CodexAppOptions::new(&static_provider.base_url, metrics);
    options.gateway_keys = vec![ResolvedApiKeyBinding {
        key: GATEWAY_KEY.to_string(),
        profile: "strict".to_string(),
    }];
    let app = codex_app_with_config(
        options,
        dual_audit_config(&static_provider.base_url, &passthrough_provider.base_url),
        BTreeMap::from([(STATIC_PROVIDER.to_string(), STATIC_KEY.to_string())]),
        resolved_headers(),
    )
    .await;

    let static_headers = header_inbound_corporate(header_bearer(
        HeaderMap::new(),
        IGNORED_OAUTH,
    ));
    let (status, body) = send_json(
        &app,
        request_with("req-dual-audit-static", native_payload(), static_headers),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = body.to_string();
    assert!(!text.contains(STATIC_KEY) && !text.contains(STATIC_HEADER),
        "selected static credentials must be scrubbed: {text}");
    assert!(text.contains(REDACTED_TOKEN), "expected redaction marker: {text}");
    assert!(text.contains(PASSTHROUGH_HEADER),
        "unselected slot header must not be scrubber-registered: {text}");
    assert!(text.contains(IGNORED_OAUTH),
        "ignored client OAuth header must not be scrubber-registered: {text}");
    assert!(!text.contains(GATEWAY_KEY));
    let audit = wait_terminal_audit(&logs, "req-dual-audit-static").await;
    assert_eq!(audit["fields"]["auth_mode"], "static");
    assert_eq!(audit["fields"]["credential_origin"], "Config");
    assert_eq!(audit["fields"]["terminal_outcome"], "complete");
    assert_eq!(audit["fields"]["provider_id"], "Some(\"audit-static\")");
    let captured = static_provider.captured_requests().await;
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].values("authorization"), vec![format!("Bearer {STATIC_KEY}").as_str()]);
    assert_eq!(captured[0].values("x-dual-provider-header"), vec![STATIC_HEADER]);
    assert!(captured[0].values("chatgpt-account-id").is_empty());
    assert!(!captured[0].contains_value(IGNORED_OAUTH));
    assert!(!captured[0].contains_value(INBOUND_CORPORATE));

    let passthrough_headers = header_inbound_corporate(header_account(
        header_bearer(HeaderMap::new(), CLIENT_OAUTH),
        CLIENT_ACCOUNT,
    ));
    let (status, body) = send_json(
        &app,
        request_with(
            "req-dual-audit-passthrough",
            native_payload(),
            passthrough_headers,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = body.to_string();
    assert!(!text.contains(CLIENT_OAUTH)
            && !text.contains(CLIENT_ACCOUNT)
            && !text.contains(PASSTHROUGH_HEADER),
        "selected passthrough credentials must be scrubbed: {text}");
    assert!(text.contains(STATIC_KEY) && text.contains(STATIC_HEADER),
        "unselected static slot credentials must not be scrubber-registered: {text}");
    assert!(!text.contains(GATEWAY_KEY));
    let audit = wait_terminal_audit(&logs, "req-dual-audit-passthrough").await;
    assert_eq!(audit["fields"]["auth_mode"], "passthrough");
    assert_eq!(audit["fields"]["credential_origin"], "Request");
    assert_eq!(audit["fields"]["terminal_outcome"], "complete");
    assert_eq!(audit["fields"]["provider_id"], "Some(\"audit-passthrough\")");
    let captured = passthrough_provider.captured_requests().await;
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].values("authorization"), vec![format!("Bearer {CLIENT_OAUTH}").as_str()]);
    assert_eq!(captured[0].values("chatgpt-account-id"), vec![CLIENT_ACCOUNT]);
    assert_eq!(captured[0].values("x-dual-provider-header"), vec![PASSTHROUGH_HEADER]);
    assert!(!captured[0].contains_value(STATIC_KEY));
    assert!(!captured[0].contains_value(STATIC_HEADER));

    let rejected_headers = header_account(HeaderMap::new(), CLIENT_ACCOUNT);
    let (status, body) = send_json(
        &app,
        request_with(
            "req-dual-audit-rejected",
            native_payload(),
            rejected_headers,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "upstream_credential_missing");
    assert_eq!(static_provider.request_count(), 1);
    assert_eq!(passthrough_provider.request_count(), 1);
    let rejected_audit = wait_terminal_audit(&logs, "req-dual-audit-rejected").await;
    assert_eq!(rejected_audit["fields"]["auth_mode"], "passthrough");
    assert_eq!(rejected_audit["fields"]["credential_origin"], "Request");
    assert_eq!(rejected_audit["fields"]["terminal_outcome"], "rejected");
    assert_eq!(rejected_audit["fields"]["block_reason"], "upstream_credential_missing");

    let diagnostics = captured_logs(&logs);
    for request_id in [
        "req-dual-audit-static",
        "req-dual-audit-passthrough",
        "req-dual-audit-rejected",
    ] {
        let records = audit_records(&diagnostics, request_id);
        assert_eq!(records.len(), 1, "one terminal audit for {request_id}: {records:?}");
        assert!(records[0]["fields"]["terminal_outcome"].as_str().is_some(),
            "missing terminal outcome for {request_id}");
    }
    for sentinel in [
        GATEWAY_KEY,
        STATIC_KEY,
        STATIC_HEADER,
        PASSTHROUGH_HEADER,
        CLIENT_OAUTH,
        CLIENT_ACCOUNT,
        IGNORED_OAUTH,
        INBOUND_CORPORATE,
        PAYLOAD_SENTINEL,
    ] {
        assert!(!diagnostics.contains(sentinel),
            "diagnostic capture leaked sentinel {sentinel}");
    }
    static_provider.shutdown().await;
    passthrough_provider.shutdown().await;
}
