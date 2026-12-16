use std::{collections::BTreeMap, path::Path};

use super::{valid_config, valid_llm_config};
use crate::{
    error::ConfigError,
    model::{
        GatewayAuthMode, LlmConfig, LlmProviderAuthConfig, RuntimeConfig, UpstreamAuthMode,
    },
    validate::validate_runtime_config,
};

const CORPORATE_HEADER: &str = "X-Upstream-Api-Key";
const SECRET_SENTINEL: &str = "codex-config-secret-sentinel-8f3c";

fn native_llm_config() -> LlmConfig {
    let mut llm = valid_llm_config();
    let provider = &mut llm.providers[0];
    provider.id = "corporate-gateway".to_string();
    provider.base_url = "https://codex-gateway.corp.example/v1".to_string();
    provider.upstream_path = Some("/responses".to_string());
    provider.codex_passthrough = true;
    provider.upstream_auth_mode = Some(UpstreamAuthMode::Passthrough);
    provider.auth = LlmProviderAuthConfig {
        api_key: String::new(),
        headers: BTreeMap::from([(
            CORPORATE_HEADER.to_string(),
            "env:UPSTREAM_API_KEY".to_string(),
        )])
        .into(),
    };
    llm.routes[0].provider_id = provider.id.clone();
    llm
}

fn config_with(llm: LlmConfig) -> RuntimeConfig {
    let mut config = valid_config();
    config.llm = Some(llm);
    config
}

fn static_native_llm_config() -> LlmConfig {
    let mut llm = native_llm_config();
    let provider = &mut llm.providers[0];
    provider.upstream_auth_mode = Some(UpstreamAuthMode::Static);
    provider.auth.api_key = "env:POOL_API_KEY".to_string();
    llm
}

fn assert_issue(config: &RuntimeConfig, field: &str, fragment: &str) {
    let rendered = validate_runtime_config(config, Path::new("config.yaml"))
        .expect_err("configuration must fail validation")
        .to_string();
    assert!(rendered.contains(field), "expected field {field:?} in: {rendered}");
    assert!(rendered.contains(fragment), "expected {fragment:?} in: {rendered}");
    assert!(
        !rendered.contains(SECRET_SENTINEL),
        "diagnostic must not echo secret material: {rendered}"
    );
}

fn assert_valid(config: &RuntimeConfig) {
    validate_runtime_config(config, Path::new("config.yaml"))
        .unwrap_or_else(|error| panic!("configuration should be valid: {error}"));
}

fn load_invalid_mode_yaml() -> ConfigError {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock should be monotonic for test id")
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "pokrov-config-codex-{}-{unique}.yaml",
        std::process::id()
    ));
    let yaml = format!(
        r#"
server:
  host: 127.0.0.1
  port: 8080
logging:
  level: info
  format: json
shutdown:
  drain_timeout_ms: 5000
  grace_period_ms: 10000
security:
  api_keys:
    - key: env:POKROV_API_KEY
      profile: strict
sanitization:
  enabled: false
llm:
  providers:
    - id: corporate-gateway
      base_url: https://codex-gateway.corp.example/v1
      codex_passthrough: true
      upstream_auth_mode: invalid_mode
      auth:
        headers:
          X-Upstream-Api-Key: {SECRET_SENTINEL}
      enabled: true
  routes:
    - model: gpt-5.4
      provider_id: corporate-gateway
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
"#
    );
    std::fs::write(&path, yaml).expect("temp config file must be written");
    let result = crate::loader::load_runtime_config(&path);
    let _ = std::fs::remove_file(path);
    result.expect_err("invalid upstream_auth_mode must fail YAML loading")
}

#[test]
fn codex_config_rejects_unsafe_provider_settings() {
    for base_url in [
        "ftp://host/x",
        "http://",
        "https:///v1",
        "http://user:pw@host/x",
        "http://host/x?a=1",
        "http://host/x#frag",
    ] {
        let mut llm = native_llm_config();
        llm.providers[0].base_url = base_url.to_string();
        assert_issue(
            &config_with(llm),
            "llm.providers[0].base_url",
            "http or https URL",
        );
    }

    let mut llm = native_llm_config();
    llm.providers[0].upstream_auth_mode = None;
    assert_issue(
        &config_with(llm),
        "llm.providers[0].auth.api_key",
        "must be configured when codex_passthrough=true",
    );

    let mut config = config_with(native_llm_config());
    config.auth.upstream_auth_mode = UpstreamAuthMode::Passthrough;
    config.llm.as_mut().expect("llm").providers[0].upstream_auth_mode =
        Some(UpstreamAuthMode::Static);
    assert_issue(
        &config,
        "llm.providers[0].auth.api_key",
        "must be configured when codex_passthrough=true",
    );

    let mut llm = native_llm_config();
    llm.providers[0].auth.api_key = format!("env:{SECRET_SENTINEL}");
    assert_issue(
        &config_with(llm),
        "llm.providers[0].auth.api_key",
        "must not be configured when codex_passthrough=true",
    );

    let mut llm = native_llm_config();
    llm.providers[0].auth.headers =
        BTreeMap::from([(CORPORATE_HEADER.to_string(), SECRET_SENTINEL.to_string())]).into();
    assert_issue(
        &config_with(llm),
        "llm.providers[0].auth.headers.X-Upstream-Api-Key",
        "must use env:VAR or file:/path format",
    );

    let mut llm = native_llm_config();
    llm.providers[0]
        .auth
        .headers
        .insert("chatgpt-account-id".to_string(), format!("env:{SECRET_SENTINEL}"));
    assert_issue(
        &config_with(llm),
        "llm.providers[0].auth.headers.chatgpt-account-id",
        "must not configure a static Chatgpt-Account-Id header",
    );

    let mut llm = native_llm_config();
    llm.providers[0]
        .auth
        .headers
        .insert("X-Pokrov-Api-Key".to_string(), format!("env:{SECRET_SENTINEL}"));
    assert_issue(
        &config_with(llm),
        "llm.providers[0].auth.headers.X-Pokrov-Api-Key",
        "must not configure the gateway key header",
    );

    let mut llm = native_llm_config();
    llm.providers[0].auth.headers = BTreeMap::from([
        ("X-Upstream-Api-Key".to_string(), "env:FIRST_KEY".to_string()),
        ("x-upstream-api-key".to_string(), "env:SECOND_KEY".to_string()),
    ])
    .into();
    assert_issue(
        &config_with(llm),
        "llm.providers[0].auth.headers.x-upstream-api-key",
        "must not duplicate another header name case-insensitively",
    );

    for reserved in [
        "authorization",
        "proxy-authorization",
        "proxy-authenticate",
        "host",
        "content-length",
        "content-type",
        "connection",
        "transfer-encoding",
        "upgrade",
        "te",
        "trailer",
        "proxy-connection",
        "keep-alive",
    ] {
        let mut llm = native_llm_config();
        llm.providers[0]
            .auth
            .headers
            .insert(reserved.to_string(), format!("env:{SECRET_SENTINEL}"));
        assert_issue(
            &config_with(llm),
            &format!("llm.providers[0].auth.headers.{reserved}"),
            "must not override a reserved or hop-by-hop header",
        );
    }

    for upstream_path in [
        "responses",
        "/responses/",
        "/../responses",
        "/responses//v1",
        "/responses?x=1",
        "/responses#frag",
    ] {
        let mut llm = native_llm_config();
        llm.providers[0].upstream_path = Some(upstream_path.to_string());
        assert_issue(
            &config_with(llm),
            "llm.providers[0].upstream_path",
            "must be a normalized absolute path",
        );
    }

    let error = load_invalid_mode_yaml();
    assert!(matches!(error, ConfigError::Parse { .. }), "unexpected error: {error}");
    let rendered = error.to_string();
    assert!(rendered.contains("invalid YAML configuration"));
    assert!(!rendered.contains(SECRET_SENTINEL), "diagnostic must not echo secret material");
}

#[test]
fn codex_config_preserves_header_and_gateway_rules() {
    let mut config = valid_config();
    config.auth.upstream_auth_mode = UpstreamAuthMode::Passthrough;
    config.auth.gateway_auth_mode = GatewayAuthMode::MeshMtls;
    config.auth.mesh.require_header = false;
    config.security.api_keys.clear();
    assert_issue(
        &config,
        "auth.mesh.require_header",
        "passthrough_requires_mesh_identity_header",
    );

    let mut config = valid_config();
    config.auth.allow_single_bearer_passthrough = true;
    config.llm = Some(native_llm_config());
    assert_issue(
        &config,
        "auth.allow_single_bearer_passthrough",
        "must be false when auth.upstream_auth_mode is not passthrough",
    );

    let mut config = config_with(valid_llm_config());
    config.llm.as_mut().expect("llm").providers[0].upstream_auth_mode =
        Some(UpstreamAuthMode::Passthrough);
    config.security.api_keys.clear();
    assert_issue(
        &config,
        "auth.upstream_auth_mode",
        "passthrough_requires_api_key_gateway_auth",
    );

    let mut config = config_with(native_llm_config());
    config.security.api_keys.clear();
    assert_issue(
        &config,
        "security.api_keys",
        "must define at least one gateway credential",
    );

    let mut config = config_with(native_llm_config());
    config.auth.gateway_auth_mode = GatewayAuthMode::MeshMtls;
    config.auth.mesh.require_header = true;
    assert_issue(&config, "auth.gateway_auth_mode", "must be api_key");

    let mut config = config_with(native_llm_config());
    config.auth.gateway_auth_mode = GatewayAuthMode::InternalMtls;
    assert_issue(&config, "auth.gateway_auth_mode", "must be api_key");

    let mut config = config_with(static_native_llm_config());
    config.security.api_keys.clear();
    assert_issue(
        &config,
        "security.api_keys",
        "must define at least one gateway credential",
    );

    let mut config = config_with(static_native_llm_config());
    config.auth.gateway_auth_mode = GatewayAuthMode::MeshMtls;
    config.auth.mesh.require_header = true;
    assert_issue(&config, "auth.gateway_auth_mode", "must be api_key");

    let mut config = config_with(static_native_llm_config());
    config.auth.gateway_auth_mode = GatewayAuthMode::InternalMtls;
    assert_issue(&config, "auth.gateway_auth_mode", "must be api_key");

    let mut config = config_with(valid_llm_config());
    config.llm.as_mut().expect("llm").providers[0]
        .auth
        .headers
        .insert("Authorization".to_string(), format!("env:{SECRET_SENTINEL}"));
    assert_issue(
        &config,
        "llm.providers[0].auth.headers.Authorization",
        "must not override a reserved or hop-by-hop header",
    );

    let mut config = config_with(valid_llm_config());
    let headers = &mut config.llm.as_mut().expect("llm").providers[0].auth.headers;
    headers.insert("x-api-key".to_string(), "env:FIRST_KEY".to_string());
    headers.insert("X-Api-Key".to_string(), "env:SECOND_KEY".to_string());
    assert_issue(
        &config,
        "llm.providers[0].auth.headers",
        "must not duplicate another header name case-insensitively",
    );
}

#[test]
fn codex_config_accepts_native_modes_and_secret_references() {
    assert_valid(&config_with(native_llm_config()));

    for base_url in [
        "http://codex-gateway.internal:4000/backend-api/codex",
        "https://codex-gateway.corp.example/v1",
    ] {
        let mut llm = native_llm_config();
        llm.providers[0].base_url = base_url.to_string();
        assert_valid(&config_with(llm));
    }

    let mut config = config_with(native_llm_config());
    config.auth.upstream_auth_mode = UpstreamAuthMode::Passthrough;
    config.llm.as_mut().expect("llm").providers[0].upstream_auth_mode = None;
    assert_valid(&config);

    let mut config = config_with(valid_llm_config());
    config.auth.upstream_auth_mode = UpstreamAuthMode::Passthrough;
    config.llm.as_mut().expect("llm").providers[0].upstream_auth_mode =
        Some(UpstreamAuthMode::Static);
    assert_eq!(
        config.llm.as_ref().expect("llm").providers[0]
            .effective_upstream_auth_mode(config.auth.upstream_auth_mode),
        UpstreamAuthMode::Static
    );
    assert_valid(&config);

    let mut llm = native_llm_config();
    llm.providers[0].auth.headers = BTreeMap::from([(
        "x-UpStReAm-ApI-kEy".to_string(),
        "env:UPSTREAM_API_KEY".to_string(),
    )])
    .into();
    assert_valid(&config_with(llm));

    let mut llm = native_llm_config();
    llm.providers[0].auth.headers = BTreeMap::from([(
        CORPORATE_HEADER.to_string(),
        "file:/run/secrets/upstream-api-key".to_string(),
    )])
    .into();
    assert_valid(&config_with(llm));

    let mut llm = valid_llm_config();
    llm.providers[0].auth.api_key = String::new();
    llm.providers[0].auth.headers = BTreeMap::from([(
        "x-api-key".to_string(),
        "env:OPENAI_API_KEY".to_string(),
    )])
    .into();
    assert_valid(&config_with(llm));

    let mut llm = native_llm_config();
    llm.providers[0].upstream_path = Some("/v1/custom/responses".to_string());
    assert_valid(&config_with(llm));

    let mut llm = native_llm_config();
    llm.providers[0].base_url = "https://codex.example/backend-api/codex".to_string();
    llm.providers[0].auth.headers = BTreeMap::new().into();
    assert_valid(&config_with(llm));

    let mut llm = native_llm_config();
    llm.providers[0]
        .auth
        .headers
        .insert("X-Additional-Header".to_string(), "env:ADDITIONAL_HEADER".to_string());
    assert_valid(&config_with(llm));
}

#[test]
fn codex_config_static_accepts_explicit_and_inherited_modes() {
    assert_valid(&config_with(static_native_llm_config()));

    let mut config = config_with(static_native_llm_config());
    config.auth.upstream_auth_mode = UpstreamAuthMode::Passthrough;
    assert_valid(&config);

    let mut config = config_with(static_native_llm_config());
    config.auth.upstream_auth_mode = UpstreamAuthMode::Static;
    config.llm.as_mut().expect("llm").providers[0].upstream_auth_mode = None;
    assert_valid(&config);

    for key_ref in ["env:POOL_API_KEY", "file:/run/secrets/pool-api-key"] {
        let mut llm = static_native_llm_config();
        llm.providers[0].auth.api_key = key_ref.to_string();
        assert_valid(&config_with(llm));
    }

    let mut llm = static_native_llm_config();
    llm.providers[0].auth.headers = BTreeMap::from([(
        "x-UpStReAm-ApI-kEy".to_string(),
        "env:UPSTREAM_API_KEY".to_string(),
    )])
    .into();
    llm.providers[0]
        .auth
        .headers
        .insert("X-Extra-Static".to_string(), "file:/run/secrets/extra".to_string());
    llm.providers[0].base_url = "http://127.0.0.1:8080/backend-api/codex".to_string();
    assert_valid(&config_with(llm));

    let mut llm = static_native_llm_config();
    llm.providers[0].auth.headers = BTreeMap::new().into();
    llm.providers[0].base_url = "https://codex.example/backend-api/codex".to_string();
    assert_valid(&config_with(llm));
}

#[test]
fn codex_config_static_rejects_missing_key_and_passthrough_leftovers() {
    let mut llm = static_native_llm_config();
    llm.providers[0].auth = serde_yaml::from_str(
        "headers:\n  X-Upstream-Api-Key: env:UPSTREAM_API_KEY\n",
    )
    .expect("auth without api_key field deserializes");
    assert_issue(
        &config_with(llm),
        "llm.providers[0].auth.api_key",
        "must be configured when codex_passthrough=true",
    );

    for api_key in [String::new(), "   ".to_string()] {
        let mut llm = static_native_llm_config();
        llm.providers[0].auth.api_key = api_key;
        assert_issue(
            &config_with(llm),
            "llm.providers[0].auth.api_key",
            "must be configured when codex_passthrough=true",
        );
    }

    for api_key in [
        format!("literal-{SECRET_SENTINEL}"),
        "env:".to_string(),
        "file:".to_string(),
    ] {
        let mut llm = static_native_llm_config();
        llm.providers[0].auth.api_key = api_key;
        assert_issue(
            &config_with(llm),
            "llm.providers[0].auth.api_key",
            "must use env:VAR or file:/path format",
        );
    }

    let mut llm = static_native_llm_config();
    llm.providers[0].auth.headers = BTreeMap::from([
        (CORPORATE_HEADER.to_string(), "env:FIRST_KEY".to_string()),
        ("x-upstream-api-key".to_string(), "env:SECOND_KEY".to_string()),
    ])
    .into();
    assert_issue(
        &config_with(llm),
        "llm.providers[0].auth.headers.x-upstream-api-key",
        "must not duplicate another header name case-insensitively",
    );

    let mut llm = static_native_llm_config();
    llm.providers[0].auth.headers =
        BTreeMap::from([(CORPORATE_HEADER.to_string(), SECRET_SENTINEL.to_string())]).into();
    assert_issue(
        &config_with(llm),
        "llm.providers[0].auth.headers.X-Upstream-Api-Key",
        "must use env:VAR or file:/path format",
    );

    for (name, fragment) in [
        ("ChatGpt-Account-Id", "must not configure a static Chatgpt-Account-Id header"),
        ("Authorization", "must not override a reserved or hop-by-hop header"),
        ("Proxy-Authorization", "must not override a reserved or hop-by-hop header"),
        ("x-POKROV-api-key", "must not configure the gateway key header"),
    ] {
        let mut llm = static_native_llm_config();
        llm.providers[0]
            .auth
            .headers
            .insert(name.to_string(), format!("env:{SECRET_SENTINEL}"));
        assert_issue(
            &config_with(llm),
            &format!("llm.providers[0].auth.headers.{name}"),
            fragment,
        );
    }

    let mut config = config_with(static_native_llm_config());
    config.auth.upstream_auth_mode = UpstreamAuthMode::Static;
    config.auth.allow_single_bearer_passthrough = true;
    assert_issue(
        &config,
        "auth.allow_single_bearer_passthrough",
        "must be false when auth.upstream_auth_mode is not passthrough",
    );

    let mut config = config_with(static_native_llm_config());
    config.auth.upstream_auth_mode = UpstreamAuthMode::Passthrough;
    config.auth.allow_single_bearer_passthrough = true;
    assert_valid(&config);
}

// Dual-mode native claim rules are covered in a submodule to keep file size bounded.
#[path = "codex_dual_mode_tests.rs"]
mod dual_mode_tests;
