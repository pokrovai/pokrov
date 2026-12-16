//! Native Codex request envelope validation and input enforcement.

use http::HeaderMap;
use pokrov_config::UpstreamAuthMode;
use pokrov_core::{
    rehydrate::RehydrationMap,
    types::{EvaluateRequest, EvaluationMode, PathClass, PolicyAction},
};
use serde_json::Value;

use crate::{
    errors::LLMProxyError,
    handler::{
        override_payload_model, streaming::passthrough::StreamEnd, LLMProxyHandler,
    },
    normalize::{estimate_token_units, resolve_profile_id},
    types::{CodexEndpoint, RouteResolution},
};

use super::{
    audit::route_model_label,
    structure::{ArgumentSlots, StructuralFields},
    CodexAudit,
};

const UNSUPPORTED_GUARD_COMBINATION: &str =
    "native Codex passthrough does not support active prompt guards";

/// Validated native Responses envelope with its protocol fields intact.
pub struct NativeEnvelope {
    /// Requested model name used for routing and forwarded verbatim.
    pub model: String,
    /// Whether the native request selected SSE streaming.
    pub stream: bool,
    /// Validated native request payload before policy evaluation.
    pub payload: Value,
}

impl NativeEnvelope {
    /// Validates the native envelope shape for the selected endpoint without
    /// converting it to a Chat request.
    pub fn parse(
        request_id: &str,
        endpoint: CodexEndpoint,
        payload: Value,
    ) -> Result<Self, LLMProxyError> {
        let object = payload.as_object().ok_or_else(|| {
            LLMProxyError::invalid_request(request_id, "request body must be a JSON object")
        })?;
        let model = object
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                LLMProxyError::invalid_request(
                    request_id,
                    "field 'model' must be a non-empty string",
                )
            })?
            .to_string();
        let stream = match object.get("stream") {
            None => false,
            Some(Value::Bool(stream)) => *stream,
            Some(_) => {
                return Err(LLMProxyError::invalid_request(
                    request_id,
                    "field 'stream' must be a boolean",
                ));
            }
        };
        if endpoint == CodexEndpoint::Compact && stream {
            return Err(LLMProxyError::invalid_request(
                request_id,
                "compact requests do not support streaming",
            ));
        }
        match object.get("instructions") {
            None | Some(Value::Null) | Some(Value::String(_)) => {}
            Some(_) => {
                return Err(LLMProxyError::invalid_request(
                    request_id,
                    "field 'instructions' must be a string or null",
                ));
            }
        }
        let input = object.get("input").ok_or_else(|| {
            LLMProxyError::invalid_request(request_id, "field 'input' is required")
        })?;
        validate_input(request_id, input)?;
        Ok(Self { model, stream, payload })
    }
}

/// Audit metadata collected during input preparation for its async owner.
#[derive(Default)]
pub(crate) struct InputAudit {
    bind_request: Option<(String, bool, u32)>,
    bind_route: Option<(String, String, UpstreamAuthMode)>,
    observe_input: Option<(PolicyAction, u32, u32)>,
    input_blocked: bool,
}

impl InputAudit {
    pub(crate) fn apply(self, audit: &mut CodexAudit) {
        if let Some((profile_id, stream, estimated_units)) = self.bind_request {
            audit.bind_request(&profile_id, stream, estimated_units);
        }
        if let Some((provider_id, model, mode)) = self.bind_route {
            audit.bind_route_parts(&provider_id, &model);
            audit.bind_auth_mode(mode);
        }
        if let Some((action, hits, spans)) = self.observe_input {
            audit.observe_input(action, hits, spans);
        }
        if self.input_blocked {
            audit.finish(StreamEnd::InputBlocked);
        }
    }
}

/// Input-sanitized native request ready for output dispatch.
pub struct PreparedCodexRequest {
    /// Winning provider route and its capability metadata.
    pub route: RouteResolution,
    /// Effective policy profile applied to request and response evaluation.
    pub profile_id: String,
    /// Whether the validated request selected native SSE streaming.
    pub stream: bool,
    /// Sanitized native request payload sent upstream.
    pub payload: Value,
    /// Request-scoped map used to restore permitted output tokens.
    pub rehydration: RehydrationMap,
    /// Validated allow-listed client protocol headers forwarded upstream.
    pub protocol_headers: HeaderMap,
}

impl LLMProxyHandler {
    /// Validates, decodes arguments in, and sanitizes one native request.
    ///
    /// The payload is evaluated once with the active profile and returned in
    /// its native shape with only decoded argument slots serialized back. The
    /// credential shape selects the native route slot.
    pub fn prepare_codex(
        &self,
        request_id: &str,
        endpoint: CodexEndpoint,
        payload: Value,
        gateway_profile: &str,
        global_mode: UpstreamAuthMode,
        shape: UpstreamAuthMode,
        audit: &mut CodexAudit,
    ) -> Result<PreparedCodexRequest, LLMProxyError> {
        let (result, report) = self.evaluate_codex_input(
            request_id,
            endpoint,
            payload,
            gateway_profile,
            global_mode,
            shape,
        );
        report.apply(audit);
        result
    }

    pub(crate) fn evaluate_codex_input(
        &self,
        request_id: &str,
        endpoint: CodexEndpoint,
        payload: Value,
        gateway_profile: &str,
        global_mode: UpstreamAuthMode,
        shape: UpstreamAuthMode,
    ) -> (Result<PreparedCodexRequest, LLMProxyError>, InputAudit) {
        let mut audit = InputAudit::default();
        let result = self.prepare_codex_inner(
            request_id,
            endpoint,
            payload,
            gateway_profile,
            global_mode,
            shape,
            &mut audit,
        );
        (result, audit)
    }

    fn prepare_codex_inner(
        &self,
        request_id: &str,
        endpoint: CodexEndpoint,
        payload: Value,
        gateway_profile: &str,
        global_mode: UpstreamAuthMode,
        shape: UpstreamAuthMode,
        audit: &mut InputAudit,
    ) -> Result<PreparedCodexRequest, LLMProxyError> {
        let envelope = NativeEnvelope::parse(request_id, endpoint, payload)?;
        let route = match self.routes.resolve_codex(request_id, &envelope.model, shape) {
            Ok(route) => {
                self.metrics.on_model_resolution();
                route
            }
            Err(error) => {
                self.metrics.on_model_resolution_failed();
                return Err(error);
            }
        };
        let profile_id = resolve_profile_id(
            None,
            gateway_profile,
            route.provider_profile_id.as_deref(),
            self.default_profile_id(),
        );
        let estimated_units = estimate_token_units(&envelope.payload);
        let effective_mode = route.effective_auth_mode(global_mode);
        audit.bind_request = Some((profile_id.clone(), envelope.stream, estimated_units));
        audit.bind_route =
            Some((route.provider_id.clone(), route_model_label(&route), effective_mode));

        match effective_mode {
            UpstreamAuthMode::Passthrough => {}
            UpstreamAuthMode::Static => {
                let has_key =
                    route.api_key.as_deref().is_some_and(|key| !key.trim().is_empty());
                if !has_key {
                    return Err(LLMProxyError::route_unavailable(
                        request_id,
                        Some(route.provider_id.clone()),
                        "provider is unavailable",
                    ));
                }
            }
        }
        if route.guard_plan.is_some() {
            return Err(LLMProxyError::invalid_request(
                request_id,
                UNSUPPORTED_GUARD_COMBINATION,
            ));
        }

        let mut payload = envelope.payload;
        let slots = ArgumentSlots::decode(&mut payload).map_err(|error| {
            LLMProxyError::invalid_request(
                request_id,
                format!("invalid function call arguments: {error}"),
            )
        })?;
        let structural = StructuralFields::capture(&payload);

        let Some(evaluator) = self.evaluator.as_ref() else {
            self.metrics.on_evaluation_blocked();
            audit.observe_input = Some((PolicyAction::Block, 0, 0));
            audit.input_blocked = true;
            return Err(policy_blocked(request_id));
        };

        let outcome = evaluator
            .evaluate_with_rehydration(EvaluateRequest {
                request_id: request_id.to_string(),
                profile_id: profile_id.clone(),
                mode: EvaluationMode::Enforce,
                payload,
                path_class: PathClass::Llm,
                effective_language: "en".to_string(),
                entity_scope_filters: Vec::new(),
                recognizer_family_filters: Vec::new(),
                allowlist_additions: Vec::new(),
            })
            .map_err(|error| {
                LLMProxyError::invalid_request(
                    request_id,
                    format!("failed to evaluate input policy: {error}"),
                )
            })?;

        let rehydration = outcome.rehydration;
        let input_eval = outcome.result;
        let action = input_eval.decision.final_action;
        let hits = input_eval.decision.rule_hits_total;
        let transformed = input_eval.transform.transformed_fields_count;
        let spans = rehydration.spans_total();
        self.metrics.on_rule_hits(hits);
        self.metrics.on_payload_transformed(transformed);
        if spans > 0 {
            self.metrics.on_tokenized_spans(spans);
        }
        audit.observe_input = Some((action, hits, spans));

        if input_eval.transform.blocked {
            self.metrics.on_evaluation_blocked();
            audit.input_blocked = true;
            return Err(policy_blocked(request_id));
        }
        let Some(mut sanitized) = input_eval.transform.sanitized_payload else {
            self.metrics.on_evaluation_blocked();
            audit.input_blocked = true;
            return Err(policy_blocked(request_id));
        };

        if !structural.unchanged(&sanitized) {
            self.metrics.on_evaluation_blocked();
            audit.input_blocked = true;
            return Err(LLMProxyError::policy_blocked(
                request_id,
                "a protocol structural field was modified by policy",
            ));
        }
        override_payload_model(&mut sanitized, &route.canonical_model);
        slots.encode(&mut sanitized).map_err(|error| {
            LLMProxyError::invalid_request(
                request_id,
                format!("invalid sanitized function call arguments: {error}"),
            )
        })?;

        Ok(PreparedCodexRequest {
            route,
            profile_id,
            stream: envelope.stream,
            payload: sanitized,
            rehydration,
            protocol_headers: HeaderMap::new(),
        })
    }
}

fn policy_blocked(request_id: &str) -> LLMProxyError {
    LLMProxyError::policy_blocked(
        request_id,
        "request blocked by active profile policy",
    )
}

fn validate_input(request_id: &str, input: &Value) -> Result<(), LLMProxyError> {
    match input {
        Value::String(_) => Ok(()),
        Value::Array(items) => {
            if items.is_empty() {
                return Err(LLMProxyError::invalid_request(
                    request_id,
                    "field 'input' must contain at least one item",
                ));
            }
            for (index, item) in items.iter().enumerate() {
                validate_input_item(request_id, index, item)?;
            }
            Ok(())
        }
        _ => Err(LLMProxyError::invalid_request(
            request_id,
            "field 'input' must be a string or an array of structured input items",
        )),
    }
}

fn validate_input_item(
    request_id: &str,
    index: usize,
    item: &Value,
) -> Result<(), LLMProxyError> {
    let object = item.as_object().ok_or_else(|| {
        LLMProxyError::invalid_request(
            request_id,
            format!("input[{index}] must be a structured input item"),
        )
    })?;

    let item_type = match object.get("type") {
        None => None,
        Some(Value::String(value)) if !value.trim().is_empty() => Some(value.as_str()),
        Some(_) => {
            return Err(LLMProxyError::invalid_request(
                request_id,
                format!("input[{index}] 'type' must be a non-empty string"),
            ));
        }
    };
    let role = match object.get("role") {
        None => None,
        Some(Value::String(value)) if !value.trim().is_empty() => Some(value.as_str()),
        Some(_) => {
            return Err(LLMProxyError::invalid_request(
                request_id,
                format!("input[{index}] 'role' must be a non-empty string"),
            ));
        }
    };
    if item_type.is_none() && role.is_none() {
        return Err(LLMProxyError::invalid_request(
            request_id,
            format!("input[{index}] requires a string 'type' or 'role'"),
        ));
    }

    let message_like = item_type.is_none() || item_type == Some("message");
    if message_like {
        if role.is_none() {
            return Err(LLMProxyError::invalid_request(
                request_id,
                format!("input[{index}] message requires a non-empty 'role'"),
            ));
        }
        match object.get("content") {
            Some(Value::String(_)) | Some(Value::Array(_)) => {}
            Some(_) => {
                return Err(LLMProxyError::invalid_request(
                    request_id,
                    format!("input[{index}] 'content' must be a string or array"),
                ));
            }
            None => {
                return Err(LLMProxyError::invalid_request(
                    request_id,
                    format!("input[{index}] message requires 'content'"),
                ));
            }
        }
    }
    Ok(())
}
