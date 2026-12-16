//! Terminal accounting tests for the passthrough stream audit context.

use std::{
    sync::{mpsc, mpsc::Receiver, Arc},
    time::Instant,
};

use bytes::Bytes;
use futures_util::StreamExt;
use pokrov_core::{
    rehydrate::{RehydrateReport, RehydrationMap, TokenDeriver},
    types::PolicyAction,
};
use pokrov_metrics::{hooks::SharedRuntimeMetricsHooks, registry::RuntimeMetricsRegistry};

use crate::{
    audit::LLMAuditEvent,
    types::{SseBodyStream, UpstreamCredentialOrigin},
};

use super::super::rehydrate_passthrough_stream;
use super::{StreamAuditContext, StreamEnd};

type CapturedAudit = (LLMAuditEvent, Option<&'static str>);

fn context(metrics: &Arc<RuntimeMetricsRegistry>) -> (StreamAuditContext, Receiver<CapturedAudit>) {
    let (sender, receiver) = mpsc::channel();
    let hooks: SharedRuntimeMetricsHooks = metrics.clone();
    let mut audit = StreamAuditContext::new(
        "req-audit".to_string(),
        "/v1/chat/completions",
        "strict".to_string(),
        Some("openai".to_string()),
        "gpt-4o-mini".to_string(),
        PolicyAction::Allow,
        0,
        Some(201),
        Instant::now(),
        42,
        "static",
        UpstreamCredentialOrigin::Config,
        3,
        hooks,
    );
    audit.event_sender = Some(sender);
    (audit, receiver)
}

#[test]
fn explicit_finish_captures_request_correlated_audit_once() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let (mut audit, receiver) = context(&metrics);
    audit.observe_policy(PolicyAction::Redact, 2);
    audit.observe_policy(PolicyAction::Mask, 3);
    audit.finish(StreamEnd::Complete);

    let (event, terminal_outcome) =
        receiver.try_recv().expect("terminal audit should be captured");
    assert_eq!(event.request_id, "req-audit");
    assert!(event.stream, "legacy stream contexts keep stream=true");
    assert_eq!(event.final_action, PolicyAction::Redact);
    assert_eq!(event.rule_hits_total, 5);
    assert_eq!(terminal_outcome, Some("complete"));
    assert_eq!(event.upstream_status, Some(201));
    assert!(!event.blocked);
    assert_eq!(event.block_reason, None);
    assert!(receiver.try_recv().is_err(), "finish must emit exactly once");

    drop(audit);
    assert!(receiver.try_recv().is_err(), "explicit finish makes drop silent");

    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.llm_action_redact_total, 1);
    assert_eq!(snapshot.llm_action_mask_total, 0);
    assert_eq!(snapshot.llm_blocked_requests_total, 0);
    assert_eq!(snapshot.llm_upstream_2xx_total, 1);

    let serialized = serde_json::to_value(&event).expect("audit event should serialize");
    assert_eq!(serialized["request_id"], "req-audit");
    assert!(serialized.get("terminal_outcome").is_none());
    for forbidden in ["payload", "restored_fragments", "matched_values", "tokens"] {
        assert!(
            serialized.get(forbidden).is_none(),
            "audit must not expose {forbidden}"
        );
    }
}

#[test]
fn drop_before_first_poll_records_bounded_client_dropped_once() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let (audit, receiver) = context(&metrics);
    drop(audit);

    let (event, terminal_outcome) =
        receiver.try_recv().expect("drop should emit the cancellation fallback");
    assert_eq!(event.request_id, "req-audit");
    assert_eq!(terminal_outcome, Some("client_dropped"));
    assert_eq!(event.final_action, PolicyAction::Allow);
    assert_eq!(event.rule_hits_total, 0);
    assert_eq!(event.upstream_status, Some(201));
    assert!(!event.blocked);
    assert_eq!(event.block_reason, None);
    assert!(receiver.try_recv().is_err(), "drop must emit exactly once");

    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.llm_action_allow_total, 1);
    assert_eq!(snapshot.llm_blocked_requests_total, 0);
    assert_eq!(snapshot.llm_upstream_2xx_total, 1);
}

#[test]
fn late_policy_block_retains_triggering_hits_and_blocks_once() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let (mut audit, receiver) = context(&metrics);
    audit.observe_policy(PolicyAction::Allow, 1);
    audit.observe_policy(PolicyAction::Block, 4);
    audit.finish(StreamEnd::PolicyBlocked);

    let (event, terminal_outcome) =
        receiver.try_recv().expect("policy block should be captured");
    assert_eq!(event.final_action, PolicyAction::Block);
    assert_eq!(event.rule_hits_total, 5);
    assert_eq!(terminal_outcome, Some("policy_blocked"));
    assert_eq!(event.upstream_status, Some(201));
    assert!(event.blocked);
    assert_eq!(event.block_reason, Some("output_policy_blocked"));

    audit.finish(StreamEnd::Complete);
    assert!(receiver.try_recv().is_err(), "only the first finish is terminal");
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.llm_action_block_total, 1);
    assert_eq!(snapshot.llm_blocked_requests_total, 1);
    assert_eq!(snapshot.llm_upstream_2xx_total, 1);
}

#[test]
fn non_block_terminal_outcomes_do_not_fabricate_policy() {
    let outcomes = [
        (StreamEnd::InvalidFrame, "invalid_frame"),
        (StreamEnd::InputLimit, "input_limit"),
        (StreamEnd::EvaluationError, "evaluation_error"),
        (StreamEnd::TransportError, "transport_error"),
    ];

    for (outcome, expected) in outcomes {
        let metrics = Arc::new(RuntimeMetricsRegistry::default());
        let (mut audit, receiver) = context(&metrics);
        audit.observe_policy(PolicyAction::Redact, 2);
        audit.finish(outcome);

        let (event, terminal_outcome) =
            receiver.try_recv().expect("terminal audit should be captured");
        assert_eq!(terminal_outcome, Some(expected));
        assert_eq!(event.final_action, PolicyAction::Redact);
        assert_eq!(event.rule_hits_total, 2);
        assert_eq!(event.upstream_status, Some(201));
        assert!(!event.blocked);
        assert_eq!(event.block_reason, None);

        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.llm_action_redact_total, 1);
        assert_eq!(snapshot.llm_blocked_requests_total, 0);
        assert_eq!(snapshot.llm_upstream_2xx_total, 1);
    }
}

#[test]
fn repeated_restoration_snapshots_report_positive_deltas_only() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let (mut audit, receiver) = context(&metrics);
    let first = RehydrateReport { restored: 2, unrestored: 1 };
    audit.observe_restoration(first);
    audit.observe_restoration(first);
    audit.observe_restoration(RehydrateReport { restored: 5, unrestored: 3 });
    audit.finish(StreamEnd::Complete);

    let (event, terminal_outcome) =
        receiver.try_recv().expect("terminal audit should be captured");
    assert_eq!(terminal_outcome, Some("complete"));
    assert_eq!(event.rehydrated_tokens_total, 5);
    assert_eq!(event.unrestored_tokens_total, 3);

    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.rehydrated_tokens_total, 5);
    assert_eq!(snapshot.unrestored_tokens_total, 3);
}

#[tokio::test]
async fn empty_map_fast_path_is_complete_not_cancellation() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let (audit, receiver) = context(&metrics);
    let source: SseBodyStream = futures_util::stream::iter([Ok::<_, reqwest::Error>(
        Bytes::from_static(b"data: [DONE]\n\n"),
    )])
    .boxed();

    let output = rehydrate_passthrough_stream(source, RehydrationMap::new(), audit);
    let items: Vec<_> = output.collect().await;
    assert_eq!(items.len(), 1);
    let chunk = items[0].as_ref().expect("passthrough chunk");
    assert_eq!(chunk.as_ref(), b"data: [DONE]\n\n");

    let (event, terminal_outcome) =
        receiver.try_recv().expect("empty-map finish should be explicit");
    assert_eq!(terminal_outcome, Some("complete"));
    assert!(!event.blocked);
    assert_eq!(event.rule_hits_total, 0);
    assert_eq!(event.upstream_status, Some(201));
    assert!(receiver.try_recv().is_err());
    assert_eq!(metrics.snapshot().llm_action_allow_total, 1);
}

#[test]
fn dropped_stream_before_first_poll_records_client_dropped() {
    let deriver = TokenDeriver::new(b"audit-test-key");
    let mut map = RehydrationMap::new();
    let _ = map.token_for(&deriver, "secret-fragment");
    assert!(!map.is_empty());

    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let (audit, receiver) = context(&metrics);
    let source: SseBodyStream =
        futures_util::stream::pending::<Result<Bytes, reqwest::Error>>().boxed();
    let stream = rehydrate_passthrough_stream(source, map, audit);
    drop(stream);

    let (event, terminal_outcome) =
        receiver.try_recv().expect("dropped body should emit the fallback");
    assert_eq!(terminal_outcome, Some("client_dropped"));
    assert_eq!(event.final_action, PolicyAction::Allow);
    assert_eq!(event.rule_hits_total, 0);
    assert_eq!(event.upstream_status, Some(201));
    assert!(!event.blocked);
    assert_eq!(event.block_reason, None);
    assert!(receiver.try_recv().is_err());

    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.llm_action_allow_total, 1);
    assert_eq!(snapshot.llm_blocked_requests_total, 0);
}

#[test]
fn legacy_audit_serialization_keeps_public_layout_without_terminal_outcome() {
    let event = LLMAuditEvent {
        request_id: "req-legacy".to_string(),
        endpoint: "/v1/chat/completions".to_string(),
        profile_id: "strict".to_string(),
        provider_id: None,
        model: "gpt-4o-mini".to_string(),
        stream: false,
        final_action: PolicyAction::Allow,
        rule_hits_total: 0,
        blocked: false,
        block_reason: None,
        upstream_status: Some(200),
        upstream_error_type: None,
        duration_ms: 0,
        estimated_token_units: 0,
        auth_mode: "static".to_string(),
        credential_origin: UpstreamCredentialOrigin::Config,
        tokenized_spans_total: 0,
        rehydrated_tokens_total: 0,
        unrestored_tokens_total: 0,
    };

    let serialized = serde_json::to_value(&event).expect("legacy audit should serialize");
    assert!(serialized.get("terminal_outcome").is_none());
}
