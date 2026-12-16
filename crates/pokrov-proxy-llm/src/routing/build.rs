//! Route-map construction for the immutable provider route table.
//!
//! The builder resolves enabled configured routes into canonical/alias entries,
//! wildcard records and the client-visible catalog. Guard carriers and compiled
//! plans are resolved once here, independently of the activation list.

use std::collections::BTreeMap;

use pokrov_config::{normalize_model_key, wildcard_model_prefix, UpstreamAuthMode};

use crate::{errors::LLMProxyError, types::RouteMatchKind};

use super::{
    guards::{compile_route_guard_plan, resolve_guard_carrier},
    ModelCatalogEntry, ModelCatalogKind, ProviderRecord, RouteEntry, RouteRecord, WildcardEntry,
    WildcardRouteRecord,
};

#[derive(Clone, Copy)]
enum RouteSlot {
    Legacy,
    Native(Option<UpstreamAuthMode>),
}

fn route_slot(provider: &ProviderRecord) -> RouteSlot {
    if provider.codex_passthrough {
        RouteSlot::Native(provider.upstream_auth_mode)
    } else {
        RouteSlot::Legacy
    }
}

pub(super) fn build_route_map(
    config: &pokrov_config::model::LlmConfig,
    providers: &BTreeMap<String, ProviderRecord>,
) -> Result<
    (
        BTreeMap<String, RouteEntry<RouteRecord>>,
        Vec<WildcardEntry>,
        Vec<ModelCatalogEntry>,
    ),
    LLMProxyError,
> {
    let mut routes: BTreeMap<String, RouteEntry<RouteRecord>> = BTreeMap::new();
    let mut wildcard_routes: BTreeMap<String, RouteEntry<WildcardRouteRecord>> = BTreeMap::new();
    let mut catalog = Vec::new();

    for (config_route_index, route) in
        config.routes.iter().enumerate().filter(|(_, route)| route.enabled)
    {
        let Some(provider) = providers.get(&route.provider_id) else {
            continue;
        };
        let slot = route_slot(provider);

        let output_sanitization =
            route.output_sanitization.unwrap_or(config.defaults.output_sanitization);
        // Resolve the carrier and compile the list independently; an empty
        // list still records the effective carrier for the client baseline.
        let guard_carrier = resolve_guard_carrier(route, provider);
        let guard_plan = compile_route_guard_plan(config, route, provider)?;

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
            // The configured pattern may carry surrounding whitespace; a
            // direct wildcard match forwards the trimmed request model, so a
            // prefix-alias substitution must use the trimmed prefix as well.
            let model_prefix = prefix.trim().to_string();
            let normalized_prefix = normalize_model_key(prefix);

            insert_route_entry(
                &mut wildcard_routes,
                &normalized_prefix,
                slot,
                WildcardRouteRecord {
                    provider_id: route.provider_id.clone(),
                    config_route_index,
                    prefix: normalized_prefix.clone(),
                    pattern: route.model.clone(),
                    model_prefix: model_prefix.clone(),
                    prefix_alias: false,
                    output_sanitization,
                    guard_carrier,
                    guard_plan: guard_plan.clone(),
                },
                |record: &WildcardRouteRecord| {
                    providers.get(&record.provider_id).and_then(|provider| provider.upstream_auth_mode)
                },
            )?;

            // Prefix aliases share the wildcard namespace with the route
            // model and substitute the same configured model prefix upstream.
            for alias in &route.aliases {
                let Some(alias_prefix) = wildcard_model_prefix(alias) else {
                    return Err(LLMProxyError::alias_conflict(
                        "system",
                        format!(
                            "prefix alias '{}' must be a single trailing '*' with no whitespace before it",
                            alias
                        ),
                    ));
                };
                let normalized_alias_prefix = normalize_model_key(alias_prefix);
                insert_route_entry(
                    &mut wildcard_routes,
                    &normalized_alias_prefix,
                    slot,
                    WildcardRouteRecord {
                        provider_id: route.provider_id.clone(),
                        config_route_index,
                        prefix: normalized_alias_prefix.clone(),
                        pattern: alias.clone(),
                        model_prefix: model_prefix.clone(),
                        prefix_alias: true,
                        output_sanitization,
                        guard_carrier,
                        guard_plan: guard_plan.clone(),
                    },
                    |record: &WildcardRouteRecord| {
                        providers.get(&record.provider_id).and_then(|provider| provider.upstream_auth_mode)
                    },
                )?;
            }
            continue;
        }

        let canonical_model = route.model.clone();
        let canonical_key = normalize_model_key(&canonical_model);

        insert_route_key(
            &mut routes,
            &canonical_key,
            slot,
            RouteRecord {
                provider_id: route.provider_id.clone(),
                config_route_index,
                canonical_model: canonical_model.clone(),
                match_kind: RouteMatchKind::Canonical,
                output_sanitization,
                guard_carrier,
                guard_plan: guard_plan.clone(),
            },
            |record: &RouteRecord| {
                providers.get(&record.provider_id).and_then(|provider| provider.upstream_auth_mode)
            },
        )?;

        if provider.usable && !provider.codex_passthrough {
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
                slot,
                RouteRecord {
                    provider_id: route.provider_id.clone(),
                    config_route_index,
                    canonical_model: canonical_model.clone(),
                    match_kind: RouteMatchKind::Alias,
                    output_sanitization,
                    // Aliases share the canonical route's compiled plan.
                    guard_carrier,
                    guard_plan: guard_plan.clone(),
                },
                |record: &RouteRecord| {
                    providers.get(&record.provider_id).and_then(|provider| provider.upstream_auth_mode)
                },
            )?;
            if provider.usable && !provider.codex_passthrough {
                catalog.push(ModelCatalogEntry {
                    id: alias.clone(),
                    canonical_model: canonical_model.clone(),
                    provider_id: route.provider_id.clone(),
                    kind: ModelCatalogKind::Alias,
                });
            }
        }
    }

    let mut wildcard_routes: Vec<WildcardEntry> = wildcard_routes
        .into_iter()
        .map(|(prefix, entry)| WildcardEntry {
            prefix,
            legacy: entry.legacy,
            native: entry.native,
        })
        .collect();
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

fn key_collision(key: &str) -> LLMProxyError {
    LLMProxyError::alias_conflict(
        "system",
        format!("normalized key '{key}' collides with another enabled route"),
    )
}

fn insert_route_key<R>(
    routes: &mut BTreeMap<String, RouteEntry<R>>,
    key: &str,
    slot: RouteSlot,
    record: R,
    record_mode: impl Fn(&R) -> Option<UpstreamAuthMode>,
) -> Result<(), LLMProxyError> {
    if key.is_empty() {
        return Err(LLMProxyError::alias_conflict(
            "system",
            "route model/alias cannot be empty after normalization",
        ));
    }

    insert_route_entry(routes, key, slot, record, record_mode)
}

/// Inserts one slot record; wildcard entries accept an empty bare-star prefix.
fn insert_route_entry<R>(
    routes: &mut BTreeMap<String, RouteEntry<R>>,
    key: &str,
    slot: RouteSlot,
    record: R,
    record_mode: impl Fn(&R) -> Option<UpstreamAuthMode>,
) -> Result<(), LLMProxyError> {
    let entry = routes.entry(key.to_string()).or_default();
    match slot {
        RouteSlot::Legacy => {
            if entry.legacy.is_some() || entry.native.iter().any(Option::is_some) {
                return Err(key_collision(key));
            }
            entry.legacy = Some(record);
        }
        RouteSlot::Native(configured_mode) => {
            if entry.legacy.is_some() {
                return Err(key_collision(key));
            }
            if entry
                .native
                .iter()
                .flatten()
                .any(|existing| record_mode(existing) == configured_mode)
            {
                return Err(LLMProxyError::alias_conflict(
                    "system",
                    format!(
                        "normalized key '{key}' collides with another enabled route for the same upstream_auth_mode"
                    ),
                ));
            }
            let Some(free) = entry.native.iter_mut().find(|slot| slot.is_none()) else {
                return Err(key_collision(key));
            };
            *free = Some(record);
        }
    }
    Ok(())
}
