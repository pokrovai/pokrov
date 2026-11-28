//! Buffered SSE body reading and response-trace finalization.
//!
//! Output-sanitized streams are fully buffered before policy, tracing,
//! endpoint conversion and restoration. These helpers own the bounded body
//! read and the trace-before-restore ordering for that path.

use futures_util::StreamExt;
use pokrov_core::rehydrate::RehydrateReport;

use crate::{errors::LLMProxyError, redaction::SecretScrubber, types::RouteResolution};

#[cfg(feature = "llm_payload_trace")]
use crate::redaction::redact_sse_body;
#[cfg(feature = "llm_payload_trace")]
use serde_json::Value;

use super::LLMProxyHandler;

impl LLMProxyHandler {
    /// Emits the configured response payload trace for a post-policy buffered
    /// SSE body, then runs the endpoint's restoration pass. Trace emission
    /// stays ahead of restoration so restored originals never reach a
    /// diagnostic sink.
    pub(super) fn finalize_buffered_sse<F>(
        &self,
        request_id: &str,
        route: &RouteResolution,
        endpoint: &str,
        body: String,
        scrubber: Option<&SecretScrubber>,
        restore: F,
    ) -> (String, RehydrateReport)
    where
        F: FnOnce(String) -> (String, RehydrateReport),
    {
        #[cfg(feature = "llm_payload_trace")]
        {
            // Guarded routes skip both the trace copy and the emission before
            // any trace-only redaction work happens.
            if let Some(scrubber) = scrubber {
                // Trace a decoded-event copy so JSON-escaped credentials are
                // caught by the same SSE redactor; the client body is untouched.
                let trace_body = redact_sse_body(&body, scrubber).into_owned();
                self.upstream.emit_response_trace(
                    request_id,
                    route,
                    endpoint,
                    &Value::String(trace_body),
                    scrubber,
                );
            }
        }

        #[cfg(not(feature = "llm_payload_trace"))]
        let _ = (request_id, route, endpoint, scrubber);

        restore(body)
    }
}

/// Reads an output-sanitized upstream stream completely, enforcing the
/// configured buffer bound before UTF-8 decoding.
pub(super) async fn read_stream_body_with_limit(
    request_id: &str,
    provider_id: &str,
    upstream_body: reqwest::Response,
    max_buffer_bytes: usize,
    redact_details: bool,
) -> Result<String, LLMProxyError> {
    let mut bytes = Vec::new();
    let mut stream = upstream_body.bytes_stream();

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| {
            let message = if redact_details {
                "failed to read upstream stream body".to_string()
            } else {
                format!("failed to read stream body chunk: {error}")
            };
            LLMProxyError::upstream_error(request_id, Some(provider_id.to_string()), message)
        })?;
        let next_len = bytes.len().saturating_add(chunk.len());

        if next_len > max_buffer_bytes {
            return Err(LLMProxyError::upstream_error(
                request_id,
                Some(provider_id.to_string()),
                format!(
                    "sanitized stream buffer exceeded configured limit of {max_buffer_bytes} bytes"
                ),
            ));
        }

        bytes.extend_from_slice(&chunk);
    }

    String::from_utf8(bytes).map_err(|error| {
        let message = if redact_details {
            "failed to decode upstream stream body".to_string()
        } else {
            format!("failed to decode stream body as utf-8: {error}")
        };
        LLMProxyError::upstream_error(request_id, Some(provider_id.to_string()), message)
    })
}
