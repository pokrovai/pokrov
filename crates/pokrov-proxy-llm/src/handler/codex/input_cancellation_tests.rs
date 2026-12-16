//! Cancellation tests for in-flight native input preparation.

use std::sync::Arc;

use futures_util::FutureExt;
use pokrov_config::UpstreamAuthMode;
use pokrov_core::types::PolicyAction;
use pokrov_metrics::registry::RuntimeMetricsRegistry;

use crate::{
    handler::codex::test_support::{
        audit_for, credentials, custom_rule, native_handler, request_payload, rule_engine,
        single_event,
    },
    types::{CodexEndpoint, CodexRequestAuth},
};

#[tokio::test]
async fn codex_input_cancellation_during_evaluation_records_client_drop() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let rules = (0..16)
        .map(|index| {
            custom_rule(
                &format!("custom.slow_{index}"),
                &format!("SLOW-{index}"),
                PolicyAction::Redact,
                None,
            )
        })
        .collect();
    let handler = native_handler(
        "http://127.0.0.1:1",
        Some(rule_engine(rules, None)),
        true,
        metrics.clone(),
    );
    let payload = request_payload(&"x".repeat(256 * 1024));
    let (audit, receiver) = audit_for(&metrics, "req-prep-cancel", CodexEndpoint::Responses);
    let mut pending = Box::pin(handler.handle_codex(
        "req-prep-cancel".to_string(),
        CodexEndpoint::Responses,
        payload,
        "strict",
        UpstreamAuthMode::Passthrough,
        Some(CodexRequestAuth::Passthrough(credentials(
            "oauth-prep-cancel",
            "acct-prep-cancel",
        ))),
        http::HeaderMap::new(),
        audit,
    ));
    assert!(
        pending.as_mut().now_or_never().is_none(),
        "input evaluation must still be in flight"
    );
    drop(pending);
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("client_dropped"));
}
