//! Single-owner terminal audit guard for native Codex requests.

use pokrov_config::UpstreamAuthMode;
use pokrov_core::{rehydrate::RehydrateReport, types::PolicyAction};
use pokrov_metrics::hooks::SharedRuntimeMetricsHooks;

#[cfg(test)]
use std::sync::mpsc::Sender;

#[cfg(test)]
use crate::audit::LLMAuditEvent;
use crate::{
    handler::streaming::passthrough::{StreamAuditContext, StreamEnd},
    types::{CodexEndpoint, RouteMatchKind, RouteResolution},
};

/// Owned terminal audit guard for one native Codex request.
///
/// The guard is intentionally not cloneable: ownership moves from API
/// preflight to proxy dispatch and then either finishes in the JSON handler or
/// moves into the live stream state. Dropping it without an explicit finish
/// records the bounded cancellation fallback exactly once.
pub struct CodexAudit {
    inner: StreamAuditContext,
}

impl CodexAudit {
    /// Starts a native request guard with fixed safe unresolved labels and
    /// default passthrough/request auth metadata until the effective mode is
    /// bound.
    pub fn new(
        request_id: String,
        endpoint: CodexEndpoint,
        metrics: SharedRuntimeMetricsHooks,
    ) -> Self {
        Self {
            inner: StreamAuditContext::native(request_id, endpoint.path(), metrics),
        }
    }

    /// Binds request metadata discovered during API preflight.
    pub fn bind_request(&mut self, profile_id: &str, stream: bool, estimated_units: u32) {
        self.inner.bind_request(profile_id, stream, estimated_units);
    }

    /// Binds the effective native authentication mode and its paired
    /// credential origin before the terminal audit event is emitted.
    pub fn bind_auth_mode(&mut self, mode: UpstreamAuthMode) {
        self.inner.bind_native_auth_mode(mode);
    }

    /// Records a bounded pre-dispatch rejection and emits its terminal record.
    /// Only known fixed error codes are retained; any other code collapses to
    /// the generic `invalid_request` label.
    pub fn reject(&mut self, code: &'static str) {
        self.inner.reject(bounded_reject_code(code));
    }

    /// Binds already-resolved provider and configured model labels.
    pub(crate) fn bind_route_parts(&mut self, provider_id: &str, model: &str) {
        self.inner.bind_route(provider_id, model);
    }

    #[cfg(test)]
    pub(crate) fn bind_route(&mut self, route: &RouteResolution) {
        self.bind_route_parts(&route.provider_id, &route_model_label(route));
    }

    /// Records input policy action, hit totals and tokenized span count.
    pub(crate) fn observe_input(&mut self, action: PolicyAction, hits: u32, spans: u32) {
        self.inner.observe_input(action, hits, spans);
    }

    /// Merges one later policy decision into the terminal totals.
    pub(crate) fn observe_policy(&mut self, action: PolicyAction, hits: u32) {
        self.inner.observe_policy(action, hits);
    }

    /// Reports a cumulative restoration snapshot for positive-delta metrics.
    pub(crate) fn observe_restoration(&mut self, report: RehydrateReport) {
        self.inner.observe_restoration(report);
    }

    /// Records the upstream HTTP status as soon as it is known.
    pub(crate) fn set_upstream_status(&mut self, status: u16) {
        self.inner.set_upstream_status(status);
    }

    /// Records the validated upstream error type token when one is present.
    pub(crate) fn set_upstream_error_type(&mut self, token: Option<&str>) {
        self.inner.set_upstream_error_type(token);
    }

    /// Emits the one terminal record for this request. Repeated calls and the
    /// implicit drop fallback are no-ops after the first transition.
    pub(crate) fn finish(&mut self, outcome: StreamEnd) {
        self.inner.finish(outcome);
    }

    #[cfg(test)]
    pub(crate) fn set_event_sender(
        &mut self,
        sender: Sender<(LLMAuditEvent, Option<&'static str>)>,
    ) {
        self.inner.set_event_sender(sender);
    }
}

/// Returns the configured model or wildcard label retained in native audit.
pub(crate) fn route_model_label(route: &RouteResolution) -> String {
    match route.match_kind {
        RouteMatchKind::Canonical | RouteMatchKind::Alias => route.canonical_model.clone(),
        RouteMatchKind::Wildcard => {
            route.matched_pattern.clone().unwrap_or_else(|| "<wildcard>".to_string())
        }
    }
}

fn bounded_reject_code(code: &'static str) -> &'static str {
    match code {
        "gateway_unauthorized" => "gateway_unauthorized",
        "passthrough_requires_api_key_gateway_auth" => "passthrough_requires_api_key_gateway_auth",
        "upstream_credential_missing" => "upstream_credential_missing",
        "upstream_credential_invalid" => "upstream_credential_invalid",
        "invalid_request" => "invalid_request",
        "unsupported_request_subset" => "unsupported_request_subset",
        "policy_blocked" => "policy_blocked",
        "model_not_routed" => "model_not_routed",
        "upstream_unavailable" => "upstream_unavailable",
        "upstream_error" => "upstream_error",
        "rate_limit_exceeded" => "rate_limit_exceeded",
        "unauthorized" => "unauthorized",
        "invalid_profile" => "invalid_profile",
        "runtime_not_ready" => "runtime_not_ready",
        "alias_conflict" => "alias_conflict",
        "internal_error" => "internal_error",
        _ => "invalid_request",
    }
}
