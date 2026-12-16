//! Terminal ownership and cancellation tests for the native Codex audit guard.

use std::sync::{mpsc, mpsc::Receiver, Arc};

use pokrov_config::{model::GuardCarrier, UpstreamAuthMode};
use pokrov_core::{rehydrate::RehydrateReport, types::PolicyAction};
use pokrov_metrics::{hooks::SharedRuntimeMetricsHooks, registry::RuntimeMetricsRegistry};

use crate::{
    audit::LLMAuditEvent,
    types::{CodexEndpoint, RouteMatchKind, RouteResolution, UpstreamCredentialOrigin},
};

use super::CodexAudit;
use crate::handler::streaming::passthrough::StreamEnd;

type CapturedAudit = (LLMAuditEvent, Option<&'static str>);

fn audit_for(
    metrics: &Arc<RuntimeMetricsRegistry>,
    endpoint: CodexEndpoint,
) -> (CodexAudit, Receiver<CapturedAudit>) {
    let (sender, receiver) = mpsc::channel();
    let hooks: SharedRuntimeMetricsHooks = metrics.clone();
    let mut audit = CodexAudit::new("req-codex-audit".to_string(), endpoint, hooks);
    audit.set_event_sender(sender);
    (audit, receiver)
}

fn route(
    match_kind: RouteMatchKind,
    canonical_model: &str,
    matched_pattern: Option<&str>,
) -> RouteResolution {
    RouteResolution {
        provider_id: "codex".to_string(),
        provider_profile_id: None,
        base_url: "https://codex-gateway.corp.example/v1".to_string(),
        effective_upstream_path: "/responses".to_string(),
        codex_passthrough: true,
        upstream_auth_mode: None,
        canonical_model: canonical_model.to_string(),
        match_kind,
        matched_pattern: matched_pattern.map(str::to_string),
        api_key: None,
        upstream_headers: Arc::new(http::HeaderMap::new()),
        timeout_ms: 30_000,
        retry_budget: 0,
        output_sanitization: true,
        guard_carrier: GuardCarrier::None,
        guard_plan: None,
        stream_sanitization_max_buffer_bytes: 1024 * 1024,
    }
}

#[test]
fn codex_audit_finishes_once_on_json_and_stream() {
    let cases = [
        (CodexEndpoint::Responses, false, "/backend-api/codex/responses"),
        (CodexEndpoint::Compact, false, "/backend-api/codex/responses/compact"),
        (CodexEndpoint::Responses, true, "/backend-api/codex/responses"),
    ];

    for (endpoint, stream, expected_endpoint) in cases {
        let metrics = Arc::new(RuntimeMetricsRegistry::default());
        let (mut audit, receiver) = audit_for(&metrics, endpoint);
        audit.bind_request("strict", stream, 77);
        audit.bind_route(&route(RouteMatchKind::Canonical, "gpt-5.4", None));
        audit.observe_input(PolicyAction::Replace, 2, 3);
        audit.set_upstream_status(201);
        let report = RehydrateReport { restored: 2, unrestored: 1 };
        audit.observe_restoration(report);
        audit.observe_restoration(report);
        audit.observe_restoration(RehydrateReport { restored: 5, unrestored: 3 });
        audit.finish(StreamEnd::Complete);

        let (event, terminal_outcome) =
            receiver.try_recv().expect("terminal audit should be captured");
        assert_eq!(terminal_outcome, Some("complete"));
        assert_eq!(event.request_id, "req-codex-audit");
        assert_eq!(event.endpoint, expected_endpoint);
        assert_eq!(event.profile_id, "strict");
        assert_eq!(event.provider_id.as_deref(), Some("codex"));
        assert_eq!(event.model, "gpt-5.4");
        assert_eq!(event.stream, stream);
        assert_eq!(event.final_action, PolicyAction::Replace);
        assert_eq!(event.rule_hits_total, 2);
        assert!(!event.blocked);
        assert_eq!(event.block_reason, None);
        assert_eq!(event.upstream_status, Some(201));
        assert_eq!(event.estimated_token_units, 77);
        assert_eq!(event.auth_mode, "passthrough");
        assert_eq!(event.credential_origin, UpstreamCredentialOrigin::Request);
        assert_eq!(event.tokenized_spans_total, 3);
        assert_eq!(event.rehydrated_tokens_total, 5);
        assert_eq!(event.unrestored_tokens_total, 3);

        audit.finish(StreamEnd::TransportError);
        audit.finish(StreamEnd::Complete);
        drop(audit);
        assert!(receiver.try_recv().is_err(), "only one terminal event may be emitted");
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.llm_action_replace_total, 1);
        assert_eq!(snapshot.llm_action_allow_total, 0);
        assert_eq!(snapshot.llm_action_block_total, 0);
        assert_eq!(snapshot.llm_blocked_requests_total, 0);
        assert_eq!(snapshot.llm_upstream_2xx_total, 1);
        assert_eq!(snapshot.rehydrated_tokens_total, 5);
        assert_eq!(snapshot.unrestored_tokens_total, 3);
    }

    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let (mut wildcard, receiver) = audit_for(&metrics, CodexEndpoint::Responses);
    wildcard.bind_route(&route(
        RouteMatchKind::Wildcard,
        "configured-model",
        Some("Native/*"),
    ));
    wildcard.finish(StreamEnd::Complete);
    let (event, _) = receiver.try_recv().expect("wildcard terminal audit");
    assert_eq!(event.model, "Native/*");
    assert_eq!(event.provider_id.as_deref(), Some("codex"));

    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let (mut audit, receiver) = audit_for(&metrics, CodexEndpoint::Responses);
    audit.reject("gateway_unauthorized");
    audit.finish(StreamEnd::Complete);
    audit.reject("arbitrary-user-message");
    drop(audit);
    let (event, terminal_outcome) =
        receiver.try_recv().expect("rejection audit should be captured");
    assert_eq!(terminal_outcome, Some("rejected"));
    assert_eq!(event.profile_id, "<unresolved>");
    assert_eq!(event.model, "<unresolved>");
    assert_eq!(event.provider_id, None);
    assert_eq!(event.stream, false);
    assert_eq!(event.final_action, PolicyAction::Allow);
    assert!(!event.blocked);
    assert_eq!(event.block_reason, Some("gateway_unauthorized"));
    assert_eq!(event.upstream_status, None);
    assert_eq!(event.auth_mode, "passthrough");
    assert_eq!(event.credential_origin, UpstreamCredentialOrigin::Request);
    assert!(receiver.try_recv().is_err(), "rejection finish is idempotent");
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.llm_action_allow_total, 1);
    assert_eq!(snapshot.llm_action_block_total, 0);
    assert_eq!(snapshot.llm_blocked_requests_total, 0);

    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let (mut audit, receiver) = audit_for(&metrics, CodexEndpoint::Responses);
    audit.reject("unbounded provider diagnostic text");
    drop(audit);
    let (event, terminal_outcome) =
        receiver.try_recv().expect("bounded rejection audit should be captured");
    assert_eq!(terminal_outcome, Some("rejected"));
    assert_eq!(event.block_reason, Some("invalid_request"));
    assert!(!event.blocked);
}

#[test]
fn codex_audit_drop_before_dispatch_or_first_poll() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let (audit, receiver) = audit_for(&metrics, CodexEndpoint::Compact);
    drop(audit);
    let (event, terminal_outcome) =
        receiver.try_recv().expect("drop before dispatch must emit once");
    assert_eq!(terminal_outcome, Some("client_dropped"));
    assert_eq!(event.request_id, "req-codex-audit");
    assert_eq!(event.endpoint, "/backend-api/codex/responses/compact");
    assert_eq!(event.profile_id, "<unresolved>");
    assert_eq!(event.provider_id, None);
    assert_eq!(event.model, "<unresolved>");
    assert!(!event.stream);
    assert_eq!(event.final_action, PolicyAction::Allow);
    assert_eq!(event.rule_hits_total, 0);
    assert!(!event.blocked);
    assert_eq!(event.block_reason, None);
    assert_eq!(event.upstream_status, None);
    assert_eq!(event.credential_origin, UpstreamCredentialOrigin::Request);
    assert!(receiver.try_recv().is_err(), "drop fallback must emit once");
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.llm_action_allow_total, 1);
    assert_eq!(snapshot.llm_blocked_requests_total, 0);
    assert_eq!(snapshot.llm_upstream_2xx_total, 0);

    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let (mut audit, receiver) = audit_for(&metrics, CodexEndpoint::Responses);
    audit.bind_request("strict", true, 12);
    audit.bind_route(&route(RouteMatchKind::Canonical, "gpt-5.4", None));
    audit.observe_input(PolicyAction::Mask, 1, 2);
    audit.set_upstream_status(200);
    audit.observe_restoration(RehydrateReport { restored: 4, unrestored: 2 });
    drop(audit);
    let (event, terminal_outcome) =
        receiver.try_recv().expect("drop before first poll must emit once");
    assert_eq!(terminal_outcome, Some("client_dropped"));
    assert_eq!(event.stream, true);
    assert_eq!(event.profile_id, "strict");
    assert_eq!(event.model, "gpt-5.4");
    assert_eq!(event.final_action, PolicyAction::Mask);
    assert_eq!(event.rule_hits_total, 1);
    assert_eq!(event.tokenized_spans_total, 2);
    assert!(!event.blocked);
    assert_eq!(event.block_reason, None);
    assert_eq!(event.upstream_status, Some(200));
    assert_eq!(event.rehydrated_tokens_total, 4);
    assert_eq!(event.unrestored_tokens_total, 2);
    assert!(receiver.try_recv().is_err(), "explicit cancellation fallback emits once");
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.llm_action_mask_total, 1);
    assert_eq!(snapshot.llm_blocked_requests_total, 0);
    assert_eq!(snapshot.llm_upstream_2xx_total, 1);
    assert_eq!(snapshot.rehydrated_tokens_total, 4);
    assert_eq!(snapshot.unrestored_tokens_total, 2);
}

#[test]
fn codex_audit_late_block_preserves_totals() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let (mut audit, receiver) = audit_for(&metrics, CodexEndpoint::Responses);
    audit.bind_request("strict", true, 88);
    audit.bind_route(&route(RouteMatchKind::Canonical, "gpt-5.4", None));
    audit.observe_input(PolicyAction::Redact, 2, 3);
    audit.observe_policy(PolicyAction::Mask, 4);
    audit.observe_restoration(RehydrateReport { restored: 1, unrestored: 1 });
    audit.observe_policy(PolicyAction::Block, 5);
    audit.set_upstream_status(200);
    audit.finish(StreamEnd::PolicyBlocked);
    let (event, terminal_outcome) =
        receiver.try_recv().expect("late block audit should be captured");
    assert_eq!(terminal_outcome, Some("policy_blocked"));
    assert_eq!(event.final_action, PolicyAction::Block);
    assert_eq!(event.rule_hits_total, 11);
    assert_eq!(event.tokenized_spans_total, 3);
    assert_eq!(event.rehydrated_tokens_total, 1);
    assert_eq!(event.unrestored_tokens_total, 1);
    assert!(event.blocked);
    assert_eq!(event.block_reason, Some("output_policy_blocked"));
    assert_eq!(event.upstream_status, Some(200));
    audit.finish(StreamEnd::Complete);
    drop(audit);
    assert!(receiver.try_recv().is_err(), "late block remains terminal");
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.llm_action_block_total, 1);
    assert_eq!(snapshot.llm_action_mask_total, 0);
    assert_eq!(snapshot.llm_action_redact_total, 0);
    assert_eq!(snapshot.llm_blocked_requests_total, 1);
    assert_eq!(snapshot.llm_upstream_2xx_total, 1);

    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let (mut audit, receiver) = audit_for(&metrics, CodexEndpoint::Compact);
    audit.bind_request("strict", false, 10);
    audit.bind_route(&route(RouteMatchKind::Canonical, "gpt-5.4", None));
    audit.observe_input(PolicyAction::Block, 4, 2);
    audit.finish(StreamEnd::InputBlocked);
    let (event, terminal_outcome) =
        receiver.try_recv().expect("input block audit should be captured");
    assert_eq!(terminal_outcome, Some("input_blocked"));
    assert_eq!(event.final_action, PolicyAction::Block);
    assert_eq!(event.rule_hits_total, 4);
    assert_eq!(event.tokenized_spans_total, 2);
    assert!(event.blocked);
    assert_eq!(event.block_reason, Some("input_policy_blocked"));
    assert_eq!(event.upstream_status, None);
    assert!(!event.stream);
    drop(audit);
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.llm_action_block_total, 1);
    assert_eq!(snapshot.llm_blocked_requests_total, 1);
    assert_eq!(snapshot.llm_upstream_2xx_total, 0);
}

#[test]
fn codex_audit_provider_failure_is_not_policy_block() {
    let cases = [
        (StreamEnd::UpstreamRejected, "upstream_rejected", Some(429)),
        (StreamEnd::ProviderFailed, "provider_failed", Some(200)),
        (StreamEnd::ProviderIncomplete, "provider_incomplete", Some(200)),
        (StreamEnd::InvalidFrame, "invalid_frame", Some(200)),
        (StreamEnd::InputLimit, "input_limit", Some(200)),
        (StreamEnd::EvaluationError, "evaluation_error", Some(200)),
        (StreamEnd::TransportError, "transport_error", None),
    ];

    for (outcome, expected, upstream_status) in cases {
        let metrics = Arc::new(RuntimeMetricsRegistry::default());
        let (mut audit, receiver) = audit_for(&metrics, CodexEndpoint::Responses);
        audit.bind_request("strict", false, 24);
        audit.bind_route(&route(RouteMatchKind::Canonical, "gpt-5.4", None));
        audit.observe_policy(PolicyAction::Redact, 3);
        if let Some(status) = upstream_status {
            audit.set_upstream_status(status);
        }
        audit.finish(outcome);

        let (event, terminal_outcome) =
            receiver.try_recv().expect("terminal failure audit should be captured");
        assert_eq!(terminal_outcome, Some(expected));
        assert_eq!(event.final_action, PolicyAction::Redact);
        assert_eq!(event.rule_hits_total, 3);
        assert!(!event.blocked);
        assert_eq!(event.block_reason, None);
        assert_eq!(event.upstream_status, upstream_status);
        audit.finish(StreamEnd::Complete);
        drop(audit);
        assert!(receiver.try_recv().is_err(), "failure terminal emits once");
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.llm_action_redact_total, 1);
        assert_eq!(snapshot.llm_action_block_total, 0);
        assert_eq!(snapshot.llm_blocked_requests_total, 0);
        assert_eq!(snapshot.llm_upstream_4xx_total, u64::from(upstream_status == Some(429)));
        assert_eq!(snapshot.llm_upstream_2xx_total, u64::from(upstream_status == Some(200)));
    }
}

#[test]
fn codex_audit_static_binds_config_origin_before_terminal_transition() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let (mut audit, receiver) = audit_for(&metrics, CodexEndpoint::Responses);
    audit.bind_auth_mode(UpstreamAuthMode::Static);
    audit.bind_request("strict", false, 12);
    audit.bind_route(&route(RouteMatchKind::Canonical, "gpt-5.4", None));
    audit.finish(StreamEnd::Complete);
    let (event, terminal_outcome) = receiver.try_recv().expect("static completion event");
    assert_eq!(terminal_outcome, Some("complete"));
    assert_eq!(event.auth_mode, "static");
    assert_eq!(event.credential_origin, UpstreamCredentialOrigin::Config);
    drop(audit);
    assert!(receiver.try_recv().is_err(), "static completion emits once");

    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let (mut audit, receiver) = audit_for(&metrics, CodexEndpoint::Responses);
    audit.bind_auth_mode(UpstreamAuthMode::Static);
    audit.reject("gateway_unauthorized");
    drop(audit);
    let (event, terminal_outcome) =
        receiver.try_recv().expect("static pre-dispatch rejection event");
    assert_eq!(terminal_outcome, Some("rejected"));
    assert_eq!(event.auth_mode, "static");
    assert_eq!(event.credential_origin, UpstreamCredentialOrigin::Config);
    assert!(receiver.try_recv().is_err(), "static rejection emits once");

    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let (mut audit, receiver) = audit_for(&metrics, CodexEndpoint::Responses);
    audit.bind_auth_mode(UpstreamAuthMode::Static);
    audit.set_upstream_status(429);
    audit.finish(StreamEnd::UpstreamRejected);
    let (event, terminal_outcome) = receiver.try_recv().expect("static upstream rejection event");
    assert_eq!(terminal_outcome, Some("upstream_rejected"));
    assert_eq!(event.auth_mode, "static");
    assert_eq!(event.credential_origin, UpstreamCredentialOrigin::Config);
    assert!(receiver.try_recv().is_err(), "static upstream rejection emits once");

    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let (mut audit, receiver) = audit_for(&metrics, CodexEndpoint::Responses);
    audit.bind_auth_mode(UpstreamAuthMode::Static);
    audit.bind_request("strict", true, 15);
    drop(audit);
    let (event, terminal_outcome) = receiver.try_recv().expect("static dropped guard event");
    assert_eq!(terminal_outcome, Some("client_dropped"));
    assert_eq!(event.auth_mode, "static");
    assert_eq!(event.credential_origin, UpstreamCredentialOrigin::Config);
    assert!(receiver.try_recv().is_err(), "static drop emits once");

    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let (mut audit, receiver) = audit_for(&metrics, CodexEndpoint::Compact);
    audit.bind_auth_mode(UpstreamAuthMode::Passthrough);
    audit.bind_request("strict", false, 9);
    audit.finish(StreamEnd::Complete);
    let (event, _) = receiver.try_recv().expect("explicit passthrough binding event");
    assert_eq!(event.auth_mode, "passthrough");
    assert_eq!(event.credential_origin, UpstreamCredentialOrigin::Request);
    drop(audit);
    assert!(receiver.try_recv().is_err(), "passthrough binding emits once");
}
