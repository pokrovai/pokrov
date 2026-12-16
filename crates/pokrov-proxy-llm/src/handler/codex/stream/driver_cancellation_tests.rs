//! Cancellation tests for in-flight native stream evaluation.

use std::sync::Arc;

use futures_util::{FutureExt, StreamExt};
use pokrov_core::{rehydrate::RehydrationMap, types::PolicyAction};
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::json;

use crate::{
    handler::codex::{
        test_support::{custom_rule, rule_engine, single_event},
        NativeOutputPolicy,
    },
    redaction::SecretScrubber,
};

use super::driver_tests::{event_frame, stream_with_limit, SourceGate};

fn slow_policy(rules: usize) -> NativeOutputPolicy {
    let rules = (0..rules)
        .map(|index| {
            custom_rule(
                &format!("custom.slow_{index}"),
                &format!("SLOW-{index}"),
                PolicyAction::Redact,
                None,
            )
        })
        .collect();
    NativeOutputPolicy {
        evaluator: Arc::new(rule_engine(rules, None)),
        request_id: "req-codex-cancel".to_string(),
        profile_id: "strict".to_string(),
        enabled: true,
        scrubber: SecretScrubber::default(),
        rehydration: RehydrationMap::new(),
    }
}

#[tokio::test]
async fn codex_stream_cancellation_during_terminal_evaluation_is_client_dropped() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let completed = event_frame(
        "response.completed",
        json!({
            "sequence_number": 1,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "completed",
                "output": [{
                    "id": "msg_1", "type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": "x".repeat(256 * 1024)}]
                }]
            }
        }),
    );
    let limit = completed.len() + 1024;
    let (mut stream, receiver) =
        stream_with_limit(vec![completed], gate, slow_policy(16), &metrics, limit);
    let polled = stream.next().now_or_never();
    assert!(polled.is_none(), "terminal evaluation must still be in flight");
    drop(stream);
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("client_dropped"));
}
