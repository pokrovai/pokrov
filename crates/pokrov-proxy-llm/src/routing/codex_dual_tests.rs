use std::collections::BTreeMap;

use pokrov_config::{model::LlmConfig, UpstreamAuthMode};
use serde_json::json;

use super::ProviderRouteTable;
use crate::{
    errors::LLMProxyError,
    types::{RouteMatchKind, RouteResolution},
};

const STATIC_KEY: &str = "dual-static-secret-key-9f21";
const STATIC_HEADER: &str = "dual-static-header-secret-7d3e";
const PASSTHROUGH_HEADER: &str = "dual-passthrough-header-secret-5b1d";
const ORDINARY_KEY: &str = "dual-ordinary-secret-key-2a8f";
const HEADER_NAME: &str = "X-Dual-Api-Key";

const DUAL_KEYS: &[(&str, &str)] = &[("native-static", STATIC_KEY), ("ordinary", ORDINARY_KEY)];
const DUAL_HEADERS: &[(&str, &str, &str)] = &[
    ("native-static", HEADER_NAME, STATIC_HEADER),
    ("native-passthrough", HEADER_NAME, PASSTHROUGH_HEADER),
];

fn provider(
    id: &str,
    native: bool,
    mode: Option<&str>,
    api_key: &str,
    header: Option<&str>,
) -> serde_json::Value {
    let mut auth = serde_json::Map::new();
    auth.insert("api_key".to_string(), json!(api_key));
    if let Some(header) = header {
        auth.insert("headers".to_string(), json!({ HEADER_NAME: header }));
    }
    let mut provider = json!({
        "id": id,
        "base_url": if native {
            "http://127.0.0.1:9/native"
        } else {
            "http://127.0.0.1:9/ordinary"
        },
        "codex_passthrough": native,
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

fn static_provider() -> serde_json::Value {
    provider("native-static", true, Some("static"), "env:STATIC_KEY", Some("env:STATIC_HEADER"))
}

fn passthrough_provider() -> serde_json::Value {
    provider("native-passthrough", true, Some("passthrough"), "", Some("env:PASSTHROUGH_HEADER"))
}

fn ordinary_provider() -> serde_json::Value {
    provider("ordinary", false, None, "env:ORDINARY_KEY", None)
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

fn routing_config(providers: Vec<serde_json::Value>, routes: Vec<serde_json::Value>) -> LlmConfig {
    serde_json::from_value(json!({
        "providers": providers,
        "routes": routes,
        "defaults": {
            "profile_id": "strict",
            "output_sanitization": false,
            "stream_sanitization_max_buffer_bytes": 1048576
        }
    }))
    .expect("dual routing config deserializes")
}

fn build_with(
    config: &LlmConfig,
    keys: &[(&str, &str)],
    headers: &[(&str, &str, &str)],
) -> Result<ProviderRouteTable, LLMProxyError> {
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
    ProviderRouteTable::from_config(config, &keys, &resolved_headers)
}

fn build_table(
    config: &LlmConfig,
    keys: &[(&str, &str)],
    headers: &[(&str, &str, &str)],
) -> ProviderRouteTable {
    build_with(config, keys, headers).expect("dual routing table should build")
}

fn header_value<'a>(resolution: &'a RouteResolution, name: &str) -> Option<&'a str> {
    resolution.upstream_headers.get(name).and_then(|value| value.to_str().ok())
}

fn build_error(config: &LlmConfig) -> LLMProxyError {
    build_with(config, &[], &[]).expect_err("duplicate native slot must be rejected")
}

#[test]
fn codex_routing_dual_mode_shape_selects_slot() {
    let config = routing_config(
        vec![static_provider(), passthrough_provider(), ordinary_provider()],
        vec![
            route("dual-model", "native-static", &[]),
            route("dual-model", "native-passthrough", &[]),
            route("static-entry", "native-static", &["shared/alias"]),
            route("passthrough-entry", "native-passthrough", &["shared/alias"]),
            route("team/*", "native-static", &[]),
            route("team/*", "native-passthrough", &[]),
        ],
    );
    let table = build_table(&config, DUAL_KEYS, DUAL_HEADERS);

    let static_route = table.resolve_codex("req-1", "dual-model", UpstreamAuthMode::Static)
        .expect("static shape selects the static record");
    assert_eq!(static_route.provider_id, "native-static");
    assert_eq!(static_route.canonical_model, "dual-model");
    assert_eq!(static_route.match_kind, RouteMatchKind::Canonical);
    assert_eq!(static_route.upstream_auth_mode, Some(UpstreamAuthMode::Static));
    assert_eq!(
        static_route.effective_auth_mode(UpstreamAuthMode::Passthrough),
        UpstreamAuthMode::Static
    );
    assert_eq!(static_route.api_key.as_deref(), Some(STATIC_KEY));
    assert_eq!(header_value(&static_route, "x-dual-api-key"), Some(STATIC_HEADER));

    let passthrough_route = table.resolve_codex("req-2", "dual-model", UpstreamAuthMode::Passthrough)
        .expect("passthrough shape selects the passthrough record");
    assert_eq!(passthrough_route.provider_id, "native-passthrough");
    assert_eq!(passthrough_route.canonical_model, "dual-model");
    assert_eq!(passthrough_route.match_kind, RouteMatchKind::Canonical);
    assert_eq!(passthrough_route.upstream_auth_mode, Some(UpstreamAuthMode::Passthrough));
    assert_eq!(
        passthrough_route.effective_auth_mode(UpstreamAuthMode::Static),
        UpstreamAuthMode::Passthrough
    );
    assert_eq!(passthrough_route.api_key, None);
    assert_eq!(header_value(&passthrough_route, "x-dual-api-key"), Some(PASSTHROUGH_HEADER));

    let static_alias = table.resolve_codex("req-3", "SHARED/ALIAS", UpstreamAuthMode::Static)
        .expect("alias entry keeps the static slot's canonical model");
    assert_eq!(static_alias.provider_id, "native-static");
    assert_eq!(static_alias.canonical_model, "static-entry");
    assert_eq!(static_alias.match_kind, RouteMatchKind::Alias);
    let passthrough_alias = table.resolve_codex("req-4", "shared/alias", UpstreamAuthMode::Passthrough)
        .expect("alias entry keeps the passthrough slot's canonical model");
    assert_eq!(passthrough_alias.provider_id, "native-passthrough");
    assert_eq!(passthrough_alias.canonical_model, "passthrough-entry");
    assert_eq!(passthrough_alias.match_kind, RouteMatchKind::Alias);

    let static_wildcard = table.resolve_codex("req-5", "  team/alpha  ", UpstreamAuthMode::Static)
        .expect("dual wildcard selects the static slot");
    assert_eq!(static_wildcard.provider_id, "native-static");
    assert_eq!(static_wildcard.canonical_model, "team/alpha");
    assert_eq!(static_wildcard.match_kind, RouteMatchKind::Wildcard);
    assert_eq!(static_wildcard.matched_pattern.as_deref(), Some("team/*"));
    let passthrough_wildcard = table.resolve_codex("req-6", "team/beta", UpstreamAuthMode::Passthrough)
        .expect("dual wildcard selects the passthrough slot");
    assert_eq!(passthrough_wildcard.provider_id, "native-passthrough");
    assert_eq!(passthrough_wildcard.matched_pattern.as_deref(), Some("team/*"));

    for (model, global, shape, expected) in [
        ("dual-model", UpstreamAuthMode::Passthrough, UpstreamAuthMode::Static, UpstreamAuthMode::Static),
        ("dual-model", UpstreamAuthMode::Static, UpstreamAuthMode::Passthrough, UpstreamAuthMode::Passthrough),
        ("shared/alias", UpstreamAuthMode::Static, UpstreamAuthMode::Static, UpstreamAuthMode::Static),
        ("team/alpha", UpstreamAuthMode::Passthrough, UpstreamAuthMode::Passthrough, UpstreamAuthMode::Passthrough),
    ] {
        assert_eq!(table.codex_auth_mode_for_model(model, global, shape), Some(expected));
    }

    // One inherited record next to an explicit opposite-mode record is a
    // valid dual claim: the inherited record takes the global mode's slot.
    let inherited_config = routing_config(
        vec![
            provider("inherited", true, None, "env:STATIC_KEY", Some("env:STATIC_HEADER")),
            passthrough_provider(),
        ],
        vec![
            route("inherited-dual", "inherited", &[]),
            route("inherited-dual", "native-passthrough", &[]),
            route("inherited-dual-reversed", "native-passthrough", &[]),
            route("inherited-dual-reversed", "inherited", &[]),
        ],
    );
    let inherited_table = build_table(
        &inherited_config,
        &[("inherited", STATIC_KEY)],
        &[("inherited", HEADER_NAME, STATIC_HEADER), ("native-passthrough", HEADER_NAME, PASSTHROUGH_HEADER)],
    );
    for model in ["inherited-dual", "inherited-dual-reversed"] {
        let inherited_static = inherited_table.resolve_codex("req-7", model, UpstreamAuthMode::Static)
            .expect("global static mode selects the inherited record");
        assert_eq!(inherited_static.provider_id, "inherited");
        assert_eq!(inherited_static.upstream_auth_mode, None);
        assert_eq!(
            inherited_static.effective_auth_mode(UpstreamAuthMode::Static),
            UpstreamAuthMode::Static
        );
        let inherited_passthrough = inherited_table
            .resolve_codex("req-8", model, UpstreamAuthMode::Passthrough)
            .expect("passthrough shape selects the explicit passthrough record");
        assert_eq!(inherited_passthrough.provider_id, "native-passthrough");
        assert_eq!(
            inherited_table.codex_auth_mode_for_model(model, UpstreamAuthMode::Static, UpstreamAuthMode::Static),
            Some(UpstreamAuthMode::Static)
        );
        assert_eq!(
            inherited_table.codex_auth_mode_for_model(model, UpstreamAuthMode::Static, UpstreamAuthMode::Passthrough),
            Some(UpstreamAuthMode::Passthrough)
        );
    }
}

#[test]
fn codex_routing_dual_mode_single_claimant_keeps_its_contract() {
    let config = routing_config(
        vec![
            static_provider(),
            passthrough_provider(),
            provider("native-inherited", true, None, "env:STATIC_KEY", Some("env:STATIC_HEADER")),
            ordinary_provider(),
        ],
        vec![
            route("static-only", "native-static", &[]),
            route("passthrough-only", "native-passthrough", &[]),
            route("inherited-only", "native-inherited", &[]),
            route("ordinary-model", "ordinary", &[]),
        ],
    );
    let table = build_table(
        &config,
        &[("native-static", STATIC_KEY), ("native-inherited", STATIC_KEY), ("ordinary", ORDINARY_KEY)],
        &[
            ("native-static", HEADER_NAME, STATIC_HEADER),
            ("native-inherited", HEADER_NAME, STATIC_HEADER),
            ("native-passthrough", HEADER_NAME, PASSTHROUGH_HEADER),
        ],
    );

    for shape in [UpstreamAuthMode::Static, UpstreamAuthMode::Passthrough] {
        let static_route = table.resolve_codex("req-static", "static-only", shape)
            .expect("single static claimant resolves for every shape");
        assert_eq!(static_route.provider_id, "native-static");
        assert_eq!(static_route.upstream_auth_mode, Some(UpstreamAuthMode::Static));
        assert_eq!(static_route.api_key.as_deref(), Some(STATIC_KEY));
        assert_eq!(
            table.codex_auth_mode_for_model("static-only", UpstreamAuthMode::Passthrough, shape),
            Some(UpstreamAuthMode::Static)
        );

        let passthrough_route = table.resolve_codex("req-passthrough", "passthrough-only", shape)
            .expect("single passthrough claimant resolves for every shape");
        assert_eq!(passthrough_route.provider_id, "native-passthrough");
        assert_eq!(passthrough_route.upstream_auth_mode, Some(UpstreamAuthMode::Passthrough));
        assert_eq!(passthrough_route.api_key, None);
        assert_eq!(
            table.codex_auth_mode_for_model("passthrough-only", UpstreamAuthMode::Static, shape),
            Some(UpstreamAuthMode::Passthrough)
        );

        let inherited_route = table.resolve_codex("req-inherited", "inherited-only", shape)
            .expect("single inherited claimant resolves for every shape");
        assert_eq!(inherited_route.provider_id, "native-inherited");
        assert_eq!(inherited_route.upstream_auth_mode, None);
        assert_eq!(
            inherited_route.effective_auth_mode(UpstreamAuthMode::Static),
            UpstreamAuthMode::Static
        );
        assert_eq!(
            inherited_route.effective_auth_mode(UpstreamAuthMode::Passthrough),
            UpstreamAuthMode::Passthrough
        );
        for global in [UpstreamAuthMode::Static, UpstreamAuthMode::Passthrough] {
            assert_eq!(table.codex_auth_mode_for_model("inherited-only", global, shape), Some(global));
        }
    }

    let ordinary_error = table.resolve_codex("req-ordinary", "ordinary-model", UpstreamAuthMode::Static)
        .expect_err("ordinary winner must stay unroutable natively");
    assert_eq!(ordinary_error.code().as_str(), "model_not_routed");
    for (model, global) in [("ordinary-model", UpstreamAuthMode::Static), ("unknown-model", UpstreamAuthMode::Static)] {
        assert_eq!(table.codex_auth_mode_for_model(model, global, UpstreamAuthMode::Static), None);
    }

    let legacy_error = table.resolve("req-legacy", "static-only")
        .expect_err("native-only winner must stay unroutable on legacy endpoints");
    assert_eq!(legacy_error.code().as_str(), "model_not_routed");
    let ordinary = table.resolve("req-legacy-ok", "ordinary-model")
        .expect("ordinary route still resolves on legacy endpoints");
    assert_eq!(ordinary.provider_id, "ordinary");
    assert_eq!(
        table.upstream_auth_mode_for_model("static-only", UpstreamAuthMode::Passthrough),
        UpstreamAuthMode::Passthrough
    );
    assert_eq!(
        table.upstream_auth_mode_for_model("ordinary-model", UpstreamAuthMode::Passthrough),
        UpstreamAuthMode::Passthrough
    );
    let catalog_ids: Vec<&str> = table.model_catalog().iter().map(|entry| entry.id.as_str()).collect();
    assert_eq!(catalog_ids, vec!["ordinary-model"]);
}

#[test]
fn codex_routing_dual_mode_never_falls_through() {
    let config = routing_config(
        vec![static_provider(), passthrough_provider(), ordinary_provider()],
        vec![
            route("static-only", "native-static", &[]),
            route("passthrough-only", "native-passthrough", &[]),
            route("dual-exact", "native-static", &[]),
            route("dual-exact", "native-passthrough", &[]),
            route("ordinary-model", "ordinary", &[]),
            route("mixed/*", "ordinary", &[]),
            route("mixed/native-*", "native-static", &[]),
            route("team/*", "native-static", &[]),
            route("team/*", "native-passthrough", &[]),
            route("team/deep/*", "native-passthrough", &[]),
        ],
    );
    let table = build_table(&config, DUAL_KEYS, DUAL_HEADERS);

    let static_exact = table.resolve_codex("req-1", "static-only", UpstreamAuthMode::Passthrough)
        .expect("exact single claimant wins without reaching wildcard slots");
    assert_eq!(static_exact.provider_id, "native-static");
    assert_eq!(static_exact.upstream_auth_mode, Some(UpstreamAuthMode::Static));
    assert_eq!(
        table.codex_auth_mode_for_model("static-only", UpstreamAuthMode::Passthrough, UpstreamAuthMode::Passthrough),
        Some(UpstreamAuthMode::Static)
    );

    let passthrough_exact = table.resolve_codex("req-2", "passthrough-only", UpstreamAuthMode::Static)
        .expect("exact single passthrough claimant stays mode bound");
    assert_eq!(passthrough_exact.provider_id, "native-passthrough");
    assert_eq!(passthrough_exact.upstream_auth_mode, Some(UpstreamAuthMode::Passthrough));
    assert_eq!(
        table.codex_auth_mode_for_model("passthrough-only", UpstreamAuthMode::Static, UpstreamAuthMode::Static),
        Some(UpstreamAuthMode::Passthrough)
    );

    let deepest = table.resolve_codex("req-3", "team/deep/model", UpstreamAuthMode::Static)
        .expect("longest prefix wins without falling back to the shorter dual prefix");
    assert_eq!(deepest.provider_id, "native-passthrough");
    assert_eq!(deepest.match_kind, RouteMatchKind::Wildcard);
    assert_eq!(deepest.matched_pattern.as_deref(), Some("team/deep/*"));
    assert_eq!(
        table.codex_auth_mode_for_model("team/deep/model", UpstreamAuthMode::Static, UpstreamAuthMode::Static),
        Some(UpstreamAuthMode::Passthrough)
    );

    let shallow_static = table.resolve_codex("req-4", "team/other", UpstreamAuthMode::Static)
        .expect("dual wildcard selects the requested shape");
    assert_eq!(shallow_static.provider_id, "native-static");
    assert_eq!(shallow_static.matched_pattern.as_deref(), Some("team/*"));
    let shallow_passthrough = table.resolve_codex("req-5", "team/other", UpstreamAuthMode::Passthrough)
        .expect("dual wildcard selects the passthrough slot");
    assert_eq!(shallow_passthrough.provider_id, "native-passthrough");

    for model in ["dual-exact", "team/other"] {
        for shape in [UpstreamAuthMode::Static, UpstreamAuthMode::Passthrough] {
            let route = table.resolve_codex("req-6", model, shape)
                .expect("dual route resolves for both shapes");
            let expected = match shape {
                UpstreamAuthMode::Static => "native-static",
                UpstreamAuthMode::Passthrough => "native-passthrough",
            };
            assert_eq!(route.provider_id, expected);
        }
    }

    let mixed_native = table.resolve_codex("req-7", "mixed/native-1", UpstreamAuthMode::Static)
        .expect("longest native wildcard wins over an ordinary prefix");
    assert_eq!(mixed_native.provider_id, "native-static");

    for (model, shape) in [
        ("ordinary-model", UpstreamAuthMode::Static),
        ("ordinary-model", UpstreamAuthMode::Passthrough),
        ("mixed/plain", UpstreamAuthMode::Static),
        ("mixed/plain", UpstreamAuthMode::Passthrough),
    ] {
        let error = table.resolve_codex("req-8", model, shape)
            .expect_err("ordinary winning entry must not fall through to a native entry");
        assert_eq!(error.code().as_str(), "model_not_routed");
    }
    let legacy_native_error = table.resolve("req-9", "mixed/native-1")
        .expect_err("native winning entry must not fall through on legacy endpoints");
    assert_eq!(legacy_native_error.code().as_str(), "model_not_routed");
    let legacy_native_wildcard_error = table.resolve("req-10", "team/other")
        .expect_err("native wildcard entry must stay unroutable on legacy endpoints");
    assert_eq!(legacy_native_wildcard_error.code().as_str(), "model_not_routed");

    let raw_model = "never-configured-client-secret-model";
    let unmatched = table.resolve_codex("req-11", raw_model, UpstreamAuthMode::Static)
        .expect_err("unknown native model must fail without echoing client text");
    assert_eq!(unmatched.code().as_str(), "model_not_routed");
    assert!(!unmatched.to_string().contains(raw_model));
    assert_eq!(
        table.codex_auth_mode_for_model(raw_model, UpstreamAuthMode::Static, UpstreamAuthMode::Static),
        None
    );
}

#[test]
fn codex_routing_dual_mode_same_mode_duplicate_is_alias_conflict() {
    let two_static = || vec![
        provider("native-a", true, Some("static"), "", None),
        provider("native-b", true, Some("static"), "", None),
    ];
    let duplicate_exact = routing_config(
        two_static(),
        vec![route("shared-model", "native-a", &[]), route("SHARED-MODEL", "native-b", &[])],
    );
    assert_eq!(build_error(&duplicate_exact).code().as_str(), "alias_conflict");

    let duplicate_passthrough = routing_config(
        vec![
            provider("native-a", true, Some("passthrough"), "", None),
            provider("native-b", true, Some("passthrough"), "", None),
        ],
        vec![route("shared-model", "native-a", &[]), route("shared-model", "native-b", &[])],
    );
    assert_eq!(build_error(&duplicate_passthrough).code().as_str(), "alias_conflict");

    let duplicate_inherited = routing_config(
        vec![provider("native-a", true, None, "", None), provider("native-b", true, None, "", None)],
        vec![route("shared-model", "native-a", &[]), route("shared-model", "native-b", &[])],
    );
    assert_eq!(build_error(&duplicate_inherited).code().as_str(), "alias_conflict");

    let duplicate_alias = routing_config(
        two_static(),
        vec![
            route("model-a", "native-a", &["shared/alias"]),
            route("model-b", "native-b", &["SHARED/ALIAS"]),
        ],
    );
    assert_eq!(build_error(&duplicate_alias).code().as_str(), "alias_conflict");

    let duplicate_wildcard = routing_config(
        two_static(),
        vec![route("team/*", "native-a", &[]), route("TEAM/*", "native-b", &[])],
    );
    assert_eq!(build_error(&duplicate_wildcard).code().as_str(), "alias_conflict");
}

#[test]
fn codex_routing_dual_mode_unusable_slot_does_not_fallback() {
    let dual_config = routing_config(
        vec![static_provider(), passthrough_provider()],
        vec![route("dual-model", "native-static", &[]), route("dual-model", "native-passthrough", &[])],
    );

    let static_unusable = build_table(
        &dual_config,
        &[],
        &[("native-static", HEADER_NAME, STATIC_HEADER), ("native-passthrough", HEADER_NAME, PASSTHROUGH_HEADER)],
    );
    let static_error = static_unusable.resolve_codex("req-1", "dual-model", UpstreamAuthMode::Static)
        .expect_err("unusable static slot must fail closed without choosing passthrough");
    assert!(matches!(static_error, LLMProxyError::RouteUnavailable { .. }));
    assert_eq!(static_error.code().as_str(), "upstream_unavailable");
    assert_eq!(static_error.status_code(), http::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(static_error.provider_id(), Some("native-static"));
    assert_eq!(
        static_unusable.codex_auth_mode_for_model("dual-model", UpstreamAuthMode::Passthrough, UpstreamAuthMode::Static),
        Some(UpstreamAuthMode::Static)
    );
    let passthrough_ok = static_unusable.resolve_codex("req-2", "dual-model", UpstreamAuthMode::Passthrough)
        .expect("healthy passthrough slot still resolves");
    assert_eq!(passthrough_ok.provider_id, "native-passthrough");
    assert_eq!(passthrough_ok.api_key, None);
    assert!(static_unusable.routes_loaded());

    let passthrough_unusable = build_table(
        &dual_config,
        &[("native-static", STATIC_KEY)],
        &[("native-static", HEADER_NAME, STATIC_HEADER)],
    );
    let passthrough_error = passthrough_unusable.resolve_codex("req-3", "dual-model", UpstreamAuthMode::Passthrough)
        .expect_err("unusable passthrough slot must fail closed without choosing static");
    assert!(matches!(passthrough_error, LLMProxyError::RouteUnavailable { .. }));
    assert_eq!(passthrough_error.code().as_str(), "upstream_unavailable");
    assert_eq!(passthrough_error.provider_id(), Some("native-passthrough"));
    assert_eq!(
        passthrough_unusable.codex_auth_mode_for_model("dual-model", UpstreamAuthMode::Static, UpstreamAuthMode::Passthrough),
        Some(UpstreamAuthMode::Passthrough)
    );
    let static_ok = passthrough_unusable.resolve_codex("req-4", "dual-model", UpstreamAuthMode::Static)
        .expect("healthy static slot still resolves");
    assert_eq!(static_ok.provider_id, "native-static");
    assert_eq!(static_ok.api_key.as_deref(), Some(STATIC_KEY));
    assert!(passthrough_unusable.routes_loaded());
}
