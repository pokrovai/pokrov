use std::{env, fs, time::Duration};

use http::StatusCode;
use serde_json::Value;
use tokio::time::sleep;

#[cfg(feature = "llm_payload_trace")]
use crate::trace::LlmPayloadTraceSink;
#[cfg(feature = "llm_payload_trace")]
use crate::redaction::SecretScrubber;
use crate::{
    errors::LLMProxyError,
    types::{RouteMatchKind, RouteResolution, UpstreamJsonResponse, UpstreamStreamResponse},
};

/// True when ordinary diagnostics must omit provider-controlled details:
/// wildcard routes forward a client-supplied model, and configured auth
/// headers can be echoed back by the provider.
pub(crate) fn route_redacts_details(route: &RouteResolution) -> bool {
    route.match_kind == RouteMatchKind::Wildcard || !route.upstream_headers.is_empty()
}

#[derive(Debug, Clone)]
pub struct UpstreamClient {
    client: reqwest::Client,
    #[cfg(feature = "llm_payload_trace")]
    payload_trace_sink: Option<LlmPayloadTraceSink>,
}

impl UpstreamClient {
    pub fn new() -> Result<Self, LLMProxyError> {
        let builder = reqwest::Client::builder()
            .pool_max_idle_per_host(16)
            .redirect(reqwest::redirect::Policy::none());
        let builder = apply_standard_tls_env(builder).map_err(|error| {
            LLMProxyError::upstream_unavailable(
                "system",
                None,
                format!("failed to initialize upstream client TLS trust: {error}"),
            )
        })?;
        let client = builder.build().map_err(|error| {
            LLMProxyError::upstream_unavailable(
                "system",
                None,
                format!("failed to initialize upstream client: {error}"),
            )
        })?;

        Ok(Self {
            client,
            #[cfg(feature = "llm_payload_trace")]
            payload_trace_sink: None,
        })
    }

    #[cfg(feature = "llm_payload_trace")]
    pub fn with_payload_trace_sink(
        mut self,
        payload_trace_sink: Option<LlmPayloadTraceSink>,
    ) -> Self {
        self.payload_trace_sink = payload_trace_sink;
        self
    }

    pub async fn execute_json(
        &self,
        request_id: &str,
        route: &RouteResolution,
        payload: &Value,
        upstream_credential: Option<&str>,
    ) -> Result<UpstreamJsonResponse, LLMProxyError> {
        let endpoint = build_endpoint(&route.base_url, &route.effective_upstream_path);
        let bearer = upstream_credential.or(route.api_key.as_deref());
        #[cfg(feature = "llm_payload_trace")]
        let scrubber = SecretScrubber::from_route(route, bearer);
        // Wildcard routes carry a client-supplied model and arbitrary provider
        // error text, and routes that send configured secret-backed headers can
        // have those values echoed back in provider diagnostics. Ordinary
        // logging must never record provider details in either case.
        let redact_details = route_redacts_details(route);

        for attempt in 0..=route.retry_budget {
            #[cfg(feature = "llm_payload_trace")]
            self.emit_payload_trace(request_id, route, &endpoint, attempt, payload, &scrubber);

            let mut request = self.client.post(&endpoint);
            if let Some(token) = bearer {
                request = request.bearer_auth(token);
            }
            if !route.upstream_headers.is_empty() {
                request = apply_static_upstream_headers(request, &route.upstream_headers);
            }
            let response =
                request.timeout(Duration::from_millis(route.timeout_ms)).json(payload).send().await;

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

    pub async fn execute_stream(
        &self,
        request_id: &str,
        route: &RouteResolution,
        payload: &Value,
        upstream_credential: Option<&str>,
    ) -> Result<UpstreamStreamResponse, LLMProxyError> {
        let endpoint = build_endpoint(&route.base_url, &route.effective_upstream_path);
        let bearer = upstream_credential.or(route.api_key.as_deref());
        #[cfg(feature = "llm_payload_trace")]
        let scrubber = SecretScrubber::from_route(route, bearer);
        // Wildcard routes carry a client-supplied model and arbitrary provider
        // error text, and routes that send configured secret-backed headers can
        // have those values echoed back in provider diagnostics. Ordinary
        // logging must never record provider details in either case.
        let redact_details = route_redacts_details(route);

        for attempt in 0..=route.retry_budget {
            #[cfg(feature = "llm_payload_trace")]
            self.emit_payload_trace(request_id, route, &endpoint, attempt, payload, &scrubber);

            let mut request = self.client.post(&endpoint);
            if let Some(token) = bearer {
                request = request.bearer_auth(token);
            }
            if !route.upstream_headers.is_empty() {
                request = apply_static_upstream_headers(request, &route.upstream_headers);
            }
            let response =
                request.timeout(Duration::from_millis(route.timeout_ms)).json(payload).send().await;

            match response {
                Ok(response) => {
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
                        return Ok(UpstreamStreamResponse {
                            status: to_status_code(status),
                            body: response,
                        });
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

    #[cfg(feature = "llm_payload_trace")]
    fn emit_payload_trace(
        &self,
        request_id: &str,
        route: &RouteResolution,
        endpoint: &str,
        attempt: u8,
        payload: &Value,
        scrubber: &SecretScrubber,
    ) {
        if let Some(sink) = self.payload_trace_sink.as_ref() {
            sink.emit_request_payload(
                request_id,
                &route.provider_id,
                endpoint,
                attempt,
                payload,
                scrubber,
            );
        }
    }

    #[cfg(feature = "llm_payload_trace")]
    pub fn emit_response_trace(
        &self,
        request_id: &str,
        route: &RouteResolution,
        endpoint: &str,
        payload: &Value,
        scrubber: &SecretScrubber,
    ) {
        if let Some(sink) = self.payload_trace_sink.as_ref() {
            sink.emit_response_payload(
                request_id,
                &route.provider_id,
                endpoint,
                payload,
                scrubber,
            );
        }
    }
}

fn apply_standard_tls_env(
    mut builder: reqwest::ClientBuilder,
) -> Result<reqwest::ClientBuilder, String> {
    let Some(path_raw) = env::var_os("SSL_CERT_FILE") else {
        return Ok(builder);
    };
    let path = path_raw.to_string_lossy().trim().to_string();
    if path.is_empty() {
        return Ok(builder);
    }

    let pem = fs::read(&path)
        .map_err(|error| format!("cannot read SSL_CERT_FILE '{}': {error}", path))?;
    let certificates = parse_pem_certificates(&pem);
    if certificates.is_empty() {
        return Err(format!(
            "SSL_CERT_FILE '{}' does not contain any PEM certificate blocks",
            path
        ));
    }

    for certificate_pem in &certificates {
        let certificate = reqwest::Certificate::from_pem(certificate_pem.as_bytes())
            .map_err(|error| format!("invalid certificate in SSL_CERT_FILE '{}': {error}", path))?;
        builder = builder.add_root_certificate(certificate);
    }

    tracing::info!(
        component = "llm_proxy",
        action = "upstream_tls_custom_ca_loaded",
        source = "SSL_CERT_FILE",
        ssl_cert_file = %path,
        cert_count = certificates.len(),
    );

    Ok(builder)
}

fn parse_pem_certificates(pem: &[u8]) -> Vec<String> {
    let content = String::from_utf8_lossy(pem);
    let begin_marker = "-----BEGIN CERTIFICATE-----";
    let end_marker = "-----END CERTIFICATE-----";
    let mut certificates = Vec::new();
    let mut offset = 0usize;

    while let Some(begin) = content[offset..].find(begin_marker) {
        let start = offset + begin;
        let search_from = start + begin_marker.len();
        let Some(end_rel) = content[search_from..].find(end_marker) else {
            break;
        };
        let end = search_from + end_rel + end_marker.len();
        certificates.push(content[start..end].to_string());
        offset = end;
    }

    certificates
}

fn reject_upstream_redirect(
    request_id: &str,
    provider_id: &str,
    endpoint: &str,
    status: reqwest::StatusCode,
) -> LLMProxyError {
    tracing::warn!(
        component = "llm_proxy",
        action = "upstream_redirect_rejected",
        request_id = request_id,
        provider_id = provider_id,
        endpoint = endpoint,
        status = status.as_u16(),
        "upstream returned a redirect; redirects are disabled"
    );

    LLMProxyError::upstream_error_with_status(
        request_id,
        Some(provider_id.to_string()),
        Some(status.as_u16()),
        "upstream returned a redirect; redirects are disabled",
    )
}

fn build_endpoint(base_url: &str, upstream_path: &str) -> String {
    format!("{}{}", base_url.trim_end_matches('/'), upstream_path)
}

/// Applies configured static upstream headers one entry at a time. This clones
/// only individual values and preserves each value's sensitivity flag instead
/// of bulk-cloning the whole map.
fn apply_static_upstream_headers(
    mut request: reqwest::RequestBuilder,
    headers: &reqwest::header::HeaderMap,
) -> reqwest::RequestBuilder {
    for (name, value) in headers {
        request = request.header(name, value);
    }
    request
}

fn should_retry_status(status: reqwest::StatusCode) -> bool {
    matches!(status, reqwest::StatusCode::TOO_MANY_REQUESTS) || status.is_server_error()
}

fn compute_retry_delay(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    attempt: u8,
) -> Duration {
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        if let Some(delay) = parse_retry_after(headers) {
            return delay;
        }
    }

    let multiplier = 1u64 << u32::from(attempt.min(5));
    Duration::from_millis(100 * multiplier)
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let raw = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    let seconds = raw.parse::<u64>().ok()?;
    Some(Duration::from_secs(seconds.min(30)))
}

fn map_upstream_status_error(
    request_id: &str,
    provider_id: String,
    status: reqwest::StatusCode,
) -> LLMProxyError {
    if status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
        return LLMProxyError::upstream_unavailable_with_status(
            request_id,
            Some(provider_id),
            Some(status.as_u16()),
            "upstream provider is unavailable",
        );
    }

    LLMProxyError::upstream_error_with_status(
        request_id,
        Some(provider_id),
        Some(status.as_u16()),
        format!("upstream returned status {}", status.as_u16()),
    )
}

fn map_upstream_transport_error(
    request_id: &str,
    provider_id: String,
    error: reqwest::Error,
    redact_details: bool,
) -> LLMProxyError {
    if error.is_timeout() || error.is_connect() {
        return LLMProxyError::upstream_unavailable(
            request_id,
            Some(provider_id),
            "upstream request timed out or connection failed",
        );
    }

    if redact_details {
        return LLMProxyError::upstream_error(
            request_id,
            Some(provider_id),
            "upstream request failed",
        );
    }

    LLMProxyError::upstream_error(
        request_id,
        Some(provider_id),
        format!("upstream request failed: {error}"),
    )
}

fn to_status_code(status: reqwest::StatusCode) -> StatusCode {
    StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY)
}

fn classify_transport_error(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        return "timeout";
    }
    if error.is_connect() {
        return "connect";
    }
    if error.is_request() {
        return "request";
    }
    if error.is_body() {
        return "body";
    }
    if error.is_decode() {
        return "decode";
    }
    "unknown"
}

fn format_error_sources(error: &reqwest::Error) -> String {
    use std::error::Error as _;

    let mut chain = Vec::new();
    let mut current = error.source();
    while let Some(source) = current {
        chain.push(source.to_string());
        current = source.source();
    }

    if chain.is_empty() {
        "none".to_string()
    } else {
        chain.join(" | caused_by: ")
    }
}

#[derive(Debug, Clone, Default)]
struct UpstreamErrorSummary {
    content_type: Option<String>,
    request_id: Option<String>,
    error_type: Option<String>,
    error_code: Option<String>,
    error_param: Option<String>,
    error_message_present: bool,
    error_message_len: Option<usize>,
    top_level_keys: Vec<String>,
    error_object_keys: Vec<String>,
    body_bytes: usize,
    body_format: &'static str,
    response_read_error: Option<String>,
}

impl UpstreamErrorSummary {
    fn from_headers(headers: &reqwest::header::HeaderMap) -> Self {
        Self {
            content_type: headers
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string),
            request_id: headers
                .get("x-request-id")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string),
            body_format: "unknown",
            ..Self::default()
        }
    }
}

async fn summarize_upstream_error_response(response: reqwest::Response) -> UpstreamErrorSummary {
    let headers = response.headers().clone();
    let mut summary = UpstreamErrorSummary::from_headers(&headers);

    let body = match response.bytes().await {
        Ok(body) => body,
        Err(error) => {
            summary.response_read_error = Some(error.to_string());
            return summary;
        }
    };

    summary.body_bytes = body.len();
    if body.is_empty() {
        summary.body_format = "empty";
        return summary;
    }

    let parsed_json = serde_json::from_slice::<Value>(&body);
    let Ok(json) = parsed_json else {
        summary.body_format = "non_json";
        return summary;
    };
    summary.body_format = "json";

    let error_root = json.get("error").unwrap_or(&json);
    if let Value::Object(object) = &json {
        summary.top_level_keys = object.keys().cloned().collect();
    }
    if let Value::Object(object) = error_root {
        summary.error_object_keys = object.keys().cloned().collect();
    }

    summary.error_type = extract_string_field(error_root, &["type", "error_type", "reason"])
        .or_else(|| extract_string_field(&json, &["type", "error_type", "reason"]));
    summary.error_code = extract_string_or_number_field(error_root, &["code", "error_code"])
        .or_else(|| extract_string_or_number_field(&json, &["code", "error_code", "status"]));
    summary.error_param = extract_string_field(error_root, &["param", "error_param", "field"])
        .or_else(|| extract_string_field(&json, &["param", "error_param", "field"]));
    let message = extract_string_field(error_root, &["message", "error_description", "detail"])
        .or_else(|| extract_string_field(&json, &["message", "error_description", "detail"]));
    summary.error_message_present = message.is_some();
    summary.error_message_len = message.as_ref().map(|value| value.len());
    if summary.request_id.is_none() {
        summary.request_id = extract_string_field(&json, &["request_id", "id"]);
    }

    summary
}

fn extract_string_field(root: &Value, field_names: &[&str]) -> Option<String> {
    let Value::Object(object) = root else {
        return None;
    };

    for field in field_names {
        if let Some(Value::String(value)) = object.get(*field) {
            if !value.trim().is_empty() {
                return Some(value.clone());
            }
        }
    }

    None
}

fn extract_string_or_number_field(root: &Value, field_names: &[&str]) -> Option<String> {
    let Value::Object(object) = root else {
        return None;
    };

    for field in field_names {
        match object.get(*field) {
            Some(Value::String(value)) if !value.trim().is_empty() => return Some(value.clone()),
            Some(Value::Number(number)) => return Some(number.to_string()),
            _ => {}
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use reqwest::header::{HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};
    use tracing::{
        field::{Field, Visit},
        span::{Attributes, Id, Record},
        Event, Metadata, Subscriber,
    };

    use super::{compute_retry_delay, UpstreamClient};
    use crate::types::{RouteMatchKind, RouteResolution};

    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<Mutex<String>>);

    impl CapturedLogs {
        fn snapshot(&self) -> String {
            self.0.lock().expect("log lock").clone()
        }
    }

    struct CaptureSubscriber {
        logs: CapturedLogs,
    }

    impl Subscriber for CaptureSubscriber {
        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, event: &Event<'_>) {
            struct FieldVisitor<'a>(&'a mut String);

            impl Visit for FieldVisitor<'_> {
                fn record_str(&mut self, field: &Field, value: &str) {
                    use std::fmt::Write as _;
                    let _ = write!(self.0, " {}={}", field.name(), value);
                }

                fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                    use std::fmt::Write as _;
                    let _ = write!(self.0, " {}={:?}", field.name(), value);
                }
            }

            let mut line = String::new();
            event.record(&mut FieldVisitor(&mut line));
            line.push('\n');
            self.logs.0.lock().expect("log lock").push_str(&line);
        }

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }

    /// Serves exactly one request with a 500 whose body and headers echo the
    /// sentinel. The proxy must neither relay nor log that sentinel for
    /// wildcard routes.
    fn spawn_sentinel_error_provider(sentinel: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("provider listener should bind");
        let addr = listener.local_addr().expect("provider listener should expose local addr");
        let body = format!(
            r#"{{"error":{{"type":"provider-type-{sentinel}","code":"provider-code-{sentinel}","param":"provider-param-{sentinel}","message":"provider-message-{sentinel}"}}}}"#
        );
        let sentinel = sentinel.to_string();

        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut request = [0u8; 8192];
            let _ = stream.read(&mut request);
            let response = format!(
                "HTTP/1.1 500 Internal Server Error\r\n\
                 content-type: application/json\r\n\
                 x-request-id: {sentinel}\r\n\
                 x-provider-detail: {sentinel}\r\n\
                 content-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });

        format!("http://{addr}")
    }

    fn wildcard_route(base_url: &str) -> RouteResolution {
        RouteResolution {
            provider_id: "wildcard-provider".to_string(),
            provider_profile_id: None,
            base_url: base_url.to_string(),
            effective_upstream_path: "/chat/completions".to_string(),
            canonical_model: "zai/glm-5.4".to_string(),
            match_kind: RouteMatchKind::Wildcard,
            matched_pattern: Some("zai/*".to_string()),
            api_key: None,
            upstream_headers: Arc::new(HeaderMap::new()),
            timeout_ms: 1_000,
            retry_budget: 0,
            output_sanitization: false,
            stream_sanitization_max_buffer_bytes: 1024,
        }
    }

    fn exact_route_with_header(
        base_url: &str,
        header_name: &str,
        header_value: &str,
    ) -> RouteResolution {
        let mut header_value = HeaderValue::from_str(header_value)
            .expect("test header value must be a valid header value");
        header_value.set_sensitive(true);
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_bytes(header_name.as_bytes())
                .expect("test header name must be valid"),
            header_value,
        );

        RouteResolution {
            provider_id: "exact-provider".to_string(),
            provider_profile_id: None,
            base_url: base_url.to_string(),
            effective_upstream_path: "/chat/completions".to_string(),
            canonical_model: "gpt-4o-mini".to_string(),
            match_kind: RouteMatchKind::Canonical,
            matched_pattern: None,
            api_key: None,
            upstream_headers: Arc::new(headers),
            timeout_ms: 1_000,
            retry_budget: 0,
            output_sanitization: false,
            stream_sanitization_max_buffer_bytes: 1024,
        }
    }

    /// Serves exactly one request with a 400 whose `x-request-id` and JSON
    /// error body echo the received value of `header_name`.
    fn spawn_echo_header_error_provider(header_name: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("provider listener should bind");
        let addr = listener.local_addr().expect("provider listener should expose local addr");
        let header_name = header_name.to_string();

        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut request = Vec::new();
            let mut buffer = [0u8; 2048];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => return,
                    Ok(read) => request.extend_from_slice(&buffer[..read]),
                }
            }

            let request = String::from_utf8_lossy(&request);
            let echoed = request
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.trim().eq_ignore_ascii_case(&header_name).then(|| value.trim().to_string())
                })
                .unwrap_or_default();
            let body = format!(
                r#"{{"error":{{"type":"echoed_header","code":"echoed_header","message":"provider echoed {echoed}"}},"request_id":"{echoed}"}}"#
            );
            let response = format!(
                "HTTP/1.1 400 Bad Request\r\n\
                 content-type: application/json\r\n\
                 x-request-id: {echoed}\r\n\
                 content-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });

        format!("http://{addr}")
    }

    #[tokio::test]
    async fn wildcard_status_failure_redacts_provider_controlled_details() {
        let sentinel = "sentinel-provider-value-9f3c";
        let base_url = spawn_sentinel_error_provider(sentinel);
        let logs = CapturedLogs::default();
        let subscriber = CaptureSubscriber { logs: logs.clone() };
        let guard = tracing::subscriber::set_default(subscriber);
        let client = UpstreamClient::new().expect("upstream client should build");
        let route = wildcard_route(&base_url);

        let error = client
            .execute_json(
                "req-wildcard-redaction",
                &route,
                &serde_json::json!({"model": "zai/glm-5.4", "messages": []}),
                None,
            )
            .await
            .expect_err("provider 500 must fail the request");

        assert_eq!(error.code().as_str(), "upstream_error");
        assert!(!error.message().contains(sentinel));
        assert!(!format!("{error}").contains(sentinel));

        drop(guard);
        let logs = logs.snapshot();
        assert!(logs.contains("upstream_status_error"), "missing status log: {logs}");
        assert!(logs.contains("upstream_status_error_detail"), "missing detail log: {logs}");
        assert!(!logs.contains(sentinel), "wildcard logs leaked provider text: {logs}");
        for forbidden_field in [
            "upstream_content_type",
            "upstream_request_id",
            "upstream_error_type",
            "upstream_error_code",
            "upstream_error_param",
            "upstream_body_bytes",
            "upstream_body_format",
            "response_read_error",
        ] {
            assert!(
                !logs.contains(forbidden_field),
                "wildcard logs must omit {forbidden_field}: {logs}"
            );
        }
    }

    #[tokio::test]
    async fn exact_route_with_static_headers_redacts_provider_controlled_details() {
        let header_name = "x-api-key";
        let secret = "sentinel-configured-header-4b7d";
        let base_url = spawn_echo_header_error_provider(header_name);
        let logs = CapturedLogs::default();
        let subscriber = CaptureSubscriber { logs: logs.clone() };
        let guard = tracing::subscriber::set_default(subscriber);
        let client = UpstreamClient::new().expect("upstream client should build");
        let route = exact_route_with_header(&base_url, header_name, secret);

        let error = client
            .execute_json(
                "req-exact-header-redaction",
                &route,
                &serde_json::json!({"model": "gpt-4o-mini", "messages": []}),
                None,
            )
            .await
            .expect_err("provider 400 must fail the request");

        assert_eq!(error.code().as_str(), "upstream_error");
        assert_eq!(error.upstream_status(), Some(400));
        assert!(!error.message().contains(secret));
        assert!(!format!("{error}").contains(secret));

        drop(guard);
        let logs = logs.snapshot();
        assert!(logs.contains("upstream_status_error"), "missing status log: {logs}");
        assert!(logs.contains("upstream_status_error_detail"), "missing detail log: {logs}");
        assert!(!logs.contains(secret), "configured header leaked into logs: {logs}");
        assert!(
            !logs.contains("upstream_request_id"),
            "redacted logs must omit the echoed request id: {logs}"
        );
    }

    #[tokio::test]
    async fn exact_route_with_static_headers_redacts_stream_provider_details() {
        let header_name = "x-api-key";
        let secret = "sentinel-stream-header-8e21";
        let base_url = spawn_echo_header_error_provider(header_name);
        let logs = CapturedLogs::default();
        let subscriber = CaptureSubscriber { logs: logs.clone() };
        let guard = tracing::subscriber::set_default(subscriber);
        let client = UpstreamClient::new().expect("upstream client should build");
        let route = exact_route_with_header(&base_url, header_name, secret);

        let error = client
            .execute_stream(
                "req-exact-header-stream-redaction",
                &route,
                &serde_json::json!({"model": "gpt-4o-mini", "stream": true, "messages": []}),
                None,
            )
            .await
            .expect_err("provider 400 must fail the stream request");

        assert_eq!(error.code().as_str(), "upstream_error");
        assert_eq!(error.upstream_status(), Some(400));
        assert!(!error.message().contains(secret));
        assert!(!format!("{error}").contains(secret));

        drop(guard);
        let logs = logs.snapshot();
        assert!(logs.contains("upstream_status_error"), "missing status log: {logs}");
        assert!(logs.contains("upstream_status_error_detail"), "missing detail log: {logs}");
        assert!(!logs.contains(secret), "configured header leaked into logs: {logs}");
        assert!(
            !logs.contains("upstream_request_id"),
            "redacted logs must omit the echoed request id: {logs}"
        );
    }

    #[test]
    fn retry_after_header_controls_429_delay() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("2"));

        let delay = compute_retry_delay(reqwest::StatusCode::TOO_MANY_REQUESTS, &headers, 0);
        assert_eq!(delay, std::time::Duration::from_secs(2));
    }

    #[test]
    fn backoff_is_applied_when_retry_after_is_missing() {
        let headers = HeaderMap::new();

        let delay = compute_retry_delay(reqwest::StatusCode::TOO_MANY_REQUESTS, &headers, 1);
        assert_eq!(delay, std::time::Duration::from_millis(200));
    }
}
