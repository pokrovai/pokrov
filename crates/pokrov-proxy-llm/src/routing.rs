use std::{collections::BTreeMap, sync::Arc};

use http::{header::{HeaderName, HeaderValue}, HeaderMap};
use pokrov_config::{
    model::{LlmConfig, LlmProviderConfig, LlmRouteConfig},
    normalize_model_key, wildcard_model_prefix, UpstreamAuthMode,
};

use crate::{
    errors::LLMProxyError,
    types::{
        RouteMatchKind, RouteResolution, SelectedUpstreamCredential, UpstreamCredentialOrigin,
        CHAT_COMPLETIONS_UPSTREAM_PATH,
    },
};

#[derive(Debug, Clone)]
struct ProviderRecord {
    id: String,
    profile_id: Option<String>,
    base_url: String,
    effective_upstream_path: String,
    api_key: Option<String>,
    upstream_headers: Arc<HeaderMap>,
    timeout_ms: u64,
    retry_budget: u8,
    usable: bool,
}

#[derive(Debug, Clone)]
struct RouteRecord {
    provider_id: String,
    canonical_model: String,
    match_kind: RouteMatchKind,
    output_sanitization: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelCatalogKind {
    Canonical,
    Alias,
}

#[derive(Debug, Clone)]
pub struct ModelCatalogEntry {
    pub id: String,
    pub canonical_model: String,
    pub provider_id: String,
    pub kind: ModelCatalogKind,
}

#[derive(Debug, Clone)]
struct WildcardRouteRecord {
    provider_id: String,
    prefix: String,
    pattern: String,
    output_sanitization: bool,
}

#[derive(Debug, Clone)]
pub struct ProviderRouteTable {
    default_profile_id: String,
    stream_sanitization_max_buffer_bytes: usize,
    providers: BTreeMap<String, ProviderRecord>,
    routes: BTreeMap<String, RouteRecord>,
    wildcard_routes: Vec<WildcardRouteRecord>,
    catalog: Vec<ModelCatalogEntry>,
    has_usable_route: bool,
}

impl ProviderRouteTable {
    pub fn from_config(
        config: &LlmConfig,
        resolved_provider_keys: &BTreeMap<String, String>,
        resolved_provider_headers: &BTreeMap<String, BTreeMap<String, String>>,
    ) -> Result<Self, LLMProxyError> {
        let providers =
            build_provider_map(config, resolved_provider_keys, resolved_provider_headers);
        let (routes, wildcard_routes, catalog) = build_route_map(config, &providers)?;
        let has_usable_route =
            route_table_has_usable_provider(&providers, &routes, &wildcard_routes);

        Ok(Self {
            default_profile_id: config.defaults.profile_id.clone(),
            stream_sanitization_max_buffer_bytes: config
                .defaults
                .stream_sanitization_max_buffer_bytes,
            providers,
            routes,
            wildcard_routes,
            catalog,
            has_usable_route,
        })
    }

    pub fn default_profile_id(&self) -> &str {
        &self.default_profile_id
    }

    pub fn routes_loaded(&self) -> bool {
        self.has_usable_route
    }

    pub fn model_catalog(&self) -> &[ModelCatalogEntry] {
        &self.catalog
    }

    /// Returns the model identity safe for logs and audit events.
    ///
    /// Exact/alias matches may expose the requested model, but wildcard
    /// matches expose only the configured pattern so client-supplied model
    /// text never reaches diagnostics. Unmatched models keep the requested
    /// value for the existing `model_not_routed` diagnostic.
    pub fn audit_model_for_log(&self, model: &str) -> String {
        let normalized_model = normalize_model_key(model);
        if self.routes.contains_key(&normalized_model) {
            return model.to_string();
        }

        if let Some(wildcard) = self
            .wildcard_routes
            .iter()
            .find(|wildcard| normalized_model.starts_with(&wildcard.prefix))
        {
            return wildcard.pattern.clone();
        }

        model.to_string()
    }

    pub fn resolve(&self, request_id: &str, model: &str) -> Result<RouteResolution, LLMProxyError> {
        let normalized_model = normalize_model_key(model);

        if let Some(route) = self.routes.get(&normalized_model) {
            return self.provider_resolution(
                request_id,
                &route.provider_id,
                route.canonical_model.clone(),
                route.match_kind,
                None,
                route.output_sanitization,
            );
        }

        // Wildcard routes are sorted by prefix length, so the first match is
        // also the longest match; bare `*` (empty prefix) is the last resort.
        if let Some(wildcard) = self
            .wildcard_routes
            .iter()
            .find(|wildcard| normalized_model.starts_with(&wildcard.prefix))
        {
            return self.provider_resolution(
                request_id,
                &wildcard.provider_id,
                model.trim().to_string(),
                RouteMatchKind::Wildcard,
                Some(wildcard.pattern.clone()),
                wildcard.output_sanitization,
            );
        }

        Err(LLMProxyError::model_not_routed(request_id, model.to_string()))
    }

    fn provider_resolution(
        &self,
        request_id: &str,
        provider_id: &str,
        canonical_model: String,
        match_kind: RouteMatchKind,
        matched_pattern: Option<String>,
        output_sanitization: bool,
    ) -> Result<RouteResolution, LLMProxyError> {
        let provider = self.providers.get(provider_id).ok_or_else(|| {
            LLMProxyError::route_unavailable(
                request_id,
                Some(provider_id.to_string()),
                "provider is unavailable",
            )
        })?;
        if !provider.usable {
            return Err(LLMProxyError::route_unavailable(
                request_id,
                Some(provider_id.to_string()),
                "provider is unavailable",
            ));
        }

        Ok(RouteResolution {
            provider_id: provider.id.clone(),
            provider_profile_id: provider.profile_id.clone(),
            base_url: provider.base_url.clone(),
            effective_upstream_path: provider.effective_upstream_path.clone(),
            canonical_model,
            match_kind,
            matched_pattern,
            api_key: provider.api_key.clone(),
            upstream_headers: Arc::clone(&provider.upstream_headers),
            timeout_ms: provider.timeout_ms,
            retry_budget: provider.retry_budget,
            output_sanitization,
            stream_sanitization_max_buffer_bytes: self.stream_sanitization_max_buffer_bytes,
        })
    }
}

/// Routes remain selectable even when their provider is unavailable; readiness
/// only turns true when at least one enabled route has a usable provider.
fn route_table_has_usable_provider(
    providers: &BTreeMap<String, ProviderRecord>,
    routes: &BTreeMap<String, RouteRecord>,
    wildcard_routes: &[WildcardRouteRecord],
) -> bool {
    let usable = |provider_id: &str| {
        providers.get(provider_id).is_some_and(|provider| provider.usable)
    };

    routes.values().any(|route| usable(&route.provider_id))
        || wildcard_routes.iter().any(|route| usable(&route.provider_id))
}

fn build_provider_map(
    config: &LlmConfig,
    resolved_provider_keys: &BTreeMap<String, String>,
    resolved_provider_headers: &BTreeMap<String, BTreeMap<String, String>>,
) -> BTreeMap<String, ProviderRecord> {
    let mut providers = BTreeMap::new();

    for provider in config.providers.iter().filter(|provider| provider.enabled) {
        let configured_api_key = provider.auth.api_key.trim();
        let resolved_api_key = resolved_provider_keys.get(&provider.id).cloned();
        let mut usable = true;

        let api_key = if configured_api_key.is_empty() {
            None
        } else if let Some(key) = resolved_api_key {
            Some(key)
        } else {
            usable = false;
            None
        };

        // A partial static header set would silently change the upstream
        // contract, so a provider is either fully header-complete or unusable.
        // Iterate the configured names (never the resolved map) so a missing
        // binding is detected and unconfigured extras are never forwarded.
        let mut upstream_headers = HeaderMap::new();
        if !provider.auth.headers.is_empty() {
            let resolved_headers = resolved_provider_headers.get(&provider.id);
            for name in provider.auth.headers.keys() {
                let Some(value) = resolved_headers.and_then(|headers| headers.get(name)) else {
                    usable = false;
                    warn_unresolved_provider_header(&provider.id, name);
                    continue;
                };
                let header_name = match HeaderName::from_bytes(name.as_bytes()) {
                    Ok(header_name) => header_name,
                    Err(_) => {
                        usable = false;
                        warn_invalid_provider_header(&provider.id, name);
                        continue;
                    }
                };
                let mut header_value = match HeaderValue::from_str(value) {
                    Ok(header_value) => header_value,
                    Err(_) => {
                        usable = false;
                        warn_invalid_provider_header(&provider.id, name);
                        continue;
                    }
                };
                header_value.set_sensitive(true);
                upstream_headers.insert(header_name, header_value);
            }
        }

        providers.insert(
            provider.id.clone(),
            ProviderRecord {
                id: provider.id.clone(),
                profile_id: provider.profile_id.clone(),
                base_url: provider.base_url.trim_end_matches('/').to_string(),
                effective_upstream_path: provider
                    .upstream_path
                    .as_deref()
                    .unwrap_or(CHAT_COMPLETIONS_UPSTREAM_PATH)
                    .to_string(),
                api_key,
                upstream_headers: Arc::new(upstream_headers),
                timeout_ms: provider.timeout_ms,
                retry_budget: provider.retry_budget,
                usable,
            },
        );
    }

    providers
}

fn warn_unresolved_provider_header(provider_id: &str, header_name: &str) {
    tracing::warn!(
        component = "llm_proxy",
        action = "llm_provider_header_unresolved",
        provider_id = provider_id,
        header_name = header_name,
        "configured provider auth header has no resolved value; provider marked unavailable"
    );
}

/// The header value is deliberately absent from diagnostics; only the provider
/// and configured header name identify the failing binding.
fn warn_invalid_provider_header(provider_id: &str, header_name: &str) {
    tracing::warn!(
        component = "llm_proxy",
        action = "llm_provider_header_invalid",
        provider_id = provider_id,
        header_name = header_name,
        "resolved provider auth header is invalid; provider marked unavailable"
    );
}

fn build_route_map(
    config: &LlmConfig,
    providers: &BTreeMap<String, ProviderRecord>,
) -> Result<
    (
        BTreeMap<String, RouteRecord>,
        Vec<WildcardRouteRecord>,
        Vec<ModelCatalogEntry>,
    ),
    LLMProxyError,
> {
    let mut routes = BTreeMap::new();
    let mut wildcard_routes = Vec::new();
    let mut catalog = Vec::new();

    for route in config.routes.iter().filter(|route| route.enabled) {
        let Some(provider) = providers.get(&route.provider_id) else {
            continue;
        };

        let output_sanitization =
            route.output_sanitization.unwrap_or(config.defaults.output_sanitization);

        // Config validation already enforces the wildcard shape; keep the
        // shared parser here so a malformed pattern can never match by accident.
        if route.model.contains('*') {
            let Some(prefix) = wildcard_model_prefix(&route.model) else {
                return Err(LLMProxyError::alias_conflict(
                    "system",
                    format!(
                        "wildcard route model '{}' must be a single trailing '*' with no whitespace before it",
                        route.model
                    ),
                ));
            };

            wildcard_routes.push(WildcardRouteRecord {
                provider_id: route.provider_id.clone(),
                prefix: normalize_model_key(prefix),
                pattern: route.model.clone(),
                output_sanitization,
            });
            continue;
        }

        let canonical_model = route.model.clone();
        let canonical_key = normalize_model_key(&canonical_model);

        insert_route_key(
            &mut routes,
            &canonical_key,
            RouteRecord {
                provider_id: route.provider_id.clone(),
                canonical_model: canonical_model.clone(),
                match_kind: RouteMatchKind::Canonical,
                output_sanitization,
            },
        )?;

        if provider.usable {
            catalog.push(ModelCatalogEntry {
                id: canonical_model.clone(),
                canonical_model: canonical_model.clone(),
                provider_id: route.provider_id.clone(),
                kind: ModelCatalogKind::Canonical,
            });
        }

        for alias in &route.aliases {
            let alias_key = normalize_model_key(alias);
            insert_route_key(
                &mut routes,
                &alias_key,
                RouteRecord {
                    provider_id: route.provider_id.clone(),
                    canonical_model: canonical_model.clone(),
                    match_kind: RouteMatchKind::Alias,
                    output_sanitization,
                },
            )?;
            if provider.usable {
                catalog.push(ModelCatalogEntry {
                    id: alias.clone(),
                    canonical_model: canonical_model.clone(),
                    provider_id: route.provider_id.clone(),
                    kind: ModelCatalogKind::Alias,
                });
            }
        }
    }

    wildcard_routes.sort_by(|left, right| {
        right
            .prefix
            .len()
            .cmp(&left.prefix.len())
            .then_with(|| left.prefix.cmp(&right.prefix))
    });
    catalog.sort_by(|left, right| left.id.cmp(&right.id));
    Ok((routes, wildcard_routes, catalog))
}

fn insert_route_key(
    routes: &mut BTreeMap<String, RouteRecord>,
    key: &str,
    record: RouteRecord,
) -> Result<(), LLMProxyError> {
    if key.is_empty() {
        return Err(LLMProxyError::alias_conflict(
            "system",
            "route model/alias cannot be empty after normalization",
        ));
    }

    if routes.contains_key(key) {
        return Err(LLMProxyError::alias_conflict(
            "system",
            format!("normalized key '{key}' collides with another enabled route"),
        ));
    }

    routes.insert(key.to_string(), record);
    Ok(())
}

pub fn resolve_provider_keys(config: &LlmConfig) -> BTreeMap<String, String> {
    let mut keys = BTreeMap::new();
    for provider in &config.providers {
        if let Some(secret) = resolve_secret_ref(&provider.auth.api_key) {
            keys.insert(provider.id.clone(), secret);
        }
    }
    keys
}

pub fn resolve_secret_ref(raw: &str) -> Option<String> {
    if let Some(env_name) = raw.strip_prefix("env:") {
        return std::env::var(env_name.trim()).ok();
    }

    if let Some(path) = raw.strip_prefix("file:") {
        return std::fs::read_to_string(path.trim()).ok().map(|value| value.trim().to_string());
    }

    None
}

pub fn resolve_provider_key(
    provider: &LlmProviderConfig,
    resolved_provider_keys: &BTreeMap<String, String>,
) -> Option<String> {
    resolved_provider_keys.get(&provider.id).cloned()
}

pub fn route_provider_id(route: &LlmRouteConfig) -> &str {
    &route.provider_id
}

pub fn select_upstream_credential(
    mode: UpstreamAuthMode,
    route: &RouteResolution,
    request_credential: Option<&str>,
) -> Option<SelectedUpstreamCredential> {
    match mode {
        UpstreamAuthMode::Static => route.api_key.clone().map(|token| SelectedUpstreamCredential {
            token,
            origin: UpstreamCredentialOrigin::Config,
        }),
        UpstreamAuthMode::Passthrough => request_credential
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(|token| SelectedUpstreamCredential {
                token: token.to_string(),
                origin: UpstreamCredentialOrigin::Request,
            }),
    }
}

#[cfg(test)]
mod tests {
    use super::{select_upstream_credential, ModelCatalogKind, ProviderRouteTable};
    use crate::types::{RouteMatchKind, RouteResolution, UpstreamCredentialOrigin};
    use pokrov_config::model::{
        LlmConfig, LlmDefaultsConfig, LlmProviderAuthConfig, LlmProviderConfig, LlmRouteConfig,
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
                auth: LlmProviderAuthConfig {
                    api_key: "env:OPENAI_API_KEY".to_string(),
                    headers: BTreeMap::new().into(),
                },
                timeout_ms: 30000,
                retry_budget: 1,
                enabled: true,
            }],
            routes: vec![LlmRouteConfig {
                model: "gpt-4o-mini".to_string(),
                provider_id: "openai".to_string(),
                aliases: vec!["openai/gpt-4o-mini".to_string()],
                output_sanitization: Some(true),
                enabled: true,
            }],
            defaults: LlmDefaultsConfig {
                profile_id: "strict".to_string(),
                output_sanitization: false,
                stream_sanitization_max_buffer_bytes: 1024 * 1024,
            },
        }
    }

    fn route_record(model: &str, output_sanitization: Option<bool>) -> LlmRouteConfig {
        LlmRouteConfig {
            model: model.to_string(),
            provider_id: "openai".to_string(),
            aliases: Vec::new(),
            output_sanitization,
            enabled: true,
        }
    }

    fn provider(id: &str, api_key: &str) -> LlmProviderConfig {
        LlmProviderConfig {
            id: id.to_string(),
            base_url: format!("http://127.0.0.1:9/{id}"),
            profile_id: None,
            upstream_path: None,
            auth: LlmProviderAuthConfig {
                api_key: api_key.to_string(),
                headers: BTreeMap::new().into(),
            },
            timeout_ms: 1_000,
            retry_budget: 0,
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
            canonical_model: "gpt-4o-mini".to_string(),
            match_kind: RouteMatchKind::Canonical,
            matched_pattern: None,
            api_key: Some("static-key".to_string()),
            upstream_headers: Arc::new(http::HeaderMap::new()),
            timeout_ms: 30_000,
            retry_budget: 1,
            output_sanitization: true,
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
            canonical_model: "gpt-4o-mini".to_string(),
            match_kind: RouteMatchKind::Canonical,
            matched_pattern: None,
            api_key: Some("static-key".to_string()),
            upstream_headers: Arc::new(http::HeaderMap::new()),
            timeout_ms: 30_000,
            retry_budget: 1,
            output_sanitization: true,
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
            canonical_model: "gpt-4o-mini".to_string(),
            match_kind: RouteMatchKind::Canonical,
            matched_pattern: None,
            api_key: Some("static-key".to_string()),
            upstream_headers: Arc::new(http::HeaderMap::new()),
            timeout_ms: 30_000,
            retry_budget: 1,
            output_sanitization: true,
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
            canonical_model: "local-model".to_string(),
            match_kind: RouteMatchKind::Canonical,
            matched_pattern: None,
            api_key: None,
            upstream_headers: Arc::new(http::HeaderMap::new()),
            timeout_ms: 30_000,
            retry_budget: 1,
            output_sanitization: true,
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
}
