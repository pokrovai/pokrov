use std::collections::BTreeMap;

use pokrov_config::{
    model::{
        LlmConfig, LlmDefaultsConfig, LlmProviderAuthConfig, LlmProviderConfig, LlmRouteConfig,
    },
    UpstreamAuthMode,
};

use super::{select_upstream_credential, ModelCatalogKind, ProviderRouteTable};
use crate::types::{RouteMatchKind, UpstreamCredentialOrigin};

fn provider_config(
    id: &str,
    codex_passthrough: bool,
    upstream_path: Option<&str>,
    upstream_auth_mode: Option<UpstreamAuthMode>,
    api_key: &str,
    headers: &[(&str, &str)],
) -> LlmProviderConfig {
    LlmProviderConfig {
        id: id.to_string(),
        base_url: if codex_passthrough {
            format!("https://{id}.example/v1")
        } else {
            format!("http://127.0.0.1:9/{id}")
        },
        profile_id: None,
        upstream_path: upstream_path.map(str::to_string),
        codex_passthrough,
        upstream_auth_mode,
        auth: LlmProviderAuthConfig {
            api_key: api_key.to_string(),
            headers: headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect::<BTreeMap<_, _>>()
                .into(),
        },
        timeout_ms: 1_000,
        retry_budget: 0,
        guards: None,
        guard_carrier: None,
        enabled: true,
    }
}

fn route_config(model: &str, provider_id: &str, aliases: &[&str]) -> LlmRouteConfig {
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

fn build_table(
    providers: Vec<LlmProviderConfig>,
    routes: Vec<LlmRouteConfig>,
    keys: BTreeMap<String, String>,
    headers: BTreeMap<String, BTreeMap<String, String>>,
) -> ProviderRouteTable {
    let config = LlmConfig {
        providers,
        routes,
        defaults: LlmDefaultsConfig {
            profile_id: "strict".to_string(),
            output_sanitization: false,
            guards: None,
            stream_sanitization_max_buffer_bytes: 1024 * 1024,
        },
        prompt_guards: None,
    };
    ProviderRouteTable::from_config(&config, &keys, &headers)
        .expect("mixed route table should build from valid config")
}

fn resolved_headers(
    provider_id: &str,
    header_name: &str,
    header_value: &str,
) -> BTreeMap<String, BTreeMap<String, String>> {
    BTreeMap::from([(
        provider_id.to_string(),
        BTreeMap::from([(header_name.to_string(), header_value.to_string())]),
    )])
}

#[test]
fn codex_routing_isolates_exact_alias_and_wildcard() {
    let providers = vec![
        provider_config(
            "codex",
            true,
            None,
            Some(UpstreamAuthMode::Passthrough),
            "",
            &[("X-Upstream-Api-Key", "env:UPSTREAM_API_KEY")],
        ),
        provider_config(
            "codex-custom",
            true,
            Some("/custom/responses"),
            Some(UpstreamAuthMode::Passthrough),
            "",
            &[("X-Upstream-Api-Key", "env:UPSTREAM_API_KEY")],
        ),
        provider_config(
            "openai",
            false,
            None,
            None,
            "env:OPENAI_API_KEY",
            &[],
        ),
    ];
    let routes = vec![
        route_config("gpt-5.4", "codex", &["codex/gpt-5.4"]),
        route_config("gpt-custom", "codex-custom", &[]),
        route_config("Native/*", "codex", &[]),
        route_config("gpt-4o-mini", "openai", &["openai/gpt-4o-mini"]),
    ];
    let keys = BTreeMap::from([("openai".to_string(), "static-openai-key".to_string())]);
    let mut headers = resolved_headers("codex", "X-Upstream-Api-Key", "corporate-secret");
    headers.extend(resolved_headers("codex-custom", "X-Upstream-Api-Key", "custom-secret"));
    let table = build_table(providers, routes, keys, headers);

    assert!(table.routes_loaded());
    let catalog = table.model_catalog();
    assert_eq!(catalog.len(), 2, "native-only entries must stay out of the legacy catalog");
    assert_eq!(catalog[0].id, "gpt-4o-mini");
    assert_eq!(catalog[0].kind, ModelCatalogKind::Canonical);
    assert_eq!(catalog[1].id, "openai/gpt-4o-mini");
    assert_eq!(catalog[1].kind, ModelCatalogKind::Alias);

    let resolution =
        table.resolve_codex("req-1", "gpt-5.4", UpstreamAuthMode::Static).expect("native exact route should resolve");
    assert_eq!(resolution.provider_id, "codex");
    assert_eq!(resolution.canonical_model, "gpt-5.4");
    assert_eq!(resolution.match_kind, RouteMatchKind::Canonical);
    assert_eq!(resolution.matched_pattern, None);
    assert!(resolution.codex_passthrough);
    assert_eq!(resolution.upstream_auth_mode, Some(UpstreamAuthMode::Passthrough));
    assert_eq!(resolution.effective_auth_mode(UpstreamAuthMode::Static), UpstreamAuthMode::Passthrough);
    assert_eq!(resolution.effective_upstream_path, "/responses");
    let header = resolution
        .upstream_headers
        .get("x-upstream-api-key")
        .expect("resolved corporate header should be carried");
    assert_eq!(header.to_str().ok(), Some("corporate-secret"));
    assert!(header.is_sensitive());

    let alias = table
        .resolve_codex("req-2", "CODEX/GPT-5.4", UpstreamAuthMode::Static)
        .expect("native alias should resolve to the canonical route");
    assert_eq!(alias.provider_id, "codex");
    assert_eq!(alias.canonical_model, "gpt-5.4");
    assert_eq!(alias.match_kind, RouteMatchKind::Alias);
    assert!(alias.codex_passthrough);

    let wildcard = table
        .resolve_codex("req-3", "  Native/Model-X  ", UpstreamAuthMode::Static)
        .expect("native wildcard should resolve");
    assert_eq!(wildcard.provider_id, "codex");
    assert_eq!(wildcard.canonical_model, "Native/Model-X");
    assert_eq!(wildcard.match_kind, RouteMatchKind::Wildcard);
    assert_eq!(wildcard.matched_pattern.as_deref(), Some("Native/*"));
    assert_eq!(wildcard.effective_upstream_path, "/responses");
    assert!(wildcard.codex_passthrough);

    let custom = table
        .resolve_codex("req-4", "gpt-custom", UpstreamAuthMode::Static)
        .expect("explicit native upstream path should be preserved");
    assert_eq!(custom.effective_upstream_path, "/custom/responses");

    let ordinary = table
        .resolve("req-5", "gpt-4o-mini")
        .expect("ordinary exact route should resolve on ordinary endpoints");
    assert_eq!(ordinary.provider_id, "openai");
    assert!(!ordinary.codex_passthrough);
    assert_eq!(ordinary.upstream_auth_mode, None);
    assert_eq!(ordinary.effective_auth_mode(UpstreamAuthMode::Static), UpstreamAuthMode::Static);
    assert_eq!(ordinary.effective_upstream_path, "/chat/completions");

    for model in ["gpt-5.4", "CODEX/GPT-5.4", "Native/Model-X"] {
        let error = table
            .resolve("req-6", model)
            .expect_err("ordinary endpoints must never reach native-only providers");
        assert_eq!(error.code().as_str(), "model_not_routed");
    }

    let error = table
        .resolve_codex("req-7", "gpt-4o-mini", UpstreamAuthMode::Static)
        .expect_err("native resolution must never select ordinary providers");
    assert_eq!(error.code().as_str(), "model_not_routed");
}

#[test]
fn codex_routing_never_falls_through_a_mismatch() {
    let providers = vec![
        provider_config(
            "native",
            true,
            None,
            Some(UpstreamAuthMode::Passthrough),
            "",
            &[("X-Upstream-Api-Key", "env:UPSTREAM_API_KEY")],
        ),
        provider_config("ordinary", false, None, None, "env:OPENAI_API_KEY", &[]),
    ];
    let routes = vec![
        route_config("native-exact", "native", &[]),
        route_config("ordinary-exact", "ordinary", &[]),
        route_config("*", "ordinary", &[]),
        route_config("ordinary-*", "native", &[]),
        route_config("mixed/*", "ordinary", &[]),
        route_config("mixed/native-*", "native", &[]),
        route_config("ord/*", "native", &[]),
        route_config("ord/plain-*", "ordinary", &[]),
    ];
    let keys = BTreeMap::from([("ordinary".to_string(), "static-openai-key".to_string())]);
    let table = build_table(
        providers,
        routes,
        keys,
        resolved_headers("native", "X-Upstream-Api-Key", "corporate-secret"),
    );

    for model in ["native-exact", "mixed/native-1"] {
        let error = table
            .resolve("req-1", model)
            .expect_err("incompatible winning route must not fall through to a wildcard");
        assert_eq!(error.code().as_str(), "model_not_routed");
    }

    for model in ["ordinary-exact", "ord/plain-1", "mixed/ordinary-1"] {
        let error = table
            .resolve_codex("req-2", model, UpstreamAuthMode::Static)
            .expect_err("incompatible winning route must not fall through to a native wildcard");
        assert_eq!(error.code().as_str(), "model_not_routed");
    }

    let native = table
        .resolve_codex("req-3", "mixed/native-1", UpstreamAuthMode::Static)
        .expect("longest matching native wildcard should resolve");
    assert_eq!(native.provider_id, "native");
    assert_eq!(native.match_kind, RouteMatchKind::Wildcard);

    let ordinary = table
        .resolve("req-4", "ordinary-exact")
        .expect("exact ordinary route should resolve");
    assert_eq!(ordinary.provider_id, "ordinary");

    let raw_model = "never-configured-client-secret-model";
    let error = table
        .resolve_codex("req-5", raw_model, UpstreamAuthMode::Static)
        .expect_err("unknown native model must fail");
    assert_eq!(error.code().as_str(), "model_not_routed");
    assert!(
        !error.to_string().contains(raw_model),
        "unmatched native errors must use a fixed safe model label: {error}"
    );
}

#[test]
fn codex_routing_unresolved_headers_are_unavailable() {
    let providers = vec![
        provider_config(
            "codex-missing-header",
            true,
            None,
            Some(UpstreamAuthMode::Passthrough),
            "",
            &[("X-Upstream-Api-Key", "env:UPSTREAM_API_KEY")],
        ),
        provider_config(
            "codex-partial",
            true,
            None,
            Some(UpstreamAuthMode::Passthrough),
            "",
            &[
                ("X-Upstream-Api-Key", "env:UPSTREAM_API_KEY"),
                ("X-Extra-Header", "env:EXTRA_KEY"),
            ],
        ),
        provider_config(
            "codex-wildcard",
            true,
            None,
            Some(UpstreamAuthMode::Passthrough),
            "",
            &[("X-Upstream-Api-Key", "env:UPSTREAM_API_KEY")],
        ),
    ];
    let routes = vec![
        route_config("gpt-5.4", "codex-missing-header", &[]),
        route_config("partial-model", "codex-partial", &[]),
        route_config("*", "codex-wildcard", &[]),
    ];
    let mut headers = resolved_headers("codex-wildcard", "X-Upstream-Api-Key", "wildcard-key");
    headers.extend(BTreeMap::from([(
        "codex-partial".to_string(),
        BTreeMap::from([("X-Upstream-Api-Key".to_string(), "partial-key".to_string())]),
    )]));
    let table = build_table(providers, routes, BTreeMap::new(), headers);

    let error = table
        .resolve_codex("req-1", "gpt-5.4", UpstreamAuthMode::Static)
        .expect_err("unusable eligible winner must not retry another provider");
    assert_eq!(error.code().as_str(), "upstream_unavailable");
    assert_eq!(error.status_code(), http::StatusCode::SERVICE_UNAVAILABLE);
    assert!(error.is_route_unavailable());
    assert_eq!(error.provider_id(), Some("codex-missing-header"));

    let partial = table
        .resolve_codex("req-2", "partial-model", UpstreamAuthMode::Static)
        .expect_err("partially resolved native headers must leave the provider unavailable");
    assert!(partial.is_route_unavailable());
    assert_eq!(partial.provider_id(), Some("codex-partial"));

    let wildcard = table
        .resolve_codex("req-3", "other-model", UpstreamAuthMode::Static)
        .expect("healthy wildcard native provider should still resolve");
    assert_eq!(wildcard.provider_id, "codex-wildcard");

    let only_native = build_table(
        vec![provider_config(
            "codex-only",
            true,
            None,
            Some(UpstreamAuthMode::Passthrough),
            "",
            &[("X-Upstream-Api-Key", "env:UPSTREAM_API_KEY")],
        )],
        vec![route_config("gpt-5.4", "codex-only", &[])],
        BTreeMap::new(),
        resolved_headers("codex-only", "X-Upstream-Api-Key", "native-only-key"),
    );
    assert!(only_native.routes_loaded());
    assert!(only_native.model_catalog().is_empty());
    assert!(only_native.resolve_codex("req-4", "gpt-5.4", UpstreamAuthMode::Static).is_ok());
}

#[test]
fn codex_only_winner_does_not_override_legacy_preflight() {
    let providers = vec![
        provider_config(
            "codex",
            true,
            None,
            Some(UpstreamAuthMode::Passthrough),
            "",
            &[("X-Upstream-Api-Key", "env:UPSTREAM_API_KEY")],
        ),
        provider_config(
            "static-legacy",
            false,
            None,
            Some(UpstreamAuthMode::Static),
            "env:STATIC_KEY",
            &[],
        ),
    ];
    let routes = vec![
        route_config("gpt-5.4", "codex", &[]),
        route_config("gpt-4o-mini", "static-legacy", &[]),
    ];
    let keys = BTreeMap::from([("static-legacy".to_string(), "static-key".to_string())]);
    let table = build_table(
        providers,
        routes,
        keys,
        resolved_headers("codex", "X-Upstream-Api-Key", "corporate-secret"),
    );

    assert_eq!(
        table.upstream_auth_mode_for_model("gpt-5.4", UpstreamAuthMode::Static),
        UpstreamAuthMode::Static,
        "native-only winner must not drive legacy credential preflight"
    );
    assert_eq!(
        table.upstream_auth_mode_for_model("unknown-model", UpstreamAuthMode::Static),
        UpstreamAuthMode::Static
    );
    assert_eq!(
        table.upstream_auth_mode_for_model("gpt-4o-mini", UpstreamAuthMode::Passthrough),
        UpstreamAuthMode::Static,
        "legacy provider override still drives its own preflight"
    );
}

#[test]
fn provider_auth_override_selects_only_the_effective_credential() {
    let providers = vec![
        provider_config(
            "static-provider",
            false,
            None,
            Some(UpstreamAuthMode::Static),
            "env:STATIC_KEY",
            &[],
        ),
        provider_config(
            "passthrough-provider",
            false,
            None,
            Some(UpstreamAuthMode::Passthrough),
            "env:PASSTHROUGH_FALLBACK_KEY",
            &[],
        ),
        provider_config("inherit-provider", false, None, None, "env:INHERIT_KEY", &[]),
    ];
    let routes = vec![
        route_config("static-model", "static-provider", &[]),
        route_config("passthrough-model", "passthrough-provider", &[]),
        route_config("inherit-model", "inherit-provider", &[]),
    ];
    let keys = BTreeMap::from([
        ("static-provider".to_string(), "config-static-key".to_string()),
        ("passthrough-provider".to_string(), "config-fallback-key".to_string()),
        ("inherit-provider".to_string(), "config-inherit-key".to_string()),
    ]);
    let table = build_table(providers, routes, keys, BTreeMap::new());

    let static_route =
        table.resolve("req-1", "static-model").expect("static override route should resolve");
    assert_eq!(static_route.upstream_auth_mode, Some(UpstreamAuthMode::Static));
    assert_eq!(
        static_route.effective_auth_mode(UpstreamAuthMode::Passthrough),
        UpstreamAuthMode::Static
    );
    let selected = select_upstream_credential(
        UpstreamAuthMode::Passthrough,
        &static_route,
        Some("inbound-provider-token"),
    )
    .expect("static mode should use the configured credential");
    assert_eq!(selected.token, "config-static-key");
    assert_eq!(selected.origin, UpstreamCredentialOrigin::Config);

    let passthrough_route = table
        .resolve("req-2", "passthrough-model")
        .expect("passthrough override route should resolve");
    assert_eq!(passthrough_route.upstream_auth_mode, Some(UpstreamAuthMode::Passthrough));
    assert_eq!(
        passthrough_route.effective_auth_mode(UpstreamAuthMode::Static),
        UpstreamAuthMode::Passthrough
    );
    let selected = select_upstream_credential(
        UpstreamAuthMode::Static,
        &passthrough_route,
        Some("  request-oauth-token  "),
    )
    .expect("passthrough mode should use the request credential");
    assert_eq!(selected.token, "request-oauth-token");
    assert_eq!(selected.origin, UpstreamCredentialOrigin::Request);
    assert!(
        select_upstream_credential(UpstreamAuthMode::Static, &passthrough_route, None).is_none(),
        "passthrough mode must never fall back to a configured API key"
    );
    assert!(
        select_upstream_credential(UpstreamAuthMode::Static, &passthrough_route, Some("   "))
            .is_none(),
        "blank request credentials must not satisfy passthrough mode"
    );

    let inherit_route =
        table.resolve("req-3", "inherit-model").expect("inherited route should resolve");
    assert_eq!(inherit_route.upstream_auth_mode, None);
    assert_eq!(
        inherit_route.effective_auth_mode(UpstreamAuthMode::Static),
        UpstreamAuthMode::Static
    );
    assert_eq!(
        inherit_route.effective_auth_mode(UpstreamAuthMode::Passthrough),
        UpstreamAuthMode::Passthrough
    );
    let selected = select_upstream_credential(
        UpstreamAuthMode::Static,
        &inherit_route,
        Some("ignored-request-token"),
    )
    .expect("inherited static mode should use the configured credential");
    assert_eq!(selected.token, "config-inherit-key");
    assert_eq!(selected.origin, UpstreamCredentialOrigin::Config);
    let selected = select_upstream_credential(
        UpstreamAuthMode::Passthrough,
        &inherit_route,
        Some("inherited-request-token"),
    )
    .expect("inherited passthrough mode should use the request credential");
    assert_eq!(selected.token, "inherited-request-token");
    assert_eq!(selected.origin, UpstreamCredentialOrigin::Request);
    assert!(
        select_upstream_credential(UpstreamAuthMode::Passthrough, &inherit_route, None).is_none(),
        "inherited passthrough mode must not fall back to a configured API key"
    );
}
