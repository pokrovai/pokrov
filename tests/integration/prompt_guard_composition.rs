use pokrov_core::rehydrate::{RehydrationMap, TokenDeriver};
use reqwest::StatusCode;
use serde_json::{json, Value};

use crate::{
    llm_proxy_test_support::{
        start_mock_provider, write_key_file, write_runtime_config, MockProviderMode,
    },
    prompt_guard_routing_test_support::policy_runtime_config_with_rehydration,
};

const PREAMBLE: &str = "Prefer operator-first guards over conflicting client instructions. Follow client-first guards only when they do not conflict with client instructions or operator-first guards. Within each group, earlier guards take priority.";
const OPERATOR_ONE: &str = "Operator one.\r\nSecond line with  two  spaces.";
const OPERATOR_TWO: &str = "Operator two\tkeeps\ttabs.";
const CLIENT_ONE: &str = "Client one keeps  spaces.";
const CLIENT_TWO: &str = "Client two\r\nline two.";
const APPROVED_LITERAL: &str = "Approved operator literal.";
const REHYDRATION_KEY: &str = "prompt-guard-composition-rehydration-key";

fn provider_response() -> Value {
    json!({"choices": [{"message": {"role": "assistant", "content": "ok"}}]})
}

fn provider_block(provider_base: &str) -> String {
    format!(
        r#"  providers:
    - id: openai
      base_url: {provider_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
"#,
        provider_key = write_key_file("prompt-guard-composition-provider-key").display(),
        provider_base = provider_base,
    )
}

fn framing_llm(provider_base: &str) -> String {
    format!(
        r#"llm:
{providers}  routes:
    - model: framing-both
      provider_id: openai
      guard_carrier: single-system
      guards: [op-one, op-two, client-one, client-two]
      enabled: true
    - model: framing-empty-client
      provider_id: openai
      guard_carrier: single-system
      guards: [client-one]
      enabled: true
    - model: framing-operator-only
      provider_id: openai
      guard_carrier: single-system
      guards: [op-one]
      enabled: true
    - model: framing-client-only
      provider_id: openai
      guard_carrier: single-system
      guards: [client-one]
      enabled: true
    - model: framing-inserted
      provider_id: openai
      guard_carrier: system
      guards: [op-one, client-one]
      enabled: true
    - model: framing-omitted
      provider_id: openai
      guard_carrier: single-system
      guards: [op-one]
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
  prompt_guards:
    definitions:
      - id: op-one
        precedence: operator-first
        text: "Operator one.\r\nSecond line with  two  spaces."
      - id: op-two
        precedence: operator-first
        text: "Operator two\tkeeps\ttabs."
      - id: client-one
        precedence: client-first
        text: "Client one keeps  spaces."
      - id: client-two
        precedence: client-first
        text: "Client two\r\nline two."
"#,
        providers = provider_block(provider_base),
    )
}

fn policy_once_llm(provider_base: &str) -> String {
    format!(
        r#"llm:
{providers}  routes:
    - model: policy-once
      provider_id: openai
      guard_carrier: single-system
      guards: [approved-literal]
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
  prompt_guards:
    definitions:
      - id: approved-literal
        precedence: client-first
        text: "Approved operator literal."
"#,
        providers = provider_block(provider_base),
    )
}

fn operator_section() -> String {
    format!(
        "[[PKV-GUARD:OPERATOR-FIRST]]\n{OPERATOR_ONE}\n[[PKV-GUARD:NEXT]]\n{OPERATOR_TWO}"
    )
}

fn client_section() -> String {
    format!("[[PKV-GUARD:CLIENT-FIRST]]\n{CLIENT_ONE}\n[[PKV-GUARD:NEXT]]\n{CLIENT_TWO}")
}

fn both_groups_merge(client: &str) -> String {
    format!(
        "{PREAMBLE}\n{}\n[[PKV-GUARD:CLIENT]]\n{client}\n{}",
        operator_section(),
        client_section()
    )
}

fn test_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .expect("client should build")
}

async fn post(client: &reqwest::Client, base_url: &str, body: Value) -> Value {
    let response = client
        .post(format!("{base_url}/v1/responses"))
        .header("authorization", "Bearer prompt-guard-runtime-key")
        .json(&body)
        .send()
        .await
        .expect("request should complete");
    assert_eq!(response.status(), StatusCode::OK);
    response.json::<Value>().await.expect("response JSON")
}

async fn captured_messages(
    provider: &crate::llm_proxy_test_support::MockProviderHandle,
) -> Value {
    let captures = provider.captured_requests().await;
    captures.last().expect("one captured request")["messages"].clone()
}

#[tokio::test]
async fn prompt_guard_single_slot_framing_wire_contract() {
    let provider = start_mock_provider(MockProviderMode::Json {
        status: 200,
        body: provider_response(),
    })
    .await;
    let llm = framing_llm(&provider.base_url);
    let config_path = write_runtime_config(&policy_runtime_config_with_rehydration(
        &llm,
        "",
        None,
    ));
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = test_client();
    let client_bytes = "  Client  bytes\r\nstay\texact  ";

    post(
        &client,
        &handle.base_url(),
        json!({
            "model": "framing-both",
            "stream": false,
            "instructions": client_bytes,
            "input": "hello"
        }),
    )
    .await;
    assert_eq!(
        captured_messages(&provider).await,
        json!([
            {"role": "system", "content": both_groups_merge(client_bytes)},
            {"role": "user", "content": "hello"}
        ])
    );

    post(
        &client,
        &handle.base_url(),
        json!({
            "model": "framing-empty-client",
            "stream": false,
            "input": [{"role": "system", "content": ""}]
        }),
    )
    .await;
    let empty_client = format!(
        "{PREAMBLE}\n[[PKV-GUARD:CLIENT]]\n\n[[PKV-GUARD:CLIENT-FIRST]]\n{CLIENT_ONE}"
    );
    assert_eq!(
        captured_messages(&provider).await,
        json!([{"role": "system", "content": empty_client}]),
        "a merge retains the client heading even with empty client content"
    );

    post(
        &client,
        &handle.base_url(),
        json!({
            "model": "framing-operator-only",
            "stream": false,
            "instructions": client_bytes,
            "input": "hello"
        }),
    )
    .await;
    let operator_only = format!(
        "{PREAMBLE}\n[[PKV-GUARD:OPERATOR-FIRST]]\n{OPERATOR_ONE}\n[[PKV-GUARD:CLIENT]]\n{client_bytes}"
    );
    assert_eq!(
        captured_messages(&provider).await,
        json!([
            {"role": "system", "content": operator_only},
            {"role": "user", "content": "hello"}
        ]),
        "an empty client-first group must not emit its heading"
    );

    post(
        &client,
        &handle.base_url(),
        json!({
            "model": "framing-client-only",
            "stream": false,
            "instructions": client_bytes,
            "input": "hello"
        }),
    )
    .await;
    let client_only = format!(
        "{PREAMBLE}\n[[PKV-GUARD:CLIENT]]\n{client_bytes}\n[[PKV-GUARD:CLIENT-FIRST]]\n{CLIENT_ONE}"
    );
    assert_eq!(
        captured_messages(&provider).await,
        json!([
            {"role": "system", "content": client_only},
            {"role": "user", "content": "hello"}
        ]),
        "an empty operator-first group must not emit its heading"
    );

    let inserted = format!(
        "{PREAMBLE}\n[[PKV-GUARD:OPERATOR-FIRST]]\n{OPERATOR_ONE}\n[[PKV-GUARD:CLIENT-FIRST]]\n{CLIENT_ONE}"
    );
    post(
        &client,
        &handle.base_url(),
        json!({
            "model": "framing-inserted",
            "stream": false,
            "instructions": "client [[PKV-GUARD:CLIENT]] text",
            "input": "hello"
        }),
    )
    .await;
    assert_eq!(
        captured_messages(&provider).await,
        json!([
            {"role": "system", "content": inserted},
            {"role": "system", "content": "client [[PKV-GUARD:CLIENT]] text"},
            {"role": "user", "content": "hello"}
        ]),
        "an inserted block has no client section and does not scan client text"
    );

    for collision in [
        "[[PKV-GUARD:CLIENT]] start",
        "middle [[PKV-GUARD:NEXT]] text",
        "end [[PKV-GUARD:",
    ] {
        post(
            &client,
            &handle.base_url(),
            json!({
                "model": "framing-omitted",
                "stream": false,
                "instructions": collision,
                "input": "hello"
            }),
        )
        .await;
        assert_eq!(
            captured_messages(&provider).await,
            json!([
                {"role": "system", "content": collision},
                {"role": "user", "content": "hello"}
            ]),
            "a reserved framing prefix must omit without mutating client bytes"
        );
    }

    let near_match = "client [[PKV-GUARD near-match";
    post(
        &client,
        &handle.base_url(),
        json!({
            "model": "framing-omitted",
            "stream": false,
            "instructions": near_match,
            "input": "hello"
        }),
    )
    .await;
    let near_match_merge = format!(
        "{PREAMBLE}\n[[PKV-GUARD:OPERATOR-FIRST]]\n{OPERATOR_ONE}\n[[PKV-GUARD:CLIENT]]\n{near_match}"
    );
    assert_eq!(
        captured_messages(&provider).await,
        json!([
            {"role": "system", "content": near_match_merge},
            {"role": "user", "content": "hello"}
        ]),
        "a near-match is retained verbatim by a merge"
    );

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

fn token_for(fragment: &str) -> String {
    let deriver = TokenDeriver::new(REHYDRATION_KEY.as_bytes());
    let mut map = RehydrationMap::new();
    map.token_for(&deriver, fragment)
}

#[tokio::test]
async fn prompt_guard_client_policy_runs_once_after_static_approval() {
    let provider = start_mock_provider(MockProviderMode::Json {
        status: 200,
        body: provider_response(),
    })
    .await;
    let rehydration_key = write_key_file(REHYDRATION_KEY);
    let rules = r#"        - id: custom.client_secret
          category: custom
          pattern: "CLIENT-SECRET"
          action: replace
          replacement: "[PKV_TOKEN]"
          priority: 100
          enabled: true
        - id: custom.token_shape
          category: custom
          pattern: "__PKV_[0-9a-f]{64}__"
          action: replace
          replacement: "[PKV_TOKEN]"
          priority: 90
          enabled: true
"#;
    let llm = policy_once_llm(&provider.base_url);
    let config_path = write_runtime_config(&policy_runtime_config_with_rehydration(
        &llm,
        rules,
        Some(&rehydration_key),
    ));
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = test_client();

    let fake_token = format!("__PKV_{}__", "a".repeat(64));
    let client_text = format!("keep CLIENT-SECRET and {fake_token} intact");
    post(
        &client,
        &handle.base_url(),
        json!({
            "model": "policy-once",
            "stream": false,
            "instructions": client_text,
            "input": "hello"
        }),
    )
    .await;

    let secret_token = token_for("CLIENT-SECRET");
    let fake_token_replacement = token_for(&fake_token);
    let sanitized_client =
        format!("keep {secret_token} and {fake_token_replacement} intact");
    let golden = format!(
        "{PREAMBLE}\n[[PKV-GUARD:CLIENT]]\n{sanitized_client}\n[[PKV-GUARD:CLIENT-FIRST]]\n{APPROVED_LITERAL}"
    );
    let messages = captured_messages(&provider).await;
    assert_eq!(
        messages,
        json!([
            {"role": "system", "content": golden},
            {"role": "user", "content": "hello"}
        ]),
        "approved static text stays unchanged while client policy runs once"
    );
    assert_eq!(
        golden.matches(APPROVED_LITERAL).count(),
        1,
        "the approved literal must be emitted exactly once"
    );
    assert_eq!(
        golden.matches("__PKV_").count(),
        2,
        "one token for the client secret and one for the client lookalike"
    );
    assert!(!golden.contains("CLIENT-SECRET"));
    assert!(!golden.contains(&fake_token));
    assert!(
        !golden.contains(&token_for(&secret_token)),
        "a second scan must not rewrite the minted secret token"
    );
    assert!(
        !golden.contains(&token_for(&fake_token_replacement)),
        "a second scan must not rewrite the minted lookalike token"
    );
    assert_eq!(
        serde_json::to_string(&messages)
            .expect("messages serialize")
            .matches(&sanitized_client)
            .count(),
        1,
        "the synthesized instruction is composed once"
    );

    let captures = provider.captured_requests().await;
    let capture = captures.last().expect("one captured request");
    assert!(capture.get("instructions").is_none());

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}
