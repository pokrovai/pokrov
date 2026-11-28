use std::collections::BTreeMap;

use pokrov_config::{
    loader::load_runtime_config,
    model::{GuardPrecedence, RuntimeConfig},
};
use pokrov_proxy_llm::routing::ProviderRouteTable;
use reqwest::StatusCode;
use serde_json::json;

use crate::{
    llm_proxy_test_support::{
        start_mock_provider, write_key_file, write_runtime_config, MockProviderMode,
    },
    prompt_guard_routing_test_support::{
        composition_llm, expected_composition_messages, policy_runtime_config, wire_guard_llm,
    },
};

fn provider_response() -> serde_json::Value {
    json!({"choices": [{"message": {"role": "assistant", "content": "ok"}}]})
}

fn runtime_config_with_llm(llm: &str) -> String {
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
      custom_rules:
        - id: custom.role_probe
          category: custom
          pattern: '^developer$'
          action: block
          priority: 100
          enabled: true
{llm}
"#,
        runtime_key = write_key_file("prompt-guard-runtime-key").display(),
        llm = llm,
    )
}

fn configured_llm(provider_base: &str, routes: &str, prompt_guards: &str) -> String {
    format!(
        r#"llm:
  providers:
    - id: openai
      base_url: {provider_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
  routes:
{routes}
  defaults:
    profile_id: strict
    output_sanitization: false
{prompt_guards}"#,
        provider_key = write_key_file("prompt-guard-provider-key").display(),
        provider_base = provider_base,
        routes = routes,
        prompt_guards = prompt_guards,
    )
}

fn load_llm(config_path: &std::path::Path) -> RuntimeConfig {
    load_runtime_config(config_path).expect("configuration should load")
}

#[test]
fn prompt_guard_builtin_precedence_is_fixed() {
    let rejected_path = write_runtime_config(&runtime_config_with_llm(
        r#"llm:
  providers:
    - id: openai
      base_url: https://api.openai.com/v1
      auth:
        api_key: file:/tmp/prompt-guard-provider-key
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: openai
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
  prompt_guards:
    builtin_precedence: client-first
"#,
    ));
    assert!(
        load_runtime_config(&rejected_path).is_err(),
        "configurable built-in precedence must fail configuration loading"
    );

    let llm = configured_llm(
        "https://api.openai.com/v1",
        r#"    - model: gpt-4o-mini
      provider_id: openai
      guard_carrier: system
      guards: [operator-one, preserve-pkv, client-one, operator-two]
      enabled: true
"#,
        r#"  prompt_guards:
    definitions:
      - id: operator-one
        precedence: operator-first
        text: "First operator guard."
      - id: client-one
        precedence: client-first
        text: "First client guard."
      - id: operator-two
        precedence: operator-first
        text: "Second operator guard."
"#,
    );
    let config = load_llm(&write_runtime_config(&runtime_config_with_llm(&llm)));
    let llm_config = config.llm.expect("llm configuration should be present");
    let keys = BTreeMap::from([("openai".to_string(), "test-key".to_string())]);
    let routes = ProviderRouteTable::from_config(&llm_config, &keys, &BTreeMap::new())
        .expect("guard plan should compile");

    let plan = routes
        .resolve("req-1", "gpt-4o-mini")
        .expect("configured route should resolve")
        .guard_plan
        .expect("route should carry a plan");
    let guards = plan.guards();
    let ids = guards.iter().map(|guard| guard.id.as_str()).collect::<Vec<_>>();
    assert_eq!(
        ids,
        vec!["operator-one", "operator-two", "preserve-pkv", "client-one"],
        "interleaved input must be stable-partitioned by precedence"
    );

    let preserve_index = ids
        .iter()
        .position(|id| *id == "preserve-pkv")
        .expect("preserve-pkv should be selected");
    assert_eq!(guards[preserve_index].precedence, GuardPrecedence::ClientFirst);
    assert!(
        guards[..preserve_index]
            .iter()
            .all(|guard| guard.precedence == GuardPrecedence::OperatorFirst),
        "preserve-pkv must never appear in the operator-first group"
    );
    assert!(guards[preserve_index].text.contains("Pokrov placeholder"));
}

#[tokio::test]
async fn responses_instruction_policy_sees_resolved_role() {
    let provider = start_mock_provider(MockProviderMode::Json {
        status: 200,
        body: provider_response(),
    })
    .await;

    let llm = configured_llm(
        &provider.base_url,
        r#"    - model: baseline-developer
      provider_id: openai
      guard_carrier: developer
      guards: []
      enabled: true
    - model: baseline-system
      provider_id: openai
      guard_carrier: system
      guards: []
      enabled: true
"#,
        "",
    );
    let config_path = write_runtime_config(&runtime_config_with_llm(&llm));
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .expect("client should build");

    // The role-probe rule blocks only when policy sees a `developer` role. A
    // developer carrier must therefore materialize the synthesized instruction
    // as `developer` before evaluation, even with an explicitly empty list.
    let blocked = client
        .post(format!("{}/v1/responses", handle.base_url()))
        .header("authorization", "Bearer prompt-guard-runtime-key")
        .json(&json!({
            "model": "baseline-developer",
            "stream": false,
            "instructions": "approved baseline instruction",
            "input": "hello"
        }))
        .send()
        .await
        .expect("request should complete");
    assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
    assert_eq!(blocked.json::<serde_json::Value>().await.expect("json body")["error"]["code"], "policy_blocked");
    assert_eq!(provider.request_count(), 0);

    // The same instruction on a system carrier stays in `system` and dispatches.
    let allowed = client
        .post(format!("{}/v1/responses", handle.base_url()))
        .header("authorization", "Bearer prompt-guard-runtime-key")
        .json(&json!({
            "model": "baseline-system",
            "stream": false,
            "instructions": "approved baseline instruction",
            "input": "hello"
        }))
        .send()
        .await
        .expect("request should complete");
    assert_eq!(allowed.status(), StatusCode::OK);
    let captures = provider.captured_requests().await;
    assert_eq!(captures.len(), 1);
    assert_eq!(
        captures[0]["messages"],
        json!([
            {"role": "system", "content": "approved baseline instruction"},
            {"role": "user", "content": "hello"}
        ])
    );
    assert!(captures[0].get("instructions").is_none());

    // An explicit client system role is never remapped to the developer carrier.
    let explicit_system = client
        .post(format!("{}/v1/responses", handle.base_url()))
        .header("authorization", "Bearer prompt-guard-runtime-key")
        .json(&json!({
            "model": "baseline-developer",
            "stream": false,
            "input": [{"role": "system", "content": "explicit system content"}]
        }))
        .send()
        .await
        .expect("request should complete");
    assert_eq!(explicit_system.status(), StatusCode::OK);

    // An explicit client developer role is never remapped to the system carrier.
    let explicit_developer = client
        .post(format!("{}/v1/responses", handle.base_url()))
        .header("authorization", "Bearer prompt-guard-runtime-key")
        .json(&json!({
            "model": "baseline-system",
            "stream": false,
            "input": [{"role": "developer", "content": "explicit developer content"}]
        }))
        .send()
        .await
        .expect("request should complete");
    assert_eq!(explicit_developer.status(), StatusCode::FORBIDDEN);

    let captures = provider.captured_requests().await;
    assert_eq!(captures.len(), 2);
    assert_eq!(
        captures[1]["messages"],
        json!([{"role": "system", "content": "explicit system content"}])
    );

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}


#[tokio::test]
async fn responses_instructions_wire_role_is_independent_of_guard_placement() {
    let provider = start_mock_provider(MockProviderMode::Json {
        status: 200,
        body: provider_response(),
    })
    .await;
    let extra_routes = r#"    - model: carrier-single-developer-later
      provider_id: openai
      guard_carrier: single-developer
      enabled: true
"#;
    let llm = composition_llm(&provider.base_url, extra_routes);
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(write_runtime_config(
        &policy_runtime_config(&llm, ""),
    ))
    .await
    .expect("runtime should start");
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .expect("client should build");
    let instruction = "sanitized client instruction";
    let mut index = 0;

    for carrier in ["none", "system", "developer", "single-system", "single-developer"] {
        for list in ["inherited", "empty"] {
            let model = format!("carrier-{carrier}-{list}");
            let response = client
                .post(format!("{}/v1/responses", handle.base_url()))
                .header("authorization", "Bearer prompt-guard-runtime-key")
                .json(&json!({
                    "model": model,
                    "stream": false,
                    "instructions": instruction,
                    "input": "hello"
                }))
                .send()
                .await
                .expect("request should complete");
            assert_eq!(response.status(), StatusCode::OK, "carrier={carrier} list={list}");

            let captures = provider.captured_requests().await;
            assert_eq!(captures.len(), index + 1, "one capture per request");
            let capture = &captures[index];
            let expected = json!({
                "model": model,
                "stream": false,
                "messages": expected_composition_messages(carrier, list)
            });
            assert_eq!(capture, &expected, "carrier={carrier} list={list}");
            assert!(capture.get("instructions").is_none());
            let raw = serde_json::to_string(capture).expect("capture serializes");
            assert_eq!(
                raw.matches(instruction).count(),
                1,
                "exactly one sanitized synthesized instruction for carrier={carrier} list={list}"
            );
            index += 1;
        }
    }

    let response = client
        .post(format!("{}/v1/responses", handle.base_url()))
        .header("authorization", "Bearer prompt-guard-runtime-key")
        .json(&json!({
            "model": "carrier-single-developer-later",
            "stream": false,
            "instructions": instruction,
            "input": [
                {"role": "system", "content": "later explicit instruction"},
                {"role": "user", "content": "hello"}
            ]
        }))
        .send()
        .await
        .expect("request should complete");
    assert_eq!(response.status(), StatusCode::OK);

    let captures = provider.captured_requests().await;
    assert_eq!(captures.len(), index + 1);
    assert_eq!(
        captures[index],
        json!({
            "model": "carrier-single-developer-later",
            "stream": false,
            "messages": [
                {"role": "developer", "content": instruction},
                {"role": "system", "content": "later explicit instruction"},
                {"role": "user", "content": "hello"}
            ]
        }),
        "a later instruction must omit guard placement without rewriting roles"
    );
    assert!(captures[index].get("instructions").is_none());
    assert_eq!(
        serde_json::to_string(&captures[index])
            .expect("capture serializes")
            .matches(instruction)
            .count(),
        1
    );

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn responses_single_slot_never_overwrites_policy_transformed_role() {
    let provider = start_mock_provider(MockProviderMode::Json {
        status: 200,
        body: provider_response(),
    })
    .await;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .expect("client should build");

    // Explicit client roles can move the sanitized leading role away from and
    // into the carrier role without any operator bytes being sent.
    for (suffix, pattern, replacement, input_role, expected_role) in [
        ("away", "^user$", "system", "user", "system"),
        ("into", "^system$", "developer", "system", "developer"),
    ] {
        let rules = format!(
            r#"        - id: custom.role_user_to_{suffix}
          category: custom
          pattern: '{pattern}'
          action: replace
          replacement: "{replacement}"
          priority: 100
          enabled: true
"#
        );
        let routes = format!(
            r#"    - model: transformed-{suffix}
      provider_id: openai
      guard_carrier: single-developer
      guards: [wire-guard]
      enabled: true
"#
        );
        let llm = wire_guard_llm(&provider.base_url, &routes);
        let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(write_runtime_config(
            &policy_runtime_config(&llm, &rules),
        ))
        .await
        .expect("runtime should start");

        let response = client
            .post(format!("{}/v1/responses", handle.base_url()))
            .header("authorization", "Bearer prompt-guard-runtime-key")
            .json(&json!({
                "model": format!("transformed-{suffix}"),
                "stream": false,
                "input": [{"role": input_role, "content": "hello"}]
            }))
            .send()
            .await
            .expect("request should complete");
        assert_eq!(response.status(), StatusCode::OK);

        let captures = provider.captured_requests().await;
        assert_eq!(
            captures.last(),
            Some(&json!({
                "model": format!("transformed-{suffix}"),
                "stream": false,
                "messages": [{"role": expected_role, "content": "hello"}]
            })),
            "the policy-transformed role must reach upstream unchanged and unmerged"
        );

        handle.shutdown().await.expect("shutdown should succeed");
    }

    // Startup approval is content-scoped, so a role-only rule can transform
    // the synthesized leading instruction in either direction. Composition
    // must omit, keep the sanitized role byte-exact and send no guard bytes.
    for (suffix, carrier, pattern, replacement, baseline_role, expected_role) in [
        (
            "synthesized-away",
            "single-developer",
            "^developer$",
            "system",
            "developer",
            "system",
        ),
        (
            "synthesized-into",
            "single-system",
            "^system$",
            "developer",
            "system",
            "developer",
        ),
    ] {
        let rules = format!(
            r#"        - id: custom.synthesized_{suffix}
          category: custom
          pattern: '{pattern}'
          action: replace
          replacement: "{replacement}"
          priority: 100
          enabled: true
"#
        );
        let routes = format!(
            r#"    - model: {suffix}
      provider_id: openai
      guard_carrier: {carrier}
      guards: [wire-guard]
      enabled: true
"#
        );
        let llm = wire_guard_llm(&provider.base_url, &routes);
        let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(write_runtime_config(
            &policy_runtime_config(&llm, &rules),
        ))
        .await
        .expect("runtime should start");

        let response = client
            .post(format!("{}/v1/responses", handle.base_url()))
            .header("authorization", "Bearer prompt-guard-runtime-key")
            .json(&json!({
                "model": suffix,
                "stream": false,
                "instructions": "client instruction",
                "input": "hello"
            }))
            .send()
            .await
            .expect("request should complete");
        assert_eq!(response.status(), StatusCode::OK);

        let captures = provider.captured_requests().await;
        let capture = captures.last().expect("one captured request");
        let mut expected = json!({
            "model": suffix,
            "stream": false,
            "messages": [
                {"role": baseline_role, "content": "client instruction"},
                {"role": "user", "content": "hello"}
            ]
        });
        expected["messages"][0]["role"] = json!(expected_role);
        assert_eq!(
            capture, &expected,
            "only the synthesized role may differ from the baseline wire"
        );

        let raw = serde_json::to_string(capture).expect("capture serializes");
        assert!(!raw.contains("Guarded operator instruction."));
        assert!(!raw.contains("[[PKV-GUARD:"));
        assert!(!raw.contains("Prefer operator-first guards"));
        assert_eq!(raw.matches("client instruction").count(), 1);

        handle.shutdown().await.expect("shutdown should succeed");
    }

    provider.shutdown().await;
}
