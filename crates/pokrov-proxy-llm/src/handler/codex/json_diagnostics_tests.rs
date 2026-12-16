//! Native JSON envelope diagnostic sanitization tests.

use std::sync::Arc;

use pokrov_core::types::PolicyAction;
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::json;

use crate::{
    handler::codex::test_support::{
        custom_rule, handle_native_json, native_handler, request_payload, rule_engine,
        spawn_scripted_provider, ResponseScript,
    },
    types::{CodexEndpoint, LLMProxyBody},
};

use super::provider_error::SAFE_FAILED_MESSAGE;

#[tokio::test]
async fn codex_json_diagnostics_are_fixed_allowlisted_and_inserted_after_policy() {
    let provider = spawn_scripted_provider(vec![
        ResponseScript::json(
            json!({
                "id": "resp_incomplete_ok", "object": "response", "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens", "extra": "provider-sentinel-extra"},
                "error": {
                    "code": "server_error",
                    "message": "provider-sentinel-message",
                    "detail": "provider-sentinel-detail"
                },
                "output": []
            })
            .to_string(),
        ),
        ResponseScript::json(
            json!({
                "id": "resp_incomplete_unknown", "object": "response", "status": "incomplete",
                "incomplete_details": {"reason": "provider-sentinel-reason"},
                "output": []
            })
            .to_string(),
        ),
        ResponseScript::json(
            json!({
                "id": "resp_failed", "object": "response", "status": "failed",
                "error": {
                    "code": "server_error",
                    "message": "provider-failed-sentinel",
                    "extra": 7
                },
                "output": []
            })
            .to_string(),
        ),
    ]);
    let rules = vec![
        custom_rule(
            "custom.message",
            "upstream provider reported a failed response",
            PolicyAction::Replace,
            Some("rewritten-message-sentinel"),
        ),
        custom_rule(
            "custom.reason",
            "max_output_tokens",
            PolicyAction::Replace,
            Some("rewritten-reason-sentinel"),
        ),
        custom_rule(
            "custom.code",
            "server_error",
            PolicyAction::Replace,
            Some("rewritten-code-sentinel"),
        ),
    ];
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let handler = native_handler(
        &provider.base_url,
        Some(rule_engine(rules, None)),
        true,
        metrics.clone(),
    );

    let (result, _) = handle_native_json(
        &handler,
        &metrics,
        "req-codex-json-diag-1",
        CodexEndpoint::Responses,
        request_payload("hello"),
        "oauth-diag-1",
        "acct-diag-1",
    )
    .await;
    let response = result.expect("incomplete response remains a native body");
    let LLMProxyBody::Json(body) = response.body else {
        panic!("incomplete response must be JSON");
    };
    let encoded = body.to_string();
    assert!(!encoded.contains("sentinel"), "diagnostics leaked: {encoded}");
    assert!(!encoded.contains("rewritten"), "policy rewrote fixed diagnostics: {encoded}");
    assert_eq!(body["error"]["code"], "server_error");
    assert_eq!(body["error"]["message"], SAFE_FAILED_MESSAGE);
    assert_eq!(body["error"].as_object().expect("error object").len(), 2);
    assert_eq!(body["incomplete_details"], json!({"reason": "max_output_tokens"}));

    let (result, _) = handle_native_json(
        &handler,
        &metrics,
        "req-codex-json-diag-2",
        CodexEndpoint::Responses,
        request_payload("hello"),
        "oauth-diag-2",
        "acct-diag-2",
    )
    .await;
    let response = result.expect("incomplete response remains a native body");
    let LLMProxyBody::Json(body) = response.body else {
        panic!("incomplete response must be JSON");
    };
    assert!(!body.to_string().contains("sentinel"));
    assert_eq!(body["incomplete_details"], json!({}));

    let (result, _) = handle_native_json(
        &handler,
        &metrics,
        "req-codex-json-diag-3",
        CodexEndpoint::Responses,
        request_payload("hello"),
        "oauth-diag-3",
        "acct-diag-3",
    )
    .await;
    let response = result.expect("failed response remains a native body");
    let LLMProxyBody::Json(body) = response.body else {
        panic!("failed response must be JSON");
    };
    let encoded = body.to_string();
    assert!(!encoded.contains("sentinel"), "diagnostics leaked: {encoded}");
    assert!(!encoded.contains("rewritten"));
    assert_eq!(body["status"], "failed");
    assert_eq!(body["error"]["code"], "server_error");
    assert_eq!(body["error"]["message"], SAFE_FAILED_MESSAGE);
    assert_eq!(body["error"].as_object().expect("error object").len(), 2);
}
