use std::collections::{HashMap, HashSet};

use crate::{
    error::ValidationIssue,
    model::{
        AuthConfig, LlmConfig, LlmProviderConfig, ProviderHeaders, RuntimeConfig, SecretRef,
        UpstreamAuthMode,
    },
};

use super::validate_guard_config;

// Route model, alias and wildcard claim validation lives in a sibling module
// to keep this provider validation file within the size limit.
#[path = "llm_routes.rs"]
mod routes;

const CODEX_FORBIDDEN_ACCOUNT_HEADER: &str = "chatgpt-account-id";
const CODEX_FORBIDDEN_GATEWAY_HEADER: &str = "x-pokrov-api-key";

pub(super) fn validate_llm(
    config: Option<&LlmConfig>,
    auth: &AuthConfig,
    issues: &mut Vec<ValidationIssue>,
) {
    let Some(config) = config else {
        return;
    };

    validate_guard_config(config, issues);

    if config.providers.is_empty() {
        issues.push(ValidationIssue::new("llm.providers", "must contain at least one provider"));
    }

    if config.routes.is_empty() {
        issues.push(ValidationIssue::new("llm.routes", "must contain at least one route"));
    }

    if !matches!(config.defaults.profile_id.as_str(), "minimal" | "strict" | "custom") {
        issues.push(ValidationIssue::new(
            "llm.defaults.profile_id",
            "must be one of minimal|strict|custom",
        ));
    }

    if !(1_024..=16 * 1024 * 1024).contains(&config.defaults.stream_sanitization_max_buffer_bytes) {
        issues.push(ValidationIssue::new(
            "llm.defaults.stream_sanitization_max_buffer_bytes",
            "must be in range 1024..=16777216",
        ));
    }

    let mut provider_ids = HashSet::new();
    let mut enabled_provider_ids = HashSet::new();
    let mut enabled_native_modes = HashMap::new();

    for (idx, provider) in config.providers.iter().enumerate() {
        validate_llm_provider(idx, provider, auth.upstream_auth_mode, issues);

        if !provider_ids.insert(provider.id.clone()) {
            issues.push(ValidationIssue::new(format!("llm.providers[{idx}].id"), "must be unique"));
        }

        if provider.enabled {
            enabled_provider_ids.insert(provider.id.clone());
            if provider.codex_passthrough {
                enabled_native_modes.insert(
                    provider.id.clone(),
                    provider.effective_upstream_auth_mode(auth.upstream_auth_mode),
                );
            }
        }
    }

    routes::validate_llm_routes(
        &config.routes,
        &enabled_provider_ids,
        &enabled_native_modes,
        issues,
    );
}

fn validate_llm_provider(
    idx: usize,
    provider: &LlmProviderConfig,
    global_upstream_auth_mode: UpstreamAuthMode,
    issues: &mut Vec<ValidationIssue>,
) {
    let provider_path = format!("llm.providers[{idx}]");

    if provider.id.len() < 2 || provider.id.len() > 64 {
        issues.push(ValidationIssue::new(
            format!("{provider_path}.id"),
            "length must be in range 2..=64",
        ));
    }

    if !provider.id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-') {
        issues.push(ValidationIssue::new(
            format!("{provider_path}.id"),
            "must match ^[a-zA-Z0-9_\\-]+$",
        ));
    }

    if !is_valid_provider_base_url(&provider.base_url) {
        issues.push(ValidationIssue::new(
            format!("{provider_path}.base_url"),
            "must be a valid http/https URL",
        ));
    }

    if let Some(profile_id) = provider.profile_id.as_deref() {
        if !matches!(profile_id, "minimal" | "strict" | "custom") {
            issues.push(ValidationIssue::new(
                format!("{provider_path}.profile_id"),
                "must be one of minimal|strict|custom",
            ));
        }
    }

    if let Some(upstream_path) = provider.upstream_path.as_ref() {
        if !is_valid_upstream_path(upstream_path) {
            issues.push(ValidationIssue::new(
                format!("{provider_path}.upstream_path"),
                "must be a normalized absolute path without traversal, query/fragment, repeated slashes, or trailing slash",
            ));
        }
    }

    let auth_api_key = provider.auth.api_key.trim();
    if !auth_api_key.is_empty() && SecretRef::parse(auth_api_key).is_none() {
        issues.push(ValidationIssue::new(
            format!("{provider_path}.auth.api_key"),
            "must use env:VAR or file:/path format when provided",
        ));
    }

    validate_llm_provider_headers(&provider_path, &provider.auth.headers, issues);

    if provider.codex_passthrough {
        validate_codex_passthrough_provider(
            &provider_path,
            provider,
            global_upstream_auth_mode,
            issues,
        );
    }

    if !(100..=600_000).contains(&provider.timeout_ms) {
        issues.push(ValidationIssue::new(
            format!("{provider_path}.timeout_ms"),
            "must be in range 100..=600000",
        ));
    }

    if provider.retry_budget > 3 {
        issues.push(ValidationIssue::new(
            format!("{provider_path}.retry_budget"),
            "must be in range 0..=3",
        ));
    }
}

fn validate_codex_passthrough_provider(
    provider_path: &str,
    provider: &LlmProviderConfig,
    global_upstream_auth_mode: UpstreamAuthMode,
    issues: &mut Vec<ValidationIssue>,
) {
    let effective_mode = provider.effective_upstream_auth_mode(global_upstream_auth_mode);
    match effective_mode {
        UpstreamAuthMode::Static => {
            if provider.auth.api_key.trim().is_empty() {
                issues.push(ValidationIssue::new(
                    format!("{provider_path}.auth.api_key"),
                    "must be configured when codex_passthrough=true and the effective upstream_auth_mode is static",
                ));
            }
        }
        UpstreamAuthMode::Passthrough => {
            if !provider.auth.api_key.trim().is_empty() {
                issues.push(ValidationIssue::new(
                    format!("{provider_path}.auth.api_key"),
                    "must not be configured when codex_passthrough=true and the effective upstream_auth_mode is passthrough",
                ));
            }
        }
    }

    if !is_valid_codex_base_url(&provider.base_url) {
        issues.push(ValidationIssue::new(
            format!("{provider_path}.base_url"),
            "must be an http or https URL with a nonempty authority and no embedded credentials, query, or fragment when codex_passthrough=true",
        ));
    }

    for name in provider.auth.headers.keys() {
        let normalized_name = name.to_ascii_lowercase();
        let header_path = format!("{provider_path}.auth.headers.{name}");
        if normalized_name == CODEX_FORBIDDEN_ACCOUNT_HEADER {
            issues.push(ValidationIssue::new(
                header_path,
                "must not configure a static Chatgpt-Account-Id header when codex_passthrough=true",
            ));
        } else if normalized_name == CODEX_FORBIDDEN_GATEWAY_HEADER {
            issues.push(ValidationIssue::new(
                header_path,
                "must not configure the gateway key header when codex_passthrough=true",
            ));
        }
    }
}

fn is_valid_codex_base_url(value: &str) -> bool {
    let trimmed = value.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"));
    let Some(rest) = rest else {
        return false;
    };
    if trimmed.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return false;
    }
    if rest.is_empty() || rest.contains('?') || rest.contains('#') {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or_default();
    !authority.is_empty() && !authority.contains('@')
}

/// Headers Pokrov manages itself or that are meaningless/hop-by-hop for the
/// upstream HTTP client; letting config override them would corrupt framing
/// or bypass the dedicated credential path.
const RESERVED_LLM_PROVIDER_HEADERS: [&str; 13] = [
    "authorization",
    "proxy-authorization",
    "proxy-authenticate",
    "host",
    "content-length",
    "content-type",
    "connection",
    "transfer-encoding",
    "upgrade",
    "te",
    "trailer",
    "proxy-connection",
    "keep-alive",
];

fn validate_llm_provider_headers(
    provider_path: &str,
    headers: &ProviderHeaders,
    issues: &mut Vec<ValidationIssue>,
) {
    // Header names are case-insensitive, so duplicates must be detected on the
    // lower-cased form while preserving the configured spelling in issue paths.
    let mut normalized_names = HashSet::new();

    for (name, value) in headers {
        let header_path = format!("{provider_path}.auth.headers.{name}");
        let normalized_name = name.to_ascii_lowercase();

        if !is_valid_http_header_name(name) {
            issues.push(ValidationIssue::new(
                header_path.clone(),
                "must be a valid HTTP header token name",
            ));
        }

        if RESERVED_LLM_PROVIDER_HEADERS.contains(&normalized_name.as_str()) {
            issues.push(ValidationIssue::new(
                header_path.clone(),
                "must not override a reserved or hop-by-hop header",
            ));
        }

        if !normalized_names.insert(normalized_name) {
            issues.push(ValidationIssue::new(
                header_path.clone(),
                "must not duplicate another header name case-insensitively",
            ));
        }

        if SecretRef::parse(value).is_none() {
            issues.push(ValidationIssue::new(
                header_path,
                "must use env:VAR or file:/path format when provided",
            ));
        }
    }
}

/// Punctuation allowed by RFC 7230 `tchar` in addition to ASCII alphanumerics.
const HTTP_TOKEN_PUNCTUATION: &str = "!#$%&'*+-.^_`|~";

fn is_valid_http_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || HTTP_TOKEN_PUNCTUATION.contains(ch))
}

fn is_valid_upstream_path(value: &str) -> bool {
    if !value.starts_with('/') {
        return false;
    }
    if value.len() > 1 && value.ends_with('/') {
        return false;
    }
    if value.contains('?') || value.contains('#') || value.contains("//") {
        return false;
    }

    !value.split('/').skip(1).any(|segment| segment == "." || segment == "..")
}

pub(super) fn is_valid_provider_base_url(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }

    let has_http_scheme = trimmed.starts_with("http://") || trimmed.starts_with("https://");
    if !has_http_scheme {
        return false;
    }

    if let Some(rest) = trimmed.split("://").nth(1) {
        return !rest.trim().is_empty();
    }

    false
}

pub(super) fn has_enabled_provider_passthrough(config: &RuntimeConfig) -> bool {
    config.llm.as_ref().is_some_and(|llm| {
        llm.providers.iter().any(|provider| {
            provider.enabled
                && matches!(
                    provider.effective_upstream_auth_mode(config.auth.upstream_auth_mode),
                    UpstreamAuthMode::Passthrough
                )
        })
    })
}

pub(super) fn has_enabled_native_route(config: &RuntimeConfig) -> bool {
    let Some(llm) = config.llm.as_ref() else {
        return false;
    };
    let native_provider_ids: HashSet<&str> = llm
        .providers
        .iter()
        .filter(|provider| provider.enabled && provider.codex_passthrough)
        .map(|provider| provider.id.as_str())
        .collect();
    if native_provider_ids.is_empty() {
        return false;
    }
    llm.routes
        .iter()
        .any(|route| route.enabled && native_provider_ids.contains(route.provider_id.as_str()))
}
