//! Prompt-guard test fixtures shared by the integration, security and
//! performance test binaries.
//!
//! This module owns ordered scripted provider responses and the metadata-only
//! dispatch assertions for `pokrov_prompt_guard_dispatches_total` and
//! `guard_dispatch` events. The parent module re-exports every public item so
//! existing call sites keep importing from `llm_proxy_test_support`.

use std::sync::{Arc, Mutex};

use reqwest::Client;
use serde_json::Value;

use super::{captured_logs, MockProviderMode};

/// One ordered scripted provider response.
#[derive(Debug, Clone)]
pub struct MockProviderStep {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: MockProviderStepBody,
}

#[derive(Debug, Clone)]
pub enum MockProviderStepBody {
    Json(Value),
    Sse(String),
    SseChunked { chunks: Vec<String>, delay_ms: u64 },
    SseAbort { chunks: Vec<String>, delay_ms: u64 },
}

impl MockProviderStep {
    pub fn json(status: u16, body: Value) -> Self {
        Self { status, headers: Vec::new(), body: MockProviderStepBody::Json(body) }
    }

    pub fn sse(status: u16, body: impl Into<String>) -> Self {
        Self { status, headers: Vec::new(), body: MockProviderStepBody::Sse(body.into()) }
    }

    pub fn sse_chunked(status: u16, chunks: Vec<String>, delay_ms: u64) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: MockProviderStepBody::SseChunked { chunks, delay_ms },
        }
    }

    pub fn sse_abort(status: u16, chunks: Vec<String>, delay_ms: u64) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: MockProviderStepBody::SseAbort { chunks, delay_ms },
        }
    }

    /// Adds one response header to this step, including on success.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// One fixed successful JSON step for workload and retry proofs.
    pub fn fixed_success() -> Self {
        Self::json(200, fixed_chat_completion_body())
    }
}

impl MockProviderMode {
    /// A deterministic 200 chat completion for workload and retry proofs.
    pub fn fixed_success() -> Self {
        Self::Json { status: 200, body: fixed_chat_completion_body() }
    }
}

/// A deterministic successful chat-completion body used by scripted and
/// fixed-success providers.
pub fn fixed_chat_completion_body() -> Value {
    serde_json::json!({
        "id": "chatcmpl-fixed",
        "object": "chat.completion",
        "created": 1,
        "model": "gpt-4o-mini",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "fixed response"},
            "finish_reason": "stop"
        }]
    })
}

/// Fetches the runtime's Prometheus text scrape.
pub async fn metrics_body(client: &Client, base_url: &str) -> String {
    let response = client
        .get(format!("{base_url}/metrics"))
        .send()
        .await
        .expect("metrics should respond");
    assert_eq!(response.status(), reqwest::StatusCode::OK, "metrics must be available");
    response.text().await.expect("metrics body should decode")
}

/// Rendered lines for the bounded guard-dispatch counter only.
pub fn prompt_guard_dispatch_metric_lines(metrics: &str) -> Vec<&str> {
    metrics
        .lines()
        .filter(|line| line.starts_with("pokrov_prompt_guard_dispatches_total"))
        .collect()
}

/// Values for the three bounded guard-dispatch pairs in fixed order:
/// sent/none, omitted/unsupported_carrier, omitted/incompatible_client_shape.
pub fn prompt_guard_dispatch_counts(metrics: &str) -> [u64; 3] {
    let mut counts = [0u64; 3];
    for line in prompt_guard_dispatch_metric_lines(metrics) {
        let value = line
            .rsplit_once(' ')
            .and_then(|(_, value)| value.trim().parse::<f64>().ok())
            .unwrap_or(0.0) as u64;
        if line.contains("outcome=\"sent\"") {
            counts[0] = value;
        } else if line.contains("reason=\"unsupported_carrier\"") {
            counts[1] = value;
        } else if line.contains("reason=\"incompatible_client_shape\"") {
            counts[2] = value;
        }
    }
    counts
}

/// Parsed `guard_dispatch` events correlated to one request ID.
pub fn guard_dispatch_events(
    buffer: &Arc<Mutex<Vec<u8>>>,
    request_id: &str,
) -> Vec<Value> {
    captured_logs(buffer)
        .lines()
        .filter(|line| line.contains(request_id))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| {
            event["fields"]["action"].as_str() == Some("guard_dispatch")
                && event["fields"]["request_id"].as_str() == Some(request_id)
        })
        .collect()
}
