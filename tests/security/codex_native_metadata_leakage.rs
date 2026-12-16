use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    body::Body,
    http::{HeaderValue, Request, StatusCode},
};
use futures_util::StreamExt;
use pokrov_api::app::{
    build_router, AppState, AuthState, LlmProxyState, McpProxyState, RateLimitState,
    ResolvedApiKeyBinding, RuntimeStateReader, RuntimeStateView, SanitizationState,
};
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};
use tokio::time::timeout;

use crate::{
    codex_test_support::{
        audit_records, codex_app, codex_headers, codex_request, response_json, send_router,
        sse_created, start_codex_provider, wait_for_stream_drop, wait_terminal_audit,
        CodexAppOptions, CodexProviderResponse, BLOCKED_MARKER, COMPACT_PATH, CORPORATE_HEADER,
        NATIVE_MODEL, RESPONSES_PATH,
    },
    llm_proxy_test_support::{captured_logs, install_global_log_capture},
};

struct Sentinels {
    gateway_key: String,
    oauth: String,
    account: String,
    corporate_key: String,
    input_text: String,
    tool_arguments: String,
    upstream_output: String,
    unmatched_model: String,
    response_header: String,
    error_message: String,
    forwarded_message: String,
}

impl Sentinels {
    fn new(stamp: u128) -> Self {
        Self {
            gateway_key: format!("gateway-key-sentinel-{stamp}"),
            oauth: format!("oauth-token-sentinel-{stamp}"),
            account: format!("account-id-sentinel-{stamp}"),
            corporate_key: format!("corporate-key-sentinel-{stamp}"),
            input_text: format!("input-text-sentinel-{stamp}"),
            tool_arguments: format!("tool-arguments-sentinel-{stamp}"),
            upstream_output: format!("upstream-output-sentinel-{stamp}"),
            unmatched_model: format!("unmatched-model-sentinel-{stamp}"),
            response_header: format!("response-header-sentinel-{stamp}"),
            error_message: format!("provider-error-sentinel-{stamp}"),
            forwarded_message: "zqxjwvkn".to_string(),
        }
    }

    fn all(&self) -> Vec<&str> {
        vec![
            &self.gateway_key,
            &self.oauth,
            &self.account,
            &self.corporate_key,
            &self.input_text,
            &self.tool_arguments,
            &self.upstream_output,
            &self.unmatched_model,
            &self.response_header,
            &self.error_message,
            &self.forwarded_message,
            BLOCKED_MARKER,
        ]
    }
}

fn native_request(sentinels: &Sentinels, request_id: &str, body: Value) -> Request<Body> {
    let mut headers = codex_headers(&sentinels.gateway_key, &sentinels.oauth, &sentinels.account);
    headers.insert(
        "x-request-id",
        HeaderValue::from_str(request_id).expect("request id"),
    );
    headers.insert("session_id", HeaderValue::from_str(&sentinels.response_header).expect("sid"));
    headers.insert(
        CORPORATE_HEADER,
        HeaderValue::from_static("client-corporate-key-must-be-ignored"),
    );
    codex_request(RESPONSES_PATH, headers, body)
}

fn assert_audit(
    audit: &Value,
    request_id: &str,
    final_action: &str,
    outcome: &str,
    upstream_status: &str,
    rule_hits: u64,
) {
    let fields = &audit["fields"];
    assert_eq!(fields["action"], "audit", "{request_id}");
    assert_eq!(fields["request_id"], request_id);
    assert_eq!(fields["endpoint"], RESPONSES_PATH);
    assert_eq!(fields["profile_id"], "strict");
    assert_eq!(fields["final_action"], final_action, "{request_id}");
    assert_eq!(fields["terminal_outcome"], outcome, "{request_id}");
    assert_eq!(fields["auth_mode"], "passthrough");
    assert_eq!(fields["credential_origin"], "Request");
    assert_eq!(fields["upstream_status"], upstream_status, "{request_id}");
    assert_eq!(fields["rule_hits_total"].as_u64(), Some(rule_hits), "{request_id}");
    assert_eq!(fields["tokenized_spans_total"].as_u64(), Some(0), "{request_id}");
    assert_eq!(fields["rehydrated_tokens_total"].as_u64(), Some(0), "{request_id}");
    assert_eq!(fields["unrestored_tokens_total"].as_u64(), Some(0), "{request_id}");
}

fn success_response(sentinels: &Sentinels) -> Value {
    let arguments = serde_json::to_string(&json!({
        "tool_argument": sentinels.tool_arguments,
        "escaped": "quote\"value"
    }))
    .expect("arguments serialize");
    json!({
        "id": "resp_metadata_success",
        "object": "response",
        "status": "completed",
        "output": [
            {
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "content": [{
                    "type": "output_text",
                    "text": format!("upstream output {}", sentinels.upstream_output)
                }]
            },
            {
                "id": "fc_1",
                "type": "function_call",
                "call_id": "call_metadata",
                "name": "lookup",
                "arguments": arguments
            }
        ]
    })
}

#[tokio::test]
async fn codex_native_metadata_leakage_all_terminal_paths() {
    let logs = install_global_log_capture();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_nanos();
    let sentinels = Sentinels::new(stamp);
    let metrics = Arc::new(RuntimeMetricsRegistry::default());

    let success_arguments = serde_json::to_string(&json!({
        "request_tool_argument": sentinels.tool_arguments
    }))
    .expect("request arguments serialize");
    let success_body = json!({
        "model": NATIVE_MODEL,
        "stream": false,
        "instructions": format!("instructions {}", sentinels.input_text),
        "input": [
            {
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": format!("request text {}", sentinels.input_text)
                }]
            },
            {
                "type": "function_call",
                "id": "fc_history",
                "call_id": "call_history",
                "name": "lookup",
                "arguments": success_arguments
            },
            {
                "type": "function_call_output",
                "call_id": "call_history",
                "output": "previous tool result"
            }
        ]
    });
    let provider = start_codex_provider(vec![
        CodexProviderResponse::JsonWithHeaders {
            status: 200,
            headers: vec![(
                "x-provider-response-header".to_string(),
                sentinels.response_header.clone(),
            )],
            body: success_response(&sentinels),
        },
        CodexProviderResponse::JsonWithHeaders {
            status: 500,
            headers: vec![(
                "x-provider-response-header".to_string(),
                sentinels.response_header.clone(),
            )],
            body: json!({"error": {"message": sentinels.error_message}}),
        },
        CodexProviderResponse::GatedSse {
            head: sse_created(1, "resp_metadata_cancel"),
            tail: String::new(),
        },
        CodexProviderResponse::JsonWithHeaders {
            status: 429,
            headers: vec![
                ("x-codex-plan-type".to_string(), "plus".to_string()),
                ("x-codex-primary-reset-after-seconds".to_string(), "5470".to_string()),
                ("x-codex-turn-state".to_string(), sentinels.response_header.clone()),
            ],
            body: json!({
                "error": {
                    "type": "usage_limit_reached",
                    "message": format!(
                        "The usage limit {} has been reached", sentinels.forwarded_message
                    ),
                    "plan_type": "plus",
                    "resets_at": 1797429612,
                    "detail": format!("secret sk-live-42 {}", sentinels.error_message)
                }
            }),
        },
    ])
    .await;
    let mut options = CodexAppOptions::new(&provider.base_url, metrics);
    options.gateway_keys = vec![ResolvedApiKeyBinding {
        key: sentinels.gateway_key.clone(),
        profile: "strict".to_string(),
    }];
    options.corporate_secret = sentinels.corporate_key.clone();
    let app = codex_app(options).await;

    let response = send_router(
        &app,
        native_request(&sentinels, "req-meta-success", success_body),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .values()
            .filter_map(|value| value.to_str().ok())
            .all(|value| !value.contains(&sentinels.response_header)),
        "upstream response header leaked to client"
    );
    let body = response_json(response).await;
    assert_eq!(body["id"], "resp_metadata_success");
    assert!(body.to_string().contains(&sentinels.upstream_output));
    let audit = wait_terminal_audit(&logs, "req-meta-success").await;
    assert_audit(&audit, "req-meta-success", "Allow", "complete", "Some(200)", 0);
    assert_eq!(provider.request_count(), 1);
    let captured = provider.captured_requests().await;
    assert_eq!(captured[0].json_body()["instructions"], format!("instructions {}", sentinels.input_text));
    assert_eq!(captured[0].values("x-upstream-api-key"), vec![sentinels.corporate_key.as_str()]);
    assert_eq!(captured[0].values("authorization"), vec![format!("Bearer {}", sentinels.oauth).as_str()]);
    assert_eq!(captured[0].values("chatgpt-account-id"), vec![sentinels.account.as_str()]);

    let rejected_status = send_router(
        &app,
        native_request(
            &sentinels,
            "req-meta-rejected",
            json!({"model": sentinels.unmatched_model, "stream": false, "input": "hello"}),
        ),
    )
    .await;
    assert_eq!(rejected_status.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let rejected_body = response_json(rejected_status).await;
    assert_eq!(rejected_body["error"]["code"], "model_not_routed");
    assert!(!rejected_body.to_string().contains(&sentinels.unmatched_model));
    let audit = wait_terminal_audit(&logs, "req-meta-rejected").await;
    assert_audit(&audit, "req-meta-rejected", "Allow", "rejected", "None", 0);
    assert_eq!(audit["fields"]["block_reason"], "model_not_routed");
    assert_eq!(audit["fields"]["blocked"], false);
    assert_eq!(provider.request_count(), 1);

    let blocked_status = send_router(
        &app,
        native_request(
            &sentinels,
            "req-meta-blocked",
            json!({
                "model": NATIVE_MODEL,
                "stream": false,
                "input": format!("{} {BLOCKED_MARKER}", sentinels.input_text)
            }),
        ),
    )
    .await;
    assert_eq!(blocked_status.status(), StatusCode::FORBIDDEN);
    let blocked_body = response_json(blocked_status).await;
    assert_eq!(blocked_body["error"]["code"], "policy_blocked");
    assert!(!blocked_body.to_string().contains(BLOCKED_MARKER));
    assert!(!blocked_body.to_string().contains(&sentinels.input_text));
    let audit = wait_terminal_audit(&logs, "req-meta-blocked").await;
    assert_audit(&audit, "req-meta-blocked", "Block", "input_blocked", "None", 1);
    assert_eq!(audit["fields"]["block_reason"], "input_policy_blocked");
    assert_eq!(audit["fields"]["blocked"], true);
    assert_eq!(provider.request_count(), 1);

    let failed_status = send_router(
        &app,
        native_request(
            &sentinels,
            "req-meta-failed",
            json!({
                "model": NATIVE_MODEL,
                "stream": false,
                "input": format!("{} failed", sentinels.input_text)
            }),
        ),
    )
    .await;
    assert_eq!(failed_status.status(), StatusCode::BAD_GATEWAY);
    assert!(
        failed_status
            .headers()
            .values()
            .filter_map(|value| value.to_str().ok())
            .all(|value| !value.contains(&sentinels.response_header)),
        "failed upstream response header leaked to client"
    );
    let failed_body = response_json(failed_status).await;
    assert_eq!(failed_body["error"]["code"], "upstream_error");
    assert_eq!(failed_body["error"]["message"], "upstream request failed");
    assert!(!failed_body.to_string().contains(&sentinels.error_message));
    assert!(!failed_body.to_string().contains(&sentinels.response_header));
    let audit = wait_terminal_audit(&logs, "req-meta-failed").await;
    assert_audit(&audit, "req-meta-failed", "Allow", "upstream_rejected", "Some(500)", 0);
    assert_eq!(audit["fields"]["blocked"], false);
    assert_eq!(provider.request_count(), 2);

    let response = send_router(
        &app,
        native_request(
            &sentinels,
            "req-meta-cancel",
            json!({
                "model": NATIVE_MODEL,
                "stream": true,
                "input": format!("{} cancel", sentinels.input_text)
            }),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body_stream = response.into_body().into_data_stream();
    let first = timeout(Duration::from_secs(2), body_stream.next())
        .await
        .expect("first event arrives")
        .expect("first chunk")
        .expect("first chunk succeeds");
    assert!(
        String::from_utf8(first.to_vec())
            .expect("utf-8")
            .contains("response.created")
    );
    drop(body_stream);
    wait_for_stream_drop(&provider).await;
    let audit = wait_terminal_audit(&logs, "req-meta-cancel").await;
    assert_audit(&audit, "req-meta-cancel", "Allow", "client_dropped", "Some(200)", 0);
    assert_eq!(audit["fields"]["stream"], true);
    assert_eq!(audit["fields"]["blocked"], false);
    assert_eq!(provider.request_count(), 3);

    let upstream_429 = send_router(
        &app,
        native_request(
            &sentinels,
            "req-meta-upstream-429",
            json!({"model": NATIVE_MODEL, "stream": false, "input": "429 metadata"}),
        ),
    )
    .await;
    assert_eq!(upstream_429.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        upstream_429.headers().get("x-codex-plan-type").and_then(|v| v.to_str().ok()),
        Some("plus")
    );
    assert_eq!(
        upstream_429
            .headers()
            .get("x-codex-primary-reset-after-seconds")
            .and_then(|v| v.to_str().ok()),
        Some("5470")
    );
    assert!(
        upstream_429
            .headers()
            .values()
            .filter_map(|value| value.to_str().ok())
            .all(|value| !value.contains(&sentinels.response_header)),
        "excluded quota header leaked to client"
    );
    let body = response_json(upstream_429).await;
    assert_eq!(body["error"]["type"], "usage_limit_reached");
    assert_eq!(body["error"]["code"], "upstream_error");
    let expected = format!("The usage limit {} has been reached", sentinels.forwarded_message);
    assert_eq!(body["error"]["message"], expected);
    assert!(body.to_string().contains(&sentinels.forwarded_message));
    assert!(!body.to_string().contains(&sentinels.error_message));
    assert!(!body.to_string().contains(&sentinels.oauth));
    assert!(!body.to_string().contains("sk-live-42"));
    let audit = wait_terminal_audit(&logs, "req-meta-upstream-429").await;
    assert_audit(&audit, "req-meta-upstream-429", "Allow", "upstream_rejected", "Some(429)", 0);
    assert_eq!(audit["fields"]["upstream_error_type"], "usage_limit_reached");
    assert!(!audit.to_string().contains(&sentinels.forwarded_message));
    assert_eq!(audit["fields"]["blocked"], false);
    assert_eq!(provider.request_count(), 4);

    let diagnostics = captured_logs(&logs);
    let status_lines: Vec<&str> = diagnostics
        .lines()
        .filter(|line| {
            line.contains("req-meta-upstream-429") && line.contains("upstream_status_error")
        })
        .collect();
    assert_eq!(status_lines.len(), 1, "one status log expected: {diagnostics}");
    assert!(status_lines[0].contains("upstream_error_type"));
    assert!(status_lines[0].contains("usage_limit_reached"));
    assert!(!status_lines[0].contains(&sentinels.forwarded_message));
    assert!(!diagnostics.contains("sk-live-42"));
    for sentinel in sentinels.all() {
        assert!(
            !diagnostics.contains(sentinel),
            "diagnostic capture leaked sentinel {sentinel}: {diagnostics}"
        );
    }
    for request_id in [
        "req-meta-success",
        "req-meta-rejected",
        "req-meta-blocked",
        "req-meta-failed",
        "req-meta-cancel",
        "req-meta-upstream-429",
    ] {
        let records = audit_records(&diagnostics, request_id);
        assert_eq!(records.len(), 1, "one terminal audit for {request_id}: {records:?}");
        assert_eq!(records[0]["fields"]["terminal_outcome"].as_str().is_some(), true);
    }
    provider.shutdown().await;
}

struct DrainingLifecycle;

impl RuntimeStateReader for DrainingLifecycle {
    fn state(&self) -> RuntimeStateView {
        RuntimeStateView::Draining
    }

    fn config_loaded(&self) -> bool {
        true
    }

    fn llm_routes_loaded(&self) -> bool {
        true
    }

    fn mcp_routes_loaded(&self) -> bool {
        true
    }

    fn active_requests(&self) -> usize {
        0
    }

    fn on_request_started(&self) {}

    fn on_request_finished(&self) {}
}

#[tokio::test]
async fn codex_native_draining_rejection_records_terminal_audit() {
    let logs = install_global_log_capture();
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let state = AppState {
        lifecycle: Arc::new(DrainingLifecycle),
        metrics: metrics.clone(),
        metrics_registry: metrics,
        sanitization: SanitizationState {
            enabled: true,
            evaluator: None,
            api_key_bindings: Arc::new(vec![ResolvedApiKeyBinding {
                key: "drain-gateway-key".to_string(),
                profile: "strict".to_string(),
            }]),
        },
        rate_limit: RateLimitState::default(),
        llm: LlmProxyState::default(),
        mcp: McpProxyState::default(),
        auth: AuthState::default(),
    };
    let app = build_router(state);

    for (path, request_id) in [
        (RESPONSES_PATH, "req-meta-drain-responses"),
        (COMPACT_PATH, "req-meta-drain-compact"),
    ] {
        let mut request = Request::builder()
            .method("POST")
            .uri(path)
            .body(Body::from("{}"))
            .expect("drain request");
        let headers = request.headers_mut();
        headers.insert(
            "x-request-id",
            HeaderValue::from_str(request_id).expect("request id"),
        );
        headers.insert(
            "x-pokrov-api-key",
            HeaderValue::from_static("drain-gateway-key"),
        );
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer oauth-drain"),
        );
        headers.insert(
            "chatgpt-account-id",
            HeaderValue::from_static("acct-drain"),
        );

        let response = send_router(&app, request).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let audit = wait_terminal_audit(&logs, request_id).await;
        let fields = &audit["fields"];
        assert_eq!(fields["request_id"], request_id);
        assert_eq!(fields["endpoint"], path);
        assert_eq!(fields["profile_id"], "strict");
        assert_eq!(fields["terminal_outcome"], "rejected");
        assert_eq!(fields["block_reason"], "runtime_not_ready");
        assert_eq!(fields["blocked"], false);
        assert_eq!(fields["auth_mode"], "passthrough");
        assert_eq!(fields["credential_origin"], "Request");
        assert_eq!(fields["stream"], false);
        assert_eq!(fields["estimated_token_units"], 0);
    }

    let diagnostics = captured_logs(&logs);
    assert!(!diagnostics.contains("drain-gateway-key"));
    assert!(!diagnostics.contains("oauth-drain"));
    assert!(!diagnostics.contains("acct-drain"));
}
