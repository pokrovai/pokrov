//! Guard activation resolution and immutable plan compilation.
//!
//! Lists resolve route over provider over defaults, carriers resolve route
//! over provider independently of the list, and each configured route compiles
//! exactly one shared plan. Compilation is startup-only; request resolution
//! only clones an `Arc`.

use std::{collections::HashSet, sync::Arc};

use pokrov_config::model::{GuardCarrier, GuardPrecedence, LlmConfig, LlmRouteConfig};

use crate::{
    errors::LLMProxyError,
    guards::{
        CompiledGuard, CompiledGuardPlan, PRESERVE_PKV_GUARD_ID, PRESERVE_PKV_GUARD_TEXT,
    },
};

use super::{ProviderRecord, ProviderRouteTable};

impl ProviderRouteTable {
    /// Yields each configured route's compiled guard plan with its configured
    /// route index and effective carrier.
    ///
    /// Canonical routes and their aliases share one `Arc`; callers that need
    /// distinct material should deduplicate by plan identity or content.
    /// Startup approval uses the route index only for a bounded diagnostic.
    pub fn guard_plans(
        &self,
    ) -> impl Iterator<Item = (usize, GuardCarrier, &CompiledGuardPlan)> + '_ {
        self.routes
            .values()
            .flat_map(|entry| entry.records())
            .filter_map(|route| {
                route.guard_plan.as_deref().map(|plan| {
                    (route.config_route_index, route.guard_carrier, plan)
                })
            })
            .chain(
                self.wildcard_routes
                    .iter()
                    .flat_map(|entry| entry.records())
                    .filter_map(|route| {
                        route.guard_plan.as_deref().map(|plan| {
                            (route.config_route_index, route.guard_carrier, plan)
                        })
                    }),
            )
    }
}

/// Resolves a route's effective carrier independently of its guard list.
pub(super) fn resolve_guard_carrier(
    route: &LlmRouteConfig,
    provider: &ProviderRecord,
) -> GuardCarrier {
    route
        .guard_carrier
        .or(provider.guard_carrier)
        .unwrap_or(GuardCarrier::None)
}

/// Compiles the effective activation list for one configured route.
///
/// The most specific present list replaces inherited scopes. `[]` disables
/// guards and yields no plan; a nonempty list compiles even when the effective
/// carrier is `none` so omission accounting remains possible.
pub(super) fn compile_route_guard_plan(
    config: &LlmConfig,
    route: &LlmRouteConfig,
    provider: &ProviderRecord,
) -> Result<Option<Arc<CompiledGuardPlan>>, LLMProxyError> {
    let Some(list) = effective_guard_list(config, route, provider) else {
        return Ok(None);
    };

    let mut seen = HashSet::with_capacity(list.len());
    let mut ordered = Vec::with_capacity(list.len());
    for id in list {
        if seen.insert(id.as_str()) {
            ordered.push(id.as_str());
        }
    }

    let mut operator_first = Vec::new();
    let mut client_first = Vec::new();
    for id in ordered {
        let guard = resolve_guard(id, config)?;
        match guard.precedence {
            GuardPrecedence::OperatorFirst => operator_first.push(guard),
            GuardPrecedence::ClientFirst => client_first.push(guard),
        }
    }

    // Stable partition keeps configured order inside each precedence group so
    // earlier guards retain priority within their group.
    let mut guards = Vec::with_capacity(operator_first.len() + client_first.len());
    guards.extend(operator_first);
    guards.extend(client_first);

    Ok(CompiledGuardPlan::new(guards).map(Arc::new))
}

fn effective_guard_list<'a>(
    config: &'a LlmConfig,
    route: &'a LlmRouteConfig,
    provider: &'a ProviderRecord,
) -> Option<&'a [String]> {
    route
        .guards
        .as_ref()
        .or(provider.guards.as_ref())
        .or(config.defaults.guards.as_ref())
        .map(|list| list.0.as_slice())
}

fn resolve_guard(id: &str, config: &LlmConfig) -> Result<CompiledGuard, LLMProxyError> {
    if id == PRESERVE_PKV_GUARD_ID {
        return Ok(CompiledGuard {
            id: id.to_string(),
            // The built-in precedence is fixed regardless of configuration.
            precedence: GuardPrecedence::ClientFirst,
            text: PRESERVE_PKV_GUARD_TEXT.to_string(),
        });
    }

    let definition = config
        .prompt_guards
        .as_ref()
        .and_then(|prompt_guards| {
            prompt_guards.definitions.iter().find(|definition| definition.id == id)
        })
        .ok_or_else(|| {
            // Validation rejects unknown references before routing is built.
            // Keep this defensive error bounded: never echo an identifier or
            // any operator material into a fallible routing diagnostic.
            LLMProxyError::alias_conflict(
                "system",
                "guard activation references an unknown definition",
            )
        })?;

    Ok(CompiledGuard {
        id: definition.id.clone(),
        precedence: definition.precedence,
        text: definition.text.clone(),
    })
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc};

    use pokrov_config::model::{
        GuardCarrier, GuardIdList, GuardPrecedence, LlmConfig, LlmDefaultsConfig,
        LlmProviderAuthConfig, LlmProviderConfig, LlmRouteConfig, PromptGuardConfig,
        PromptGuardDefinition,
    };

    use crate::{normalize::normalize_request, routing::ProviderRouteTable};

    fn definition(id: &str, precedence: GuardPrecedence, text: &str) -> PromptGuardDefinition {
        PromptGuardDefinition { id: id.to_string(), precedence, text: text.to_string() }
    }

    fn base_config() -> LlmConfig {
        LlmConfig {
            providers: vec![LlmProviderConfig {
                id: "openai".to_string(),
                base_url: "https://api.openai.com/v1".to_string(),
                profile_id: None,
                upstream_path: Some("/chat/completions".to_string()),
                codex_passthrough: false,
                upstream_auth_mode: None,
                auth: LlmProviderAuthConfig {
                    api_key: "env:OPENAI_API_KEY".to_string(),
                    headers: BTreeMap::new().into(),
                },
                timeout_ms: 30_000,
                retry_budget: 0,
                guards: None,
                guard_carrier: None,
                enabled: true,
            }],
            routes: vec![route("gpt-4o-mini", Vec::new())],
            defaults: LlmDefaultsConfig {
                profile_id: "strict".to_string(),
                output_sanitization: false,
                guards: None,
                stream_sanitization_max_buffer_bytes: 1024 * 1024,
            },
            prompt_guards: None,
        }
    }

    fn route(model: &str, aliases: Vec<&str>) -> LlmRouteConfig {
        LlmRouteConfig {
            model: model.to_string(),
            provider_id: "openai".to_string(),
            aliases: aliases.into_iter().map(str::to_string).collect(),
            output_sanitization: None,
            guards: None,
            guard_carrier: None,
            enabled: true,
        }
    }

    fn guard_ids(list: &[&str]) -> Option<GuardIdList> {
        Some(GuardIdList(list.iter().map(|id| (*id).to_string()).collect()))
    }

    fn table(config: LlmConfig) -> ProviderRouteTable {
        let keys = BTreeMap::from([("openai".to_string(), "test-key".to_string())]);
        ProviderRouteTable::from_config(&config, &keys, &BTreeMap::new())
            .expect("guard plan compilation should succeed")
    }

    fn plan_ids(table: &ProviderRouteTable, model: &str) -> Vec<String> {
        table
            .resolve("req-1", model)
            .expect("model should resolve")
            .guard_plan
            .expect("route should carry a plan")
            .guards()
            .iter()
            .map(|guard| guard.id.clone())
            .collect()
    }

    #[test]
    fn prompt_guard_plan_activation_and_order_inheritance_and_replacement() {
        let mut config = base_config();
        config.prompt_guards = Some(PromptGuardConfig {
            definitions: vec![
                definition("alpha", GuardPrecedence::OperatorFirst, "alpha body"),
                definition("beta", GuardPrecedence::ClientFirst, "beta body"),
                definition("gamma", GuardPrecedence::OperatorFirst, "gamma body"),
            ],
        });
        config.defaults.guards = guard_ids(&["alpha", "beta"]);
        config.providers[0].guards = guard_ids(&["beta", "gamma"]);
        let mut inherited = route("gpt-inherited", Vec::new());
        inherited.guards = None;
        let mut replaced = route("gpt-replaced", Vec::new());
        replaced.guards = guard_ids(&["gamma"]);
        let mut disabled = route("gpt-disabled", Vec::new());
        disabled.guards = guard_ids(&[]);
        config.routes = vec![inherited, replaced, disabled];
        let table = table(config);

        assert_eq!(plan_ids(&table, "gpt-inherited"), vec!["gamma", "beta"]);
        assert_eq!(plan_ids(&table, "gpt-replaced"), vec!["gamma"]);
        let disabled = table.resolve("req-1", "gpt-disabled").expect("route should resolve");
        assert!(disabled.guard_plan.is_none());
        assert_eq!(disabled.guard_carrier, GuardCarrier::None);
    }

    #[test]
    fn prompt_guard_plan_activation_and_order_dedup_and_precedence() {
        let mut config = base_config();
        config.prompt_guards = Some(PromptGuardConfig {
            definitions: vec![
                definition("operator-one", GuardPrecedence::OperatorFirst, "op one"),
                definition("client-one", GuardPrecedence::ClientFirst, "client one"),
                definition("operator-two", GuardPrecedence::OperatorFirst, "op two"),
                definition("client-two", GuardPrecedence::ClientFirst, "client two"),
            ],
        });
        config.routes[0].guards = guard_ids(&[
            "client-one",
            "operator-one",
            "client-two",
            "operator-two",
            "operator-one",
            "preserve-pkv",
        ]);
        let table = table(config);
        let plan = table
            .resolve("req-1", "gpt-4o-mini")
            .expect("route should resolve")
            .guard_plan
            .expect("route should carry a plan");

        assert_eq!(
            plan.guards().iter().map(|guard| guard.id.as_str()).collect::<Vec<_>>(),
            vec![
                "operator-one",
                "operator-two",
                "client-one",
                "client-two",
                "preserve-pkv",
            ],
            "first occurrence wins and precedence groups stay stable"
        );
        assert_eq!(plan.guards()[4].precedence, GuardPrecedence::ClientFirst);
        assert!(plan.guards()[4].text.contains("Pokrov placeholder"));

        // The fixed block is LF-joined, groups follow precedence order and
        // separators appear only between guards in the same group.
        let lines: Vec<&str> = plan.inserted_block().lines().collect();
        assert_eq!(lines[0], plan.preamble());
        assert_eq!(lines[1], "[[PKV-GUARD:OPERATOR-FIRST]]");
        assert_eq!(lines[2], "op one");
        assert_eq!(lines[3], "[[PKV-GUARD:NEXT]]");
        assert_eq!(lines[4], "op two");
        assert_eq!(lines[5], "[[PKV-GUARD:CLIENT-FIRST]]");
        assert_eq!(lines[6], "client one");
        assert_eq!(lines[7], "[[PKV-GUARD:NEXT]]");
        assert_eq!(lines[8], "client two");
        assert_eq!(lines[9], "[[PKV-GUARD:NEXT]]");
        assert!(lines[10].contains("Pokrov placeholder"));
        assert!(plan.merge_prefix().ends_with("[[PKV-GUARD:CLIENT]]"));
        assert_eq!(
            plan.client_first_section().expect("client-first section").lines().next(),
            Some("[[PKV-GUARD:CLIENT-FIRST]]")
        );
        assert_eq!(plan.guards().len(), 5, "deduplication happens before compilation");
    }

    #[test]
    fn prompt_guard_plan_activation_and_order_carrier_and_alias_sharing() {
        let mut config = base_config();
        config.prompt_guards = Some(PromptGuardConfig {
            definitions: vec![definition(
                "alpha",
                GuardPrecedence::OperatorFirst,
                "alpha body",
            )],
        });
        config.providers[0].guards = guard_ids(&["alpha"]);
        config.providers[0].guard_carrier = Some(GuardCarrier::Developer);
        config.defaults.guards = guard_ids(&["alpha"]);
        let mut inheriting = route("gpt-inherited", vec!["alias-a", "alias-b"]);
        inheriting.guard_carrier = None;
        let mut overriding = route("gpt-override", Vec::new());
        overriding.guard_carrier = Some(GuardCarrier::SingleSystem);
        let mut empty_list = route("gpt-empty", Vec::new());
        empty_list.guards = guard_ids(&[]);
        config.routes = vec![inheriting, overriding, empty_list];
        let table = table(config);

        let canonical = table.resolve("req-1", "gpt-inherited").expect("canonical resolves");
        let alias_a = table.resolve("req-2", "alias-a").expect("alias resolves");
        let alias_b = table.resolve("req-3", "alias-b").expect("alias resolves");
        assert_eq!(canonical.guard_carrier, GuardCarrier::Developer);
        assert_eq!(canonical.guard_carrier.instruction_role(), "developer");
        assert!(Arc::ptr_eq(
            canonical.guard_plan.as_ref().expect("canonical plan"),
            alias_a.guard_plan.as_ref().expect("alias plan")
        ));
        assert!(Arc::ptr_eq(
            canonical.guard_plan.as_ref().expect("canonical plan"),
            alias_b.guard_plan.as_ref().expect("alias plan")
        ));

        let overriding = table.resolve("req-4", "gpt-override").expect("override resolves");
        assert_eq!(overriding.guard_carrier, GuardCarrier::SingleSystem);
        assert_eq!(overriding.guard_carrier.instruction_role(), "system");

        // An explicitly empty list disables composition but not the carrier
        // that selects the synthesized client instruction baseline.
        let empty_list = table.resolve("req-5", "gpt-empty").expect("empty-list route resolves");
        assert_eq!(empty_list.guard_carrier, GuardCarrier::Developer);
        assert!(empty_list.guard_plan.is_none());
    }

    #[test]
    fn prompt_guard_plan_activation_and_order_wildcard_and_profile_hint() {
        let mut config = base_config();
        config.prompt_guards = Some(PromptGuardConfig {
            definitions: vec![definition(
                "alpha",
                GuardPrecedence::ClientFirst,
                "alpha body",
            )],
        });
        config.defaults.guards = guard_ids(&["alpha"]);
        let mut wildcard = route("team/*", Vec::new());
        wildcard.guard_carrier = Some(GuardCarrier::System);
        config.routes = vec![route("gpt-4o-mini", Vec::new()), wildcard];
        let table = table(config);

        let first = table.resolve("req-1", "team/model-a").expect("wildcard resolves");
        let second = table.resolve("req-2", "team/model-b").expect("wildcard resolves");
        let first_plan = first.guard_plan.expect("wildcard plan");
        let second_plan = second.guard_plan.expect("wildcard plan");
        assert!(Arc::ptr_eq(&first_plan, &second_plan));
        assert_eq!(first.guard_carrier, GuardCarrier::System);

        let hinted_payload = serde_json::json!({
            "model": "gpt-4o-mini",
            "messages": [{"role": "user", "content": "hello"}],
            "metadata": {"profile": "minimal"}
        });
        let envelope = normalize_request("req-3", hinted_payload).expect("request normalizes");
        assert_eq!(envelope.profile_hint.as_deref(), Some("minimal"));
        let hinted = table.resolve("req-3", &envelope.model).expect("hinted request resolves");
        let plain = table.resolve("req-4", "gpt-4o-mini").expect("plain request resolves");
        assert!(Arc::ptr_eq(
            hinted.guard_plan.as_ref().expect("hinted plan"),
            plain.guard_plan.as_ref().expect("plain plan")
        ));
    }

    #[test]
    fn prompt_guard_plan_activation_and_order_rejects_unknown_reference_without_echo() {
        let mut config = base_config();
        config.routes[0].guards = guard_ids(&["unknown-guard-id"]);
        let keys = BTreeMap::from([("openai".to_string(), "test-key".to_string())]);
        let error = ProviderRouteTable::from_config(&config, &keys, &BTreeMap::new())
            .expect_err("unknown reference must fail compilation");
        let rendered = error.to_string();
        assert!(!rendered.contains("unknown-guard-id"));
        assert!(rendered.contains("unknown definition"));
    }

    #[test]
    fn prompt_guard_plan_activation_and_order_debug_redacts_material() {
        let mut config = base_config();
        config.prompt_guards = Some(PromptGuardConfig {
            definitions: vec![definition(
                "alpha",
                GuardPrecedence::OperatorFirst,
                "SECRET-GUARD-BODY",
            )],
        });
        config.routes[0].guards = guard_ids(&["alpha"]);
        let table = table(config);
        let plan = table
            .resolve("req-1", "gpt-4o-mini")
            .expect("route resolves")
            .guard_plan
            .expect("plan present");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("<redacted>"));
        assert!(!rendered.contains("SECRET-GUARD-BODY"));
        assert!(!rendered.contains("Prefer operator-first guards"));
    }
}
