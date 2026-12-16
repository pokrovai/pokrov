use super::{select_upstream_credential, ModelCatalogKind, ProviderRouteTable};
use crate::types::{RouteMatchKind, RouteResolution, UpstreamCredentialOrigin};
use pokrov_config::model::{
    GuardCarrier, LlmConfig, LlmDefaultsConfig, LlmProviderAuthConfig, LlmProviderConfig,
    LlmRouteConfig,
};
use pokrov_config::UpstreamAuthMode;
use std::collections::BTreeMap;
use std::sync::Arc;

fn llm_config() -> LlmConfig {
    LlmConfig {
        providers: vec![LlmProviderConfig {
            id: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            profile_id: None,
            upstream_path: Some("/chat/completions".to_string()),
            codex_passthrough: false,
            upstream_auth_mode: None,
            auth: LlmProviderAuthConfig {
                api_key: "env:OPENAI_API_KEY".to_string(),
                headers: BTreeMap::new().into(),
            },
            timeout_ms: 30000,
            retry_budget: 1,
            guards: None,
            guard_carrier: None,
            enabled: true,
        }],
        routes: vec![LlmRouteConfig {
            model: "gpt-4o-mini".to_string(),
            provider_id: "openai".to_string(),
            aliases: vec!["openai/gpt-4o-mini".to_string()],
            output_sanitization: Some(true),
            guards: None,
            guard_carrier: None,
            enabled: true,
        }],
        defaults: LlmDefaultsConfig {
            profile_id: "strict".to_string(),
            output_sanitization: false,
            guards: None,
            stream_sanitization_max_buffer_bytes: 1024 * 1024,
        },
        prompt_guards: None,
    }
}

fn route_record(model: &str, output_sanitization: Option<bool>) -> LlmRouteConfig {
    LlmRouteConfig {
        model: model.to_string(),
        provider_id: "openai".to_string(),
        aliases: Vec::new(),
        output_sanitization,
        guards: None,
        guard_carrier: None,
        enabled: true,
    }
}

fn provider(id: &str, api_key: &str) -> LlmProviderConfig {
    LlmProviderConfig {
        id: id.to_string(),
        base_url: format!("http://127.0.0.1:9/{id}"),
        profile_id: None,
        upstream_path: None,
        codex_passthrough: false,
        upstream_auth_mode: None,
        auth: LlmProviderAuthConfig {
            api_key: api_key.to_string(),
            headers: BTreeMap::new().into(),
        },
        timeout_ms: 1_000,
        retry_budget: 0,
        guards: None,
        guard_carrier: None,
        enabled: true,
    }
}

fn route_for(
    model: &str,
    provider_id: &str,
    aliases: Vec<String>,
    output_sanitization: Option<bool>,
) -> LlmRouteConfig {
    LlmRouteConfig {
        model: model.to_string(),
        provider_id: provider_id.to_string(),
        aliases,
        output_sanitization,
        guards: None,
        guard_carrier: None,
        enabled: true,
    }
}

fn table_with_routes(routes: Vec<LlmRouteConfig>) -> ProviderRouteTable {
    let mut config = llm_config();
    config.routes = routes;
    let keys = BTreeMap::from([("openai".to_string(), "test-key".to_string())]);
    ProviderRouteTable::from_config(&config, &keys, &BTreeMap::new())
        .expect("table should build from valid config")
}

#[test]
fn resolves_route_deterministically() {
    let config = llm_config();
    let keys = BTreeMap::from([("openai".to_string(), "test-key".to_string())]);
    let table = ProviderRouteTable::from_config(&config, &keys, &BTreeMap::new())
        .expect("table should build from valid config");

    let resolution =
        table.resolve("req-1", "gpt-4o-mini").expect("configured model should resolve");

    assert_eq!(resolution.provider_id, "openai");
    assert_eq!(resolution.match_kind, RouteMatchKind::Canonical);
    assert_eq!(resolution.matched_pattern, None);
    assert_eq!(resolution.canonical_model, "gpt-4o-mini");
    assert_eq!(resolution.effective_upstream_path, "/chat/completions");
    assert!(resolution.output_sanitization);
    assert_eq!(resolution.stream_sanitization_max_buffer_bytes, 1024 * 1024);
}

#[test]
fn resolves_alias_case_insensitively_to_canonical_route() {
    let config = llm_config();
    let keys = BTreeMap::from([("openai".to_string(), "test-key".to_string())]);
    let table = ProviderRouteTable::from_config(&config, &keys, &BTreeMap::new())
        .expect("table should build from valid config");

    let resolution =
        table.resolve("req-1", "OPENAI/GPT-4O-MINI").expect("alias should resolve");

    assert_eq!(resolution.match_kind, RouteMatchKind::Alias);
    assert_eq!(resolution.matched_pattern, None);
    assert_eq!(resolution.canonical_model, "gpt-4o-mini");
}

#[test]
fn returns_model_not_routed_when_model_is_missing() {
    let config = llm_config();
    let keys = BTreeMap::from([("openai".to_string(), "test-key".to_string())]);
    let table = ProviderRouteTable::from_config(&config, &keys, &BTreeMap::new())
        .expect("table should build from valid config");

    let error = table.resolve("req-2", "unknown-model").expect_err("unknown model should fail");

    assert_eq!(error.code().as_str(), "model_not_routed");
}

#[test]
fn returns_canonical_and_alias_entries_in_model_catalog() {
    let config = llm_config();
    let keys = BTreeMap::from([("openai".to_string(), "test-key".to_string())]);
    let table = ProviderRouteTable::from_config(&config, &keys, &BTreeMap::new())
        .expect("table should build from valid config");

    assert_eq!(table.model_catalog().len(), 2);
    assert_eq!(table.model_catalog()[0].kind, ModelCatalogKind::Canonical);
    assert_eq!(table.model_catalog()[1].kind, ModelCatalogKind::Alias);
}

#[test]
fn resolves_unlisted_model_via_wildcard_and_preserves_requested_model() {
    let table = table_with_routes(vec![route_record("zai/*", Some(false))]);

    let resolution = table
        .resolve("req-1", "  zai/glm-5.4  ")
        .expect("unlisted wildcard model should resolve");

    assert_eq!(resolution.canonical_model, "zai/glm-5.4");
    assert_eq!(resolution.match_kind, RouteMatchKind::Wildcard);
    assert_eq!(resolution.matched_pattern.as_deref(), Some("zai/*"));
    assert!(!resolution.output_sanitization);
}

#[test]
fn exact_route_wins_over_wildcard() {
    let table = table_with_routes(vec![
        route_record("gpt-4o-mini", Some(true)),
        route_record("*", Some(false)),
    ]);

    let resolution =
        table.resolve("req-1", "gpt-4o-mini").expect("exact route should resolve");

    assert_eq!(resolution.canonical_model, "gpt-4o-mini");
    assert_eq!(resolution.match_kind, RouteMatchKind::Canonical);
    assert!(resolution.output_sanitization);
}

#[test]
fn longest_wildcard_prefix_wins() {
    let table = table_with_routes(vec![
        route_record("zai/*", Some(false)),
        route_record("zai/glm-*", Some(true)),
        route_record("*", Some(false)),
    ]);

    let resolution =
        table.resolve("req-1", "zai/glm-5.4").expect("wildcard model should resolve");

    assert_eq!(resolution.canonical_model, "zai/glm-5.4");
    assert!(resolution.output_sanitization);
}

#[test]
fn bare_star_matches_any_unlisted_model() {
    let table = table_with_routes(vec![route_record("*", Some(true))]);

    let resolution =
        table.resolve("req-1", "vendor/unknown-model").expect("catch-all should match");

    assert_eq!(resolution.canonical_model, "vendor/unknown-model");
    assert!(resolution.output_sanitization);
}

#[test]
fn wildcard_only_table_reports_routes_loaded() {
    let table = table_with_routes(vec![route_record("zai/*", None)]);

    assert!(table.routes_loaded());
    assert!(table.model_catalog().is_empty());
}

#[test]
fn returns_model_not_routed_when_no_wildcard_matches() {
    let table = table_with_routes(vec![route_record("zai/*", None)]);

    let error = table
        .resolve("req-2", "gpt-4o-mini")
        .expect_err("model outside wildcard prefix should fail");

    assert_eq!(error.code().as_str(), "model_not_routed");
}

#[test]
fn selects_static_credential_from_route() {
    let route = RouteResolution {
        provider_id: "openai".to_string(),
        provider_profile_id: None,
        base_url: "https://api.openai.com/v1".to_string(),
        effective_upstream_path: "/chat/completions".to_string(),
        codex_passthrough: false,
        upstream_auth_mode: None,
        canonical_model: "gpt-4o-mini".to_string(),
        match_kind: RouteMatchKind::Canonical,
        matched_pattern: None,
        api_key: Some("static-key".to_string()),
        upstream_headers: Arc::new(http::HeaderMap::new()),
        timeout_ms: 30_000,
        retry_budget: 1,
        output_sanitization: true,
        guard_carrier: GuardCarrier::None,
        guard_plan: None,
        stream_sanitization_max_buffer_bytes: 1024,
    };

    let selected = select_upstream_credential(UpstreamAuthMode::Static, &route, None)
        .expect("static mode should always resolve");
    assert_eq!(selected.token, "static-key");
    assert_eq!(selected.origin, UpstreamCredentialOrigin::Config);
}

#[test]
fn selects_passthrough_credential_from_request() {
    let route = RouteResolution {
        provider_id: "openai".to_string(),
        provider_profile_id: None,
        base_url: "https://api.openai.com/v1".to_string(),
        effective_upstream_path: "/chat/completions".to_string(),
        codex_passthrough: false,
        upstream_auth_mode: None,
        canonical_model: "gpt-4o-mini".to_string(),
        match_kind: RouteMatchKind::Canonical,
        matched_pattern: None,
        api_key: Some("static-key".to_string()),
        upstream_headers: Arc::new(http::HeaderMap::new()),
        timeout_ms: 30_000,
        retry_budget: 1,
        output_sanitization: true,
        guard_carrier: GuardCarrier::None,
        guard_plan: None,
        stream_sanitization_max_buffer_bytes: 1024,
    };

    let selected = select_upstream_credential(
        UpstreamAuthMode::Passthrough,
        &route,
        Some(" provider-key "),
    )
    .expect("passthrough mode should use request credential");
    assert_eq!(selected.token, "provider-key");
    assert_eq!(selected.origin, UpstreamCredentialOrigin::Request);
}

#[test]
fn passthrough_returns_none_when_request_credential_is_missing() {
    let route = RouteResolution {
        provider_id: "openai".to_string(),
        provider_profile_id: None,
        base_url: "https://api.openai.com/v1".to_string(),
        effective_upstream_path: "/chat/completions".to_string(),
        codex_passthrough: false,
        upstream_auth_mode: None,
        canonical_model: "gpt-4o-mini".to_string(),
        match_kind: RouteMatchKind::Canonical,
        matched_pattern: None,
        api_key: Some("static-key".to_string()),
        upstream_headers: Arc::new(http::HeaderMap::new()),
        timeout_ms: 30_000,
        retry_budget: 1,
        output_sanitization: true,
        guard_carrier: GuardCarrier::None,
        guard_plan: None,
        stream_sanitization_max_buffer_bytes: 1024,
    };

    assert!(select_upstream_credential(UpstreamAuthMode::Passthrough, &route, None).is_none());
    assert!(
        select_upstream_credential(UpstreamAuthMode::Passthrough, &route, Some("  ")).is_none()
    );
}

#[test]
fn static_mode_allows_missing_config_credential() {
    let route = RouteResolution {
        provider_id: "local".to_string(),
        provider_profile_id: None,
        base_url: "http://localhost:1234/v1".to_string(),
        effective_upstream_path: "/chat/completions".to_string(),
        codex_passthrough: false,
        upstream_auth_mode: None,
        canonical_model: "local-model".to_string(),
        match_kind: RouteMatchKind::Canonical,
        matched_pattern: None,
        api_key: None,
        upstream_headers: Arc::new(http::HeaderMap::new()),
        timeout_ms: 30_000,
        retry_budget: 1,
        output_sanitization: true,
        guard_carrier: GuardCarrier::None,
        guard_plan: None,
        stream_sanitization_max_buffer_bytes: 1024,
    };

    assert!(select_upstream_credential(UpstreamAuthMode::Static, &route, None).is_none());
}

#[test]
fn applies_resolved_provider_headers_when_provider_is_usable() {
    let mut config = llm_config();
    config.providers[0]
        .auth
        .headers
        .insert("x-api-key".to_string(), "env:PROVIDER_HEADER_KEY".to_string());
    let keys = BTreeMap::from([("openai".to_string(), "test-key".to_string())]);
    let headers = BTreeMap::from([(
        "openai".to_string(),
        BTreeMap::from([("x-api-key".to_string(), "header-key".to_string())]),
    )]);

    let table = ProviderRouteTable::from_config(&config, &keys, &headers)
        .expect("table with resolved headers should build");
    let resolution =
        table.resolve("req-1", "gpt-4o-mini").expect("configured model should resolve");
    let header_value =
        resolution.upstream_headers.get("x-api-key").expect("configured header should be set");
    assert_eq!(header_value.to_str().ok(), Some("header-key"));
    assert!(header_value.is_sensitive(), "secret-backed header values must be sensitive");
    assert!(table.routes_loaded());
}

#[test]
fn partially_resolved_provider_headers_mark_provider_unavailable() {
    let mut config = llm_config();
    config.providers[0]
        .auth
        .headers
        .insert("x-api-key".to_string(), "env:PROVIDER_HEADER_KEY".to_string());
    config.providers[0]
        .auth
        .headers
        .insert("x-extra".to_string(), "env:PROVIDER_EXTRA_KEY".to_string());
    let keys = BTreeMap::from([("openai".to_string(), "test-key".to_string())]);
    // Only one of the two configured headers resolved; an extra
    // unconfigured entry must never be forwarded either.
    let headers = BTreeMap::from([(
        "openai".to_string(),
        BTreeMap::from([
            ("x-api-key".to_string(), "header-key".to_string()),
            ("x-unconfigured".to_string(), "extra-value".to_string()),
        ]),
    )]);

    let table = ProviderRouteTable::from_config(&config, &keys, &headers)
        .expect("partial resolved headers must not abort table construction");
    let error = table
        .resolve("req-1", "gpt-4o-mini")
        .expect_err("provider with a missing configured header must be unavailable");
    assert_eq!(error.code().as_str(), "upstream_unavailable");
    assert_eq!(error.status_code(), http::StatusCode::SERVICE_UNAVAILABLE);
    assert!(error.is_route_unavailable());
    assert!(!table.routes_loaded());
    assert!(table.model_catalog().is_empty());
}

#[test]
fn unresolved_provider_headers_mark_provider_unavailable() {
    let mut config = llm_config();
    config.providers[0]
        .auth
        .headers
        .insert("x-api-key".to_string(), "env:PROVIDER_HEADER_KEY".to_string());
    let keys = BTreeMap::from([("openai".to_string(), "test-key".to_string())]);

    let table = ProviderRouteTable::from_config(&config, &keys, &BTreeMap::new())
        .expect("table should build when a provider is unavailable");
    let error = table
        .resolve("req-1", "gpt-4o-mini")
        .expect_err("unavailable provider must not serve its routes");
    assert_eq!(error.code().as_str(), "upstream_unavailable");
    assert!(!table.routes_loaded());
    assert!(table.model_catalog().is_empty());
}

#[test]
fn invalid_resolved_header_value_marks_provider_unavailable() {
    let mut config = llm_config();
    config.providers[0]
        .auth
        .headers
        .insert("x-api-key".to_string(), "env:PROVIDER_HEADER_KEY".to_string());
    let keys = BTreeMap::from([("openai".to_string(), "test-key".to_string())]);
    let headers = BTreeMap::from([(
        "openai".to_string(),
        BTreeMap::from([("x-api-key".to_string(), "bad\nvalue".to_string())]),
    )]);

    let table = ProviderRouteTable::from_config(&config, &keys, &headers)
        .expect("invalid resolved header value must not abort table construction");
    let error = table
        .resolve("req-1", "gpt-4o-mini")
        .expect_err("provider with an invalid resolved header must be unavailable");
    assert_eq!(error.code().as_str(), "upstream_unavailable");
    assert!(!table.routes_loaded());
}

#[test]
fn unavailable_exact_and_alias_routes_do_not_fall_back_to_wildcard() {
    let mut config = llm_config();
    config.providers = vec![
        provider("openai", "env:OPENAI_API_KEY"),
        provider("local", ""),
    ];
    config.routes = vec![
        route_for(
            "gpt-4o-mini",
            "openai",
            vec!["openai/gpt-4o-mini".to_string()],
            Some(true),
        ),
        route_for("*", "local", Vec::new(), Some(false)),
    ];

    let table = ProviderRouteTable::from_config(&config, &BTreeMap::new(), &BTreeMap::new())
        .expect("table with mixed availability should build");

    assert!(table.routes_loaded(), "the local wildcard provider is usable");
    for model in ["gpt-4o-mini", "openai/gpt-4o-mini"] {
        let error = table
            .resolve("req-1", model)
            .expect_err("unavailable exact provider must win without wildcard fallback");
        assert_eq!(error.code().as_str(), "upstream_unavailable");
    }
    let resolution = table
        .resolve("req-1", "other-model")
        .expect("unrelated model should use the healthy wildcard provider");
    assert_eq!(resolution.provider_id, "local");
    assert_eq!(resolution.match_kind, RouteMatchKind::Wildcard);
}

#[test]
fn unavailable_longest_wildcard_does_not_fall_back_to_shorter() {
    let mut config = llm_config();
    config.providers = vec![
        provider("openai", "env:OPENAI_API_KEY"),
        provider("local", ""),
    ];
    config.routes = vec![
        route_for("zai/glm-*", "openai", Vec::new(), Some(true)),
        route_for("zai/*", "local", Vec::new(), Some(false)),
    ];

    let table = ProviderRouteTable::from_config(&config, &BTreeMap::new(), &BTreeMap::new())
        .expect("table with mixed availability should build");

    let error = table
        .resolve("req-1", "zai/glm-5.4")
        .expect_err("longest wildcard provider must win without fallback");
    assert_eq!(error.code().as_str(), "upstream_unavailable");
    let resolution =
        table.resolve("req-1", "zai/other").expect("shorter wildcard provider should serve");
    assert_eq!(resolution.provider_id, "local");
}

#[test]
fn all_unavailable_routes_report_not_loaded_and_empty_catalog() {
    let config = llm_config();
    let table = ProviderRouteTable::from_config(&config, &BTreeMap::new(), &BTreeMap::new())
        .expect("table with an unavailable provider should build");

    assert!(!table.routes_loaded());
    assert!(table.model_catalog().is_empty());
}

#[test]
fn audit_model_for_log_hides_wildcard_client_text() {
    let mut config = llm_config();
    config.providers = vec![
        provider("openai", "env:OPENAI_API_KEY"),
        provider("local", ""),
    ];
    config.routes = vec![
        route_for("gpt-4o-mini", "openai", Vec::new(), Some(true)),
        route_for("zai/*", "local", Vec::new(), Some(false)),
    ];
    let table = ProviderRouteTable::from_config(&config, &BTreeMap::new(), &BTreeMap::new())
        .expect("table should build");

    assert_eq!(
        table.audit_model_for_log("zai/secret-model"),
        "zai/*",
        "wildcard matches must not expose client text even when the provider is unavailable"
    );
    assert_eq!(table.audit_model_for_log("GPT-4O-MINI"), "GPT-4O-MINI");
    assert_eq!(table.audit_model_for_log("unmatched-model"), "unmatched-model");
}

#[test]
fn rejects_wildcard_route_with_whitespace_before_star() {
    let mut config = llm_config();
    config.routes = vec![route_record("zai/ *", Some(false))];
    let keys = BTreeMap::from([("openai".to_string(), "test-key".to_string())]);

    let error = ProviderRouteTable::from_config(&config, &keys, &BTreeMap::new())
        .expect_err("whitespace before the wildcard star must be rejected");
    assert_eq!(error.code().as_str(), "alias_conflict");
}
