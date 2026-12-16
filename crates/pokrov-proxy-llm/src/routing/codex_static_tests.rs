use std::collections::BTreeMap;

use pokrov_config::{model::LlmConfig, UpstreamAuthMode};
use serde_json::json;

use super::ProviderRouteTable;
use crate::errors::LLMProxyError;

const POOL_KEY: &str = "pool-static-secret-key-9f21";
const INHERITED_KEY: &str = "pool-inherited-secret-key-4b7c";
const CORPORATE_KEY: &str = "corporate-static-secret-7d3e";
const INHERITED_CORPORATE_KEY: &str = "inherited-corporate-secret-2a8f";

fn provider(id: &str, codex_passthrough: bool, mode: Option<&str>, key: &str, headers: &[(&str, &str)]) -> serde_json::Value {
    let mut auth = serde_json::Map::new();
    auth.insert("api_key".to_string(), json!(key));
    let header_map: serde_json::Map<String, serde_json::Value> = headers
        .iter()
        .map(|(name, value)| ((*name).to_string(), json!(value)))
        .collect();
    auth.insert("headers".to_string(), serde_json::Value::Object(header_map));
    let mut provider = json!({
        "id": id,
        "base_url": if codex_passthrough {
            "http://127.0.0.1:8080/backend-api/codex"
        } else {
            "http://127.0.0.1:9/ordinary"
        },
        "codex_passthrough": codex_passthrough,
        "auth": auth,
        "timeout_ms": 5000,
        "retry_budget": 0,
        "enabled": true
    });
    if let Some(mode) = mode {
        provider["upstream_auth_mode"] = json!(mode);
    }
    provider
}

fn route(model: &str, provider_id: &str, aliases: &[&str]) -> serde_json::Value {
    json!({
        "model": model,
        "provider_id": provider_id,
        "aliases": aliases,
        "output_sanitization": false,
        "enabled": true
    })
}

fn build_table(
    providers: Vec<serde_json::Value>,
    routes: Vec<serde_json::Value>,
    keys: &[(&str, &str)],
    headers: &[(&str, &str, &str)],
) -> ProviderRouteTable {
    let config: LlmConfig = serde_json::from_value(json!({
        "providers": providers,
        "routes": routes,
        "defaults": {
            "profile_id": "strict",
            "output_sanitization": false,
            "stream_sanitization_max_buffer_bytes": 1048576
        }
    }))
    .expect("static routing config deserializes");
    let keys = keys
        .iter()
        .map(|(id, key)| ((*id).to_string(), (*key).to_string()))
        .collect::<BTreeMap<_, _>>();
    let mut resolved_headers: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (id, name, value) in headers {
        resolved_headers
            .entry((*id).to_string())
            .or_default()
            .insert((*name).to_string(), (*value).to_string());
    }
    ProviderRouteTable::from_config(&config, &keys, &resolved_headers)
        .expect("static route table should build")
}

fn static_table() -> ProviderRouteTable {
    build_table(
        vec![
            provider(
                "pool-static",
                true,
                Some("static"),
                "env:POOL_API_KEY",
                &[("X-Upstream-Api-Key", "env:UPSTREAM_API_KEY")],
            ),
            provider(
                "pool-inherited",
                true,
                None,
                "file:/run/secrets/pool-api-key",
                &[("X-Upstream-Api-Key", "file:/run/secrets/upstream-api-key")],
            ),
            provider("ordinary", false, None, "env:OPENAI_API_KEY", &[]),
        ],
        vec![
            route("gpt-5.4", "pool-static", &["codex/gpt-5.4"]),
            route("inherited-model", "pool-inherited", &[]),
            route("team/*", "pool-inherited", &[]),
            route("team/deep/*", "pool-static", &[]),
            route("gpt-4o-mini", "ordinary", &[]),
        ],
        &[("pool-static", POOL_KEY), ("pool-inherited", INHERITED_KEY), ("ordinary", "ordinary-key")],
        &[
            ("pool-static", "X-Upstream-Api-Key", CORPORATE_KEY),
            ("pool-inherited", "X-Upstream-Api-Key", INHERITED_CORPORATE_KEY),
        ],
    )
}

#[test]
fn codex_routing_static_resolves_configured_key_and_headers() {
    let table = static_table();

    let resolution = table.resolve_codex("req-1", "gpt-5.4", UpstreamAuthMode::Static).expect("explicit static route resolves");
    assert_eq!(resolution.provider_id, "pool-static");
    assert_eq!(resolution.api_key.as_deref(), Some(POOL_KEY));
    let header = resolution
        .upstream_headers
        .get("x-upstream-api-key")
        .expect("configured corporate header is carried");
    assert_eq!(header.to_str().ok(), Some(CORPORATE_KEY));
    assert!(header.is_sensitive());
    assert_eq!(resolution.effective_upstream_path, "/responses");
    assert_eq!(
        resolution.effective_auth_mode(UpstreamAuthMode::Passthrough),
        UpstreamAuthMode::Static
    );
    assert_eq!(
        table.codex_auth_mode_for_model("gpt-5.4", UpstreamAuthMode::Passthrough, UpstreamAuthMode::Static),
        Some(UpstreamAuthMode::Static)
    );

    let alias = table
        .resolve_codex("req-2", "CODEX/GPT-5.4", UpstreamAuthMode::Static)
        .expect("case-normalized alias selects the static provider");
    assert_eq!(alias.provider_id, "pool-static");
    assert_eq!(alias.api_key.as_deref(), Some(POOL_KEY));
    assert_eq!(
        table.codex_auth_mode_for_model("CODEX/GPT-5.4", UpstreamAuthMode::Passthrough, UpstreamAuthMode::Static),
        Some(UpstreamAuthMode::Static)
    );

    let inherited = table
        .resolve_codex("req-3", "inherited-model", UpstreamAuthMode::Static)
        .expect("inherited static route resolves");
    assert_eq!(inherited.provider_id, "pool-inherited");
    assert_eq!(inherited.api_key.as_deref(), Some(INHERITED_KEY));
    let inherited_header = inherited
        .upstream_headers
        .get("x-upstream-api-key")
        .expect("inherited configured header is carried");
    assert_eq!(inherited_header.to_str().ok(), Some(INHERITED_CORPORATE_KEY));
    assert_eq!(
        inherited.effective_auth_mode(UpstreamAuthMode::Static),
        UpstreamAuthMode::Static
    );
    assert_eq!(
        table.codex_auth_mode_for_model("inherited-model", UpstreamAuthMode::Static, UpstreamAuthMode::Static),
        Some(UpstreamAuthMode::Static)
    );

    let longest = table
        .resolve_codex("req-4", "  Team/Deep/Model  ", UpstreamAuthMode::Static)
        .expect("longest wildcard selects the explicit static provider");
    assert_eq!(longest.provider_id, "pool-static");
    assert_eq!(
        table.codex_auth_mode_for_model("Team/Deep/Model", UpstreamAuthMode::Passthrough, UpstreamAuthMode::Static),
        Some(UpstreamAuthMode::Static)
    );
    let broader = table
        .resolve_codex("req-5", "team/other", UpstreamAuthMode::Static)
        .expect("broader wildcard selects the inherited static provider");
    assert_eq!(broader.provider_id, "pool-inherited");
    assert_eq!(
        table.codex_auth_mode_for_model("team/other", UpstreamAuthMode::Static, UpstreamAuthMode::Static),
        Some(UpstreamAuthMode::Static)
    );

    assert_eq!(
        table.codex_auth_mode_for_model("gpt-4o-mini", UpstreamAuthMode::Passthrough, UpstreamAuthMode::Static),
        None,
        "ordinary winner must not look like a native provider"
    );
    assert_eq!(table.codex_auth_mode_for_model("unknown-model", UpstreamAuthMode::Passthrough, UpstreamAuthMode::Static), None);

    let error = table
        .resolve("req-6", "gpt-5.4")
        .expect_err("legacy resolution must reject a native winner");
    assert_eq!(error.code().as_str(), "model_not_routed");
    let catalog_ids: Vec<&str> =
        table.model_catalog().iter().map(|entry| entry.id.as_str()).collect();
    assert_eq!(catalog_ids, vec!["gpt-4o-mini"]);
}

#[test]
fn codex_routing_static_missing_secret_fails_closed() {
    let table = build_table(
        vec![
            provider(
                "pool-missing-key",
                true,
                Some("static"),
                "env:POOL_API_KEY",
                &[("X-Upstream-Api-Key", "env:UPSTREAM_API_KEY")],
            ),
            provider(
                "pool-missing-header",
                true,
                Some("static"),
                "env:POOL_API_KEY",
                &[("X-Upstream-Api-Key", "env:UPSTREAM_API_KEY")],
            ),
            provider(
                "healthy-wildcard",
                true,
                Some("static"),
                "env:POOL_API_KEY",
                &[("X-Upstream-Api-Key", "env:UPSTREAM_API_KEY")],
            ),
        ],
        vec![
            route("exact-missing-key", "pool-missing-key", &[]),
            route("exact-missing-header", "pool-missing-header", &[]),
            route("*", "healthy-wildcard", &[]),
        ],
        &[("pool-missing-header", POOL_KEY), ("healthy-wildcard", POOL_KEY)],
        &[
            ("pool-missing-key", "X-Upstream-Api-Key", CORPORATE_KEY),
            ("healthy-wildcard", "X-Upstream-Api-Key", CORPORATE_KEY),
        ],
    );

    let missing_key = table
        .resolve_codex("req-1", "exact-missing-key", UpstreamAuthMode::Static)
        .expect_err("unresolved pool gateway key must fail closed");
    assert!(matches!(missing_key, LLMProxyError::RouteUnavailable { .. }));
    assert_eq!(missing_key.code().as_str(), "upstream_unavailable");
    assert_eq!(missing_key.status_code(), http::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(missing_key.provider_id(), Some("pool-missing-key"));
    assert!(missing_key.is_route_unavailable());
    assert_eq!(
        table.codex_auth_mode_for_model("exact-missing-key", UpstreamAuthMode::Passthrough, UpstreamAuthMode::Static),
        Some(UpstreamAuthMode::Static),
        "preflight still identifies the unavailable static winner"
    );

    let missing_header = table
        .resolve_codex("req-2", "exact-missing-header", UpstreamAuthMode::Static)
        .expect_err("unresolved corporate header must fail closed");
    assert!(matches!(missing_header, LLMProxyError::RouteUnavailable { .. }));
    assert_eq!(missing_header.status_code(), http::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(missing_header.provider_id(), Some("pool-missing-header"));
    assert_eq!(
        table.codex_auth_mode_for_model("exact-missing-header", UpstreamAuthMode::Passthrough, UpstreamAuthMode::Static),
        Some(UpstreamAuthMode::Static)
    );

    let healthy = table
        .resolve_codex("req-3", "unlisted-model", UpstreamAuthMode::Static)
        .expect("healthy broader wildcard still resolves");
    assert_eq!(healthy.provider_id, "healthy-wildcard");
    assert_eq!(healthy.api_key.as_deref(), Some(POOL_KEY));
}

#[test]
fn codex_routing_static_key_validation_trims_and_fails_closed() {
    let trimmed = build_table(
        vec![provider(
            "pool-trimmed",
            true,
            Some("static"),
            "env:POOL_API_KEY",
            &[("X-Upstream-Api-Key", "env:UPSTREAM_API_KEY")],
        )],
        vec![route("trimmed-model", "pool-trimmed", &[])],
        &[("pool-trimmed", " \t pool-trimmed-key \n ")],
        &[("pool-trimmed", "X-Upstream-Api-Key", CORPORATE_KEY)],
    );
    let resolution = trimmed
        .resolve_codex("req-trimmed", "trimmed-model", UpstreamAuthMode::Static)
        .expect("surrounding whitespace must be trimmed and the provider stays usable");
    assert_eq!(resolution.api_key.as_deref(), Some("pool-trimmed-key"));
    assert_eq!(resolution.provider_id, "pool-trimmed");

    for (id, invalid_key) in [
        ("newline", "bad\nkey"),
        ("del", "bad\u{7f}key"),
        ("nul", "bad\u{00}key"),
    ] {
        let table = build_table(
            vec![provider(
                "pool-invalid",
                true,
                Some("static"),
                "env:POOL_API_KEY",
                &[("X-Upstream-Api-Key", "env:UPSTREAM_API_KEY")],
            )],
            vec![route("invalid-model", "pool-invalid", &[])],
            &[("pool-invalid", invalid_key)],
            &[("pool-invalid", "X-Upstream-Api-Key", CORPORATE_KEY)],
        );
        let error = table
            .resolve_codex("req-invalid", "invalid-model", UpstreamAuthMode::Static)
            .expect_err("invalid resolved key must mark the provider unavailable");
        assert!(matches!(error, LLMProxyError::RouteUnavailable { .. }), "{id}");
        assert_eq!(error.code().as_str(), "upstream_unavailable", "{id}");
        assert_eq!(error.status_code(), http::StatusCode::SERVICE_UNAVAILABLE, "{id}");
        assert_eq!(error.provider_id(), Some("pool-invalid"), "{id}");
        assert_eq!(
            table.codex_auth_mode_for_model("invalid-model", UpstreamAuthMode::Passthrough, UpstreamAuthMode::Static),
            Some(UpstreamAuthMode::Static),
            "{id}: preflight still identifies the native winner"
        );
    }
}

#[test]
fn codex_routing_static_preflight_does_not_change_legacy_mode() {
    let table = build_table(
        vec![
            provider(
                "native-static",
                true,
                Some("static"),
                "env:POOL_API_KEY",
                &[("X-Upstream-Api-Key", "env:UPSTREAM_API_KEY")],
            ),
            provider(
                "native-passthrough",
                true,
                Some("passthrough"),
                "",
                &[("X-Upstream-Api-Key", "env:UPSTREAM_API_KEY")],
            ),
            provider("ordinary", false, None, "env:OPENAI_API_KEY", &[]),
        ],
        vec![
            route("native-static-model", "native-static", &[]),
            route("native-passthrough-model", "native-passthrough", &[]),
            route("ordinary-model", "ordinary", &[]),
        ],
        &[("native-static", POOL_KEY), ("ordinary", "ordinary-key")],
        &[
            ("native-static", "X-Upstream-Api-Key", CORPORATE_KEY),
            ("native-passthrough", "X-Upstream-Api-Key", CORPORATE_KEY),
        ],
    );

    assert_eq!(
        table.upstream_auth_mode_for_model("native-static-model", UpstreamAuthMode::Passthrough),
        UpstreamAuthMode::Passthrough,
        "native static winner must not alter legacy mode resolution"
    );
    assert_eq!(
        table.upstream_auth_mode_for_model("ordinary-model", UpstreamAuthMode::Passthrough),
        UpstreamAuthMode::Passthrough
    );
    assert_eq!(
        table.codex_auth_mode_for_model("native-static-model", UpstreamAuthMode::Passthrough, UpstreamAuthMode::Static),
        Some(UpstreamAuthMode::Static)
    );
    assert_eq!(table.codex_auth_mode_for_model("ordinary-model", UpstreamAuthMode::Passthrough, UpstreamAuthMode::Static), None);

    assert_eq!(
        table.upstream_auth_mode_for_model(
            "native-passthrough-model",
            UpstreamAuthMode::Static
        ),
        UpstreamAuthMode::Static,
        "native passthrough winner must not alter legacy mode resolution"
    );
    assert_eq!(
        table.upstream_auth_mode_for_model("ordinary-model", UpstreamAuthMode::Static),
        UpstreamAuthMode::Static
    );
    assert_eq!(
        table.codex_auth_mode_for_model("native-passthrough-model", UpstreamAuthMode::Static, UpstreamAuthMode::Static),
        Some(UpstreamAuthMode::Passthrough)
    );
    assert_eq!(table.codex_auth_mode_for_model("ordinary-model", UpstreamAuthMode::Static, UpstreamAuthMode::Static), None);
}
