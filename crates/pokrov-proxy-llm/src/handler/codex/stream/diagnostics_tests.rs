//! Native SSE terminal diagnostic sanitization tests.

use std::sync::Arc;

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

use super::super::provider_error::SAFE_FAILED_MESSAGE;
use super::driver_tests::{
    collect_body, created, delivered_events, event_frame, policy, stream_for, SourceGate,
};

fn rewriting_policy() -> NativeOutputPolicy {
    let engine = rule_engine(
        vec![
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
        ],
        None,
    );
    NativeOutputPolicy {
        evaluator: Arc::new(engine),
        request_id: "req-codex-diagnostics".to_string(),
        profile_id: "strict".to_string(),
        enabled: true,
        scrubber: SecretScrubber::default(),
        rehydration: RehydrationMap::new(),
    }
}

#[tokio::test]
async fn codex_stream_incomplete_diagnostics_are_sanitized() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let incomplete = event_frame(
        "response.incomplete",
        json!({
            "sequence_number": 2,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "incomplete",
                "incomplete_details": {
                    "reason": "provider-reason-sentinel-91ab",
                    "detail": "provider-detail-sentinel-47cd"
                },
                "error": {
                    "code": "server_error",
                    "message": "provider-message-sentinel-0c3e",
                    "extra": "provider-extra-sentinel-55f1"
                },
                "output": []
            }
        }),
    );
    let (stream, receiver) =
        stream_for(vec![created(1), incomplete], gate, policy(false), &metrics);
    let text = String::from_utf8(collect_body(stream).await).expect("stream is utf-8");
    assert!(!text.contains("sentinel"), "provider diagnostics leaked: {text}");
    let events = delivered_events(text.as_bytes());
    let last = events.last().expect("incomplete terminal");
    assert_eq!(last["type"], "response.incomplete");
    assert_eq!(last["response"]["error"]["code"], "server_error");
    assert_eq!(last["response"]["error"]["message"], SAFE_FAILED_MESSAGE);
    assert_eq!(
        last["response"]["error"].as_object().expect("error object").len(),
        2,
        "arbitrary error members must be dropped"
    );
    assert_eq!(last["response"]["incomplete_details"], json!({}));
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("provider_incomplete"));
}

#[tokio::test]
async fn codex_stream_nonterminal_response_diagnostics_are_sanitized() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let created = event_frame(
        "response.created",
        json!({
            "sequence_number": 1,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "in_progress",
                "output": [],
                "error": {
                    "code": "server_error",
                    "message": "provider-created-sentinel-1a2b",
                    "extra": "provider-created-extra-3c4d"
                },
                "incomplete_details": {
                    "reason": "provider-created-reason-sentinel-5e6f",
                    "detail": "provider-created-detail-sentinel-7a8b"
                },
                "metadata": {"logprobs": {"keep": [1, 2]}}
            }
        }),
    );
    let completed = event_frame(
        "response.completed",
        json!({
            "sequence_number": 2,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "completed",
                "output": []
            }
        }),
    );
    let (stream, receiver) =
        stream_for(vec![created, completed], gate, policy(false), &metrics);
    let text = String::from_utf8(collect_body(stream).await).expect("stream is utf-8");
    assert!(!text.contains("sentinel"), "provider diagnostics leaked: {text}");
    let events = delivered_events(text.as_bytes());
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["type"], "response.created");
    assert_eq!(events[0]["response"]["error"]["code"], "server_error");
    assert_eq!(events[0]["response"]["error"]["message"], SAFE_FAILED_MESSAGE);
    assert_eq!(
        events[0]["response"]["error"].as_object().expect("error object").len(),
        2,
        "arbitrary error members must be dropped"
    );
    assert_eq!(events[0]["response"]["incomplete_details"], json!({}));
    assert_eq!(
        events[0]["response"]["metadata"]["logprobs"],
        json!({"keep": [1, 2]})
    );
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("complete"));

    let rewrite_gate = SourceGate::new();
    let created = event_frame(
        "response.created",
        json!({
            "sequence_number": 1,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "in_progress",
                "output": [],
                "error": {"code": "server_error", "message": "provider-created-sentinel"},
                "incomplete_details": {"reason": "max_output_tokens"}
            }
        }),
    );
    let completed = event_frame(
        "response.completed",
        json!({
            "sequence_number": 2,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "completed",
                "output": []
            }
        }),
    );
    let (stream, receiver) =
        stream_for(vec![created, completed], rewrite_gate, rewriting_policy(), &metrics);
    let text = String::from_utf8(collect_body(stream).await).expect("stream is utf-8");
    assert!(!text.contains("rewritten"), "policy rewrote fixed diagnostics: {text}");
    assert!(!text.contains("sentinel"));
    let events = delivered_events(text.as_bytes());
    assert_eq!(events[0]["response"]["error"]["code"], "server_error");
    assert_eq!(events[0]["response"]["error"]["message"], SAFE_FAILED_MESSAGE);
    assert_eq!(
        events[0]["response"]["incomplete_details"]["reason"],
        "max_output_tokens"
    );
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("complete"));
}

#[tokio::test]
async fn codex_stream_diagnostics_are_reinserted_after_policy() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let incomplete = event_frame(
        "response.incomplete",
        json!({
            "sequence_number": 2,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"},
                "error": {"code": "server_error", "message": "provider-sentinel"},
                "output": []
            }
        }),
    );
    let (stream, receiver) =
        stream_for(vec![created(1), incomplete], gate, rewriting_policy(), &metrics);
    let text = String::from_utf8(collect_body(stream).await).expect("stream is utf-8");
    assert!(!text.contains("rewritten"), "policy rewrote fixed diagnostics: {text}");
    assert!(!text.contains("provider-sentinel"));
    let events = delivered_events(text.as_bytes());
    let last = events.last().expect("incomplete terminal");
    assert_eq!(last["response"]["error"]["code"], "server_error");
    assert_eq!(last["response"]["error"]["message"], SAFE_FAILED_MESSAGE);
    assert_eq!(
        last["response"]["incomplete_details"]["reason"],
        "max_output_tokens"
    );
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("provider_incomplete"));

    let failed_gate = SourceGate::new();
    let failed = event_frame(
        "response.failed",
        json!({
            "sequence_number": 2,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "failed",
                "error": {"code": "server_error", "message": "provider-failed-sentinel"},
                "output": []
            }
        }),
    );
    let (failed_stream, failed_receiver) =
        stream_for(vec![created(1), failed], failed_gate, rewriting_policy(), &metrics);
    let failed_text =
        String::from_utf8(collect_body(failed_stream).await).expect("stream is utf-8");
    assert!(!failed_text.contains("rewritten"));
    assert!(!failed_text.contains("provider-failed-sentinel"));
    let failed_events = delivered_events(failed_text.as_bytes());
    let failed_last = failed_events.last().expect("failed terminal");
    assert_eq!(failed_last["response"]["error"]["code"], "server_error");
    assert_eq!(failed_last["response"]["error"]["message"], SAFE_FAILED_MESSAGE);
    let (_, failed_outcome) = single_event(failed_receiver);
    assert_eq!(failed_outcome, Some("provider_failed"));
}
