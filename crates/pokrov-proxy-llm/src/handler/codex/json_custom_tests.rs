//! Native Codex JSON and compact custom tool call output tests.

use std::sync::Arc;

use pokrov_core::types::PolicyAction;
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};

use crate::types::{CodexEndpoint, LLMProxyBody};

use super::{
    test_support::{
        custom_rule, handle_native_json, marker_engine, native_handler, native_response_body,
        request_payload, spawn_responding_provider, token_from_payload, ResponseScript,
        CORPORATE_SECRET,
    },
};

const MARKER: &str = "SECRET-123";
const OAUTH_SENTINEL: &str = "oauth-json-sentinel-4c1a";
const ACCOUNT_SENTINEL: &str = "account-json-sentinel-9e2b";

fn custom_output(token: &str) -> Value {
    json!({
        "id": "ctc_1",
        "type": "custom_tool_call",
        "call_id": "call_1",
        "name": "exec",
        "input": format!(
            "const r = \"{token} maskme {OAUTH_SENTINEL} {ACCOUNT_SENTINEL} {CORPORATE_SECRET}\";"
        ),
        "status": "completed"
    })
}

fn expected_input() -> String {
    format!(
        "const r = \"{MARKER} [MASKED] [REDACTED] [REDACTED] [REDACTED]\";"
    )
}

#[tokio::test]
async fn codex_json_custom_tool_call_input_scrubs_policies_and_restores() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = spawn_responding_provider(|request| {
        let token = token_from_payload(&request.json_body());
        let body = native_response_body(
            "resp_custom_json",
            "response",
            "completed",
            json!([custom_output(&token)]),
        );
        ResponseScript::json(body.to_string())
    });
    let rules = vec![custom_rule(
        "custom.mask",
        "maskme",
        PolicyAction::Replace,
        Some("[MASKED]"),
    )];
    let handler = native_handler(
        &provider.base_url,
        Some(marker_engine(rules)),
        true,
        metrics.clone(),
    );
    let (result, (event, outcome)) = handle_native_json(
        &handler,
        &metrics,
        "req-custom-json",
        CodexEndpoint::Responses,
        request_payload(&format!("hello {MARKER}")),
        OAUTH_SENTINEL,
        ACCOUNT_SENTINEL,
    )
    .await;
    let response = result.expect("custom tool call response should succeed");
    let LLMProxyBody::Json(body) = response.body else {
        panic!("native response must be JSON");
    };
    let item = &body["output"][0];
    assert_eq!(item["type"], "custom_tool_call");
    assert_eq!(item["input"], expected_input());
    assert_eq!(item["id"], "ctc_1");
    assert_eq!(item["call_id"], "call_1");
    assert_eq!(item["name"], "exec");
    let serialized = body.to_string();
    assert!(!serialized.contains("maskme"));
    assert!(!serialized.contains(OAUTH_SENTINEL));
    assert!(!serialized.contains(ACCOUNT_SENTINEL));
    assert!(!serialized.contains(CORPORATE_SECRET));
    assert!(!serialized.contains("__PKV_"));
    assert_eq!(outcome, Some("complete"));
    assert_eq!(event.endpoint, "/backend-api/codex/responses");
    assert_eq!(event.upstream_status, Some(200));
    assert!(event.rehydrated_tokens_total >= 1);
    assert!(!event.blocked);

    let compact_provider = spawn_responding_provider(|request| {
        let token = token_from_payload(&request.json_body());
        let body = native_response_body(
            "resp_custom_compact",
            "response.compaction",
            "completed",
            json!([custom_output(&token)]),
        );
        ResponseScript::json(body.to_string())
    });
    let compact_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let compact_handler = native_handler(
        &compact_provider.base_url,
        Some(marker_engine(vec![custom_rule(
            "custom.mask",
            "maskme",
            PolicyAction::Replace,
            Some("[MASKED]"),
        )])),
        true,
        compact_metrics.clone(),
    );
    let (result, (event, outcome)) = handle_native_json(
        &compact_handler,
        &compact_metrics,
        "req-custom-compact",
        CodexEndpoint::Compact,
        request_payload(&format!("hello {MARKER}")),
        OAUTH_SENTINEL,
        ACCOUNT_SENTINEL,
    )
    .await;
    let response = result.expect("compact custom tool call response should succeed");
    let LLMProxyBody::Json(body) = response.body else {
        panic!("compact response must be JSON");
    };
    assert_eq!(body["object"], "response.compaction");
    assert_eq!(body["output"][0]["input"], expected_input());
    assert_eq!(outcome, Some("complete"));
    assert_eq!(event.endpoint, "/backend-api/codex/responses/compact");
    assert!(!event.blocked);
}

#[tokio::test]
async fn codex_json_custom_tool_call_structural_changes_fail_closed() {
    let provider = spawn_responding_provider(|request| {
        let token = token_from_payload(&request.json_body());
        let body = native_response_body(
            "resp_custom_structure",
            "response",
            "completed",
            json!([custom_output(&token)]),
        );
        ResponseScript::json(body.to_string())
    });
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let modifying = native_handler(
        &provider.base_url,
        Some(marker_engine(vec![custom_rule(
            "custom.rename",
            "exec",
            PolicyAction::Replace,
            Some("renamed"),
        )])),
        true,
        metrics.clone(),
    );
    let (result, (event, outcome)) = handle_native_json(
        &modifying,
        &metrics,
        "req-custom-structure-policy",
        CodexEndpoint::Responses,
        request_payload(&format!("hello {MARKER}")),
        OAUTH_SENTINEL,
        ACCOUNT_SENTINEL,
    )
    .await;
    let error = result.err().expect("policy structural change must fail closed");
    assert_eq!(error.code().as_str(), "policy_blocked");
    assert_eq!(outcome, Some("policy_blocked"));
    assert_eq!(event.endpoint, "/backend-api/codex/responses");

    let credential_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let credential_provider = spawn_responding_provider(|_| {
        let body = native_response_body(
            "resp_custom_structure_cred",
            "response",
            "completed",
            json!([{
                "id": "ctc_1",
                "type": "custom_tool_call",
                "call_id": "call-credential-structural",
                "name": "exec",
                "input": "const r = 1;",
                "status": "completed"
            }]),
        );
        ResponseScript::json(body.to_string())
    });
    let credential_handler = native_handler(
        &credential_provider.base_url,
        Some(marker_engine(Vec::new())),
        true,
        credential_metrics.clone(),
    );
    let (result, (event, outcome)) = handle_native_json(
        &credential_handler,
        &credential_metrics,
        "req-custom-structure-credential",
        CodexEndpoint::Responses,
        request_payload(&format!("hello {MARKER}")),
        "call-credential-structural",
        ACCOUNT_SENTINEL,
    )
    .await;
    let error = result
        .err()
        .expect("credential corruption of a structural field must fail closed");
    assert_eq!(error.code().as_str(), "upstream_error");
    assert_eq!(outcome, Some("provider_failed"));
    assert_eq!(event.endpoint, "/backend-api/codex/responses");
}
