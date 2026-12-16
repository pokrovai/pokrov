//! Retry, status and transport-error policy for upstream submissions.
//!
//! These helpers keep the existing per-attempt retry semantics, numeric
//! `Retry-After` cap and bounded diagnostics. They do not classify provider
//! text or change a prepared payload.

use std::time::Duration;

use http::StatusCode;

use crate::{
    errors::LLMProxyError,
    handler::codex::upstream_meta::UpstreamErrorMetadata,
};

pub(super) fn should_retry_status(status: reqwest::StatusCode) -> bool {
    matches!(status, reqwest::StatusCode::TOO_MANY_REQUESTS) || status.is_server_error()
}

pub(super) fn compute_retry_delay(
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

pub(super) fn map_upstream_status_error(
    request_id: &str,
    provider_id: String,
    status: reqwest::StatusCode,
) -> LLMProxyError {
    map_upstream_status_error_with_meta(request_id, provider_id, status, None)
}

pub(super) fn map_upstream_status_error_with_meta(
    request_id: &str,
    provider_id: String,
    status: reqwest::StatusCode,
    upstream_meta: Option<Box<UpstreamErrorMetadata>>,
) -> LLMProxyError {
    if status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
        return LLMProxyError::upstream_unavailable_with_status(
            request_id,
            Some(provider_id),
            Some(status.as_u16()),
            "upstream provider is unavailable",
        );
    }

    LLMProxyError::UpstreamError {
        request_id: request_id.to_string(),
        provider_id: Some(provider_id),
        upstream_status: Some(status.as_u16()),
        message: format!("upstream returned status {}", status.as_u16()),
        upstream_meta,
    }
}

pub(super) fn map_upstream_transport_error(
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

pub(super) fn to_status_code(status: reqwest::StatusCode) -> StatusCode {
    StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY)
}

pub(super) fn classify_transport_error(error: &reqwest::Error) -> &'static str {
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

pub(super) fn format_error_sources(error: &reqwest::Error) -> String {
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};

    use super::compute_retry_delay;

    #[test]
    fn retry_after_header_controls_429_delay() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("2"));

        let delay = compute_retry_delay(reqwest::StatusCode::TOO_MANY_REQUESTS, &headers, 0);
        assert_eq!(delay, Duration::from_secs(2));
    }

    #[test]
    fn prompt_guard_numeric_retry_after_cap() {
        // A numeric `Retry-After` is honored only up to 30 seconds, and the
        // caller never sleeps for the uncapped provider value.
        for raw in ["29", "30", "31", "300"] {
            let mut headers = HeaderMap::new();
            headers.insert(RETRY_AFTER, HeaderValue::from_str(raw).expect("header value"));
            let expected =
                if raw == "29" { Duration::from_secs(29) } else { Duration::from_secs(30) };
            assert_eq!(
                compute_retry_delay(reqwest::StatusCode::TOO_MANY_REQUESTS, &headers, 0),
                expected,
                "Retry-After {raw} must be capped at 30 seconds"
            );
        }

        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("300"));
        assert_eq!(
            compute_retry_delay(reqwest::StatusCode::SERVICE_UNAVAILABLE, &headers, 0),
            Duration::from_millis(100),
            "the numeric cap applies to 429 only; 5xx keeps exponential backoff"
        );
    }

    #[test]
    fn backoff_is_applied_when_retry_after_is_missing() {
        let headers = HeaderMap::new();

        let delay = compute_retry_delay(reqwest::StatusCode::TOO_MANY_REQUESTS, &headers, 1);
        assert_eq!(delay, Duration::from_millis(200));
    }
}
