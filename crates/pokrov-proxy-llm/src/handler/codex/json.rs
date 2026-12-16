//! Native Codex JSON and compact response dispatch.
//!
//! The handler dispatches exactly once through the native upstream method,
//! validates the provider envelope, applies the shared output processor and
//! finishes the request-owned audit once. Native bodies are returned verbatim
//! apart from approved sanitization; compatibility mapping and payload traces
//! never run on this path.

use futures_util::StreamExt;
use serde_json::Value;

use crate::{
    errors::LLMProxyError,
    handler::{streaming::passthrough::StreamEnd, LLMProxyHandler},
    redaction::SecretScrubber,
    types::{
        CodexCredentials, CodexEndpoint, LLMProxyBody, LLMProxyResponse, RouteResolution,
        UpstreamStreamResponse,
    },
};

use super::{
    output::{
        ApprovedNativeValue, NativeOutputFailure, NativeOutputFailureCause, NativeOutputPolicy,
    },
    stream::staging_output_cap,
    upstream_meta::{error_type_token, sanitize_response_headers},
    CodexAudit, PreparedCodexRequest,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeResponseStatus {
    Completed,
    Incomplete,
    Failed,
}

impl LLMProxyHandler {
    /// Processes one native Codex JSON or compact response end to end.
    pub async fn handle_codex_json(
        &self,
        request_id: String,
        endpoint: CodexEndpoint,
        prepared: PreparedCodexRequest,
        credentials: CodexCredentials,
        mut audit: CodexAudit,
    ) -> Result<LLMProxyResponse, LLMProxyError> {
        let PreparedCodexRequest {
            route,
            profile_id,
            stream: _,
            payload,
            rehydration,
            protocol_headers,
        } = prepared;
        let Some(evaluator) = self.evaluator.clone() else {
            audit.finish(StreamEnd::InputBlocked);
            return Err(LLMProxyError::policy_blocked(
                request_id,
                "active profile policy is unavailable",
            ));
        };
        // The scrubber captures request credentials before dispatch and the
        // upstream client is the only code that receives them afterwards.
        let scrubber = SecretScrubber::for_codex(&route, &credentials);
        let upstream = self
            .upstream
            .execute_codex(
                &request_id,
                &route,
                endpoint,
                &payload,
                &credentials,
                &protocol_headers,
                &scrubber,
            )
            .await;
        drop(payload);
        drop(credentials);

        let response = match upstream {
            Ok(response) => response,
            Err(error) => {
                let error_type =
                    error.upstream_meta().and_then(|meta| error_type_token(&meta.fields));
                audit.set_upstream_error_type(error_type);
                if let Some(status) = error.upstream_status() {
                    audit.set_upstream_status(status);
                    audit.finish(StreamEnd::UpstreamRejected);
                } else {
                    audit.finish(StreamEnd::TransportError);
                }
                return Err(error);
            }
        };
        let UpstreamStreamResponse { status, body } = response;
        let headers = sanitize_response_headers(body.headers(), &scrubber);
        audit.set_upstream_status(status.as_u16());
        let bytes = match read_bounded_body(body, route.stream_sanitization_max_buffer_bytes)
            .await
        {
            Ok(bytes) => bytes,
            Err(BodyReadError::Transport) => {
                audit.finish(StreamEnd::TransportError);
                return Err(LLMProxyError::upstream_error_with_status(
                    &request_id,
                    Some(route.provider_id.clone()),
                    Some(status.as_u16()),
                    "upstream response body could not be read",
                ));
            }
            Err(BodyReadError::LimitExceeded) => {
                audit.finish(StreamEnd::InputLimit);
                return Err(bounded_upstream_error(
                    &request_id,
                    &route,
                    "upstream response exceeded configured size limit",
                ));
            }
        };
        let value: Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(_) => {
                audit.finish(StreamEnd::ProviderFailed);
                return Err(bounded_upstream_error(
                    &request_id,
                    &route,
                    "upstream returned invalid JSON",
                ));
            }
        };
        let native_status = match validate_native_response(endpoint, &value) {
            Some(status) => status,
            None => {
                audit.finish(StreamEnd::ProviderFailed);
                return Err(bounded_upstream_error(
                    &request_id,
                    &route,
                    "upstream response is not a native response envelope",
                ));
            }
        };

        let policy = NativeOutputPolicy {
            evaluator,
            request_id: request_id.clone(),
            profile_id: profile_id.clone(),
            enabled: route.output_sanitization,
            scrubber,
            rehydration,
        };
        let Some(output_budget) = staging_output_cap(bytes.len()) else {
            audit.finish(StreamEnd::InputLimit);
            return Err(bounded_upstream_error(
                &request_id,
                &route,
                "native response exceeded output growth budget",
            ));
        };
        let processed = tokio::task::spawn_blocking(move || {
            policy.process_value(value, Some(output_budget))
        })
        .await;
        let approved = match processed {
            Ok(Ok(approved)) => approved,
            Ok(Err(failure)) => {
                return Err(finish_output_failure(
                    &mut audit,
                    &request_id,
                    &route,
                    failure,
                ));
            }
            Err(_) => {
                audit.finish(StreamEnd::EvaluationError);
                return Err(bounded_upstream_error(
                    &request_id,
                    &route,
                    "failed to evaluate native response policy",
                ));
            }
        };
        finish_approved(&mut audit, &approved, native_status);
        Ok(LLMProxyResponse {
            request_id,
            status,
            headers,
            body: LLMProxyBody::Json(approved.value),
        })
    }
}

fn finish_approved(
    audit: &mut CodexAudit,
    approved: &ApprovedNativeValue,
    status: NativeResponseStatus,
) {
    audit.observe_policy(approved.final_action, approved.rule_hits_total);
    audit.observe_restoration(approved.restoration);
    audit.finish(match status {
        NativeResponseStatus::Completed => StreamEnd::Complete,
        NativeResponseStatus::Incomplete => StreamEnd::ProviderIncomplete,
        NativeResponseStatus::Failed => StreamEnd::ProviderFailed,
    });
}

fn finish_output_failure(
    audit: &mut CodexAudit,
    request_id: &str,
    route: &RouteResolution,
    failure: NativeOutputFailure,
) -> LLMProxyError {
    audit.observe_policy(failure.final_action, failure.rule_hits_total);
    audit.observe_restoration(failure.restoration);
    let (error, end) = match failure.cause {
        NativeOutputFailureCause::MalformedContent => (
            bounded_upstream_error(
                request_id,
                route,
                "upstream returned malformed native function arguments",
            ),
            StreamEnd::ProviderFailed,
        ),
        NativeOutputFailureCause::CredentialStructuralConflict => (
            bounded_upstream_error(
                request_id,
                route,
                "upstream response conflicted with a protocol structural field",
            ),
            StreamEnd::ProviderFailed,
        ),
        NativeOutputFailureCause::PolicyStructuralConflict => (
            LLMProxyError::policy_blocked(
                request_id,
                "a native response protocol field was modified by policy",
            ),
            StreamEnd::PolicyBlocked,
        ),
        NativeOutputFailureCause::PolicyBlocked => (
            LLMProxyError::policy_blocked(
                request_id,
                "response blocked by active profile policy",
            ),
            StreamEnd::PolicyBlocked,
        ),
        NativeOutputFailureCause::OutputBudgetExceeded => (
            bounded_upstream_error(
                request_id,
                route,
                "native response exceeded output growth budget",
            ),
            StreamEnd::EvaluationError,
        ),
        NativeOutputFailureCause::RestorationBudgetExceeded => (
            bounded_upstream_error(
                request_id,
                route,
                "native response exceeded output growth budget",
            ),
            StreamEnd::InputLimit,
        ),
        NativeOutputFailureCause::EvaluationFailed => (
            bounded_upstream_error(
                request_id,
                route,
                "failed to evaluate native response policy",
            ),
            StreamEnd::EvaluationError,
        ),
    };
    audit.finish(end);
    error
}

enum BodyReadError {
    Transport,
    LimitExceeded,
}

async fn read_bounded_body(
    body: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, BodyReadError> {
    let mut stream = body.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| BodyReadError::Transport)?;
        let next_len = bytes
            .len()
            .checked_add(chunk.len())
            .ok_or(BodyReadError::LimitExceeded)?;
        if next_len > limit {
            return Err(BodyReadError::LimitExceeded);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn bounded_upstream_error(
    request_id: &str,
    route: &RouteResolution,
    message: &'static str,
) -> LLMProxyError {
    LLMProxyError::upstream_error(
        request_id,
        Some(route.provider_id.clone()),
        message,
    )
}

fn validate_native_response(
    endpoint: CodexEndpoint,
    value: &Value,
) -> Option<NativeResponseStatus> {
    let object = value.as_object()?;
    if object.contains_key("choices") {
        return None;
    }
    let id = object.get("id")?.as_str()?.trim();
    if id.is_empty() {
        return None;
    }
    let object_name = object.get("object")?.as_str()?.trim();
    let valid_object = match endpoint {
        CodexEndpoint::Responses => object_name == "response",
        CodexEndpoint::Compact => {
            object_name == "response" || object_name == "response.compaction"
        }
    };
    if !valid_object {
        return None;
    }
    let status = match object.get("status") {
        Some(Value::String(status)) => match status.as_str() {
            "failed" => NativeResponseStatus::Failed,
            "incomplete" => NativeResponseStatus::Incomplete,
            other if !other.trim().is_empty() => NativeResponseStatus::Completed,
            _ => return None,
        },
        Some(_) => return None,
        None => NativeResponseStatus::Completed,
    };
    match object.get("output") {
        Some(Value::Array(_)) => {}
        Some(_) => return None,
        None if matches!(status, NativeResponseStatus::Failed | NativeResponseStatus::Incomplete) => {}
        None => return None,
    }
    Some(status)
}
