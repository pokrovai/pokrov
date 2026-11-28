//! Zero-accounting evidence for request blocks on guarded and guard-free
//! routes.
//!
//! A local block must fail before guard composition, payload tracing and
//! dispatch: exactly one terminal block audit and one blocked-evaluation
//! increment, with no provider capture, guard event or guard increment. The
//! US1 block tests live in `responses_instruction_policy.rs`; this module owns
//! the US3 accounting extensions that share the same fixtures.

use reqwest::StatusCode;
use serde_json::json;

use crate::instruction_policy_test_support::{
    assert_block_audit, assert_no_trace_or_guard_line, blocked_policy_series, body_json, post,
    runtime_config, runtime_config_with_categories, runtime_config_with_guard_plan,
    start_providers, test_client, RUNTIME_KEY,
};
use crate::llm_proxy_test_support::{
    guard_dispatch_events, install_global_log_capture, metrics_body, prompt_guard_dispatch_counts,
    write_key_file, write_runtime_config,
};

#[tokio::test]
async fn responses_instruction_truncation_reason_wins_over_retained_block() {
    let (json_provider, sse_provider) = start_providers().await;
    let provider_key = write_key_file("truncation-precedence-provider-key");
    let config_path = write_runtime_config(&runtime_config_with_categories(
        &json_provider.base_url,
        &sse_provider.base_url,
        &provider_key.display().to_string(),
        Some(1),
        "block",
        "redact",
    ));
    let logs = install_global_log_capture();

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = test_client();
    let base_url = handle.base_url();

    // One instruction leaf retains a blocking secret hit and discards a
    // qualifying PII match at the shared cap; the audit must report the
    // truncation reason rather than the ordinary block.
    let body = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "instructions": "sk-instruction123 alice@example.com",
        "input": "hello"
    });
    let response = post(&client, &base_url, "/v1/responses", "t020-both-json", &body).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(body_json(response).await["error"]["code"], "policy_blocked");
    assert_eq!(json_provider.request_count(), 0);
    assert_eq!(sse_provider.request_count(), 0);
    assert_block_audit(&logs, "t020-both-json", "detection_hit_limit", 1);
    assert_eq!(blocked_policy_series(&client, &base_url, "/v1/responses").await, 1);

    let mut stream_body = body.clone();
    stream_body["model"] = json!("gpt-4o-mini-stream");
    stream_body["stream"] = json!(true);
    let response = post(&client, &base_url, "/v1/responses", "t020-both-sse", &stream_body).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_block_audit(&logs, "t020-both-sse", "detection_hit_limit", 1);
    assert_eq!(json_provider.request_count(), 0);
    assert_eq!(sse_provider.request_count(), 0);
    assert_eq!(blocked_policy_series(&client, &base_url, "/v1/responses").await, 2);

    handle.shutdown().await.expect("shutdown should succeed");
    json_provider.shutdown().await;
    sse_provider.shutdown().await;
}

/// Blocks on a guarded route must fail before composition: one terminal
/// audit and one blocked-evaluation delta, with no capture, guard event,
/// guard increment or payload trace for either transport.
#[tokio::test]
async fn prompt_guard_blocks_skip_composition_and_dispatch() {
    let (json_provider, sse_provider) = start_providers().await;
    let provider_key = write_key_file("guard-block-provider-key");
    let config_path = write_runtime_config(&runtime_config_with_guard_plan(
        &json_provider.base_url,
        &sse_provider.base_url,
        &provider_key.display().to_string(),
        Some(1),
        "[policy-accounting-guard]",
    ));
    let logs = install_global_log_capture();

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = test_client();
    let base_url = handle.base_url();
    let metrics_before = prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await);

    let responses_json = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "instructions": "sk-instruction123 alice@example.com",
        "input": "hello"
    });
    let mut responses_sse = responses_json.clone();
    responses_sse["model"] = json!("gpt-4o-mini-stream");
    responses_sse["stream"] = json!(true);
    let chat_json = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "messages": [
            {"role": "developer", "content": "sk-instruction123"},
            {"role": "user", "content": "alice@example.com"}
        ]
    });
    let mut chat_sse = chat_json.clone();
    chat_sse["model"] = json!("gpt-4o-mini-stream");
    chat_sse["stream"] = json!(true);

    let cases = [
        ("t058-guard-resp-json", "/v1/responses", responses_json),
        ("t058-guard-resp-sse", "/v1/responses", responses_sse),
        ("t058-guard-chat-json", "/v1/chat/completions", chat_json),
        ("t058-guard-chat-sse", "/v1/chat/completions", chat_sse),
    ];
    for (request_id, endpoint, body) in cases {
        let response = post(&client, &base_url, endpoint, request_id, &body).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{request_id}");
        assert_eq!(body_json(response).await["error"]["code"], "policy_blocked");
        assert_block_audit(&logs, request_id, "detection_hit_limit", 1);
        assert!(
            guard_dispatch_events(&logs, request_id).is_empty(),
            "{request_id} must not record guard dispatch events"
        );
        assert_no_trace_or_guard_line(&logs, request_id);
    }

    assert_eq!(json_provider.request_count(), 0);
    assert_eq!(sse_provider.request_count(), 0);
    assert_eq!(blocked_policy_series(&client, &base_url, "/v1/responses").await, 2);
    assert_eq!(blocked_policy_series(&client, &base_url, "/v1/chat/completions").await, 2);
    let metrics_after = prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await);
    assert_eq!(
        metrics_after, metrics_before,
        "blocked guarded requests must not increment any guard dispatch pair"
    );

    handle.shutdown().await.expect("shutdown should succeed");
    json_provider.shutdown().await;
    sse_provider.shutdown().await;
}

/// An explicitly empty plan is guard-free at dispatch, yet its blocks share
/// the same zero-composition, zero-accounting behavior.
#[tokio::test]
async fn prompt_guard_empty_plan_blocks_keep_zero_accounting() {
    let (json_provider, sse_provider) = start_providers().await;
    let provider_key = write_key_file("empty-guard-block-provider-key");
    let config_path = write_runtime_config(&runtime_config_with_guard_plan(
        &json_provider.base_url,
        &sse_provider.base_url,
        &provider_key.display().to_string(),
        Some(1),
        "[]",
    ));
    let logs = install_global_log_capture();

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = test_client();
    let base_url = handle.base_url();
    let metrics_before = prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await);

    let responses_sse = json!({
        "model": "gpt-4o-mini-stream",
        "stream": true,
        "instructions": "sk-instruction123 alice@example.com",
        "input": "hello"
    });
    let responses_json = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "instructions": "sk-instruction123 alice@example.com",
        "input": "hello"
    });
    let chat_sse = json!({
        "model": "gpt-4o-mini-stream",
        "stream": true,
        "messages": [
            {"role": "developer", "content": "sk-instruction123"},
            {"role": "user", "content": "alice@example.com"}
        ]
    });
    let chat_json = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "messages": [
            {"role": "developer", "content": "sk-instruction123"},
            {"role": "user", "content": "alice@example.com"}
        ]
    });
    let cases = [
        ("t058-empty-plan-resp-json", "/v1/responses", responses_json),
        ("t058-empty-plan-resp-sse", "/v1/responses", responses_sse),
        ("t058-empty-plan-chat-json", "/v1/chat/completions", chat_json),
        ("t058-empty-plan-chat-sse", "/v1/chat/completions", chat_sse),
    ];
    for (request_id, endpoint, body) in cases {
        let response = post(&client, &base_url, endpoint, request_id, &body).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{request_id}");
        assert_block_audit(&logs, request_id, "detection_hit_limit", 1);
        assert!(guard_dispatch_events(&logs, request_id).is_empty());
        assert_no_trace_or_guard_line(&logs, request_id);
    }
    assert_eq!(json_provider.request_count(), 0);
    assert_eq!(sse_provider.request_count(), 0);
    assert_eq!(blocked_policy_series(&client, &base_url, "/v1/responses").await, 2);
    assert_eq!(blocked_policy_series(&client, &base_url, "/v1/chat/completions").await, 2);
    assert_eq!(prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await), metrics_before);

    // A clean request on the same empty-plan route dispatches unchanged and
    // still records no guard accounting.
    let clean = json!({"model": "gpt-4o-mini-stream", "stream": true, "input": "hello"});
    let response = post(&client, &base_url, "/v1/responses", "t058-empty-plan-clean", &clean).await;
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.expect("stream body should drain");
    assert_eq!(sse_provider.request_count(), 1);
    assert!(guard_dispatch_events(&logs, "t058-empty-plan-clean").is_empty());
    assert_eq!(prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await), metrics_before);

    handle.shutdown().await.expect("shutdown should succeed");
    json_provider.shutdown().await;
    sse_provider.shutdown().await;
}

/// Explicit client `developer` without an evaluator is a fail-closed local
/// block; it must not create guard accounting. An effective guard list cannot
/// start without an evaluator by contract, so this guard-off control is the
/// only reachable evaluator-absence configuration.
#[tokio::test]
async fn prompt_guard_evaluator_absence_blocks_keep_zero_accounting() {
    let (json_provider, sse_provider) = start_providers().await;
    let provider_key = write_key_file("guard-no-evaluator-provider-key");
    let config_path = write_runtime_config(&runtime_config(
        &json_provider.base_url,
        &sse_provider.base_url,
        &provider_key.display().to_string(),
        None,
    ));
    let logs = install_global_log_capture();

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = test_client();
    let base_url = handle.base_url();
    let metrics_before = prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await);

    let bodies = [
        (
            "t058-no-eval-chat-json",
            "/v1/chat/completions",
            json!({
                "model": "gpt-4o-mini",
                "stream": false,
                "messages": [{"role": "developer", "content": "hello"}]
            }),
        ),
        (
            "t058-no-eval-chat-sse",
            "/v1/chat/completions",
            json!({
                "model": "gpt-4o-mini-stream",
                "stream": true,
                "messages": [{"role": "developer", "content": "hello"}]
            }),
        ),
        (
            "t058-no-eval-resp-json",
            "/v1/responses",
            json!({
                "model": "gpt-4o-mini",
                "stream": false,
                "input": [{"role": "developer", "content": "hello"}]
            }),
        ),
        (
            "t058-no-eval-resp-sse",
            "/v1/responses",
            json!({
                "model": "gpt-4o-mini-stream",
                "stream": true,
                "input": [{"role": "developer", "content": "hello"}]
            }),
        ),
    ];
    for (request_id, endpoint, body) in bodies {
        let response = post(&client, &base_url, endpoint, request_id, &body).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{request_id}");
        assert_block_audit(&logs, request_id, "input_policy_unavailable", 0);
        assert!(guard_dispatch_events(&logs, request_id).is_empty());
        assert_no_trace_or_guard_line(&logs, request_id);
    }
    assert_eq!(json_provider.request_count(), 0);
    assert_eq!(sse_provider.request_count(), 0);
    assert_eq!(prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await), metrics_before);

    handle.shutdown().await.expect("shutdown should succeed");
    json_provider.shutdown().await;
    sse_provider.shutdown().await;
}

/// Route, model and credential failures happen before an attempt, so an
/// active plan records no guard event or increment for them.
#[tokio::test]
async fn prompt_guard_pre_dispatch_failures_keep_zero_accounting() {
    let (json_provider, sse_provider) = start_providers().await;
    let provider_key = write_key_file("guard-pre-dispatch-provider-key");
    let config_path = write_runtime_config(&runtime_config_with_guard_plan(
        &json_provider.base_url,
        &sse_provider.base_url,
        &provider_key.display().to_string(),
        Some(4096),
        "[policy-accounting-guard]",
    ));
    let logs = install_global_log_capture();

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = test_client();
    let base_url = handle.base_url();
    let metrics_before = prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await);

    let unknown_model = json!({
        "model": "missing-model",
        "stream": false,
        "messages": [{"role": "user", "content": "hello"}]
    });
    let response =
        post(&client, &base_url, "/v1/chat/completions", "t058-model-failure", &unknown_model)
            .await;
    assert!(!response.status().is_success(), "unknown model must fail");
    let _ = body_json(response).await;
    assert!(guard_dispatch_events(&logs, "t058-model-failure").is_empty());
    assert_no_trace_or_guard_line(&logs, "t058-model-failure");
    assert_eq!(json_provider.request_count(), 0);
    assert_eq!(sse_provider.request_count(), 0);
    assert_eq!(prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await), metrics_before);
    handle.shutdown().await.expect("shutdown should succeed");

    // Passthrough mode with no request credential fails after plan resolution
    // but before composition or dispatch.
    let guarded_config = runtime_config_with_guard_plan(
        &json_provider.base_url,
        &sse_provider.base_url,
        &provider_key.display().to_string(),
        Some(4096),
        "[policy-accounting-guard]",
    );
    let passthrough_config = guarded_config.replacen(
        "\nsanitization:",
        "\nauth:\n  upstream_auth_mode: passthrough\nsanitization:",
        1,
    );
    let config_path = write_runtime_config(&passthrough_config);
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("passthrough runtime should start");
    let base_url = handle.base_url();
    let metrics_before = prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await);
    let response = client
        .post(format!("{base_url}/v1/chat/completions"))
        .header("x-pokrov-api-key", RUNTIME_KEY)
        .header("x-request-id", "t058-credential-failure")
        .json(&json!({
            "model": "gpt-4o-mini",
            "stream": false,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("request should complete");
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "upstream_credential_missing");
    assert!(guard_dispatch_events(&logs, "t058-credential-failure").is_empty());
    assert_eq!(json_provider.request_count(), 0);
    assert_eq!(sse_provider.request_count(), 0);
    assert_eq!(prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await), metrics_before);

    handle.shutdown().await.expect("shutdown should succeed");
    json_provider.shutdown().await;
    sse_provider.shutdown().await;
}
