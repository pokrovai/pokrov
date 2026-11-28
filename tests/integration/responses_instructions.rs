use std::time::Duration;

use reqwest::{Response, StatusCode};
use serde_json::{json, Value};

use crate::llm_proxy_test_support::{
    start_mock_provider, write_key_file, write_runtime_config, MockProviderMode,
};

fn chat_provider_body() -> Value {
    json!({
        "id": "chatcmpl-instructions",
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

fn runtime_config(
    provider_base: &str,
    runtime_key: &str,
    provider_key: &str,
    token_units_per_minute: u32,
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
        secrets: block
        pii: redact
        corporate_markers: mask
      mask_visible_suffix: 4
rate_limit:
  enabled: true
  default_profile: strict
  profiles:
    strict:
      requests_per_minute: 1000
      token_units_per_minute: {token_units_per_minute}
      burst_multiplier: 1.0
      enforcement_mode: enforce
llm:
  providers:
    - id: openai
      base_url: {provider_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: openai
      output_sanitization: false
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
"#,
        runtime_key = runtime_key,
        provider_key = provider_key,
        provider_base = provider_base,
        token_units_per_minute = token_units_per_minute,
    )
}

fn test_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .expect("client should build")
}

async fn post(client: &reqwest::Client, base_url: &str, key: &str, body: &Value) -> Response {
    client
        .post(format!("{base_url}/v1/responses"))
        .bearer_auth(key)
        .json(body)
        .send()
        .await
        .expect("request should complete")
}

async fn response_json(response: Response) -> Value {
    response.json().await.expect("json body expected")
}

#[tokio::test]
async fn responses_instructions_normalization() {
    let provider =
        start_mock_provider(MockProviderMode::Json { status: 200, body: chat_provider_body() })
            .await;
    let runtime_key = write_key_file("instructions-runtime-key");
    let provider_key = write_key_file("instructions-provider-key");
    let config_path = write_runtime_config(&runtime_config(
        &provider.base_url,
        &runtime_key.display().to_string(),
        &provider_key.display().to_string(),
        1_000_000,
    ));

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = test_client();
    let base_url = handle.base_url();

    let base_input = json!({"model": "gpt-4o-mini", "stream": false, "input": "plain input"});

    let omitted = post(&client, &base_url, "instructions-runtime-key", &base_input).await;
    assert_eq!(omitted.status(), StatusCode::OK);
    let omitted_units = response_json(omitted).await["pokrov"]["estimated_token_units"].clone();

    let mut null_input = base_input.clone();
    null_input["instructions"] = Value::Null;
    let admitted_null = post(&client, &base_url, "instructions-runtime-key", &null_input).await;
    assert_eq!(admitted_null.status(), StatusCode::OK);
    let admitted_null_body = response_json(admitted_null).await;

    let mut empty_input = base_input.clone();
    empty_input["instructions"] = json!("");
    let empty = post(&client, &base_url, "instructions-runtime-key", &empty_input).await;
    assert_eq!(empty.status(), StatusCode::OK);
    let empty_body = response_json(empty).await;

    assert_eq!(admitted_null_body["pokrov"]["estimated_token_units"], omitted_units);
    assert_eq!(empty_body["pokrov"]["estimated_token_units"], omitted_units);

    // Omission, null and empty instructions are wire-identical.
    let captures = provider.captured_requests().await;
    assert_eq!(captures.len(), 3);
    let expected_baseline = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "messages": [{"role": "user", "content": "plain input"}]
    });
    assert_eq!(captures[0], expected_baseline);
    assert_eq!(captures[1], expected_baseline);
    assert_eq!(captures[2], expected_baseline);

    let mut whitespace = base_input.clone();
    whitespace["instructions"] = json!("   ");
    let whitespace_response =
        post(&client, &base_url, "instructions-runtime-key", &whitespace).await;
    assert_eq!(whitespace_response.status(), StatusCode::OK);
    let captures = provider.captured_requests().await;
    let whitespace_capture = captures.last().expect("whitespace capture").clone();
    assert_eq!(
        whitespace_capture,
        json!({
            "model": "gpt-4o-mini",
            "stream": false,
            "messages": [
                {"role": "system", "content": "   "},
                {"role": "user", "content": "plain input"}
            ]
        }),
        "whitespace-only instructions must retain their bytes exactly once"
    );

    let mut sanitized = base_input.clone();
    sanitized["instructions"] = json!("contact alice@example.com");
    let sanitized_response = post(&client, &base_url, "instructions-runtime-key", &sanitized).await;
    assert_eq!(sanitized_response.status(), StatusCode::OK);
    let captures = provider.captured_requests().await;
    let sanitized_capture = captures.last().expect("sanitized capture").clone();
    assert_eq!(sanitized_capture["messages"].as_array().map(Vec::len), Some(2));
    assert_eq!(sanitized_capture["messages"][0]["role"], "system");
    assert_eq!(sanitized_capture["messages"][0]["content"], "contact [REDACTED]");
    assert_eq!(sanitized_capture["messages"][1]["role"], "user");
    assert_eq!(sanitized_capture["messages"][1]["content"], "plain input");
    assert!(
        sanitized_capture.get("instructions").is_none(),
        "the wire payload must not contain a top-level instructions field"
    );

    let ordered = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "instructions": "leading instruction",
        "input": [
            {"role": "system", "content": "client system"},
            {"role": "user", "content": "first"},
            {"role": "assistant", "content": "second"},
            {"role": "user", "content": "third"}
        ]
    });
    let ordered_response = post(&client, &base_url, "instructions-runtime-key", &ordered).await;
    assert_eq!(ordered_response.status(), StatusCode::OK);
    let captures = provider.captured_requests().await;
    let ordered_capture = captures.last().expect("ordered capture").clone();
    let roles = ordered_capture["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .map(|message| message["role"].as_str().unwrap_or_default())
        .collect::<Vec<_>>();
    assert_eq!(roles, vec!["system", "system", "user", "assistant", "user"]);
    assert_eq!(ordered_capture["messages"][0]["content"], "leading instruction");
    assert_eq!(ordered_capture["messages"][1]["content"], "client system");
    assert_eq!(ordered_capture["messages"][2]["content"], "first");
    assert_eq!(ordered_capture["messages"][3]["content"], "second");
    assert_eq!(ordered_capture["messages"][4]["content"], "third");

    let captures_before_invalid = provider.request_count();
    for invalid in [json!(42), json!(true), json!(["text"]), json!({"text": "value"})] {
        let mut body = base_input.clone();
        body["instructions"] = invalid;
        let response = post(&client, &base_url, "instructions-runtime-key", &body).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = response_json(response).await;
        assert_eq!(body["error"]["code"], "invalid_request");
        assert!(
            !body["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("minimal responses subset"),
            "instruction type errors must not carry the subset marker: {body}"
        );
    }
    assert_eq!(provider.request_count(), captures_before_invalid);

    let independently_invalid_input = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "instructions": "a valid instruction",
        "input": [42]
    });
    let response =
        post(&client, &base_url, "instructions-runtime-key", &independently_invalid_input).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response_json(response).await;
    assert_eq!(body["error"]["code"], "unsupported_request_subset");

    // A malformed instruction is reported even when `input` is also invalid.
    let mixed_invalid = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "instructions": 42,
        "input": [42]
    });
    let response =
        post(&client, &base_url, "instructions-runtime-key", &mixed_invalid).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response_json(response).await;
    assert_eq!(body["error"]["code"], "invalid_request");
    assert!(
        !body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("minimal responses subset"),
        "instruction type errors must win without the subset marker: {body}"
    );

    let captures_before_block = provider.request_count();
    let blocked = json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "instructions": "token sk-test-12345678",
        "input": "plain input"
    });
    let response = post(&client, &base_url, "instructions-runtime-key", &blocked).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = response_json(response).await;
    assert_eq!(body["error"]["code"], "policy_blocked");
    assert_eq!(provider.request_count(), captures_before_block);

    handle.shutdown().await.expect("shutdown should succeed");

    // A nonempty root instruction consumes quota that must be visible to the
    // limiter before semantic validation. Each runtime isolates limiter state.
    let captures_before_budget = provider.request_count();
    let omission_config = write_runtime_config(&runtime_config(
        &provider.base_url,
        &runtime_key.display().to_string(),
        &provider_key.display().to_string(),
        3,
    ));
    let omission_handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(omission_config)
        .await
        .expect("omission runtime should start");
    let response = post(
        &client,
        &omission_handle.base_url(),
        "instructions-runtime-key",
        &base_input,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK, "two input units fit a three-unit budget");
    omission_handle.shutdown().await.expect("shutdown should succeed");

    let instruction_config = write_runtime_config(&runtime_config(
        &provider.base_url,
        &runtime_key.display().to_string(),
        &provider_key.display().to_string(),
        3,
    ));
    let instruction_handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(instruction_config)
        .await
        .expect("instruction runtime should start");
    let mut tight_instruction = base_input.clone();
    tight_instruction["instructions"] = json!("instruction text");
    let response = post(
        &client,
        &instruction_handle.base_url(),
        "instructions-runtime-key",
        &tight_instruction,
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "instruction units must be charged before admission"
    );
    let body = response_json(response).await;
    assert_eq!(body["error"]["code"], "rate_limit_exceeded");
    instruction_handle.shutdown().await.expect("shutdown should succeed");

    assert_eq!(
        provider.request_count(),
        captures_before_budget + 1,
        "only the omission request may dispatch"
    );

    provider.shutdown().await;
}

#[tokio::test]
async fn responses_invalid_instructions_rate_limit_precedence() {
    let provider =
        start_mock_provider(MockProviderMode::Json { status: 200, body: chat_provider_body() })
            .await;
    let provider_key = write_key_file("precedence-provider-key");
    let runtime_keys = (0..4)
        .map(|index| write_key_file(&format!("precedence-runtime-key-{index}")))
        .collect::<Vec<_>>();

    let mut api_keys = String::new();
    for key in &runtime_keys {
        api_keys.push_str(&format!(
            "    - key: file:{}\n      profile: strict\n",
            key.display()
        ));
    }

    let config_path = write_runtime_config(&format!(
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
{api_keys}sanitization:
  enabled: false
rate_limit:
  enabled: true
  default_profile: strict
  profiles:
    strict:
      requests_per_minute: 1
      token_units_per_minute: 100000
      burst_multiplier: 1.0
      enforcement_mode: enforce
llm:
  providers:
    - id: openai
      base_url: {provider_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: openai
      output_sanitization: false
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
"#,
        api_keys = api_keys,
        provider_key = provider_key.display(),
        provider_base = provider.base_url,
    ));

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = test_client();
    let base_url = handle.base_url();

    for (index, invalid) in
        [json!(42), json!(true), json!(["text"]), json!({"text": "value"})].into_iter().enumerate()
    {
        let key = format!("precedence-runtime-key-{index}");
        let body = json!({
            "model": "gpt-4o-mini",
            "stream": false,
            "input": "hello",
            "instructions": invalid
        });

        let admitted = post(&client, &base_url, &key, &body).await;
        assert_eq!(
            admitted.status(),
            StatusCode::BAD_REQUEST,
            "an admitted invalid instruction must be a semantic validation failure"
        );
        let admitted_body = response_json(admitted).await;
        assert_eq!(admitted_body["error"]["code"], "invalid_request");
        assert_ne!(admitted_body["error"]["code"], "unsupported_request_subset");

        let denied = post(&client, &base_url, &key, &body).await;
        assert_eq!(
            denied.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "quota denial must precede semantic validation of instructions"
        );
        let denied_body = response_json(denied).await;
        assert_eq!(denied_body["error"]["code"], "rate_limit_exceeded");
    }

    assert_eq!(provider.request_count(), 0, "invalid instructions must never dispatch");

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}
