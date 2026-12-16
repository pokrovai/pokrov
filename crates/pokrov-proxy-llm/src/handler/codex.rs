//! Native Codex Responses handler support.

use futures_util::StreamExt;
use http::HeaderMap;
use pokrov_config::UpstreamAuthMode;
use serde_json::Value;

use crate::{
    errors::LLMProxyError,
    redaction::SecretScrubber,
    stream::FrameReader,
    types::{
        CodexCredentials, CodexEndpoint, CodexRequestAuth, LLMProxyBody, LLMProxyResponse,
        UpstreamStreamResponse,
    },
};

use super::streaming::passthrough::StreamEnd;

mod audit;
mod input;
mod json;
mod output;
mod provider_error;
mod stream;
mod structure;
/// Allow-listed upstream error and quota metadata validation.
pub mod upstream_meta;

pub use audit::CodexAudit;
pub use input::{NativeEnvelope, PreparedCodexRequest};
pub(crate) use output::{
    ApprovedNativeValue, NativeOutputFailure, NativeOutputFailureCause, NativeOutputPolicy,
};
pub use structure::{ArgumentSlots, NativeShapeError, StructuralFields};
use self::stream::native_responses_stream;
use super::LLMProxyHandler;

const SAFE_NOT_EVENT_STREAM: &str = "upstream did not return an event stream";
const REQUEST_AUTH_MISMATCH: &str =
    "native request authentication does not match the resolved upstream auth mode";

impl LLMProxyHandler {
    /// Returns the winning native provider's effective upstream auth mode for
    /// one credential shape without exposing credentials; `None` means no
    /// native winner exists.
    pub fn codex_auth_mode_for_model(
        &self,
        model: &str,
        global: UpstreamAuthMode,
        shape: UpstreamAuthMode,
    ) -> Option<UpstreamAuthMode> {
        self.routes.codex_auth_mode_for_model(model, global, shape)
    }

    /// Validates, sanitizes and dispatches one native Codex request.
    ///
    /// The validated envelope selects the existing native JSON path or the
    /// live SSE driver. The resolved route's effective auth mode must match the
    /// request-provided [`CodexRequestAuth`]; a missing or mismatched request
    /// auth fails closed before dispatch. Static requests use only the selected
    /// provider's configured key, while passthrough requests carry the
    /// request-owned credentials. Dispatch happens exactly once and only after
    /// the owned audit and request policy state are bound.
    pub async fn handle_codex(
        &self,
        request_id: String,
        endpoint: CodexEndpoint,
        payload: Value,
        gateway_profile: &str,
        global_mode: UpstreamAuthMode,
        request_auth: Option<CodexRequestAuth>,
        protocol_headers: HeaderMap,
        mut audit: CodexAudit,
    ) -> Result<LLMProxyResponse, LLMProxyError> {
        // A missing request auth routes with the static shape and is rejected
        // after resolution, so it can never dispatch a static provider.
        let shape = match &request_auth {
            Some(CodexRequestAuth::Passthrough(_)) => UpstreamAuthMode::Passthrough,
            Some(CodexRequestAuth::Static) | None => UpstreamAuthMode::Static,
        };
        let handler = self.clone();
        let prepare_request_id = request_id.clone();
        let gateway_profile = gateway_profile.to_string();
        let prepared = tokio::task::spawn_blocking(move || {
            handler.evaluate_codex_input(
                &prepare_request_id,
                endpoint,
                payload,
                &gateway_profile,
                global_mode,
                shape,
            )
        })
        .await;
        let (prepared, report) = match prepared {
            Ok(pair) => pair,
            Err(_) => {
                audit.reject("policy_blocked");
                return Err(LLMProxyError::policy_blocked(
                    request_id,
                    "native request preparation failed",
                ));
            }
        };
        report.apply(&mut audit);
        let mut prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                audit.reject(error.code().as_str());
                return Err(error);
            }
        };
        prepared.protocol_headers = protocol_headers;
        let route_mode = prepared.route.effective_auth_mode(global_mode);
        let credentials = match (request_auth, route_mode) {
            (Some(CodexRequestAuth::Static), UpstreamAuthMode::Static) => {
                match prepared.route.api_key.take() {
                    Some(key) => CodexCredentials::from_static_key(key),
                    None => {
                        audit.reject("upstream_unavailable");
                        return Err(LLMProxyError::route_unavailable(
                            request_id,
                            Some(prepared.route.provider_id.clone()),
                            "provider is unavailable",
                        ));
                    }
                }
            }
            (Some(CodexRequestAuth::Passthrough(credentials)), UpstreamAuthMode::Passthrough) => {
                credentials
            }
            (Some(_), _) | (None, _) => {
                audit.reject("invalid_request");
                return Err(LLMProxyError::invalid_request(
                    request_id,
                    REQUEST_AUTH_MISMATCH,
                ));
            }
        };
        if prepared.stream && endpoint == CodexEndpoint::Responses {
            self.handle_codex_stream(request_id, endpoint, prepared, credentials, audit)
                .await
        } else {
            self.handle_codex_json(request_id, endpoint, prepared, credentials, audit)
                .await
        }
    }

    async fn handle_codex_stream(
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
        // The scrubber captures request credentials before dispatch; only the
        // upstream client receives the credentials afterwards.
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
                let error_type = error
                    .upstream_meta()
                    .and_then(|meta| upstream_meta::error_type_token(&meta.fields));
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
        let headers = upstream_meta::sanitize_response_headers(body.headers(), &scrubber);
        audit.set_upstream_status(status.as_u16());
        // The client asked for SSE. Reverse proxies in front of an upstream may
        // drop Content-Type on successful streams, so only a declared non-SSE
        // media type rejects the exchange; framing itself is validated by the
        // frame reader before any event reaches the client.
        if declares_non_event_stream(&body) {
            audit.finish(StreamEnd::ProviderFailed);
            return Err(LLMProxyError::upstream_error(
                &request_id,
                Some(route.provider_id.clone()),
                SAFE_NOT_EVENT_STREAM,
            ));
        }
        let policy = NativeOutputPolicy {
            evaluator,
            request_id: request_id.clone(),
            profile_id,
            enabled: route.output_sanitization,
            scrubber,
            rehydration,
        };
        let max_buffer_bytes = route.stream_sanitization_max_buffer_bytes;
        let reader = FrameReader::new(body.bytes_stream().boxed(), max_buffer_bytes);
        let stream = native_responses_stream(reader, policy, audit, max_buffer_bytes);
        Ok(LLMProxyResponse {
            request_id,
            status,
            headers,
            body: LLMProxyBody::SseStream(stream),
        })
    }
}

// Reports whether the upstream states a media type other than an event stream.
// A missing Content-Type is not a rejection: successful SSE responses are
// frequently served without one.
fn declares_non_event_stream(response: &reqwest::Response) -> bool {
    let Some(value) = response.headers().get(reqwest::header::CONTENT_TYPE) else {
        return false;
    };
    let Ok(value) = value.to_str() else {
        return false;
    };
    value
        .split(';')
        .next()
        .is_some_and(|media| !media.trim().eq_ignore_ascii_case("text/event-stream"))
}

#[cfg(test)]
mod audit_tests;
#[cfg(test)]
mod input_auth_tests;
#[cfg(test)]
mod input_cancellation_tests;
#[cfg(test)]
mod input_custom_tests;
#[cfg(test)]
mod input_tests;
#[cfg(test)]
mod json_custom_tests;
#[cfg(test)]
mod json_diagnostics_tests;
#[cfg(test)]
mod json_limit_tests;
#[cfg(test)]
mod json_tests;
#[cfg(test)]
mod structure_tests;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(all(test, feature = "llm_payload_trace"))]
mod trace_tests;
