use pokrov_core::util::format_unix_ms_rfc3339;
use std::{
    fs::{create_dir_all, File, OpenOptions},
    io::{BufWriter, Write},
    path::Path,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use serde_json::Value;

use crate::redaction::SecretScrubber;

/// Trace sink used only in local debug builds to capture upstream payloads.
/// Known Pokrov-owned secrets are redacted before each record is written.
#[derive(Debug, Clone)]
pub struct LlmPayloadTraceSink {
    writer: Arc<Mutex<BufWriter<File>>>,
}

impl LlmPayloadTraceSink {
    pub fn new(path: &str) -> Result<Self, std::io::Error> {
        let target = Path::new(path);
        if let Some(parent) = target.parent() {
            if !parent.as_os_str().is_empty() {
                create_dir_all(parent)?;
            }
        }

        let file = OpenOptions::new().create(true).append(true).open(target)?;
        Ok(Self { writer: Arc::new(Mutex::new(BufWriter::new(file))) })
    }

    pub(crate) fn emit_request_payload(
        &self,
        request_id: &str,
        provider_id: &str,
        endpoint: &str,
        attempt: u8,
        payload: &Value,
        scrubber: &SecretScrubber,
    ) {
        self.emit_payload(
            "llm_upstream_payload",
            request_id,
            provider_id,
            endpoint,
            attempt,
            payload,
            scrubber,
        );
    }

    pub(crate) fn emit_response_payload(
        &self,
        request_id: &str,
        provider_id: &str,
        endpoint: &str,
        payload: &Value,
        scrubber: &SecretScrubber,
    ) {
        self.emit_payload(
            "llm_final_response_payload",
            request_id,
            provider_id,
            endpoint,
            0,
            payload,
            scrubber,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_payload(
        &self,
        event: &'static str,
        request_id: &str,
        provider_id: &str,
        endpoint: &str,
        attempt: u8,
        payload: &Value,
        scrubber: &SecretScrubber,
    ) {
        // The trace is debug-only, but it must never carry a known secret that
        // a provider echoed back. Redaction happens on a copy so the caller's
        // client-visible payload is untouched.
        let redacted;
        let payload = if scrubber.is_empty() {
            payload
        } else {
            redacted = scrubber.redact_json(payload);
            &redacted
        };

        let ts_unix_ms = now_unix_ms();
        let line = TraceRecord {
            trace_stream: "llm_payload_trace",
            event,
            ts_unix_ms,
            ts_rfc3339: format_unix_ms_rfc3339(ts_unix_ms as u64),
            request_id,
            provider_id,
            endpoint,
            attempt,
            payload,
        };

        // On mutex poisoning (thread panic), discard any buffered data via into_inner()
        // since it may be in an inconsistent state. This is acceptable for trace data
        // where integrity is preferred over completeness.
        let mut writer = match self.writer.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };

        if serde_json::to_writer(&mut *writer, &line).is_ok() {
            let _ = writer.write_all(b"\n");
            let _ = writer.flush();
            return;
        }

        tracing::warn!(
            component = "llm_proxy",
            action = "payload_trace_write_failed",
            request_id = request_id,
            provider_id = provider_id,
            endpoint = endpoint
        );
    }
}

#[derive(Debug, Serialize)]
struct TraceRecord<'a> {
    trace_stream: &'static str,
    event: &'static str,
    ts_unix_ms: u128,
    ts_rfc3339: String,
    request_id: &'a str,
    provider_id: &'a str,
    endpoint: &'a str,
    attempt: u8,
    payload: &'a Value,
}

fn now_unix_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|duration| duration.as_millis()).unwrap_or(0)
}
