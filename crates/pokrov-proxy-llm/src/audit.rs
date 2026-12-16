use pokrov_core::types::PolicyAction;
use pokrov_core::util::format_unix_ms_rfc3339;
use pokrov_metrics::hooks::{GuardDispatchOutcome, GuardDispatchReason};
use serde::Serialize;

use crate::types::UpstreamCredentialOrigin;

#[derive(Debug, Clone, Serialize)]
pub struct LLMAuditEvent {
    pub request_id: String,
    pub endpoint: String,
    pub profile_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    pub model: String,
    pub stream: bool,
    pub final_action: PolicyAction,
    pub rule_hits_total: u32,
    pub blocked: bool,
    /// Bounded private cause for the fail-closed input-completeness branches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_status: Option<u16>,
    /// Validated provider error type token for native account-status failures.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_error_type: Option<String>,
    pub duration_ms: u64,
    pub estimated_token_units: u32,
    pub auth_mode: String,
    pub credential_origin: UpstreamCredentialOrigin,
    /// Metadata-only counters; original fragments and tokens are never logged.
    /// `unrestored_tokens_total` counts `__PKV_` markers left unrestored on
    /// the response path (mutated or foreign tokens, fail-visible).
    pub tokenized_spans_total: u32,
    pub rehydrated_tokens_total: u32,
    pub unrestored_tokens_total: u32,
}

impl LLMAuditEvent {
    /// Emits the public audit event without a stream terminal transition.
    pub fn emit(&self) {
        self.emit_with_terminal_outcome(None);
    }

    /// Emits the same public audit record with a bounded terminal transition
    /// as a tracing-only field. The event's serialized public layout is
    /// unchanged; legacy callers omit the field and log `none`.
    pub(crate) fn emit_with_terminal_outcome(
        &self,
        terminal_outcome: Option<&'static str>,
    ) {
        tracing::info!(
            component = "llm_proxy",
            action = "audit",
            request_id = %self.request_id,
            endpoint = %self.endpoint,
            profile_id = %self.profile_id,
            provider_id = ?self.provider_id,
            model = %self.model,
            stream = self.stream,
            final_action = ?self.final_action,
            rule_hits_total = self.rule_hits_total,
            blocked = self.blocked,
            block_reason = self.block_reason.unwrap_or("none"),
            terminal_outcome = terminal_outcome.unwrap_or("none"),
            upstream_status = ?self.upstream_status,
            upstream_error_type = self.upstream_error_type.as_deref(),
            duration_ms = self.duration_ms,
            estimated_token_units = self.estimated_token_units,
            auth_mode = %self.auth_mode,
            credential_origin = ?self.credential_origin,
            tokenized_spans_total = self.tokenized_spans_total,
            rehydrated_tokens_total = self.rehydrated_tokens_total,
            unrestored_tokens_total = self.unrestored_tokens_total
        );
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LLMAuthStageAuditEvent {
    pub request_id: String,
    pub endpoint: &'static str,
    pub auth_mode: &'static str,
    pub stage: &'static str,
    pub decision: &'static str,
}

impl LLMAuthStageAuditEvent {
    pub fn emit(&self) {
        tracing::info!(
            component = "llm_proxy",
            action = "auth_stage",
            request_id = %self.request_id,
            endpoint = self.endpoint,
            auth_mode = self.auth_mode,
            stage = self.stage,
            decision = self.decision
        );
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LLMRateLimitAuditEvent {
    pub request_id: String,
    pub profile_id: String,
    pub decision: String,
    pub retry_after_ms: u64,
    pub limit: u32,
    pub remaining: u32,
    pub reset_at_unix_ms: u64,
}

impl LLMRateLimitAuditEvent {
    pub fn emit(&self) {
        let reset_at_rfc3339 = format_unix_ms_rfc3339(self.reset_at_unix_ms);
        tracing::info!(
            component = "llm_proxy",
            action = "rate_limit_decision",
            request_id = %self.request_id,
            profile_id = %self.profile_id,
            decision = %self.decision,
            retry_after_ms = self.retry_after_ms,
            limit = self.limit,
            remaining = self.remaining,
            reset_at_unix_ms = self.reset_at_unix_ms,
            reset_at_rfc3339 = %reset_at_rfc3339
        );
    }
}

/// Metadata-only record of one effective guard in one actual upstream attempt.
///
/// The route is the configured canonical model or wildcard pattern, never the
/// client-requested model text. `status` is `sent` when the approved guard was
/// included in the attempted body (not an acceptance signal) and `omitted`
/// with a bounded operational reason. No guard text, payload or provider
/// content is ever carried here.
#[derive(Debug, Clone)]
pub struct GuardDispatchAudit<'a> {
    pub request_id: &'a str,
    pub route: &'a str,
    pub provider_id: &'a str,
    pub attempt: u8,
    pub guard_id: &'a str,
    pub status: GuardDispatchOutcome,
    /// Bounded omission reason. A sent guard always carries
    /// `GuardDispatchReason::None`, which `emit` omits from the event so the
    /// dispatched record cannot imply a reason it does not have.
    pub reason: GuardDispatchReason,
}

impl GuardDispatchAudit<'_> {
    pub fn emit(&self) {
        match self.status {
            // A sent guard never carries a reason field; the metric pair uses
            // the fixed `none` label instead.
            GuardDispatchOutcome::Sent => tracing::info!(
                component = "llm_proxy",
                action = "guard_dispatch",
                request_id = %self.request_id,
                route = %self.route,
                provider_id = %self.provider_id,
                attempt = self.attempt,
                guard_id = %self.guard_id,
                status = self.status.as_str()
            ),
            GuardDispatchOutcome::Omitted => tracing::info!(
                component = "llm_proxy",
                action = "guard_dispatch",
                request_id = %self.request_id,
                route = %self.route,
                provider_id = %self.provider_id,
                attempt = self.attempt,
                guard_id = %self.guard_id,
                status = self.status.as_str(),
                reason = self.reason.as_str()
            ),
        }
    }
}
