use std::path::PathBuf;
use std::{fs, io::Write};

use tempfile::NamedTempFile;

fn contract_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("specs/001-bootstrap-runtime/contracts/runtime-config.schema.yaml")
}

fn byok_config_contract_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("specs/006-byok-passthrough-auth/contracts/byok-auth-config.yaml")
}

fn llm_routing_schema_contract_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("specs/003-llm-proxy/contracts/llm-routing.schema.yaml")
}

fn schema_string_list(value: &serde_yaml::Value) -> Vec<&str> {
    value
        .as_sequence()
        .expect("schema field must be a sequence")
        .iter()
        .filter_map(serde_yaml::Value::as_str)
        .collect()
}

#[test]
fn runtime_config_schema_exposes_bootstrap_required_sections() {
    let raw = std::fs::read_to_string(contract_path()).expect("schema should exist");
    let schema: serde_yaml::Value =
        serde_yaml::from_str(&raw).expect("schema should be valid yaml");

    let required = schema["required"].as_sequence().expect("required must be sequence");
    let required_values = required.iter().filter_map(serde_yaml::Value::as_str).collect::<Vec<_>>();

    assert!(required_values.contains(&"server"));
    assert!(required_values.contains(&"logging"));
    assert!(required_values.contains(&"shutdown"));
}

#[test]
fn runtime_config_schema_restricts_secret_format_to_references() {
    let raw = std::fs::read_to_string(contract_path()).expect("schema should exist");
    let schema: serde_yaml::Value =
        serde_yaml::from_str(&raw).expect("schema should be valid yaml");

    let pattern = schema["properties"]["security"]["properties"]["api_keys"]["items"]["properties"]
        ["key"]["pattern"]
        .as_str()
        .expect("secret key pattern must be defined");

    assert_eq!(pattern, "^(env|file):.+$");
    assert_eq!(
        schema["additionalProperties"].as_bool(),
        Some(true),
        "reserved sections must be forward compatible"
    );
}

#[test]
fn runtime_config_loader_accepts_valid_llm_route_bindings() {
    let config_path = write_temp_config(
        r#"
server:
  host: 127.0.0.1
  port: 8080
logging:
  level: info
  format: json
shutdown:
  drain_timeout_ms: 500
  grace_period_ms: 1000
security:
  api_keys:
    - key: env:POKROV_API_KEY
      profile: strict
llm:
  providers:
    - id: openai
      base_url: https://api.openai.com/v1
      auth:
        api_key: env:OPENAI_API_KEY
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: openai
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: true
"#,
    );

    let loaded = pokrov_config::loader::load_runtime_config(&config_path);
    assert!(loaded.is_ok(), "valid llm route bindings must pass validation");
}

#[test]
fn runtime_config_loader_rejects_invalid_llm_route_bindings() {
    let config_path = write_temp_config(
        r#"
server:
  host: 127.0.0.1
  port: 8080
logging:
  level: info
  format: json
shutdown:
  drain_timeout_ms: 500
  grace_period_ms: 1000
security:
  api_keys:
    - key: env:POKROV_API_KEY
      profile: strict
llm:
  providers:
    - id: openai
      base_url: https://api.openai.com/v1
      auth:
        api_key: env:OPENAI_API_KEY
      enabled: false
  routes:
    - model: gpt-4o-mini
      provider_id: openai
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: true
"#,
    );

    let loaded = pokrov_config::loader::load_runtime_config(&config_path);
    let error = loaded.expect_err("disabled provider binding must fail validation");
    assert!(error.to_string().contains("must reference an existing enabled provider"));
}

#[test]
fn prompt_guard_routing_schema_contract() {
    let raw = fs::read_to_string(llm_routing_schema_contract_path())
        .expect("llm routing schema should exist");
    let schema: serde_yaml::Value =
        serde_yaml::from_str(&raw).expect("llm routing schema should parse");

    let llm = &schema["properties"]["llm"];
    assert!(
        !schema_string_list(&llm["required"]).contains(&"prompt_guards"),
        "prompt guard definitions must remain optional"
    );

    let prompt_guards = &schema["$defs"]["PromptGuards"];
    assert_eq!(prompt_guards["type"].as_str(), Some("object"));
    assert_eq!(prompt_guards["additionalProperties"].as_bool(), Some(false));
    assert!(
        !prompt_guards["required"].as_sequence().is_some_and(|required| {
            required.iter().filter_map(serde_yaml::Value::as_str).any(|key| key == "definitions")
        }),
        "definitions must stay optional"
    );
    assert!(
        !prompt_guards["properties"]["builtin_precedence"].is_mapping(),
        "built-in precedence is fixed and must not be configurable"
    );

    let definitions = &prompt_guards["properties"]["definitions"];
    assert_eq!(definitions["type"].as_str(), Some("array"));
    assert_eq!(definitions["maxItems"].as_u64(), Some(64));

    let definition = &schema["$defs"]["PromptGuardDefinition"];
    assert_eq!(definition["additionalProperties"].as_bool(), Some(false));
    let mut definition_required = schema_string_list(&definition["required"]);
    definition_required.sort_unstable();
    assert_eq!(definition_required, vec!["id", "precedence", "text"]);
    assert_eq!(definition["properties"]["id"]["$ref"].as_str(), Some("#/$defs/GuardId"));
    assert_eq!(definition["properties"]["text"]["maxLength"].as_u64(), Some(4096));
    assert!(
        !definition["properties"]["builtin_precedence"].is_mapping(),
        "precedence is declared per definition only"
    );
    let mut precedence = schema_string_list(&definition["properties"]["precedence"]["enum"]);
    precedence.sort_unstable();
    assert_eq!(precedence, vec!["client-first", "operator-first"]);

    let guard_id = &schema["$defs"]["GuardId"];
    assert_eq!(guard_id["maxLength"].as_u64(), Some(64));
    assert_eq!(guard_id["pattern"].as_str(), Some("^[a-z0-9][a-z0-9_-]{0,63}$"));

    let guard_list = &schema["$defs"]["GuardIdList"];
    assert_eq!(guard_list["type"].as_str(), Some("array"));
    assert_eq!(guard_list["maxItems"].as_u64(), Some(16));
    assert_eq!(guard_list["items"]["$ref"].as_str(), Some("#/$defs/GuardId"));

    for scope in ["Defaults", "Provider", "Route"] {
        assert_eq!(
            schema["$defs"][scope]["properties"]["guards"]["$ref"].as_str(),
            Some("#/$defs/GuardIdList"),
            "{scope} scope must accept an ordered guard list"
        );
    }

    for scope in ["Provider", "Route"] {
        let scope_schema = &schema["$defs"][scope];
        let required = schema_string_list(&scope_schema["required"]);
        assert!(!required.contains(&"guards"), "{scope} lists must stay optional");
        assert!(!required.contains(&"guard_carrier"), "{scope} carriers must stay optional");
        assert_eq!(
            scope_schema["properties"]["guard_carrier"]["$ref"].as_str(),
            Some("#/$defs/GuardCarrier")
        );
        assert_eq!(scope_schema["additionalProperties"].as_bool(), Some(false));
        assert!(
            !scope_schema["properties"]["guard_rejection"].is_mapping(),
            "guard_rejection must not be accepted at {scope} scope"
        );
    }

    assert!(
        schema["$defs"]["Defaults"]["properties"]["guard_carrier"].is_null(),
        "carriers are declared only at provider and route scopes"
    );

    let mut carriers = schema_string_list(&schema["$defs"]["GuardCarrier"]["enum"]);
    carriers.sort_unstable();
    assert_eq!(
        carriers,
        vec!["developer", "none", "single-developer", "single-system", "system"]
    );
}

#[test]
fn byok_runtime_config_contract_declares_dual_auth_modes() {
    let raw = std::fs::read_to_string(byok_config_contract_path())
        .expect("byok config contract should exist");
    let contract: serde_yaml::Value =
        serde_yaml::from_str(&raw).expect("byok config contract should parse");

    let modes = contract["runtime"]["auth"]["upstream_auth_mode"]["values"]
        .as_sequence()
        .expect("auth mode values must be present")
        .iter()
        .filter_map(serde_yaml::Value::as_str)
        .collect::<Vec<_>>();

    assert!(modes.contains(&"static"));
    assert!(modes.contains(&"passthrough"));
    assert_eq!(
        contract["runtime"]["auth"]["allow_single_bearer_passthrough"]["default"].as_bool(),
        Some(false)
    );
}

#[test]
fn byok_runtime_config_contract_declares_identity_requirements() {
    let raw = std::fs::read_to_string(byok_config_contract_path())
        .expect("byok config contract should exist");
    let contract: serde_yaml::Value =
        serde_yaml::from_str(&raw).expect("byok config contract should parse");

    assert_eq!(contract["runtime"]["identity"]["required_for_policy"].as_bool(), Some(false));
    assert_eq!(contract["runtime"]["identity"]["required_for_rate_limit"].as_bool(), Some(false));
}

#[test]
fn runtime_config_loader_accepts_deterministic_recognizer_profile() {
    let config_path = write_temp_config(
        r#"
server:
  host: 127.0.0.1
  port: 8080
logging:
  level: info
  format: json
shutdown:
  drain_timeout_ms: 500
  grace_period_ms: 1000
security:
  api_keys:
    - key: env:POKROV_API_KEY
      profile: strict
sanitization:
  enabled: true
  default_profile: strict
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
        secrets: block
        pii: redact
        corporate_markers: mask
      mask_visible_suffix: 4
      deterministic_recognizers:
        - id: payment_card
          category: secrets
          action: block
          family_priority: 600
          enabled: true
          patterns:
            - id: pan
              expression: "\\b(?:\\d[ -]*?){13,16}\\b"
              base_score: 200
              normalization: alnum_lowercase
    custom:
      mode_default: dry_run
      categories:
        secrets: redact
        pii: mask
        corporate_markers: mask
      mask_visible_suffix: 4
"#,
    );

    let loaded = pokrov_config::loader::load_runtime_config(&config_path);
    assert!(loaded.is_ok(), "deterministic recognizers should pass validation");
}

fn llm_config_with_extra(provider_extra: &str, route_extra: &str) -> String {
    format!(
        r#"
server:
  host: 127.0.0.1
  port: 8080
logging:
  level: info
  format: json
shutdown:
  drain_timeout_ms: 500
  grace_period_ms: 1000
security:
  api_keys:
    - key: env:POKROV_API_KEY
      profile: strict
llm:
  providers:
    - id: openai
      base_url: https://api.openai.com/v1
      auth:
        api_key: env:OPENAI_API_KEY
      enabled: true
{provider_extra}  routes:
    - model: gpt-4o-mini
      provider_id: openai
      enabled: true
{route_extra}  defaults:
    profile_id: strict
    output_sanitization: true
"#
    )
}

#[test]
fn prompt_guard_config_rejects_guard_rejection() {
    for (scope, field) in
        [("provider", "llm.providers[0].guard_rejection"), ("route", "llm.routes[0].guard_rejection")]
    {
        for value in ["none", "block", "remaining-rejection-sentinel", "null", "~", "{}"] {
            let key = format!("      guard_rejection: {value}\n");
            let config = match scope {
                "provider" => llm_config_with_extra(&key, ""),
                _ => llm_config_with_extra("", &key),
            };
            let path = write_temp_config(&config);

            let error = pokrov_config::loader::load_runtime_config(&path)
                .expect_err("guard_rejection presence must fail configuration loading");
            let rendered = error.to_string();
            assert!(
                rendered.contains(field) && rendered.contains("is not configurable"),
                "unexpected {scope} error for {value:?}: {rendered}"
            );
            assert!(
                !rendered.contains("remaining-rejection-sentinel"),
                "guard_rejection value must not be echoed: {rendered}"
            );
        }

        let bare = "      guard_rejection:\n";
        let config = match scope {
            "provider" => llm_config_with_extra(bare, ""),
            _ => llm_config_with_extra("", bare),
        };
        let path = write_temp_config(&config);
        let error = pokrov_config::loader::load_runtime_config(&path)
            .expect_err("bare guard_rejection must fail configuration loading");
        assert!(error.to_string().contains(field), "unexpected error: {error}");
    }

    // Unrelated provider and route keys retain forward-compatible handling.
    let config = llm_config_with_extra(
        "      legacy_provider_option: true\n      guard_rejection_reason: none\n",
        "      legacy_route_option: true\n      guard_rejection_reason: none\n",
    );
    let path = write_temp_config(&config);
    let loaded = pokrov_config::loader::load_runtime_config(&path);
    assert!(loaded.is_ok(), "unrelated legacy keys must remain accepted: {loaded:?}");
}

/// The shipped example must stay loadable and guard-free: every guard key is
/// documentation only, so a copy of the file starts with guards disabled.
#[test]
fn example_config_is_valid_and_guard_free() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("config/pokrov.example.yaml");
    let loaded =
        pokrov_config::loader::load_runtime_config(&path).expect("example config must stay valid");
    let llm = loaded.llm.expect("example config must define llm");
    assert!(llm.prompt_guards.is_none(), "example config must not define prompt guard bodies");
    assert!(llm.defaults.guards.is_none(), "example defaults must not activate guards");
    for provider in &llm.providers {
        assert!(provider.guards.is_none(), "provider {} activates guards", provider.id);
        assert!(
            provider.guard_carrier.is_none(),
            "provider {} sets a guard carrier",
            provider.id
        );
    }
    for route in &llm.routes {
        assert!(route.guards.is_none(), "route {} activates guards", route.model);
        assert!(route.guard_carrier.is_none(), "route {} sets a guard carrier", route.model);
    }
}

/// Cross-artifact release gate: every FR and SC has a story, named proof and
/// observable assertion; both gates admit operator text; no artifact
/// advertises removed behavior. The scan lives in the shared support module so
/// this contract file stays within its size budget.
#[test]
fn prompt_guard_requirement_evidence_matrix() {
    crate::prompt_guard_evidence_test_support::assert_requirement_evidence_matrix(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")),
    );
}

fn write_temp_config(content: &str) -> std::path::PathBuf {
    let mut file = NamedTempFile::new().expect("temp config should be created");
    file.write_all(content.as_bytes()).expect("temp config should be written");
    let path = file.into_temp_path().keep().expect("temp config path should persist");
    fs::canonicalize(path).expect("temp config canonicalization should succeed")
}
