//! Upstream transport client and shared submission helpers.
//!
//! Non-streaming and streaming execution live in child modules; this parent
//! owns client construction, TLS environment handling, shared request helpers
//! and optional payload tracing.

use std::{env, fs};

use pokrov_metrics::hooks::SharedRuntimeMetricsHooks;

#[cfg(feature = "llm_payload_trace")]
use serde_json::Value;

#[cfg(feature = "llm_payload_trace")]
use crate::redaction::SecretScrubber;
#[cfg(feature = "llm_payload_trace")]
use crate::trace::LlmPayloadTraceSink;
use crate::errors::LLMProxyError;
#[cfg(feature = "llm_payload_trace")]
use crate::types::RouteResolution;

mod codex;
mod diagnostics;
mod guard_dispatch;
mod json;
mod live;
mod retry;

pub(crate) use self::diagnostics::route_redacts_details;

#[derive(Clone)]
pub struct UpstreamClient {
    client: reqwest::Client,
    metrics: SharedRuntimeMetricsHooks,
    #[cfg(feature = "llm_payload_trace")]
    payload_trace_sink: Option<LlmPayloadTraceSink>,
}

impl UpstreamClient {
    pub fn new(metrics: SharedRuntimeMetricsHooks) -> Result<Self, LLMProxyError> {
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
            metrics,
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

    /// Whether a real response payload trace sink is configured. This is a
    /// construction-time capability, not merely a compiled feature: a route
    /// may only fall back to the legacy buffered order when the sink exists.
    pub(crate) fn response_trace_active(&self) -> bool {
        #[cfg(feature = "llm_payload_trace")]
        {
            self.payload_trace_sink.is_some()
        }
        #[cfg(not(feature = "llm_payload_trace"))]
        {
            false
        }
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

/// Allow-listed native Codex protocol headers as `(lookup, display)` pairs.
/// Only these client header names may be forwarded upstream.
pub const CODEX_PROTOCOL_HEADERS: [(&str, &str); 12] = [
    ("openai-beta", "OpenAI-Beta"),
    ("originator", "Originator"),
    ("user-agent", "User-Agent"),
    ("version", "Version"),
    ("session_id", "session_id"),
    ("conversation_id", "conversation_id"),
    ("x-codex-turn-state", "X-Codex-Turn-State"),
    ("x-codex-turn-metadata", "X-Codex-Turn-Metadata"),
    ("x-codex-window-id", "X-Codex-Window-Id"),
    ("x-codex-beta-features", "X-Codex-Beta-Features"),
    ("x-codex-routing-hint", "X-Codex-Routing-Hint"),
    ("x-client-request-id", "X-Client-Request-Id"),
];

/// Applies allow-listed client protocol headers unless a configured static
/// header with the same name replaces them. Unlisted names are skipped even
/// when they reach this boundary.
fn apply_protocol_upstream_headers(
    mut request: reqwest::RequestBuilder,
    headers: &reqwest::header::HeaderMap,
    configured: &reqwest::header::HeaderMap,
) -> reqwest::RequestBuilder {
    for (name, value) in headers {
        let allowed = CODEX_PROTOCOL_HEADERS
            .iter()
            .any(|(lookup, _)| name.as_str() == *lookup);
        if allowed && !configured.contains_key(name) {
            request = request.header(name, value);
        }
    }
    request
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

#[cfg(test)]
mod codex_tests;
#[cfg(test)]
mod tests;
