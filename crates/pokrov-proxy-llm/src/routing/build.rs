//! Route-map construction for the immutable provider route table.
//!
//! The builder resolves enabled configured routes into canonical/alias entries,
//! wildcard records and the client-visible catalog. Guard carriers and compiled
//! plans are resolved once here, independently of the activation list.

use std::collections::BTreeMap;

use pokrov_config::{normalize_model_key, wildcard_model_prefix};

use crate::{errors::LLMProxyError, types::RouteMatchKind};

use super::{
    guards::{compile_route_guard_plan, resolve_guard_carrier},
    ModelCatalogEntry, ModelCatalogKind, ProviderRecord, RouteRecord, WildcardRouteRecord,
};

pub(super) fn build_route_map(
    config: &pokrov_config::model::LlmConfig,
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

    for (config_route_index, route) in
        config.routes.iter().enumerate().filter(|(_, route)| route.enabled)
    {
        let Some(provider) = providers.get(&route.provider_id) else {
            continue;
        };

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

            wildcard_routes.push(WildcardRouteRecord {
                provider_id: route.provider_id.clone(),
                config_route_index,
                prefix: normalize_model_key(prefix),
                pattern: route.model.clone(),
                output_sanitization,
                guard_carrier,
                guard_plan,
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
                config_route_index,
                canonical_model: canonical_model.clone(),
                match_kind: RouteMatchKind::Canonical,
                output_sanitization,
                guard_carrier,
                guard_plan: guard_plan.clone(),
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
                    config_route_index,
                    canonical_model: canonical_model.clone(),
                    match_kind: RouteMatchKind::Alias,
                    output_sanitization,
                    // Aliases share the canonical route's compiled plan.
                    guard_carrier,
                    guard_plan: guard_plan.clone(),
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
