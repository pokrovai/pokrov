//! Per-attempt guard-dispatch accounting for ordinary upstream submissions.
//!
//! The transport loop calls this once per resolved attempt, after a submission
//! exists and before its response is interpreted. It emits metadata-only audit
//! events and aggregate counter increments; it never reads payload text.

use crate::{
    audit::GuardDispatchAudit,
    guards::GuardPlacement,
    types::RouteResolution,
};

use super::UpstreamClient;

impl UpstreamClient {
    /// Emits one metadata-only audit event and one metric increment per
    /// effective deduplicated guard for an actual upstream attempt. Omitted
    /// placements are accounted at every attempt with their bounded reason;
    /// guard-free routes and empty plans emit nothing.
    pub(super) fn emit_guard_dispatch(
        &self,
        request_id: &str,
        route: &RouteResolution,
        attempt: u8,
        guard_placement: Option<GuardPlacement>,
    ) {
        let (Some(plan), Some(placement)) = (route.guard_plan.as_deref(), guard_placement) else {
            return;
        };
        // Wildcard routes resolve the client-requested model into
        // `canonical_model`; the configured pattern is the only stable route
        // identity for accounting.
        let route_identity =
            route.matched_pattern.as_deref().unwrap_or(route.canonical_model.as_str());
        let (outcome, reason) = placement.dispatch_pair();
        for guard in plan.guards() {
            GuardDispatchAudit {
                request_id,
                route: route_identity,
                provider_id: &route.provider_id,
                attempt,
                guard_id: &guard.id,
                status: outcome,
                reason,
            }
            .emit();
            self.metrics.on_prompt_guard_dispatch(outcome, reason);
        }
    }
}
