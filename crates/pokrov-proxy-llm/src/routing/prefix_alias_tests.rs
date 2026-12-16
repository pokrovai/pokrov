use std::collections::BTreeMap;

use pokrov_config::{model::LlmConfig, UpstreamAuthMode};
use serde_json::json;

use super::ProviderRouteTable;
use crate::types::RouteMatchKind;

fn build_table(
    providers: Vec<serde_json::Value>,
    routes: Vec<serde_json::Value>,
    keys: &[(&str, &str)],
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
    .expect("prefix alias routing config deserializes");
    let keys: BTreeMap<String, String> =
        keys.iter().map(|(id, key)| ((*id).to_string(), (*key).to_string())).collect();
    ProviderRouteTable::from_config(&config, &keys, &BTreeMap::new())
        .expect("prefix alias route table should build")
}

fn ordinary_provider(id: &str, api_key: &str) -> serde_json::Value {
    json!({
        "id": id,
        "base_url": format!("http://127.0.0.1:9/{id}"),
        "codex_passthrough": false,
        "auth": {"api_key": api_key, "headers": {}},
        "timeout_ms": 1000,
        "retry_budget": 0,
        "enabled": true
    })
}

fn native_provider(id: &str, mode: &str, api_key: &str) -> serde_json::Value {
    json!({
        "id": id,
        "base_url": format!("http://127.0.0.1:9/{id}"),
        "upstream_path": "/responses",
        "codex_passthrough": true,
        "upstream_auth_mode": mode,
        "auth": {"api_key": api_key, "headers": {}},
        "timeout_ms": 1000,
        "retry_budget": 0,
        "enabled": true
    })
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

#[test]
fn resolves_prefix_alias_to_model_prefix() {
    let table = build_table(
        vec![ordinary_provider("ordinary", "env:ORDINARY_KEY")],
        vec![
            route("gpt-*", "ordinary", &["pool/gpt-*"]),
            route("*", "ordinary", &["mirror/*"]),
        ],
        &[("ordinary", "ordinary-key")],
    );

    let alias = table
        .resolve("req-alias", "pool/gpt-6.2-sol")
        .expect("prefix alias should resolve through the route model prefix");
    assert_eq!(alias.provider_id, "ordinary");
    assert_eq!(alias.canonical_model, "gpt-6.2-sol");
    assert_eq!(alias.match_kind, RouteMatchKind::Wildcard);
    assert_eq!(alias.matched_pattern.as_deref(), Some("pool/gpt-*"));

    let original_case = table
        .resolve("req-alias-case", "POOL/GPT-6.2-Sol")
        .expect("prefix alias match is normalized while the suffix keeps its case");
    assert_eq!(original_case.canonical_model, "gpt-6.2-Sol");
    assert_eq!(original_case.match_kind, RouteMatchKind::Wildcard);
    assert_eq!(original_case.matched_pattern.as_deref(), Some("pool/gpt-*"));

    let direct = table
        .resolve("req-direct", "  GPT-6.2-Mini  ")
        .expect("route model wildcard still resolves directly");
    assert_eq!(
        direct.canonical_model, "GPT-6.2-Mini",
        "a route model wildcard keeps forwarding the requested model unchanged"
    );
    assert_eq!(direct.match_kind, RouteMatchKind::Wildcard);
    assert_eq!(direct.matched_pattern.as_deref(), Some("gpt-*"));

    let bare_model_alias = table
        .resolve("req-mirror", "mirror/gpt-6.2-sol")
        .expect("a prefix alias on a bare-star route resolves");
    assert_eq!(bare_model_alias.canonical_model, "gpt-6.2-sol");
    assert_eq!(bare_model_alias.match_kind, RouteMatchKind::Wildcard);
    assert_eq!(bare_model_alias.matched_pattern.as_deref(), Some("mirror/*"));

    let bare_model_alias_case = table
        .resolve("req-mirror-case", "MIRROR/GPT-6")
        .expect("the alias prefix match is normalized");
    assert_eq!(bare_model_alias_case.canonical_model, "GPT-6");

    let non_ascii = table
        .resolve("req-unicode", "pool/gpt-Модель")
        .expect("non-ASCII suffix after an ASCII prefix is sliced safely");
    assert_eq!(non_ascii.canonical_model, "gpt-Модель");
}

#[test]
fn prefix_alias_substitutes_trimmed_model_prefix() {
    let table = build_table(
        vec![ordinary_provider("ordinary", "env:ORDINARY_KEY")],
        vec![route(" gpt-*", "ordinary", &["pool/gpt-*"])],
        &[("ordinary", "ordinary-key")],
    );

    let alias = table
        .resolve("req-alias-trimmed", "pool/gpt-6.2-sol")
        .expect("prefix alias resolves through the trimmed route model prefix");
    assert_eq!(alias.canonical_model, "gpt-6.2-sol");

    let direct = table
        .resolve("req-direct-trimmed", "gpt-6.2-sol")
        .expect("route model wildcard still resolves directly");
    assert_eq!(direct.canonical_model, "gpt-6.2-sol");
}

#[test]
fn prefix_alias_exact_and_longest_prefix_win() {
    let table = build_table(
        vec![
            ordinary_provider("general", "env:GENERAL_KEY"),
            ordinary_provider("specific", "env:SPECIFIC_KEY"),
            ordinary_provider("exact", "env:EXACT_KEY"),
            ordinary_provider("unavailable", "env:MISSING_KEY"),
        ],
        vec![
            route("gpt-*", "general", &["pool/gpt-*"]),
            route("pool/*", "general", &[]),
            route("special-*", "specific", &["pool/gpt-special-*"]),
            route("pool/gpt-exact", "exact", &[]),
            route("blocked-*", "unavailable", &["pool/gpt-blocked-*"]),
        ],
        &[
            ("general", "general-key"),
            ("specific", "specific-key"),
            ("exact", "exact-key"),
        ],
    );

    let exact = table
        .resolve("req-exact", "pool/gpt-exact")
        .expect("exact route wins over every prefix alias and model wildcard");
    assert_eq!(exact.provider_id, "exact");
    assert_eq!(exact.canonical_model, "pool/gpt-exact");
    assert_eq!(exact.match_kind, RouteMatchKind::Canonical);
    assert_eq!(exact.matched_pattern, None);

    let longest_alias = table
        .resolve("req-alias-longest", "pool/gpt-special-topic")
        .expect("longest alias prefix wins over shorter wildcard prefixes");
    assert_eq!(longest_alias.provider_id, "specific");
    assert_eq!(longest_alias.canonical_model, "special-topic");
    assert_eq!(longest_alias.match_kind, RouteMatchKind::Wildcard);
    assert_eq!(longest_alias.matched_pattern.as_deref(), Some("pool/gpt-special-*"));

    let shorter_alias = table
        .resolve("req-alias-shorter", "pool/gpt-6.2-sol")
        .expect("an alias prefix wins over the shorter model wildcard prefix");
    assert_eq!(shorter_alias.provider_id, "general");
    assert_eq!(shorter_alias.canonical_model, "gpt-6.2-sol");
    assert_eq!(shorter_alias.match_kind, RouteMatchKind::Wildcard);
    assert_eq!(shorter_alias.matched_pattern.as_deref(), Some("pool/gpt-*"));

    let model_wildcard = table
        .resolve("req-model-wildcard", "pool/Other")
        .expect("the model wildcard matches below the alias prefix");
    assert_eq!(model_wildcard.provider_id, "general");
    assert_eq!(model_wildcard.canonical_model, "pool/Other");
    assert_eq!(model_wildcard.match_kind, RouteMatchKind::Wildcard);
    assert_eq!(model_wildcard.matched_pattern.as_deref(), Some("pool/*"));

    let unavailable = table
        .resolve("req-unavailable", "pool/gpt-blocked-x")
        .expect_err("an unavailable longest prefix must fail closed without fallback");
    assert_eq!(unavailable.code().as_str(), "upstream_unavailable");
    assert_eq!(unavailable.provider_id(), Some("unavailable"));
}

#[test]
fn prefix_alias_is_wildcard_kind_with_alias_pattern() {
    let table = build_table(
        vec![ordinary_provider("ordinary", "env:ORDINARY_KEY")],
        vec![route("gpt-*", "ordinary", &["pool/gpt-*"])],
        &[("ordinary", "ordinary-key")],
    );

    let resolution = table
        .resolve("req-pattern", "pool/gpt-6.2-sol")
        .expect("prefix alias resolution carries the alias pattern");
    assert_eq!(resolution.match_kind, RouteMatchKind::Wildcard);
    assert_eq!(resolution.matched_pattern.as_deref(), Some("pool/gpt-*"));
    assert_eq!(
        table.audit_model_for_log("pool/gpt-6.2-sol"),
        "pool/gpt-*",
        "diagnostics expose the configured alias pattern, never client model text"
    );
    assert!(
        table.model_catalog().is_empty(),
        "prefix aliases are wildcards and never enter the client catalog"
    );

    let native = build_table(
        vec![
            native_provider("native-static", "static", "env:STATIC_KEY"),
            native_provider("native-passthrough", "passthrough", ""),
        ],
        vec![
            route("gpt-*", "native-static", &["pool/gpt-*"]),
            route("vendor/gpt-*", "native-passthrough", &["pool/gpt-*"]),
        ],
        &[("native-static", "static-key")],
    );

    let static_resolution = native
        .resolve_codex("req-native-static", "pool/gpt-6", UpstreamAuthMode::Static)
        .expect("static shape selects the static native slot for the shared alias pattern");
    assert_eq!(static_resolution.provider_id, "native-static");
    assert_eq!(static_resolution.canonical_model, "gpt-6");
    assert_eq!(static_resolution.match_kind, RouteMatchKind::Wildcard);
    assert_eq!(static_resolution.matched_pattern.as_deref(), Some("pool/gpt-*"));

    let passthrough_resolution = native
        .resolve_codex("req-native-passthrough", "pool/gpt-6", UpstreamAuthMode::Passthrough)
        .expect("passthrough shape selects the passthrough native slot for the shared alias pattern");
    assert_eq!(passthrough_resolution.provider_id, "native-passthrough");
    assert_eq!(passthrough_resolution.canonical_model, "vendor/gpt-6");
    assert_eq!(passthrough_resolution.match_kind, RouteMatchKind::Wildcard);
    assert_eq!(passthrough_resolution.matched_pattern.as_deref(), Some("pool/gpt-*"));
}
