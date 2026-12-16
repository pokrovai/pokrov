use std::{collections::BTreeMap, path::Path};

use super::{valid_config, valid_llm_config};
use crate::{
    model::{
        LlmProviderAuthConfig, LlmProviderConfig, LlmRouteConfig, RuntimeConfig, UpstreamAuthMode,
    },
    validate::validate_runtime_config,
};

fn route(model: &str, aliases: &[&str]) -> LlmRouteConfig {
    route_for(model, "openai", aliases)
}

fn route_for(model: &str, provider_id: &str, aliases: &[&str]) -> LlmRouteConfig {
    LlmRouteConfig {
        model: model.to_string(),
        provider_id: provider_id.to_string(),
        aliases: aliases.iter().map(|alias| alias.to_string()).collect(),
        output_sanitization: Some(false),
        guards: None,
        guard_carrier: None,
        enabled: true,
    }
}

fn config_with_routes(routes: Vec<LlmRouteConfig>) -> RuntimeConfig {
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.routes = routes;
    config.llm = Some(llm);
    config
}

fn native_provider(id: &str, mode: UpstreamAuthMode) -> LlmProviderConfig {
    let api_key = match mode {
        UpstreamAuthMode::Static => "env:UPSTREAM_API_KEY".to_string(),
        UpstreamAuthMode::Passthrough => String::new(),
    };
    LlmProviderConfig {
        id: id.to_string(),
        base_url: "https://upstream.example/v1".to_string(),
        profile_id: None,
        upstream_path: Some("/responses".to_string()),
        codex_passthrough: true,
        upstream_auth_mode: Some(mode),
        auth: LlmProviderAuthConfig { api_key, headers: BTreeMap::new().into() },
        timeout_ms: 30_000,
        retry_budget: 1,
        guards: None,
        guard_carrier: None,
        enabled: true,
    }
}

fn assert_issue(config: &RuntimeConfig, field: &str, fragment: &str) {
    let rendered = validate_runtime_config(config, Path::new("config.yaml"))
        .expect_err("configuration must fail validation")
        .to_string();
    assert!(rendered.contains(field), "expected field {field:?} in: {rendered}");
    assert!(rendered.contains(fragment), "expected {fragment:?} in: {rendered}");
}

fn assert_valid(config: &RuntimeConfig) {
    validate_runtime_config(config, Path::new("config.yaml"))
        .unwrap_or_else(|error| panic!("configuration should be valid: {error}"));
}

#[test]
fn llm_route_prefix_aliases_require_wildcard_model() {
    for alias in ["pool/*", "pool/gpt-*", "*"] {
        assert_issue(
            &config_with_routes(vec![route("gpt-4o-mini", &[alias])]),
            "llm.routes[0].aliases[0]",
            "prefix aliases ending in '*' require a wildcard route model",
        );
    }

    assert_issue(
        &config_with_routes(vec![route("zai/*", &["glm-5.4"])]),
        "llm.routes[0].aliases[0]",
        "wildcard routes accept only prefix aliases ending in '*'",
    );

    for (model, alias) in [
        ("zai/*", "pool/*"),
        ("gpt-*", "pool/gpt-*"),
        ("zai/*", "*"),
        ("*", "pool/*"),
        ("*", "pool/gpt-*"),
    ] {
        assert_valid(&config_with_routes(vec![route(model, &[alias])]));
    }
}

#[test]
fn llm_route_prefix_aliases_reject_bad_shapes() {
    for bad_alias in ["za*i", "pool/**", "pool/*x", "pool/ *"] {
        assert_issue(
            &config_with_routes(vec![route("zai/*", &[bad_alias])]),
            "llm.routes[0].aliases[0]",
            "prefix alias must be a single trailing '*' with no interior '*' or whitespace before it",
        );
        assert_issue(
            &config_with_routes(vec![route("gpt-4o-mini", &[bad_alias])]),
            "llm.routes[0].aliases[0]",
            "prefix alias must be a single trailing '*' with no interior '*' or whitespace before it",
        );
    }
}

#[test]
fn llm_route_prefix_aliases_share_wildcard_uniqueness() {
    // An alias prefix collides with another route's model wildcard.
    assert_issue(
        &config_with_routes(vec![route("pool/*", &[]), route("other/*", &["POOL/*"])]),
        "llm.routes[1].aliases[0]",
        "must map to at most one enabled wildcard route",
    );

    // Alias prefixes from different routes collide case-insensitively.
    assert_issue(
        &config_with_routes(vec![
            route("a/*", &["pool/gpt-*"]),
            route("b/*", &["POOL/GPT-*"]),
        ]),
        "llm.routes[1].aliases[0]",
        "must map to at most one enabled wildcard route",
    );

    // An alias prefix cannot duplicate its own route model prefix.
    assert_issue(
        &config_with_routes(vec![route("zai/*", &["ZAI/*"])]),
        "llm.routes[0].aliases[0]",
        "must map to at most one enabled wildcard route",
    );

    // Distinct alias prefixes on one wildcard route are independent claims.
    assert_valid(&config_with_routes(vec![route("gpt-*", &["pool/gpt-*", "alt/gpt-*"])]));

    // Native static and passthrough slots may each claim the same alias prefix.
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.providers = vec![
        native_provider("native-static", UpstreamAuthMode::Static),
        native_provider("native-passthrough", UpstreamAuthMode::Passthrough),
    ];
    llm.routes = vec![
        route_for("static/*", "native-static", &["shared/model-*"]),
        route_for("passthrough/*", "native-passthrough", &["SHARED/MODEL-*"]),
    ];
    config.llm = Some(llm);
    assert_valid(&config);

    // Two claims in the same native slot collide with the existing message.
    let mut config = valid_config();
    let mut llm = valid_llm_config();
    llm.providers = vec![
        native_provider("native-static", UpstreamAuthMode::Static),
        native_provider("native-static-2", UpstreamAuthMode::Static),
    ];
    llm.routes = vec![
        route_for("static-a/*", "native-static", &["shared/model-*"]),
        route_for("static-b/*", "native-static-2", &["SHARED/MODEL-*"]),
    ];
    config.llm = Some(llm);
    assert_issue(
        &config,
        "llm.routes[1].aliases[0]",
        "must map to at most one enabled wildcard route",
    );
}
