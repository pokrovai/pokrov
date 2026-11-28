use reqwest::StatusCode;
use serde_json::{json, Value};

use crate::instruction_policy_test_support::{
    assert_block_audit, assert_no_block_audit, blocked_policy_series, body_json, post,
    runtime_config, start_providers, test_client,
};
use crate::llm_proxy_test_support::{
    install_global_log_capture, write_key_file, write_runtime_config,
};

#[tokio::test]
async fn responses_instructions_hit_budget_blocks_before_dispatch() {
    let (json_provider, sse_provider) = start_providers().await;
    let provider_key = write_key_file("policy-provider-key");
    let config_path = write_runtime_config(&runtime_config(
        &json_provider.base_url,
        &sse_provider.base_url,
        &provider_key.display().to_string(),
        Some(1),
    ));
    let logs = install_global_log_capture();

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = test_client();
    let base_url = handle.base_url();

    let body = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "instructions": "sk-instruction123 alice@example.com",
        "input": "hello"
    });
    let response = post(&client, &base_url, "/v1/responses", "t014-json", &body).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let blocked = body_json(response).await;
    assert_eq!(blocked["error"]["code"], "policy_blocked");
    assert_eq!(json_provider.request_count(), 0);
    assert_eq!(sse_provider.request_count(), 0);
    assert_block_audit(&logs, "t014-json", "detection_hit_limit", 1);
    assert_eq!(blocked_policy_series(&client, &base_url, "/v1/responses").await, 1);

    let mut stream_body = body.clone();
    stream_body["stream"] = json!(true);
    stream_body["model"] = json!("gpt-4o-mini-stream");
    let response = post(&client, &base_url, "/v1/responses", "t014-sse", &stream_body).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let blocked = body_json(response).await;
    assert_eq!(blocked["error"]["code"], "policy_blocked");
    assert_eq!(json_provider.request_count(), 0);
    assert_eq!(sse_provider.request_count(), 0);
    assert_block_audit(&logs, "t014-sse", "detection_hit_limit", 1);
    assert_eq!(blocked_policy_series(&client, &base_url, "/v1/responses").await, 2);

    handle.shutdown().await.expect("shutdown should succeed");
    json_provider.shutdown().await;
    sse_provider.shutdown().await;
}

#[tokio::test]
async fn responses_instructions_exact_hit_budget_is_not_truncation() {
    let (json_provider, sse_provider) = start_providers().await;
    let provider_key = write_key_file("exact-provider-key");
    let config_path = write_runtime_config(&runtime_config(
        &json_provider.base_url,
        &sse_provider.base_url,
        &provider_key.display().to_string(),
        Some(2),
    ));
    let logs = install_global_log_capture();

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = test_client();
    let base_url = handle.base_url();

    let body = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "instructions": "instruction sk-instruction123 end",
        "input": "input sk-user12345678 end"
    });
    let response = post(&client, &base_url, "/v1/responses", "t015-exact", &body).await;
    assert_eq!(response.status(), StatusCode::OK);
    let captures = json_provider.captured_requests().await;
    assert_eq!(captures.len(), 1);
    assert_eq!(
        captures[0],
        json!({
            "model": "gpt-4o-mini",
            "stream": false,
            "messages": [
                {"role": "system", "content": "instruction [REDACTED] end"},
                {"role": "user", "content": "input [REDACTED] end"}
            ]
        }),
        "an exact-cap completed scan must dispatch the fully transformed payload"
    );
    assert_eq!(sse_provider.request_count(), 0);
    assert_no_block_audit(&logs, "t015-exact");
    assert_eq!(blocked_policy_series(&client, &base_url, "/v1/responses").await, 0);

    handle.shutdown().await.expect("shutdown should succeed");
    json_provider.shutdown().await;
    sse_provider.shutdown().await;
}

#[tokio::test]
async fn responses_without_instructions_preserves_legacy_hit_budget() {
    let (json_provider, sse_provider) = start_providers().await;
    let provider_key = write_key_file("legacy-provider-key");
    let config_path = write_runtime_config(&runtime_config(
        &json_provider.base_url,
        &sse_provider.base_url,
        &provider_key.display().to_string(),
        Some(1),
    ));
    let logs = install_global_log_capture();

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = test_client();
    let base_url = handle.base_url();

    let base = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "input": "input sk-user12345678 alice@example.com"
    });
    let mut cases = vec![base.clone()];
    let mut null_case = base.clone();
    null_case["instructions"] = Value::Null;
    cases.push(null_case);
    let mut empty_case = base.clone();
    empty_case["instructions"] = json!("");
    cases.push(empty_case);

    for (index, body) in cases.iter().enumerate() {
        let request_id = format!("t016-{index}");
        let response = post(&client, &base_url, "/v1/responses", &request_id, body).await;
        assert_eq!(response.status(), StatusCode::OK, "{request_id} must keep legacy behavior");
        assert_no_block_audit(&logs, &request_id);
    }

    // An explicit non-developer role is not a completeness trigger either.
    let explicit_system = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "input": [
            {"role": "system", "content": "client system"},
            {"role": "user", "content": "input sk-user12345678 alice@example.com"}
        ]
    });
    let response = post(&client, &base_url, "/v1/responses", "t016-system", &explicit_system).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_no_block_audit(&logs, "t016-system");

    let captures = json_provider.captured_requests().await;
    assert_eq!(captures.len(), 4);
    let legacy = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "messages": [{"role": "user", "content": "input [REDACTED] alice@example.com"}]
    });
    for capture in captures.iter().take(3) {
        assert_eq!(capture, &legacy, "a retained nonblocking hit keeps the legacy cap behavior");
    }
    assert_eq!(
        captures[3],
        json!({
            "model": "gpt-4o-mini",
            "stream": false,
            "messages": [
                {"role": "system", "content": "client system"},
                {"role": "user", "content": "input [REDACTED] alice@example.com"}
            ]
        })
    );
    assert_eq!(sse_provider.request_count(), 0);
    assert_eq!(blocked_policy_series(&client, &base_url, "/v1/responses").await, 0);

    handle.shutdown().await.expect("shutdown should succeed");
    json_provider.shutdown().await;
    sse_provider.shutdown().await;
}

#[tokio::test]
async fn responses_instructions_without_input_evaluator_fails_closed() {
    let (json_provider, sse_provider) = start_providers().await;
    let provider_key = write_key_file("unavailable-provider-key");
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

    let json_body = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "instructions": "instruction text",
        "input": "hello"
    });
    let response = post(&client, &base_url, "/v1/responses", "t017-json", &json_body).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(body_json(response).await["error"]["code"], "policy_blocked");
    assert_eq!(json_provider.request_count(), 0);
    assert_block_audit(&logs, "t017-json", "input_policy_unavailable", 0);
    assert_eq!(blocked_policy_series(&client, &base_url, "/v1/responses").await, 1);

    let stream_body = json!({
        "model": "gpt-4o-mini-stream",
        "stream": true,
        "instructions": "instruction text",
        "input": "hello"
    });
    let response = post(&client, &base_url, "/v1/responses", "t017-sse", &stream_body).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(body_json(response).await["error"]["code"], "policy_blocked");
    assert_eq!(json_provider.request_count(), 0);
    assert_eq!(sse_provider.request_count(), 0);
    assert_block_audit(&logs, "t017-sse", "input_policy_unavailable", 0);
    assert_eq!(blocked_policy_series(&client, &base_url, "/v1/responses").await, 2);

    let mut controls = vec![json!({"model": "gpt-4o-mini", "stream": false, "input": "hello"})];
    let mut null_control = controls[0].clone();
    null_control["instructions"] = Value::Null;
    controls.push(null_control);
    let mut empty_control = controls[0].clone();
    empty_control["instructions"] = json!("");
    controls.push(empty_control);
    for (index, body) in controls.iter().enumerate() {
        let request_id = format!("t017-control-{index}");
        let response = post(&client, &base_url, "/v1/responses", &request_id, body).await;
        assert_eq!(response.status(), StatusCode::OK, "{request_id} must retain legacy behavior");
        assert_no_block_audit(&logs, &request_id);
    }
    let stream_control =
        json!({"model": "gpt-4o-mini-stream", "stream": true, "input": "hello"});
    let response =
        post(&client, &base_url, "/v1/responses", "t017-control-sse", &stream_control).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_no_block_audit(&logs, "t017-control-sse");

    assert_eq!(json_provider.request_count(), 3);
    assert_eq!(sse_provider.request_count(), 1);

    handle.shutdown().await.expect("shutdown should succeed");
    json_provider.shutdown().await;
    sse_provider.shutdown().await;
}

#[tokio::test]
async fn explicit_developer_requires_complete_input_policy() {
    let (json_provider, sse_provider) = start_providers().await;
    let provider_key = write_key_file("developer-provider-key");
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

    let chat_developer = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "messages": [{"role": "developer", "content": "hello"}]
    });
    let response =
        post(&client, &base_url, "/v1/chat/completions", "t018-chat-json", &chat_developer)
            .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(body_json(response).await["error"]["code"], "policy_blocked");
    assert_block_audit(&logs, "t018-chat-json", "input_policy_unavailable", 0);

    let mut chat_developer_sse = chat_developer.clone();
    chat_developer_sse["model"] = json!("gpt-4o-mini-stream");
    chat_developer_sse["stream"] = json!(true);
    let response =
        post(&client, &base_url, "/v1/chat/completions", "t018-chat-sse", &chat_developer_sse)
            .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_block_audit(&logs, "t018-chat-sse", "input_policy_unavailable", 0);

    let responses_developer = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "input": [{"role": "developer", "content": "hello"}]
    });
    let response =
        post(&client, &base_url, "/v1/responses", "t018-responses-json", &responses_developer)
            .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_block_audit(&logs, "t018-responses-json", "input_policy_unavailable", 0);

    let mut responses_developer_sse = responses_developer.clone();
    responses_developer_sse["model"] = json!("gpt-4o-mini-stream");
    responses_developer_sse["stream"] = json!(true);
    let response =
        post(&client, &base_url, "/v1/responses", "t018-responses-sse", &responses_developer_sse)
            .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_block_audit(&logs, "t018-responses-sse", "input_policy_unavailable", 0);

    assert_eq!(json_provider.request_count(), 0);
    assert_eq!(sse_provider.request_count(), 0);
    assert_eq!(blocked_policy_series(&client, &base_url, "/v1/chat/completions").await, 2);
    assert_eq!(blocked_policy_series(&client, &base_url, "/v1/responses").await, 2);

    // Controls: an explicit user role on either endpoint keeps existing behavior.
    let chat_control = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "messages": [{"role": "user", "content": "hello"}]
    });
    let response =
        post(&client, &base_url, "/v1/chat/completions", "t018-chat-control", &chat_control)
            .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_no_block_audit(&logs, "t018-chat-control");
    let responses_control = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "input": "hello"
    });
    let response =
        post(&client, &base_url, "/v1/responses", "t018-responses-control", &responses_control)
            .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_no_block_audit(&logs, "t018-responses-control");
    assert_eq!(json_provider.request_count(), 2);

    handle.shutdown().await.expect("shutdown should succeed");
    json_provider.shutdown().await;
    sse_provider.shutdown().await;

    // Actual truncation with an explicit developer message, on both endpoints
    // and both transports, blocks once with the bounded reason.
    let (json_provider, sse_provider) = start_providers().await;
    let provider_key = write_key_file("developer-truncation-provider-key");
    let config_path = write_runtime_config(&runtime_config(
        &json_provider.base_url,
        &sse_provider.base_url,
        &provider_key.display().to_string(),
        Some(1),
    ));
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let base_url = handle.base_url();

    let chat_body = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "messages": [
            {"role": "developer", "content": "sk-instruction123"},
            {"role": "user", "content": "alice@example.com"}
        ]
    });
    let response =
        post(&client, &base_url, "/v1/chat/completions", "t018-trunc-chat-json", &chat_body)
            .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_block_audit(&logs, "t018-trunc-chat-json", "detection_hit_limit", 1);
    let mut chat_stream = chat_body.clone();
    chat_stream["model"] = json!("gpt-4o-mini-stream");
    chat_stream["stream"] = json!(true);
    let response =
        post(&client, &base_url, "/v1/chat/completions", "t018-trunc-chat-sse", &chat_stream)
            .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_block_audit(&logs, "t018-trunc-chat-sse", "detection_hit_limit", 1);

    let responses_body = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "input": [
            {"role": "developer", "content": "sk-instruction123"},
            {"role": "user", "content": "alice@example.com"}
        ]
    });
    let response =
        post(&client, &base_url, "/v1/responses", "t018-trunc-responses-json", &responses_body)
            .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_block_audit(&logs, "t018-trunc-responses-json", "detection_hit_limit", 1);
    let mut responses_stream = responses_body.clone();
    responses_stream["model"] = json!("gpt-4o-mini-stream");
    responses_stream["stream"] = json!(true);
    let response =
        post(&client, &base_url, "/v1/responses", "t018-trunc-responses-sse", &responses_stream)
            .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_block_audit(&logs, "t018-trunc-responses-sse", "detection_hit_limit", 1);

    // A complete scan with an explicit developer message dispatches both
    // endpoints with the role and bytes preserved on the wire.
    let chat_complete = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "messages": [
            {"role": "developer", "content": "  developer bytes  "},
            {"role": "user", "content": "hello"}
        ]
    });
    let response =
        post(&client, &base_url, "/v1/chat/completions", "t018-complete-chat", &chat_complete)
            .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_no_block_audit(&logs, "t018-complete-chat");

    let responses_complete = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "input": [
            {"role": "developer", "content": "  developer bytes  "},
            {"role": "user", "content": "hello"}
        ]
    });
    let response =
        post(&client, &base_url, "/v1/responses", "t018-complete-responses", &responses_complete)
            .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_no_block_audit(&logs, "t018-complete-responses");

    assert_eq!(json_provider.request_count(), 2);
    assert_eq!(sse_provider.request_count(), 0);
    let captures = json_provider.captured_requests().await;
    assert_eq!(captures.len(), 2);
    let expected_complete = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "messages": [
            {"role": "developer", "content": "  developer bytes  "},
            {"role": "user", "content": "hello"}
        ]
    });
    assert_eq!(captures[0], expected_complete, "chat developer wire body");
    assert_eq!(captures[1], expected_complete, "responses developer wire body");
    assert_eq!(blocked_policy_series(&client, &base_url, "/v1/chat/completions").await, 2);
    assert_eq!(blocked_policy_series(&client, &base_url, "/v1/responses").await, 2);

    handle.shutdown().await.expect("shutdown should succeed");
    json_provider.shutdown().await;
    sse_provider.shutdown().await;
}


