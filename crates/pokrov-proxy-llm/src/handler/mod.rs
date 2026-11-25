use std::{sync::Arc, time::Instant};

use pokrov_config::{model::ResponseMetadataMode, normalize_model_key, UpstreamAuthMode};
use pokrov_core::{
    rehydrate::{rehydrate_value, RehydrationMap},
    types::{EvaluateRequest, EvaluationMode, PathClass, PolicyAction},
    SanitizationEngine,
};
use pokrov_metrics::hooks::SharedRuntimeMetricsHooks;
use serde_json::Value;

#[cfg(feature = "llm_payload_trace")]
use crate::trace::LlmPayloadTraceSink;
use crate::{
    audit::LLMAuditEvent,
    errors::LLMProxyError,
    normalize::{
        estimate_token_units, normalize_request, normalize_responses_payload, resolve_profile_id,
    },
    redaction::SecretScrubber,
    routing::{select_upstream_credential, ProviderRouteTable},
    types::{
        LLMProxyBody, LLMProxyResponse, RouteMatchKind, RouteResolution,
        UpstreamCredentialOrigin, UpstreamJsonResponse, RESPONSES_ENDPOINT,
    },
    upstream::UpstreamClient,
};
use support::{
    attach_pokrov_metadata, attach_request_id, max_action, mode_as_str, ResponseMetadataContext,
    TerminalEvent,
};

mod streaming;
mod support;

struct ErrorEventContext<'a> {
    started: Instant,
    endpoint: &'static str,
    request_id: &'a str,
    profile_id: &'a str,
    provider_id: Option<String>,
    model: &'a str,
    stream: bool,
    final_action: PolicyAction,
    total_hits: u32,
    upstream_status: Option<u16>,
    auth_mode: &'a str,
    credential_origin: UpstreamCredentialOrigin,
    tokenized_spans_total: u32,
    rehydrated_tokens_total: u32,
    unrestored_tokens_total: u32,
}

#[derive(Clone)]
pub struct LLMProxyHandler {
    evaluator: Option<Arc<SanitizationEngine>>,
    metrics: SharedRuntimeMetricsHooks,
    routes: Arc<ProviderRouteTable>,
    upstream: UpstreamClient,
    response_metadata_mode: ResponseMetadataMode,
}

impl LLMProxyHandler {
    pub fn new(
        evaluator: Option<Arc<SanitizationEngine>>,
        metrics: SharedRuntimeMetricsHooks,
        routes: ProviderRouteTable,
        response_metadata_mode: ResponseMetadataMode,
        #[cfg(feature = "llm_payload_trace")] payload_trace_sink: Option<LlmPayloadTraceSink>,
    ) -> Result<Self, LLMProxyError> {
        let upstream = UpstreamClient::new()?;
        #[cfg(feature = "llm_payload_trace")]
        let upstream = upstream.with_payload_trace_sink(payload_trace_sink);

        Ok(Self { evaluator, metrics, routes: Arc::new(routes), upstream, response_metadata_mode })
    }

    pub fn routes_loaded(&self) -> bool {
        self.routes.routes_loaded()
    }

    pub fn default_profile_id(&self) -> &str {
        self.routes.default_profile_id()
    }

    pub fn model_catalog(&self) -> &[crate::routing::ModelCatalogEntry] {
        self.routes.model_catalog()
    }

    pub async fn handle_chat_completion(
        &self,
        request_id: String,
        payload: Value,
        api_key_profile: &str,
        auth_mode: UpstreamAuthMode,
        upstream_credential: Option<&str>,
    ) -> Result<LLMProxyResponse, LLMProxyError> {
        self.handle_chat_completion_for_endpoint(
            "/v1/chat/completions",
            request_id,
            payload,
            api_key_profile,
            auth_mode,
            upstream_credential,
        )
        .await
    }

    async fn handle_chat_completion_for_endpoint(
        &self,
        endpoint: &'static str,
        request_id: String,
        payload: Value,
        api_key_profile: &str,
        auth_mode: UpstreamAuthMode,
        upstream_credential: Option<&str>,
    ) -> Result<LLMProxyResponse, LLMProxyError> {
        let started = Instant::now();
        let envelope = normalize_request(&request_id, payload)?;
        let estimated_token_units = estimate_token_units(&envelope.original_payload);
        let route = match self.routes.resolve(&request_id, &envelope.model) {
            Ok(route) => {
                self.metrics.on_model_resolution();
                route
            }
            Err(error) => {
                self.metrics.on_model_resolution_failed();
                let log_model = self.routes.audit_model_for_log(&envelope.model);
                tracing::info!(
                    component = "llm_proxy",
                    action = "model_resolution",
                    request_id = %request_id,
                    route = %endpoint,
                    input_model_key = %log_model,
                    normalized_model_key = %normalize_model_key(&log_model),
                    resolution_status = %error.code().as_str(),
                );
                return Err(error);
            }
        };
        let audit_model = match route.match_kind {
            RouteMatchKind::Wildcard => route
                .matched_pattern
                .clone()
                .unwrap_or_else(|| "<wildcard>".to_string()),
            RouteMatchKind::Canonical | RouteMatchKind::Alias => envelope.model.clone(),
        };
        let normalized_audit_model_key = normalize_model_key(&audit_model);
        let log_canonical_model = match route.match_kind {
            RouteMatchKind::Wildcard => audit_model.as_str(),
            RouteMatchKind::Canonical | RouteMatchKind::Alias => route.canonical_model.as_str(),
        };
        tracing::info!(
            component = "llm_proxy",
            action = "model_resolution",
            request_id = %request_id,
            route = %endpoint,
            input_model_key = %audit_model,
            normalized_model_key = %normalized_audit_model_key,
            canonical_model = %log_canonical_model,
            resolved_model = %log_canonical_model,
            provider_id = %route.provider_id,
            match_kind = ?route.match_kind,
            resolution_status = "resolved",
        );
        let profile_id = resolve_profile_id(
            envelope.profile_hint.as_deref(),
            api_key_profile,
            route.provider_profile_id.as_deref(),
            self.default_profile_id(),
        );
        tracing::info!(
            component = "llm_proxy",
            action = "request_received",
            request_id = %request_id,
            endpoint = %endpoint,
            model = %audit_model,
            provider_id = %route.provider_id,
            profile_id = %profile_id,
            stream = envelope.stream,
        );

        let mut final_action = PolicyAction::Allow;
        let mut total_hits = 0u32;
        let mut sanitized_input = false;
        let mut sanitized_payload = envelope.original_payload.clone();
        let mut rehydration_map = RehydrationMap::new();

        if let Some(evaluator) = self.evaluator.as_ref() {
            let outcome = evaluator
                .evaluate_with_rehydration(EvaluateRequest {
                    request_id: request_id.clone(),
                    profile_id: profile_id.clone(),
                    mode: EvaluationMode::Enforce,
                    payload: envelope.original_payload.clone(),
                    path_class: PathClass::Llm,
                    effective_language: "en".to_string(),
                    entity_scope_filters: Vec::new(),
                    recognizer_family_filters: Vec::new(),
                    allowlist_additions: Vec::new(),
                })
                .map_err(|error| {
                    LLMProxyError::invalid_request(
                        request_id.clone(),
                        format!("failed to evaluate input policy: {error}"),
                    )
                })?;
            rehydration_map = outcome.rehydration;
            let input_eval = outcome.result;

            final_action = max_action(final_action, input_eval.decision.final_action);
            total_hits = total_hits.saturating_add(input_eval.decision.rule_hits_total);
            sanitized_input = input_eval.transform.transformed_fields_count > 0;

            self.metrics.on_rule_hits(input_eval.decision.rule_hits_total);
            self.metrics.on_payload_transformed(input_eval.transform.transformed_fields_count);
            if input_eval.transform.blocked {
                self.metrics.on_evaluation_blocked();
            }
            if rehydration_map.spans_total() > 0 {
                self.metrics.on_tokenized_spans(rehydration_map.spans_total());
            }

            if input_eval.transform.blocked {
                let error = LLMProxyError::policy_blocked(
                    request_id.clone(),
                    "request blocked by active profile policy",
                );
                self.emit_terminal_event(TerminalEvent {
                    request_id: &request_id,
                    endpoint,
                    profile_id: &profile_id,
                    provider_id: None,
                    model: &audit_model,
                    stream: envelope.stream,
                    final_action,
                    rule_hits_total: total_hits,
                    blocked: true,
                    upstream_status: None,
                    duration_ms: started.elapsed().as_millis() as u64,
                    estimated_token_units,
                    auth_mode: mode_as_str(auth_mode),
                    credential_origin: UpstreamCredentialOrigin::Config,
                    tokenized_spans_total: rehydration_map.spans_total(),
                    rehydrated_tokens_total: 0,
                    unrestored_tokens_total: 0,
                });
                return Err(error);
            }

            if let Some(sanitized) = input_eval.transform.sanitized_payload {
                sanitized_payload = sanitized;
                restore_tool_definitions(&envelope.original_payload, &mut sanitized_payload);
            }
        }

        // A wildcard route forwards the client model only while policy leaves
        // the `/model` field byte-identical. Any replacement would silently
        // change the upstream target identity, so the request fails closed.
        if route.match_kind == RouteMatchKind::Wildcard
            && !wildcard_model_unmodified(&envelope.original_payload, &sanitized_payload)
        {
            let error = LLMProxyError::policy_blocked(
                request_id.clone(),
                "model field was modified by policy for a wildcard route",
            );
            self.emit_terminal_event(TerminalEvent {
                request_id: &request_id,
                endpoint,
                profile_id: &profile_id,
                provider_id: None,
                model: &audit_model,
                stream: envelope.stream,
                final_action: PolicyAction::Block,
                rule_hits_total: total_hits,
                blocked: true,
                upstream_status: None,
                duration_ms: started.elapsed().as_millis() as u64,
                estimated_token_units,
                auth_mode: mode_as_str(auth_mode),
                credential_origin: UpstreamCredentialOrigin::Config,
                tokenized_spans_total: rehydration_map.spans_total(),
                rehydrated_tokens_total: 0,
                unrestored_tokens_total: 0,
            });
            return Err(error);
        }

        override_payload_model(&mut sanitized_payload, &route.canonical_model);
        let selected_credential =
            select_upstream_credential(auth_mode, &route, upstream_credential);
        if selected_credential.is_none() && matches!(auth_mode, UpstreamAuthMode::Passthrough) {
            return Err(LLMProxyError::invalid_request(
                request_id.clone(),
                "upstream credential is required in passthrough mode",
            ));
        }
        let credential_origin = selected_credential
            .as_ref()
            .map(|credential| credential.origin)
            .unwrap_or(UpstreamCredentialOrigin::Config);
        let upstream_credential = selected_credential.map(|credential| credential.token);

        if envelope.stream {
            return self
                .handle_stream_response(
                    started,
                    endpoint,
                    request_id,
                    profile_id,
                    audit_model,
                    route,
                    sanitized_payload,
                    final_action,
                    total_hits,
                    sanitized_input,
                    estimated_token_units,
                    auth_mode,
                    credential_origin,
                    upstream_credential.clone(),
                    rehydration_map,
                )
                .await;
        }

        self.handle_json_response(
            started,
            endpoint,
            request_id,
            profile_id,
            audit_model,
            route,
            sanitized_payload,
            final_action,
            total_hits,
            sanitized_input,
            estimated_token_units,
            auth_mode,
            credential_origin,
            upstream_credential,
            rehydration_map,
        )
        .await
    }

    pub async fn handle_responses(
        &self,
        request_id: String,
        payload: Value,
        api_key_profile: &str,
        auth_mode: UpstreamAuthMode,
        upstream_credential: Option<&str>,
    ) -> Result<LLMProxyResponse, LLMProxyError> {
        let normalized = normalize_responses_payload(&request_id, payload)?;
        self.handle_chat_completion_for_endpoint(
            RESPONSES_ENDPOINT,
            request_id,
            normalized,
            api_key_profile,
            auth_mode,
            upstream_credential,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_json_response(
        &self,
        started: Instant,
        endpoint: &'static str,
        request_id: String,
        profile_id: String,
        model: String,
        route: RouteResolution,
        sanitized_payload: Value,
        mut final_action: PolicyAction,
        mut total_hits: u32,
        sanitized_input: bool,
        estimated_token_units: u32,
        auth_mode: UpstreamAuthMode,
        credential_origin: UpstreamCredentialOrigin,
        upstream_credential: Option<String>,
        rehydration_map: RehydrationMap,
    ) -> Result<LLMProxyResponse, LLMProxyError> {
        let tokenized_spans_total = rehydration_map.spans_total();
        let route_scrubber = SecretScrubber::from_route(&route, None);
        #[cfg(feature = "llm_payload_trace")]
        let log_scrubber = SecretScrubber::from_route(&route, upstream_credential.as_deref());
        let upstream = self
            .upstream
            .execute_json(&request_id, &route, &sanitized_payload, upstream_credential.as_deref())
            .await;

        let UpstreamJsonResponse { status, mut body } = match upstream {
            Ok(response) => response,
            Err(error) => {
                self.emit_error_event(
                    ErrorEventContext {
                        started,
                        endpoint,
                        request_id: &request_id,
                        profile_id: &profile_id,
                        provider_id: Some(route.provider_id.clone()),
                        model: &model,
                        stream: false,
                        final_action,
                        total_hits,
                        upstream_status: error.upstream_status(),
                        auth_mode: mode_as_str(auth_mode),
                        credential_origin,
                        tokenized_spans_total,
                        rehydrated_tokens_total: 0,
                        unrestored_tokens_total: 0,
                    },
                    &error,
                );
                return Err(error);
            }
        };

        // Resolved provider credentials and configured auth headers are
        // Pokrov-owned secrets in every auth mode; scrub them before output
        // policy so a provider echo never reaches the client. The selected
        // passthrough credential is deliberately not part of this scrubber:
        // the client already owns it and its response body stays unchanged.
        route_scrubber.redact_json_in_place(&mut body);

        let mut sanitized_output = false;
        if route.output_sanitization {
            if let Some(evaluator) = self.evaluator.as_ref() {
                let output_eval = evaluator
                    .evaluate(EvaluateRequest {
                        request_id: request_id.clone(),
                        profile_id: profile_id.clone(),
                        mode: EvaluationMode::Enforce,
                        payload: body.clone(),
                        path_class: PathClass::Llm,
                        effective_language: "en".to_string(),
                        entity_scope_filters: Vec::new(),
                        recognizer_family_filters: Vec::new(),
                        allowlist_additions: Vec::new(),
                    })
                    .map_err(|error| {
                        LLMProxyError::invalid_request(
                            request_id.clone(),
                            format!("failed to evaluate output policy: {error}"),
                        )
                    })?;

                final_action = max_action(final_action, output_eval.decision.final_action);
                total_hits = total_hits.saturating_add(output_eval.decision.rule_hits_total);
                sanitized_output = output_eval.transform.transformed_fields_count > 0;

                if output_eval.transform.blocked {
                    let error = LLMProxyError::policy_blocked(
                        request_id.clone(),
                        "response blocked by active profile policy",
                    );
                    self.emit_error_event(
                        ErrorEventContext {
                            started,
                            endpoint,
                            request_id: &request_id,
                            profile_id: &profile_id,
                            provider_id: Some(route.provider_id.clone()),
                            model: &model,
                            stream: false,
                            final_action,
                            total_hits,
                            upstream_status: Some(status.as_u16()),
                            auth_mode: mode_as_str(auth_mode),
                            credential_origin,
                            tokenized_spans_total,
                            rehydrated_tokens_total: 0,
                            unrestored_tokens_total: 0,
                        },
                        &error,
                    );
                    return Err(error);
                }

                if let Some(sanitized) = output_eval.transform.sanitized_payload {
                    body = sanitized;
                }
            }
        }

        attach_request_id(&request_id, &route.provider_id, &mut body)?;
        if self.response_metadata_mode == ResponseMetadataMode::Enabled {
            attach_pokrov_metadata(
                ResponseMetadataContext {
                    request_id: &request_id,
                    profile_id: &profile_id,
                    provider_id: &route.provider_id,
                    final_action,
                    total_hits,
                    sanitized_input,
                    sanitized_output,
                    estimated_token_units,
                },
                &mut body,
            )?;
        }
        #[cfg(feature = "llm_payload_trace")]
        self.upstream.emit_response_trace(&request_id, &route, endpoint, &body, &log_scrubber);

        // Rehydration runs strictly after output policy evaluation and payload
        // tracing so restored originals are never re-scanned or traced.
        let (body, report) = rehydrate_value(body, &rehydration_map);
        if report.restored > 0 {
            self.metrics.on_rehydrated_tokens(report.restored);
        }
        if report.unrestored > 0 {
            self.metrics.on_unrestored_tokens(report.unrestored);
        }

        self.emit_terminal_event(TerminalEvent {
            request_id: &request_id,
            endpoint,
            profile_id: &profile_id,
            provider_id: Some(route.provider_id.clone()),
            model: &model,
            stream: false,
            final_action,
            rule_hits_total: total_hits,
            blocked: false,
            upstream_status: Some(status.as_u16()),
            duration_ms: started.elapsed().as_millis() as u64,
            estimated_token_units,
            auth_mode: mode_as_str(auth_mode),
            credential_origin,
            tokenized_spans_total,
            rehydrated_tokens_total: report.restored,
            unrestored_tokens_total: report.unrestored,
        });

        Ok(LLMProxyResponse { request_id, status, body: LLMProxyBody::Json(body) })
    }

    fn emit_error_event(&self, context: ErrorEventContext<'_>, error: &LLMProxyError) {
        self.emit_terminal_event(TerminalEvent {
            request_id: context.request_id,
            endpoint: context.endpoint,
            profile_id: context.profile_id,
            provider_id: context.provider_id,
            model: context.model,
            stream: context.stream,
            final_action: context.final_action,
            rule_hits_total: context.total_hits,
            blocked: matches!(error, LLMProxyError::PolicyBlocked { .. }),
            upstream_status: context.upstream_status.or_else(|| error.upstream_status()),
            duration_ms: context.started.elapsed().as_millis() as u64,
            estimated_token_units: 0,
            auth_mode: context.auth_mode,
            credential_origin: context.credential_origin,
            tokenized_spans_total: context.tokenized_spans_total,
            rehydrated_tokens_total: context.rehydrated_tokens_total,
            unrestored_tokens_total: context.unrestored_tokens_total,
        });
    }

    fn emit_terminal_event(&self, event: TerminalEvent<'_>) {
        let audit = LLMAuditEvent {
            request_id: event.request_id.to_string(),
            endpoint: event.endpoint.to_string(),
            profile_id: event.profile_id.to_string(),
            provider_id: event.provider_id,
            model: event.model.to_string(),
            stream: event.stream,
            final_action: event.final_action,
            rule_hits_total: event.rule_hits_total,
            blocked: event.blocked,
            upstream_status: event.upstream_status,
            duration_ms: event.duration_ms,
            estimated_token_units: event.estimated_token_units,
            auth_mode: event.auth_mode.to_string(),
            credential_origin: event.credential_origin,
            tokenized_spans_total: event.tokenized_spans_total,
            rehydrated_tokens_total: event.rehydrated_tokens_total,
            unrestored_tokens_total: event.unrestored_tokens_total,
        };
        audit.emit();

        self.metrics.on_llm_final_action(event.final_action);
        if event.blocked {
            self.metrics.on_llm_blocked_request();
        }
        if let Some(status) = event.upstream_status {
            self.metrics.on_llm_upstream_status(status);
        }
        self.metrics.on_llm_request_duration_ms(event.duration_ms);
    }
}

fn override_payload_model(payload: &mut Value, canonical_model: &str) {
    let Some(object) = payload.as_object_mut() else {
        return;
    };
    object.insert("model".to_string(), Value::String(canonical_model.to_string()));
}

/// Wildcard routes require the policy left the model leaf untouched; a missing
/// or non-string effective model also fails closed.
fn wildcard_model_unmodified(original_payload: &Value, sanitized_payload: &Value) -> bool {
    matches!(
        (
            original_payload.get("model"),
            sanitized_payload.get("model"),
        ),
        (Some(Value::String(original)), Some(Value::String(sanitized))) if original == sanitized
    )
}

/// Preserves original tool definitions so sanitization cannot break tool-calling contracts.
///
/// Tool schemas and names must remain byte-stable for upstream function-calling validation.
fn restore_tool_definitions(original_payload: &Value, sanitized_payload: &mut Value) {
    let Some(original_object) = original_payload.as_object() else {
        return;
    };
    let Some(sanitized_object) = sanitized_payload.as_object_mut() else {
        return;
    };

    if let Some(original_tools) = original_object.get("tools") {
        sanitized_object.insert("tools".to_string(), original_tools.clone());
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{restore_tool_definitions, wildcard_model_unmodified};

    #[test]
    fn wildcard_model_comparison_requires_identical_strings() {
        let original = json!({"model": "Zai/GLM-5.4"});
        assert!(wildcard_model_unmodified(&original, &json!({"model": "Zai/GLM-5.4"})));
        assert!(!wildcard_model_unmodified(&original, &json!({"model": "zai/glm-5.4"})));
        assert!(!wildcard_model_unmodified(&original, &json!({"model": "[PKV_TOKEN]"})));
        assert!(!wildcard_model_unmodified(&original, &json!({})));
        assert!(!wildcard_model_unmodified(&original, &json!({"model": 42})));
        assert!(!wildcard_model_unmodified(&json!({}), &json!({"model": 42})));
    }

    #[test]
    fn restore_tool_definitions_keeps_original_tools_payload() {
        let original = json!({
            "model": "qwen3.5:9b",
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "context7_resolve-library-id",
                        "parameters": {
                            "$schema": "https://json-schema.org/draft/2020-12/schema"
                        }
                    }
                }
            ]
        });
        let mut sanitized = json!({
            "model": "qwen3.5:9b",
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "***********************y-id",
                        "parameters": {
                            "$schema": "***********************************ema#"
                        }
                    }
                }
            ]
        });

        restore_tool_definitions(&original, &mut sanitized);

        assert_eq!(sanitized["tools"], original["tools"]);
    }
}
