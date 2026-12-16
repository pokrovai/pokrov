//! Native Codex profile selection tests.
//!
//! Native requests resolve their sanitization profile only from server-side
//! configuration. A client-supplied `metadata.profile` hint is preserved in
//! the forwarded payload and never influences policy selection.

use std::sync::Arc;

use axum::http::{HeaderMap, HeaderValue, StatusCode};
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};

use crate::{
    codex_test_support::{
        codex_app, codex_headers, codex_request, response_json, send_router, start_codex_provider,
        wait_terminal_audit, CodexAppOptions, CodexProviderResponse, BLOCKED_MARKER, GATEWAY_KEY,
        NATIVE_MODEL, RESPONSES_PATH,
    },
    llm_proxy_test_support::install_global_log_capture,
};

const COMPACT_PATH: &str = "/backend-api/codex/responses/compact";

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

fn native_headers(request_id: &str) -> HeaderMap {
    let mut headers = codex_headers(GATEWAY_KEY, "oauth-profile", "acct-profile");
    headers.insert(
        "x-request-id",
        HeaderValue::from_str(request_id).expect("request id"),
    );
    headers
}

#[tokio::test]
async fn codex_native_ignores_metadata_profile_hint_and_preserves_metadata() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![CodexProviderResponse::Json {
        status: 200,
        body: native_success("resp-profile-ignored"),
    }])
    .await;
    let app = codex_app(CodexAppOptions::new(&provider.base_url, metrics)).await;
    let logs = install_global_log_capture();

    let metadata = json!({"profile": "minimal", "trace_id": "trace-profile-hint"});
    let response = send_router(
        &app,
        codex_request(
            RESPONSES_PATH,
            native_headers("req-codex-profile-hint-ignored"),
            json!({
                "model": NATIVE_MODEL,
                "stream": false,
                "input": "hello",
                "metadata": metadata.clone()
            }),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_json(response).await["id"], "resp-profile-ignored");

    let captured = provider.captured_requests().await;
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].json_body()["metadata"], metadata);

    let audit = wait_terminal_audit(&logs, "req-codex-profile-hint-ignored").await;
    assert_eq!(audit["fields"]["profile_id"], "strict");
    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_evaluates_server_profile_when_hint_names_weaker_profile() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![CodexProviderResponse::Json {
        status: 200,
        body: native_success("unexpected-weak-profile-dispatch"),
    }])
    .await;
    let app = codex_app(CodexAppOptions::new(&provider.base_url, metrics)).await;

    for (index, path) in [RESPONSES_PATH, COMPACT_PATH].into_iter().enumerate() {
        let request_id = format!("req-codex-weak-profile-hint-{index}");
        let response = send_router(
            &app,
            codex_request(
                path,
                native_headers(&request_id),
                json!({
                    "model": NATIVE_MODEL,
                    "stream": false,
                    "input": format!("hello {BLOCKED_MARKER} world"),
                    "metadata": {"profile": "minimal"}
                }),
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
        assert_eq!(response_json(response).await["error"]["code"], "policy_blocked");
    }
    assert_eq!(provider.request_count(), 0);
    provider.shutdown().await;
}
