//! Native Codex Responses HTTP handlers.
//!
//! Both approved backend routes share one preflight: gateway authentication
//! before body parsing, model lookup and credential shape to select the native
//! authentication mode, mode-specific header validation, the shared request
//! context, bounded rate limiting and exact transfer of the request-owned
//! audit guard to the proxy handler.

use axum::{
    body::Body,
    extract::{FromRequest, Request, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json,
};
use pokrov_config::UpstreamAuthMode;
use pokrov_proxy_llm::{
    audit::LLMRateLimitAuditEvent,
    handler::codex::CodexAudit,
    types::{CodexCredentials, CodexEndpoint, CodexRequestAuth, LLMProxyBody, LLMProxyResponse},
    upstream::CODEX_PROTOCOL_HEADERS,
};
use serde_json::Value;

use super::{
    rate_limit::{estimate_json_token_units, evaluate_and_record_rate_limit},
    request_context::{
        parse_strict_bearer, resolve_request_context, RequestContextHooks,
        UpstreamCredentialRequirement, StrictBearer,
    },
    responses,
};
use crate::{
    app::{AppState, GatewayAuthContext, GatewayAuthMechanism, RateLimitReason},
    error::ApiError,
    middleware::NativeLocalBlock,
};

const X_POKROV_API_KEY: &str = "x-pokrov-api-key";
const CHATGPT_ACCOUNT_ID: &str = "chatgpt-account-id";
const INVALID_ACCOUNT_MESSAGE: &str =
    "Chatgpt-Account-Id header must be present exactly once with a non-empty value";
const STATIC_ACCOUNT_FORBIDDEN_MESSAGE: &str =
    "Chatgpt-Account-Id header must not be sent when upstream_auth_mode is static";
const PROTOCOL_HEADER_MAX_VALUE_BYTES: usize = 8192;
const PROTOCOL_HEADER_MAX_TOTAL_BYTES: usize = 16384;

/// Handles native Codex Responses requests at the approved backend route.
pub async fn handle_codex_responses(
    State(state): State<AppState>,
    Extension(request_id): Extension<String>,
    Extension(gateway_auth): Extension<GatewayAuthContext>,
    request: Request,
) -> Response {
    native_response(
        handle_codex(CodexEndpoint::Responses, state, request_id, gateway_auth, request).await,
    )
}

/// Handles native Codex compact requests at the approved backend route.
pub async fn handle_codex_compact(
    State(state): State<AppState>,
    Extension(request_id): Extension<String>,
    Extension(gateway_auth): Extension<GatewayAuthContext>,
    request: Request,
) -> Response {
    native_response(
        handle_codex(CodexEndpoint::Compact, state, request_id, gateway_auth, request).await,
    )
}

fn native_response(result: Result<Response, ApiError>) -> Response {
    match result {
        Ok(response) => response,
        Err(error) => {
            let block = match error.code {
                "policy_blocked" => Some(NativeLocalBlock::Policy),
                "rate_limit_exceeded" => Some(NativeLocalBlock::RateLimit),
                _ => None,
            };
            let mut response = error.into_response();
            if let Some(block) = block {
                response.extensions_mut().insert(block);
            }
            response
        }
    }
}

/// Selects the credential shape from account-header presence alone. Value
/// validity is enforced later by the selected mode's header validator.
fn codex_credential_shape(headers: &HeaderMap) -> UpstreamAuthMode {
    if headers.contains_key(CHATGPT_ACCOUNT_ID) {
        UpstreamAuthMode::Passthrough
    } else {
        UpstreamAuthMode::Static
    }
}

async fn handle_codex(
    endpoint: CodexEndpoint,
    state: AppState,
    request_id: String,
    gateway_auth: GatewayAuthContext,
    request: Request,
) -> Result<Response, ApiError> {
    let metadata_mode = state.llm.response_metadata_mode;
    let mut audit = CodexAudit::new(request_id.clone(), endpoint, state.metrics.clone());
    let (mut parts, body) = request.into_parts();
    let headers = std::mem::take(&mut parts.headers);

    // Gateway authentication precedes body parsing. Dedicated gateway-key
    // ambiguity is mode-independent and must fail before the body is read.
    if !gateway_auth.authenticated {
        audit.reject("gateway_unauthorized");
        return Err(ApiError::gateway_unauthorized(request_id)
            .with_response_metadata_mode(metadata_mode));
    }
    if gateway_auth.auth_mechanism == Some(GatewayAuthMechanism::ApiKey) {
        if let Err(error) = validate_gateway_header(&headers, &gateway_auth, &request_id) {
            audit.reject(error.code);
            return Err(error.with_response_metadata_mode(metadata_mode));
        }
    }
    let protocol_headers = match codex_protocol_headers(&headers) {
        Ok(protocol_headers) => protocol_headers,
        Err(mut error) => {
            error.request_id = request_id.clone();
            audit.reject(error.code);
            return Err(error.with_response_metadata_mode(metadata_mode));
        }
    };

    // The JSON extractor only needs the content-type header; keeping the
    // original credential-bearing header map avoids cloning it.
    if let Some(content_type) = headers.get(header::CONTENT_TYPE) {
        parts.headers.insert(header::CONTENT_TYPE, content_type.clone());
    }
    let request = Request::from_parts(parts, body);
    let payload = match Json::<Value>::from_request(request, &state).await {
        Ok(Json(payload)) => payload,
        Err(rejection) => {
            let error = responses::map_json_rejection(request_id, rejection)
                .with_response_metadata_mode(metadata_mode);
            audit.reject(error.code);
            return Err(error);
        }
    };

    let handler = state.llm.handler.clone();
    let model = payload
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.trim().is_empty());
    let credential_shape = codex_credential_shape(&headers);
    let native_auth_mode = handler.as_ref().and_then(|handler| {
        model.and_then(|model| {
            handler.codex_auth_mode_for_model(
                model,
                state.auth.upstream_auth_mode,
                credential_shape,
            )
        })
    });
    if let Some(mode) = native_auth_mode {
        audit.bind_auth_mode(mode);
    }

    let hooks = RequestContextHooks {
        on_auth_stage: responses::on_auth_stage,
        emit_auth_stage: responses::emit_auth_stage,
        map_error: None,
    };
    let (context, request_auth) = match native_auth_mode {
        Some(UpstreamAuthMode::Static) => {
            if let Err(error) =
                validate_static_codex_headers(&headers, &gateway_auth, &request_id)
            {
                audit.reject(error.code);
                return Err(error.with_response_metadata_mode(metadata_mode));
            }
            let context = match resolve_request_context(
                &state,
                &headers,
                &gateway_auth,
                &request_id,
                endpoint.path(),
                UpstreamCredentialRequirement::RequiredFor(UpstreamAuthMode::Static),
                &hooks,
            ) {
                Ok(context) => context,
                Err(error) => {
                    audit.reject(error.code);
                    return Err(error.with_response_metadata_mode(metadata_mode));
                }
            };
            (context, Some(CodexRequestAuth::Static))
        }
        Some(UpstreamAuthMode::Passthrough) => {
            let ValidatedCodexHeaders { bearer, account_id } =
                match validate_codex_headers(&headers, &gateway_auth, &request_id) {
                    Ok(value) => value,
                    Err(error) => {
                        audit.reject(error.code);
                        return Err(error.with_response_metadata_mode(metadata_mode));
                    }
                };
            if state.sanitization.profile_for_token(bearer).is_some() {
                audit.reject("upstream_credential_invalid");
                return Err(ApiError::upstream_credential_invalid(request_id)
                    .with_response_metadata_mode(metadata_mode));
            }
            let mut context = match resolve_request_context(
                &state,
                &headers,
                &gateway_auth,
                &request_id,
                endpoint.path(),
                UpstreamCredentialRequirement::ValidatedBearer(bearer),
                &hooks,
            ) {
                Ok(context) => context,
                Err(error) => {
                    audit.reject(error.code);
                    return Err(error.with_response_metadata_mode(metadata_mode));
                }
            };
            let Some(bearer) = context.upstream_credential.take() else {
                audit.reject("upstream_credential_missing");
                return Err(ApiError::upstream_credential_missing(request_id)
                    .with_response_metadata_mode(metadata_mode));
            };
            (
                context,
                Some(CodexRequestAuth::Passthrough(CodexCredentials::new(bearer, account_id))),
            )
        }
        None => {
            let context = match resolve_request_context(
                &state,
                &headers,
                &gateway_auth,
                &request_id,
                endpoint.path(),
                UpstreamCredentialRequirement::Optional,
                &hooks,
            ) {
                Ok(context) => context,
                Err(error) => {
                    audit.reject(error.code);
                    return Err(error.with_response_metadata_mode(metadata_mode));
                }
            };
            (context, None)
        }
    };

    let stream_requested = payload.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let estimated_units = estimate_json_token_units(&payload);
    audit.bind_request(&context.profile_id, stream_requested, estimated_units);

    if let Some(decision) = evaluate_and_record_rate_limit(
        &state,
        endpoint.path(),
        &context.rate_limit_key,
        &context.rate_limit_profile,
        estimated_units,
    )
    .await
    {
        if !matches!(decision.reason, RateLimitReason::WithinBudget) {
            LLMRateLimitAuditEvent {
                request_id: request_id.clone(),
                profile_id: context.profile_id.clone(),
                decision: if decision.allowed { "dry_run" } else { "blocked" }.to_string(),
                retry_after_ms: decision.retry_after_ms,
                limit: decision.limit,
                remaining: decision.remaining,
                reset_at_unix_ms: decision.reset_at_unix_ms,
            }
            .emit();
        }
        if !decision.allowed {
            audit.reject("rate_limit_exceeded");
            return Err(ApiError::rate_limit_exceeded(request_id, decision)
                .with_response_metadata_mode(metadata_mode));
        }
    }

    let Some(handler) = handler else {
        audit.reject("runtime_not_ready");
        return Err(ApiError::runtime_not_ready(request_id, "llm proxy is not ready")
            .with_response_metadata_mode(metadata_mode));
    };

    let response = handler
        .handle_codex(
            request_id.clone(),
            endpoint,
            payload,
            &context.profile_id,
            state.auth.upstream_auth_mode,
            request_auth,
            protocol_headers,
            audit,
        )
        .await
        .map_err(|error| {
            if error.code().as_str().starts_with("upstream_") && !error.is_route_unavailable() {
                let error_class = match error.upstream_status() {
                    Some(status) if (400..500).contains(&status) => "upstream_4xx",
                    Some(status) if (500..600).contains(&status) => "upstream_5xx",
                    _ => "transport",
                };
                state.metrics.on_upstream_error(
                    endpoint.path(),
                    error.provider_id().unwrap_or("unknown"),
                    error_class,
                );
            }
            ApiError::from_llm_proxy_for_codex(error)
                .with_response_metadata_mode(metadata_mode)
        })?;

    let LLMProxyResponse { status, headers, body, .. } = response;
    match body {
        LLMProxyBody::Json(body) => {
            let mut response = (status, Json(body)).into_response();
            apply_upstream_headers(&mut response, headers);
            Ok(response)
        }
        LLMProxyBody::Sse(body) => {
            let mut response = sse_response(status, Body::from(body));
            apply_upstream_headers(&mut response, headers);
            Ok(response)
        }
        LLMProxyBody::SseStream(stream) => {
            let mut response = sse_response(status, Body::from_stream(stream));
            apply_upstream_headers(&mut response, headers);
            Ok(response)
        }
    }
}

fn apply_upstream_headers(response: &mut Response, headers: HeaderMap) {
    for (name, value) in headers {
        // Sanitized header maps hold one value per name; `into_iter` yields
        // `None` only for additional values of the same name.
        if let Some(name) = name {
            response.headers_mut().insert(name, value);
        }
    }
}

/// Validated native request credentials and account identity.
#[derive(Debug)]
pub(super) struct ValidatedCodexHeaders<'a> {
    pub(super) bearer: &'a str,
    pub(super) account_id: HeaderValue,
}

/// Validates static-mode gateway credentials and rejects any account header.
/// A dedicated API key uses the same cardinality rules as passthrough; an
/// authenticated gateway Bearer must be unambiguous and cannot be mixed with
/// any gateway key header. An additional client OAuth header with a dedicated
/// key is ignored here.
pub(super) fn validate_static_codex_headers(
    headers: &HeaderMap,
    gateway_auth: &GatewayAuthContext,
    request_id: &str,
) -> Result<(), ApiError> {
    if !gateway_auth.authenticated {
        return Err(ApiError::gateway_unauthorized(request_id));
    }
    match gateway_auth.auth_mechanism {
        Some(GatewayAuthMechanism::ApiKey) => {
            validate_gateway_header(headers, gateway_auth, request_id)?;
        }
        Some(GatewayAuthMechanism::Bearer) => {
            if headers.contains_key(X_POKROV_API_KEY) {
                return Err(ApiError::gateway_unauthorized(request_id));
            }
            let mut values = headers.get_all(header::AUTHORIZATION).iter();
            let Some(value) = values.next() else {
                return Err(ApiError::gateway_unauthorized(request_id));
            };
            if values.next().is_some() || value.to_str().is_err() {
                return Err(ApiError::gateway_unauthorized(request_id));
            }
        }
        Some(GatewayAuthMechanism::InternalMtls)
        | Some(GatewayAuthMechanism::MeshMtls)
        | None => return Err(ApiError::gateway_unauthorized(request_id)),
    }
    if headers.contains_key(CHATGPT_ACCOUNT_ID) {
        return Err(ApiError::invalid_request(request_id, STATIC_ACCOUNT_FORBIDDEN_MESSAGE));
    }
    Ok(())
}

/// Validates the independent gateway credential, the single unambiguous OAuth
/// Bearer credential and the single nonempty account header.
pub(super) fn validate_codex_headers<'a>(
    headers: &'a HeaderMap,
    gateway_auth: &GatewayAuthContext,
    request_id: &str,
) -> Result<ValidatedCodexHeaders<'a>, ApiError> {
    validate_gateway_header(headers, gateway_auth, request_id)?;
    let bearer = match parse_strict_bearer(headers) {
        StrictBearer::Missing => return Err(ApiError::upstream_credential_missing(request_id)),
        StrictBearer::Invalid => return Err(ApiError::upstream_credential_invalid(request_id)),
        StrictBearer::Present(token) => token,
    };
    let account_id = validate_account_header(headers, request_id)?;
    Ok(ValidatedCodexHeaders { bearer, account_id })
}

fn validate_gateway_header(
    headers: &HeaderMap,
    gateway_auth: &GatewayAuthContext,
    request_id: &str,
) -> Result<(), ApiError> {
    if !gateway_auth.authenticated {
        return Err(ApiError::gateway_unauthorized(request_id));
    }
    if gateway_auth.auth_mechanism != Some(GatewayAuthMechanism::ApiKey) {
        return Err(ApiError::passthrough_requires_api_key_gateway_auth(request_id));
    }
    let mut values = headers.get_all(X_POKROV_API_KEY).iter();
    let Some(value) = values.next() else {
        return Err(ApiError::gateway_unauthorized(request_id));
    };
    if values.next().is_some() {
        return Err(ApiError::gateway_unauthorized(request_id));
    }
    let Some(text) = value.to_str().ok() else {
        return Err(ApiError::gateway_unauthorized(request_id));
    };
    if text.trim().is_empty() {
        return Err(ApiError::gateway_unauthorized(request_id));
    }
    Ok(())
}

fn validate_account_header(
    headers: &HeaderMap,
    request_id: &str,
) -> Result<HeaderValue, ApiError> {
    let invalid = || ApiError::invalid_request(request_id, INVALID_ACCOUNT_MESSAGE);
    let mut values = headers.get_all(CHATGPT_ACCOUNT_ID).iter();
    let Some(value) = values.next() else {
        return Err(invalid());
    };
    if values.next().is_some() {
        return Err(invalid());
    }
    let Some(text) = value.to_str().ok() else {
        return Err(invalid());
    };
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.contains(',')
        || trimmed.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(invalid());
    }
    let mut normalized = HeaderValue::from_str(trimmed).map_err(|_| invalid())?;
    normalized.set_sensitive(true);
    Ok(normalized)
}

fn sse_response(status: StatusCode, body: Body) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
        .headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    response
}

/// Extracts the allow-listed native protocol headers for upstream forwarding.
///
/// Each allowed header must be present at most once with non-empty bounded
/// ASCII text; violations return a fixed message naming only the header. The
/// returned error carries no request id and is bound by the HTTP handler.
fn codex_protocol_headers(headers: &HeaderMap) -> Result<HeaderMap, ApiError> {
    let mut forwarded = HeaderMap::new();
    let mut total_bytes = 0usize;
    for (lookup, display) in CODEX_PROTOCOL_HEADERS {
        let mut values = headers.get_all(lookup).iter();
        let Some(value) = values.next() else {
            continue;
        };
        if values.next().is_some() {
            return Err(protocol_header_error(format!(
                "{display} header must appear at most once"
            )));
        }
        let Some(text) = value.to_str().ok() else {
            return Err(protocol_header_error(format!(
                "{display} header must contain valid ASCII text"
            )));
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(protocol_header_error(format!(
                "{display} header must be non-empty"
            )));
        }
        if trimmed.len() > PROTOCOL_HEADER_MAX_VALUE_BYTES {
            return Err(protocol_header_error(format!(
                "{display} header exceeds {PROTOCOL_HEADER_MAX_VALUE_BYTES} bytes"
            )));
        }
        total_bytes = total_bytes.saturating_add(trimmed.len());
        if total_bytes > PROTOCOL_HEADER_MAX_TOTAL_BYTES {
            return Err(protocol_header_error(format!(
                "{display} header exceeds the total protocol header size limit"
            )));
        }
        let normalized = HeaderValue::from_str(trimmed).map_err(|_| {
            protocol_header_error(format!("{display} header must contain valid ASCII text"))
        })?;
        forwarded.insert(HeaderName::from_static(lookup), normalized);
    }
    Ok(forwarded)
}

fn protocol_header_error(message: String) -> ApiError {
    ApiError::invalid_request(String::new(), message)
}

#[cfg(test)]
mod tests;
