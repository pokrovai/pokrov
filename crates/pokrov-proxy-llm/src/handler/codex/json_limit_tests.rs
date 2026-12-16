//! Native Codex JSON response caps and bounded restoration tests.

use std::sync::Arc;

use pokrov_core::types::PolicyAction;
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::json;

use crate::types::CodexEndpoint;

use super::test_support::{
    allow_engine, assert_single_dispatch, custom_rule, handle_native_json, marker_engine,
    message_output, native_handler, native_handler_with_limit, native_response_body,
    request_payload, spawn_responding_provider, token_from_payload, ResponseScript,
};

const REQUEST_ID: &str = "req-codex-json-limit";

#[tokio::test]
async fn codex_json_rejects_oversized_upstream_body_without_provider_content() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let sentinel = "oversized-provider-body-sentinel-4d1a";
    let provider = spawn_responding_provider(move |_request| {
        let body = native_response_body(
            "resp_oversized_json",
            "response",
            "completed",
            json!([message_output(&format!("{sentinel} {}", "B".repeat(3000)))]),
        );
        ResponseScript::json(body.to_string())
    });
    let handler = native_handler_with_limit(
        &provider.base_url,
        Some(allow_engine()),
        true,
        metrics.clone(),
        512,
    );
    let (result, (event, outcome)) = handle_native_json(
        &handler,
        &metrics,
        REQUEST_ID,
        CodexEndpoint::Responses,
        request_payload("hello"),
        "oauth-body-limit",
        "account-body-limit",
    )
    .await;
    let Err(error) = result else {
        panic!("oversized native JSON body must be rejected");
    };
    assert_eq!(error.code().as_str(), "upstream_error");
    assert!(!format!("{error}").contains(sentinel));
    assert_eq!(outcome, Some("input_limit"));
    assert_eq!(event.upstream_status, Some(200));
    assert_single_dispatch(
        &provider,
        "/responses",
        "oauth-body-limit",
        "account-body-limit",
    );
}

#[tokio::test]
async fn codex_json_rejects_marker_echo_restoration_overflow() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let rules = vec![custom_rule(
        "custom.long_fragment",
        "LONG-[A-Z0-9]+",
        PolicyAction::Replace,
        Some("[PKV_TOKEN]"),
    )];
    let provider = spawn_responding_provider(|request| {
        let token = token_from_payload(&request.json_body());
        let body = native_response_body(
            "resp_restore_overflow",
            "response",
            "completed",
            json!([message_output(&token.repeat(120))]),
        );
        ResponseScript::json(body.to_string())
    });
    let handler = native_handler(
        &provider.base_url,
        Some(marker_engine(rules)),
        false,
        metrics.clone(),
    );
    let long_input = format!("hello LONG-{}", "A".repeat(2000));
    let (result, (event, outcome)) = handle_native_json(
        &handler,
        &metrics,
        REQUEST_ID,
        CodexEndpoint::Responses,
        request_payload(&long_input),
        "oauth-restore-limit",
        "account-restore-limit",
    )
    .await;
    let Err(error) = result else {
        panic!("marker echo restoration must fail closed");
    };
    assert_eq!(error.code().as_str(), "upstream_error");
    assert!(format!("{error}").contains("native response exceeded output growth budget"));
    assert_eq!(outcome, Some("input_limit"));
    assert_eq!(event.upstream_status, Some(200));
}
