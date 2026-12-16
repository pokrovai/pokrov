use super::{assert_issue, assert_valid, config_with, static_native_llm_config};
use crate::model::{LlmConfig, LlmRouteConfig, UpstreamAuthMode};

fn dual_mode_llm() -> LlmConfig {
    let mut llm = static_native_llm_config();
    llm.providers[0].id = "native-static".to_string();
    let mut passthrough = llm.providers[0].clone();
    passthrough.id = "native-passthrough".to_string();
    passthrough.upstream_auth_mode = Some(UpstreamAuthMode::Passthrough);
    passthrough.auth.api_key.clear();
    llm.providers.push(passthrough);
    llm
}

fn mixed_llm() -> LlmConfig {
    let mut llm = dual_mode_llm();
    let mut legacy = llm.providers[0].clone();
    legacy.id = "legacy".to_string();
    legacy.codex_passthrough = false;
    legacy.upstream_auth_mode = None;
    llm.providers.push(legacy);
    llm
}

fn push_provider(llm: &mut LlmConfig, id: &str, mode: Option<UpstreamAuthMode>, api_key: &str) {
    let mut provider = llm.providers[0].clone();
    provider.id = id.to_string();
    provider.upstream_auth_mode = mode;
    provider.auth.api_key = api_key.to_string();
    llm.providers.push(provider);
}

fn route(model: &str, provider_id: &str, alias: Option<&str>, enabled: bool) -> LlmRouteConfig {
    LlmRouteConfig {
        model: model.to_string(),
        provider_id: provider_id.to_string(),
        aliases: alias.map(str::to_owned).into_iter().collect(),
        output_sanitization: Some(true),
        guards: None,
        guard_carrier: None,
        enabled,
    }
}

#[test]
fn codex_config_accepts_dual_mode_claims_per_key() {
    let mut llm = dual_mode_llm();
    llm.routes = vec![
        route("shared/model", "native-static", None, true),
        route("shared/model", "native-passthrough", None, true),
    ];
    assert_valid(&config_with(llm));

    let mut llm = dual_mode_llm();
    llm.routes = vec![
        route("static/model", "native-static", Some("Team/Shared"), true),
        route("passthrough/model", "native-passthrough", Some("team/shared"), true),
        route("zai/*", "native-static", None, true),
        route("ZAI/*", "native-passthrough", None, true),
    ];
    assert_valid(&config_with(llm));

    let mut config = config_with(dual_mode_llm());
    config.auth.upstream_auth_mode = UpstreamAuthMode::Static;
    let llm = config.llm.as_mut().expect("llm");
    llm.providers[0].upstream_auth_mode = None;
    llm.routes = vec![
        route("inherited/model", "native-static", None, true),
        route("inherited/model", "native-passthrough", None, true),
        route("inherited/model", "native-static", None, false),
    ];
    assert_valid(&config);
}

#[test]
fn codex_config_rejects_same_mode_duplicates_and_legacy_native_collisions() {
    let mut llm = dual_mode_llm();
    push_provider(&mut llm, "native-static-2", Some(UpstreamAuthMode::Static), "env:POOL_API_KEY");
    llm.routes = vec![
        route("shared/model", "native-static", None, true),
        route("SHARED/MODEL", "native-static-2", None, true),
    ];
    assert_issue(
        &config_with(llm),
        "llm.routes[1].model",
        "must map to at most one enabled route per effective upstream_auth_mode",
    );

    let mut llm = dual_mode_llm();
    push_provider(&mut llm, "native-passthrough-2", None, "");
    llm.routes = vec![
        route("shared/model", "native-passthrough", None, true),
        route("shared/model", "native-passthrough-2", None, true),
    ];
    let mut config = config_with(llm);
    config.auth.upstream_auth_mode = UpstreamAuthMode::Passthrough;
    assert_issue(
        &config,
        "llm.routes[1].model",
        "must map to at most one enabled route per effective upstream_auth_mode",
    );

    let mut llm = dual_mode_llm();
    push_provider(&mut llm, "native-static-2", Some(UpstreamAuthMode::Static), "env:POOL_API_KEY");
    llm.routes = vec![
        route("model-a", "native-static", Some("Team/Shared"), true),
        route("model-b", "native-static-2", Some("team/shared"), true),
    ];
    assert_issue(
        &config_with(llm),
        "llm.routes[1].aliases[0]",
        "must map to at most one enabled route per effective upstream_auth_mode",
    );

    let mut llm = dual_mode_llm();
    push_provider(&mut llm, "native-static-2", Some(UpstreamAuthMode::Static), "env:POOL_API_KEY");
    llm.routes = vec![
        route("zai/*", "native-static", None, true),
        route("ZAI/*", "native-static-2", None, true),
    ];
    assert_issue(
        &config_with(llm),
        "llm.routes[1].model",
        "must map to at most one enabled wildcard route",
    );

    let mut llm = mixed_llm();
    llm.routes = vec![
        route("mixed/model", "legacy", None, true),
        route("MIXED/model", "native-static", None, true),
    ];
    assert_issue(
        &config_with(llm),
        "llm.routes[1].model",
        "alias_conflict_after_normalization",
    );

    let mut llm = mixed_llm();
    llm.routes = vec![
        route("mixed/model", "legacy", None, true),
        route("other/model", "native-static", Some("MIXED/MODEL"), true),
    ];
    assert_issue(
        &config_with(llm),
        "llm.routes[1].aliases[0]",
        "alias_conflict_after_normalization",
    );

    let mut llm = mixed_llm();
    llm.routes = vec![
        route("zai/*", "legacy", None, true),
        route("zai/*", "native-static", None, true),
    ];
    assert_issue(
        &config_with(llm),
        "llm.routes[1].model",
        "must map to at most one enabled wildcard route",
    );

    // Routes to disabled native providers claim the legacy slot rather than
    // separate native slots, so two of them still collide on the same key.
    let mut llm = dual_mode_llm();
    llm.providers[0].enabled = false;
    llm.providers[1].enabled = false;
    llm.routes = vec![
        route("disabled/model", "native-static", None, true),
        route("disabled/model", "native-passthrough", None, true),
    ];
    assert_issue(
        &config_with(llm),
        "llm.routes[1].model",
        "alias_conflict_after_normalization",
    );
}
