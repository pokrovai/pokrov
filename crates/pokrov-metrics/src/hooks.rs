use std::sync::Arc;

use pokrov_core::prompt_injection::PromptInjectionOutcome;
use pokrov_core::types::PolicyAction;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleEvent {
    Starting,
    Ready,
    Draining,
    Stopped,
}

/// Whether one effective prompt guard was included in an attempted payload.
///
/// `Sent` means the approved guard text was present in the body handed to the
/// provider; it never implies provider acceptance or model compliance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardDispatchOutcome {
    Sent,
    Omitted,
}

impl GuardDispatchOutcome {
    /// Fixed metric/event label value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::Omitted => "omitted",
        }
    }
}

/// Bounded reason label paired with a guard dispatch outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardDispatchReason {
    /// Also used as the `none` reason label for a sent guard.
    None,
    UnsupportedCarrier,
    IncompatibleClientShape,
}

impl GuardDispatchReason {
    /// Fixed metric/event label value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::UnsupportedCarrier => "unsupported_carrier",
            Self::IncompatibleClientShape => "incompatible_client_shape",
        }
    }
}

pub trait RuntimeMetricsHooks: Send + Sync {
    fn on_lifecycle_event(&self, _event: LifecycleEvent) {}
    fn on_request_started(&self) {}
    fn on_request_finished(&self) {}
    fn on_rule_hits(&self, _hits: u32) {}
    fn on_payload_transformed(&self, _count: u32) {}
    fn on_evaluation_blocked(&self) {}
    /// Spans replaced by `[PKV_TOKEN]` pseudonyms (counts only, never values).
    fn on_tokenized_spans(&self, _count: u32) {}
    /// Token occurrences restored on the response path.
    fn on_rehydrated_tokens(&self, _count: u32) {}
    /// `__PKV_` markers observed on the response path that matched no known
    /// token (mutated or foreign tokens left visible to the client).
    fn on_unrestored_tokens(&self, _count: u32) {}
    fn on_llm_final_action(&self, _action: PolicyAction) {}
    fn on_llm_blocked_request(&self) {}
    fn on_llm_upstream_status(&self, _status: u16) {}
    fn on_llm_request_duration_ms(&self, _duration_ms: u64) {}
    fn on_model_resolution(&self) {}
    fn on_model_resolution_failed(&self) {}
    fn on_models_catalog_request(&self) {}
    fn on_mcp_tool_call(&self) {}
    fn on_mcp_tool_call_blocked(&self) {}
    fn on_mcp_tool_call_duration_ms(&self, _duration_ms: u64) {}
    /// One completed prompt-injection evaluation (including degraded
    /// outcomes). Carries metadata only — never inspected content.
    fn on_prompt_injection_evaluation(&self, _outcome: &PromptInjectionOutcome) {}
    /// One effective prompt guard in one actual upstream attempt. Metadata
    /// only: the outcome and reason are bounded enums, never guard text,
    /// identifiers or provider-controlled content.
    fn on_prompt_guard_dispatch(
        &self,
        _outcome: GuardDispatchOutcome,
        _reason: GuardDispatchReason,
    ) {
    }
    fn on_request_outcome(&self, _route: &str, _path_class: &str, _status: u16, _decision: &str) {}
    fn on_blocked_request(&self, _route: &str, _block_reason: &str, _policy_profile: &str) {}
    fn on_rate_limit_event(
        &self,
        _route: &str,
        _limit_kind: &str,
        _decision: &str,
        _policy_profile: &str,
    ) {
    }
    fn on_auth_decision(&self, _auth_mode: &str, _stage: &str, _decision: &str) {}
    fn on_upstream_error(&self, _route: &str, _provider: &str, _error_class: &str) {}
    fn on_responses_auth_stage(&self, auth_mode: &str, stage: &str, decision: &str) {
        self.on_auth_decision(auth_mode, stage, decision);
    }
    fn on_responses_upstream_error(&self, provider: &str, error_class: &str) {
        self.on_upstream_error("/v1/responses", provider, error_class);
    }
    fn on_request_duration_seconds(
        &self,
        _route: &str,
        _path_class: &str,
        _decision: &str,
        _seconds: f64,
    ) {
    }
}

#[derive(Debug, Default)]
pub struct NoopRuntimeMetricsHooks;

impl RuntimeMetricsHooks for NoopRuntimeMetricsHooks {}

pub type SharedRuntimeMetricsHooks = Arc<dyn RuntimeMetricsHooks>;
