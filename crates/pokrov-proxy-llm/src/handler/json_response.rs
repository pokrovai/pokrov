//! Non-streaming upstream dispatch and JSON response finalization.
//!
//! The module owns transport execution, response secret scrubbing, output
//! policy, metadata attachment and request-scoped restoration for JSON
//! responses. Terminal audit emission stays in the parent handler so both the
//! JSON and SSE paths share one event shape.

use std::time::Instant;

use http::HeaderMap;
use pokrov_config::{model::ResponseMetadataMode, UpstreamAuthMode};
use pokrov_core::{
    rehydrate::{rehydrate_value, RehydrationMap},
    types::{EvaluateRequest, EvaluationMode, PathClass, PolicyAction},
};
use serde_json::Value;

use crate::{
    errors::LLMProxyError,
    guards::GuardPlacement,
    redaction::SecretScrubber,
    types::{
        LLMProxyBody, LLMProxyResponse, RouteResolution, UpstreamCredentialOrigin,
        UpstreamJsonResponse,
    },
};

use super::{
    support::{
        attach_pokrov_metadata, attach_request_id, max_action, mode_as_str, ResponseMetadataContext,
        TerminalEvent,
    },
    ErrorEventContext, LLMProxyHandler,
};

impl LLMProxyHandler {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn handle_json_response(
        &self,
        started: Instant,
        endpoint: &'static str,
        request_id: String,
        profile_id: String,
        model: String,
        route: RouteResolution,
        sanitized_payload: Value,
        guard_placement: Option<GuardPlacement>,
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
        // Trace-only state is skipped for guarded routes; ordinary response
        // scrubbing above stays in force.
        #[cfg(feature = "llm_payload_trace")]
        let log_scrubber = route
            .guard_plan
            .is_none()
            .then(|| SecretScrubber::from_route(&route, upstream_credential.as_deref()));
        let upstream = self
            .upstream
            .execute_json(
                &request_id,
                &route,
                &sanitized_payload,
                guard_placement,
                upstream_credential.as_deref(),
            )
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
                        block_reason: None,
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
                            block_reason: None,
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
        if let Some(log_scrubber) = log_scrubber.as_ref() {
            self.upstream.emit_response_trace(
                &request_id,
                &route,
                endpoint,
                &body,
                log_scrubber,
            );
        }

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
            block_reason: None,
            upstream_status: Some(status.as_u16()),
            duration_ms: started.elapsed().as_millis() as u64,
            estimated_token_units,
            auth_mode: mode_as_str(auth_mode),
            credential_origin,
            tokenized_spans_total,
            rehydrated_tokens_total: report.restored,
            unrestored_tokens_total: report.unrestored,
        });

        Ok(LLMProxyResponse {
            request_id,
            status,
            headers: HeaderMap::new(),
            body: LLMProxyBody::Json(body),
        })
    }
}
