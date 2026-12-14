use std::collections::BTreeMap;

use crate::{
    types::{
        CategoryActions, CustomRule, DetectionCategory, EvaluateError, EvaluationMode,
        EvaluatorConfig, PolicyAction, PolicyProfile,
    },
    SanitizationEngine, StartupInstructionApproval,
};

fn engine_with_rule(
    pattern: &str,
    action: PolicyAction,
    max_hits_per_request: u32,
) -> SanitizationEngine {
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
        max_hits_per_request,
        custom_rules_enabled: true,
        disabled_builtin_rules: Vec::new(),
        custom_rules: vec![CustomRule {
            rule_id: "custom.startup_material".to_string(),
            category: DetectionCategory::Custom,
            pattern: pattern.to_string(),
            action,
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
fn startup_approval_accepts_clean_static_material() {
    let engine = engine_with_rule("NEVER-MATCH-THIS", PolicyAction::Block, 16);
    for role in ["system", "developer"] {
        assert_eq!(
            engine
                .approve_startup_instruction(
                    "strict",
                    role,
                    "Follow the approved operator guidance for this deployment."
                )
                .expect("approval should evaluate"),
            StartupInstructionApproval::Approved
        );
    }
}

#[test]
fn startup_approval_rejects_allow_block_and_transform_hits() {
    for action in [PolicyAction::Allow, PolicyAction::Block, PolicyAction::Redact] {
        let engine = engine_with_rule("(?i)approved operator guidance", action, 16);
        assert_eq!(
            engine
                .approve_startup_instruction(
                    "strict",
                    "system",
                    "Follow the approved operator guidance for this deployment."
                )
                .expect("approval should evaluate"),
            StartupInstructionApproval::Rejected,
            "even an allow or transform hit is not approved material"
        );
    }
}

#[test]
fn startup_approval_rejects_a_truncated_scan() {
    let engine = engine_with_rule("(?i)guard", PolicyAction::Allow, 1);
    assert_eq!(
        engine
            .approve_startup_instruction("strict", "system", "guard guard guard")
            .expect("approval should evaluate"),
        StartupInstructionApproval::Rejected
    );
}

#[test]
fn startup_approval_ignores_role_only_hits_blocks_and_transforms() {
    let text = "clean operator material";
    for action in [PolicyAction::Allow, PolicyAction::Mask, PolicyAction::Redact, PolicyAction::Block]
    {
        let engine = engine_with_rule("^system$", action, 16);
        assert_eq!(
            engine
                .approve_startup_instruction("strict", "system", text)
                .expect("approval should evaluate"),
            StartupInstructionApproval::Approved,
            "a role-only {action:?} hit must not reject clean operator content"
        );
    }
}

#[test]
fn startup_approval_accepts_role_truncation_after_content_scan() {
    let engine = engine_with_rule("s", PolicyAction::Block, 1);
    // The content leaf has no `s`; the role leaf does and exhausts the cap
    // after the content has already been visited.
    assert_eq!(
        engine
            .approve_startup_instruction("strict", "system", "clean operator material")
            .expect("approval should evaluate"),
        StartupInstructionApproval::Approved
    );
}

#[test]
fn startup_approval_accepts_zero_cap_role_hit_after_complete_content_scan() {
    let engine = engine_with_rule("^system$", PolicyAction::Block, 0);
    // A zero cap coalesces the role match into a tail hit. The content leaf
    // has no match of its own, so its scan remains complete and trusted.
    assert_eq!(
        engine
            .approve_startup_instruction("strict", "system", "clean operator material")
            .expect("approval should evaluate"),
        StartupInstructionApproval::Approved
    );
}

#[test]
fn startup_approval_checks_content_in_both_instruction_roles() {
    let engine = engine_with_rule("(?i)approved operator guidance", PolicyAction::Block, 16);
    for role in ["system", "developer"] {
        assert_eq!(
            engine
                .approve_startup_instruction(
                    "strict",
                    role,
                    "Follow the approved operator guidance for this deployment."
                )
                .expect("approval should evaluate"),
            StartupInstructionApproval::Rejected,
            "content hits must reject under both instruction roles"
        );
    }
}

#[test]
fn startup_approval_rejects_unknown_roles_and_profiles() {
    let engine = engine_with_rule("NEVER-MATCH-THIS", PolicyAction::Block, 16);
    assert!(matches!(
        engine.approve_startup_instruction("strict", "user", "clean material"),
        Err(EvaluateError::InvalidInput(_))
    ));
    assert!(engine.approve_startup_instruction("missing", "system", "clean material").is_err());
}

#[cfg(feature = "ner")]
mod ner_approval_tests {
    use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

    use pokrov_ner::{
        model::NerModelBinding, NerConfig, NerEngine, NerEntityType, NerExecutionMode,
        NerMergeStrategy,
    };

    use crate::{
        ner_adapter::{NerAdapter, NerAdapterConfig, NerFailMode},
        types::{
            CategoryActions, EvaluationMode, EvaluatorConfig, PolicyAction, PolicyProfile,
        },
        SanitizationEngine, StartupInstructionApproval,
    };

    fn model_dir() -> PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../models/bert-base-NER")
    }

    fn model_files_available() -> bool {
        let model_dir = model_dir();
        model_dir.join("model.onnx").is_file() && model_dir.join("tokenizer.json").is_file()
    }

    fn engine_with_ner(timeout_ms: u64) -> Option<SanitizationEngine> {
        // CI checkouts do not ship the large ONNX model files. Skip only when
        // the model pair is absent so local runs still exercise real NER.
        if !model_files_available() {
            return None;
        }
        let model_dir = model_dir();
        let ner_engine = NerEngine::new(NerConfig {
            models: vec![NerModelBinding {
                language: "en".to_string(),
                model_path: model_dir.join("model.onnx"),
                tokenizer_path: model_dir.join("tokenizer.json"),
                priority: 100,
            }],
            default_language: "en".to_string(),
            fallback_language: "en".to_string(),
            timeout_ms,
            max_seq_length: 512,
            confidence_threshold: 0.5,
            execution: NerExecutionMode::Auto,
            merge_strategy: NerMergeStrategy::HighestScore,
        })
        .expect("NER model should load");

        let adapter = Arc::new(NerAdapter::new(
            ner_engine,
            NerAdapterConfig {
                enabled: true,
                fail_mode: NerFailMode::FailOpen,
                entity_types: vec![NerEntityType::Person, NerEntityType::Organization],
                timeout_ms,
                execution_mode: NerExecutionMode::Auto,
                num_models: 1,
            },
        ));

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
            custom_rules: Vec::new(),
            ner_enabled: true,
            dictionary_rules: Vec::new(),
        };

        Some(
            SanitizationEngine::new(EvaluatorConfig {
                default_profile: "strict".to_string(),
                rehydration_key: None,
                profiles: BTreeMap::from([("strict".to_string(), profile)]),
            })
            .expect("engine should build")
            .with_ner(adapter)
            .with_ner_llm_skip_filter(false),
        )
    }

    #[test]
    fn startup_approval_rejects_ner_hits_inside_content() {
        let Some(engine) = engine_with_ner(5_000) else {
            eprintln!("skipping startup_approval_rejects_ner_hits_inside_content: NER model files are absent");
            return;
        };
        assert_eq!(
            engine
                .approve_startup_instruction("strict", "system", "Alice Johnson")
                .expect("approval should evaluate"),
            StartupInstructionApproval::Rejected
        );
    }

    #[test]
    fn startup_approval_rejects_degraded_evaluation() {
        let Some(engine) = engine_with_ner(0) else {
            eprintln!("skipping startup_approval_rejects_degraded_evaluation: NER model files are absent");
            return;
        };
        assert_eq!(
            engine
                .approve_startup_instruction("strict", "developer", "clean operator material")
                .expect("approval should evaluate"),
            StartupInstructionApproval::Rejected
        );
    }
}
