//! Startup approval of operator-authored prompt-guard material.
//!
//! Every custom definition (even unused), every selected built-in guard and
//! every distinct assembled static block that a renderable carrier can emit is
//! evaluated once per selectable profile before the LLM handler becomes
//! dispatchable. The checks are local: no provider call, request audit,
//! dispatch counter or readiness transition is involved. Diagnostics never
//! include operator text, detector details, synthetic payloads or request data.

use std::collections::{BTreeMap, BTreeSet};

use pokrov_config::model::{GuardCarrier, LlmConfig};
use pokrov_core::{SanitizationEngine, StartupInstructionApproval};
use pokrov_proxy_llm::{
    guards::CompiledGuardPlan, routing::ProviderRouteTable,
};
use sha2::{Digest, Sha256};

use super::BootstrapError;

const SELECTABLE_PROFILES: [&str; 3] = ["minimal", "strict", "custom"];
const SYSTEM_ROLE: &[&str] = &["system"];
const DEVELOPER_ROLE: &[&str] = &["developer"];
const BOTH_INSTRUCTION_ROLES: &[&str] = &["system", "developer"];

/// Approves all operator material that the compiled routes can emit.
///
/// A configuration with no custom definitions and no effective nonempty guard
/// list skips preflight entirely. When material exists, a missing evaluator is
/// a startup failure rather than a silently skipped check.
pub(super) fn approve_guard_material(
    llm_config: &LlmConfig,
    routes: &ProviderRouteTable,
    evaluator: Option<&SanitizationEngine>,
) -> Result<(), BootstrapError> {
    let definitions = llm_config
        .prompt_guards
        .as_ref()
        .map(|prompt_guards| prompt_guards.definitions.as_slice())
        .unwrap_or(&[]);
    let plans = distinct_plans(routes);

    if definitions.is_empty() && plans.is_empty() {
        return Ok(());
    }

    let Some(evaluator) = evaluator else {
        let location = if definitions.is_empty() {
            route_location(plans[0].route_index)
        } else {
            definition_location(0)
        };
        return Err(policy_validation_error(&location));
    };

    let bound_roles = bound_definition_roles(&plans);
    let materials = approval_materials(llm_config, &plans, &bound_roles);

    let mut checked = BTreeSet::new();
    for profile_id in SELECTABLE_PROFILES {
        for material in &materials {
            check_material(evaluator, profile_id, material, &mut checked)?;
        }
    }

    Ok(())
}

struct PlanMaterial<'a> {
    route_index: usize,
    carrier: GuardCarrier,
    plan: &'a CompiledGuardPlan,
}

struct ApprovalMaterial<'a> {
    text: &'a str,
    roles: &'a [&'static str],
    location: String,
}

fn distinct_plans(routes: &ProviderRouteTable) -> Vec<PlanMaterial<'_>> {
    let mut seen = BTreeSet::new();
    let mut plans = Vec::new();
    for (route_index, carrier, plan) in routes.guard_plans() {
        if seen.insert(plan as *const CompiledGuardPlan) {
            plans.push(PlanMaterial { route_index, carrier, plan });
        }
    }
    plans
}

fn bound_definition_roles<'a>(
    plans: &'a [PlanMaterial<'a>],
) -> BTreeMap<&'a str, &'static [&'static str]> {
    let mut roles: BTreeMap<&'a str, &'static [&'static str]> = BTreeMap::new();
    for plan in plans {
        // A `none` carrier cannot emit guard bytes, so it contributes no
        // applicable wire role. Definitions selected only there remain
        // effectively unused and fall back to both instruction roles.
        if plan.carrier == GuardCarrier::None {
            continue;
        }
        let plan_roles = roles_for_carrier(plan.carrier);
        for guard in plan.plan.guards() {
            match roles.get(guard.id.as_str()) {
                // A definition selected by routes with different carriers is
                // checked in both instruction roles.
                Some(existing) if *existing != plan_roles => {
                    roles.insert(guard.id.as_str(), BOTH_INSTRUCTION_ROLES);
                }
                Some(_) => {}
                None => {
                    roles.insert(guard.id.as_str(), plan_roles);
                }
            }
        }
    }
    roles
}

fn approval_materials<'a>(
    llm_config: &'a LlmConfig,
    plans: &'a [PlanMaterial<'a>],
    bound_roles: &'a BTreeMap<&'a str, &'static [&'static str]>,
) -> Vec<ApprovalMaterial<'a>> {
    let mut materials = Vec::new();

    if let Some(prompt_guards) = llm_config.prompt_guards.as_ref() {
        for (index, definition) in prompt_guards.definitions.iter().enumerate() {
            let roles = bound_roles
                .get(definition.id.as_str())
                .copied()
                .unwrap_or(BOTH_INSTRUCTION_ROLES);
            materials.push(ApprovalMaterial {
                text: definition.text.as_str(),
                roles,
                location: definition_location(index),
            });
        }
    }

    for plan in plans {
        let plan_roles = roles_for_carrier(plan.carrier);
        let location = route_location(plan.route_index);

        // `none` cannot emit guard bytes or framing. Custom definitions were
        // already checked above; built-in material only matters when a
        // renderable carrier can actually send it.
        let emitted_blocks: Vec<&str> = match plan.carrier {
            GuardCarrier::System | GuardCarrier::Developer => vec![plan.plan.inserted_block()],
            GuardCarrier::SingleSystem | GuardCarrier::SingleDeveloper => {
                vec![plan.plan.inserted_block(), plan.plan.merge_prefix()]
            }
            GuardCarrier::None => Vec::new(),
        };
        if emitted_blocks.is_empty() {
            continue;
        }

        // Selected built-in and custom guard literals are both model-facing.
        for guard in plan.plan.guards() {
            materials.push(ApprovalMaterial {
                text: guard.text.as_str(),
                roles: plan_roles,
                location: location.clone(),
            });
        }

        materials.push(ApprovalMaterial {
            text: plan.plan.preamble(),
            roles: plan_roles,
            location: location.clone(),
        });
        if let Some(section) = plan.plan.operator_first_section() {
            materials.push(ApprovalMaterial {
                text: section,
                roles: plan_roles,
                location: location.clone(),
            });
        }
        if let Some(section) = plan.plan.client_first_section() {
            materials.push(ApprovalMaterial {
                text: section,
                roles: plan_roles,
                location: location.clone(),
            });
        }
        for block in emitted_blocks {
            materials.push(ApprovalMaterial {
                text: block,
                roles: plan_roles,
                location: location.clone(),
            });
        }
    }

    materials
}

fn check_material(
    evaluator: &SanitizationEngine,
    profile_id: &str,
    material: &ApprovalMaterial<'_>,
    checked: &mut BTreeSet<(String, String, [u8; 32])>,
) -> Result<(), BootstrapError> {
    // Deduplicate identical material by digest instead of retaining every
    // assembled block. The evaluation order and count are unchanged.
    let material_hash: [u8; 32] = Sha256::digest(material.text.as_bytes()).into();
    for role in material.roles {
        let key = (profile_id.to_string(), (*role).to_string(), material_hash);
        if !checked.insert(key) {
            continue;
        }

        match evaluator.approve_startup_instruction(profile_id, role, material.text) {
            Ok(StartupInstructionApproval::Approved) => {}
            Ok(StartupInstructionApproval::Rejected) | Err(_) => {
                // Evaluation errors and nonapproval share one bounded startup
                // diagnostic; the underlying cause is deliberately discarded.
                return Err(policy_validation_error(&material.location));
            }
        }
    }

    Ok(())
}

fn roles_for_carrier(carrier: GuardCarrier) -> &'static [&'static str] {
    match carrier {
        GuardCarrier::Developer | GuardCarrier::SingleDeveloper => DEVELOPER_ROLE,
        GuardCarrier::System | GuardCarrier::SingleSystem => SYSTEM_ROLE,
        GuardCarrier::None => BOTH_INSTRUCTION_ROLES,
    }
}

fn definition_location(index: usize) -> String {
    format!("llm.prompt_guards.definitions[{index}]")
}

fn route_location(index: usize) -> String {
    format!("llm.routes[{index}]")
}

fn policy_validation_error(location: &str) -> BootstrapError {
    BootstrapError::LlmProxy(format!(
        "operator instruction failed policy validation at {location}"
    ))
}
