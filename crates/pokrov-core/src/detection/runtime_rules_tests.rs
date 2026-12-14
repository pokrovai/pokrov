use std::collections::BTreeSet;

use regex::Regex;
use serde_json::json;

use crate::types::{
    CategoryActions, DetectionCategory, EvaluationMode, OutputBudget,
    PolicyAction, PolicyProfile,
};

use super::{
    detect_payload, detect_payload_with_output_budget, emit_rule_matches, CompiledCustomRule,
    CompiledFieldGate, DetectionState, RuleMatchContext,
};

fn probe_profile(max_hits_per_request: u32) -> PolicyProfile {
    PolicyProfile {
        profile_id: "probe".to_string(),
        mode_default: EvaluationMode::Enforce,
        category_actions: CategoryActions {
            secrets: PolicyAction::Allow,
            pii: PolicyAction::Allow,
            corporate_markers: PolicyAction::Allow,
            custom: PolicyAction::Redact,
        },
        mask_visible_suffix: 4,
        max_hits_per_request,
        custom_rules: Vec::new(),
        custom_rules_enabled: true,
        // Isolate the probe rule so built-in fixtures cannot consume the cap.
        disabled_builtin_rules: super::runtime_builtins::BUILTIN_RULES
            .iter()
            .map(|rule| rule.rule_id.to_string())
            .collect(),
        ner_enabled: false,
        dictionary_rules: Vec::new(),
    }
}

fn probe_rule(allowlist: Option<BTreeSet<String>>) -> CompiledCustomRule {
    CompiledCustomRule {
        rule_id: "custom.probe".to_string(),
        category: DetectionCategory::Custom,
        action: PolicyAction::Redact,
        priority: 100,
        replacement_template: None,
        matcher: Regex::new("Q[A-Z]+").expect("probe regex should compile"),
        deterministic: None,
        deterministic_context: None,
        deterministic_allowlist: allowlist,
    }
}

#[test]
fn detection_hit_limit_coalesces_remaining_matches_into_tail_hits() {
    let qualified = json!({"probe": "QONE QTWO"});

    let completed = detect_payload(&qualified, &probe_profile(2), &[probe_rule(None)], &[]);
    assert_eq!(completed.hits.len(), 2, "a completed scan at the cap retains every hit");
    assert!(
        !completed.hit_limit_reached,
        "retaining exactly max_hits_per_request matches is not truncation"
    );

    let truncated = detect_payload(&qualified, &probe_profile(1), &[probe_rule(None)], &[]);
    assert_eq!(truncated.hits.len(), 2, "the remaining matches collapse into one tail hit");
    assert!(truncated.hit_limit_reached);
    assert_eq!(truncated.hits[0].start, 0, "the first qualifying match is retained");
    assert_eq!(truncated.hits[0].end, 4);
    assert_eq!(truncated.hits[1].start, 5, "the tail hit starts at the first unrecorded match");
    assert_eq!(truncated.hits[1].end, "QONE QTWO".len(), "the tail hit reaches the leaf end");

    let filtered = json!({"probe": "QONE QSKIP"});
    let filtered_at_cap = detect_payload(
        &filtered,
        &probe_profile(1),
        &[probe_rule(Some(BTreeSet::from(["QSKIP".to_string()])))],
        &[],
    );
    assert_eq!(filtered_at_cap.hits.len(), 1);
    assert!(
        !filtered_at_cap.hit_limit_reached,
        "a filtered nonqualifying candidate at the cap must not report truncation"
    );

    let mixed = json!({"probe": "QONE QSKIP QTWO"});
    let coalesced_after_filter = detect_payload(
        &mixed,
        &probe_profile(1),
        &[probe_rule(Some(BTreeSet::from(["QSKIP".to_string()])))],
        &[],
    );
    assert_eq!(coalesced_after_filter.hits.len(), 2);
    assert!(coalesced_after_filter.hit_limit_reached);
    assert_eq!(
        coalesced_after_filter.hits[1].start, 11,
        "the tail hit starts at the first qualifying match after filtered candidates"
    );
    assert_eq!(coalesced_after_filter.hits[1].end, "QONE QSKIP QTWO".len());
}

#[test]
fn detection_hit_limit_still_scans_later_leaves_with_tail_hits() {
    let payload = json!({"a": "QONE QONE QONE", "b": "QTWO"});
    let scan = detect_payload(&payload, &probe_profile(2), &[probe_rule(None)], &[]);

    assert!(scan.hit_limit_reached);
    assert_eq!(scan.hits.len(), 4);
    assert_eq!(scan.hits[0].json_pointer, "/a");
    assert_eq!((scan.hits[0].start, scan.hits[0].end), (0, 4));
    assert_eq!(scan.hits[1].json_pointer, "/a");
    assert_eq!((scan.hits[1].start, scan.hits[1].end), (5, 9));
    assert_eq!(scan.hits[2].json_pointer, "/a");
    assert_eq!(
        (scan.hits[2].start, scan.hits[2].end),
        (10, "QONE QONE QONE".len()),
        "the first leaf coalesces its third match into a tail hit"
    );
    assert_eq!(
        scan.hits[3].json_pointer, "/b",
        "a later leaf must still be scanned after the cap is exhausted"
    );
    assert_eq!(
        (scan.hits[3].start, scan.hits[3].end),
        (0, 4),
        "the later leaf's qualifying match becomes its own tail hit"
    );
}

#[test]
fn zero_hit_cap_retains_first_qualifying_match_as_tail_hit() {
    // A zero cap must still retain the first qualifying match as a tail hit:
    // startup approval relies on the content hit existing instead of being
    // discarded before retention.
    let payload = json!({"probe": "QONE QTWO"});

    let scan = detect_payload(&payload, &probe_profile(0), &[probe_rule(None)], &[]);

    assert_eq!(scan.hits.len(), 1);
    assert!(scan.hit_limit_reached);
    assert_eq!(
        (scan.hits[0].start, scan.hits[0].end),
        (0, 9),
        "the tail hit must span from the first qualifying match to the leaf end"
    );
    assert_eq!(scan.hits[0].rule_id, "custom.probe");
}

#[test]
fn field_gate_matches_expected_pointer_suffixes() {
    let gate = CompiledFieldGate {
        json_pointer_suffixes: vec!["/first_name".to_string(), "/last_name".to_string()],
    };

    assert!(gate.matches_json_pointer("/tool_args/first_name"));
    assert!(gate.matches_json_pointer("/profile/last_name"));
    assert!(!gate.matches_json_pointer("/profile/display_name"));
}

#[test]
fn shared_rule_executor_respects_field_gate_before_matching() {
    let matcher = Regex::new("Alice").expect("regex should compile");
    let field_gate = CompiledFieldGate { json_pointer_suffixes: vec!["/first_name".to_string()] };
    let rule = RuleMatchContext {
        rule_id: "builtin.test.person_name",
        category: DetectionCategory::Pii,
        action: PolicyAction::Redact,
        priority: 100,
        replacement_template: None,
        matcher: &matcher,
        validator: crate::types::DeterministicValidatorKind::None,
        normalization: crate::types::DeterministicNormalizationMode::Preserve,
        deterministic_context: None,
        deterministic_allowlist: None,
        field_gate: Some(&field_gate),
    };
    let allowlist = BTreeSet::new();
    let mut state = DetectionState {
        allowlist: &allowlist,
        max_hits: usize::MAX,
        hit_limit_reached: false,
        hits: Vec::new(),
        output_budget: None,
        budget_exceeded: false,
    };

    emit_rule_matches("/tool_args/display_name", "Alice", rule, &mut state)
        .expect("unbounded detection cannot fail");

    assert!(state.hits.is_empty());
    assert!(!state.hit_limit_reached);
}

#[test]
fn detection_charges_templates_before_copying_and_stops_at_the_budget() {
    let template = "L".repeat(64);
    let mut rule = probe_rule(None);
    rule.replacement_template = Some(template.clone());
    let profile = probe_profile(4096);
    let payload = json!({"probe": "QONE QTWO QTHREE"});

    let mut short_budget = OutputBudget::new(2 * template.len());
    let outcome = detect_payload_with_output_budget(
        &payload,
        &profile,
        &[rule.clone()],
        &[],
        Some(&mut short_budget),
    );
    assert!(outcome.budget_exceeded);
    assert_eq!(outcome.scan.hits.len(), 2, "retained hits survive the budget stop");
    assert_eq!(
        short_budget.used(),
        2 * template.len(),
        "the failing template is rejected before its copy is charged"
    );

    let mut enough_budget = OutputBudget::new(3 * template.len());
    let outcome = detect_payload_with_output_budget(
        &payload,
        &profile,
        &[rule],
        &[],
        Some(&mut enough_budget),
    );
    assert!(!outcome.budget_exceeded);
    assert_eq!(outcome.scan.hits.len(), 3);
    assert!(!outcome.scan.hit_limit_reached);
}
