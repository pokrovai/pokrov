//! Native Codex Responses upstream submission.
//!
//! The native path builds its target from the configured provider path, sends
//! the selected credential (configured static bearer, or request-scoped
//! OAuth/account pair), the allow-listed client protocol headers and the
//! configuration-owned static headers, and never traces, forwards other
//! client headers or retries after successful body handoff. Failed
//! account-status responses may carry allow-listed error fields and quota
//! headers, and successful responses may carry only sanitized quota headers.

use std::time::Duration;

use futures_util::StreamExt;
use http::HeaderMap;
use serde_json::Value;
use tokio::time::{sleep, timeout};

use crate::{
    errors::LLMProxyError,
    handler::codex::upstream_meta::{
        error_type_token, extract_error_fields, sanitize_response_headers,
        strip_secret_error_fields, UpstreamErrorMetadata, MAX_ERROR_BODY_BYTES,
    },
    redaction::SecretScrubber,
    types::{CodexCredentials, CodexEndpoint, RouteResolution, UpstreamStreamResponse},
};

use super::{
    apply_protocol_upstream_headers, apply_static_upstream_headers, build_endpoint,
    reject_upstream_redirect,
    retry::{
        classify_transport_error, compute_retry_delay, map_upstream_status_error_with_meta,
        map_upstream_transport_error, should_retry_status, to_status_code,
    },
    UpstreamClient,
};

const ACCOUNT_ID_HEADER: &str = "chatgpt-account-id";

/// Upper bound for reading one provider error body. A trickling provider must
/// not delay the client error for the full request timeout.
pub(super) const ERROR_BODY_READ_TIMEOUT: Duration = Duration::from_secs(2);

impl UpstreamClient {
    /// Submits one native Codex request and hands the successful response
    /// body to the caller's JSON or SSE processor without reading it here.
    ///
    /// This path intentionally ignores the legacy credential fallback, guard
    /// dispatch accounting and payload tracing.
    pub(crate) async fn execute_codex(
        &self,
        request_id: &str,
        route: &RouteResolution,
        endpoint: CodexEndpoint,
        payload: &Value,
        credentials: &CodexCredentials,
        protocol_headers: &HeaderMap,
        scrubber: &SecretScrubber,
    ) -> Result<UpstreamStreamResponse, LLMProxyError> {
        let upstream_path = endpoint.upstream_path(&route.effective_upstream_path);
        let target = build_endpoint(&route.base_url, &upstream_path);

        for attempt in 0..=route.retry_budget {
            let mut request = self.client.post(&target);
            request = request.bearer_auth(credentials.bearer());
            if let Some(account_id) = credentials.account_id() {
                request = request.header(ACCOUNT_ID_HEADER, account_id);
            }
            if !protocol_headers.is_empty() {
                request = apply_protocol_upstream_headers(
                    request,
                    protocol_headers,
                    &route.upstream_headers,
                );
            }
            if !route.upstream_headers.is_empty() {
                request = apply_static_upstream_headers(request, &route.upstream_headers);
            }
            let response = request
                .timeout(Duration::from_millis(route.timeout_ms))
                .json(payload)
                .send()
                .await;

            match response {
                Ok(response) => {
                    if response.status().is_redirection() {
                        return Err(reject_upstream_redirect(
                            request_id,
                            &route.provider_id,
                            &target,
                            response.status(),
                        ));
                    }

                    if response.status().is_success() {
                        let status = response.status();
                        return Ok(UpstreamStreamResponse {
                            status: to_status_code(status),
                            body: response,
                        });
                    }

                    let status = response.status();
                    let will_retry = should_retry_status(status) && attempt < route.retry_budget;
                    let retry_delay = will_retry
                        .then(|| compute_retry_delay(status, response.headers(), attempt));
                    // Account-status failures may carry allow-listed quota
                    // metadata that the client uses for cooldown decisions;
                    // every other status keeps the opaque typed error.
                    let (upstream_meta, upstream_error_type) =
                        if !will_retry && matches!(status.as_u16(), 401 | 403 | 429) {
                            let headers = sanitize_response_headers(response.headers(), scrubber);
                            let mut fields = match timeout(
                                ERROR_BODY_READ_TIMEOUT,
                                read_bounded_error_body(response),
                            )
                            .await
                            {
                                Ok(Some(body)) => extract_error_fields(&body),
                                Ok(None) | Err(_) => Vec::new(),
                            };
                            // Every allow-listed field is filtered before its
                            // values can reach error types, logs or the client.
                            strip_secret_error_fields(&mut fields, scrubber);
                            let token = error_type_token(&fields).map(str::to_string);
                            (
                                Some(Box::new(UpstreamErrorMetadata { fields, headers })),
                                token,
                            )
                        } else {
                            (None, None)
                        };
                    tracing::warn!(
                        component = "llm_proxy",
                        action = "upstream_status_error",
                        request_id = request_id,
                        provider_id = %route.provider_id,
                        endpoint = %target,
                        attempt = attempt,
                        retry_budget = route.retry_budget,
                        timeout_ms = route.timeout_ms,
                        status = status.as_u16(),
                        will_retry = will_retry,
                        upstream_error_type = upstream_error_type.as_deref(),
                        "native codex upstream returned non-success status"
                    );

                    if let Some(delay) = retry_delay {
                        if !delay.is_zero() {
                            sleep(delay).await;
                        }
                        continue;
                    }

                    return Err(map_upstream_status_error_with_meta(
                        request_id,
                        route.provider_id.clone(),
                        status,
                        upstream_meta,
                    ));
                }
                Err(error) => {
                    let is_timeout = error.is_timeout();
                    let is_connect = error.is_connect();
                    let will_retry = attempt < route.retry_budget && (is_timeout || is_connect);
                    let transport_error_class = classify_transport_error(&error);
                    tracing::warn!(
                        component = "llm_proxy",
                        action = "upstream_transport_error",
                        request_id = request_id,
                        provider_id = %route.provider_id,
                        endpoint = %target,
                        attempt = attempt,
                        retry_budget = route.retry_budget,
                        timeout_ms = route.timeout_ms,
                        is_timeout = is_timeout,
                        is_connect = is_connect,
                        transport_error_class = transport_error_class,
                        will_retry = will_retry,
                        "native codex upstream transport error"
                    );

                    if will_retry {
                        continue;
                    }

                    return Err(map_upstream_transport_error(
                        request_id,
                        route.provider_id.clone(),
                        error,
                        true,
                    ));
                }
            }
        }

        Err(LLMProxyError::upstream_unavailable(
            request_id,
            Some(route.provider_id.clone()),
            "upstream retry budget exhausted",
        ))
    }
}

/// Reads at most `MAX_ERROR_BODY_BYTES`; overflow or a transport error drops
/// all fields instead of partially parsing provider content.
async fn read_bounded_error_body(response: reqwest::Response) -> Option<Vec<u8>> {
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.ok()?;
        if bytes.len().saturating_add(chunk.len()) > MAX_ERROR_BODY_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    Some(bytes)
}
