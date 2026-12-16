//! Non-streaming upstream submission with retry and bounded diagnostics.

use std::time::Duration;

use serde_json::Value;
use tokio::time::sleep;

#[cfg(feature = "llm_payload_trace")]
use crate::redaction::SecretScrubber;
use crate::{
    errors::LLMProxyError,
    guards::GuardPlacement,
    types::{RouteResolution, UpstreamJsonResponse},
};

use super::{
    apply_static_upstream_headers, build_endpoint,
    diagnostics::{
        route_redacts_details, summarize_upstream_error_response, UpstreamErrorSummary,
    },
    reject_upstream_redirect,
    retry::{
        classify_transport_error, compute_retry_delay, format_error_sources,
        map_upstream_status_error, map_upstream_transport_error, should_retry_status,
        to_status_code,
    },
    UpstreamClient,
};

impl UpstreamClient {
    /// Submits one non-streaming upstream request with bounded retries and
    /// sanitized diagnostics.
    pub async fn execute_json(
        &self,
        request_id: &str,
        route: &RouteResolution,
        payload: &Value,
        guard_placement: Option<GuardPlacement>,
        upstream_credential: Option<&str>,
    ) -> Result<UpstreamJsonResponse, LLMProxyError> {
        let endpoint = build_endpoint(&route.base_url, &route.effective_upstream_path);
        let bearer = upstream_credential.or(route.api_key.as_deref());
        // The trace scrubber and request-payload trace exist only for
        // guard-free exchanges; a guarded route suppresses the whole
        // exchange, including retries and omitted placements.
        #[cfg(feature = "llm_payload_trace")]
        let scrubber =
            route.guard_plan.is_none().then(|| SecretScrubber::from_route(route, bearer));
        // Wildcard routes carry a client-supplied model and arbitrary provider
        // error text, and routes that send configured secret-backed headers can
        // have those values echoed back in provider diagnostics. Ordinary
        // logging must never record provider details in either case.
        let redact_details = route_redacts_details(route);

        for attempt in 0..=route.retry_budget {
            #[cfg(feature = "llm_payload_trace")]
            if let Some(scrubber) = scrubber.as_ref() {
                self.emit_payload_trace(request_id, route, &endpoint, attempt, payload, scrubber);
            }

            let mut request = self.client.post(&endpoint);
            if let Some(token) = bearer {
                request = request.bearer_auth(token);
            }
            if !route.upstream_headers.is_empty() {
                request = apply_static_upstream_headers(request, &route.upstream_headers);
            }
            let response =
                request.timeout(Duration::from_millis(route.timeout_ms)).json(payload).send().await;

            // The attempt exists once `send` resolves, so account for exactly
            // this submission before inspecting the response.
            self.emit_guard_dispatch(request_id, route, attempt, guard_placement);

            match response {
                Ok(response) => {
                    // Redirects are never followed: the configured endpoint is
                    // the only allowed upstream target, so a 3xx is a hard
                    // upstream failure and its body/Location stay unread.
                    if response.status().is_redirection() {
                        return Err(reject_upstream_redirect(
                            request_id,
                            &route.provider_id,
                            &endpoint,
                            response.status(),
                        ));
                    }

                    if response.status().is_success() {
                        let status = response.status();
                        let body = response.json::<Value>().await.map_err(|error| {
                            let message = if redact_details {
                                "upstream returned invalid JSON".to_string()
                            } else {
                                format!("upstream returned invalid JSON: {error}")
                            };
                            LLMProxyError::upstream_error(
                                request_id,
                                Some(route.provider_id.clone()),
                                message,
                            )
                        })?;

                        return Ok(UpstreamJsonResponse { status: to_status_code(status), body });
                    }

                    let status = response.status();
                    let headers = response.headers().clone();
                    let will_retry = should_retry_status(status) && attempt < route.retry_budget;
                    if redact_details {
                        tracing::warn!(
                            component = "llm_proxy",
                            action = "upstream_status_error",
                            request_id = request_id,
                            provider_id = %route.provider_id,
                            endpoint = %endpoint,
                            attempt = attempt,
                            retry_budget = route.retry_budget,
                            timeout_ms = route.timeout_ms,
                            status = status.as_u16(),
                            will_retry = will_retry,
                            credential_present = bearer.is_some(),
                            "upstream returned non-success status"
                        );
                    } else {
                        let base_summary = UpstreamErrorSummary::from_headers(&headers);
                        tracing::warn!(
                            component = "llm_proxy",
                            action = "upstream_status_error",
                            request_id = request_id,
                            provider_id = %route.provider_id,
                            endpoint = %endpoint,
                            attempt = attempt,
                            retry_budget = route.retry_budget,
                            timeout_ms = route.timeout_ms,
                            status = status.as_u16(),
                            will_retry = will_retry,
                            credential_present = bearer.is_some(),
                            upstream_content_type = ?base_summary.content_type,
                            upstream_request_id = ?base_summary.request_id,
                        );
                    }

                    if will_retry {
                        let delay = compute_retry_delay(status, &headers, attempt);
                        if !delay.is_zero() {
                            sleep(delay).await;
                        }
                        continue;
                    }

                    if redact_details {
                        tracing::warn!(
                            component = "llm_proxy",
                            action = "upstream_status_error_detail",
                            request_id = request_id,
                            provider_id = %route.provider_id,
                            endpoint = %endpoint,
                            attempt = attempt,
                            retry_budget = route.retry_budget,
                            timeout_ms = route.timeout_ms,
                            status = status.as_u16(),
                            will_retry = will_retry,
                            credential_present = bearer.is_some(),
                            "upstream error details withheld for redacted route"
                        );
                    } else {
                        let summary = summarize_upstream_error_response(response).await;
                        tracing::warn!(
                            component = "llm_proxy",
                            action = "upstream_status_error_detail",
                            request_id = request_id,
                            provider_id = %route.provider_id,
                            endpoint = %endpoint,
                            attempt = attempt,
                            retry_budget = route.retry_budget,
                            timeout_ms = route.timeout_ms,
                            status = status.as_u16(),
                            credential_present = bearer.is_some(),
                            upstream_content_type = ?summary.content_type,
                            upstream_request_id = ?summary.request_id,
                            upstream_error_type = ?summary.error_type,
                            upstream_error_code = ?summary.error_code,
                            upstream_error_param = ?summary.error_param,
                            upstream_error_message_present = summary.error_message_present,
                            upstream_error_message_len = ?summary.error_message_len,
                            upstream_top_level_keys = ?summary.top_level_keys,
                            upstream_error_object_keys = ?summary.error_object_keys,
                            upstream_body_bytes = summary.body_bytes,
                            upstream_body_format = summary.body_format,
                            response_read_error = ?summary.response_read_error,
                        );
                    }

                    return Err(map_upstream_status_error(
                        request_id,
                        route.provider_id.clone(),
                        status,
                    ));
                }
                Err(error) => {
                    let is_timeout = error.is_timeout();
                    let is_connect = error.is_connect();
                    let will_retry = attempt < route.retry_budget && (is_timeout || is_connect);
                    let transport_error_class = classify_transport_error(&error);
                    if redact_details {
                        tracing::warn!(
                            component = "llm_proxy",
                            action = "upstream_transport_error",
                            request_id = request_id,
                            provider_id = %route.provider_id,
                            endpoint = %endpoint,
                            attempt = attempt,
                            retry_budget = route.retry_budget,
                            timeout_ms = route.timeout_ms,
                            is_timeout = is_timeout,
                            is_connect = is_connect,
                            transport_error_class = transport_error_class,
                            will_retry = will_retry,
                            credential_present = bearer.is_some(),
                            "upstream transport error"
                        );
                    } else {
                        let error_sources = format_error_sources(&error);
                        tracing::warn!(
                            component = "llm_proxy",
                            action = "upstream_transport_error",
                            request_id = request_id,
                            provider_id = %route.provider_id,
                            endpoint = %endpoint,
                            attempt = attempt,
                            retry_budget = route.retry_budget,
                            timeout_ms = route.timeout_ms,
                            is_timeout = is_timeout,
                            is_connect = is_connect,
                            transport_error_class = transport_error_class,
                            will_retry = will_retry,
                            credential_present = bearer.is_some(),
                            error_sources = error_sources,
                            error = %error,
                        );
                    }

                    if will_retry {
                        continue;
                    }

                    return Err(map_upstream_transport_error(
                        request_id,
                        route.provider_id.clone(),
                        error,
                        redact_details,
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
