use std::time::Duration;

use pokrov_runtime::bootstrap::{BootstrapError, RuntimeHandle};
use reqwest::StatusCode;

use super::llm_proxy_test_support::{
    start_mock_provider, write_key_file, write_runtime_config, MockProviderMode,
};
use super::mcp_test_support::{start_mock_mcp_server, MockMcpMode};

const REHYDRATION_KEY: &str = "pokrov-rehydration-test-key";
const SUBSTITUTION_KEY: &str = "secret";
const SUBSTITUTION_VALUE: &str = "с3кр3т";

fn llm_config(
    runtime_key: &std::path::Path,
    provider_key: &std::path::Path,
    rehydration_key: Option<&std::path::Path>,
    provider_base: &str,
) -> String {
    let rehydration_key_line = match rehydration_key {
        Some(path) => format!("  rehydration_key: file:{}", path.display()),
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
      profile: custom
sanitization:
  enabled: true
  default_profile: custom
{rehydration_key_line}
  profiles:
    minimal:
      mode_default: enforce
      categories:
        secrets: mask
        pii: allow
        corporate_markers: allow
      mask_visible_suffix: 4
    strict:
      mode_default: enforce
      categories:
        secrets: mask
        pii: redact
        corporate_markers: mask
      mask_visible_suffix: 4
    custom:
      mode_default: enforce
      categories:
        secrets: allow
        pii: allow
        corporate_markers: allow
        custom: allow
      mask_visible_suffix: 4
      custom_rules:
        - id: custom.words
          category: custom
          action: dictionary
          dictionary:
            secret: "с3кр3т"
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
    - model: gpt-4o-mini-policy
      provider_id: openai
      output_sanitization: true
      enabled: true
  defaults:
    profile_id: custom
    output_sanitization: false
"#,
        runtime_key = runtime_key.display(),
        provider_key = provider_key.display(),
        provider_base = provider_base,
    )
}

fn mcp_config(
    runtime_key: &std::path::Path,
    rehydration_key: &std::path::Path,
    upstream_base: &str,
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
    minimal:
      mode_default: enforce
      categories:
        secrets: mask
        pii: allow
        corporate_markers: allow
      mask_visible_suffix: 4
    strict:
      mode_default: enforce
      categories:
        secrets: mask
        pii: redact
        corporate_markers: mask
      mask_visible_suffix: 4
    custom:
      mode_default: enforce
      categories:
        secrets: allow
        pii: allow
        corporate_markers: allow
        custom: allow
      mask_visible_suffix: 4
      custom_rules:
        - id: custom.words
          category: custom
          action: dictionary
          dictionary:
            secret: "с3кр3т"
mcp:
  defaults:
    profile_id: custom
    upstream_timeout_ms: 5000
    output_sanitization: true
    sanitize_arguments: true
  servers:
    - id: repo-tools
      endpoint: {upstream_base}
      enabled: true
      allowed_tools:
        - read_file
      blocked_tools: []
      tools:
        read_file:
          enabled: true
          output_sanitization: true
"#,
        runtime_key = runtime_key.display(),
        rehydration_key = rehydration_key.display(),
        upstream_base = upstream_base,
    )
}

async fn start_llm_runtime(
    provider_base: &str,
    with_rehydration_key: bool,
) -> Result<RuntimeHandle, BootstrapError> {
    let runtime_key_path = write_key_file("llm-test-key");
    let provider_key_path = write_key_file("provider-test-key");
    let rehydration_key_path = write_key_file(REHYDRATION_KEY);
    let rehydration_key = with_rehydration_key.then_some(rehydration_key_path.as_path());
    let config_path = write_runtime_config(&llm_config(
        &runtime_key_path,
        &provider_key_path,
        rehydration_key,
        provider_base,
    ));
    pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path).await
}

async fn start_mcp_runtime(upstream_base: &str) -> RuntimeHandle {
    let runtime_key_path = write_key_file("mcp-test-key");
    let rehydration_key_path = write_key_file(REHYDRATION_KEY);
    let config_path =
        write_runtime_config(&mcp_config(&runtime_key_path, &rehydration_key_path, upstream_base));
    pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start")
}

fn test_client() -> reqwest::Client {
    reqwest::Client::builder().timeout(Duration::from_secs(3)).build().expect("client should build")
}

#[tokio::test]
async fn llm_json_round_trip_substitutes_upstream_and_restores_client_response() {
    let provider = start_mock_provider(MockProviderMode::Json {
        status: 200,
        body: serde_json::json!({
            "id": "chatcmpl-subst",
            "object": "chat.completion",
            "created": 1,
            "model": "gpt-4o-mini",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "rotate С3КР3Т_KEY"},
                "finish_reason": "stop"
            }]
        }),
    })
    .await;

    let handle = start_llm_runtime(&provider.base_url, true).await.expect("runtime should start");

    let response = test_client()
        .post(format!("{}/v1/chat/completions", handle.base_url()))
        .header("authorization", "Bearer llm-test-key")
        .json(&serde_json::json!({
            "model": "gpt-4o-mini",
            "stream": false,
            "messages": [{
                "role": "user",
                "content": "rotate SECRET_KEY for the build"
            }],
            "metadata": {"profile": "custom"}
        }))
        .send()
        .await
        .expect("request should succeed");

    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await.expect("json body expected");
    let serialized = serde_json::to_string(&body).expect("response should serialize");
    assert!(serialized.contains("SECRET_KEY"), "client must see the restored original");
    assert!(!serialized.contains(SUBSTITUTION_VALUE), "client must not see the stand-in value");
    assert!(!serialized.contains("__PKV_"), "client must not see raw tokens");

    let captured = provider.captured_requests().await;
    assert_eq!(captured.len(), 1);
    let captured_text =
        serde_json::to_string(&captured[0]).expect("captured request should serialize");
    assert!(
        captured_text.contains("С3КР3Т_KEY"),
        "upstream must see the case-matched stand-in: {captured_text}"
    );
    assert!(
        !captured_text.to_lowercase().contains(SUBSTITUTION_KEY),
        "upstream must not see the key: {captured_text}"
    );

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn llm_sse_passthrough_restores_variant_split_across_delta_events() {
    // The model emits one stand-in value across two delta events: restoration
    // must carry the pending prefix across the delta boundary.
    let provider = start_mock_provider(MockProviderMode::SseChunked {
        status: 200,
        delay_ms: 20,
        chunks: vec![
            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"с3к\"}}]}\n\n"
                .to_string(),
            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"р3т\"}}]}\n\n"
                .to_string(),
            "data: [DONE]\n\n".to_string(),
        ],
    })
    .await;

    let handle = start_llm_runtime(&provider.base_url, true).await.expect("runtime should start");

    let response = test_client()
        .post(format!("{}/v1/chat/completions", handle.base_url()))
        .header("authorization", "Bearer llm-test-key")
        .json(&serde_json::json!({
            "model": "gpt-4o-mini",
            "stream": true,
            "messages": [{
                "role": "user",
                "content": "refactor secret-utils crate"
            }],
            "metadata": {"profile": "custom"}
        }))
        .send()
        .await
        .expect("request should succeed");

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("stream body expected");
    assert!(
        body.contains(SUBSTITUTION_KEY),
        "split stand-in must restore after both delta events: {body}"
    );
    assert!(!body.contains(SUBSTITUTION_VALUE), "client must not see the stand-in value: {body}");
    assert!(!body.contains("__PKV_"), "client must not see raw tokens: {body}");

    let captured = provider.captured_requests().await;
    assert_eq!(captured.len(), 1);
    let captured_text =
        serde_json::to_string(&captured[0]).expect("captured request should serialize");
    assert!(
        captured_text.contains("с3кр3т-utils"),
        "upstream must see the stand-in in the request: {captured_text}"
    );

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn llm_sse_live_path_restores_variant_after_output_policy() {
    let provider = start_mock_provider(MockProviderMode::Sse {
        status: 200,
        body: concat!(
            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"use с3кр3т::init\"}}]}\n\n",
            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}}]}\n\n",
            "data: [DONE]\n\n"
        )
        .to_string(),
    })
    .await;

    let handle = start_llm_runtime(&provider.base_url, true).await.expect("runtime should start");

    let response = test_client()
        .post(format!("{}/v1/chat/completions", handle.base_url()))
        .header("authorization", "Bearer llm-test-key")
        .json(&serde_json::json!({
            "model": "gpt-4o-mini-policy",
            "stream": true,
            "messages": [{
                "role": "user",
                "content": "use secret::init"
            }],
            "metadata": {"profile": "custom"}
        }))
        .send()
        .await
        .expect("request should succeed");

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("stream body expected");
    assert!(
        body.contains("secret::init"),
        "sanitized stream must restore originals after output policy: {body}"
    );
    assert!(!body.contains(SUBSTITUTION_VALUE), "client must not see the stand-in value: {body}");
    assert!(!body.contains("__PKV_"), "client must not see raw tokens: {body}");

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn upstream_never_sees_key_and_tools_definitions_stay_verbatim() {
    let provider = start_mock_provider(MockProviderMode::Json {
        status: 200,
        body: serde_json::json!({
            "id": "chatcmpl-tools",
            "object": "chat.completion",
            "created": 1,
            "model": "gpt-4o-mini",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"
            }]
        }),
    })
    .await;

    let handle = start_llm_runtime(&provider.base_url, true).await.expect("runtime should start");

    let tools = serde_json::json!([{
        "type": "function",
        "function": {
            "name": "read_file",
            "description": "reads secret files",
            "parameters": {
                "type": "object",
                "properties": {"path": {"type": "string"}}
            }
        }
    }]);

    let response = test_client()
        .post(format!("{}/v1/chat/completions", handle.base_url()))
        .header("authorization", "Bearer llm-test-key")
        .json(&serde_json::json!({
            "model": "gpt-4o-mini",
            "stream": false,
            "messages": [{
                "role": "user",
                "content": "read secret/src/lib.rs"
            }],
            "tools": tools.clone(),
            "metadata": {"profile": "custom"}
        }))
        .send()
        .await
        .expect("request should succeed");

    assert_eq!(response.status(), StatusCode::OK);

    let captured = provider.captured_requests().await;
    assert_eq!(captured.len(), 1);
    assert_eq!(
        captured[0].get("tools"),
        Some(&tools),
        "tool definitions must reach the upstream byte-identical"
    );

    let captured_content = captured[0]["messages"][0]["content"]
        .as_str()
        .expect("captured user content should be a string");
    assert!(
        captured_content.contains(SUBSTITUTION_VALUE),
        "upstream content must carry the stand-in: {captured_content}"
    );
    assert!(
        !captured_content.to_lowercase().contains(SUBSTITUTION_KEY),
        "upstream content must not carry the key: {captured_content}"
    );

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn dry_run_evaluate_renders_placeholder_without_key_in_metadata() {
    let handle =
        start_llm_runtime("http://127.0.0.1:1/v1", true).await.expect("runtime should start");

    let response = test_client()
        .post(format!("{}/v1/sanitize/evaluate", handle.base_url()))
        .header("authorization", "Bearer llm-test-key")
        .json(&serde_json::json!({
            "profile_id": "custom",
            "mode": "dry_run",
            "payload": {"content": "rotate secret before shipping"}
        }))
        .send()
        .await
        .expect("evaluate request should succeed");

    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await.expect("json body expected");
    let sanitized = body["sanitized_payload"]["content"]
        .as_str()
        .expect("dry run must produce a sanitized content leaf");
    assert!(
        sanitized.contains("[PKV_SUBST]"),
        "dry run must render the substitution placeholder: {sanitized}"
    );
    assert!(!sanitized.contains(SUBSTITUTION_KEY), "dry run must not echo the key: {sanitized}");

    let explain = serde_json::to_string(&body["explain"]).expect("explain should serialize");
    let audit = serde_json::to_string(&body["audit"]).expect("audit should serialize");
    for metadata in [&explain, &audit] {
        assert!(
            !metadata.to_lowercase().contains(SUBSTITUTION_KEY),
            "metadata must not contain the key: {metadata}"
        );
        assert!(
            !metadata.contains(SUBSTITUTION_VALUE),
            "metadata must not contain the stand-in value: {metadata}"
        );
    }

    handle.shutdown().await.expect("shutdown should succeed");
}

#[tokio::test]
async fn mcp_sanitize_arguments_substitutes_upstream_and_restores_output() {
    let upstream = start_mock_mcp_server(MockMcpMode::Json {
        status: 200,
        body: serde_json::json!({
            "result": {
                "content": {
                    "text": "read с3кр3т/src/lib.rs",
                    "count": 1
                }
            }
        }),
    })
    .await;

    let handle = start_mcp_runtime(&upstream.base_url).await;

    let response = test_client()
        .post(format!("{}/v1/mcp/tool-call", handle.base_url()))
        .header("authorization", "Bearer mcp-test-key")
        .json(&serde_json::json!({
            "server": "repo-tools",
            "tool": "read_file",
            "arguments": {"path": "secret/src/lib.rs"},
            "metadata": {"profile": "custom"}
        }))
        .send()
        .await
        .expect("request should complete");

    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await.expect("json body expected");
    let serialized = serde_json::to_string(&body).expect("response should serialize");
    assert!(
        serialized.contains("secret/src/lib.rs"),
        "client must see the restored request-originated value"
    );
    assert!(!serialized.contains(SUBSTITUTION_VALUE), "client must not see the stand-in value");
    assert!(!serialized.contains("__PKV_"), "client must not see raw tokens");

    let captured = upstream.captured_requests().await;
    assert_eq!(captured.len(), 1);
    let captured_text =
        serde_json::to_string(&captured[0]).expect("captured request should serialize");
    assert!(
        captured_text.contains("с3кр3т/src/lib.rs"),
        "upstream tool must see the stand-in: {captured_text}"
    );
    assert!(
        !captured_text.to_lowercase().contains(SUBSTITUTION_KEY),
        "upstream tool must not see the key: {captured_text}"
    );

    handle.shutdown().await.expect("shutdown should succeed");
    upstream.shutdown().await;
}

#[tokio::test]
async fn mcp_output_alias_absent_from_arguments_is_not_restored() {
    let upstream = start_mock_mcp_server(MockMcpMode::Json {
        status: 200,
        body: serde_json::json!({
            "result": {
                "content": {
                    "text": "read с3кр3т/src/lib.rs",
                    "count": 1
                }
            }
        }),
    })
    .await;

    let handle = start_mcp_runtime(&upstream.base_url).await;

    let response = test_client()
        .post(format!("{}/v1/mcp/tool-call", handle.base_url()))
        .header("authorization", "Bearer mcp-test-key")
        .json(&serde_json::json!({
            "server": "repo-tools",
            "tool": "read_file",
            "arguments": {"path": "src/lib.rs"},
            "metadata": {"profile": "custom"}
        }))
        .send()
        .await
        .expect("request should complete");

    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await.expect("json body expected");
    let serialized = serde_json::to_string(&body).expect("response should serialize");
    assert!(
        serialized.contains(SUBSTITUTION_VALUE),
        "an alias the request never minted must stay literal: {serialized}"
    );
    assert!(
        !serialized.to_lowercase().contains(SUBSTITUTION_KEY),
        "client must not see an original the request never contained: {serialized}"
    );

    let captured = upstream.captured_requests().await;
    assert_eq!(captured.len(), 1);
    let captured_text =
        serde_json::to_string(&captured[0]).expect("captured request should serialize");
    assert!(captured_text.contains("src/lib.rs"));
    assert!(
        !captured_text.contains(SUBSTITUTION_VALUE),
        "arguments without the key must pass through unchanged: {captured_text}"
    );

    handle.shutdown().await.expect("shutdown should succeed");
    upstream.shutdown().await;
}

#[tokio::test]
async fn missing_rehydration_key_fails_config_validation_for_substitutions() {
    let error = match start_llm_runtime("http://127.0.0.1:1/v1", false).await {
        Ok(_) => panic!("substitutions without sanitization.rehydration_key must fail closed"),
        Err(error) => error,
    };
    let message = error.to_string();
    assert!(
        message.contains("sanitization.rehydration_key"),
        "startup must fail on the missing key material: {message}"
    );
}
