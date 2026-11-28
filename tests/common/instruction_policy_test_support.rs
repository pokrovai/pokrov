use std::sync::{Arc, Mutex};

use reqwest::{Client, Response};
use serde_json::{json, Value};

use crate::llm_proxy_test_support::{
    captured_logs, start_mock_provider, write_key_file, MockProviderHandle, MockProviderMode,
};

pub const RUNTIME_KEY: &str = "instruction-policy-key";

fn chat_provider_body() -> Value {
    json!({
        "id": "chatcmpl-policy",
        "object": "chat.completion",
        "created": 1,
        "model": "gpt-4o-mini",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "ok"},
            "finish_reason": "stop"
        }]
    })
}

fn sse_provider_body() -> String {
    "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n"
        .to_string()
}

pub async fn start_providers() -> (MockProviderHandle, MockProviderHandle) {
    let json_provider =
        start_mock_provider(MockProviderMode::Json { status: 200, body: chat_provider_body() })
            .await;
    let sse_provider = start_mock_provider(MockProviderMode::Sse {
        status: 200,
        body: sse_provider_body(),
    })
    .await;
    (json_provider, sse_provider)
}

pub fn runtime_config(
    json_base: &str,
    sse_base: &str,
    provider_key: &str,
    max_hits: Option<u32>,
) -> String {
    runtime_config_with_categories(json_base, sse_base, provider_key, max_hits, "redact", "block")
}

pub fn runtime_config_with_categories(
    json_base: &str,
    sse_base: &str,
    provider_key: &str,
    max_hits: Option<u32>,
    secrets_action: &str,
    pii_action: &str,
) -> String {
    runtime_config_inner(
        json_base,
        sse_base,
        provider_key,
        max_hits,
        secrets_action,
        pii_action,
        None,
    )
}

pub const POLICY_GUARD_ID: &str = "policy-accounting-guard";
pub const POLICY_GUARD_TEXT: &str = "Policy accounting guard instruction.";

/// Builds the same runtime with an active prompt-guard plan on both routes.
/// `guards_list` is the raw YAML activation value, e.g. `[policy-accounting-guard]`
/// or `[]` for an explicit empty plan.
pub fn runtime_config_with_guard_plan(
    json_base: &str,
    sse_base: &str,
    provider_key: &str,
    max_hits: Option<u32>,
    guards_list: &str,
) -> String {
    runtime_config_inner(
        json_base,
        sse_base,
        provider_key,
        max_hits,
        "redact",
        "block",
        Some(guards_list),
    )
}

fn runtime_config_inner(
    json_base: &str,
    sse_base: &str,
    provider_key: &str,
    max_hits: Option<u32>,
    secrets_action: &str,
    pii_action: &str,
    guards_list: Option<&str>,
) -> String {
    let sanitization = match max_hits {
        Some(max_hits) => format!(
            r#"sanitization:
  enabled: true
  default_profile: strict
  profiles:
    strict:
      mode_default: enforce
      categories:
        secrets: {secrets_action}
        pii: {pii_action}
        corporate_markers: mask
      mask_visible_suffix: 4
      max_hits_per_request: {max_hits}
"#
        ),
        None => "sanitization:\n  enabled: false\n".to_string(),
    };
    let runtime_key = write_key_file(RUNTIME_KEY);
    let guard_carrier = if guards_list.is_some() {
        "      guard_carrier: system\n"
    } else {
        ""
    };
    let guard_section = match guards_list {
        Some(list) => format!(
            r#"    guards: {list}
  prompt_guards:
    definitions:
      - id: {POLICY_GUARD_ID}
        precedence: client-first
        text: "{POLICY_GUARD_TEXT}"
"#
        ),
        None => String::new(),
    };

    format!(
        r#"
server:
  host: 127.0.0.1
  port: 0
logging:
  level: info
  format: json
shutdown:
  drain_timeout_ms: 300
  grace_period_ms: 900
security:
  api_keys:
    - key: file:{runtime_key}
      profile: strict
{sanitization}llm:
  providers:
    - id: json_provider
      base_url: {json_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
    - id: sse_provider
      base_url: {sse_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: json_provider
      output_sanitization: false
{guard_carrier}      enabled: true
    - model: gpt-4o-mini-stream
      provider_id: sse_provider
      output_sanitization: false
{guard_carrier}      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
{guard_section}"#,
        runtime_key = runtime_key.display(),
        sanitization = sanitization,
        provider_key = provider_key,
        json_base = json_base,
        sse_base = sse_base,
    )
}

pub fn test_client() -> Client {
    Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .expect("client should build")
}

pub async fn post(
    client: &Client,
    base_url: &str,
    endpoint: &str,
    request_id: &str,
    body: &Value,
) -> Response {
    client
        .post(format!("{base_url}{endpoint}"))
        .bearer_auth(RUNTIME_KEY)
        .header("x-request-id", request_id)
        .json(body)
        .send()
        .await
        .expect("request should complete")
}

pub async fn body_json(response: Response) -> Value {
    response.json().await.expect("json body expected")
}

fn audit_events(logs: &Arc<Mutex<Vec<u8>>>, request_id: &str) -> Vec<Value> {
    captured_logs(logs)
        .lines()
        .filter(|line| line.contains(request_id))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| {
            event["fields"]["action"].as_str() == Some("audit")
                && event["fields"]["request_id"].as_str() == Some(request_id)
        })
        .collect()
}

pub fn assert_block_audit(
    logs: &Arc<Mutex<Vec<u8>>>,
    request_id: &str,
    reason: &str,
    hits: u64,
) {
    let events = audit_events(logs, request_id);
    assert_eq!(
        events.len(),
        1,
        "expected one terminal audit for {request_id}: {events:?}; raw audit lines: {:?}",
        captured_logs(logs)
            .lines()
            .filter(|line| line.contains("\"audit\""))
            .collect::<Vec<_>>()
    );
    let fields = &events[0]["fields"];
    assert_eq!(fields["final_action"].as_str(), Some("Block"), "{fields}");
    assert_eq!(fields["blocked"].as_bool(), Some(true), "{fields}");
    assert_eq!(fields["rule_hits_total"].as_u64(), Some(hits), "{fields}");
    assert_eq!(fields["block_reason"].as_str(), Some(reason), "{fields}");
    assert_eq!(fields["upstream_status"].as_str(), Some("None"), "{fields}");
}

pub fn assert_no_block_audit(logs: &Arc<Mutex<Vec<u8>>>, request_id: &str) {
    let events = audit_events(logs, request_id);
    assert_eq!(events.len(), 1, "expected one terminal audit for {request_id}: {events:?}");
    let fields = &events[0]["fields"];
    assert_ne!(fields["final_action"].as_str(), Some("Block"), "{fields}");
    assert_eq!(fields["blocked"].as_bool(), Some(false), "{fields}");
    assert_eq!(fields["block_reason"].as_str(), Some("none"), "{fields}");
}

pub async fn blocked_policy_series(client: &Client, base_url: &str, route: &str) -> u64 {
    let payload = client
        .get(format!("{base_url}/metrics"))
        .send()
        .await
        .expect("metrics should respond")
        .text()
        .await
        .expect("metrics body should decode");
    payload
        .lines()
        .filter(|line| line.starts_with("pokrov_blocked_total{"))
        .filter(|line| line.contains(&format!("route=\"{route}\"")))
        .filter(|line| line.contains("block_reason=\"policy\""))
        .filter_map(|line| line.rsplit_once(' '))
        .filter_map(|(_, value)| value.trim().parse::<f64>().ok())
        .sum::<f64>() as u64
}

/// Every captured line for one request must stay free of guard-dispatch
/// records and payload traces; blocked requests never reach composition,
/// dispatch or payload tracing.
pub fn assert_no_trace_or_guard_line(
    logs: &Arc<Mutex<Vec<u8>>>,
    request_id: &str,
) {
    let captured = captured_logs(logs);
    for line in captured.lines().filter(|line| line.contains(request_id)) {
        for forbidden in ["guard_dispatch", "llm_upstream_payload", "llm_final_response_payload"] {
            assert!(
                !line.contains(forbidden),
                "{request_id} must not emit {forbidden}: {line}"
            );
        }
    }
}
