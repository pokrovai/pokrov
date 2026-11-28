//! Shared fixtures for prompt-guard retry and provider-rejection proofs.

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::llm_proxy_test_support::{captured_logs, MockProviderMode, MockProviderStep};

pub const RUNTIME_KEY: &str = "prompt-guard-runtime-key";
pub const GUARD_A_TEXT: &str = "Dispatch guard alpha.";
pub const GUARD_B_TEXT: &str = "Dispatch guard beta.";
pub const WIRE_GUARD_TEXT: &str = "Guarded operator instruction.";
pub const REJECTION_SENTINEL: &str = "provider-rejection-sentinel-6a2f";
pub const SSE_SUCCESS_BODY: &str =
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n";

pub fn retryable_429() -> MockProviderStep {
    MockProviderStep::json(429, json!({"error": {"type": "rate_limit_error", "message": "retry"}}))
        .with_header("retry-after", "0")
}

pub fn retryable_503() -> MockProviderStep {
    MockProviderStep::json(
        503,
        json!({"error": {"type": "service_unavailable", "message": "retry"}}),
    )
}

pub fn retry_script(success: MockProviderStep) -> MockProviderMode {
    MockProviderMode::Scripted { steps: vec![retryable_429(), retryable_503(), success] }
}

/// Terminal role rejection with a provider-owned sentinel in every diagnostic
/// field, so redacted guarded diagnostics can be proven not to relay it.
pub fn role_rejection_step() -> MockProviderStep {
    MockProviderStep::json(
        400,
        json!({
            "error": {
                "type": "invalid_request_error",
                "code": "unsupported_value",
                "param": "messages[0].role",
                "message": format!("unsupported role {REJECTION_SENTINEL}")
            }
        }),
    )
}

/// Shared guarded llm block for rejection and stream-failure proofs.
pub fn guarded_llm(
    provider_base: &str,
    provider_key: &str,
    retry_budget: u8,
    routes: &str,
) -> String {
    format!(
        r#"llm:
  providers:
    - id: guarded
      base_url: {provider_base}
      auth:
        api_key: file:{provider_key}
      retry_budget: {retry_budget}
      enabled: true
  routes:
{routes}  defaults:
    profile_id: strict
    output_sanitization: false
    guards: [wire-guard]
  prompt_guards:
    definitions:
      - id: wire-guard
        precedence: client-first
        text: "{WIRE_GUARD_TEXT}"
"#
    )
}

pub fn route(model: &str, carrier: &str) -> String {
    format!(
        "    - model: {model}\n      provider_id: guarded\n      guard_carrier: {carrier}\n      output_sanitization: false\n      enabled: true\n"
    )
}

/// Four wildcard routes, one per transport/placement pair, all sharing two
/// deduplicated guard IDs through the defaults list.
pub fn retry_llm(
    sent_json: &str,
    sent_sse: &str,
    omitted_json: &str,
    omitted_sse: &str,
    provider_key: &str,
) -> String {
    let provider = |id: &str, base: &str| {
        format!(
            "    - id: {id}\n      base_url: {base}\n      auth:\n        api_key: file:{provider_key}\n      retry_budget: 2\n      enabled: true\n"
        )
    };
    let providers = provider("sent_json", sent_json)
        + &provider("sent_sse", sent_sse)
        + &provider("omitted_json", omitted_json)
        + &provider("omitted_sse", omitted_sse);
    format!(
        r#"llm:
  providers:
{providers}  routes:
    - model: "vendor/sent-json-*"
      provider_id: sent_json
      guard_carrier: system
      output_sanitization: false
      enabled: true
    - model: "vendor/sent-sse-*"
      provider_id: sent_sse
      guard_carrier: system
      output_sanitization: false
      enabled: true
    - model: "vendor/omitted-json-*"
      provider_id: omitted_json
      guard_carrier: none
      output_sanitization: false
      enabled: true
    - model: "vendor/omitted-sse-*"
      provider_id: omitted_sse
      guard_carrier: none
      output_sanitization: false
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
    guards: [guard-a, guard-b, guard-a]
  prompt_guards:
    definitions:
      - id: guard-a
        precedence: operator-first
        text: "{GUARD_A_TEXT}"
      - id: guard-b
        precedence: client-first
        text: "{GUARD_B_TEXT}"
"#
    )
}

pub async fn post_chat(
    client: &reqwest::Client,
    base_url: &str,
    request_id: &str,
    model: &str,
    stream: bool,
) -> reqwest::Response {
    client
        .post(format!("{base_url}/v1/chat/completions"))
        .bearer_auth(RUNTIME_KEY)
        .header("x-request-id", request_id)
        .json(&json!({
            "model": model,
            "stream": stream,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("request should complete")
}

pub fn attempts_for(events: &[Value], guard_id: &str) -> Vec<u64> {
    let mut attempts: Vec<u64> = events
        .iter()
        .filter(|event| event["fields"]["guard_id"].as_str() == Some(guard_id))
        .map(|event| event["fields"]["attempt"].as_u64().expect("numeric attempt"))
        .collect();
    attempts.sort_unstable();
    attempts
}

pub fn request_logs(logs: &Arc<Mutex<Vec<u8>>>, request_id: &str) -> Vec<String> {
    captured_logs(logs)
        .lines()
        .filter(|line| line.contains(request_id))
        .map(str::to_string)
        .collect()
}
