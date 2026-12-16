use std::path::PathBuf;
use std::{fs, io::Write};

use pokrov_config::{error::ConfigError, GatewayAuthMode, UpstreamAuthMode};
use tempfile::NamedTempFile;

fn schema_path() -> PathBuf {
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

fn collapsed(value: &serde_yaml::Value) -> String {
    value
        .as_str()
        .expect("schema text must be a string")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn write_temp_config(content: &str) -> PathBuf {
    let mut file = NamedTempFile::new().expect("temp config should be created");
    file.write_all(content.as_bytes()).expect("temp config should be written");
    let path = file.into_temp_path().keep().expect("temp config path should persist");
    fs::canonicalize(path).expect("temp config canonicalization should succeed")
}

fn static_worked_example() -> String {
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
  enabled: false
auth:
  gateway_auth_mode: api_key
  upstream_auth_mode: static
  allow_single_bearer_passthrough: false
llm:
  providers:
    - id: pool-codex
      enabled: true
      codex_passthrough: true
      upstream_auth_mode: static
      base_url: http://127.0.0.1:8080/backend-api/codex
      upstream_path: /responses
      auth:
        api_key: file:/run/secrets/pool-api-key
        headers:
          X-Upstream-Api-Key: file:/run/secrets/upstream-api-key
      timeout_ms: 120000
      retry_budget: 0
  routes:
    - model: gpt-5.4
      provider_id: pool-codex
      output_sanitization: true
  defaults:
    profile_id: strict
    output_sanitization: true
    stream_sanitization_max_buffer_bytes: 1048576
"#
    .to_string()
}

#[test]
fn codex_config_contract_static_schema_and_inheritance() {
    let raw = fs::read_to_string(schema_path()).expect("schema should exist");
    let schema: serde_yaml::Value =
        serde_yaml::from_str(&raw).expect("schema should be valid yaml");
    let provider = &schema["$defs"]["Provider"];
    assert_eq!(provider["additionalProperties"].as_bool(), Some(false));
    let required = schema_string_list(&provider["required"]);
    for field in ["codex_passthrough", "upstream_auth_mode"] {
        assert!(!required.contains(&field), "{field} must stay optional");
    }

    let properties = &provider["properties"];
    assert_eq!(properties["codex_passthrough"]["type"].as_str(), Some("boolean"));
    assert_eq!(properties["codex_passthrough"]["default"].as_bool(), Some(false));
    assert_eq!(properties["upstream_auth_mode"]["type"].as_str(), Some("string"));
    let mut modes = schema_string_list(&properties["upstream_auth_mode"]["enum"]);
    modes.sort_unstable();
    assert_eq!(modes, vec!["passthrough", "static"]);

    let auth = &properties["auth"]["properties"];
    assert_eq!(auth["api_key"]["$ref"].as_str(), Some("#/$defs/SecretRef"));
    assert_eq!(
        auth["headers"]["additionalProperties"]["$ref"].as_str(),
        Some("#/$defs/SecretRef")
    );
    let api_key_desc = collapsed(&auth["api_key"]["description"]);
    assert!(api_key_desc.contains("static") && api_key_desc.contains("passthrough"));

    let passthrough_desc = collapsed(&properties["codex_passthrough"]["description"]);
    assert!(passthrough_desc.contains("static"), "native description must cover static mode");
    assert!(
        passthrough_desc.contains("passthrough"),
        "native description must cover passthrough mode"
    );
    assert!(!passthrough_desc.contains("effective passthrough upstream_auth_mode"));
    assert!(passthrough_desc.contains("auth.headers"));
    assert!(passthrough_desc.contains("Chatgpt-Account-Id"));
    assert!(passthrough_desc.contains("X-Pokrov-Api-Key"));
    assert!(!passthrough_desc.contains("X-Upstream-Api-Key"));
    assert!(!passthrough_desc.contains("exactly one"));
    let mode_desc = collapsed(&properties["upstream_auth_mode"]["description"]);
    assert!(!mode_desc.contains("Must resolve to passthrough"));
    assert!(mode_desc.contains("static") && mode_desc.contains("passthrough"));

    let headers_desc = collapsed(&auth["headers"]["description"]);
    assert!(!headers_desc.contains("X-Upstream-Api-Key"));
    let rules = schema_string_list(&schema["x-validation-rules"]).join("\n");
    assert!(rules.contains("requires auth.api_key"));
    assert!(rules.contains("prohibits auth.api_key"));
    assert!(rules.contains("effective upstream_auth_mode is static"));
    assert!(rules.contains("effective upstream_auth_mode is passthrough"));
    assert!(rules.contains("Chatgpt-Account-Id"));
    assert!(rules.contains("X-Pokrov-Api-Key"));
    assert!(!rules.contains("X-Upstream-Api-Key"));
    assert!(!rules.contains("exactly one case-insensitive"));
    assert!(!rules.contains("effective passthrough upstream_auth_mode"));
    assert!(!rules.contains("must resolve to passthrough"));
}

#[test]
fn codex_config_contract_static_worked_example_loads() {
    let loaded = pokrov_config::loader::load_runtime_config(&write_temp_config(&static_worked_example()))
        .expect("worked static example must load");
    assert_eq!(loaded.auth.gateway_auth_mode, GatewayAuthMode::ApiKey);
    assert_eq!(loaded.auth.upstream_auth_mode, UpstreamAuthMode::Static);
    assert!(!loaded.auth.allow_single_bearer_passthrough);
    let llm = loaded.llm.expect("llm config should be present");
    assert_eq!(llm.providers.len(), 1);
    let provider = &llm.providers[0];
    assert_eq!(provider.id, "pool-codex");
    assert!(provider.codex_passthrough);
    assert_eq!(provider.upstream_auth_mode, Some(UpstreamAuthMode::Static));
    assert_eq!(
        provider.effective_upstream_auth_mode(loaded.auth.upstream_auth_mode),
        UpstreamAuthMode::Static
    );
    assert_eq!(provider.auth.api_key, "file:/run/secrets/pool-api-key");
    let corporate = provider
        .auth
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("x-upstream-api-key"))
        .expect("case-insensitive corporate header reference");
    assert_eq!(corporate.1, "file:/run/secrets/upstream-api-key");
    assert_eq!(provider.upstream_path.as_deref(), Some("/responses"));
    assert_eq!(provider.default_upstream_path(), "/responses");
    assert_eq!(provider.base_url, "http://127.0.0.1:8080/backend-api/codex");
    assert_eq!(provider.profile_id, None);
    assert_eq!(llm.routes.len(), 1);
    assert_eq!(llm.routes[0].model, "gpt-5.4");
    assert_eq!(llm.routes[0].provider_id, "pool-codex");
    assert_eq!(llm.routes[0].output_sanitization, Some(true));
    assert_eq!(llm.defaults.profile_id, "strict");
    assert!(llm.defaults.output_sanitization);

    let variant = static_worked_example().replace(
        "      retry_budget: 0\n  routes:",
        "      retry_budget: 0\n    - id: pool-inherited\n      enabled: true\n      codex_passthrough: true\n      base_url: http://127.0.0.1:8080/backend-api/codex\n      auth:\n        api_key: env:POOL_INHERITED_KEY\n        headers:\n          x-Upstream-Api-Key: env:UPSTREAM_INHERITED_KEY\n      timeout_ms: 120000\n      retry_budget: 0\n    - id: codex-oauth\n      enabled: true\n      codex_passthrough: true\n      upstream_auth_mode: passthrough\n      base_url: https://codex-gateway.corp.example/v1\n      auth:\n        headers:\n          X-Upstream-Api-Key: env:UPSTREAM_API_KEY\n      timeout_ms: 120000\n      retry_budget: 0\n  routes:",
    );
    let loaded =
        pokrov_config::loader::load_runtime_config(&write_temp_config(&variant))
            .expect("mixed static, inherited and passthrough config must load");
    let llm = loaded.llm.expect("llm config should be present");
    assert_eq!(llm.providers.len(), 3);
    let inherited = &llm.providers[1];
    assert_eq!(inherited.id, "pool-inherited");
    assert_eq!(inherited.upstream_auth_mode, None);
    assert_eq!(
        inherited.effective_upstream_auth_mode(loaded.auth.upstream_auth_mode),
        UpstreamAuthMode::Static
    );
    assert_eq!(inherited.auth.api_key, "env:POOL_INHERITED_KEY");
    assert_eq!(inherited.default_upstream_path(), "/responses");
    let passthrough = &llm.providers[2];
    assert_eq!(passthrough.id, "codex-oauth");
    assert_eq!(passthrough.upstream_auth_mode, Some(UpstreamAuthMode::Passthrough));
    assert_eq!(
        passthrough.effective_upstream_auth_mode(loaded.auth.upstream_auth_mode),
        UpstreamAuthMode::Passthrough
    );
    assert!(passthrough.auth.api_key.is_empty());

    let missing_key =
        static_worked_example().replace("        api_key: file:/run/secrets/pool-api-key\n", "");
    let error = pokrov_config::loader::load_runtime_config(&write_temp_config(&missing_key))
        .expect_err("static native provider without a pool gateway key must be rejected");
    let rendered = error.to_string();
    assert!(rendered.contains("llm.providers[0].auth.api_key"), "{rendered}");
    assert!(rendered.contains("must be configured when codex_passthrough=true"), "{rendered}");
}

fn documented_dual_mode_example() -> String {
    let docs = fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("docs/configuration.md"),
    )
    .expect("configuration reference should exist");
    let mut lines = docs
        .lines()
        .skip_while(|line| line.trim() != "#### Dual-mode example");
    assert!(
        lines.next().is_some(),
        "configuration reference must define a Dual-mode example section"
    );
    let mut in_yaml = false;
    let mut block = String::new();
    for line in lines {
        if !in_yaml {
            if line.trim() == "```yaml" {
                in_yaml = true;
            }
            continue;
        }
        if line.trim() == "```" {
            return block;
        }
        block.push_str(line);
        block.push('\n');
    }
    panic!("dual-mode example must contain a closed yaml code block");
}

fn assert_schema_object_accepts(
    value: &serde_yaml::Value,
    schema: &serde_yaml::Value,
    label: &str,
) {
    let object = value
        .as_mapping()
        .unwrap_or_else(|| panic!("{label} must be a mapping"));
    let properties = schema["properties"]
        .as_mapping()
        .unwrap_or_else(|| panic!("{label} schema must declare properties"));
    for key in object.keys() {
        let name = key.as_str().expect("object keys must be strings");
        assert!(
            properties.contains_key(name),
            "{label} field {name} is not accepted by the published schema"
        );
    }
    if let Some(required) = schema["required"].as_sequence() {
        for field in required.iter().filter_map(serde_yaml::Value::as_str) {
            assert!(
                object.contains_key(field),
                "{label} is missing schema-required field {field}"
            );
        }
    }
}

fn assert_secret_reference(value: &serde_yaml::Value, label: &str) {
    let reference = value
        .as_str()
        .unwrap_or_else(|| panic!("{label} must be a string"));
    assert!(
        reference.starts_with("env:") || reference.starts_with("file:"),
        "{label} must use an env: or file: secret reference"
    );
}

fn try_load_documented_dual_example(
    example: &str,
) -> Result<pokrov_config::model::RuntimeConfig, ConfigError> {
    let mut config: serde_yaml::Value = serde_yaml::from_str(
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
sanitization:
  enabled: false
"#,
    )
    .expect("dual-mode example bootstrap template must parse");
    let example: serde_yaml::Value =
        serde_yaml::from_str(example).expect("dual-mode example must be valid yaml");
    let config_map = config
        .as_mapping_mut()
        .expect("bootstrap template must be a mapping");
    for (key, value) in example
        .as_mapping()
        .expect("dual-mode example must be a mapping")
    {
        config_map.insert(key.clone(), value.clone());
    }
    let rendered = serde_yaml::to_string(&config).expect("merged config must serialize");
    pokrov_config::loader::load_runtime_config(&write_temp_config(&rendered))
}

fn load_documented_dual_example(example: &str) -> pokrov_config::model::RuntimeConfig {
    try_load_documented_dual_example(example).expect("documented dual-mode example must load")
}

fn assert_validation_issue(error: ConfigError, expected_field: &str, expected_fragment: &str) {
    let issues = match error {
        ConfigError::Validation { issues, .. } => issues,
        other => panic!("expected a validation failure, got: {other}"),
    };
    assert!(
        issues
            .iter()
            .any(|issue| issue.field == expected_field && issue.message.contains(expected_fragment)),
        "expected issue at {expected_field} containing {expected_fragment:?}: {issues:?}"
    );
}

fn assert_schema_accepts_dual_example(example: &serde_yaml::Value, schema: &serde_yaml::Value) {
    let llm_schema = &schema["properties"]["llm"];
    let llm = &example["llm"];
    assert_schema_object_accepts(llm, llm_schema, "llm");

    let provider_schema = &schema["$defs"]["Provider"];
    let auth_schema = &provider_schema["properties"]["auth"];
    let modes = schema_string_list(&provider_schema["properties"]["upstream_auth_mode"]["enum"]);
    let providers = llm["providers"]
        .as_sequence()
        .expect("providers must be a sequence");
    assert!(!providers.is_empty() && providers.len() <= 16);
    for provider in providers {
        assert_schema_object_accepts(provider, provider_schema, "provider");
        assert_eq!(provider["codex_passthrough"].as_bool(), Some(true));
        let mode = provider["upstream_auth_mode"]
            .as_str()
            .expect("dual-mode provider must declare upstream_auth_mode");
        assert!(modes.contains(&mode), "schema must allow mode {mode}");
        assert!(provider["base_url"].as_str().is_some());
        if !provider["upstream_path"].is_null() {
            let path = provider["upstream_path"]
                .as_str()
                .expect("upstream_path must be a string");
            assert!(path.starts_with('/'));
        }
        let auth = &provider["auth"];
        assert_schema_object_accepts(auth, auth_schema, "provider.auth");
        if !auth["api_key"].is_null() {
            assert_secret_reference(&auth["api_key"], "provider.auth.api_key");
        }
        if !auth["headers"].is_null() {
            let headers = auth["headers"]
                .as_mapping()
                .expect("provider.auth.headers must be a mapping");
            for (name, value) in headers {
                assert!(name.as_str().is_some(), "header names must be strings");
                assert_secret_reference(value, "provider.auth.headers value");
            }
        }
    }

    let route_schema = &schema["$defs"]["Route"];
    let routes = llm["routes"]
        .as_sequence()
        .expect("routes must be a sequence");
    assert!(!routes.is_empty() && routes.len() <= 256);
    for route in routes {
        assert_schema_object_accepts(route, route_schema, "route");
        assert!(route["model"].as_str().is_some_and(|model| !model.is_empty()));
        assert!(route["provider_id"].as_str().is_some());
    }

    let defaults_schema = &schema["$defs"]["Defaults"];
    let defaults = &llm["defaults"];
    assert_schema_object_accepts(defaults, defaults_schema, "defaults");
    let profiles = schema_string_list(&defaults_schema["properties"]["profile_id"]["enum"]);
    let profile = defaults["profile_id"]
        .as_str()
        .expect("defaults.profile_id must be a string");
    assert!(profiles.contains(&profile));
    assert!(defaults["output_sanitization"].as_bool().is_some());
}

#[test]
fn codex_config_contract_dual_mode_worked_example_loads() {
    let example = documented_dual_mode_example();
    let raw_example: serde_yaml::Value =
        serde_yaml::from_str(&example).expect("dual-mode example must be valid yaml");
    let raw_schema = fs::read_to_string(schema_path()).expect("schema should exist");
    let schema: serde_yaml::Value =
        serde_yaml::from_str(&raw_schema).expect("schema should be valid yaml");
    assert_schema_accepts_dual_example(&raw_example, &schema);

    let loaded = load_documented_dual_example(&example);
    assert_eq!(loaded.auth.gateway_auth_mode, GatewayAuthMode::ApiKey);
    assert_eq!(loaded.auth.upstream_auth_mode, UpstreamAuthMode::Static);
    let llm = loaded.llm.expect("llm config should be present");
    assert_eq!(llm.providers.len(), 2);
    let static_provider = &llm.providers[0];
    assert_eq!(static_provider.id, "native-static");
    assert!(static_provider.codex_passthrough);
    assert_eq!(
        static_provider.effective_upstream_auth_mode(loaded.auth.upstream_auth_mode),
        UpstreamAuthMode::Static
    );
    assert_eq!(
        static_provider.auth.api_key,
        "file:/run/secrets/static-upstream-key"
    );
    assert!(static_provider
        .auth
        .headers
        .iter()
        .any(|(name, value)| name.eq_ignore_ascii_case("x-upstream-tenant")
            && value == "env:UPSTREAM_TENANT"));
    let passthrough_provider = &llm.providers[1];
    assert_eq!(passthrough_provider.id, "native-passthrough");
    assert!(passthrough_provider.codex_passthrough);
    assert_eq!(
        passthrough_provider.effective_upstream_auth_mode(loaded.auth.upstream_auth_mode),
        UpstreamAuthMode::Passthrough
    );
    assert!(passthrough_provider.auth.api_key.is_empty());
    assert_eq!(llm.routes.len(), 2);
    assert_eq!(llm.routes[0].model, "gpt-5.4");
    assert_eq!(llm.routes[0].provider_id, "native-static");
    assert_eq!(llm.routes[1].model, "gpt-5.4");
    assert_eq!(llm.routes[1].provider_id, "native-passthrough");
    assert_eq!(llm.defaults.profile_id, "strict");
    assert!(llm.defaults.output_sanitization);

    let wildcard = example.replace("model: gpt-5.4", "model: \"shared/*\"");
    assert_ne!(wildcard, example, "example must declare a route model to dual-claim");
    let loaded = load_documented_dual_example(&wildcard);
    assert_eq!(loaded.auth.gateway_auth_mode, GatewayAuthMode::ApiKey);
    let llm = loaded.llm.expect("llm config should be present");
    assert_eq!(llm.routes.len(), 2);
    assert!(llm.routes.iter().all(|route| route.model == "shared/*"));
    assert_eq!(llm.routes[0].provider_id, "native-static");
    assert_eq!(llm.routes[1].provider_id, "native-passthrough");

    let rules = schema_string_list(&schema["x-validation-rules"]).join("\n");
    assert!(!rules.contains("each model must map to at most one enabled route"));

    // The dual claim rules are exercised through real load-time validation,
    // not schema prose: same-mode duplicates and legacy/native collisions on
    // one key both fail with the documented issue paths.
    let same_mode_duplicate = example.replace(
        "      provider_id: native-passthrough",
        "      provider_id: native-static",
    );
    assert_ne!(same_mode_duplicate, example, "example must declare both native routes");
    let error = try_load_documented_dual_example(&same_mode_duplicate)
        .expect_err("same-mode duplicate native claim must fail validation");
    assert_validation_issue(
        error,
        "llm.routes[1].model",
        "must map to at most one enabled route per effective upstream_auth_mode",
    );

    let legacy_native_collision = example.replace(
        "    - id: native-static\n      enabled: true\n      codex_passthrough: true",
        "    - id: native-static\n      enabled: true\n      codex_passthrough: false",
    );
    assert_ne!(
        legacy_native_collision, example,
        "example must declare a native static provider"
    );
    let error = try_load_documented_dual_example(&legacy_native_collision)
        .expect_err("legacy and native claims for the same key must collide");
    assert_validation_issue(
        error,
        "llm.routes[1].model",
        "alias_conflict_after_normalization",
    );
}
