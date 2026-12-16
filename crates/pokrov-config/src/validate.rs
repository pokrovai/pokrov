use std::{collections::HashSet, path::Path};

use regex::Regex;

use crate::{
    error::{ConfigError, ValidationIssue},
    model::{
        ApiKeyBinding, CategoryAction, CategoryActionsConfig, DeterministicRecognizerConfig,
        GatewayAuthMode, RuntimeConfig, SanitizationProfile, SecretRef, UpstreamAuthMode,
    },
    rate_limit::RateLimitConfig,
};

// Guard rules cover definition text, activation references and scope limits;
// they are kept separate from provider and route validation.
mod guards;

pub(crate) use guards::validate_guard_config;

mod dictionary;
mod rule_action;
// LLM provider, route, header and native passthrough validation.
mod llm;
// MCP server, tool allowlist and argument constraint validation.
mod mcp;
// Prompt-injection provider, chunking and source threshold validation.
mod prompt_injection;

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
    llm::validate_llm(config.llm.as_ref(), &config.auth, &mut issues);
    mcp::validate_mcp(config.mcp.as_ref(), config.sanitization.enabled, &mut issues);
    prompt_injection::validate_prompt_injection(&config.prompt_injection, &mut issues);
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

    let passthrough_active =
        matches!(config.auth.upstream_auth_mode, UpstreamAuthMode::Passthrough)
            || llm::has_enabled_provider_passthrough(config);

    if passthrough_active
        && matches!(config.auth.gateway_auth_mode, GatewayAuthMode::ApiKey)
        && config.security.api_keys.is_empty()
    {
        issues.push(ValidationIssue::new(
            "auth.upstream_auth_mode",
            "passthrough_requires_api_key_gateway_auth: security.api_keys must define at least one gateway credential",
        ));
    }
    if passthrough_active
        && matches!(config.auth.gateway_auth_mode, GatewayAuthMode::MeshMtls)
        && !config.auth.mesh.require_header
    {
        issues.push(ValidationIssue::new(
            "auth.mesh.require_header",
            "passthrough_requires_mesh_identity_header: auth.mesh.require_header must be true when auth.upstream_auth_mode=passthrough",
        ));
    }
    if config.auth.allow_single_bearer_passthrough
        && !matches!(config.auth.upstream_auth_mode, UpstreamAuthMode::Passthrough)
    {
        issues.push(ValidationIssue::new(
            "auth.allow_single_bearer_passthrough",
            "must be false when auth.upstream_auth_mode is not passthrough",
        ));
    }

    if llm::has_enabled_native_route(config) {
        if !matches!(config.auth.gateway_auth_mode, GatewayAuthMode::ApiKey) {
            issues.push(ValidationIssue::new(
                "auth.gateway_auth_mode",
                "must be api_key when an enabled codex_passthrough route is configured",
            ));
        }
        if matches!(config.auth.gateway_auth_mode, GatewayAuthMode::ApiKey)
            && config.security.api_keys.is_empty()
        {
            issues.push(ValidationIssue::new(
                "security.api_keys",
                "must define at least one gateway credential when an enabled codex_passthrough route is configured",
            ));
        }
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

// The `token` and `dictionary` actions require resolvable key material;
// otherwise the engine refuses to start.
fn validate_rehydration_key(config: &RuntimeConfig, issues: &mut Vec<ValidationIssue>) {
    let marker_used = [
        ("minimal", &config.sanitization.profiles.minimal),
        ("strict", &config.sanitization.profiles.strict),
        ("custom", &config.sanitization.profiles.custom),
    ]
    .into_iter()
    .any(|(_, profile)| rule_action::profile_uses_rehydration_key(profile));

    if !marker_used {
        return;
    }

    let Some(raw) = config.sanitization.rehydration_key.as_deref() else {
        issues.push(ValidationIssue::new(
            "sanitization.rehydration_key",
            "must be set when any profile uses action token or dictionary",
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
        rule_action::validate_custom_rule(
            profile_id,
            idx,
            profile.allow_empty_matches,
            rule,
            issues,
        );

        if !ids.insert(rule.id.clone()) {
            issues.push(ValidationIssue::new(
                format!("sanitization.profiles.{profile_id}.custom_rules[{idx}].id"),
                "must be unique within profile",
            ));
        }
    }
    rule_action::validate_dictionary_uniqueness(profile_id, &profile.custom_rules, issues);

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

        rule_action::validate_recognizer_action(&base_path, recognizer, issues);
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

        if action == CategoryAction::Token && category != "pii" {
            issues.push(ValidationIssue::new(
                format!("sanitization.profiles.{profile_id}.categories.{category}"),
                "token action is allowed only for the pii category",
            ));
        }
    }
}

#[cfg(test)]
#[path = "validate_tests.rs"]
mod tests;
