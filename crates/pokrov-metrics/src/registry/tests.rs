use crate::hooks::RuntimeMetricsHooks;

use super::RuntimeMetricsRegistry;

#[test]
fn records_mandatory_series_and_renders_prometheus_payload() {
    let registry = RuntimeMetricsRegistry::default();
    registry.on_request_outcome("/v1/chat/completions", "llm", 200, "allowed");
    registry.on_blocked_request("/v1/chat/completions", "policy", "strict");
    registry.on_rate_limit_event("/v1/chat/completions", "requests", "blocked", "strict");
    registry.on_auth_decision("passthrough", "gateway_auth", "pass");
    registry.on_upstream_error("/v1/chat/completions", "openai", "upstream_5xx");
    registry.on_request_duration_seconds("/v1/chat/completions", "llm", "allowed", 0.02);

    let rendered = registry.render_prometheus().expect("metrics should render");
    assert!(rendered.contains("pokrov_requests_total"));
    assert!(rendered.contains("pokrov_blocked_total"));
    assert!(rendered.contains("pokrov_rate_limit_events_total"));
    assert!(rendered.contains("pokrov_auth_decisions_total"));
    assert!(rendered.contains("pokrov_upstream_errors_total"));
    assert!(rendered.contains("pokrov_request_duration_seconds"));
}

#[test]
fn constrains_untrusted_label_values_to_low_cardinality_buckets() {
    let registry = RuntimeMetricsRegistry::default();
    registry.on_request_outcome("/untrusted/path", "dynamic", 418, "unexpected");
    registry.on_upstream_error("/untrusted/path", "provider-123", "panic");

    let rendered = registry.render_prometheus().expect("metrics should render");
    assert!(rendered.contains("route=\"other\""));
    assert!(rendered.contains("decision=\"errored\""));
    assert!(!rendered.contains("request_id="));
    assert!(!rendered.contains("prompt="));
}

#[test]
fn exposes_tokenization_counters_in_prometheus_render() {
    let registry = RuntimeMetricsRegistry::default();
    registry.on_tokenized_spans(3);
    registry.on_rehydrated_tokens(2);
    registry.on_unrestored_tokens(1);

    let rendered = registry.render_prometheus().expect("metrics should render");
    // /metrics must expose the new counters, not only the internal
    // snapshot fields the hooks also feed.
    assert!(rendered.contains("pokrov_tokenized_spans_total 3"));
    assert!(rendered.contains("pokrov_rehydrated_tokens_total 2"));
    assert!(rendered.contains("pokrov_unrestored_tokens_total 1"));
}

#[test]
fn can_force_metrics_render_failure_for_degraded_readiness_checks() {
    let registry = RuntimeMetricsRegistry::default();
    registry.set_force_render_failure(true);
    let error =
        registry.render_prometheus().expect_err("forced flag should make rendering fail");
    assert!(error.contains("forced metrics rendering failure"));
}

#[test]
fn codex_native_route_labels_are_allowed_and_bounded() {
    let registry = RuntimeMetricsRegistry::default();
    registry.on_request_outcome("/backend-api/codex/responses", "llm", 200, "allowed");
    registry.on_request_outcome("/backend-api/codex/responses/compact", "llm", 422, "errored");
    registry.on_rate_limit_event(
        "/backend-api/codex/responses",
        "requests",
        "blocked",
        "strict",
    );
    registry.on_upstream_error(
        "/backend-api/codex/responses/compact",
        "other",
        "upstream_4xx",
    );
    registry.on_request_duration_seconds(
        "/backend-api/codex/responses",
        "llm",
        "allowed",
        0.01,
    );

    let rendered = registry.render_prometheus().expect("metrics should render");
    assert!(rendered.contains("route=\"/backend-api/codex/responses\""));
    assert!(rendered.contains("route=\"/backend-api/codex/responses/compact\""));
    assert!(!rendered.contains("oauth-token"));
    assert!(!rendered.contains("chatgpt-account-id"));
}

#[test]
fn codex_unapproved_route_labels_collapse_to_other() {
    let registry = RuntimeMetricsRegistry::default();
    registry.on_request_outcome("/v1/codex/responses", "llm", 404, "errored");
    registry.on_upstream_error(
        "/backend-api/codex/responses/other",
        "provider-123",
        "unexpected",
    );

    let rendered = registry.render_prometheus().expect("metrics should render");
    assert!(rendered.contains("route=\"other\""));
    assert!(!rendered.contains("/v1/codex/responses"));
    assert!(!rendered.contains("provider-123"));
}
