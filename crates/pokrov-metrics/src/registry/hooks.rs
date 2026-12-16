use std::sync::atomic::Ordering;

use pokrov_core::prompt_injection::{
    PromptInjectionClassification, PromptInjectionDecision, PromptInjectionOutcome,
};
use pokrov_core::types::PolicyAction;

use crate::hooks::{
    GuardDispatchOutcome, GuardDispatchReason, LifecycleEvent, RuntimeMetricsHooks,
};

use super::{
    labels::{
        constrain_auth_decision, constrain_auth_mode, constrain_auth_stage, constrain_block_reason,
        constrain_decision, constrain_error_class, constrain_limit_kind, constrain_path_class,
        constrain_pi_decision, constrain_pi_fail_mode, constrain_pi_model, constrain_pi_provider,
        constrain_pi_source, constrain_profile, constrain_provider, constrain_rate_limit_decision,
        constrain_route, status_class,
    },
    RuntimeMetricsRegistry,
};

impl RuntimeMetricsHooks for RuntimeMetricsRegistry {
    fn on_lifecycle_event(&self, event: LifecycleEvent) {
        match event {
            LifecycleEvent::Starting => {
                self.starting_total.fetch_add(1, Ordering::Relaxed);
            }
            LifecycleEvent::Ready => {
                self.ready_total.fetch_add(1, Ordering::Relaxed);
            }
            LifecycleEvent::Draining => {
                self.draining_total.fetch_add(1, Ordering::Relaxed);
            }
            LifecycleEvent::Stopped => {
                self.stopped_total.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn on_request_started(&self) {
        self.requests_started_total.fetch_add(1, Ordering::Relaxed);
    }

    fn on_request_finished(&self) {
        self.requests_finished_total.fetch_add(1, Ordering::Relaxed);
    }

    fn on_rule_hits(&self, hits: u32) {
        self.rule_hits_total.fetch_add(hits as u64, Ordering::Relaxed);
    }

    fn on_payload_transformed(&self, count: u32) {
        self.transformed_payloads_total.fetch_add(count as u64, Ordering::Relaxed);
    }

    fn on_evaluation_blocked(&self) {
        self.blocked_evaluations_total.fetch_add(1, Ordering::Relaxed);
    }

    fn on_tokenized_spans(&self, count: u32) {
        self.tokenized_spans_total.inc_by(count as u64);
    }

    fn on_rehydrated_tokens(&self, count: u32) {
        self.rehydrated_tokens_total.inc_by(count as u64);
    }

    fn on_unrestored_tokens(&self, count: u32) {
        self.unrestored_tokens_total.inc_by(count as u64);
    }

    fn on_llm_final_action(&self, action: PolicyAction) {
        match action {
            PolicyAction::Allow => {
                self.llm_action_allow_total.fetch_add(1, Ordering::Relaxed);
            }
            PolicyAction::Mask => {
                self.llm_action_mask_total.fetch_add(1, Ordering::Relaxed);
            }
            PolicyAction::Replace => {
                self.llm_action_replace_total.fetch_add(1, Ordering::Relaxed);
            }
            PolicyAction::Redact => {
                self.llm_action_redact_total.fetch_add(1, Ordering::Relaxed);
            }
            PolicyAction::Block => {
                self.llm_action_block_total.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn on_llm_blocked_request(&self) {
        self.llm_blocked_requests_total.fetch_add(1, Ordering::Relaxed);
    }

    fn on_llm_upstream_status(&self, status: u16) {
        match status {
            200..=299 => {
                self.llm_upstream_2xx_total.fetch_add(1, Ordering::Relaxed);
            }
            400..=499 => {
                self.llm_upstream_4xx_total.fetch_add(1, Ordering::Relaxed);
            }
            500..=599 => {
                self.llm_upstream_5xx_total.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
    }

    fn on_llm_request_duration_ms(&self, duration_ms: u64) {
        self.llm_request_duration_ms_total.fetch_add(duration_ms, Ordering::Relaxed);
    }

    fn on_model_resolution(&self) {
        self.model_resolution_total.inc();
    }

    fn on_model_resolution_failed(&self) {
        self.model_resolution_failed_total.inc();
    }

    fn on_models_catalog_request(&self) {
        self.models_catalog_requests_total.inc();
    }

    fn on_mcp_tool_call(&self) {
        self.mcp_tool_calls_total.fetch_add(1, Ordering::Relaxed);
    }

    fn on_mcp_tool_call_blocked(&self) {
        self.mcp_tool_calls_blocked_total.fetch_add(1, Ordering::Relaxed);
    }

    fn on_mcp_tool_call_duration_ms(&self, duration_ms: u64) {
        self.mcp_tool_call_duration_ms_total.fetch_add(duration_ms, Ordering::Relaxed);
    }

    fn on_prompt_injection_evaluation(&self, outcome: &PromptInjectionOutcome) {
        let source = constrain_pi_source(outcome.source.as_str());
        let provider = constrain_pi_provider(&outcome.provider);

        self.prompt_injection_evaluations_total
            .with_label_values(&[source, constrain_pi_decision(outcome.decision.as_str())])
            .inc();
        self.prompt_injection_chunks_total
            .with_label_values(&[source])
            .inc_by(outcome.chunks_processed as u64);
        self.prompt_injection_detector_duration_seconds
            .with_label_values(&[provider, constrain_pi_model(&outcome.model_id)])
            .observe((outcome.duration_ms as f64 / 1_000.0).max(0.0));

        if outcome.classification == Some(PromptInjectionClassification::Injection) {
            self.prompt_injection_detected_total
                .with_label_values(&[source, provider, constrain_pi_model(&outcome.model_id)])
                .inc();
        }
        if outcome.decision == PromptInjectionDecision::Block {
            self.prompt_injection_blocked_total.with_label_values(&[source]).inc();
        }
        if outcome.degraded {
            self.prompt_injection_detector_errors_total
                .with_label_values(&[source, constrain_pi_fail_mode(outcome.fail_mode.as_str())])
                .inc();
        }
    }

    fn on_prompt_guard_dispatch(&self, outcome: GuardDispatchOutcome, reason: GuardDispatchReason) {
        crate::prompt_guard::record(&self.prompt_guard_dispatches_total, outcome, reason);
    }

    fn on_request_outcome(&self, route: &str, path_class: &str, status: u16, decision: &str) {
        self.requests_total
            .with_label_values(&[
                constrain_route(route),
                constrain_path_class(path_class),
                status_class(status),
                constrain_decision(decision),
            ])
            .inc();
    }

    fn on_blocked_request(&self, route: &str, block_reason: &str, policy_profile: &str) {
        self.blocked_total
            .with_label_values(&[
                constrain_route(route),
                constrain_block_reason(block_reason),
                constrain_profile(policy_profile),
            ])
            .inc();
    }

    fn on_rate_limit_event(
        &self,
        route: &str,
        limit_kind: &str,
        decision: &str,
        policy_profile: &str,
    ) {
        self.rate_limit_events_total
            .with_label_values(&[
                constrain_route(route),
                constrain_limit_kind(limit_kind),
                constrain_rate_limit_decision(decision),
                constrain_profile(policy_profile),
            ])
            .inc();
    }

    fn on_upstream_error(&self, route: &str, provider: &str, error_class: &str) {
        self.upstream_errors_total
            .with_label_values(&[
                constrain_route(route),
                constrain_provider(provider),
                constrain_error_class(error_class),
            ])
            .inc();
    }

    fn on_auth_decision(&self, auth_mode: &str, stage: &str, decision: &str) {
        self.auth_decisions_total
            .with_label_values(&[
                constrain_auth_mode(auth_mode),
                constrain_auth_stage(stage),
                constrain_auth_decision(decision),
            ])
            .inc();
    }

    fn on_responses_auth_stage(&self, auth_mode: &str, stage: &str, decision: &str) {
        self.on_auth_decision(auth_mode, stage, decision);
    }

    fn on_responses_upstream_error(&self, provider: &str, error_class: &str) {
        self.on_upstream_error("/v1/responses", provider, error_class);
    }

    fn on_request_duration_seconds(
        &self,
        route: &str,
        path_class: &str,
        decision: &str,
        seconds: f64,
    ) {
        self.request_duration_seconds
            .with_label_values(&[
                constrain_route(route),
                constrain_path_class(path_class),
                constrain_decision(decision),
            ])
            .observe(seconds.max(0.0));
    }
}
