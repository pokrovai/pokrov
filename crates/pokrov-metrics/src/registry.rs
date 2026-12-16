use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use prometheus::{
    Encoder, HistogramOpts, HistogramVec, IntCounter, IntCounterVec, Opts, Registry, TextEncoder,
};

mod hooks;
mod labels;
#[cfg(test)]
mod tests;

#[derive(Debug)]
pub struct RuntimeMetricsRegistry {
    starting_total: AtomicU64,
    ready_total: AtomicU64,
    draining_total: AtomicU64,
    stopped_total: AtomicU64,
    requests_started_total: AtomicU64,
    requests_finished_total: AtomicU64,
    rule_hits_total: AtomicU64,
    transformed_payloads_total: AtomicU64,
    blocked_evaluations_total: AtomicU64,
    llm_action_allow_total: AtomicU64,
    llm_action_mask_total: AtomicU64,
    llm_action_replace_total: AtomicU64,
    llm_action_redact_total: AtomicU64,
    llm_action_block_total: AtomicU64,
    llm_blocked_requests_total: AtomicU64,
    llm_upstream_2xx_total: AtomicU64,
    llm_upstream_4xx_total: AtomicU64,
    llm_upstream_5xx_total: AtomicU64,
    llm_request_duration_ms_total: AtomicU64,
    mcp_tool_calls_total: AtomicU64,
    mcp_tool_calls_blocked_total: AtomicU64,
    mcp_tool_call_duration_ms_total: AtomicU64,
    prometheus_registry: Registry,
    requests_total: IntCounterVec,
    blocked_total: IntCounterVec,
    rate_limit_events_total: IntCounterVec,
    auth_decisions_total: IntCounterVec,
    upstream_errors_total: IntCounterVec,
    request_duration_seconds: HistogramVec,
    model_resolution_total: IntCounter,
    model_resolution_failed_total: IntCounter,
    models_catalog_requests_total: IntCounter,
    tokenized_spans_total: IntCounter,
    rehydrated_tokens_total: IntCounter,
    unrestored_tokens_total: IntCounter,
    prompt_injection_evaluations_total: IntCounterVec,
    prompt_injection_detected_total: IntCounterVec,
    prompt_injection_blocked_total: IntCounterVec,
    prompt_injection_detector_errors_total: IntCounterVec,
    prompt_injection_detector_duration_seconds: HistogramVec,
    prompt_injection_chunks_total: IntCounterVec,
    prompt_guard_dispatches_total: IntCounterVec,
    force_render_failure: AtomicBool,
}

impl RuntimeMetricsRegistry {
    pub fn new() -> Result<Self, prometheus::Error> {
        let prometheus_registry = Registry::new();
        let requests_total = IntCounterVec::new(
            Opts::new("pokrov_requests_total", "Total requests by route/path/status/decision"),
            &["route", "path_class", "status", "decision"],
        )?;
        let blocked_total = IntCounterVec::new(
            Opts::new("pokrov_blocked_total", "Total blocked requests"),
            &["route", "block_reason", "policy_profile"],
        )?;
        let rate_limit_events_total = IntCounterVec::new(
            Opts::new("pokrov_rate_limit_events_total", "Total rate limit events"),
            &["route", "limit_kind", "decision", "policy_profile"],
        )?;
        let auth_decisions_total = IntCounterVec::new(
            Opts::new("pokrov_auth_decisions_total", "Total auth stage decisions by mode"),
            &["auth_mode", "stage", "decision"],
        )?;
        let upstream_errors_total = IntCounterVec::new(
            Opts::new("pokrov_upstream_errors_total", "Total upstream errors"),
            &["route", "provider", "error_class"],
        )?;
        let request_duration_seconds = HistogramVec::new(
            HistogramOpts::new(
                "pokrov_request_duration_seconds",
                "Request duration histogram by route/path/decision",
            )
            .buckets(vec![0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5]),
            &["route", "path_class", "decision"],
        )?;
        let model_resolution_total = IntCounter::new(
            "pokrov_model_resolution_total",
            "Total successful model resolution attempts",
        )?;
        let model_resolution_failed_total = IntCounter::new(
            "pokrov_model_resolution_failed_total",
            "Total failed model resolution attempts",
        )?;
        let models_catalog_requests_total = IntCounter::new(
            "pokrov_models_catalog_requests_total",
            "Total requests to /v1/models catalog endpoint",
        )?;
        let tokenized_spans_total = IntCounter::new(
            "pokrov_tokenized_spans_total",
            "Total sensitive spans replaced with reversible [PKV_TOKEN] pseudonyms",
        )?;
        let rehydrated_tokens_total = IntCounter::new(
            "pokrov_rehydrated_tokens_total",
            "Total pseudonym tokens restored to original fragments on trusted paths",
        )?;
        let unrestored_tokens_total = IntCounter::new(
            "pokrov_unrestored_tokens_total",
            "Total __PKV_ markers observed in responses without a matching token",
        )?;
        // Prompt-injection metrics per spec §18; label sets are constrained to
        // bounded metadata values (source/provider/model/decision/fail_mode).
        let prompt_injection_evaluations_total = IntCounterVec::new(
            Opts::new(
                "pokrov_prompt_injection_evaluations_total",
                "Total prompt-injection evaluations by source/decision",
            ),
            &["source", "decision"],
        )?;
        let prompt_injection_detected_total = IntCounterVec::new(
            Opts::new(
                "pokrov_prompt_injection_detected_total",
                "Total contents classified as injection by source/provider/model",
            ),
            &["source", "provider", "model"],
        )?;
        let prompt_injection_blocked_total = IntCounterVec::new(
            Opts::new(
                "pokrov_prompt_injection_blocked_total",
                "Total contents withheld by the prompt-injection stage",
            ),
            &["source"],
        )?;
        let prompt_injection_detector_errors_total = IntCounterVec::new(
            Opts::new(
                "pokrov_prompt_injection_detector_errors_total",
                "Total degraded prompt-injection evaluations by source/fail_mode",
            ),
            &["source", "fail_mode"],
        )?;
        let prompt_injection_detector_duration_seconds = HistogramVec::new(
            HistogramOpts::new(
                "pokrov_prompt_injection_detector_duration_seconds",
                "Prompt-injection detector call duration by provider/model",
            )
            // Upper buckets cover configured detector timeouts, which can be
            // tens of seconds; without them long-running inferences would
            // collapse into +Inf.
            .buckets(vec![0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0]),
            &["provider", "model"],
        )?;
        let prompt_injection_chunks_total = IntCounterVec::new(
            Opts::new(
                "pokrov_prompt_injection_chunks_total",
                "Total detector context windows evaluated by source",
            ),
            &["source"],
        )?;
        // Per-guard dispatch accounting is aggregated by bounded outcome and
        // reason only; guard IDs, routes, models and requests stay out of
        // labels so the series cardinality is fixed.
        let prompt_guard_dispatches_total = crate::prompt_guard::counter()?;

        prometheus_registry.register(Box::new(requests_total.clone()))?;
        prometheus_registry.register(Box::new(blocked_total.clone()))?;
        prometheus_registry.register(Box::new(rate_limit_events_total.clone()))?;
        prometheus_registry.register(Box::new(auth_decisions_total.clone()))?;
        prometheus_registry.register(Box::new(upstream_errors_total.clone()))?;
        prometheus_registry.register(Box::new(request_duration_seconds.clone()))?;
        prometheus_registry.register(Box::new(model_resolution_total.clone()))?;
        prometheus_registry.register(Box::new(model_resolution_failed_total.clone()))?;
        prometheus_registry.register(Box::new(models_catalog_requests_total.clone()))?;
        prometheus_registry.register(Box::new(tokenized_spans_total.clone()))?;
        prometheus_registry.register(Box::new(rehydrated_tokens_total.clone()))?;
        prometheus_registry.register(Box::new(unrestored_tokens_total.clone()))?;
        prometheus_registry.register(Box::new(prompt_injection_evaluations_total.clone()))?;
        prometheus_registry.register(Box::new(prompt_injection_detected_total.clone()))?;
        prometheus_registry.register(Box::new(prompt_injection_blocked_total.clone()))?;
        prometheus_registry.register(Box::new(prompt_injection_detector_errors_total.clone()))?;
        prometheus_registry
            .register(Box::new(prompt_injection_detector_duration_seconds.clone()))?;
        prometheus_registry.register(Box::new(prompt_injection_chunks_total.clone()))?;
        prometheus_registry.register(Box::new(prompt_guard_dispatches_total.clone()))?;

        requests_total.with_label_values(&["other", "runtime", "2xx", "allowed"]);
        blocked_total.with_label_values(&["other", "policy", "strict"]);
        rate_limit_events_total.with_label_values(&["other", "requests", "blocked", "strict"]);
        auth_decisions_total.with_label_values(&["static", "gateway_auth", "pass"]);
        upstream_errors_total.with_label_values(&["other", "unknown", "transport"]);
        request_duration_seconds.with_label_values(&["other", "runtime", "allowed"]);
        prompt_injection_evaluations_total.with_label_values(&["other", "allow"]);
        prompt_injection_detected_total.with_label_values(&["other", "none", "none"]);
        prompt_injection_blocked_total.with_label_values(&["other"]);
        prompt_injection_detector_errors_total.with_label_values(&["other", "fail_open"]);
        prompt_injection_detector_duration_seconds.with_label_values(&["none", "none"]);
        prompt_injection_chunks_total.with_label_values(&["other"]);
        // Pre-seed the complete valid pair set so zero-dispatch runs render
        // explicit zero series instead of an empty (vacuously passing) set.
        crate::prompt_guard::preseed(&prompt_guard_dispatches_total);

        Ok(Self {
            starting_total: AtomicU64::new(0),
            ready_total: AtomicU64::new(0),
            draining_total: AtomicU64::new(0),
            stopped_total: AtomicU64::new(0),
            requests_started_total: AtomicU64::new(0),
            requests_finished_total: AtomicU64::new(0),
            rule_hits_total: AtomicU64::new(0),
            transformed_payloads_total: AtomicU64::new(0),
            blocked_evaluations_total: AtomicU64::new(0),
            tokenized_spans_total,
            rehydrated_tokens_total,
            unrestored_tokens_total,
            llm_action_allow_total: AtomicU64::new(0),
            llm_action_mask_total: AtomicU64::new(0),
            llm_action_replace_total: AtomicU64::new(0),
            llm_action_redact_total: AtomicU64::new(0),
            llm_action_block_total: AtomicU64::new(0),
            llm_blocked_requests_total: AtomicU64::new(0),
            llm_upstream_2xx_total: AtomicU64::new(0),
            llm_upstream_4xx_total: AtomicU64::new(0),
            llm_upstream_5xx_total: AtomicU64::new(0),
            llm_request_duration_ms_total: AtomicU64::new(0),
            mcp_tool_calls_total: AtomicU64::new(0),
            mcp_tool_calls_blocked_total: AtomicU64::new(0),
            mcp_tool_call_duration_ms_total: AtomicU64::new(0),
            prometheus_registry,
            requests_total,
            blocked_total,
            rate_limit_events_total,
            auth_decisions_total,
            upstream_errors_total,
            request_duration_seconds,
            model_resolution_total,
            model_resolution_failed_total,
            models_catalog_requests_total,
            prompt_injection_evaluations_total,
            prompt_injection_detected_total,
            prompt_injection_blocked_total,
            prompt_injection_detector_errors_total,
            prompt_injection_detector_duration_seconds,
            prompt_injection_chunks_total,
            prompt_guard_dispatches_total,
            force_render_failure: AtomicBool::new(false),
        })
    }

    pub fn render_prometheus(&self) -> Result<String, String> {
        if self.force_render_failure.load(Ordering::Relaxed) {
            return Err("forced metrics rendering failure".to_string());
        }
        let mut buffer = Vec::new();
        let metric_families = self.prometheus_registry.gather();
        let encoder = TextEncoder::new();
        encoder.encode(&metric_families, &mut buffer).map_err(|error| format!("{error}"))?;
        String::from_utf8(buffer).map_err(|error| error.to_string())
    }

    pub fn snapshot(&self) -> RuntimeMetricsSnapshot {
        RuntimeMetricsSnapshot {
            starting_total: self.starting_total.load(Ordering::Relaxed),
            ready_total: self.ready_total.load(Ordering::Relaxed),
            draining_total: self.draining_total.load(Ordering::Relaxed),
            stopped_total: self.stopped_total.load(Ordering::Relaxed),
            requests_started_total: self.requests_started_total.load(Ordering::Relaxed),
            requests_finished_total: self.requests_finished_total.load(Ordering::Relaxed),
            rule_hits_total: self.rule_hits_total.load(Ordering::Relaxed),
            transformed_payloads_total: self.transformed_payloads_total.load(Ordering::Relaxed),
            blocked_evaluations_total: self.blocked_evaluations_total.load(Ordering::Relaxed),
            tokenized_spans_total: self.tokenized_spans_total.get() as u64,
            rehydrated_tokens_total: self.rehydrated_tokens_total.get() as u64,
            unrestored_tokens_total: self.unrestored_tokens_total.get() as u64,
            llm_action_allow_total: self.llm_action_allow_total.load(Ordering::Relaxed),
            llm_action_mask_total: self.llm_action_mask_total.load(Ordering::Relaxed),
            llm_action_replace_total: self.llm_action_replace_total.load(Ordering::Relaxed),
            llm_action_redact_total: self.llm_action_redact_total.load(Ordering::Relaxed),
            llm_action_block_total: self.llm_action_block_total.load(Ordering::Relaxed),
            llm_blocked_requests_total: self.llm_blocked_requests_total.load(Ordering::Relaxed),
            llm_upstream_2xx_total: self.llm_upstream_2xx_total.load(Ordering::Relaxed),
            llm_upstream_4xx_total: self.llm_upstream_4xx_total.load(Ordering::Relaxed),
            llm_upstream_5xx_total: self.llm_upstream_5xx_total.load(Ordering::Relaxed),
            llm_request_duration_ms_total: self
                .llm_request_duration_ms_total
                .load(Ordering::Relaxed),
            mcp_tool_calls_total: self.mcp_tool_calls_total.load(Ordering::Relaxed),
            mcp_tool_calls_blocked_total: self.mcp_tool_calls_blocked_total.load(Ordering::Relaxed),
            mcp_tool_call_duration_ms_total: self
                .mcp_tool_call_duration_ms_total
                .load(Ordering::Relaxed),
        }
    }

    pub fn set_force_render_failure(&self, forced: bool) {
        self.force_render_failure.store(forced, Ordering::Relaxed);
    }
}

impl Default for RuntimeMetricsRegistry {
    fn default() -> Self {
        Self::new().expect("prometheus metrics registry must initialize")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct RuntimeMetricsSnapshot {
    pub starting_total: u64,
    pub ready_total: u64,
    pub draining_total: u64,
    pub stopped_total: u64,
    pub requests_started_total: u64,
    pub requests_finished_total: u64,
    pub rule_hits_total: u64,
    pub transformed_payloads_total: u64,
    pub blocked_evaluations_total: u64,
    pub tokenized_spans_total: u64,
    pub rehydrated_tokens_total: u64,
    pub unrestored_tokens_total: u64,
    pub llm_action_allow_total: u64,
    pub llm_action_mask_total: u64,
    pub llm_action_replace_total: u64,
    pub llm_action_redact_total: u64,
    pub llm_action_block_total: u64,
    pub llm_blocked_requests_total: u64,
    pub llm_upstream_2xx_total: u64,
    pub llm_upstream_4xx_total: u64,
    pub llm_upstream_5xx_total: u64,
    pub llm_request_duration_ms_total: u64,
    pub mcp_tool_calls_total: u64,
    pub mcp_tool_calls_blocked_total: u64,
    pub mcp_tool_call_duration_ms_total: u64,
}
