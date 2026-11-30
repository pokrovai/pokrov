use std::{sync::Arc, time::Instant};

use pokrov_config::{model::ResponseMetadataMode, normalize_model_key, UpstreamAuthMode};
use pokrov_core::{
    rehydrate::RehydrationMap,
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
    guards::{compose_chat_guards, GuardPlacement},
    normalize::{
        estimate_token_units, materialize_synthesized_instruction_role, normalize_request,
        normalize_responses_with_provenance, resolve_profile_id,
    },
    routing::{select_upstream_credential, ProviderRouteTable},
    types::{
        LLMProxyResponse, RouteMatchKind, UpstreamCredentialOrigin, RESPONSES_ENDPOINT,
    },
    upstream::UpstreamClient,
};
use support::{max_action, mode_as_str, TerminalEvent};

mod json_response;
mod streaming;
mod support;

#[cfg(test)]
mod input_policy_tests;

/// Bounded private reason for a qualifying match discarded at the shared cap.
const BLOCK_REASON_DETECTION_HIT_LIMIT: &str = "detection_hit_limit";
/// Bounded private reason for a required input evaluator that is not configured.
const BLOCK_REASON_INPUT_POLICY_UNAVAILABLE: &str = "input_policy_unavailable";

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
    block_reason: Option<&'static str>,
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
    /// True only when the response trace sink is actually configured. Live
    /// sanitized Chat delivery must be selected before headers, so this
    /// capability is retained at construction instead of inferred later.
    response_trace_active: bool,
}

impl LLMProxyHandler {
    pub fn new(
        evaluator: Option<Arc<SanitizationEngine>>,
        metrics: SharedRuntimeMetricsHooks,
        routes: ProviderRouteTable,
        response_metadata_mode: ResponseMetadataMode,
        #[cfg(feature = "llm_payload_trace")] payload_trace_sink: Option<LlmPayloadTraceSink>,
    ) -> Result<Self, LLMProxyError> {
        let upstream = UpstreamClient::new(metrics.clone())?;
        #[cfg(feature = "llm_payload_trace")]
        let upstream = upstream.with_payload_trace_sink(payload_trace_sink);
        let response_trace_active = upstream.response_trace_active();

        Ok(Self {
            evaluator,
            metrics,
            routes: Arc::new(routes),
            upstream,
            response_metadata_mode,
            response_trace_active,
        })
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
            false,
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
        synthesized_instruction: bool,
        api_key_profile: &str,
        auth_mode: UpstreamAuthMode,
        upstream_credential: Option<&str>,
    ) -> Result<LLMProxyResponse, LLMProxyError> {
        let started = Instant::now();
        let mut envelope = normalize_request(&request_id, payload)?;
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
        // The resolved carrier selects the synthesized instruction baseline
        // before policy. Explicit client roles are never remapped, and a later
        // policy change to this role is never repaired.
        materialize_synthesized_instruction_role(
            &mut envelope,
            route.guard_carrier,
            synthesized_instruction,
        );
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
        // Only a nonempty synthesized instruction or an explicit client
        // `developer` message requires a complete input evaluation. Legacy
        // requests keep their previous cap behavior.
        let requires_complete_input_policy = synthesized_instruction
            || envelope.messages.iter().any(|message| message.role == "developer");
        let mut sanitized_payload: Option<Value> = None;
        let mut rehydration_map = RehydrationMap::new();
        let mut input_blocked = false;
        let mut block_reason: Option<&'static str> = None;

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
            let hit_limit_reached = outcome.hit_limit_reached;
            rehydration_map = outcome.rehydration;
            let input_eval = outcome.result;

            final_action = max_action(final_action, input_eval.decision.final_action);
            total_hits = total_hits.saturating_add(input_eval.decision.rule_hits_total);
            sanitized_input = input_eval.transform.transformed_fields_count > 0;

            self.metrics.on_rule_hits(input_eval.decision.rule_hits_total);
            self.metrics.on_payload_transformed(input_eval.transform.transformed_fields_count);
            // A request that needed a complete evaluation reports truncation
            // even when the retained hits already block on their own.
            let truncation_reason = (requires_complete_input_policy && hit_limit_reached)
                .then_some(BLOCK_REASON_DETECTION_HIT_LIMIT);
            if input_eval.transform.blocked || truncation_reason.is_some() {
                input_blocked = true;
                block_reason = truncation_reason;
            }
            if rehydration_map.spans_total() > 0 {
                self.metrics.on_tokenized_spans(rehydration_map.spans_total());
            }

            if input_blocked {
                final_action = PolicyAction::Block;
            } else if let Some(sanitized) = input_eval.transform.sanitized_payload {
                let mut sanitized = sanitized;
                restore_tool_definitions(&envelope.original_payload, &mut sanitized);
                sanitized_payload = Some(sanitized);
            }
        } else if requires_complete_input_policy {
            input_blocked = true;
            block_reason = Some(BLOCK_REASON_INPUT_POLICY_UNAVAILABLE);
            final_action = PolicyAction::Block;
        }

        if input_blocked {
            self.metrics.on_evaluation_blocked();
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
                final_action: PolicyAction::Block,
                rule_hits_total: total_hits,
                blocked: true,
                block_reason,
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

        let mut sanitized_payload =
            sanitized_payload.unwrap_or_else(|| envelope.original_payload.clone());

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
                block_reason: None,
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

        // Composition runs once on the owned sanitized payload after every
        // local check and before the transport split. The pre-policy baseline
        // stays borrowed from the envelope for single-slot role alignment.
        let guard_placement: Option<GuardPlacement> =
            route.guard_plan.as_deref().map(|plan| {
                compose_chat_guards(
                    &mut sanitized_payload,
                    route.guard_carrier,
                    plan,
                    &envelope.original_payload,
                )
            });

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
                    guard_placement,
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
            guard_placement,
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
        let normalized = normalize_responses_with_provenance(&request_id, payload)?;
        self.handle_chat_completion_for_endpoint(
            RESPONSES_ENDPOINT,
            request_id,
            normalized.payload,
            normalized.synthesized_instruction,
            api_key_profile,
            auth_mode,
            upstream_credential,
        )
        .await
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
            block_reason: context.block_reason,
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
            block_reason: event.block_reason,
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
#[path = "tests.rs"]
mod tests;
