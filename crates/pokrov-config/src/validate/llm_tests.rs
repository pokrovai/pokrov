use std::{collections::BTreeMap, path::Path};

use super::{valid_config, valid_llm_config};
use crate::{
    model::LlmRouteConfig,
    validate::validate_runtime_config,
};

#[test]
fn accepts_valid_llm_configuration() {
    let mut config = valid_config();
    config.llm = Some(valid_llm_config());

    validate_runtime_config(&config, Path::new("config.yaml"))
        .expect("llm configuration should be valid");
}

#[test]
fn accepts_llm_provider_timeout_up_to_ten_minutes() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.providers[0].timeout_ms = 360_000;
    config.llm = Some(llm);

    validate_runtime_config(&config, Path::new("config.yaml"))
        .expect("long streaming deadline should be valid");
}

#[test]
fn rejects_llm_provider_timeout_above_ten_minutes() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.providers[0].timeout_ms = 600_001;
    config.llm = Some(llm);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("excessive provider timeout should fail validation");
    assert!(error.to_string().contains("100..=600000"));
}

#[test]
fn accepts_llm_provider_without_auth_api_key() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.providers[0].auth.api_key = String::new();
    config.llm = Some(llm);

    validate_runtime_config(&config, Path::new("config.yaml"))
        .expect("llm provider without auth.api_key should be valid");
}

#[test]
fn accepts_llm_provider_with_header_only_auth() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.providers[0].auth.api_key = String::new();
    llm.providers[0].auth.headers =
        BTreeMap::from([("x-api-key".to_string(), "env:OPENAI_API_KEY".to_string())]).into();
    config.llm = Some(llm);

    validate_runtime_config(&config, Path::new("config.yaml"))
        .expect("header-only provider auth must be valid without api_key");
}

#[test]
fn rejects_llm_provider_with_invalid_auth_api_key_format() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.providers[0].auth.api_key = "plaintext".to_string();
    config.llm = Some(llm);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("llm provider auth.api_key with invalid format must fail validation");
    assert!(error.to_string().contains("llm.providers[0].auth.api_key"));
    assert!(error.to_string().contains("must use env:VAR or file:/path format when provided"));
}

#[test]
fn accepts_llm_provider_with_valid_auth_headers() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.providers[0].auth.headers = BTreeMap::from([
        ("x-api-key".to_string(), "env:OPENAI_API_KEY".to_string()),
        ("anthropic-version".to_string(), "file:/run/secrets/anthropic-version".to_string()),
    ])
    .into();
    config.llm = Some(llm);

    validate_runtime_config(&config, Path::new("config.yaml"))
        .expect("llm provider auth headers with valid names and references should be valid");
}

#[test]
fn rejects_llm_provider_auth_header_with_plaintext_value() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.providers[0].auth.headers =
        BTreeMap::from([("x-api-key".to_string(), "plaintext".to_string())]).into();
    config.llm = Some(llm);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("plaintext provider auth header value must fail validation");
    assert!(error.to_string().contains("llm.providers[0].auth.headers.x-api-key"));
    assert!(error.to_string().contains("must use env:VAR or file:/path format"));
}

#[test]
fn rejects_llm_provider_auth_header_with_invalid_name() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.providers[0].auth.headers =
        BTreeMap::from([("bad header".to_string(), "env:OPENAI_API_KEY".to_string())]).into();
    config.llm = Some(llm);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("non-token provider auth header name must fail validation");
    assert!(error.to_string().contains("llm.providers[0].auth.headers.bad header"));
    assert!(error.to_string().contains("must be a valid HTTP header token name"));
}

#[test]
fn rejects_llm_provider_auth_header_with_reserved_name() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.providers[0].auth.headers =
        BTreeMap::from([("Authorization".to_string(), "env:OPENAI_API_KEY".to_string())]).into();
    config.llm = Some(llm);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("reserved provider auth header name must fail validation");
    assert!(error.to_string().contains("llm.providers[0].auth.headers.Authorization"));
    assert!(error.to_string().contains("must not override a reserved or hop-by-hop header"));
}

#[test]
fn rejects_llm_provider_auth_header_with_proxy_authorization_name() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.providers[0].auth.headers =
        BTreeMap::from([("Proxy-Authorization".to_string(), "env:OPENAI_API_KEY".to_string())])
            .into();
    config.llm = Some(llm);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("proxy-authorization provider auth header name must fail validation");
    assert!(error.to_string().contains("llm.providers[0].auth.headers.Proxy-Authorization"));
    assert!(error.to_string().contains("must not override a reserved or hop-by-hop header"));
}

#[test]
fn rejects_llm_provider_auth_headers_duplicated_case_insensitively() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.providers[0].auth.headers = BTreeMap::from([
        ("x-api-key".to_string(), "env:OPENAI_API_KEY".to_string()),
        ("X-Api-Key".to_string(), "env:OPENAI_API_KEY".to_string()),
    ])
    .into();
    config.llm = Some(llm);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("case-insensitive duplicate provider auth header names must fail");
    assert!(error
        .to_string()
        .contains("must not duplicate another header name case-insensitively"));
}

#[test]
fn rejects_llm_provider_with_unknown_profile_id() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.providers[0].profile_id = Some("unknown".to_string());
    config.llm = Some(llm);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("llm provider profile_id with unknown value must fail validation");
    assert!(error.to_string().contains("llm.providers[0].profile_id"));
    assert!(error.to_string().contains("must be one of minimal|strict|custom"));
}

#[test]
fn rejects_route_bound_to_disabled_provider() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.providers[0].enabled = false;
    config.llm = Some(llm);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("llm configuration should fail validation");

    assert!(error.to_string().contains("must reference an existing enabled provider"));
}

#[test]
fn rejects_duplicate_enabled_model_routes() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.routes.push(LlmRouteConfig {
        model: "gpt-4o-mini".to_string(),
        provider_id: "openai".to_string(),
        aliases: Vec::new(),
        output_sanitization: Some(false),
        guards: None,
        guard_carrier: None,
        enabled: true,
    });
    config.llm = Some(llm);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("duplicate enabled routes must fail validation");

    assert!(error.to_string().contains("must map to at most one enabled route"));
}

#[test]
fn rejects_invalid_stream_sanitization_buffer_size() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.defaults.stream_sanitization_max_buffer_bytes = 32;
    config.llm = Some(llm);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("invalid stream sanitization buffer size must fail validation");

    assert!(error.to_string().contains("must be in range 1024..=16777216"));
}

#[test]
fn rejects_invalid_llm_provider_upstream_path() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.providers[0].upstream_path = Some("chat/completions".to_string());
    config.llm = Some(llm);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("provider upstream_path without leading slash must fail validation");
    assert!(error.to_string().contains("llm.providers[0].upstream_path"));
}

#[test]
fn rejects_non_normalized_llm_provider_upstream_path() {
    for upstream_path in [
        "/chat/completions/",
        "/../../v1/chat/completions",
        "/chat//completions",
        "/chat/completions?x=1",
    ] {
        let mut config = valid_config();
        let mut llm = valid_llm_config();
        llm.providers[0].upstream_path = Some(upstream_path.to_string());
        config.llm = Some(llm);

        let error = validate_runtime_config(&config, Path::new("config.yaml"))
            .expect_err("non-normalized provider upstream_path must fail validation");
        assert!(error.to_string().contains("llm.providers[0].upstream_path"));
    }
}

#[test]
fn rejects_route_alias_longer_than_model_limit() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.routes[0].aliases = vec!["a".repeat(129)];
    config.llm = Some(llm);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("alias longer than 128 chars must fail validation");
    assert!(error.to_string().contains("llm.routes[0].aliases[0]"));
}

#[test]
fn rejects_alias_conflict_after_normalization() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.routes.push(LlmRouteConfig {
        model: "gpt-4.1-mini".to_string(),
        provider_id: "openai".to_string(),
        aliases: vec!["OPENAI/GPT-4O-MINI".to_string()],
        output_sanitization: Some(false),
        guards: None,
        guard_carrier: None,
        enabled: true,
    });
    config.llm = Some(llm);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("alias collision with canonical model must fail validation");
    assert!(error.to_string().contains("alias_conflict_after_normalization"));
}

#[test]
fn accepts_prefix_wildcard_route() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.routes[0] = LlmRouteConfig {
        model: "zai/*".to_string(),
        provider_id: "openai".to_string(),
        aliases: Vec::new(),
        output_sanitization: Some(false),
        guards: None,
        guard_carrier: None,
        enabled: true,
    };
    config.llm = Some(llm);

    validate_runtime_config(&config, Path::new("config.yaml"))
        .expect("trailing prefix wildcard should be valid");
}

#[test]
fn accepts_bare_star_wildcard_route() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.routes[0] = LlmRouteConfig {
        model: "*".to_string(),
        provider_id: "openai".to_string(),
        aliases: Vec::new(),
        output_sanitization: Some(false),
        guards: None,
        guard_carrier: None,
        enabled: true,
    };
    config.llm = Some(llm);

    validate_runtime_config(&config, Path::new("config.yaml"))
        .expect("bare star wildcard should be valid");
}

#[test]
fn rejects_wildcard_star_outside_trailing_position() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.routes[0] = LlmRouteConfig {
        model: "za*i".to_string(),
        provider_id: "openai".to_string(),
        aliases: Vec::new(),
        output_sanitization: Some(false),
        guards: None,
        guard_carrier: None,
        enabled: true,
    };
    config.llm = Some(llm);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("mid-pattern wildcard must fail validation");
    assert!(error.to_string().contains("llm.routes[0].model"));
    assert!(error
        .to_string()
        .contains("wildcard model must be a single trailing '*' with no interior '*' or whitespace before it"));
}

#[test]
fn rejects_wildcard_whitespace_before_trailing_star() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.routes[0] = LlmRouteConfig {
        model: "zai/ *".to_string(),
        provider_id: "openai".to_string(),
        aliases: Vec::new(),
        output_sanitization: Some(false),
        guards: None,
        guard_carrier: None,
        enabled: true,
    };
    config.llm = Some(llm);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("whitespace before the wildcard star must fail validation");
    assert!(error.to_string().contains("llm.routes[0].model"));
    assert!(error
        .to_string()
        .contains("wildcard model must be a single trailing '*' with no interior '*' or whitespace before it"));
}

#[test]
fn rejects_exact_aliases_on_wildcard_route() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.routes[0] = LlmRouteConfig {
        model: "zai/*".to_string(),
        provider_id: "openai".to_string(),
        aliases: vec!["glm-5.4".to_string()],
        output_sanitization: Some(false),
        guards: None,
        guard_carrier: None,
        enabled: true,
    };
    config.llm = Some(llm);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("exact aliases on a wildcard route must fail validation");
    assert!(error.to_string().contains("llm.routes[0].aliases[0]"));
    assert!(error.to_string().contains("wildcard routes accept only prefix aliases ending in '*'"));
}

#[test]
fn rejects_duplicate_wildcard_patterns_after_normalization() {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.routes = vec![
        LlmRouteConfig {
            model: "zai/*".to_string(),
            provider_id: "openai".to_string(),
            aliases: Vec::new(),
            output_sanitization: Some(false),
            guards: None,
            guard_carrier: None,
            enabled: true,
        },
        LlmRouteConfig {
            model: "ZAI/*".to_string(),
            provider_id: "openai".to_string(),
            aliases: Vec::new(),
            output_sanitization: Some(false),
            guards: None,
            guard_carrier: None,
            enabled: true,
        },
    ];
    config.llm = Some(llm);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("duplicate wildcard patterns must fail validation");
    assert!(error.to_string().contains("llm.routes[1].model"));
    assert!(error.to_string().contains("must map to at most one enabled wildcard route"));
}
