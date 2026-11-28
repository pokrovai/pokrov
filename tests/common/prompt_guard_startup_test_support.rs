//! Fixtures for local prompt-guard startup approval tests.
//!
//! The helpers keep every case on the same runtime configuration shape so a
//! failure isolates the policy material rather than unrelated startup inputs.

use std::time::Duration;

use pokrov_runtime::bootstrap::{self, BootstrapArgs, BootstrapError};
use reqwest::Client;

use crate::llm_proxy_test_support::{
    captured_logs, ensure_global_log_capture_installed, install_global_log_capture,
    start_mock_provider, write_key_file, write_runtime_config, MockProviderHandle,
    MockProviderMode,
};

/// One startup approval case and its expected safe diagnostics.
pub struct StartupCase {
    pub name: &'static str,
    pub strict_custom_rules: String,
    pub custom_custom_rules: String,
    pub definitions: Option<String>,
    pub route_guards: &'static str,
    pub carrier: &'static str,
    pub sentinels: Vec<&'static str>,
    pub max_hits_per_request: u32,
    pub sanitization_enabled: bool,
}

pub fn rule_yaml(id: &str, pattern: &str, action: &str) -> String {
    format!(
        "        - id: {id}\n          category: custom\n          pattern: '{pattern}'\n          action: {action}\n          priority: 100\n          enabled: true\n"
    )
}

pub fn definition_yaml(id: &str, precedence: &str, text: &str) -> String {
    format!("      - id: {id}\n        precedence: {precedence}\n        text: '{text}'\n")
}

fn custom_rules_yaml(rules: &str) -> String {
    if rules.is_empty() {
        "      custom_rules: []".to_string()
    } else {
        format!("      custom_rules:\n{rules}")
    }
}

pub fn runtime_config(case: &StartupCase, provider_base: &str) -> String {
    let strict_rules = custom_rules_yaml(&case.strict_custom_rules);
    let custom_rules = custom_rules_yaml(&case.custom_custom_rules);
    let definitions = match case.definitions.as_deref() {
        Some(definitions) => format!("    definitions:\n{definitions}"),
        None => "    definitions: []".to_string(),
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
sanitization:
  enabled: {sanitization_enabled}
  default_profile: strict
  profiles:
    minimal:
      mode_default: enforce
      categories:
        secrets: block
        pii: redact
        corporate_markers: mask
    strict:
      mode_default: enforce
      categories:
        secrets: block
        pii: redact
        corporate_markers: mask
      max_hits_per_request: {max_hits}
{strict_rules}
    custom:
      mode_default: enforce
      categories:
        secrets: block
        pii: redact
        corporate_markers: mask
{custom_rules}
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
      guard_carrier: {carrier}
      guards: {route_guards}
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
  prompt_guards:
{definitions}
"#,
        runtime_key = write_key_file("startup-guard-runtime-key").display(),
        provider_key = write_key_file("startup-guard-provider-key").display(),
        sanitization_enabled = case.sanitization_enabled,
        max_hits = case.max_hits_per_request,
        strict_rules = strict_rules,
        custom_rules = custom_rules,
        provider_base = provider_base,
        carrier = case.carrier,
        route_guards = case.route_guards,
        definitions = definitions,
    )
}

pub fn enable_strict_ner(mut config: String, timeout_ms: u32) -> String {
    config = config.replace(
        "      max_hits_per_request: 4096\n",
        "      max_hits_per_request: 4096\n      ner_enabled: true\n",
    );
    config.push_str(&format!(
        r#"
ner:
  enabled: true
  timeout_ms: {timeout_ms}
  models:
    - language: en
      model_path: ./models/bert-base-NER/model.onnx
      tokenizer_path: ./models/bert-base-NER/tokenizer.json
  profiles:
    strict:
      fail_mode: fail_open
      entity_types: [person, organization]
"#
    ));
    config
}

pub async fn start_provider() -> MockProviderHandle {
    start_mock_provider(MockProviderMode::Json {
        status: 200,
        body: serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": "ok"}}]
        }),
    })
    .await
}

pub fn test_client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .expect("client should build")
}

pub fn failure_cases() -> Vec<StartupCase> {
    vec![
        StartupCase {
            name: "a hit that exists only in a nondefault profile",
            strict_custom_rules: String::new(),
            custom_custom_rules: rule_yaml(
                "custom.nondefault_profile_hit",
                "PROFILE-HIT-SENTINEL",
                "block",
            ),
            definitions: Some(definition_yaml(
                "guard-a",
                "operator-first",
                "PROFILE-HIT-SENTINEL",
            )),
            route_guards: "[]",
            carrier: "none",
            sentinels: vec!["PROFILE-HIT-SENTINEL"],
            max_hits_per_request: 4096,
            sanitization_enabled: true,
        },
        StartupCase {
            name: "a constituent literal",
            strict_custom_rules: rule_yaml(
                "custom.constituent_literal",
                "CONSTITUENT-SENTINEL",
                "block",
            ),
            custom_custom_rules: String::new(),
            definitions: Some(definition_yaml(
                "guard-a",
                "operator-first",
                "CONSTITUENT-SENTINEL",
            )),
            route_guards: "[]",
            carrier: "none",
            sentinels: vec!["CONSTITUENT-SENTINEL"],
            max_hits_per_request: 4096,
            sanitization_enabled: true,
        },
        StartupCase {
            name: "an assembled-only match across framing and literal",
            strict_custom_rules: rule_yaml(
                "custom.assembled_match",
                r"priority\.\n\[\[PKV-GUARD:OPERATOR-FIRST\]\]\nASSEMBLED-BODY-SENTINEL",
                "block",
            ),
            custom_custom_rules: String::new(),
            definitions: Some(definition_yaml(
                "assembled-guard",
                "operator-first",
                "ASSEMBLED-BODY-SENTINEL",
            )),
            route_guards: "[assembled-guard]",
            carrier: "system",
            sentinels: vec!["ASSEMBLED-BODY-SENTINEL"],
            max_hits_per_request: 4096,
            sanitization_enabled: true,
        },
        StartupCase {
            name: "a selected built-in literal",
            strict_custom_rules: rule_yaml(
                "custom.builtin_probe",
                "Pokrov placeholder",
                "block",
            ),
            custom_custom_rules: String::new(),
            definitions: None,
            route_guards: "[preserve-pkv]",
            carrier: "system",
            sentinels: vec!["Pokrov placeholder"],
            max_hits_per_request: 4096,
            sanitization_enabled: true,
        },
        StartupCase {
            name: "fixed trusted framing",
            strict_custom_rules: rule_yaml(
                "custom.framing_probe",
                "Prefer operator-first guards",
                "block",
            ),
            custom_custom_rules: String::new(),
            definitions: Some(definition_yaml("guard-a", "operator-first", "clean guard body")),
            route_guards: "[guard-a]",
            carrier: "system",
            sentinels: vec!["Prefer operator-first guards"],
            max_hits_per_request: 4096,
            sanitization_enabled: true,
        },
        StartupCase {
            name: "an allow hit",
            strict_custom_rules: rule_yaml(
                "custom.allow_probe",
                "ALLOW-HIT-SENTINEL",
                "allow",
            ),
            custom_custom_rules: String::new(),
            definitions: Some(definition_yaml("guard-a", "operator-first", "ALLOW-HIT-SENTINEL")),
            route_guards: "[]",
            carrier: "none",
            sentinels: vec!["ALLOW-HIT-SENTINEL"],
            max_hits_per_request: 4096,
            sanitization_enabled: true,
        },
        StartupCase {
            name: "a block hit",
            strict_custom_rules: rule_yaml(
                "custom.block_probe",
                "BLOCK-HIT-SENTINEL",
                "block",
            ),
            custom_custom_rules: String::new(),
            definitions: Some(definition_yaml("guard-a", "operator-first", "BLOCK-HIT-SENTINEL")),
            route_guards: "[]",
            carrier: "none",
            sentinels: vec!["BLOCK-HIT-SENTINEL"],
            max_hits_per_request: 4096,
            sanitization_enabled: true,
        },
        StartupCase {
            name: "a transform hit",
            strict_custom_rules: rule_yaml(
                "custom.transform_probe",
                "TRANSFORM-HIT-SENTINEL",
                "redact",
            ),
            custom_custom_rules: String::new(),
            definitions: Some(definition_yaml(
                "guard-a",
                "operator-first",
                "TRANSFORM-HIT-SENTINEL",
            )),
            route_guards: "[]",
            carrier: "none",
            sentinels: vec!["TRANSFORM-HIT-SENTINEL"],
            max_hits_per_request: 4096,
            sanitization_enabled: true,
        },
        StartupCase {
            name: "a truncated scan",
            strict_custom_rules: rule_yaml("custom.truncation_probe", "guard", "allow"),
            custom_custom_rules: String::new(),
            definitions: Some(definition_yaml(
                "guard-a",
                "operator-first",
                "guard guard guard",
            )),
            route_guards: "[]",
            carrier: "none",
            sentinels: vec!["guard guard guard"],
            max_hits_per_request: 1,
            sanitization_enabled: true,
        },
        StartupCase {
            name: "required definitions without an evaluator",
            strict_custom_rules: String::new(),
            custom_custom_rules: String::new(),
            definitions: Some(definition_yaml(
                "guard-a",
                "operator-first",
                "NO-EVALUATOR-SENTINEL",
            )),
            route_guards: "[]",
            carrier: "none",
            sentinels: vec!["NO-EVALUATOR-SENTINEL"],
            max_hits_per_request: 4096,
            sanitization_enabled: false,
        },
        StartupCase {
            name: "an effective list without an evaluator",
            strict_custom_rules: String::new(),
            custom_custom_rules: String::new(),
            definitions: None,
            route_guards: "[preserve-pkv]",
            carrier: "system",
            sentinels: vec!["Pokrov placeholder"],
            max_hits_per_request: 4096,
            sanitization_enabled: false,
        },
    ]
}

/// Runs one startup case and requires the bounded local failure.
pub async fn assert_startup_rejected(case: &StartupCase, provider: &MockProviderHandle) {
    let logs = install_global_log_capture();
    let config_path = write_runtime_config(&runtime_config(case, &provider.base_url));
    ensure_global_log_capture_installed();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        bootstrap::run(BootstrapArgs {
            config_path: Some(config_path),
            release_evidence_output: None,
            release_id: None,
            evidence_artifacts: Vec::new(),
        }),
    )
    .await
    .expect("startup should resolve quickly");

    let error = result.expect_err("startup must fail for rejected operator material");
    assert!(
        matches!(error, BootstrapError::LlmProxy(_)),
        "{} must fail through the llm proxy bootstrap error",
        case.name
    );
    let rendered = format!("{error}");
    assert!(
        rendered.contains("operator instruction failed policy validation"),
        "{} must use the fixed startup diagnostic: {rendered:?}",
        case.name
    );
    for sentinel in &case.sentinels {
        assert!(
            !rendered.contains(sentinel),
            "{} leaked {sentinel:?} into the startup error",
            case.name
        );
    }
    assert_eq!(
        provider.request_count(),
        0,
        "{} must not contact a provider",
        case.name
    );

    let captured = captured_logs(&logs);
    for sentinel in &case.sentinels {
        assert!(
            !captured.contains(sentinel),
            "{} leaked {sentinel:?} into startup logs",
            case.name
        );
    }
}
