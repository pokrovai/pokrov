//! Native Codex request custom tool call and namespace tool input tests.

use std::sync::Arc;

use pokrov_core::SanitizationEngine;
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};

use crate::{
    errors::LLMProxyError,
    handler::LLMProxyHandler,
    types::CodexEndpoint,
};

use super::test_support::{
    audit_for, custom_rule, native_handler, prepare_request, rule_engine, single_event,
};

const REQUEST_ID: &str = "req-codex-input-custom";
const SENTINEL: &str = "SECRET-123";

fn custom_payload() -> Value {
    json!({
        "model": "gpt-5.4",
        "stream": false,
        "input": [
            {
                "type": "message", "role": "user",
                "content": "hello SECRET-123"
            },
            {
                "type": "custom_tool_call",
                "id": "ctc_keep_1",
                "call_id": "call_keep_1",
                "name": "exec_item_keep",
                "input": "const q = \"SECRET-123\"; let ok = true;"
            },
            {
                "type": "custom_tool_call_output",
                "call_id": "call_keep_1",
                "output": "plain SECRET-123 result"
            },
            {
                "type": "custom_tool_call_output",
                "call_id": "call_keep_1",
                "output": [
                    {"type": "input_text", "text": "array SECRET-123 result"}
                ]
            },
            {
                "type": "additional_tools",
                "role": "developer",
                "tools": [{
                    "type": "namespace",
                    "name": "functions_keep",
                    "description": "namespace desc SECRET-123",
                    "tools": [
                        {
                            "type": "function",
                            "name": "wait_keep",
                            "description": "wait desc SECRET-123",
                            "parameters": {
                                "type": "object",
                                "properties": {
                                    "cell_id": {
                                        "type": "string",
                                        "description": "cell SECRET-123",
                                        "example": "{\"type\":\"function_call\",\"arguments\":\"SECRET-123\"}"
                                    }
                                }
                            }
                        },
                        {
                            "type": "custom",
                            "name": "exec_tool_keep",
                            "description": "custom desc SECRET-123",
                            "format": {
                                "type": "grammar",
                                "definition": "start: SECRET-123"
                            }
                        }
                    ]
                }]
            }
        ],
        "tools": [{
            "type": "namespace",
            "name": "clock_keep",
            "description": "clock desc SECRET-123",
            "tools": [{
                "type": "function",
                "name": "now_keep",
                "description": "now desc SECRET-123",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "tz": {
                            "type": "string",
                            "description": "tz SECRET-123"
                        }
                    }
                }
            }]
        }]
    })
}

fn handler_with_engine(engine: SanitizationEngine) -> LLMProxyHandler {
    native_handler(
        "http://127.0.0.1:9",
        Some(engine),
        false,
        Arc::new(RuntimeMetricsRegistry::default()),
    )
}

fn marker_engine() -> SanitizationEngine {
    rule_engine(
        vec![custom_rule(
            "custom.input_marker",
            SENTINEL,
            pokrov_core::types::PolicyAction::Replace,
            Some("[PKV_TOKEN]"),
        )],
        Some("codex-custom-input-key"),
    )
}

#[test]
fn codex_input_sanitizes_custom_tool_calls_and_namespace_tools() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let handler = handler_with_engine(marker_engine());
    let (mut audit, _receiver) = audit_for(&metrics, REQUEST_ID, CodexEndpoint::Responses);
    let prepared = prepare_request(
        &handler,
        &mut audit,
        REQUEST_ID,
        CodexEndpoint::Responses,
        custom_payload(),
    )
    .expect("custom tool call request should prepare");
    let payload = &prepared.payload;
    let token = |value: &Value| -> bool {
        value
            .as_str()
            .is_some_and(|text| text.contains("__PKV_") && !text.contains(SENTINEL))
    };
    assert_eq!(payload["model"], "gpt-5.4");
    assert_eq!(payload["input"][1]["type"], "custom_tool_call");
    assert_eq!(payload["input"][1]["id"], "ctc_keep_1");
    assert_eq!(payload["input"][1]["call_id"], "call_keep_1");
    assert_eq!(payload["input"][1]["name"], "exec_item_keep");
    assert!(token(&payload["input"][1]["input"]), "freeform input must stay a string leaf");
    assert!(payload["input"][1]["input"]
        .as_str()
        .expect("input string")
        .contains("let ok = true;"));
    assert_eq!(payload["input"][2]["type"], "custom_tool_call_output");
    assert_eq!(payload["input"][2]["call_id"], "call_keep_1");
    assert!(token(&payload["input"][2]["output"]));
    assert_eq!(payload["input"][3]["output"][0]["type"], "input_text");
    assert!(token(&payload["input"][3]["output"][0]["text"]));

    let additional = &payload["input"][4];
    assert_eq!(additional["type"], "additional_tools");
    assert_eq!(additional["role"], "developer");
    let namespace = &additional["tools"][0];
    assert_eq!(namespace["type"], "namespace");
    assert_eq!(namespace["name"], "functions_keep");
    assert!(token(&namespace["description"]));
    let wait = &namespace["tools"][0];
    assert_eq!(wait["type"], "function");
    assert_eq!(wait["name"], "wait_keep");
    assert!(token(&wait["description"]));
    assert!(token(&wait["parameters"]["properties"]["cell_id"]["description"]));
    let example = &wait["parameters"]["properties"]["cell_id"]["example"];
    assert!(token(example));
    assert!(example.as_str().expect("example").starts_with("{\"type\":\"function_call\""));
    let custom_tool = &namespace["tools"][1];
    assert_eq!(custom_tool["type"], "custom");
    assert_eq!(custom_tool["name"], "exec_tool_keep");
    assert!(token(&custom_tool["description"]));
    assert!(token(&custom_tool["format"]["definition"]));

    let clock = &payload["tools"][0];
    assert_eq!(clock["type"], "namespace");
    assert_eq!(clock["name"], "clock_keep");
    assert!(token(&clock["description"]));
    let now = &clock["tools"][0];
    assert_eq!(now["type"], "function");
    assert_eq!(now["name"], "now_keep");
    assert!(token(&now["description"]));
    assert!(token(&now["parameters"]["properties"]["tz"]["description"]));
    assert_eq!(prepared.rehydration.spans_total(), 13);
    assert!(!payload.to_string().contains(SENTINEL));
}

#[test]
fn codex_input_blocks_custom_and_namespace_structural_mutation() {
    let cases = [
        "custom_tool_call",
        "ctc_keep_1",
        "call_keep_1",
        "exec_item_keep",
        "functions_keep",
        "namespace",
        "wait_keep",
        "exec_tool_keep",
        "clock_keep",
        "now_keep",
    ];
    for case in cases {
        let metrics = Arc::new(RuntimeMetricsRegistry::default());
        let engine = rule_engine(
            vec![custom_rule(
                "custom.structural",
                case,
                pokrov_core::types::PolicyAction::Redact,
                None,
            )],
            None,
        );
        let handler = handler_with_engine(engine);
        let (mut audit, receiver) = audit_for(&metrics, REQUEST_ID, CodexEndpoint::Responses);
        let result = prepare_request(
            &handler,
            &mut audit,
            REQUEST_ID,
            CodexEndpoint::Responses,
            custom_payload(),
        );
        let error = result.err().unwrap_or_else(|| panic!("{case} must fail closed"));
        assert!(
            matches!(error, LLMProxyError::PolicyBlocked { .. }),
            "{case}: unexpected error {error:?}"
        );
        assert_eq!(error.code().as_str(), "policy_blocked", "{case}");
        let (event, outcome) = single_event(receiver);
        assert_eq!(outcome, Some("input_blocked"), "{case}");
        assert!(event.blocked, "{case}");
    }

    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let shifting = handler_with_engine(rule_engine(
        vec![custom_rule(
            "custom.free",
            "let ok = true;",
            pokrov_core::types::PolicyAction::Replace,
            Some("[REPLACED]"),
        )],
        None,
    ));
    let (mut audit, _receiver) = audit_for(&metrics, REQUEST_ID, CodexEndpoint::Responses);
    let prepared = prepare_request(
        &shifting,
        &mut audit,
        REQUEST_ID,
        CodexEndpoint::Responses,
        custom_payload(),
    )
    .expect("free-form custom input changes are not structural");
    assert_eq!(
        prepared.payload["input"][1]["input"],
        "const q = \"SECRET-123\"; [REPLACED]"
    );
}
