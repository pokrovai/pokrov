use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::{
    rehydrate::{rehydrate_value, EvaluateOutcome},
    types::{
        CategoryActions, CustomRule, DetectionCategory, DictionaryRule, EvaluateError,
        EvaluateRequest, EvaluateResult, EvaluationMode, EvaluatorConfig, PathClass, PolicyAction,
        PolicyProfile,
    },
    SanitizationEngine,
};

const PROFILE_ID: &str = "substitution";

fn dictionary_rule() -> DictionaryRule {
    dictionary_rule_with("custom.words", 100, &[("secret", "с3кр3т")])
}

fn dictionary_rule_with(rule_id: &str, priority: u16, words: &[(&str, &str)]) -> DictionaryRule {
    DictionaryRule {
        rule_id: rule_id.to_string(),
        category: DetectionCategory::Custom,
        priority,
        enabled: true,
        words: words
            .iter()
            .map(|(word, stand_in)| (word.to_string(), stand_in.to_string()))
            .collect(),
    }
}

fn substitution_profile(
    dictionary_rules: Vec<DictionaryRule>,
    custom_rules: Vec<CustomRule>,
    max_hits_per_request: u32,
) -> PolicyProfile {
    PolicyProfile {
        profile_id: PROFILE_ID.to_string(),
        mode_default: EvaluationMode::Enforce,
        category_actions: CategoryActions {
            secrets: PolicyAction::Allow,
            pii: PolicyAction::Allow,
            corporate_markers: PolicyAction::Allow,
            custom: PolicyAction::Replace,
        },
        mask_visible_suffix: 4,
        max_hits_per_request,
        custom_rules_enabled: true,
        disabled_builtin_rules: Vec::new(),
        custom_rules,
        ner_enabled: false,
        dictionary_rules,
    }
}

fn engine_with_profile(profile: PolicyProfile) -> SanitizationEngine {
    SanitizationEngine::new(EvaluatorConfig {
        default_profile: PROFILE_ID.to_string(),
        rehydration_key: Some("substitution-test-key".to_string()),
        profiles: BTreeMap::from([(PROFILE_ID.to_string(), profile)]),
    })
    .expect("engine should build")
}

fn engine() -> SanitizationEngine {
    engine_with_profile(substitution_profile(vec![dictionary_rule()], Vec::new(), 4096))
}

fn request(payload: Value, mode: EvaluationMode) -> EvaluateRequest {
    EvaluateRequest {
        request_id: "r-substitution".to_string(),
        profile_id: PROFILE_ID.to_string(),
        mode,
        payload,
        path_class: PathClass::Llm,
        effective_language: "en".to_string(),
        entity_scope_filters: Vec::new(),
        recognizer_family_filters: Vec::new(),
        allowlist_additions: Vec::new(),
    }
}

fn sanitized_content(result: &EvaluateResult) -> &str {
    result
        .transform
        .sanitized_payload
        .as_ref()
        .and_then(|payload| payload.get("content"))
        .and_then(Value::as_str)
        .expect("sanitized content leaf should exist")
}

fn replace_rule(
    rule_id: &str,
    pattern: &str,
    action: PolicyAction,
    priority: u16,
    replacement_template: Option<&str>,
) -> CustomRule {
    CustomRule {
        rule_id: rule_id.to_string(),
        category: DetectionCategory::Custom,
        pattern: pattern.to_string(),
        action,
        priority,
        replacement_template: replacement_template.map(str::to_string),
        enabled: true,
        deterministic: None,
    }
}

fn evaluate_enforced(engine: &SanitizationEngine, payload: Value) -> EvaluateOutcome {
    engine
        .evaluate_with_rehydration(request(payload, EvaluationMode::Enforce))
        .expect("enforcement evaluation should pass")
}

#[test]
fn request_substitutes_keys_and_restores_byte_exactly() {
    let engine = engine();
    let payload = json!({"content": "rotate SECRET_KEY for secret-service"});

    let outcome = evaluate_enforced(&engine, payload.clone());

    let text = sanitized_content(&outcome.result);
    assert_eq!(text, "rotate С3КР3Т_KEY for с3кр3т-service");
    assert!(!text.to_lowercase().contains("secret"), "sanitized text: {text}");

    let sanitized = outcome
        .result
        .transform
        .sanitized_payload
        .clone()
        .expect("enforcement must produce a sanitized payload");
    let (restored, report) = rehydrate_value(sanitized, &outcome.rehydration);
    assert_eq!(restored, payload);
    assert_eq!(report.restored, 2);
    assert_eq!(outcome.rehydration.spans_total(), 2);
    assert_eq!(outcome.result.decision.final_action, PolicyAction::Replace);
    assert_eq!(outcome.result.decision.hits_by_category.get("custom"), Some(&2));
    assert!(outcome
        .result
        .transform
        .transform_metadata
        .iter()
        .any(|marker| marker == "reversible_tokenization"));
}

#[test]
fn evaluate_renders_placeholder_in_dry_run_and_verbatim_in_enforce() {
    let engine = engine();
    let payload = json!({"content": "rotate secret-key"});

    let dry_run = engine
        .evaluate(request(payload.clone(), EvaluationMode::DryRun))
        .expect("dry-run evaluation should pass");
    assert_eq!(sanitized_content(&dry_run), "rotate [PKV_SUBST]-key");

    let enforce = engine
        .evaluate(request(payload.clone(), EvaluationMode::Enforce))
        .expect("enforcement evaluation should pass");
    assert_eq!(enforce.transform.sanitized_payload.as_ref(), Some(&payload));
    assert_eq!(enforce.transform.transformed_fields_count, 0);
}

#[test]
fn stricter_and_higher_priority_rules_win_over_substitutions() {
    let token_rule =
        replace_rule("custom.token", "(?i)secret", PolicyAction::Replace, 900, Some("[PKV_TOKEN]"));
    let token_engine =
        engine_with_profile(substitution_profile(vec![dictionary_rule()], vec![token_rule], 4096));
    let token_outcome = evaluate_enforced(&token_engine, json!({"content": "secret"}));
    let token_text = sanitized_content(&token_outcome.result);
    assert!(token_text.contains("__PKV_"), "minted token expected, got {token_text}");
    assert!(!token_outcome.rehydration.has_substitutions());

    let redact_rule = replace_rule("custom.redact", "(?i)secret", PolicyAction::Redact, 900, None);
    let redact_engine =
        engine_with_profile(substitution_profile(vec![dictionary_rule()], vec![redact_rule], 4096));
    let redact_outcome = evaluate_enforced(&redact_engine, json!({"content": "secret"}));
    assert_eq!(sanitized_content(&redact_outcome.result), "[REDACTED]");

    let block_rule = replace_rule("custom.block", "(?i)secret", PolicyAction::Block, 900, None);
    let block_engine =
        engine_with_profile(substitution_profile(vec![dictionary_rule()], vec![block_rule], 4096));
    let block_outcome = evaluate_enforced(&block_engine, json!({"content": "secret"}));
    assert_eq!(block_outcome.result.decision.final_action, PolicyAction::Block);
    assert!(block_outcome.result.transform.sanitized_payload.is_none());
}

#[test]
fn generated_rules_carry_operator_attributes() {
    let rule = DictionaryRule {
        rule_id: "custom.words".to_string(),
        category: DetectionCategory::CorporateMarkers,
        priority: 700,
        enabled: true,
        words: BTreeMap::from([("secret".to_string(), "с3кр3т".to_string())]),
    };
    let engine = engine_with_profile(substitution_profile(vec![rule], Vec::new(), 4096));
    let outcome = evaluate_enforced(&engine, json!({"content": "secret"}));

    assert_eq!(sanitized_content(&outcome.result), "с3кр3т");
    assert_eq!(
        outcome.result.decision.resolved_locations[0].category,
        DetectionCategory::CorporateMarkers
    );
    assert_eq!(outcome.result.decision.hits_by_category.get("corporate_markers"), Some(&1));
    assert!(
        outcome.result.decision.reason_codes.iter().any(|reason| reason == "winner:custom.words"),
        "reason codes: {:?}",
        outcome.result.decision.reason_codes
    );
}

#[test]
fn dictionary_rule_priority_decides_against_token_rules() {
    let token_rule =
        replace_rule("custom.token", "(?i)secret", PolicyAction::Replace, 100, Some("[PKV_TOKEN]"));
    let dictionary = dictionary_rule_with("custom.words", 900, &[("secret", "с3кр3т")]);
    let engine =
        engine_with_profile(substitution_profile(vec![dictionary], vec![token_rule], 4096));
    let payload = json!({"content": "secret"});
    let outcome = evaluate_enforced(&engine, payload.clone());
    assert_eq!(sanitized_content(&outcome.result), "с3кр3т");
    let sanitized = outcome
        .result
        .transform
        .sanitized_payload
        .clone()
        .expect("enforcement must produce a sanitized payload");
    let (restored, _) = rehydrate_value(sanitized, &outcome.rehydration);
    assert_eq!(restored, payload);

    let token_rule =
        replace_rule("custom.token", "(?i)secret", PolicyAction::Replace, 900, Some("[PKV_TOKEN]"));
    let dictionary = dictionary_rule_with("custom.words", 100, &[("secret", "с3кр3т")]);
    let engine =
        engine_with_profile(substitution_profile(vec![dictionary], vec![token_rule], 4096));
    let outcome = evaluate_enforced(&engine, json!({"content": "secret"}));
    let text = sanitized_content(&outcome.result);
    assert!(text.contains("__PKV_"), "minted token expected, got {text}");
    assert!(!outcome.rehydration.has_substitutions());
}

#[test]
fn disabled_dictionary_rule_compiles_to_nothing() {
    let mut rule = dictionary_rule();
    rule.enabled = false;
    let engine = engine_with_profile(substitution_profile(vec![rule], Vec::new(), 4096));
    let outcome = evaluate_enforced(&engine, json!({"content": "secret"}));

    assert_eq!(sanitized_content(&outcome.result), "secret");
    assert_eq!(outcome.rehydration.spans_total(), 0);
    assert!(!outcome.rehydration.has_substitutions());
}

#[test]
fn overlapping_mask_hit_wins_over_substitution() {
    let mask_rule = replace_rule("custom.mask", "(?i)secret", PolicyAction::Mask, 1, None);
    let engine =
        engine_with_profile(substitution_profile(vec![dictionary_rule()], vec![mask_rule], 4096));
    let outcome = evaluate_enforced(&engine, json!({"content": "secret"}));

    assert_eq!(sanitized_content(&outcome.result), "**cret");
    assert!(!outcome.rehydration.has_substitutions());
}

#[test]
fn substitution_wins_over_allow_span_and_substitutes_inside_union() {
    let engine = engine();
    let payload = json!({"content": "visit secret.example.com docs"});

    let outcome = evaluate_enforced(&engine, payload.clone());

    assert_eq!(sanitized_content(&outcome.result), "visit с3кр3т.example.com docs");
    let sanitized = outcome
        .result
        .transform
        .sanitized_payload
        .clone()
        .expect("enforcement must produce a sanitized payload");
    let (restored, _) = rehydrate_value(sanitized, &outcome.rehydration);
    assert_eq!(restored, payload);
}

#[test]
fn hit_limit_tail_substitutes_every_occurrence_in_tail() {
    let engine = engine_with_profile(substitution_profile(vec![dictionary_rule()], Vec::new(), 1));
    let payload = json!({"content": "secret one secret two secret"});

    let outcome = evaluate_enforced(&engine, payload.clone());

    assert!(outcome.hit_limit_reached);
    assert_eq!(sanitized_content(&outcome.result), "с3кр3т one с3кр3т two с3кр3т");
    let sanitized = outcome
        .result
        .transform
        .sanitized_payload
        .clone()
        .expect("enforcement must produce a sanitized payload");
    let (restored, _) = rehydrate_value(sanitized, &outcome.rehydration);
    assert_eq!(restored, payload);
}

#[test]
fn hit_limit_tail_substitutes_every_entry_in_merged_tail() {
    let rule = dictionary_rule_with("custom.words", 100, &[("alpha", "з1"), ("beta", "з2")]);
    let engine = engine_with_profile(substitution_profile(vec![rule], Vec::new(), 1));
    let payload = json!({"content": "alpha one beta two alpha"});

    let outcome = evaluate_enforced(&engine, payload.clone());

    assert!(outcome.hit_limit_reached);
    let text = sanitized_content(&outcome.result);
    assert_eq!(text, "з1 one з2 two з1");
    let lowered = text.to_lowercase();
    assert!(!lowered.contains("alpha"), "sanitized text: {text}");
    assert!(!lowered.contains("beta"), "sanitized text: {text}");
    let sanitized = outcome
        .result
        .transform
        .sanitized_payload
        .clone()
        .expect("enforcement must produce a sanitized payload");
    let (restored, _) = rehydrate_value(sanitized, &outcome.rehydration);
    assert_eq!(restored, payload);
}

#[test]
fn hit_limit_tail_merges_words_of_several_dictionary_rules() {
    let rules = vec![
        dictionary_rule_with("custom.alpha", 100, &[("alpha", "з1"), ("gamma", "з3")]),
        dictionary_rule_with("custom.beta", 100, &[("beta", "з2"), ("delta", "з4")]),
    ];
    let engine = engine_with_profile(substitution_profile(rules, Vec::new(), 1));
    let payload = json!({"content": "alpha gamma beta delta alpha gamma beta delta"});

    let outcome = evaluate_enforced(&engine, payload.clone());

    assert!(outcome.hit_limit_reached);
    let text = sanitized_content(&outcome.result);
    assert_eq!(text, "з1 з3 з2 з4 з1 з3 з2 з4");
    let lowered = text.to_lowercase();
    for word in ["alpha", "beta", "gamma", "delta"] {
        assert!(!lowered.contains(word), "sanitized text: {text}");
    }
    let sanitized = outcome
        .result
        .transform
        .sanitized_payload
        .clone()
        .expect("enforcement must produce a sanitized payload");
    let (restored, _) = rehydrate_value(sanitized, &outcome.rehydration);
    assert_eq!(restored, payload);
}

#[test]
fn longer_word_of_one_dictionary_rule_wins_at_the_same_start() {
    let rule =
        dictionary_rule_with("custom.words", 100, &[("secret", "one"), ("secret-key", "two")]);
    let engine = engine_with_profile(substitution_profile(vec![rule], Vec::new(), 4096));
    let payload = json!({"content": "secret-key"});

    let outcome = evaluate_enforced(&engine, payload.clone());

    assert_eq!(sanitized_content(&outcome.result), "two");
    let sanitized = outcome
        .result
        .transform
        .sanitized_payload
        .clone()
        .expect("enforcement must produce a sanitized payload");
    let (restored, _) = rehydrate_value(sanitized, &outcome.rehydration);
    assert_eq!(restored, payload);
}

#[test]
fn dictionary_rule_priority_decides_between_dictionary_rules() {
    let low = dictionary_rule_with("custom.low", 100, &[("secret", "one")]);
    let high = dictionary_rule_with("custom.high", 900, &[("secret", "two")]);
    let engine = engine_with_profile(substitution_profile(vec![low, high], Vec::new(), 4096));
    let payload = json!({"content": "secret"});
    let outcome = evaluate_enforced(&engine, payload.clone());
    assert_eq!(sanitized_content(&outcome.result), "two");
    let sanitized = outcome
        .result
        .transform
        .sanitized_payload
        .clone()
        .expect("enforcement must produce a sanitized payload");
    let (restored, _) = rehydrate_value(sanitized, &outcome.rehydration);
    assert_eq!(restored, payload);

    let low = dictionary_rule_with("custom.low", 900, &[("secret", "one")]);
    let high = dictionary_rule_with("custom.high", 100, &[("secret", "two")]);
    let engine = engine_with_profile(substitution_profile(vec![low, high], Vec::new(), 4096));
    let outcome = evaluate_enforced(&engine, json!({"content": "secret"}));
    assert_eq!(sanitized_content(&outcome.result), "one");
}

#[test]
fn longer_key_wins_among_overlapping_substitutions() {
    let rule =
        dictionary_rule_with("custom.words", 100, &[("secret", "one"), ("top secret", "two")]);
    let engine = engine_with_profile(substitution_profile(vec![rule], Vec::new(), 4096));
    let payload = json!({"content": "top secret"});

    let outcome = evaluate_enforced(&engine, payload.clone());

    assert_eq!(sanitized_content(&outcome.result), "two");
    let sanitized = outcome
        .result
        .transform
        .sanitized_payload
        .clone()
        .expect("enforcement must produce a sanitized payload");
    let (restored, _) = rehydrate_value(sanitized, &outcome.rehydration);
    assert_eq!(restored, payload);
}

#[test]
fn engine_fails_closed_without_rehydration_key() {
    let profile = substitution_profile(vec![dictionary_rule()], Vec::new(), 4096);
    let error = SanitizationEngine::new(EvaluatorConfig {
        default_profile: PROFILE_ID.to_string(),
        rehydration_key: None,
        profiles: BTreeMap::from([(PROFILE_ID.to_string(), profile)]),
    })
    .expect_err("missing rehydration key must fail closed");

    let message = match error {
        EvaluateError::InvalidProfile(message) => message,
        other => panic!("expected InvalidProfile, got {other:?}"),
    };
    assert!(message.contains("uses action token or dictionary"), "message: {message}");
    assert!(message.contains("sanitization.rehydration_key"), "message: {message}");
}

#[test]
fn engine_and_config_debug_exclude_key_and_value() {
    let rule = dictionary_rule_with("custom.words", 100, &[("key-material-7", "с3кр3т")]);
    let config = EvaluatorConfig {
        default_profile: PROFILE_ID.to_string(),
        rehydration_key: Some("substitution-test-key".to_string()),
        profiles: BTreeMap::from([(
            PROFILE_ID.to_string(),
            substitution_profile(vec![rule], Vec::new(), 4096),
        )]),
    };
    let engine = SanitizationEngine::new(config.clone()).expect("engine should build");

    for debug in [format!("{engine:?}"), format!("{config:?}")] {
        assert!(!debug.contains("key-material-7"), "debug output leaked the key: {debug}");
        assert!(!debug.contains("с3кр3т"), "debug output leaked the value: {debug}");
    }
}

#[test]
fn metadata_never_contains_key_or_value() {
    let engine = engine();
    let request = request(json!({"content": "secret"}), EvaluationMode::Enforce);

    let result = engine.evaluate(request.clone()).expect("evaluation should pass");
    for serialized in [
        serde_json::to_string(&result.explain).expect("explain should serialize"),
        serde_json::to_string(&result.audit).expect("audit should serialize"),
        serde_json::to_string(&result.decision).expect("decision should serialize"),
    ] {
        assert!(
            !serialized.to_lowercase().contains("secret"),
            "metadata leaked the key: {serialized}"
        );
        assert!(!serialized.contains("с3кр3т"), "metadata leaked the value: {serialized}");
    }

    let trace = engine.trace_foundation_flow(request).expect("foundation trace should build");
    for mapping in &trace.transform_plan.per_hit_operator_mapping {
        assert!(
            !mapping.to_lowercase().contains("secret"),
            "operator mapping leaked the key: {mapping}"
        );
        assert!(!mapping.contains("с3кр3т"), "operator mapping leaked the value: {mapping}");
    }
    assert!(trace
        .transform_plan
        .per_hit_operator_mapping
        .iter()
        .any(|mapping| mapping.contains("[PKV_SUBST:0]")));
}
