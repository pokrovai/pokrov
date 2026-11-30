//! Release-mode latency budget for sanitized and unsanitized Chat tool-argument
//! restoration. The `tool-perf-policy` route measures live incremental Chat
//! delivery; the plain route is the unsanitized control. The fixture is
//! generated before timing; every measured request drains the complete SSE body.

use std::time::{Duration, Instant};

use pokrov_runtime::bootstrap::RuntimeHandle;
use reqwest::{Client, StatusCode};
use serde_json::json;

use super::{
    llm_proxy_test_support::{
        start_mock_provider, write_key_file, write_runtime_config, MockProviderMode,
    },
    sse_tool_argument_test_support::{
        token_for, PROVIDER_API_KEY, REHYDRATION_KEY, RUNTIME_API_KEY, TOOL_FRAGMENT, TOOL_MODEL,
    },
};

/// Sanitized live incremental Chat route under measurement.
const POLICY_ROUTE: &str = "tool-perf-policy";
/// Unsanitized transport control route.
const PLAIN_ROUTE: &str = "tool-perf-plain";
const TARGET_BYTES: usize = 32 * 1024;
const WARMUPS: usize = 5;
const SAMPLES: usize = 40;
const P95_BUDGET_MS: u64 = 50;

fn runtime_config(
    runtime_key: &std::path::Path,
    provider_key: &std::path::Path,
    rehydration_key: &std::path::Path,
    provider_base: &str,
) -> String {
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
      profile: custom
sanitization:
  enabled: true
  default_profile: custom
  rehydration_key: file:{rehydration_key}
  profiles:
    custom:
      mode_default: enforce
      categories:
        secrets: allow
        pii: allow
        corporate_markers: allow
        custom: allow
      mask_visible_suffix: 4
      custom_rules:
        - id: custom.tool_marker
          category: custom
          pattern: 'acme"corp'
          action: replace
          replacement: "[PKV_TOKEN]"
          priority: 100
          enabled: true
llm:
  providers:
    - id: openai
      base_url: {provider_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
  routes:
    - model: {policy_route}
      provider_id: openai
      output_sanitization: true
      enabled: true
    - model: {plain_route}
      provider_id: openai
      output_sanitization: false
      enabled: true
  defaults:
    profile_id: custom
    output_sanitization: false
"#,
        runtime_key = runtime_key.display(),
        provider_key = provider_key.display(),
        rehydration_key = rehydration_key.display(),
        provider_base = provider_base,
        policy_route = POLICY_ROUTE,
        plain_route = PLAIN_ROUTE,
    )
}

fn argument_event(arguments: &str, tool: u64) -> String {
    let payload = json!({
        "id": "chatcmpl-perf",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": TOOL_MODEL,
        "choices": [{
            "index": 0,
            "delta": {"tool_calls": [{
                "index": tool,
                "id": format!("call_perf_{tool}"),
                "type": "function",
                "function": {"name": "lookup", "arguments": arguments}
            }]},
            "finish_reason": null
        }]
    });
    format!("data: {payload}\n\n")
}

fn finish_event() -> String {
    let payload = json!({
        "id": "chatcmpl-perf",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": TOOL_MODEL,
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "tool_calls"
        }]
    });
    format!("data: {payload}\n\n")
}

/// Builds roughly 32 KiB of interleaved Chat deltas for two tool calls. The
/// main call carries split, whole, and absent tokens; the second call keeps an
/// independent inner document so interleaving exercises per-pair state. The
/// returned expected strings are the exact inner argument JSON after restore.
fn traffic_body(token: &str) -> (String, String, String) {
    let split = token.len() / 2;
    let quoted = serde_json::to_string(TOOL_FRAGMENT).expect("fragment should serialize");
    let restored = &quoted[1..quoted.len() - 1];
    let mut expected0 = String::from("{\"q\":\"");
    let mut expected1 = String::from("{\"note\":\"");

    let mut body = String::with_capacity(TARGET_BYTES + 1024);
    body.push_str(&argument_event("{\"q\":\"", 0));
    body.push_str(&argument_event("{\"note\":\"", 1));
    let mut cycle = 0usize;
    while body.len() < TARGET_BYTES {
        body.push_str(&argument_event(&format!("chunk-{cycle}:"), 0));
        expected0.push_str(&format!("chunk-{cycle}:"));
        body.push_str(&argument_event(&format!("note-{cycle}"), 1));
        expected1.push_str(&format!("note-{cycle}"));
        let split_token = match cycle % 3 {
            0 => {
                body.push_str(&argument_event(&token[..split], 0));
                true
            }
            1 => {
                body.push_str(&argument_event(token, 0));
                expected0.push_str(restored);
                false
            }
            _ => {
                body.push_str(&argument_event("absent-token", 0));
                expected0.push_str("absent-token");
                false
            }
        };
        body.push_str(&argument_event("-tail", 1));
        expected1.push_str("-tail");
        if split_token {
            // Complete the split token only after the interleaved call, so
            // cross-pair state cannot absorb the fragment.
            body.push_str(&argument_event(&token[split..], 0));
            expected0.push_str(restored);
        } else {
            body.push_str(&argument_event("-tail", 0));
            expected0.push_str("-tail");
        }
        cycle += 1;
    }
    expected0.push_str("\"}");
    expected1.push_str("\"}");
    body.push_str(&argument_event("\"}", 0));
    body.push_str(&argument_event("\"}", 1));
    body.push_str(&finish_event());
    body.push_str("data: [DONE]\n\n");
    (body, expected0, expected1)
}

fn percentile(samples: &[Duration], p: usize) -> Duration {
    if samples.is_empty() {
        return Duration::ZERO;
    }
    let index = ((samples.len() - 1) * p) / 100;
    samples[index]
}

async fn drain(client: &Client, base_url: &str, request: &serde_json::Value) {
    let response = client
        .post(format!("{base_url}/v1/chat/completions"))
        .header("authorization", format!("Bearer {RUNTIME_API_KEY}"))
        .json(request)
        .send()
        .await
        .expect("request should complete");
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.expect("body should drain");
}

fn assembled_arguments_for(body: &str, choice_index: u64, tool_index: u64) -> String {
    let mut assembled = String::new();
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data:") else { continue };
        let Ok(payload) = serde_json::from_str::<serde_json::Value>(data.trim()) else {
            continue;
        };
        let Some(choices) = payload.get("choices").and_then(serde_json::Value::as_array) else {
            continue;
        };
        for choice in choices {
            if choice.get("index").and_then(serde_json::Value::as_u64) != Some(choice_index) {
                continue;
            }
            let Some(calls) = choice
                .get("delta")
                .and_then(|delta| delta.get("tool_calls"))
                .and_then(serde_json::Value::as_array)
            else {
                continue;
            };
            for call in calls {
                if call.get("index").and_then(serde_json::Value::as_u64) != Some(tool_index) {
                    continue;
                }
                if let Some(arguments) = call
                    .get("function")
                    .and_then(|function| function.get("arguments"))
                    .and_then(serde_json::Value::as_str)
                {
                    assembled.push_str(arguments);
                }
            }
        }
    }
    assembled
}

async fn verify_arguments(
    client: &Client,
    base_url: &str,
    request: &serde_json::Value,
    expected0: &str,
    expected1: &str,
) {
    let response = client
        .post(format!("{base_url}/v1/chat/completions"))
        .header("authorization", format!("Bearer {RUNTIME_API_KEY}"))
        .json(request)
        .send()
        .await
        .expect("verification request should complete");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.bytes().await.expect("verification body should drain");
    let text = String::from_utf8_lossy(&body);
    assert!(!text.contains("__PKV_"), "every known token must restore");
    assert_eq!(assembled_arguments_for(&text, 0, 0), expected0);
    assert_eq!(assembled_arguments_for(&text, 0, 1), expected1);
}

#[tokio::test]
async fn llm_sse_tool_argument_overhead_stays_within_budget() {
    let token = token_for(TOOL_FRAGMENT);
    let (body, expected0, expected1) = traffic_body(&token);
    assert!(body.len() >= TARGET_BYTES, "fixture must cover 32 KiB: {}", body.len());
    assert!(body.len() < TARGET_BYTES + 4096, "fixture should stay near 32 KiB: {}", body.len());

    let provider = start_mock_provider(MockProviderMode::Sse { status: 200, body }).await;
    let runtime_key = write_key_file(RUNTIME_API_KEY);
    let provider_key = write_key_file(PROVIDER_API_KEY);
    let rehydration_key = write_key_file(REHYDRATION_KEY);
    let config_path = write_runtime_config(&runtime_config(
        &runtime_key,
        &provider_key,
        &rehydration_key,
        &provider.base_url,
    ));
    let runtime: RuntimeHandle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client =
        Client::builder().timeout(Duration::from_secs(3)).build().expect("client should build");

    let mut results = Vec::new();
    for model in [POLICY_ROUTE, PLAIN_ROUTE] {
        let request = json!({
            "model": model,
            "stream": true,
            "messages": [{
                "role": "user",
                "content": format!("please restore {TOOL_FRAGMENT} here")
            }],
            "metadata": {"profile": "custom"}
        });
        for _ in 0..WARMUPS {
            drain(&client, &runtime.base_url(), &request).await;
        }

        let mut latencies = Vec::with_capacity(SAMPLES);
        for _ in 0..SAMPLES {
            let started = Instant::now();
            let response = client
                .post(format!("{}/v1/chat/completions", runtime.base_url()))
                .header("authorization", format!("Bearer {RUNTIME_API_KEY}"))
                .json(&request)
                .send()
                .await
                .expect("request should complete");
            assert_eq!(response.status(), StatusCode::OK);
            let _ = response.bytes().await.expect("body should drain");
            latencies.push(started.elapsed());
        }

        verify_arguments(&client, &runtime.base_url(), &request, &expected0, &expected1).await;

        latencies.sort_unstable();
        let p95 = percentile(&latencies, 95);
        let p99 = percentile(&latencies, 99);
        println!(
            "{model}: p95={}ms p99={}ms over {SAMPLES} requests",
            p95.as_millis(),
            p99.as_millis()
        );
        results.push((model, p95, p99));
    }

    // The budget applies to proxy plus sanitization overhead, not to the
    // absolute end-to-end latency: the plain control shares the same runtime,
    // mock provider, client and CI runner baseline. Measuring the delta keeps
    // the test meaningful on slower shared runners.
    let policy_p95 = results
        .iter()
        .find(|(model, _, _)| *model == POLICY_ROUTE)
        .map(|(_, p95, _)| *p95)
        .expect("policy route must be measured");
    let plain_p95 = results
        .iter()
        .find(|(model, _, _)| *model == PLAIN_ROUTE)
        .map(|(_, p95, _)| *p95)
        .expect("plain control route must be measured");
    let overhead = policy_p95.saturating_sub(plain_p95);
    assert!(
        overhead <= Duration::from_millis(P95_BUDGET_MS),
        "{POLICY_ROUTE}: p95 overhead over {PLAIN_ROUTE} must be <= {P95_BUDGET_MS}ms, got {}us (policy {}us, plain {}us)",
        overhead.as_micros(),
        policy_p95.as_micros(),
        plain_p95.as_micros()
    );

    runtime.shutdown().await.expect("runtime should stop cleanly");
    provider.shutdown().await;
}

const INCREMENTAL_WARMUPS: usize = 5;
const INCREMENTAL_SAMPLES: usize = 20;

fn incremental_delta(field: &str, value: &str) -> String {
    let payload = json!({
        "id": "chatcmpl-incremental-perf",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": TOOL_MODEL,
        "choices": [{
            "index": 0,
            "delta": {field: value},
            "finish_reason": null
        }]
    });
    format!("data: {payload}\n\n")
}

fn incremental_body(token: &str) -> (String, String, String) {
    let split = token.len() / 2;
    let mut body = String::new();
    body.push_str(&incremental_delta("content", "alpha "));
    body.push_str(&incremental_delta("content", &token[..split]));
    body.push_str(&incremental_delta("reasoning_content", "think "));
    body.push_str(&incremental_delta("content", &token[split..]));
    body.push_str(&incremental_delta("reasoning_content", &token[..split]));
    body.push_str(&incremental_delta("content", " omega"));
    body.push_str(&incremental_delta("reasoning_content", &token[split..]));
    body.push_str(&incremental_delta("reasoning_content", " done"));
    body.push_str("data: [DONE]\n\n");
    let expected_content = format!("alpha {TOOL_FRAGMENT} omega");
    let expected_reasoning = format!("think {TOOL_FRAGMENT} done");
    (body, expected_content, expected_reasoning)
}

fn incremental_request() -> serde_json::Value {
    json!({
        "model": POLICY_ROUTE,
        "stream": true,
        "messages": [{
            "role": "user",
            "content": format!("please restore {TOOL_FRAGMENT} here")
        }],
        "metadata": {"profile": "custom"}
    })
}

fn delta_values(body: &str, field: &str) -> String {
    let mut out = String::new();
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data:") else { continue };
        let Ok(payload) = serde_json::from_str::<serde_json::Value>(data.trim()) else {
            continue;
        };
        let Some(choices) = payload.get("choices").and_then(serde_json::Value::as_array) else {
            continue;
        };
        for choice in choices {
            if let Some(value) = choice
                .get("delta")
                .and_then(|delta| delta.get(field))
                .and_then(serde_json::Value::as_str)
            {
                out.push_str(value);
            }
        }
    }
    out
}

async fn timed_proxied(
    client: &Client,
    base_url: &str,
    request: &serde_json::Value,
) -> Duration {
    let started = Instant::now();
    let response = client
        .post(format!("{base_url}/v1/chat/completions"))
        .header("authorization", format!("Bearer {RUNTIME_API_KEY}"))
        .json(request)
        .send()
        .await
        .expect("proxied request should complete");
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.expect("proxied body should drain");
    started.elapsed()
}

async fn timed_direct(client: &Client, direct_url: &str, request: &serde_json::Value) -> Duration {
    let started = Instant::now();
    let response = client
        .post(direct_url)
        .header("authorization", format!("Bearer {RUNTIME_API_KEY}"))
        .json(request)
        .send()
        .await
        .expect("direct provider request should complete");
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.expect("direct body should drain");
    started.elapsed()
}

/// Measures end-to-end latency only. Incremental delivery causality is
/// asserted by the gated integration test; this test drains complete bodies.
#[tokio::test]
async fn llm_incremental_chat_policy_overhead() {
    let token = token_for(TOOL_FRAGMENT);
    let (body, expected_content, expected_reasoning) = incremental_body(&token);
    let provider = start_mock_provider(MockProviderMode::Sse { status: 200, body }).await;
    let runtime_key = write_key_file(RUNTIME_API_KEY);
    let provider_key = write_key_file(PROVIDER_API_KEY);
    let rehydration_key = write_key_file(REHYDRATION_KEY);
    let config_path = write_runtime_config(&runtime_config(
        &runtime_key,
        &provider_key,
        &rehydration_key,
        &provider.base_url,
    ));
    let runtime: RuntimeHandle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client =
        Client::builder().timeout(Duration::from_secs(3)).build().expect("client should build");
    let request = incremental_request();
    let direct_url = format!("{}/chat/completions", provider.base_url);

    for _ in 0..INCREMENTAL_WARMUPS {
        let _ = timed_proxied(&client, &runtime.base_url(), &request).await;
        let _ = timed_direct(&client, &direct_url, &request).await;
    }

    let mut proxied = Vec::with_capacity(INCREMENTAL_SAMPLES);
    let mut direct = Vec::with_capacity(INCREMENTAL_SAMPLES);
    for _ in 0..INCREMENTAL_SAMPLES {
        proxied.push(timed_proxied(&client, &runtime.base_url(), &request).await);
        direct.push(timed_direct(&client, &direct_url, &request).await);
    }

    let response = client
        .post(format!("{}/v1/chat/completions", runtime.base_url()))
        .header("authorization", format!("Bearer {RUNTIME_API_KEY}"))
        .json(&request)
        .send()
        .await
        .expect("verification request should complete");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.bytes().await.expect("verification body should drain");
    let text = String::from_utf8_lossy(&body);
    assert!(!text.contains("__PKV_"), "all known tokens must restore");
    assert_eq!(delta_values(&text, "content"), expected_content);
    assert_eq!(delta_values(&text, "reasoning_content"), expected_reasoning);

    proxied.sort_unstable();
    direct.sort_unstable();
    let proxied_p95 = percentile(&proxied, 95);
    let direct_p95 = percentile(&direct, 95);
    let overhead = proxied_p95.saturating_sub(direct_p95);
    println!(
        "llm_incremental_chat_policy_overhead: samples={INCREMENTAL_SAMPLES} \
         proxied_p95={}us direct_p95={}us overhead={}us",
        proxied_p95.as_micros(),
        direct_p95.as_micros(),
        overhead.as_micros()
    );
    assert!(
        overhead <= Duration::from_millis(P95_BUDGET_MS),
        "incremental policy overhead must be <= {P95_BUDGET_MS}ms, got {}us",
        overhead.as_micros()
    );

    runtime.shutdown().await.expect("runtime should stop cleanly");
    provider.shutdown().await;
}
