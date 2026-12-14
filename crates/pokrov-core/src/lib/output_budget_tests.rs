//! Focused tests for the optional output expansion budget. Buffered
//! evaluation stays unbounded; only `evaluate_with_output_budget` applies the
//! detection and pre-transform limits.

use std::collections::BTreeMap;

use serde_json::json;

use crate::{
    types::{
        CategoryActions, CustomRule, DetectionCategory, EvaluateError, EvaluateRequest,
        EvaluateWithBudgetError, EvaluationMode, EvaluatorConfig, PathClass, PolicyAction,
        PolicyProfile,
    },
    SanitizationEngine,
};

fn profile(rules: Vec<CustomRule>) -> PolicyProfile {
    PolicyProfile {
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
        custom_rules: rules,
        ner_enabled: false,
        dictionary_rules: Vec::new(),
    }
}

fn engine(rules: Vec<CustomRule>) -> SanitizationEngine {
    let profile = profile(rules);
    SanitizationEngine::new(EvaluatorConfig {
        default_profile: profile.profile_id.clone(),
        rehydration_key: None,
        profiles: BTreeMap::from([(profile.profile_id.clone(), profile)]),
    })
    .expect("engine should build")
}

fn rule(action: PolicyAction, template: Option<&str>) -> CustomRule {
    CustomRule {
        rule_id: "custom.probe".to_string(),
        category: DetectionCategory::Custom,
        pattern: "Q[A-Z]+".to_string(),
        action,
        priority: 100,
        replacement_template: template.map(str::to_string),
        enabled: true,
        deterministic: None,
    }
}

fn request(payload: serde_json::Value) -> EvaluateRequest {
    EvaluateRequest {
        request_id: "req-budget".to_string(),
        profile_id: "strict".to_string(),
        mode: EvaluationMode::Enforce,
        payload,
        path_class: PathClass::Llm,
        effective_language: "en".to_string(),
        entity_scope_filters: Vec::new(),
        recognizer_family_filters: Vec::new(),
        allowlist_additions: Vec::new(),
    }
}

#[test]
fn detection_stops_template_materialization_at_the_budget() {
    let template = "L".repeat(64);
    let engine = engine(vec![rule(PolicyAction::Replace, Some(&template))]);
    let payload = json!({"content": "QONE QTWO QTHREE"});

    let error = engine
        .evaluate_with_output_budget(request(payload), 2 * template.len())
        .expect_err("the third retained template exceeds the budget");
    assert!(matches!(error, EvaluateWithBudgetError::OutputBudgetExceeded));
}

#[test]
fn retained_block_wins_over_exhausted_detection_budget() {
    let block = CustomRule {
        rule_id: "custom.block".to_string(),
        category: DetectionCategory::Custom,
        pattern: "Q".to_string(),
        action: PolicyAction::Block,
        priority: 100,
        replacement_template: None,
        enabled: true,
        deterministic: None,
    };
    let huge = rule(PolicyAction::Replace, Some(&"L".repeat(64)));
    let engine = engine(vec![block, huge]);
    let result = engine
        .evaluate_with_output_budget(request(json!({"content": "QZ"})), 0)
        .expect("a retained block must win over the exhausted expansion budget");
    assert_eq!(result.decision.final_action, PolicyAction::Block);
    assert!(result.transform.sanitized_payload.is_none());
    assert_eq!(result.decision.rule_hits_total, 1);
}

#[test]
fn preflight_rejects_an_over_budget_transform_before_materialization() {
    let engine = engine(vec![rule(PolicyAction::Redact, None)]);
    let payload = json!({"content": "Q".repeat(300)});

    let error = engine
        .evaluate_with_output_budget(request(payload.clone()), 100)
        .expect_err("input plus replacement bound exceeds the budget");
    assert!(matches!(error, EvaluateWithBudgetError::OutputBudgetExceeded));

    let result = engine.evaluate(request(payload)).expect("unbounded evaluation still works");
    assert_eq!(
        result.transform.sanitized_payload.unwrap()["content"],
        serde_json::Value::String("[REDACTED]".to_string())
    );
}


#[test]
fn budget_error_preserves_evaluation_display_and_source() {
    let error: EvaluateWithBudgetError =
        EvaluateError::InvalidInput("bad input".to_string()).into();
    assert_eq!(error.to_string(), "invalid input: bad input");
    assert!(std::error::Error::source(&error).is_some());
    assert!(matches!(error, EvaluateWithBudgetError::Evaluation(_)));
}
