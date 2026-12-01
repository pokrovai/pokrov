use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use regex::Regex;

use crate::{
    error::{ConfigError, ValidationIssue},
    model::{
        ApiKeyBinding, CategoryActionsConfig, CustomRuleConfig, DeterministicRecognizerConfig,
        GatewayAuthMode, LlmConfig, LlmProviderConfig, LlmRouteConfig, McpConfig,
        McpServerDefinition, PromptInjectionConfig, PromptInjectionProviderConfig,
        PromptInjectionSourceSetting, ProviderHeaders, RuntimeConfig, SanitizationProfile,
        SecretRef, ToolArgumentConstraints,
    },
    normalize_model_key, wildcard_model_prefix,
    rate_limit::RateLimitConfig,
};

// Guard rules cover definition text, activation references and scope limits;
// they are kept separate from provider and route validation.
mod guards;

pub(crate) use guards::validate_guard_config;

pub fn validate_runtime_config(config: &RuntimeConfig, path: &Path) -> Result<(), ConfigError> {
    let mut issues = Vec::new();

    if config.server.host.trim().is_empty() {
        issues.push(ValidationIssue::new("server.host", "must not be empty"));
    }

    if config.shutdown.drain_timeout_ms == 0 {
        issues.push(ValidationIssue::new("shutdown.drain_timeout_ms", "must be greater than zero"));
    }

    if config.shutdown.grace_period_ms == 0 {
        issues.push(ValidationIssue::new("shutdown.grace_period_ms", "must be greater than zero"));
    }

    if config.shutdown.grace_period_ms < config.shutdown.drain_timeout_ms {
        issues.push(ValidationIssue::new(
            "shutdown.grace_period_ms",
            "must be greater than or equal to drain_timeout_ms",
        ));
    }

    validate_api_key_bindings(&config.security.api_keys, &mut issues);
    validate_sanitization(config, &mut issues);
    validate_llm(config.llm.as_ref(), &mut issues);
    validate_mcp(config.mcp.as_ref(), config.sanitization.enabled, &mut issues);
    validate_prompt_injection(&config.prompt_injection, &mut issues);
    validate_rate_limit(&config.rate_limit, &mut issues);
    validate_identity(config, &mut issues);

    if issues.is_empty() {
        Ok(())
    } else {
        Err(ConfigError::Validation { path: path.to_path_buf(), issues })
    }
}

fn validate_identity(config: &RuntimeConfig, issues: &mut Vec<ValidationIssue>) {
    validate_gateway_mode(config, issues);

    if matches!(config.auth.upstream_auth_mode, crate::model::UpstreamAuthMode::Passthrough)
        && matches!(config.auth.gateway_auth_mode, GatewayAuthMode::ApiKey)
        && config.security.api_keys.is_empty()
    {
        issues.push(ValidationIssue::new(
            "auth.upstream_auth_mode",
            "passthrough_requires_api_key_gateway_auth: security.api_keys must define at least one gateway credential",
        ));
    }
    if matches!(config.auth.upstream_auth_mode, crate::model::UpstreamAuthMode::Passthrough)
        && matches!(config.auth.gateway_auth_mode, GatewayAuthMode::MeshMtls)
        && !config.auth.mesh.require_header
    {
        issues.push(ValidationIssue::new(
            "auth.mesh.require_header",
            "passthrough_requires_mesh_identity_header: auth.mesh.require_header must be true when auth.upstream_auth_mode=passthrough",
        ));
    }
    if config.auth.allow_single_bearer_passthrough
        && !matches!(config.auth.upstream_auth_mode, crate::model::UpstreamAuthMode::Passthrough)
    {
        issues.push(ValidationIssue::new(
            "auth.allow_single_bearer_passthrough",
            "must be false when auth.upstream_auth_mode is not passthrough",
        ));
    }

    if config.identity.resolution_order.is_empty() {
        issues.push(ValidationIssue::new(
            "identity.resolution_order",
            "must contain at least one identity source",
        ));
    }

    if let Some(fallback) = config.identity.fallback_policy_profile.as_ref() {
        if !matches!(fallback.as_str(), "minimal" | "strict" | "custom") {
            issues.push(ValidationIssue::new(
                "identity.fallback_policy_profile",
                "must be one of minimal|strict|custom",
            ));
        }
    }

    for (identity, profile) in &config.identity.profile_bindings {
        if identity.trim().is_empty() {
            issues.push(ValidationIssue::new(
                "identity.profile_bindings",
                "must not contain empty identity keys",
            ));
        }

        if !matches!(profile.as_str(), "minimal" | "strict" | "custom") {
            issues.push(ValidationIssue::new(
                format!("identity.profile_bindings.{identity}"),
                "must be one of minimal|strict|custom",
            ));
        }
    }

    for (identity, profile) in &config.identity.rate_limit_bindings {
        if identity.trim().is_empty() {
            issues.push(ValidationIssue::new(
                "identity.rate_limit_bindings",
                "must not contain empty identity keys",
            ));
        }

        if !config.rate_limit.profiles.contains_key(profile) {
            issues.push(ValidationIssue::new(
                format!("identity.rate_limit_bindings.{identity}"),
                "must reference an existing rate-limit profile",
            ));
        }
    }
}

fn validate_gateway_mode(config: &RuntimeConfig, issues: &mut Vec<ValidationIssue>) {
    match config.auth.gateway_auth_mode {
        GatewayAuthMode::ApiKey => {}
        GatewayAuthMode::InternalMtls => {
            if !config.server.tls.enabled {
                issues.push(ValidationIssue::new(
                    "server.tls.enabled",
                    "must be true when auth.gateway_auth_mode=internal_mtls",
                ));
            }
            if config.server.tls.cert_file.as_deref().unwrap_or("").trim().is_empty() {
                issues.push(ValidationIssue::new(
                    "server.tls.cert_file",
                    "must be set when auth.gateway_auth_mode=internal_mtls",
                ));
            }
            if config.server.tls.key_file.as_deref().unwrap_or("").trim().is_empty() {
                issues.push(ValidationIssue::new(
                    "server.tls.key_file",
                    "must be set when auth.gateway_auth_mode=internal_mtls",
                ));
            }
            if config.server.tls.client_ca_file.as_deref().unwrap_or("").trim().is_empty() {
                issues.push(ValidationIssue::new(
                    "server.tls.client_ca_file",
                    "must be set when auth.gateway_auth_mode=internal_mtls",
                ));
            }
            if !config.server.tls.require_client_cert {
                issues.push(ValidationIssue::new(
                    "server.tls.require_client_cert",
                    "must be true when auth.gateway_auth_mode=internal_mtls",
                ));
            }
            if config.auth.internal_mtls.identity_header.trim().is_empty() {
                issues.push(ValidationIssue::new(
                    "auth.internal_mtls.identity_header",
                    "must not be empty",
                ));
            }
        }
        GatewayAuthMode::MeshMtls => {
            if config.auth.mesh.require_header && config.auth.mesh.identity_header.trim().is_empty()
            {
                issues.push(ValidationIssue::new(
                    "auth.mesh.identity_header",
                    "must not be empty when auth.mesh.require_header=true",
                ));
            }
            if let Some(trust_domain) = config.auth.mesh.required_spiffe_trust_domain.as_ref() {
                if trust_domain.trim().is_empty() {
                    issues.push(ValidationIssue::new(
                        "auth.mesh.required_spiffe_trust_domain",
                        "must not be empty",
                    ));
                }
            }
        }
    }
}

fn validate_rate_limit(config: &RateLimitConfig, issues: &mut Vec<ValidationIssue>) {
    if !config.enabled {
        return;
    }

    if config.profiles.is_empty() {
        issues.push(ValidationIssue::new(
            "rate_limit.profiles",
            "must contain at least one profile when rate limiting is enabled",
        ));
        return;
    }

    if !config.profiles.contains_key(&config.default_profile) {
        issues.push(ValidationIssue::new(
            "rate_limit.default_profile",
            "must reference an existing rate-limit profile",
        ));
    }

    for (profile_id, profile) in &config.profiles {
        let base_path = format!("rate_limit.profiles.{profile_id}");

        if profile.requests_per_minute == 0 {
            issues.push(ValidationIssue::new(
                format!("{base_path}.requests_per_minute"),
                "must be greater than zero",
            ));
        }

        if profile.token_units_per_minute == 0 {
            issues.push(ValidationIssue::new(
                format!("{base_path}.token_units_per_minute"),
                "must be greater than zero",
            ));
        }

        if !(1.0..=5.0).contains(&profile.burst_multiplier) {
            issues.push(ValidationIssue::new(
                format!("{base_path}.burst_multiplier"),
                "must be in range 1.0..=5.0",
            ));
        }
    }
}

fn validate_api_key_bindings(bindings: &[ApiKeyBinding], issues: &mut Vec<ValidationIssue>) {
    let mut unique_bindings = HashSet::new();
    for (idx, binding) in bindings.iter().enumerate() {
        if SecretRef::parse(&binding.key).is_none() {
            issues.push(ValidationIssue::new(
                format!("security.api_keys[{idx}].key"),
                "must use env:VAR or file:/path format",
            ));
        }

        if !matches!(binding.profile.as_str(), "minimal" | "strict" | "custom") {
            issues.push(ValidationIssue::new(
                format!("security.api_keys[{idx}].profile"),
                "must be one of minimal|strict|custom",
            ));
        }

        if !unique_bindings.insert((binding.key.clone(), binding.profile.clone())) {
            issues.push(ValidationIssue::new(
                format!("security.api_keys[{idx}]"),
                "duplicate binding",
            ));
        }
    }
}

fn validate_sanitization(config: &RuntimeConfig, issues: &mut Vec<ValidationIssue>) {
    // The token body length is a value-domain constraint, independent of
    // whether sanitization is enabled for this process.
    if !(8..=64).contains(&config.sanitization.rehydration_token_hex_len) {
        issues.push(ValidationIssue::new(
            "sanitization.rehydration_token_hex_len",
            "must be within 8..=64",
        ));
    }
    if !config.sanitization.enabled {
        return;
    }

    if !matches!(config.sanitization.default_profile.as_str(), "minimal" | "strict" | "custom") {
        issues.push(ValidationIssue::new(
            "sanitization.default_profile",
            "must be one of minimal|strict|custom",
        ));
    }

    validate_profile("minimal", &config.sanitization.profiles.minimal, issues);
    validate_profile("strict", &config.sanitization.profiles.strict, issues);
    validate_profile("custom", &config.sanitization.profiles.custom, issues);
    validate_rehydration_key(config, issues);
}

/// Minimum resolved length of `sanitization.rehydration_key` material.
/// Tokens are HMAC-SHA256 over fragments; 16 bytes (128-bit) is the floor
/// against offline brute force on a known fragment/token pair, with 32+ bytes
/// recommended for real deployments.
const MIN_REHYDRATION_KEY_BYTES: usize = 16;

// The `[PKV_TOKEN]` sentinel requires resolvable key material; otherwise
// deterministic token derivation is impossible and the engine fails closed.
fn validate_rehydration_key(config: &RuntimeConfig, issues: &mut Vec<ValidationIssue>) {
    let marker_used = [
        ("minimal", &config.sanitization.profiles.minimal),
        ("strict", &config.sanitization.profiles.strict),
        ("custom", &config.sanitization.profiles.custom),
    ]
    .into_iter()
    .any(|(_, profile)| profile_uses_reversible_marker(profile));

    if !marker_used {
        return;
    }

    let Some(raw) = config.sanitization.rehydration_key.as_deref() else {
        issues.push(ValidationIssue::new(
            "sanitization.rehydration_key",
            "must be set when any profile uses [PKV_TOKEN] replacement",
        ));
        return;
    };

    let Some(secret_ref) = SecretRef::parse(raw) else {
        issues.push(ValidationIssue::new(
            "sanitization.rehydration_key",
            "must use env:VAR or file:/path format",
        ));
        return;
    };

    // Resolution is checked here so bootstrap reports the real failure —
    // a configured-but-unresolvable reference — instead of a misleading
    // "key not configured" from the engine layer.
    let Some(resolved) = secret_ref.resolve() else {
        issues.push(ValidationIssue::new(
            "sanitization.rehydration_key",
            "references a secret that cannot be resolved (env var unset/empty or file unreadable)",
        ));
        return;
    };

    // HMAC-SHA256 accepts arbitrary key lengths, but tokens are public
    // ciphertext: a short key is brute-forceable from a single known
    // fragment/token pair, which would let an attacker derive tokens for
    // arbitrary fragments and probe the sanitization boundary. The message
    // never echoes key material or its real length.
    if resolved.len() < MIN_REHYDRATION_KEY_BYTES {
        issues.push(ValidationIssue::new(
            "sanitization.rehydration_key",
            "resolved key material is too short; provide at least 16 bytes (32+ recommended)",
        ));
    }
}

fn profile_uses_reversible_marker(profile: &SanitizationProfile) -> bool {
    profile.categories.pii == pokrov_core::types::PolicyAction::Replace
        || profile.custom_rules.iter().any(|rule| {
            rule.replacement.as_deref() == Some(pokrov_core::rehydrate::REVERSIBLE_TEMPLATE)
        })
        || profile.deterministic_recognizers.iter().any(|recognizer| {
            recognizer.replacement.as_deref() == Some(pokrov_core::rehydrate::REVERSIBLE_TEMPLATE)
        })
}

fn validate_profile(
    profile_id: &str,
    profile: &SanitizationProfile,
    issues: &mut Vec<ValidationIssue>,
) {
    // v1 mask operator exposes only a short suffix to reduce re-identification risk.
    if profile.mask_visible_suffix > 8 {
        issues.push(ValidationIssue::new(
            format!("sanitization.profiles.{profile_id}.mask_visible_suffix"),
            "must be in range 0..=8",
        ));
    }

    if profile.max_hits_per_request == 0 {
        issues.push(ValidationIssue::new(
            format!("sanitization.profiles.{profile_id}.max_hits_per_request"),
            "must be greater than zero",
        ));
    }

    validate_categories(profile_id, &profile.categories, issues);

    let mut ids = HashSet::new();
    for (idx, rule) in profile.custom_rules.iter().enumerate() {
        validate_custom_rule(profile_id, idx, profile.allow_empty_matches, rule, issues);

        if !ids.insert(rule.id.clone()) {
            issues.push(ValidationIssue::new(
                format!("sanitization.profiles.{profile_id}.custom_rules[{idx}].id"),
                "must be unique within profile",
            ));
        }
    }

    validate_deterministic_recognizers(profile_id, &profile.deterministic_recognizers, issues);
}

fn validate_deterministic_recognizers(
    profile_id: &str,
    recognizers: &[DeterministicRecognizerConfig],
    issues: &mut Vec<ValidationIssue>,
) {
    let mut recognizer_ids = HashSet::new();

    for (recognizer_idx, recognizer) in recognizers.iter().enumerate() {
        let base_path = format!(
            "sanitization.profiles.{profile_id}.deterministic_recognizers[{recognizer_idx}]"
        );
        if recognizer.id.trim().is_empty() {
            issues.push(ValidationIssue::new(format!("{base_path}.id"), "must not be empty"));
        } else if !recognizer_ids.insert(recognizer.id.clone()) {
            issues.push(ValidationIssue::new(
                format!("{base_path}.id"),
                "must be unique within profile",
            ));
        }

        let mut pattern_ids = HashSet::new();
        for (pattern_idx, pattern) in recognizer.patterns.iter().enumerate() {
            let pattern_path = format!("{base_path}.patterns[{pattern_idx}]");

            if pattern.id.trim().is_empty() {
                issues
                    .push(ValidationIssue::new(format!("{pattern_path}.id"), "must not be empty"));
            } else if !pattern_ids.insert(pattern.id.clone()) {
                issues.push(ValidationIssue::new(
                    format!("{pattern_path}.id"),
                    "must be unique within recognizer",
                ));
            }

            if pattern.expression.trim().is_empty() {
                issues.push(ValidationIssue::new(
                    format!("{pattern_path}.expression"),
                    "must not be empty",
                ));
            } else if let Err(error) = Regex::new(&pattern.expression) {
                issues.push(ValidationIssue::new(
                    format!("{pattern_path}.expression"),
                    format!("must be a valid regular expression: {error}"),
                ));
            }
        }

        for (entry_idx, entry) in recognizer.allowlist_exact.iter().enumerate() {
            if entry.trim().is_empty() {
                issues.push(ValidationIssue::new(
                    format!("{base_path}.allowlist_exact[{entry_idx}]"),
                    "must not be empty",
                ));
            }
        }

        for (entry_idx, entry) in recognizer.denylist_exact.iter().enumerate() {
            if entry.trim().is_empty() {
                issues.push(ValidationIssue::new(
                    format!("{base_path}.denylist_exact[{entry_idx}]"),
                    "must not be empty",
                ));
            }
        }

        if let Some(context) = recognizer.context.as_ref() {
            if context.window == 0 {
                issues.push(ValidationIssue::new(
                    format!("{base_path}.context.window"),
                    "must be greater than zero",
                ));
            }
        }

        if recognizer.action == pokrov_core::types::PolicyAction::Replace
            && recognizer.replacement.is_none()
        {
            issues.push(ValidationIssue::new(
                format!("{base_path}.replacement"),
                "is required when action=replace",
            ));
        }
    }
}

fn validate_categories(
    profile_id: &str,
    categories: &CategoryActionsConfig,
    issues: &mut Vec<ValidationIssue>,
) {
    for (category, action) in [
        ("secrets", Some(categories.secrets)),
        ("pii", Some(categories.pii)),
        ("corporate_markers", Some(categories.corporate_markers)),
        ("custom", categories.custom),
    ] {
        let Some(action) = action else {
            continue;
        };

        if action == pokrov_core::types::PolicyAction::Replace && category != "pii" {
            issues.push(ValidationIssue::new(
                format!("sanitization.profiles.{profile_id}.categories.{category}"),
                "replace action is allowed only for custom rules or the pii category",
            ));
        }
    }
}

fn validate_custom_rule(
    profile_id: &str,
    idx: usize,
    allow_empty_matches: bool,
    rule: &CustomRuleConfig,
    issues: &mut Vec<ValidationIssue>,
) {
    if rule.id.trim().is_empty() {
        issues.push(ValidationIssue::new(
            format!("sanitization.profiles.{profile_id}.custom_rules[{idx}].id"),
            "must not be empty",
        ));
    }

    if rule.pattern.trim().is_empty() {
        issues.push(ValidationIssue::new(
            format!("sanitization.profiles.{profile_id}.custom_rules[{idx}].pattern"),
            "must not be empty",
        ));
        return;
    }

    let Ok(matcher) = Regex::new(&rule.pattern) else {
        issues.push(ValidationIssue::new(
            format!("sanitization.profiles.{profile_id}.custom_rules[{idx}].pattern"),
            "must be a valid regular expression",
        ));
        return;
    };

    if !allow_empty_matches && matcher.is_match("") {
        issues.push(ValidationIssue::new(
            format!("sanitization.profiles.{profile_id}.custom_rules[{idx}].pattern"),
            "must not produce empty matches unless allow_empty_matches=true",
        ));
    }

    if rule.action == pokrov_core::types::PolicyAction::Replace && rule.replacement.is_none() {
        issues.push(ValidationIssue::new(
            format!("sanitization.profiles.{profile_id}.custom_rules[{idx}].replacement"),
            "is required when action=replace",
        ));
    }
}

fn validate_llm(config: Option<&LlmConfig>, issues: &mut Vec<ValidationIssue>) {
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

    for (idx, provider) in config.providers.iter().enumerate() {
        validate_llm_provider(idx, provider, issues);

        if !provider_ids.insert(provider.id.clone()) {
            issues.push(ValidationIssue::new(format!("llm.providers[{idx}].id"), "must be unique"));
        }

        if provider.enabled {
            enabled_provider_ids.insert(provider.id.clone());
        }
    }

    let mut enabled_models = HashSet::new();
    let mut wildcard_patterns = HashSet::new();
    let mut normalized_lookup = HashMap::new();
    for (idx, route) in config.routes.iter().enumerate() {
        validate_llm_route(idx, route, &enabled_provider_ids, issues);

        if !route.enabled {
            continue;
        }

        if route.model.contains('*') {
            let normalized_pattern = match wildcard_model_prefix(&route.model) {
                Some(prefix) => normalize_model_key(prefix),
                None => normalize_model_key(&route.model),
            };
            if !wildcard_patterns.insert(normalized_pattern) {
                issues.push(ValidationIssue::new(
                    format!("llm.routes[{idx}].model"),
                    "must map to at most one enabled wildcard route",
                ));
            }
            continue;
        }

        if !enabled_models.insert(route.model.clone()) {
            issues.push(ValidationIssue::new(
                format!("llm.routes[{idx}].model"),
                "must map to at most one enabled route",
            ));
        }

        let canonical_key = normalize_model_key(&route.model);
        validate_unique_normalized_lookup_key(
            &mut normalized_lookup,
            canonical_key.clone(),
            route.model.as_str(),
            format!("llm.routes[{idx}].model"),
            issues,
        );

        for (alias_idx, alias) in route.aliases.iter().enumerate() {
            let alias_key = normalize_model_key(alias);
            if alias_key == canonical_key {
                issues.push(ValidationIssue::new(
                    format!("llm.routes[{idx}].aliases[{alias_idx}]"),
                    "must not duplicate route model after lower-case normalization",
                ));
                continue;
            }
            validate_unique_normalized_lookup_key(
                &mut normalized_lookup,
                alias_key,
                alias.as_str(),
                format!("llm.routes[{idx}].aliases[{alias_idx}]"),
                issues,
            );
        }
    }
}

fn validate_mcp(
    config: Option<&McpConfig>,
    sanitization_enabled: bool,
    issues: &mut Vec<ValidationIssue>,
) {
    let Some(config) = config else {
        return;
    };

    // `sanitize_arguments` promises pseudonymized tool arguments; without the
    // sanitization engine the handler would forward raw arguments upstream.
    // Reject the misconfiguration at load time — the MCP handler also fails
    // closed at runtime as a second barrier.
    if !sanitization_enabled {
        if config.defaults.sanitize_arguments {
            issues.push(ValidationIssue::new(
                "mcp.defaults.sanitize_arguments",
                "requires sanitization.enabled: true",
            ));
        }
        for (idx, server) in config.servers.iter().enumerate() {
            for (tool, policy) in &server.tools {
                if policy.sanitize_arguments == Some(true) {
                    issues.push(ValidationIssue::new(
                        format!("mcp.servers[{idx}].tools.{tool}.sanitize_arguments"),
                        "requires sanitization.enabled: true",
                    ));
                }
            }
        }
    }

    if config.servers.is_empty() {
        issues.push(ValidationIssue::new("mcp.servers", "must contain at least one server"));
    }

    if !matches!(config.defaults.profile_id.as_str(), "minimal" | "strict" | "custom") {
        issues.push(ValidationIssue::new(
            "mcp.defaults.profile_id",
            "must be one of minimal|strict|custom",
        ));
    }

    if !(100..=120_000).contains(&config.defaults.upstream_timeout_ms) {
        issues.push(ValidationIssue::new(
            "mcp.defaults.upstream_timeout_ms",
            "must be in range 100..=120000",
        ));
    }

    let mut server_ids = HashSet::new();
    let mut enabled_endpoints = HashSet::new();
    for (idx, server) in config.servers.iter().enumerate() {
        let server_path = format!("mcp.servers[{idx}]");
        validate_mcp_server(idx, server, issues);

        if !server_ids.insert(server.id.clone()) {
            issues.push(ValidationIssue::new(format!("{server_path}.id"), "must be unique"));
        }

        if server.enabled && !enabled_endpoints.insert(server.endpoint.clone()) {
            issues.push(ValidationIssue::new(
                format!("{server_path}.endpoint"),
                "must be unique for enabled servers",
            ));
        }
    }
}

fn validate_prompt_injection(config: &PromptInjectionConfig, issues: &mut Vec<ValidationIssue>) {
    if !config.enabled {
        return;
    }

    if matches!(config.provider, PromptInjectionProviderConfig::None) {
        issues.push(ValidationIssue::new(
            "prompt_injection.provider",
            "must be configured when prompt_injection.enabled=true",
        ));
    }

    if !(0.0 < config.threshold && config.threshold <= 1.0) {
        issues.push(ValidationIssue::new("prompt_injection.threshold", "must be in range (0, 1]"));
    }

    if config.timeout_ms == 0 {
        issues
            .push(ValidationIssue::new("prompt_injection.timeout_ms", "must be greater than zero"));
    }

    match &config.provider {
        PromptInjectionProviderConfig::Onnx { model, model_path, tokenizer_path, .. } => {
            if model.trim().is_empty() {
                issues.push(ValidationIssue::new(
                    "prompt_injection.provider.model",
                    "must not be empty",
                ));
            }
            if model_path.trim().is_empty() {
                issues.push(ValidationIssue::new(
                    "prompt_injection.provider.model_path",
                    "must not be empty",
                ));
            }
            if tokenizer_path.trim().is_empty() {
                issues.push(ValidationIssue::new(
                    "prompt_injection.provider.tokenizer_path",
                    "must not be empty",
                ));
            }
        }
        PromptInjectionProviderConfig::Static { static_match, static_score } => {
            // An empty marker list scores 0.0 on everything: `action: block`
            // would then protect nothing while looking configured.
            if static_match.iter().all(|marker| marker.trim().is_empty()) {
                issues.push(ValidationIssue::new(
                    "prompt_injection.provider.static_match",
                    "must contain at least one non-empty marker",
                ));
            }
            if !(0.0..=1.0).contains(static_score) {
                issues.push(ValidationIssue::new(
                    "prompt_injection.provider.static_score",
                    "must be in range 0..=1",
                ));
            }
        }
        PromptInjectionProviderConfig::None => {}
    }

    // `max_tokens` covers the full model input including special tokens, so
    // a usable window requires room for them plus at least one content token.
    if config.chunking.max_tokens < 3 {
        issues.push(ValidationIssue::new(
            "prompt_injection.chunking.max_tokens",
            "must be >= 3 (special tokens plus at least one content token)",
        ));
    }
    if config.chunking.overlap_tokens >= config.chunking.max_tokens.saturating_sub(2) {
        issues.push(ValidationIssue::new(
            "prompt_injection.chunking.overlap_tokens",
            "must be smaller than max_tokens minus reserved special tokens",
        ));
    }
    if config.chunking.max_chunks == 0 {
        issues.push(ValidationIssue::new(
            "prompt_injection.chunking.max_chunks",
            "must be greater than zero",
        ));
    }
    if config.chunking.max_content_bytes == 0 {
        issues.push(ValidationIssue::new(
            "prompt_injection.chunking.max_content_bytes",
            "must be greater than zero",
        ));
    }

    // Content beyond the chunk budget degrades as `content_truncated`; a byte
    // cap so far above coverage that truncation is guaranteed is almost always
    // a misconfiguration. 32 bytes/token is a deliberately generous ceiling —
    // even long BPE tokens average well under it — so this only fires on
    // configs that can never succeed.
    if matches!(config.provider, PromptInjectionProviderConfig::Onnx { .. }) {
        let content_window = config.chunking.max_tokens;
        let step = content_window.saturating_sub(config.chunking.overlap_tokens);
        let covered_tokens = content_window
            .saturating_add(config.chunking.max_chunks.saturating_sub(1).saturating_mul(step));
        if config.chunking.max_content_bytes > covered_tokens.saturating_mul(32) {
            issues.push(ValidationIssue::new(
                "prompt_injection.chunking.max_content_bytes",
                "exceeds even a generous token-to-byte coverage bound of the \
                 configured chunk limits; the tail would always degrade",
            ));
        }
    }

    for (name, setting) in [
        ("mcp_tool_output", &config.sources.mcp_tool_output),
        ("mcp_tool_description", &config.sources.mcp_tool_description),
        ("mcp_resource", &config.sources.mcp_resource),
        ("mcp_prompt", &config.sources.mcp_prompt),
        ("rag", &config.sources.rag),
    ] {
        if let PromptInjectionSourceSetting::Detailed { threshold: Some(threshold), .. } = setting {
            if !(0.0 < *threshold && *threshold <= 1.0) {
                issues.push(ValidationIssue::new(
                    format!("prompt_injection.sources.{name}.threshold"),
                    "must be in range (0, 1]",
                ));
            }
        }
    }
}

fn validate_mcp_server(
    idx: usize,
    server: &McpServerDefinition,
    issues: &mut Vec<ValidationIssue>,
) {
    let server_path = format!("mcp.servers[{idx}]");

    if server.id.len() < 2 || server.id.len() > 64 {
        issues.push(ValidationIssue::new(
            format!("{server_path}.id"),
            "length must be in range 2..=64",
        ));
    }

    if !server.id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-') {
        issues.push(ValidationIssue::new(
            format!("{server_path}.id"),
            "must match ^[a-zA-Z0-9_\\-]+$",
        ));
    }

    if !is_valid_provider_base_url(&server.endpoint) {
        issues.push(ValidationIssue::new(
            format!("{server_path}.endpoint"),
            "must be a valid http/https URL",
        ));
    }

    let mut allowed_tools = HashSet::new();
    for (tool_idx, tool) in server.allowed_tools.iter().enumerate() {
        if tool.trim().is_empty() {
            issues.push(ValidationIssue::new(
                format!("{server_path}.allowed_tools[{tool_idx}]"),
                "must not be empty",
            ));
        }
        if !allowed_tools.insert(tool.clone()) {
            issues.push(ValidationIssue::new(
                format!("{server_path}.allowed_tools[{tool_idx}]"),
                "duplicate tool id",
            ));
        }
    }

    if server.enabled && server.allowed_tools.is_empty() {
        issues.push(ValidationIssue::new(
            format!("{server_path}.allowed_tools"),
            "must contain at least one tool id when server is enabled",
        ));
    }

    let mut blocked_tools = HashSet::new();
    for (tool_idx, tool) in server.blocked_tools.iter().enumerate() {
        if tool.trim().is_empty() {
            issues.push(ValidationIssue::new(
                format!("{server_path}.blocked_tools[{tool_idx}]"),
                "must not be empty",
            ));
        }
        if !blocked_tools.insert(tool.clone()) {
            issues.push(ValidationIssue::new(
                format!("{server_path}.blocked_tools[{tool_idx}]"),
                "duplicate tool id",
            ));
        }

        if allowed_tools.contains(tool) {
            issues.push(ValidationIssue::new(
                format!("{server_path}.blocked_tools[{tool_idx}]"),
                "blocked tool cannot be listed in allowed_tools",
            ));
        }
    }

    for (tool_name, policy) in &server.tools {
        if !server.allowed_tools.iter().any(|name| name == tool_name) {
            issues.push(ValidationIssue::new(
                format!("{server_path}.tools.{tool_name}"),
                "tool policy key must reference an allowlisted tool",
            ));
        }

        if let Some(schema) = policy.argument_schema.as_ref() {
            if !schema.is_object() {
                issues.push(ValidationIssue::new(
                    format!("{server_path}.tools.{tool_name}.argument_schema"),
                    "must be a JSON object schema fragment",
                ));
            }
        }

        validate_mcp_constraints(
            &format!("{server_path}.tools.{tool_name}.argument_constraints"),
            &policy.argument_constraints,
            issues,
        );
    }
}

fn validate_mcp_constraints(
    path: &str,
    constraints: &ToolArgumentConstraints,
    issues: &mut Vec<ValidationIssue>,
) {
    if let Some(max_depth) = constraints.max_depth {
        if max_depth == 0 || max_depth > 16 {
            issues
                .push(ValidationIssue::new(format!("{path}.max_depth"), "must be in range 1..=16"));
        }
    }

    if let Some(max_string_length) = constraints.max_string_length {
        if max_string_length == 0 || max_string_length > 16_384 {
            issues.push(ValidationIssue::new(
                format!("{path}.max_string_length"),
                "must be in range 1..=16384",
            ));
        }
    }

    let required: HashSet<&str> = constraints.required_keys.iter().map(String::as_str).collect();
    for (idx, key) in constraints.forbidden_keys.iter().enumerate() {
        if required.contains(key.as_str()) {
            issues.push(ValidationIssue::new(
                format!("{path}.forbidden_keys[{idx}]"),
                "must not overlap with required_keys",
            ));
        }
    }
}

fn validate_llm_provider(
    idx: usize,
    provider: &LlmProviderConfig,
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

fn validate_llm_route(
    idx: usize,
    route: &LlmRouteConfig,
    enabled_provider_ids: &HashSet<String>,
    issues: &mut Vec<ValidationIssue>,
) {
    let route_path = format!("llm.routes[{idx}]");

    if route.model.trim().is_empty() || route.model.len() > 128 {
        issues.push(ValidationIssue::new(
            format!("{route_path}.model"),
            "length must be in range 1..=128",
        ));
    }

    if route.model.contains('*') {
        if wildcard_model_prefix(&route.model).is_none() {
            issues.push(ValidationIssue::new(
                format!("{route_path}.model"),
                "wildcard model must be a single trailing '*' with no interior '*' or whitespace before it",
            ));
        }

        if !route.aliases.is_empty() {
            issues.push(ValidationIssue::new(
                format!("{route_path}.aliases"),
                "must be empty for wildcard routes",
            ));
        }
    }

    if route.provider_id.len() < 2 || route.provider_id.len() > 64 {
        issues.push(ValidationIssue::new(
            format!("{route_path}.provider_id"),
            "length must be in range 2..=64",
        ));
    }

    if route.enabled && !enabled_provider_ids.contains(&route.provider_id) {
        issues.push(ValidationIssue::new(
            format!("{route_path}.provider_id"),
            "must reference an existing enabled provider",
        ));
    }

    for (alias_idx, alias) in route.aliases.iter().enumerate() {
        if alias.trim().is_empty() || alias.len() > 128 {
            issues.push(ValidationIssue::new(
                format!("{route_path}.aliases[{alias_idx}]"),
                "length must be in range 1..=128",
            ));
        }
    }
}

fn validate_unique_normalized_lookup_key(
    keys: &mut HashMap<String, String>,
    normalized_key: String,
    raw_value: &str,
    path: String,
    issues: &mut Vec<ValidationIssue>,
) {
    if normalized_key.is_empty() {
        issues.push(ValidationIssue::new(path, "must not be empty after normalization"));
        return;
    }

    if let Some(existing) = keys.insert(normalized_key.clone(), raw_value.to_string()) {
        issues.push(ValidationIssue::new(
            path,
            format!("alias_conflict_after_normalization: collides with '{existing}'"),
        ));
    }
}

fn is_valid_provider_base_url(value: &str) -> bool {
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

#[cfg(test)]
#[path = "validate_tests.rs"]
mod tests;
