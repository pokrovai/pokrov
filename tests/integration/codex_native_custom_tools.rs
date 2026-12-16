//! Native Codex custom tool call stream integration test.

use std::sync::Arc;

use axum::http::StatusCode;
use pokrov_core::{
    rehydrate::{RehydrationMap, TokenDeriver},
    types::{CustomRule, DetectionCategory, PolicyAction},
};
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};

use crate::{
    codex_test_support::{
        codex_app, read_data_stream, send_router, sse_created, sse_event_frame, sse_events,
        start_codex_provider, stream_codex_request, wait_terminal_audit, CodexAppOptions,
        CodexProviderResponse, NATIVE_MODEL,
    },
    llm_proxy_test_support::install_global_log_capture,
};

const REVERSIBLE_ORIGINAL: &str = "acme-corp-secret";
const REHYDRATION_KEY: &str = "codex-native-custom-tools-key";

fn custom_rule(pattern: &str, action: PolicyAction, template: Option<&str>) -> CustomRule {
    CustomRule {
        rule_id: "custom.codex_custom_tools".to_string(),
        category: DetectionCategory::Custom,
        pattern: pattern.to_string(),
        action,
        priority: 100,
        replacement_template: template.map(str::to_string),
        enabled: true,
        deterministic: None,
    }
}

fn custom_item(item_id: &str, call_id: &str, input: &str) -> Value {
    json!({
        "type": "custom_tool_call",
        "id": item_id,
        "metadata": {"turn_id": "turn-1"},
        "internal_chat_message_metadata_passthrough": {"turn_id": "turn-1"},
        "call_id": call_id,
        "name": "exec",
        "input": input,
        "status": "completed"
    })
}

fn restored_token() -> String {
    let deriver = TokenDeriver::new(REHYDRATION_KEY.as_bytes());
    let mut map = RehydrationMap::new();
    map.token_for(&deriver, REVERSIBLE_ORIGINAL)
}

fn custom_script(raw_input: &str, pieces: [&str; 3]) -> String {
    let mut script = String::new();
    script.push_str(&sse_created(2, "resp_custom_tools"));
    script.push_str(&sse_event_frame(
        "response.output_item.added",
        json!({
            "sequence_number": 2,
            "output_index": 0,
            "item": {
                "type": "custom_tool_call",
                "id": "ctc_1",
                "metadata": {"turn_id": "turn-1"},
                "internal_chat_message_metadata_passthrough": {"turn_id": "turn-1"},
                "call_id": "call_custom_1",
                "name": "exec",
                "input": "",
                "status": "in_progress"
            }
        }),
    ));
    for (offset, piece) in pieces.iter().enumerate() {
        script.push_str(&sse_event_frame(
            "response.custom_tool_call_input.delta",
            json!({
                "sequence_number": 3 + offset as u64,
                "item_id": "ctc_1",
                "output_index": 0,
                "delta": piece,
                "obfuscation": format!("opaque-{offset}")
            }),
        ));
    }
    script.push_str(&sse_event_frame(
        "response.custom_tool_call_input.done",
        json!({
            "sequence_number": 6,
            "item_id": "ctc_1",
            "output_index": 0,
            "input": raw_input
        }),
    ));
    script.push_str(&sse_event_frame(
        "response.output_item.done",
        json!({
            "sequence_number": 7,
            "output_index": 0,
            "item": custom_item("ctc_1", "call_custom_1", raw_input)
        }),
    ));
    script.push_str(&sse_event_frame(
        "response.completed",
        json!({
            "sequence_number": 8,
            "response": {
                "id": "resp_custom_tools",
                "object": "response",
                "status": "completed",
                "output": [custom_item("ctc_1", "call_custom_1", raw_input)]
            }
        }),
    ));
    script
}

#[tokio::test]
async fn codex_native_custom_tools_restore_token_across_stream_representations() {
    let logs = install_global_log_capture();
    let token = restored_token();
    assert!(token.starts_with("__PKV_"));
    let raw_input = format!(
        "const r = await tools.exec_command({{\"cmd\":\"echo {token} 42\"}});\n"
    );
    let expected = raw_input.replace(&token, REVERSIBLE_ORIGINAL);
    let token_start = raw_input.find(&token).expect("token in input");
    let first_cut = token_start + token.len() / 3;
    let second_cut = token_start + token.len() * 2 / 3;
    let pieces = [
        &raw_input[..first_cut],
        &raw_input[first_cut..second_cut],
        &raw_input[second_cut..],
    ];
    let script = custom_script(&raw_input, pieces);

    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![CodexProviderResponse::SseChunks {
        chunks: vec![script],
        abort: false,
    }])
    .await;
    let mut options = CodexAppOptions::new(&provider.base_url, metrics);
    options.output_sanitization = true;
    options.rehydration_key = Some(REHYDRATION_KEY.to_string());
    options.strict_rules = vec![custom_rule(
        REVERSIBLE_ORIGINAL,
        PolicyAction::Replace,
        Some("[PKV_TOKEN]"),
    )];
    let app = codex_app(options).await;

    let request = stream_codex_request(
        "req-custom-tools",
        "oauth-custom-tools",
        "acct-custom-tools",
        json!({
            "model": NATIVE_MODEL,
            "stream": true,
            "input": format!("run {REVERSIBLE_ORIGINAL}")
        }),
    );
    let response = send_router(&app, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );
    let body = read_data_stream(response.into_body().into_data_stream()).await;
    let events = sse_events(&body);
    let types: Vec<&str> = events
        .iter()
        .filter_map(|event| event["type"].as_str())
        .collect();
    assert_eq!(
        types,
        vec![
            "response.created",
            "response.output_item.added",
            "response.custom_tool_call_input.delta",
            "response.custom_tool_call_input.delta",
            "response.custom_tool_call_input.delta",
            "response.custom_tool_call_input.done",
            "response.output_item.done",
            "response.completed",
        ]
    );
    assert_eq!(events[1]["item"]["input"], "");
    assert_eq!(events[1]["item"]["metadata"]["turn_id"], "turn-1");
    let mut deltas = String::new();
    for (offset, event) in events[2..5].iter().enumerate() {
        assert_eq!(event["obfuscation"], format!("opaque-{offset}"));
        deltas.push_str(event["delta"].as_str().expect("delta string"));
    }
    assert_eq!(deltas, expected);
    assert_eq!(events[5]["input"], expected);
    assert_eq!(events[6]["item"]["input"], expected);
    assert_eq!(events[6]["item"]["call_id"], "call_custom_1");
    assert_eq!(events[6]["item"]["name"], "exec");
    assert_eq!(events[7]["response"]["output"][0]["input"], expected);
    assert_eq!(events[7]["response"]["status"], "completed");
    assert!(body.contains(REVERSIBLE_ORIGINAL));
    assert!(!body.contains("__PKV_"), "unrestored token leaked: {body}");

    let captured = provider.captured_requests().await;
    assert_eq!(captured.len(), 1);
    let dispatched = captured[0].json_body();
    assert_eq!(dispatched["input"], format!("run {token}"));
    assert!(!dispatched.to_string().contains(REVERSIBLE_ORIGINAL));

    let audit = wait_terminal_audit(&logs, "req-custom-tools").await;
    assert_eq!(audit["fields"]["terminal_outcome"], "complete");
    provider.shutdown().await;
}
