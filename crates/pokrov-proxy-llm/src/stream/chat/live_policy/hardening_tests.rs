//! Live hardening tests: malformed data is never repaired by the scrub, and
//! the core output budget stops expansion before replacement materialization.

use std::collections::BTreeMap;

use bytes::Bytes;
use pokrov_core::{
    types::{
        CategoryActions, CustomRule, DetectionCategory, EvaluateWithBudgetError, EvaluationMode,
        EvaluatorConfig, PolicyAction, PolicyProfile,
    },
    SanitizationEngine,
};
use serde_json::{json, Value};

use super::super::policy::evaluate_policy_frame_payload_with_output_budget;
use super::{inspect_chat_frame, FrameFailure, FrameOutcome, PolicyTotals};
use crate::redaction::SecretScrubber;
use crate::stream::{SourceFrame, SourceFrameKind};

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

fn replacement_rule(template: &str) -> CustomRule {
    CustomRule {
        rule_id: "custom.Z".to_string(),
        category: DetectionCategory::Custom,
        pattern: "Z".to_string(),
        action: PolicyAction::Replace,
        priority: 100,
        replacement_template: Some(template.to_string()),
        enabled: true,
        deterministic: None,
    }
}

fn scrubber(secrets: &[&str]) -> SecretScrubber {
    SecretScrubber::new(secrets.iter().copied())
}

fn complete(bytes: &[u8]) -> SourceFrame {
    SourceFrame {
        bytes: Bytes::copy_from_slice(bytes),
        start: 0,
        kind: SourceFrameKind::Complete,
        continuation: Bytes::new(),
    }
}

fn inspect(bytes: &[u8], scrubber: &SecretScrubber, engine: &SanitizationEngine) -> FrameOutcome {
    inspect_chat_frame(complete(bytes), scrubber, "req-live", "strict", engine)
}

fn first_payload(bytes: &[u8]) -> Value {
    let text = std::str::from_utf8(bytes).expect("utf-8");
    let line = text
        .lines()
        .find(|line| line.starts_with("data: ") && !line.contains("[DONE]"))
        .expect("data line");
    serde_json::from_str(line.strip_prefix("data: ").expect("data prefix")).expect("payload")
}

#[test]
fn malformed_data_with_exact_or_escaped_credential_is_rejected_unreleased() {
    let secret = "sk-live-123456";
    let escaped = "sk\\u002dlive\\u002d123456";
    let engine = engine(Vec::new());

    for payload in [
        format!("{{\"text\":\"{secret}\""),
        format!("{{\"text\":\"{escaped}\""),
    ] {
        let event = format!("data: {payload}\n\n");
        match inspect(event.as_bytes(), &scrubber(&[secret]), &engine) {
            FrameOutcome::Failed(FrameFailure::InvalidFrame, totals) => {
                assert_eq!(totals, PolicyTotals::default());
            }
            other => panic!("expected invalid-frame failure, got {other:?}"),
        }
    }
}

#[test]
fn quote_bearing_credential_is_not_repaired_or_released() {
    let secret = "route\"secret";
    // The unescaped quote splits the JSON string; the old literal fallback
    // replaced the secret and repaired this into valid JSON.
    let payload = r#"{"x":"route"secret"}"#;
    assert!(serde_json::from_str::<Value>(payload).is_err());
    assert!(serde_json::from_str::<Value>(&payload.replace(secret, "[REDACTED]")).is_ok());
    let event = format!("data: {payload}\n\n");

    match inspect(event.as_bytes(), &scrubber(&[secret]), &engine(Vec::new())) {
        FrameOutcome::Failed(FrameFailure::InvalidFrame, totals) => {
            assert_eq!(totals, PolicyTotals::default());
        }
        other => panic!("expected invalid-frame failure, got {other:?}"),
    }
}

#[test]
fn escaped_quote_credential_in_valid_json_is_scrubbed() {
    let secret = "route\"secret";
    let payload = r#"{"x":"route\"secret"}"#;
    assert!(serde_json::from_str::<Value>(payload).is_ok());
    let event = format!("data: {payload}\n\n");

    let FrameOutcome::Approved(approved) =
        inspect(event.as_bytes(), &scrubber(&[secret]), &engine(Vec::new()))
    else {
        panic!("expected approved frame");
    };
    let text = std::str::from_utf8(&approved.bytes).expect("utf-8");
    assert!(!text.contains(r#"route\"secret"#));
    assert!(text.contains("[REDACTED]"));
}

#[test]
fn valid_json_with_the_same_credential_is_scrubbed_and_approved() {
    let secret = "sk-live-123456";
    let escaped = "sk\\u002dlive\\u002d123456";
    let engine = engine(Vec::new());

    for payload in [json!({"text": secret}).to_string(), format!("{{\"text\":\"{escaped}\"}}")] {
        let event = format!("data: {payload}\n\n");
        let FrameOutcome::Approved(approved) =
            inspect(event.as_bytes(), &scrubber(&[secret]), &engine)
        else {
            panic!("expected approved frame");
        };
        let text = std::str::from_utf8(&approved.bytes).expect("utf-8");
        assert!(!text.contains(secret));
        assert!(!text.contains(escaped));
        assert!(text.contains("[REDACTED]"));
    }
}

#[test]
fn many_large_replacements_fail_with_staging_limit_before_release() {
    let template = "L".repeat(20_000);
    let engine = engine(vec![replacement_rule(&template)]);
    let event = format!(
        "data: {}\n\n",
        json!({"choices": [{"index": 0, "delta": {"content": "Z".repeat(12)}}]})
    );

    match inspect(event.as_bytes(), &scrubber(&[]), &engine) {
        FrameOutcome::Failed(FrameFailure::StagingLimit, totals) => {
            assert_eq!(totals, PolicyTotals::default());
        }
        other => panic!("expected staging limit, got {other:?}"),
    }
}

#[test]
fn live_helper_surfaces_the_evaluator_budget_error() {
    let template = "L".repeat(20_000);
    let engine = engine(vec![replacement_rule(&template)]);
    let payload = json!({"choices": [{"index": 0, "delta": {"content": "Z".repeat(12)}}]});

    let error = match evaluate_policy_frame_payload_with_output_budget(
        "req-live",
        "strict",
        payload,
        &engine,
        Some(1024),
    ) {
        Ok(_) => panic!("replacement templates must exceed the evaluator budget"),
        Err(error) => error,
    };
    assert!(matches!(error, EvaluateWithBudgetError::OutputBudgetExceeded));
}

#[test]
fn retained_block_before_budget_exhaustion_is_policy_blocked() {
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
    let engine = engine(vec![block, replacement_rule(&"L".repeat(200_000))]);
    let event = format!(
        "data: {}\n\n",
        json!({"choices": [{"index": 0, "delta": {"content": "QZ"}}]})
    );
    match inspect(event.as_bytes(), &scrubber(&[]), &engine) {
        FrameOutcome::Blocked(totals) => {
            assert_eq!(totals.final_action, PolicyAction::Block);
            assert_eq!(totals.rule_hits_total, 1);
        }
        other => panic!("expected policy block instead of evaluation error, got {other:?}"),
    }
}

#[test]
fn within_budget_replacements_are_approved() {
    let template = "L".repeat(64);
    let engine = engine(vec![replacement_rule(&template)]);
    let event = format!(
        "data: {}\n\n",
        json!({"choices": [{"index": 0, "delta": {"content": "ZZZ"}}]})
    );

    let FrameOutcome::Approved(approved) =
        inspect(event.as_bytes(), &scrubber(&[]), &engine)
    else {
        panic!("expected approved frame");
    };
    assert_eq!(approved.totals.rule_hits_total, 3);
    assert_eq!(
        first_payload(&approved.bytes)["choices"][0]["delta"]["content"],
        template.repeat(3)
    );
}
