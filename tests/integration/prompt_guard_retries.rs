use futures_util::StreamExt;
use reqwest::StatusCode;
use serde_json::{json, Value};

use crate::llm_proxy_test_support::{
    guard_dispatch_events, install_global_log_capture, metrics_body, prompt_guard_dispatch_counts,
    start_mock_provider, write_key_file, write_runtime_config, MockProviderHandle,
    MockProviderMode, MockProviderStep,
};
use crate::prompt_guard_routing_test_support::{
    expected_composition_messages, policy_runtime_config,
};

#[path = "prompt_guard_retries_support.rs"]
mod support;

use support::{
    attempts_for, guarded_llm, post_chat, request_logs, retry_llm, retry_script, retryable_503,
    role_rejection_step, route, GUARD_A_TEXT, GUARD_B_TEXT, REJECTION_SENTINEL, RUNTIME_KEY,
    SSE_SUCCESS_BODY, WIRE_GUARD_TEXT,
};

struct RetryCase<'a> {
    request_id: &'a str,
    model: &'a str,
    pattern: &'a str,
    provider_id: &'a str,
    stream: bool,
    provider: &'a MockProviderHandle,
    omitted: bool,
}

#[tokio::test]
async fn prompt_guard_ordinary_retries_keep_payload_and_attempt_numbers() {
    let sent_json =
        start_mock_provider(retry_script(MockProviderStep::fixed_success())).await;
    let sent_sse = start_mock_provider(retry_script(MockProviderStep::sse(
        200,
        SSE_SUCCESS_BODY,
    )))
    .await;
    let omitted_json =
        start_mock_provider(retry_script(MockProviderStep::fixed_success())).await;
    let omitted_sse = start_mock_provider(retry_script(MockProviderStep::sse(
        200,
        SSE_SUCCESS_BODY,
    )))
    .await;
    let provider_key = write_key_file("prompt-guard-retries-provider-key");
    let config_path = write_runtime_config(&policy_runtime_config(
        &retry_llm(
            &sent_json.base_url,
            &sent_sse.base_url,
            &omitted_json.base_url,
            &omitted_sse.base_url,
            &provider_key.display().to_string(),
        ),
        "",
    ));
    let logs = install_global_log_capture();

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = crate::instruction_policy_test_support::test_client();
    let base_url = handle.base_url();

    let cases = [
        RetryCase {
            request_id: "retry-sent-json",
            model: "vendor/sent-json-alpha",
            pattern: "vendor/sent-json-*",
            provider_id: "sent_json",
            stream: false,
            provider: &sent_json,
            omitted: false,
        },
        RetryCase {
            request_id: "retry-sent-sse",
            model: "vendor/sent-sse-alpha",
            pattern: "vendor/sent-sse-*",
            provider_id: "sent_sse",
            stream: true,
            provider: &sent_sse,
            omitted: false,
        },
        RetryCase {
            request_id: "retry-omitted-json",
            model: "vendor/omitted-json-alpha",
            pattern: "vendor/omitted-json-*",
            provider_id: "omitted_json",
            stream: false,
            provider: &omitted_json,
            omitted: true,
        },
        RetryCase {
            request_id: "retry-omitted-sse",
            model: "vendor/omitted-sse-alpha",
            pattern: "vendor/omitted-sse-*",
            provider_id: "omitted_sse",
            stream: true,
            provider: &omitted_sse,
            omitted: true,
        },
    ];

    for case in cases {
        let before = prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await);
        let response =
            post_chat(&client, &base_url, case.request_id, case.model, case.stream).await;
        assert_eq!(response.status(), StatusCode::OK, "{} must succeed", case.request_id);
        if case.stream {
            let body = response.text().await.expect("successful stream body should be readable");
            assert!(body.contains("data: [DONE]"), "{}", case.request_id);
        } else {
            let _ = response.bytes().await.expect("successful body should drain");
        }

        let captures = case.provider.captured_requests().await;
        assert_eq!(
            captures.len(),
            3,
            "{} must dispatch exactly 429, 503 and success",
            case.request_id
        );
        assert_eq!(
            captures[0], captures[1],
            "{} retry must reuse the exact prepared payload",
            case.request_id
        );
        assert_eq!(
            captures[1], captures[2],
            "{} retry must reuse the exact prepared payload",
            case.request_id
        );
        assert_eq!(case.provider.request_count(), 3, "{} must not attempt again", case.request_id);
        assert_eq!(
            captures[0]["model"],
            json!(case.model),
            "the wildcard route must forward the requested model"
        );

        let captured = captures[0].to_string();
        for text in [GUARD_A_TEXT, GUARD_B_TEXT] {
            let expected_count = if case.omitted { 0 } else { 1 };
            assert_eq!(
                captured.matches(text).count(),
                expected_count,
                "{} carries the deduplicated guard text once per attempt",
                case.request_id
            );
        }
        if case.omitted {
            assert_eq!(
                captures[0]["messages"],
                json!([{"role": "user", "content": "hello"}]),
                "{} must send the unchanged sanitized baseline",
                case.request_id
            );
        }

        let events = guard_dispatch_events(&logs, case.request_id);
        assert_eq!(
            events.len(),
            6,
            "{} must account for two deduplicated guards at each of three attempts: {events:?}",
            case.request_id
        );
        for guard_id in ["guard-a", "guard-b"] {
            assert_eq!(
                attempts_for(&events, guard_id),
                vec![0, 1, 2],
                "{} must record every actual attempt index for {guard_id}",
                case.request_id
            );
        }
        for event in &events {
            let fields = &event["fields"];
            assert_eq!(fields["component"].as_str(), Some("llm_proxy"));
            assert_eq!(fields["route"].as_str(), Some(case.pattern));
            assert_eq!(fields["provider_id"].as_str(), Some(case.provider_id));
            assert_ne!(
                fields["route"].as_str(),
                Some(case.model),
                "the client-requested model text is never the route identity"
            );
            if case.omitted {
                assert_eq!(fields["status"].as_str(), Some("omitted"));
                assert_eq!(fields["reason"].as_str(), Some("unsupported_carrier"));
            } else {
                assert_eq!(fields["status"].as_str(), Some("sent"));
                assert!(fields.get("reason").is_none(), "sent events carry no reason: {fields}");
            }
            let raw = event.to_string();
            assert!(!raw.contains(case.model), "guard diagnostics must not carry model text");
            assert!(!raw.contains(GUARD_A_TEXT), "guard diagnostics must not carry guard text");
        }

        let after = prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await);
        if case.omitted {
            assert_eq!(
                after[1] - before[1],
                6,
                "{} omission increments per guard/attempt",
                case.request_id
            );
            assert_eq!(after[0], before[0], "{} must not count a sent dispatch", case.request_id);
        } else {
            assert_eq!(
                after[0] - before[0],
                6,
                "{} sent increments per guard/attempt",
                case.request_id
            );
            assert_eq!(after[1], before[1], "{} must not count an omission", case.request_id);
        }
        assert_eq!(after[2], before[2], "no incompatible-shape omission is expected");
    }

    handle.shutdown().await.expect("shutdown should succeed");
    sent_json.shutdown().await;
    sent_sse.shutdown().await;
    omitted_json.shutdown().await;
    omitted_sse.shutdown().await;
}

#[tokio::test]
async fn prompt_guard_rejection_never_downgrades() {
    let provider = start_mock_provider(MockProviderMode::Scripted {
        steps: vec![role_rejection_step(); 12],
    })
    .await;
    let provider_key = write_key_file("prompt-guard-rejection-provider-key");
    let routes = route("reject-inserted-developer", "developer")
        + &route("reject-inserted-system", "system")
        + &route("reject-merged", "single-system");
    let config_path = write_runtime_config(&policy_runtime_config(
        &guarded_llm(&provider.base_url, &provider_key.display().to_string(), 2, &routes),
        "",
    ));
    let logs = install_global_log_capture();

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = crate::instruction_policy_test_support::test_client();
    let base_url = handle.base_url();

    let placements = [
        ("inserted-developer", "reject-inserted-developer", "developer"),
        ("inserted-system", "reject-inserted-system", "system"),
        ("merged", "reject-merged", "single-system"),
    ];
    for (placement, model, carrier) in placements {
        for endpoint in ["chat", "responses"] {
            for stream in [false, true] {
                let transport = if stream { "sse" } else { "json" };
                let request_id = format!("rejection-{endpoint}-{placement}-{transport}");
                let baseline_role = if carrier == "developer" { "developer" } else { "system" };

                let before = prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await);
                let captured_before = provider.captured_requests().await.len();
                let response = if endpoint == "chat" {
                    client
                        .post(format!("{base_url}/v1/chat/completions"))
                        .bearer_auth(RUNTIME_KEY)
                        .header("x-request-id", &request_id)
                        .json(&json!({
                            "model": model,
                            "stream": stream,
                            "messages": [
                                {"role": baseline_role, "content": "sanitized client instruction"},
                                {"role": "user", "content": "hello"}
                            ]
                        }))
                        .send()
                        .await
                        .expect("chat rejection request should complete")
                } else {
                    client
                        .post(format!("{base_url}/v1/responses"))
                        .bearer_auth(RUNTIME_KEY)
                        .header("x-request-id", &request_id)
                        .json(&json!({
                            "model": model,
                            "stream": stream,
                            "instructions": "sanitized client instruction",
                            "input": "hello"
                        }))
                        .send()
                        .await
                        .expect("responses rejection request should complete")
                };

                // A post-dispatch upstream status failure keeps the existing
                // upstream_error envelope; a Responses stream additionally
                // reports its terminated-stream wording.
                let expected_fragment = if endpoint == "responses" && stream {
                    "responses stream terminated"
                } else {
                    "upstream request failed"
                };
                assert_eq!(
                    response.status(),
                    StatusCode::BAD_GATEWAY,
                    "{request_id} must keep the existing endpoint error envelope"
                );
                let body: Value = response.json().await.expect("error body should be json");
                assert_eq!(body["request_id"], json!(request_id));
                assert_eq!(body["error"]["code"], json!("upstream_error"));
                assert!(
                    body["error"]["message"]
                        .as_str()
                        .expect("error message")
                        .contains(expected_fragment),
                    "{request_id} unexpected message: {}",
                    body["error"]["message"]
                );
                let body_text = body.to_string();
                assert!(
                    !body_text.contains(REJECTION_SENTINEL),
                    "{request_id} must not relay provider error text"
                );

                let captures = provider.captured_requests().await;
                assert_eq!(
                    captures.len(),
                    captured_before + 1,
                    "{request_id} must not retry a terminal role rejection"
                );
                let expected = json!({
                    "model": model,
                    "stream": stream,
                    "messages": expected_composition_messages(carrier, "inherited")
                });
                assert_eq!(
                    captures.last(),
                    Some(&expected),
                    "{request_id} must send exactly one guarded payload in the requested placement"
                );

                let events = guard_dispatch_events(&logs, &request_id);
                assert_eq!(events.len(), 1, "{request_id} must account for its only attempt");
                let fields = &events[0]["fields"];
                assert_eq!(fields["guard_id"].as_str(), Some("wire-guard"));
                assert_eq!(fields["attempt"].as_u64(), Some(0));
                assert_eq!(fields["status"].as_str(), Some("sent"));
                assert!(fields.get("reason").is_none(), "a rejection never downgrades: {fields}");
                assert_eq!(fields["route"].as_str(), Some(model));
                assert_eq!(fields["provider_id"].as_str(), Some("guarded"));

                let after = prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await);
                assert_eq!(after[0] - before[0], 1, "{request_id} must count the sent guard once");
                assert_eq!(after[1], before[1], "{request_id} must not count an omission");
                assert_eq!(after[2], before[2], "{request_id} must not count a shape omission");

                for line in request_logs(&logs, &request_id) {
                    assert!(
                        !line.contains(REJECTION_SENTINEL),
                        "{request_id} diagnostics must withhold provider error text: {line}"
                    );
                }
            }
        }
    }

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn prompt_guard_retry_then_rejection_stops_at_current_attempt() {
    let provider = start_mock_provider(MockProviderMode::Scripted {
        steps: vec![retryable_503(), role_rejection_step()],
    })
    .await;
    let provider_key = write_key_file("prompt-guard-retry-rejection-provider-key");
    let config_path = write_runtime_config(&policy_runtime_config(
        &guarded_llm(
            &provider.base_url,
            &provider_key.display().to_string(),
            2,
            &route("retry-reject", "system"),
        ),
        "",
    ));
    let logs = install_global_log_capture();

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = crate::instruction_policy_test_support::test_client();
    let base_url = handle.base_url();

    let before = prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await);
    let response = post_chat(&client, &base_url, "retry-then-reject", "retry-reject", false).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body: Value = response.json().await.expect("error body should be json");
    assert_eq!(body["error"]["code"], json!("upstream_error"));
    assert!(
        body["error"]["message"]
            .as_str()
            .expect("error message")
            .contains("upstream request failed")
    );

    let captures = provider.captured_requests().await;
    assert_eq!(captures.len(), 2, "only the retryable 503 and the terminal 400 may dispatch");
    assert_eq!(captures[0], captures[1], "both attempts must carry the same payload");
    assert_eq!(provider.request_count(), 2, "a terminal rejection must not submit again");
    let captured = captures[1]["messages"][0]["content"]
        .as_str()
        .expect("inserted guard content");
    assert!(captured.contains(WIRE_GUARD_TEXT));

    let events = guard_dispatch_events(&logs, "retry-then-reject");
    assert_eq!(events.len(), 2, "one event per actual attempt: {events:?}");
    assert_eq!(attempts_for(&events, "wire-guard"), vec![0, 1]);
    for event in &events {
        assert_eq!(event["fields"]["status"].as_str(), Some("sent"));
        assert!(event["fields"].get("reason").is_none());
    }
    let after = prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await);
    assert_eq!(after[0] - before[0], 2, "each sent attempt increments once");

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn prompt_guard_partial_stream_is_not_replayed() {
    let partial = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n";
    let provider = start_mock_provider(MockProviderMode::Scripted {
        steps: vec![
            MockProviderStep::sse_abort(200, vec![partial.to_string()], 25),
            MockProviderStep::fixed_success(),
        ],
    })
    .await;
    let provider_key = write_key_file("prompt-guard-partial-stream-provider-key");
    let config_path = write_runtime_config(&policy_runtime_config(
        &guarded_llm(
            &provider.base_url,
            &provider_key.display().to_string(),
            2,
            &route("partial-stream", "system"),
        ),
        "",
    ));
    let logs = install_global_log_capture();

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = crate::instruction_policy_test_support::test_client();
    let base_url = handle.base_url();

    let before = prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await);
    let response =
        post_chat(&client, &base_url, "partial-stream-request", "partial-stream", true).await;
    assert_eq!(response.status(), StatusCode::OK, "the stream started successfully");

    let mut collected = Vec::new();
    let mut transfer_error = None;
    let mut stream = response.bytes_stream();
    while let Some(item) = stream.next().await {
        match item {
            Ok(chunk) => collected.extend_from_slice(&chunk),
            Err(error) => {
                transfer_error = Some(error);
                break;
            }
        }
    }
    let transfer_error = transfer_error.expect("the client must observe the upstream abort");
    assert!(
        !transfer_error.is_timeout(),
        "the abort must surface as a body failure, not a timeout: {transfer_error}"
    );
    let delivered = String::from_utf8(collected).expect("delivered bytes are UTF-8");
    assert!(delivered.contains("partial"), "the first stream bytes must reach the client");

    let captures = provider.captured_requests().await;
    assert_eq!(captures.len(), 1, "a failed stream body must never be resubmitted");
    assert_eq!(provider.request_count(), 1, "the second scripted step must stay unused");
    let events = guard_dispatch_events(&logs, "partial-stream-request");
    assert_eq!(events.len(), 1, "exactly one attempt is accounted: {events:?}");
    assert_eq!(attempts_for(&events, "wire-guard"), vec![0]);
    assert_eq!(events[0]["fields"]["status"].as_str(), Some("sent"));
    let after = prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await);
    assert_eq!(after[0] - before[0], 1, "the single attempt increments once");

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}
