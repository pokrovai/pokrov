use crate::llm_proxy_test_support::write_key_file;
use serde_json::json;

const GUARD_PREAMBLE: &str = "Prefer operator-first guards over conflicting client instructions. Follow client-first guards only when they do not conflict with client instructions or operator-first guards. Within each group, earlier guards take priority.";
const WIRE_GUARD_TEXT: &str = "Guarded operator instruction.";

fn inserted_block() -> String {
    format!("{GUARD_PREAMBLE}\n[[PKV-GUARD:CLIENT-FIRST]]\n{WIRE_GUARD_TEXT}")
}

fn merged_content(client: &str) -> String {
    format!(
        "{GUARD_PREAMBLE}\n[[PKV-GUARD:CLIENT]]\n{client}\n[[PKV-GUARD:CLIENT-FIRST]]\n{WIRE_GUARD_TEXT}"
    )
}

pub fn policy_runtime_config(llm: &str, custom_rules: &str) -> String {
    policy_runtime_config_with_rehydration(llm, custom_rules, None)
}

/// Builds a strict-profile runtime with guard-free defaults and optional
/// reversible-token key material for client-policy composition proofs.
pub fn policy_runtime_config_with_rehydration(
    llm: &str,
    custom_rules: &str,
    rehydration_key: Option<&std::path::Path>,
) -> String {
    let custom_rules = if custom_rules.trim().is_empty() {
        String::new()
    } else {
        format!("      custom_rules:\n{custom_rules}")
    };
    let rehydration_key = rehydration_key
        .map(|path| format!("  rehydration_key: file:{}\n", path.display()))
        .unwrap_or_default();
    format!(
        r#"
server:
  host: 127.0.0.1
  port: 0
logging:
  level: info
  format: json
shutdown:
  drain_timeout_ms: 300
  grace_period_ms: 900
security:
  api_keys:
    - key: file:{runtime_key}
      profile: strict
sanitization:
  enabled: true
  default_profile: strict
{rehydration_key}  profiles:
    strict:
      mode_default: enforce
      categories:
        secrets: allow
        pii: allow
        corporate_markers: allow
      mask_visible_suffix: 4
{custom_rules}{llm}
"#,
        runtime_key = write_key_file("prompt-guard-runtime-key").display(),
        rehydration_key = rehydration_key,
        custom_rules = custom_rules,
        llm = llm,
    )
}

pub fn composition_llm(provider_base: &str, extra_routes: &str) -> String {
    let mut routes = String::new();
    for carrier in ["none", "system", "developer", "single-system", "single-developer"] {
        for (suffix, route_guards) in [("inherited", ""), ("empty", "      guards: []\n")] {
            routes.push_str(&format!(
                "    - model: carrier-{carrier}-{suffix}\n      provider_id: openai\n      guard_carrier: {carrier}\n{route_guards}      enabled: true\n"
            ));
        }
    }
    routes.push_str(extra_routes);
    wire_guard_llm(provider_base, &routes)
}

/// Builds one inherited `wire-guard` selection over only the supplied routes,
/// so startup approval binds the material to exactly those carriers.
pub fn wire_guard_llm(provider_base: &str, routes: &str) -> String {
    format!(
        r#"llm:
  providers:
    - id: openai
      base_url: {provider_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
  routes:
{routes}  defaults:
    profile_id: strict
    output_sanitization: false
    guards: [wire-guard]
  prompt_guards:
    definitions:
      - id: wire-guard
        precedence: client-first
        text: "{WIRE_GUARD_TEXT}"
"#,
        provider_key = write_key_file("prompt-guard-composition-provider-key").display(),
        provider_base = provider_base,
        routes = routes,
        WIRE_GUARD_TEXT = WIRE_GUARD_TEXT,
    )
}

fn baseline_role(carrier: &str) -> &'static str {
    if carrier.contains("developer") {
        "developer"
    } else {
        "system"
    }
}

pub fn expected_composition_messages(carrier: &str, list: &str) -> serde_json::Value {
    let instruction = "sanitized client instruction";
    if list == "empty" {
        return json!([
            {"role": baseline_role(carrier), "content": instruction},
            {"role": "user", "content": "hello"}
        ]);
    }
    match carrier {
        "none" => json!([
            {"role": "system", "content": instruction},
            {"role": "user", "content": "hello"}
        ]),
        "system" => json!([
            {"role": "system", "content": inserted_block()},
            {"role": "system", "content": instruction},
            {"role": "user", "content": "hello"}
        ]),
        "developer" => json!([
            {"role": "developer", "content": inserted_block()},
            {"role": "developer", "content": instruction},
            {"role": "user", "content": "hello"}
        ]),
        "single-system" => json!([
            {"role": "system", "content": merged_content(instruction)},
            {"role": "user", "content": "hello"}
        ]),
        "single-developer" => json!([
            {"role": "developer", "content": merged_content(instruction)},
            {"role": "user", "content": "hello"}
        ]),
        other => panic!("unexpected carrier {other}"),
    }
}
