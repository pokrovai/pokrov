use std::collections::{HashMap, HashSet};

use crate::{
    error::ValidationIssue,
    model::{LlmRouteConfig, UpstreamAuthMode},
    normalize_model_key, wildcard_model_prefix,
};

const INVALID_WILDCARD_MODEL: &str =
    "wildcard model must be a single trailing '*' with no interior '*' or whitespace before it";
const INVALID_PREFIX_ALIAS: &str =
    "prefix alias must be a single trailing '*' with no interior '*' or whitespace before it";

pub(super) fn validate_llm_routes(
    routes: &[LlmRouteConfig],
    enabled_provider_ids: &HashSet<String>,
    enabled_native_modes: &HashMap<String, UpstreamAuthMode>,
    issues: &mut Vec<ValidationIssue>,
) {
    let mut wildcard_claims = HashMap::new();
    let mut key_claims = HashMap::new();
    for (idx, route) in routes.iter().enumerate() {
        validate_llm_route(idx, route, enabled_provider_ids, issues);

        if !route.enabled {
            continue;
        }

        let slot = enabled_native_modes
            .get(&route.provider_id)
            .copied()
            .map_or(ClaimSlot::Legacy, ClaimSlot::Native);

        if route.model.contains('*') {
            claim_wildcard_prefix_pattern(
                &mut wildcard_claims,
                &route.model,
                slot,
                format!("llm.routes[{idx}].model"),
                issues,
            );

            // Prefix aliases share the wildcard namespace with model patterns.
            for (alias_idx, alias) in route.aliases.iter().enumerate() {
                if wildcard_model_prefix(alias).is_some() {
                    claim_wildcard_prefix_pattern(
                        &mut wildcard_claims,
                        alias,
                        slot,
                        format!("llm.routes[{idx}].aliases[{alias_idx}]"),
                        issues,
                    );
                }
            }
            continue;
        }

        let canonical_key = normalize_model_key(&route.model);
        claim_exact_key(
            &mut key_claims,
            canonical_key.clone(),
            route.model.as_str(),
            slot,
            true,
            format!("llm.routes[{idx}].model"),
            issues,
        );

        for (alias_idx, alias) in route.aliases.iter().enumerate() {
            // Exact routes keep exact aliases; prefix aliases are rejected by
            // validate_llm_route and never claim the exact-key namespace.
            if alias.contains('*') {
                continue;
            }
            let alias_key = normalize_model_key(alias);
            if alias_key == canonical_key {
                issues.push(ValidationIssue::new(
                    format!("llm.routes[{idx}].aliases[{alias_idx}]"),
                    "must not duplicate route model after lower-case normalization",
                ));
                continue;
            }
            claim_exact_key(
                &mut key_claims,
                alias_key,
                alias.as_str(),
                slot,
                false,
                format!("llm.routes[{idx}].aliases[{alias_idx}]"),
                issues,
            );
        }
    }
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

    let wildcard_route = route.model.contains('*');
    if wildcard_route && wildcard_model_prefix(&route.model).is_none() {
        issues.push(ValidationIssue::new(
            format!("{route_path}.model"),
            INVALID_WILDCARD_MODEL,
        ));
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
        let alias_path = format!("{route_path}.aliases[{alias_idx}]");
        if alias.trim().is_empty() || alias.len() > 128 {
            issues.push(ValidationIssue::new(
                alias_path.clone(),
                "length must be in range 1..=128",
            ));
        }

        if alias.contains('*') {
            if wildcard_model_prefix(alias).is_none() {
                issues.push(ValidationIssue::new(alias_path, INVALID_PREFIX_ALIAS));
            } else if !wildcard_route {
                issues.push(ValidationIssue::new(
                    alias_path,
                    "prefix aliases ending in '*' require a wildcard route model",
                ));
            }
        } else if wildcard_route {
            issues.push(ValidationIssue::new(
                alias_path,
                "wildcard routes accept only prefix aliases ending in '*'",
            ));
        }
    }
}

// Legacy claims cannot share a key with native claims; native static and
// passthrough may both claim the same key and are selected at request time.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ClaimSlot {
    Legacy,
    Native(UpstreamAuthMode),
}

struct KeyClaim {
    slot: ClaimSlot,
    raw: String,
    via_model: bool,
}

fn claim_wildcard_prefix_pattern(
    claims: &mut HashMap<String, Vec<ClaimSlot>>,
    pattern: &str,
    slot: ClaimSlot,
    path: String,
    issues: &mut Vec<ValidationIssue>,
) {
    let normalized_prefix = match wildcard_model_prefix(pattern) {
        Some(prefix) => normalize_model_key(prefix),
        None => normalize_model_key(pattern),
    };
    if !claim_wildcard_prefix(claims, normalized_prefix, slot) {
        issues.push(ValidationIssue::new(
            path,
            "must map to at most one enabled wildcard route",
        ));
    }
}

fn claim_wildcard_prefix(
    claims: &mut HashMap<String, Vec<ClaimSlot>>,
    normalized_prefix: String,
    slot: ClaimSlot,
) -> bool {
    let claimed = claims.entry(normalized_prefix).or_default();
    let legacy = claimed.contains(&ClaimSlot::Legacy);
    let native = claimed.iter().any(|existing| matches!(existing, ClaimSlot::Native(_)));
    let conflict = claimed.contains(&slot)
        || (matches!(slot, ClaimSlot::Legacy) && native)
        || (matches!(slot, ClaimSlot::Native(_)) && legacy);
    claimed.push(slot);
    !conflict
}

fn claim_exact_key(
    claims_by_key: &mut HashMap<String, Vec<KeyClaim>>,
    normalized_key: String,
    raw: &str,
    slot: ClaimSlot,
    via_model: bool,
    path: String,
    issues: &mut Vec<ValidationIssue>,
) {
    if normalized_key.is_empty() {
        issues.push(ValidationIssue::new(path, "must not be empty after normalization"));
        return;
    }

    let claims = claims_by_key.entry(normalized_key).or_default();
    let mut same_native_slot = false;
    let mut legacy_conflict = false;
    let mut raw_model_duplicate = false;
    for existing in claims.iter() {
        if matches!((existing.slot, slot), (ClaimSlot::Native(_), ClaimSlot::Native(_))) {
            same_native_slot |= existing.slot == slot;
        } else {
            legacy_conflict = true;
            raw_model_duplicate |= via_model && existing.via_model && existing.raw == raw;
        }
    }

    if same_native_slot {
        issues.push(ValidationIssue::new(
            path.clone(),
            "must map to at most one enabled route per effective upstream_auth_mode",
        ));
    }
    // Legacy collisions keep the pre-dual-mode diagnostics; native duplicates name the slot.
    if legacy_conflict {
        if raw_model_duplicate {
            issues.push(ValidationIssue::new(
                path.clone(),
                "must map to at most one enabled route",
            ));
        }
        if let Some(first) = claims.first() {
            issues.push(ValidationIssue::new(
                path.clone(),
                format!("alias_conflict_after_normalization: collides with '{}'", first.raw),
            ));
        }
    }
    claims.push(KeyClaim { slot, raw: raw.to_string(), via_model });
}
