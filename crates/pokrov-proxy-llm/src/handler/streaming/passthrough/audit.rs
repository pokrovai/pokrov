//! Deferred terminal accounting for a passthrough response stream.
//!
//! One context owns the terminal audit event for one request. The live
//! sanitized driver reports policy decisions and restoration snapshots as it
//! consumes frames, then calls [`StreamAuditContext::finish`] at the real
//! terminal transition. If the body is dropped without an explicit finish,
//! `Drop` records a bounded `ClientDropped` fallback. Explicit finish is
//! idempotent, so at most one terminal event and one set of terminal metrics
//! are emitted.

use std::time::Instant;

#[cfg(test)]
use std::sync::mpsc::Sender;

use pokrov_core::{rehydrate::RehydrateReport, types::PolicyAction};
use pokrov_metrics::hooks::SharedRuntimeMetricsHooks;

use crate::{audit::LLMAuditEvent, types::UpstreamCredentialOrigin};

/// Bounded terminal transition for one passthrough response. Variants carry
/// no provider or evaluator text; the audit event only records the fixed name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamEnd {
    Complete,
    PolicyBlocked,
    InvalidFrame,
    InputLimit,
    EvaluationError,
    TransportError,
    ClientDropped,
}

impl StreamEnd {
    /// Returns the bounded terminal name written to stream audit logs.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::PolicyBlocked => "policy_blocked",
            Self::InvalidFrame => "invalid_frame",
            Self::InputLimit => "input_limit",
            Self::EvaluationError => "evaluation_error",
            Self::TransportError => "transport_error",
            Self::ClientDropped => "client_dropped",
        }
    }
}

/// Terminal audit fields captured for deferred emission inside a passthrough
/// stream. `Drop` emits a bounded cancellation record when no explicit finish
/// was observed, so a client-disconnected body never vanishes from the audit
/// trail. It never stores payloads, restored fragments, or matched values.
pub(crate) struct StreamAuditContext {
    request_id: String,
    endpoint: &'static str,
    profile_id: String,
    provider_id: Option<String>,
    model: String,
    final_action: PolicyAction,
    rule_hits_total: u32,
    blocked: bool,
    block_reason: Option<&'static str>,
    upstream_status: Option<u16>,
    started: Instant,
    estimated_token_units: u32,
    auth_mode: &'static str,
    credential_origin: UpstreamCredentialOrigin,
    tokenized_spans_total: u32,
    metrics: SharedRuntimeMetricsHooks,
    last_report: RehydrateReport,
    reported_restored: u32,
    reported_unrestored: u32,
    terminal_outcome: Option<&'static str>,
    emitted: bool,
    #[cfg(test)]
    event_sender: Option<Sender<(LLMAuditEvent, Option<&'static str>)>>,
}

impl StreamAuditContext {
    /// Captures the immutable request metadata and the already-known input
    /// action and hit totals. No terminal record exists until `finish` or
    /// `Drop`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        request_id: String,
        endpoint: &'static str,
        profile_id: String,
        provider_id: Option<String>,
        model: String,
        final_action: PolicyAction,
        rule_hits_total: u32,
        upstream_status: Option<u16>,
        started: Instant,
        estimated_token_units: u32,
        auth_mode: &'static str,
        credential_origin: UpstreamCredentialOrigin,
        tokenized_spans_total: u32,
        metrics: SharedRuntimeMetricsHooks,
    ) -> Self {
        Self {
            request_id,
            endpoint,
            profile_id,
            provider_id,
            model,
            final_action,
            rule_hits_total,
            blocked: false,
            block_reason: None,
            upstream_status,
            started,
            estimated_token_units,
            auth_mode,
            credential_origin,
            tokenized_spans_total,
            metrics,
            last_report: RehydrateReport::default(),
            reported_restored: 0,
            reported_unrestored: 0,
            terminal_outcome: None,
            emitted: false,
            #[cfg(test)]
            event_sender: None,
        }
    }

    /// Returns the request endpoint associated with this audit context.
    pub(super) fn endpoint(&self) -> &'static str {
        self.endpoint
    }

    /// Merges one client-visible policy decision into the terminal record.
    /// Actions merge by strictness and hit totals saturate, so a late block
    /// cannot lose earlier or triggering hits.
    pub(crate) fn observe_policy(&mut self, action: PolicyAction, hits: u32) {
        if action.strictness_rank() > self.final_action.strictness_rank() {
            self.final_action = action;
        }
        self.rule_hits_total = self.rule_hits_total.saturating_add(hits);
    }

    /// Reports one cumulative restoration snapshot. Metric hooks receive only
    /// positive deltas; the latest snapshot is retained for the terminal
    /// record so repeated or older snapshots can never double-count.
    pub(crate) fn observe_restoration(&mut self, report: RehydrateReport) {
        if report.restored > self.reported_restored {
            self.metrics
                .on_rehydrated_tokens(report.restored - self.reported_restored);
            self.reported_restored = report.restored;
        }
        if report.unrestored > self.reported_unrestored {
            self.metrics
                .on_unrestored_tokens(report.unrestored - self.reported_unrestored);
            self.reported_unrestored = report.unrestored;
        }
        self.last_report = report;
    }

    /// Records and emits the one terminal audit event for this stream.
    /// Repeated calls are no-ops, including the implicit `Drop` fallback.
    pub(crate) fn finish(&mut self, outcome: StreamEnd) {
        if self.emitted {
            return;
        }
        if outcome == StreamEnd::PolicyBlocked {
            self.final_action = PolicyAction::Block;
            self.blocked = true;
            self.block_reason = Some("output_policy_blocked");
        }
        self.terminal_outcome = Some(outcome.as_str());
        self.emit();
    }

    fn emit(&mut self) {
        if self.emitted {
            return;
        }
        self.emitted = true;
        let duration_ms = self.started.elapsed().as_millis() as u64;
        let event = LLMAuditEvent {
            request_id: self.request_id.clone(),
            endpoint: self.endpoint.to_string(),
            profile_id: self.profile_id.clone(),
            provider_id: self.provider_id.clone(),
            model: self.model.clone(),
            stream: true,
            final_action: self.final_action,
            rule_hits_total: self.rule_hits_total,
            blocked: self.blocked,
            block_reason: self.block_reason,
            upstream_status: self.upstream_status,
            duration_ms,
            estimated_token_units: self.estimated_token_units,
            auth_mode: self.auth_mode.to_string(),
            credential_origin: self.credential_origin,
            tokenized_spans_total: self.tokenized_spans_total,
            rehydrated_tokens_total: self.last_report.restored,
            unrestored_tokens_total: self.last_report.unrestored,
        };
        #[cfg(test)]
        if let Some(sender) = &self.event_sender {
            let _ = sender.send((event.clone(), self.terminal_outcome));
        }
        event.emit_with_terminal_outcome(self.terminal_outcome);
        self.metrics.on_llm_final_action(self.final_action);
        if self.blocked {
            self.metrics.on_llm_blocked_request();
        }
        if let Some(status) = self.upstream_status {
            self.metrics.on_llm_upstream_status(status);
        }
        self.metrics.on_llm_request_duration_ms(duration_ms);
    }
}

impl Drop for StreamAuditContext {
    fn drop(&mut self) {
        if !self.emitted {
            self.finish(StreamEnd::ClientDropped);
        }
    }
}

#[cfg(test)]
mod tests;
