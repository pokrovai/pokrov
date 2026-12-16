use std::{collections::BTreeMap, sync::Arc};

use pokrov_core::types::{CustomRule, DetectionCategory, PolicyAction};
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};

use crate::{
    codex_test_support::{
        codex_app, read_data_stream, send_router, sse_created, sse_event_frame, sse_events,
        start_codex_provider, stream_codex_request, wait_terminal_audit, CodexAppOptions,
        CodexProviderResponse, BLOCKED_MARKER, NATIVE_MODEL,
    },
    llm_proxy_test_support::install_global_log_capture,
};

const A_FULL: &str = r#"{"q":"caf\u00e9 \"split\"","n":1}"#;
const B_FULL: &str = r#"{"path":"dir/file","quote":"say \"hi\""}"#;

fn call_added(sequence: u64, index: u64, item_id: &str, call_id: &str, name: &str) -> String {
    sse_event_frame(
        "response.output_item.added",
        json!({
            "sequence_number": sequence,
            "output_index": index,
            "item": {
                "id": item_id,
                "type": "function_call",
                "call_id": call_id,
                "name": name,
                "arguments": ""
            }
        }),
    )
}

fn call_delta(sequence: u64, index: u64, item_id: &str, delta: &str) -> String {
    sse_event_frame(
        "response.function_call_arguments.delta",
        json!({
            "sequence_number": sequence,
            "item_id": item_id,
            "output_index": index,
            "delta": delta
        }),
    )
}

fn call_done(sequence: u64, index: u64, item_id: &str, arguments: &str) -> String {
    sse_event_frame(
        "response.function_call_arguments.done",
        json!({
            "sequence_number": sequence,
            "item_id": item_id,
            "output_index": index,
            "arguments": arguments
        }),
    )
}

fn call_item(item_id: &str, call_id: &str, name: &str, arguments: &str) -> Value {
    json!({
        "id": item_id,
        "type": "function_call",
        "call_id": call_id,
        "name": name,
        "arguments": arguments
    })
}

fn call_item_done(
    sequence: u64,
    index: u64,
    item_id: &str,
    call_id: &str,
    name: &str,
    arguments: &str,
) -> String {
    sse_event_frame(
        "response.output_item.done",
        json!({
            "sequence_number": sequence,
            "output_index": index,
            "item": call_item(item_id, call_id, name, arguments)
        }),
    )
}

fn completed(sequence: u64, id: &str, output: Value) -> String {
    sse_event_frame(
        "response.completed",
        json!({
            "sequence_number": sequence,
            "response": {"id": id, "object": "response", "status": "completed", "output": output}
        }),
    )
}

fn stream_request(request_id: &str) -> axum::http::Request<axum::body::Body> {
    stream_codex_request(
        request_id,
        "oauth-tools",
        "acct-tools",
        json!({"model": NATIVE_MODEL, "stream": true, "input": "run tools"}),
    )
}

async fn run_script(
    app: &axum::Router,
    request_id: &str,
) -> (String, Vec<Value>) {
    let response = send_router(app, stream_request(request_id)).await;
    let text = read_data_stream(response.into_body().into_data_stream()).await;
    let events = sse_events(&text);
    (text, events)
}

fn collect_forms(events: &[Value]) -> BTreeMap<String, Vec<String>> {
    let mut forms: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for event in events {
        match event["type"].as_str().unwrap_or_default() {
            "response.function_call_arguments.delta" => {
                let item_id = event["item_id"].as_str().expect("delta item_id");
                forms
                    .entry(format!("delta:{item_id}"))
                    .or_default()
                    .push(event["delta"].as_str().expect("delta string").to_string());
            }
            "response.function_call_arguments.done" => {
                let item_id = event["item_id"].as_str().expect("done item_id");
                forms
                    .entry(format!("done:{item_id}"))
                    .or_default()
                    .push(event["arguments"].as_str().expect("done arguments").to_string());
            }
            "response.output_item.done" => {
                let item = &event["item"];
                if item["type"] == "function_call" {
                    let item_id = item["id"].as_str().expect("item id");
                    forms
                        .entry(format!("item_done:{item_id}"))
                        .or_default()
                        .push(
                            item["arguments"]
                                .as_str()
                                .expect("item done arguments")
                                .to_string(),
                        );
                }
            }
            "response.completed" => {
                if let Some(output) = event["response"]["output"].as_array() {
                    for item in output {
                        if item["type"] == "function_call" {
                            let item_id = item["id"].as_str().expect("terminal item id");
                            forms
                                .entry(format!("completed:{item_id}"))
                                .or_default()
                                .push(
                                    item["arguments"]
                                        .as_str()
                                        .expect("terminal arguments")
                                        .to_string(),
                                );
                        }
                    }
                }
            }
            _ => {}
        }
    }
    forms
}

fn assert_all_forms_match(
    forms: &BTreeMap<String, Vec<String>>,
    item_id: &str,
    expected_string: &str,
    expected_tree: &Value,
) {
    for form in ["delta", "done", "item_done", "completed"] {
        let key = format!("{form}:{item_id}");
        let values = forms.get(&key).unwrap_or_else(|| panic!("missing form {key}"));
        let joined = values.concat();
        assert_eq!(joined, expected_string, "form {key} differs from approved arguments");
        let tree: Value = serde_json::from_str(&joined).expect("arguments remain valid JSON");
        assert_eq!(&tree, expected_tree, "tree mismatch in form {key}");
    }
}

#[tokio::test]
async fn codex_native_tools_parallel_calls_and_terminal_snapshots() {
    let logs = install_global_log_capture();

    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let mut script = String::new();
    script.push_str(&sse_created(1, "resp_tools_parallel"));
    script.push_str(&call_added(2, 0, "fc_a", "call_a", "alpha"));
    script.push_str(&call_added(3, 1, "fc_b", "call_b", "beta"));
    script.push_str(&call_delta(4, 0, "fc_a", "{\"q\":\"caf\\"));
    script.push_str(&call_delta(5, 1, "fc_b", "{\"path\":\"dir/"));
    script.push_str(&call_delta(6, 0, "fc_a", "u00e9 \\\"spl"));
    script.push_str(&call_delta(7, 1, "fc_b", "file\",\"quote\":\"say \\\"h"));
    script.push_str(&call_delta(8, 0, "fc_a", "it\\\"\",\"n\":1}"));
    script.push_str(&call_delta(9, 1, "fc_b", "i\\\"\"}"));
    script.push_str(&call_done(10, 0, "fc_a", A_FULL));
    script.push_str(&call_done(11, 1, "fc_b", B_FULL));
    script.push_str(&call_item_done(12, 0, "fc_a", "call_a", "alpha", A_FULL));
    script.push_str(&call_item_done(13, 1, "fc_b", "call_b", "beta", B_FULL));
    script.push_str(&completed(
        14,
        "resp_tools_parallel",
        json!([
            call_item("fc_a", "call_a", "alpha", A_FULL),
            call_item("fc_b", "call_b", "beta", B_FULL)
        ]),
    ));
    let provider = start_codex_provider(vec![
        CodexProviderResponse::SseChunks {
            chunks: vec![script],
            abort: false,
        },
        CodexProviderResponse::SseChunks {
            chunks: vec![{
                let mut blocked = String::new();
                blocked.push_str(&sse_created(1, "resp_tools_blocked"));
                blocked.push_str(&call_added(2, 0, "fc_c", "call_c", "alpha"));
                blocked.push_str(&call_delta(3, 0, "fc_c", "{\"query\":\""));
                blocked.push_str(&call_delta(4, 0, "fc_c", &format!("{BLOCKED_MARKER}\"}}")));
                blocked.push_str(&call_done(
                    5,
                    0,
                    "fc_c",
                    &serde_json::to_string(&json!({"query": BLOCKED_MARKER}))
                        .expect("blocked arguments"),
                ));
                blocked
            }],
            abort: false,
        },
        CodexProviderResponse::SseChunks {
            chunks: vec![{
                let mut conflicting = String::new();
                conflicting.push_str(&sse_created(1, "resp_tools_conflict"));
                conflicting.push_str(&call_added(2, 0, "fc_d", "call_d", "alpha"));
                conflicting.push_str(&call_delta(3, 0, "fc_d", "{\"query\":\"approved\"}"));
                conflicting.push_str(&call_done(4, 0, "fc_d", "{\"query\":\"approved\"}"));
                conflicting.push_str(&call_item_done(
                    5,
                    0,
                    "fc_d",
                    "call_d",
                    "alpha",
                    "{\"query\":\"approved\"}",
                ));
                conflicting.push_str(&completed(
                    6,
                    "resp_tools_conflict",
                    json!([
                        call_item("fc_d", "call_d", "alpha", "{\"query\":\"conflicting\"}")
                    ]),
                ));
                conflicting
            }],
            abort: false,
        },
    ])
    .await;
    let mut options = CodexAppOptions::new(&provider.base_url, metrics);
    options.output_sanitization = true;
    options.strict_rules = vec![CustomRule {
        rule_id: "custom.tools_mask".to_string(),
        category: DetectionCategory::Custom,
        pattern: "split".to_string(),
        action: PolicyAction::Replace,
        priority: 100,
        replacement_template: Some("[MASKED]".to_string()),
        enabled: true,
        deterministic: None,
    }];
    let app = codex_app(options).await;

    let (parallel_text, parallel_events) = run_script(&app, "req-tools-parallel").await;
    assert!(!parallel_text.contains("split"));
    assert!(!parallel_text.contains(BLOCKED_MARKER));
    assert_eq!(
        parallel_events.last().expect("terminal event")["type"],
        "response.completed"
    );
    let expected_a = json!({"q": "café \"[MASKED]\"", "n": 1});
    let expected_b = json!({"path": "dir/file", "quote": "say \"hi\""});
    let expected_a_string = serde_json::to_string(&expected_a).expect("expected A");
    let expected_b_string = serde_json::to_string(&expected_b).expect("expected B");
    let forms = collect_forms(&parallel_events);
    assert_all_forms_match(&forms, "fc_a", &expected_a_string, &expected_a);
    assert_all_forms_match(&forms, "fc_b", &expected_b_string, &expected_b);
    let audit = wait_terminal_audit(&logs, "req-tools-parallel").await;
    assert_eq!(audit["fields"]["terminal_outcome"], "complete");

    let (blocked_text, blocked_events) = run_script(&app, "req-tools-blocked").await;
    assert!(!blocked_text.contains(BLOCKED_MARKER));
    assert!(!blocked_text.contains("function_call_arguments.delta"));
    let blocked_last = blocked_events.last().expect("blocked terminal event");
    assert_eq!(blocked_last["type"], "response.failed");
    assert_eq!(blocked_last["response"]["status"], "failed");
    assert_eq!(blocked_last["response"]["error"]["code"], "policy_blocked");
    let blocked_forms = collect_forms(&blocked_events);
    for values in blocked_forms.values() {
        for value in values {
            assert!(
                serde_json::from_str::<Value>(value).is_err(),
                "blocked arguments became executable: {value}"
            );
        }
    }
    let audit = wait_terminal_audit(&logs, "req-tools-blocked").await;
    assert_eq!(audit["fields"]["terminal_outcome"], "policy_blocked");

    let (conflict_text, conflict_events) = run_script(&app, "req-tools-conflict").await;
    assert!(!conflict_text.contains("conflicting"));
    assert!(!conflict_text.contains("\"type\":\"response.completed\""));
    let conflict_last = conflict_events.last().expect("conflict terminal event");
    assert_eq!(conflict_last["type"], "response.failed");
    assert_eq!(conflict_last["response"]["error"]["code"], "upstream_error");
    let conflict_forms = collect_forms(&conflict_events);
    let approved_tree = json!({"query": "approved"});
    let approved_string = serde_json::to_string(&approved_tree).expect("approved");
    for (key, values) in &conflict_forms {
        let joined = values.concat();
        assert_eq!(joined, approved_string, "conflicting form {key} escaped approval");
    }
    let audit = wait_terminal_audit(&logs, "req-tools-conflict").await;
    assert_eq!(audit["fields"]["terminal_outcome"], "invalid_frame");

    assert_eq!(provider.request_count(), 3);
    provider.shutdown().await;
}
