use std::sync::{Arc, Mutex};

use reqwest::StatusCode;
use serde_json::{json, Value};

use crate::llm_proxy_test_support::{
    captured_logs, guard_dispatch_events, install_global_log_capture, metrics_body,
    prompt_guard_dispatch_counts, prompt_guard_dispatch_metric_lines, start_mock_provider,
    write_key_file, write_runtime_config, MockProviderMode,
};

const RUNTIME_KEY: &str = "visibility-runtime-key";
const GUARD_ID: &str = "vis-guard";
const GUARD_TEXT: &str = "VISIBILITY-GUARD-TEXT-SENTINEL";
const CLIENT_TEXT: &str = "VISIBILITY-CLIENT-TEXT-SENTINEL";
const CLIENT_TOKEN: &str = "sk-visibilitytoken123";
const PROVIDER_ERROR: &str = "VISIBILITY-PROVIDER-ERROR-SENTINEL";
const PROVIDER_CREDENTIAL: &str = "visibility-provider-key";

fn runtime_config(
    success_base: &str,
    sse_base: &str,
    error_base: &str,
    provider_key: &str,
    metadata_mode: &str,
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
      profile: strict
sanitization:
  enabled: true
  default_profile: strict
  profiles:
    strict:
      mode_default: enforce
      categories:
        secrets: allow
        pii: allow
        corporate_markers: allow
      max_hits_per_request: 4096
llm:
  providers:
    - id: success
      base_url: {success_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
    - id: sse
      base_url: {sse_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
    - id: error
      base_url: {error_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: success
      guard_carrier: system
      enabled: true
    - model: gpt-4o-mini-sse
      provider_id: sse
      guard_carrier: system
      enabled: true
    - model: gpt-4o-mini-error
      provider_id: error
      guard_carrier: system
      enabled: true
    - model: gpt-4o-mini-omitted
      provider_id: success
      guard_carrier: none
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
    guards: [{GUARD_ID}]
  prompt_guards:
    definitions:
      - id: {GUARD_ID}
        precedence: client-first
        text: "{GUARD_TEXT}"
response_envelope:
  pokrov_metadata:
    mode: {metadata_mode}
"#,
        runtime_key = write_key_file(RUNTIME_KEY).display(),
        provider_key = provider_key,
        success_base = success_base,
        sse_base = sse_base,
        error_base = error_base,
        metadata_mode = metadata_mode,
    )
}

fn assert_no_guard_disclosure(surface: &str, rendered: &str) {
    for forbidden in [
        GUARD_ID,
        GUARD_TEXT,
        CLIENT_TEXT,
        CLIENT_TOKEN,
        PROVIDER_ERROR,
        PROVIDER_CREDENTIAL,
        RUNTIME_KEY,
        "guard_dispatch",
        "unsupported_carrier",
        "incompatible_client_shape",
        "guard_carrier",
        "guard_plan",
    ] {
        assert!(
            !rendered.contains(forbidden),
            "{surface} leaked {forbidden:?}: {rendered}"
        );
    }
}

fn assert_headers_clean(surface: &str, headers: &reqwest::header::HeaderMap) {
    let mut rendered = String::new();
    for (name, value) in headers {
        rendered.push_str(name.as_str());
        rendered.push('=');
        rendered.push_str(value.to_str().unwrap_or("<binary>"));
        rendered.push('\n');
    }
    assert_no_guard_disclosure(surface, &rendered);
}

fn assert_event_contract(event: &Value, expected_status: &str, expected_reason: Option<&str>) {
    let fields = event["fields"].as_object().expect("event fields");
    let mut names: Vec<&str> = fields.keys().map(String::as_str).collect();
    names.sort_unstable();
    let mut expected = vec![
        "action",
        "attempt",
        "component",
        "guard_id",
        "provider_id",
        "request_id",
        "route",
        "status",
    ];
    if expected_reason.is_some() {
        expected.push("reason");
    }
    expected.sort_unstable();
    assert_eq!(names, expected, "unexpected guard dispatch fields: {fields:?}");
    assert_eq!(fields["component"].as_str(), Some("llm_proxy"));
    assert_eq!(fields["action"].as_str(), Some("guard_dispatch"));
    assert_eq!(fields["guard_id"].as_str(), Some(GUARD_ID));
    assert_eq!(fields["status"].as_str(), Some(expected_status));
    assert_eq!(fields["attempt"].as_u64(), Some(0));
    assert_eq!(fields.get("reason").and_then(Value::as_str), expected_reason);
    let serialized = format!("{fields:?}");
    for forbidden in [GUARD_TEXT, CLIENT_TEXT, CLIENT_TOKEN, PROVIDER_ERROR] {
        assert!(
            !serialized.contains(forbidden),
            "guard_dispatch event leaked {forbidden:?}: {serialized}"
        );
    }
}

async fn assert_public_surfaces(
    client: &reqwest::Client,
    base_url: &str,
    request_id: &str,
) {
    // Non-echo success JSON.
    let response = client
        .post(format!("{base_url}/v1/chat/completions"))
        .bearer_auth(RUNTIME_KEY)
        .header("x-request-id", request_id)
        .json(&json!({
            "model": "gpt-4o-mini",
            "stream": false,
            "messages": [{"role": "user", "content": format!("{CLIENT_TEXT} {CLIENT_TOKEN}")}]
        }))
        .send()
        .await
        .expect("success request should complete");
    assert_eq!(response.status(), StatusCode::OK);
    assert_headers_clean("success headers", response.headers());
    let body = response.text().await.expect("success body");
    assert_no_guard_disclosure("success body", &body);

    // Non-echo success SSE.
    let sse_id = format!("{request_id}-sse");
    let response = client
        .post(format!("{base_url}/v1/chat/completions"))
        .bearer_auth(RUNTIME_KEY)
        .header("x-request-id", &sse_id)
        .json(&json!({
            "model": "gpt-4o-mini-sse",
            "stream": true,
            "messages": [{"role": "user", "content": format!("{CLIENT_TEXT} {CLIENT_TOKEN}")}]
        }))
        .send()
        .await
        .expect("SSE request should complete");
    assert_eq!(response.status(), StatusCode::OK);
    assert_headers_clean("SSE headers", response.headers());
    let body = response.text().await.expect("SSE body");
    assert_no_guard_disclosure("SSE body", &body);

    // Provider-controlled error text must never surface for a guarded route.
    let error_id = format!("{request_id}-error");
    let response = client
        .post(format!("{base_url}/v1/chat/completions"))
        .bearer_auth(RUNTIME_KEY)
        .header("x-request-id", &error_id)
        .json(&json!({
            "model": "gpt-4o-mini-error",
            "stream": false,
            "messages": [{"role": "user", "content": CLIENT_TEXT}]
        }))
        .send()
        .await
        .expect("error request should complete");
    assert!(!response.status().is_success(), "the error provider must fail the request");
    assert_headers_clean("error headers", response.headers());
    let body = response.text().await.expect("error body");
    assert_no_guard_disclosure("error body", &body);

    // An omitted placement has the same public surface as a sent one.
    let omitted_id = format!("{request_id}-omitted");
    let response = client
        .post(format!("{base_url}/v1/chat/completions"))
        .bearer_auth(RUNTIME_KEY)
        .header("x-request-id", &omitted_id)
        .json(&json!({
            "model": "gpt-4o-mini-omitted",
            "stream": false,
            "messages": [{"role": "user", "content": CLIENT_TEXT}]
        }))
        .send()
        .await
        .expect("omitted request should complete");
    assert_eq!(response.status(), StatusCode::OK);
    assert_headers_clean("omitted headers", response.headers());
    let body = response.text().await.expect("omitted body");
    assert_no_guard_disclosure("omitted body", &body);

    // The public catalog must not expose guard configuration or status.
    let response = client
        .get(format!("{base_url}/v1/models"))
        .bearer_auth(RUNTIME_KEY)
        .send()
        .await
        .expect("models request should complete");
    assert_eq!(response.status(), StatusCode::OK);
    assert_headers_clean("models headers", response.headers());
    assert_no_guard_disclosure("models body", &response.text().await.expect("models body"));

    // Public evaluation output must not name proxy guard state.
    let response = client
        .post(format!("{base_url}/v1/sanitize/evaluate"))
        .bearer_auth(RUNTIME_KEY)
        .header("x-request-id", format!("{request_id}-evaluate"))
        .json(&json!({
            "profile_id": "strict",
            "mode": "enforce",
            "payload": {"messages": [{"role": "user", "content": "hello"}]}
        }))
        .send()
        .await
        .expect("evaluate request should complete");
    assert_eq!(response.status(), StatusCode::OK);
    assert_headers_clean("evaluate headers", response.headers());
    assert_no_guard_disclosure("evaluate body", &response.text().await.expect("evaluate body"));
}

async fn run_visibility_case(logs: &Arc<Mutex<Vec<u8>>>, metadata_mode: &str) {
    let success_provider =
        start_mock_provider(MockProviderMode::fixed_success()).await;
    let sse_provider = start_mock_provider(MockProviderMode::Sse {
        status: 200,
        body: "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n"
            .to_string(),
    })
    .await;
    let error_provider = start_mock_provider(MockProviderMode::Json {
        status: 400,
        body: json!({
            "error": {
                "type": PROVIDER_ERROR,
                "code": PROVIDER_ERROR,
                "message": PROVIDER_ERROR
            }
        }),
    })
    .await;
    let provider_key = write_key_file("visibility-provider-key");
    let config_path = write_runtime_config(&runtime_config(
        &success_provider.base_url,
        &sse_provider.base_url,
        &error_provider.base_url,
        &provider_key.display().to_string(),
        metadata_mode,
    ));

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .expect("client should build");
    let base_url = handle.base_url();
    let request_id = format!("vis-{metadata_mode}");
    assert_eq!(
        prompt_guard_dispatch_counts(&metrics_body(&client, &base_url).await),
        [0, 0, 0],
        "a started runtime must pre-seed the bounded guard pairs at zero"
    );

    assert_public_surfaces(&client, &base_url, &request_id).await;

    let sent = guard_dispatch_events(logs, &request_id);
    assert_eq!(sent.len(), 1, "one sent event for the guarded JSON request: {sent:?}");
    assert_event_contract(&sent[0], "sent", None);
    assert_eq!(sent[0]["fields"]["route"].as_str(), Some("gpt-4o-mini"));
    assert_eq!(sent[0]["fields"]["provider_id"].as_str(), Some("success"));

    let sse_id = format!("{request_id}-sse");
    let sse = guard_dispatch_events(logs, &sse_id);
    assert_eq!(sse.len(), 1, "one sent event for the guarded SSE request: {sse:?}");
    assert_event_contract(&sse[0], "sent", None);
    assert_eq!(sse[0]["fields"]["route"].as_str(), Some("gpt-4o-mini-sse"));
    assert_eq!(sse[0]["fields"]["provider_id"].as_str(), Some("sse"));

    let error_id = format!("{request_id}-error");
    let error = guard_dispatch_events(logs, &error_id);
    assert_eq!(error.len(), 1, "one sent event for the rejected attempt: {error:?}");
    assert_event_contract(&error[0], "sent", None);
    assert_eq!(error[0]["fields"]["route"].as_str(), Some("gpt-4o-mini-error"));
    assert_eq!(error[0]["fields"]["provider_id"].as_str(), Some("error"));

    let omitted_id = format!("{request_id}-omitted");
    let omitted = guard_dispatch_events(logs, &omitted_id);
    assert_eq!(omitted.len(), 1, "one omitted event: {omitted:?}");
    assert_event_contract(&omitted[0], "omitted", Some("unsupported_carrier"));
    assert_eq!(omitted[0]["fields"]["route"].as_str(), Some("gpt-4o-mini-omitted"));

    let metrics = metrics_body(&client, &base_url).await;
    let lines = prompt_guard_dispatch_metric_lines(&metrics);
    assert_eq!(lines.len(), 3, "exactly three bounded pairs: {lines:?}");
    for pair in [
        "outcome=\"sent\",reason=\"none\"",
        "outcome=\"omitted\",reason=\"unsupported_carrier\"",
        "outcome=\"omitted\",reason=\"incompatible_client_shape\"",
    ] {
        assert!(
            lines.iter().any(|line| line.contains(pair)),
            "missing bounded pair {pair}: {lines:?}"
        );
    }
    for line in &lines {
        let (labels, _) = line.rsplit_once(' ').expect("metric value");
        let labels = labels
            .split_once('{')
            .and_then(|(_, rest)| rest.strip_suffix('}'))
            .expect("label set");
        let mut names: Vec<&str> = labels
            .split(',')
            .filter_map(|pair| pair.split_once('=').map(|(name, _)| name))
            .collect();
        names.sort_unstable();
        assert_eq!(names, vec!["outcome", "reason"], "unexpected guard metric labels: {line}");
        for forbidden in ["guard_id", "route", "model", "request_id", "provider"] {
            assert!(
                !labels.contains(forbidden),
                "guard metrics must not label {forbidden}: {line}"
            );
        }
    }
    let counts = prompt_guard_dispatch_counts(&metrics);
    assert_eq!(counts, [3, 1, 0], "one bounded increment per actual event");

    handle.shutdown().await.expect("shutdown should succeed");
    success_provider.shutdown().await;
    sse_provider.shutdown().await;
    error_provider.shutdown().await;
}

#[tokio::test]
async fn prompt_guard_visibility() {
    let logs = install_global_log_capture();

    run_visibility_case(&logs, "enabled").await;
    run_visibility_case(&logs, "suppressed").await;

    // Guard material and provider-controlled text must stay out of logs;
    // dispatch events carry only the configured guard ID and bounded fields.
    let captured = captured_logs(&logs);
    for forbidden in [
        GUARD_TEXT,
        CLIENT_TEXT,
        CLIENT_TOKEN,
        PROVIDER_ERROR,
        PROVIDER_CREDENTIAL,
        RUNTIME_KEY,
    ] {
        assert!(
            !captured.contains(forbidden),
            "guarded diagnostics leaked {forbidden:?}"
        );
    }
}
