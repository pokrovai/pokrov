use std::sync::Arc;

use axum::http::{HeaderValue, StatusCode};
use futures_util::future::join_all;
use pokrov_core::types::{
    CustomRule, DetectionCategory, PolicyAction,
};
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};

use crate::codex_test_support::{
    codex_app, codex_headers, codex_request, response_json, send_router, start_codex_provider,
    CodexAppOptions, CodexProviderResponse, BLOCKED_MARKER, CORPORATE_SECRET, GATEWAY_KEY,
    NATIVE_MODEL,
};

const RESPONSES_PATH: &str = "/backend-api/codex/responses";
const COMPACT_PATH: &str = "/backend-api/codex/responses/compact";
const INPUT_SENTINEL: &str = "SENSITIVE_INPUT_MARKER";
const REVERSIBLE_ORIGINAL: &str = "acme-corp-secret";

fn custom_rule(pattern: &str, action: PolicyAction, template: Option<&str>) -> CustomRule {
    CustomRule {
        rule_id: "custom.codex_json_test".to_string(),
        category: DetectionCategory::Custom,
        pattern: pattern.to_string(),
        action,
        priority: 100,
        replacement_template: template.map(str::to_string),
        enabled: true,
        deterministic: None,
    }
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

#[tokio::test]
async fn codex_native_json_two_accounts_preserve_pairing() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let mut options = CodexAppOptions::new("unused", metrics.clone());
    options.strict_rules = vec![custom_rule(
        INPUT_SENTINEL,
        PolicyAction::Replace,
        Some("[REDACTED]"),
    )];
    let provider = start_codex_provider(
        (0..6)
            .map(|index| CodexProviderResponse::Json {
                status: 200,
                body: native_success(&format!("resp-pair-{index}")),
            })
            .collect(),
    )
    .await;
    options.provider_base_url = provider.base_url.clone();
    let app = codex_app(options).await;

    let markers: Vec<String> = (0..6).map(|index| format!("pair-marker-{index}")).collect();
    let requests = markers.iter().enumerate().map(|(index, marker)| {
        let (bearer, account) = if index % 2 == 0 {
            ("oauth-pair-a", "acct-pair-a")
        } else {
            ("oauth-pair-b", "acct-pair-b")
        };
        let mut headers = codex_headers(GATEWAY_KEY, bearer, account);
        headers.insert(
            "x-upstream-api-key",
            HeaderValue::from_static("client-corporate-key-must-not-forward"),
        );
        headers.insert(
            "x-request-id",
            HeaderValue::from_str(&format!("req-pair-{index}")).expect("request id"),
        );
        let body = json!({
            "model": NATIVE_MODEL,
            "stream": false,
            "instructions": format!("instructions for {marker}"),
            "input": format!("{marker} {INPUT_SENTINEL} sanitized before upstream")
        });
        codex_request(RESPONSES_PATH, headers, body)
    });
    let responses = join_all(requests.map(|request| {
        let app = app.clone();
        async move { send_router(&app, request).await }
    }))
    .await;
    for response in responses {
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response_json(response).await["object"], "response");
    }
    assert_eq!(provider.request_count(), 6);

    let captured = provider.captured_requests().await;
    assert_eq!(captured.len(), 6);
    for (index, marker) in markers.iter().enumerate() {
        let matches: Vec<_> = captured
            .iter()
            .filter(|request| request.json_body().to_string().contains(marker))
            .collect();
        assert_eq!(matches.len(), 1, "each marker must appear in exactly one request");
        let request = matches[0];
        let (bearer, account) = if index % 2 == 0 {
            ("oauth-pair-a", "acct-pair-a")
        } else {
            ("oauth-pair-b", "acct-pair-b")
        };
        assert_eq!(request.path, "/v1/responses");
        assert_eq!(
            request.values("authorization"),
            vec![format!("Bearer {bearer}").as_str()]
        );
        assert_eq!(request.values("chatgpt-account-id"), vec![account]);
        assert_eq!(request.values("x-upstream-api-key"), vec![CORPORATE_SECRET]);
        assert!(request.values("x-pokrov-api-key").is_empty());
        let body = request.json_body();
        assert_eq!(body["model"], NATIVE_MODEL);
        assert_eq!(body["instructions"], format!("instructions for {marker}"));
        let text = body["input"].as_str().expect("string input preserved");
        assert!(!text.contains(INPUT_SENTINEL), "sensitive input reached upstream: {text}");
        assert!(text.contains("[REDACTED]"));
        assert!(text.contains(marker));
    }
    for request in &captured {
        assert!(request.values("x-upstream-api-key").len() == 1);
        assert!(request.values("authorization").len() == 1);
        assert!(request.values("chatgpt-account-id").len() == 1);
        for name in ["authorization", "chatgpt-account-id", "x-upstream-api-key", "x-pokrov-api-key"] {
            for value in request.values(name) {
                assert!(!value.contains("client-corporate-key-must-not-forward"));
                assert!(!value.contains(GATEWAY_KEY));
            }
        }
    }
    provider.shutdown().await;
}

fn round_trip_payload(input: Value) -> Value {
    json!({
        "model": NATIVE_MODEL,
        "stream": false,
        "instructions": "native instructions preserved verbatim",
        "tools": [{
            "type": "function",
            "name": "lookup",
            "description": "schema description for lookup tool",
            "strict": true,
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "query property description"
                    }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }],
        "tool_choice": {"type": "function", "name": "lookup"},
        "reasoning": {"effort": "medium", "summary": "auto"},
        "include": ["reasoning.encrypted_content"],
        "parallel_tool_calls": true,
        "input": input
    })
}

fn assert_tool_schema_preserved(body: &Value) {
    assert_eq!(body["instructions"], "native instructions preserved verbatim");
    let tool = &body["tools"][0];
    assert_eq!(tool["type"], "function");
    assert_eq!(tool["name"], "lookup");
    assert_eq!(tool["description"], "schema description for lookup tool");
    assert_eq!(tool["strict"], true);
    assert_eq!(
        tool["parameters"]["properties"]["query"]["description"],
        "query property description"
    );
    assert_eq!(tool["parameters"]["required"][0], "query");
    assert_eq!(body["tool_choice"], json!({"type": "function", "name": "lookup"}));
    assert_eq!(body["reasoning"], json!({"effort": "medium", "summary": "auto"}));
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(body["parallel_tool_calls"], true);
    assert_eq!(body["model"], NATIVE_MODEL);
}

fn assert_restored_echo(body: &Value, expected_id: &str) {
    assert_eq!(body["id"], expected_id);
    assert_eq!(body["object"], "response");
    assert_eq!(body["status"], "completed");
    let output = body["output"].as_array().expect("output array");
    assert_eq!(output.len(), 2);
    assert_eq!(output[0]["id"], "msg_1");
    assert_eq!(output[0]["type"], "message");
    assert_eq!(
        output[0]["content"][0]["text"],
        format!("reply for {REVERSIBLE_ORIGINAL}")
    );
    assert_eq!(output[1]["id"], "fc_1");
    assert_eq!(output[1]["type"], "function_call");
    assert_eq!(output[1]["call_id"], "call_1");
    assert_eq!(output[1]["name"], "lookup");
    let arguments = output[1]["arguments"].as_str().expect("arguments stay a JSON string");
    let parsed: Value = serde_json::from_str(arguments).expect("arguments must be valid JSON");
    assert_eq!(parsed["token"], REVERSIBLE_ORIGINAL);
    assert_eq!(parsed["escaped"], format!("quote\"{REVERSIBLE_ORIGINAL}"));
    let serialized = body.to_string();
    assert!(!serialized.contains("__PKV_"), "unrestored token in body: {serialized}");
    assert!(!serialized.contains("choices"));
}

fn compact_response() -> Value {
    json!({
        "id": "resp_compact_native",
        "object": "response.compaction",
        "status": "completed",
        "output": [
            {
                "id": "cmp_1",
                "type": "compaction",
                "encrypted_content": "opaque-compaction-payload"
            },
            {
                "id": "fc_1",
                "type": "function_call",
                "call_id": "call_compact",
                "name": "lookup",
                "arguments": "{\"query\":\"kept\"}"
            }
        ]
    })
}

fn marker_output_response() -> Value {
    json!({
        "id": "resp_marker",
        "object": "response",
        "status": "completed",
        "output": [{
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": format!("unsafe {BLOCKED_MARKER}")}]
        }]
    })
}

fn round_trip_options(metrics: Arc<RuntimeMetricsRegistry>, sanitize_output: bool) -> CodexAppOptions {
    let mut options = CodexAppOptions::new("unused", metrics);
    options.output_sanitization = sanitize_output;
    options.rehydration_key = Some("codex-native-json-round-trip-key".to_string());
    options.strict_rules = vec![custom_rule(
        REVERSIBLE_ORIGINAL,
        PolicyAction::Replace,
        Some("[PKV_TOKEN]"),
    )];
    options
}

#[tokio::test]
async fn codex_native_json_round_trip_and_compact() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![
        CodexProviderResponse::EchoToken {
            id: "resp_round_string".to_string(),
            object: "response".to_string(),
        },
        CodexProviderResponse::EchoToken {
            id: "resp_round_array".to_string(),
            object: "response".to_string(),
        },
        CodexProviderResponse::Json {
            status: 200,
            body: compact_response(),
        },
        CodexProviderResponse::Json {
            status: 200,
            body: marker_output_response(),
        },
    ])
    .await;
    let mut options = round_trip_options(metrics.clone(), true);
    options.provider_base_url = provider.base_url.clone();
    let app = codex_app(options).await;

    let string_payload = round_trip_payload(json!(format!(
        "string input {REVERSIBLE_ORIGINAL} tail"
    )));
    let response = send_router(
        &app,
        codex_request(
            RESPONSES_PATH,
            codex_headers(GATEWAY_KEY, "oauth-round-string", "acct-round-string"),
            string_payload,
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_restored_echo(&response_json(response).await, "resp_round_string");

    let array_payload = round_trip_payload(json!([
        {
            "type": "message",
            "role": "user",
            "content": [{
                "type": "input_text",
                "text": format!("array input {REVERSIBLE_ORIGINAL} tail")
            }]
        },
        {
            "type": "function_call",
            "id": "fc_history",
            "call_id": "call_history",
            "name": "lookup",
            "arguments": "{\"query\":\"prior value\"}"
        },
        {
            "type": "function_call_output",
            "call_id": "call_history",
            "output": "previous result"
        },
        {
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "assistant history"}]
        }
    ]));
    let response = send_router(
        &app,
        codex_request(
            RESPONSES_PATH,
            codex_headers(GATEWAY_KEY, "oauth-round-array", "acct-round-array"),
            array_payload,
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_restored_echo(&response_json(response).await, "resp_round_array");

    let response = send_router(
        &app,
        codex_request(
            COMPACT_PATH,
            codex_headers(GATEWAY_KEY, "oauth-round-compact", "acct-round-compact"),
            round_trip_payload(json!(format!("compact {REVERSIBLE_ORIGINAL}"))),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let compact = response_json(response).await;
    assert_eq!(compact["id"], "resp_compact_native");
    assert_eq!(compact["object"], "response.compaction");
    assert_eq!(compact["status"], "completed");
    assert_eq!(compact["output"][0]["type"], "compaction");
    assert_eq!(compact["output"][0]["encrypted_content"], "opaque-compaction-payload");
    assert_eq!(compact["output"][1]["call_id"], "call_compact");
    let arguments = compact["output"][1]["arguments"].as_str().expect("arguments string");
    let parsed: Value = serde_json::from_str(arguments).expect("valid escaped arguments");
    assert_eq!(parsed, json!({"query": "kept"}));

    let response = send_router(
        &app,
        codex_request(
            RESPONSES_PATH,
            codex_headers(GATEWAY_KEY, "oauth-output-on", "acct-output-on"),
            round_trip_payload(json!("safe request")),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let blocked = response_json(response).await;
    assert_eq!(blocked["error"]["code"], "policy_blocked");
    assert!(!blocked.to_string().contains(BLOCKED_MARKER));

    let captured = provider.captured_requests().await;
    assert_eq!(captured.len(), 4);
    let string_request = &captured[0];
    assert_eq!(string_request.path, "/v1/responses");
    assert_tool_schema_preserved(string_request.json_body());
    let string_input = string_request.json_body()["input"].as_str().expect("string input");
    assert!(string_input.contains("__PKV_"));
    assert!(!string_input.contains(REVERSIBLE_ORIGINAL));

    let array_request = &captured[1];
    assert_tool_schema_preserved(array_request.json_body());
    let input = array_request.json_body()["input"].as_array().expect("array input");
    assert_eq!(input.len(), 4);
    assert_eq!(input[0]["role"], "user");
    let text = input[0]["content"][0]["text"].as_str().expect("input text");
    assert!(text.contains("__PKV_"));
    assert!(!text.contains(REVERSIBLE_ORIGINAL));
    assert_eq!(input[1]["type"], "function_call");
    assert_eq!(input[1]["id"], "fc_history");
    assert_eq!(input[1]["call_id"], "call_history");
    assert_eq!(input[1]["name"], "lookup");
    let history_args: Value =
        serde_json::from_str(input[1]["arguments"].as_str().expect("arguments"))
            .expect("history arguments remain valid JSON");
    assert_eq!(history_args["query"], "prior value");
    assert_eq!(input[2]["type"], "function_call_output");
    assert_eq!(input[2]["call_id"], "call_history");
    assert_eq!(input[2]["output"], "previous result");
    assert_eq!(input[3]["role"], "assistant");
    assert_eq!(input[3]["content"][0]["text"], "assistant history");

    let compact_request = &captured[2];
    assert_eq!(compact_request.path, "/v1/responses/compact");
    assert_tool_schema_preserved(compact_request.json_body());
    assert_eq!(compact_request.json_body()["stream"], false);
    let compact_input = compact_request.json_body()["input"].as_str().expect("compact input");
    assert!(compact_input.contains("__PKV_"));
    assert!(!compact_input.contains(REVERSIBLE_ORIGINAL));
    for request in &captured {
        assert!(!request.json_body().to_string().contains(REVERSIBLE_ORIGINAL));
    }

    let off_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let off_provider = start_codex_provider(vec![
        CodexProviderResponse::EchoToken {
            id: "resp_disabled".to_string(),
            object: "response".to_string(),
        },
        CodexProviderResponse::Json {
            status: 200,
            body: marker_output_response(),
        },
    ])
    .await;
    let mut off_options = round_trip_options(off_metrics, false);
    off_options.provider_base_url = off_provider.base_url.clone();
    let off_app = codex_app(off_options).await;
    let response = send_router(
        &off_app,
        codex_request(
            RESPONSES_PATH,
            codex_headers(GATEWAY_KEY, "oauth-output-off", "acct-output-off"),
            round_trip_payload(json!(format!("disabled {REVERSIBLE_ORIGINAL}"))),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_restored_echo(&response_json(response).await, "resp_disabled");

    let response = send_router(
        &off_app,
        codex_request(
            RESPONSES_PATH,
            codex_headers(GATEWAY_KEY, "oauth-output-off-marker", "acct-output-off"),
            round_trip_payload(json!("marker request")),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(
        body["output"][0]["content"][0]["text"],
        format!("unsafe {BLOCKED_MARKER}")
    );
    let off_captured = off_provider.captured_requests().await;
    assert_eq!(off_captured.len(), 2);
    assert_eq!(
        off_captured[0].values("x-upstream-api-key"),
        vec![CORPORATE_SECRET]
    );
    assert!(off_captured[0].values("x-pokrov-api-key").is_empty());
    provider.shutdown().await;
    off_provider.shutdown().await;
}
