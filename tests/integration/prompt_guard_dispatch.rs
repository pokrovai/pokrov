use reqwest::StatusCode;
use serde_json::{json, Value};

use crate::llm_proxy_test_support::{
    guard_dispatch_events, install_global_log_capture, metrics_body, prompt_guard_dispatch_counts,
    start_mock_provider, write_key_file, write_runtime_config, MockProviderMode, MockProviderStep,
};
use crate::instruction_policy_test_support::{test_client, RUNTIME_KEY};

const GUARD_A_TEXT: &str = "Dispatch guard alpha.";
const GUARD_B_TEXT: &str = "Dispatch guard beta.";

fn runtime_config(retry_base: &str, steady_base: &str, provider_key: &str) -> String {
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
sanitization:
  enabled: true
  default_profile: strict
  profiles:
    strict:
      mode_default: enforce
      categories:
        secrets: redact
        pii: block
        corporate_markers: mask
      max_hits_per_request: 4096
llm:
  providers:
    - id: retry
      base_url: {retry_base}
      auth:
        api_key: file:{provider_key}
      retry_budget: 1
      enabled: true
    - id: steady
      base_url: {steady_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: retry
      guard_carrier: system
      enabled: true
    - model: gpt-4o-mini-none
      provider_id: steady
      guard_carrier: none
      enabled: true
    - model: gpt-4o-mini-free
      provider_id: steady
      guards: []
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
    guards: [guard-a, guard-b]
  prompt_guards:
    definitions:
      - id: guard-a
        precedence: operator-first
        text: "{GUARD_A_TEXT}"
      - id: guard-b
        precedence: client-first
        text: "{GUARD_B_TEXT}"
"#,
        retry_base = retry_base,
        steady_base = steady_base,
        runtime_key = write_key_file(RUNTIME_KEY).display(),
        provider_key = provider_key,
    )
}

#[tokio::test]
async fn prompt_guard_dispatch_counts_each_attempt() {
    let retry_provider = start_mock_provider(MockProviderMode::Scripted {
        steps: vec![
            MockProviderStep::json(
                429,
                json!({"error": {"type": "rate_limit_error", "message": "slow down"}}),
            )
            .with_header("retry-after", "0"),
            MockProviderStep::fixed_success(),
        ],
    })
    .await;
    let steady_provider = start_mock_provider(MockProviderMode::fixed_success()).await;
    let provider_key = write_key_file("dispatch-proof-provider-key");
    let config_path = write_runtime_config(&runtime_config(
        &retry_provider.base_url,
        &steady_provider.base_url,
        &provider_key.display().to_string(),
    ));
    let logs = install_global_log_capture();

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = test_client();
    let base_url = handle.base_url();

    // A retryable 429 then success keeps one payload and records each guard
    // once per actual attempt index.
    let before = prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await);
    let response = client
        .post(format!("{base_url}/v1/chat/completions"))
        .bearer_auth(RUNTIME_KEY)
        .header("x-request-id", "dispatch-retry")
        .json(&json!({
            "model": "gpt-4o-mini",
            "stream": false,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("retry request should complete");
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.expect("success body should drain");

    let captures = retry_provider.captured_requests().await;
    assert_eq!(captures.len(), 2, "the route must dispatch twice");
    assert_eq!(captures[0], captures[1], "both attempts must carry the same body");
    for text in [GUARD_A_TEXT, GUARD_B_TEXT] {
        assert!(
            captures[0]["messages"][0]["content"]
                .as_str()
                .expect("inserted guard content")
                .contains(text),
            "the attempted payload must include {text:?}"
        );
    }

    let events = guard_dispatch_events(&logs, "dispatch-retry");
    assert_eq!(events.len(), 4, "two guards at each of two attempts: {events:?}");
    let mut attempts: Vec<u64> = events
        .iter()
        .map(|event| event["fields"]["attempt"].as_u64().expect("numeric attempt"))
        .collect();
    attempts.sort_unstable();
    assert_eq!(attempts, vec![0, 0, 1, 1]);
    for event in &events {
        let fields = &event["fields"];
        assert_eq!(fields["status"].as_str(), Some("sent"));
        assert_eq!(fields["route"].as_str(), Some("gpt-4o-mini"));
        assert_eq!(fields["provider_id"].as_str(), Some("retry"));
        assert_eq!(fields["component"].as_str(), Some("llm_proxy"));
        assert!(fields.get("reason").is_none(), "sent events carry no reason: {fields}");
        let guard_id = fields["guard_id"].as_str().expect("guard id");
        assert!(matches!(guard_id, "guard-a" | "guard-b"), "unexpected guard {guard_id}");
    }
    let after = prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await);
    assert_eq!(after[0] - before[0], 4, "sent/none must count each guard attempt");

    // An omitted placement is still accounted at the actual attempt.
    let response = client
        .post(format!("{base_url}/v1/chat/completions"))
        .bearer_auth(RUNTIME_KEY)
        .header("x-request-id", "dispatch-omitted")
        .json(&json!({
            "model": "gpt-4o-mini-none",
            "stream": false,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("omitted request should complete");
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.expect("omitted body should drain");
    let omitted_captures = steady_provider.captured_requests().await;
    assert_eq!(omitted_captures.len(), 1);
    let omitted_body = omitted_captures[0].to_string();
    for text in [GUARD_A_TEXT, GUARD_B_TEXT] {
        assert!(!omitted_body.contains(text), "omitted payload must stay unchanged");
    }
    let events = guard_dispatch_events(&logs, "dispatch-omitted");
    assert_eq!(events.len(), 2, "one event per effective guard: {events:?}");
    for event in &events {
        let fields = &event["fields"];
        assert_eq!(fields["status"].as_str(), Some("omitted"));
        assert_eq!(fields["reason"].as_str(), Some("unsupported_carrier"));
        assert_eq!(fields["attempt"].as_u64(), Some(0));
        assert_eq!(fields["route"].as_str(), Some("gpt-4o-mini-none"));
        assert_eq!(fields["provider_id"].as_str(), Some("steady"));
    }
    let after_omitted = prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await);
    assert_eq!(after_omitted[1] - before[1], 2);
    assert_eq!(after_omitted[2], before[2], "no incompatible-shape omission was recorded");

    // A guard-free route records no event or increment.
    let response = client
        .post(format!("{base_url}/v1/chat/completions"))
        .bearer_auth(RUNTIME_KEY)
        .header("x-request-id", "dispatch-free")
        .json(&json!({
            "model": "gpt-4o-mini-free",
            "stream": false,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("guard-free request should complete");
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.expect("guard-free body should drain");
    assert!(guard_dispatch_events(&logs, "dispatch-free").is_empty());
    let after_free = prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await);
    assert_eq!(after_free, after_omitted, "guard-free requests must not change guard counters");

    // Every event carries exactly the documented field allowlist.
    for request_id in ["dispatch-retry", "dispatch-omitted"] {
        for event in guard_dispatch_events(&logs, request_id) {
            let fields = event["fields"].as_object().expect("event fields");
            let mut names: Vec<&str> = fields.keys().map(String::as_str).collect();
            names.sort_unstable();
            let expected = if fields.get("status").and_then(Value::as_str) == Some("sent") {
                vec!["action", "attempt", "component", "guard_id", "provider_id", "request_id", "route", "status"]
            } else {
                vec!["action", "attempt", "component", "guard_id", "provider_id", "reason", "request_id", "route", "status"]
            };
            assert_eq!(names, expected, "unexpected guard dispatch fields: {fields:?}");
        }
    }

    handle.shutdown().await.expect("shutdown should succeed");
    retry_provider.shutdown().await;
    steady_provider.shutdown().await;
}
