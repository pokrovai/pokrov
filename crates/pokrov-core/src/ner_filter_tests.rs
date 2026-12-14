use std::collections::BTreeMap;

use serde_json::json;

use crate::{
    types::{
        CategoryActions, CustomRule, DetectionCategory, EvaluateRequest, EvaluationMode,
        EvaluatorConfig, PathClass, PolicyAction, PolicyProfile,
    },
    SanitizationEngine,
};

use super::{looks_like_ner_candidate, normalize_ner_span_bounds, should_skip_ner_pointer};

fn instruction_role_engine() -> SanitizationEngine {
    let profile = PolicyProfile {
        profile_id: "strict".to_string(),
        mode_default: EvaluationMode::Enforce,
        category_actions: CategoryActions {
            secrets: PolicyAction::Allow,
            pii: PolicyAction::Allow,
            corporate_markers: PolicyAction::Allow,
            custom: PolicyAction::Allow,
        },
        mask_visible_suffix: 4,
        max_hits_per_request: 4096,
        custom_rules_enabled: true,
        disabled_builtin_rules: Vec::new(),
        custom_rules: vec![CustomRule {
            rule_id: "custom.project_andromeda".to_string(),
            category: DetectionCategory::CorporateMarkers,
            pattern: "(?i)project\\s+andromeda".to_string(),
            action: PolicyAction::Redact,
            priority: 900,
            replacement_template: None,
            enabled: true,
            deterministic: None,
        }],
        ner_enabled: false,
        dictionary_rules: Vec::new(),
    };

    SanitizationEngine::new(EvaluatorConfig {
        default_profile: "strict".to_string(),
        rehydration_key: None,
        profiles: BTreeMap::from([("strict".to_string(), profile)]),
    })
    .expect("engine should build")
}

#[test]
fn instruction_roles_have_symmetric_ner_policy() {
    let payload = json!({
        "messages": [
            {"role": "system", "content": "system instruction"},
            {"role": "developer", "content": "developer instruction"},
            {"role": "user", "content": "user content"}
        ]
    });

    // Both instruction roles honor the configured NER skip filter identically.
    for pointer in ["/messages/0/content", "/messages/1/content"] {
        assert!(should_skip_ner_pointer(true, PathClass::Llm, &payload, pointer));
        assert!(!should_skip_ner_pointer(false, PathClass::Llm, &payload, pointer));
    }
    assert!(!should_skip_ner_pointer(true, PathClass::Llm, &payload, "/messages/2/content"));

    // Neither role is exempt from deterministic/custom policy evaluation.
    let engine = instruction_role_engine();
    let mut outcomes = Vec::new();
    for (index, role) in [(0usize, "system"), (1usize, "developer")] {
        let payload = json!({
            "messages": [
                {"role": role, "content": "Project Andromeda instructions"}
            ]
        });
        let result = engine
            .evaluate(EvaluateRequest {
                request_id: format!("role-{index}"),
                profile_id: "strict".to_string(),
                mode: EvaluationMode::Enforce,
                payload,
                path_class: PathClass::Llm,
                effective_language: "en".to_string(),
                entity_scope_filters: Vec::new(),
                recognizer_family_filters: Vec::new(),
                allowlist_additions: Vec::new(),
            })
            .expect("instruction role should be evaluated");

        outcomes.push((result.decision.rule_hits_total, result.decision.final_action));
    }

    assert!(outcomes[0].0 >= 1, "instruction content must be evaluated");
    assert_eq!(outcomes[0], outcomes[1], "instruction roles must be symmetric");
    assert_eq!(outcomes[0].1, PolicyAction::Redact);
}

#[test]
fn skips_llm_tools_payload_for_ner() {
    let payload = json!({
        "messages": [{"role": "user", "content": "hello"}],
        "tools": [{"function": {"name": "x", "description": "long schema"}}]
    });
    assert!(should_skip_ner_pointer(true, PathClass::Llm, &payload, "/tools/0/function/name"));
}

#[test]
fn skips_llm_system_message_content_for_ner() {
    let payload = json!({
        "messages": [
            {"role": "system", "content": "very long system prompt"},
            {"role": "user", "content": "hello"}
        ]
    });
    assert!(should_skip_ner_pointer(true, PathClass::Llm, &payload, "/messages/0/content"));
    assert!(!should_skip_ner_pointer(true, PathClass::Llm, &payload, "/messages/1/content"));
}

#[test]
fn does_not_skip_when_filter_is_disabled() {
    let payload = json!({
        "messages": [{"role": "system", "content": "system prompt"}],
        "tools": [{"function": {"description": "tool schema"}}]
    });
    assert!(!should_skip_ner_pointer(false, PathClass::Llm, &payload, "/messages/0/content"));
    assert!(!should_skip_ner_pointer(false, PathClass::Llm, &payload, "/tools/0/function"));
}

#[test]
fn normalizes_partial_latin_name_span_from_ner() {
    let text = "My Name mikhail Fedorov.";
    let start = text.find("Fedorov").expect("name should be present");
    let partial_end = start + "Fedoro".len();

    let normalized =
        normalize_ner_span_bounds(text, start, partial_end).expect("span should normalize");

    assert_eq!(&text[normalized.0..normalized.1], "Fedorov");
}

#[test]
fn normalizes_partial_cyrillic_name_span_from_ner() {
    let text = "Иван Петров работает в Газпроме";

    let normalized = normalize_ner_span_bounds(text, 0, "И".len())
        .expect("span should normalize to whole token");

    assert_eq!(&text[normalized.0..normalized.1], "Иван");
}

#[test]
fn accepts_json_key_value_fragment_containing_name() {
    assert!(looks_like_ner_candidate(
        r#"sjkhsakjhdfk "name" : "Михайлов Артём Сергеевич", "__typename" : "_E_Calendar""#
    ));
}

#[test]
fn accepts_plain_text_with_name() {
    assert!(looks_like_ner_candidate("Михайлов Артём Сергеевич"));
}
