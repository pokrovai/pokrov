use std::{collections::BTreeMap, sync::Arc};

use http::{header::{HeaderName, HeaderValue}, HeaderMap};
use pokrov_config::{
    model::{GuardCarrier, GuardIdList, LlmConfig, LlmProviderConfig, LlmRouteConfig},
    normalize_model_key, UpstreamAuthMode,
};

use crate::{
    errors::LLMProxyError,
    guards::CompiledGuardPlan,
    types::{
        RouteMatchKind, RouteResolution, SelectedUpstreamCredential, UpstreamCredentialOrigin,
    },
};

mod build;
mod guards;
/// Slot-aware native route selection, shape selection and mode preflight.
mod native;
/// Wildcard route records, longest-prefix matching and prefix substitution.
mod wildcard;
use build::build_route_map;
use wildcard::{match_wildcard, WildcardEntry, WildcardRouteRecord};

const NATIVE_UNMATCHED_MODEL_LABEL: &str = "<unmatched>";

#[derive(Debug, Clone)]
struct ProviderRecord {
    id: String,
    profile_id: Option<String>,
    base_url: String,
    effective_upstream_path: String,
    codex_passthrough: bool,
    upstream_auth_mode: Option<UpstreamAuthMode>,
    api_key: Option<String>,
    upstream_headers: Arc<HeaderMap>,
    timeout_ms: u64,
    retry_budget: u8,
    usable: bool,
    guards: Option<GuardIdList>,
    guard_carrier: Option<GuardCarrier>,
}

#[derive(Debug, Clone)]
struct RouteRecord {
    provider_id: String,
    /// Index in the configured route list, used only for safe startup
    /// diagnostics. Never model- or client-facing.
    config_route_index: usize,
    canonical_model: String,
    match_kind: RouteMatchKind,
    output_sanitization: bool,
    guard_carrier: GuardCarrier,
    guard_plan: Option<Arc<CompiledGuardPlan>>,
}

/// Records claiming one normalized key: legacy for ordinary endpoints, up to
/// one static and one passthrough native record selected by credential shape.
#[derive(Debug, Clone)]
struct RouteEntry<R> {
    legacy: Option<R>,
    native: [Option<R>; 2],
}

impl<R> Default for RouteEntry<R> {
    fn default() -> Self {
        Self { legacy: None, native: [None, None] }
    }
}

impl<R> RouteEntry<R> {
    fn records(&self) -> impl Iterator<Item = &R> {
        self.legacy.iter().chain(self.native.iter().flatten())
    }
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

#[derive(Clone, Copy)]
enum MatchedRoute<'a> {
    Exact(&'a RouteRecord),
    Wildcard(&'a WildcardRouteRecord),
}

impl<'a> MatchedRoute<'a> {
    fn provider_id(&self) -> &'a str {
        match self {
            Self::Exact(route) => &route.provider_id,
            Self::Wildcard(route) => &route.provider_id,
        }
    }
}

/// Winning normalized entry for a model, before any slot selection.
enum MatchedEntry<'a> {
    Exact(&'a RouteEntry<RouteRecord>),
    Wildcard(&'a WildcardEntry),
}

impl<'a> MatchedEntry<'a> {
    fn legacy(&self) -> Option<MatchedRoute<'a>> {
        match self {
            Self::Exact(entry) => entry.legacy.as_ref().map(MatchedRoute::Exact),
            Self::Wildcard(entry) => entry.legacy.as_ref().map(MatchedRoute::Wildcard),
        }
    }

    fn native_candidates(&self) -> [Option<MatchedRoute<'a>>; 2] {
        match self {
            Self::Exact(entry) => [
                entry.native[0].as_ref().map(MatchedRoute::Exact),
                entry.native[1].as_ref().map(MatchedRoute::Exact),
            ],
            Self::Wildcard(entry) => [
                entry.native[0].as_ref().map(MatchedRoute::Wildcard),
                entry.native[1].as_ref().map(MatchedRoute::Wildcard),
            ],
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProviderRouteTable {
    default_profile_id: String,
    stream_sanitization_max_buffer_bytes: usize,
    providers: BTreeMap<String, ProviderRecord>,
    routes: BTreeMap<String, RouteEntry<RouteRecord>>,
    wildcard_routes: Vec<WildcardEntry>,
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
        match self.match_entry(model) {
            Some(MatchedEntry::Exact(_)) => model.to_string(),
            Some(MatchedEntry::Wildcard(wildcard)) => {
                wildcard.pattern().unwrap_or(model).to_string()
            }
            None => model.to_string(),
        }
    }

    pub fn resolve(&self, request_id: &str, model: &str) -> Result<RouteResolution, LLMProxyError> {
        let Some(matched) = self.match_route(model) else {
            return Err(LLMProxyError::model_not_routed(request_id, model.to_string()));
        };
        self.provider_resolution(request_id, model, matched, false)
    }

    /// Returns the winning provider's effective upstream auth mode without
    /// copying credentials. Unmatched models and native-only winners retain
    /// the global mode because legacy dispatch rejects them as not routed.
    pub(crate) fn upstream_auth_mode_for_model(
        &self,
        model: &str,
        global: UpstreamAuthMode,
    ) -> UpstreamAuthMode {
        let Some(matched) = self.match_route(model) else {
            return global;
        };
        let Some(provider) = self.providers.get(matched.provider_id()) else {
            return global;
        };
        if provider.codex_passthrough {
            return global;
        }
        provider.upstream_auth_mode.unwrap_or(global)
    }

    fn match_entry(&self, model: &str) -> Option<MatchedEntry<'_>> {
        let normalized_model = normalize_model_key(model);
        if let Some(entry) = self.routes.get(&normalized_model) {
            return Some(MatchedEntry::Exact(entry));
        }

        match_wildcard(&self.wildcard_routes, &normalized_model).map(MatchedEntry::Wildcard)
    }

    fn match_route(&self, model: &str) -> Option<MatchedRoute<'_>> {
        self.match_entry(model)?.legacy()
    }

    fn provider_resolution(
        &self,
        request_id: &str,
        requested_model: &str,
        matched: MatchedRoute<'_>,
        native: bool,
    ) -> Result<RouteResolution, LLMProxyError> {
        let provider_id = matched.provider_id();
        let provider = self.providers.get(provider_id).ok_or_else(|| {
            LLMProxyError::route_unavailable(
                request_id,
                Some(provider_id.to_string()),
                "provider is unavailable",
            )
        })?;
        if provider.codex_passthrough != native {
            let label = if native { NATIVE_UNMATCHED_MODEL_LABEL } else { requested_model };
            return Err(LLMProxyError::model_not_routed(request_id, label.to_string()));
        }
        if !provider.usable {
            return Err(LLMProxyError::route_unavailable(
                request_id,
                Some(provider_id.to_string()),
                "provider is unavailable",
            ));
        }

        let (
            canonical_model,
            match_kind,
            matched_pattern,
            output_sanitization,
            guard_carrier,
            guard_plan,
        ) = match matched {
            MatchedRoute::Exact(route) => (
                route.canonical_model.clone(),
                route.match_kind,
                None,
                route.output_sanitization,
                route.guard_carrier,
                route.guard_plan.clone(),
            ),
            MatchedRoute::Wildcard(route) => (
                route.canonical_model(requested_model),
                RouteMatchKind::Wildcard,
                Some(route.pattern.clone()),
                route.output_sanitization,
                route.guard_carrier,
                route.guard_plan.clone(),
            ),
        };

        Ok(RouteResolution {
            provider_id: provider.id.clone(),
            provider_profile_id: provider.profile_id.clone(),
            base_url: provider.base_url.clone(),
            effective_upstream_path: provider.effective_upstream_path.clone(),
            codex_passthrough: provider.codex_passthrough,
            upstream_auth_mode: provider.upstream_auth_mode,
            canonical_model,
            match_kind,
            matched_pattern,
            api_key: provider.api_key.clone(),
            upstream_headers: Arc::clone(&provider.upstream_headers),
            timeout_ms: provider.timeout_ms,
            retry_budget: provider.retry_budget,
            output_sanitization,
            guard_carrier,
            guard_plan,
            stream_sanitization_max_buffer_bytes: self.stream_sanitization_max_buffer_bytes,
        })
    }
}

/// Routes remain selectable even when their provider is unavailable; readiness
/// only turns true when at least one enabled route has a usable provider.
fn route_table_has_usable_provider(
    providers: &BTreeMap<String, ProviderRecord>,
    routes: &BTreeMap<String, RouteEntry<RouteRecord>>,
    wildcard_routes: &[WildcardEntry],
) -> bool {
    let usable = |provider_id: &str| providers.get(provider_id).is_some_and(|p| p.usable);
    routes.values().any(|entry| entry.records().any(|route| usable(&route.provider_id)))
        || wildcard_routes
            .iter()
            .any(|entry| entry.records().any(|route| usable(&route.provider_id)))
}

fn build_provider_map(
    config: &LlmConfig,
    resolved_provider_keys: &BTreeMap<String, String>,
    resolved_provider_headers: &BTreeMap<String, BTreeMap<String, String>>,
) -> BTreeMap<String, ProviderRecord> {
    let mut providers = BTreeMap::new();

    for provider in config.providers.iter().filter(|provider| provider.enabled) {
        let configured_api_key = provider.auth.api_key.trim();
        let mut usable = true;

        let api_key = if configured_api_key.is_empty() {
            None
        } else if let Some(key) = resolved_provider_keys.get(&provider.id) {
            let trimmed = key.trim();
            if HeaderValue::from_str(trimmed).is_err() {
                usable = false;
                warn_invalid_provider_key(&provider.id);
                None
            } else {
                Some(trimmed.to_string())
            }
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
                    .unwrap_or(provider.default_upstream_path())
                    .to_string(),
                codex_passthrough: provider.codex_passthrough,
                upstream_auth_mode: provider.upstream_auth_mode,
                api_key,
                upstream_headers: Arc::new(upstream_headers),
                timeout_ms: provider.timeout_ms,
                retry_budget: provider.retry_budget,
                usable,
                guards: provider.guards.clone(),
                guard_carrier: provider.guard_carrier,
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

/// The resolved key value is deliberately absent from diagnostics; only the
/// provider identifies the failing binding.
fn warn_invalid_provider_key(provider_id: &str) {
    tracing::warn!(
        component = "llm_proxy",
        action = "llm_provider_key_invalid",
        provider_id = provider_id,
        "resolved provider auth key is invalid; provider marked unavailable"
    );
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
    global_mode: UpstreamAuthMode,
    route: &RouteResolution,
    request_credential: Option<&str>,
) -> Option<SelectedUpstreamCredential> {
    match route.effective_auth_mode(global_mode) {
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
mod codex_dual_tests;
#[cfg(test)]
mod codex_static_tests;
#[cfg(test)]
mod codex_tests;
#[cfg(test)]
mod prefix_alias_tests;
#[cfg(test)]
mod tests;
