use std::sync::Arc;

use pokrov_config::model::RuntimeConfig;
use pokrov_core::{types::EvaluateError, SanitizationEngine};

use super::BootstrapError;

#[cfg(feature = "ner")]
pub(super) fn init_ner_engine(
    engine: SanitizationEngine,
    config: &RuntimeConfig,
) -> Result<SanitizationEngine, BootstrapError> {
    use pokrov_core::ner_adapter::{NerAdapter, NerAdapterConfig, NerFailMode};

    let Some(ner_config) = &config.ner else {
        return Ok(engine);
    };
    if !ner_config.enabled {
        return Ok(engine);
    }

    let num_models = ner_config.models.len();

    let ner_engine = pokrov_ner::NerEngine::new(pokrov_ner::NerConfig {
        models: ner_config
            .models
            .iter()
            .map(|m| pokrov_ner::model::NerModelBinding {
                language: m.language.clone(),
                model_path: std::path::PathBuf::from(&m.model_path),
                tokenizer_path: std::path::PathBuf::from(&m.tokenizer_path),
                priority: m.priority,
            })
            .collect(),
        default_language: ner_config.default_language.clone(),
        fallback_language: ner_config.fallback_language.clone(),
        timeout_ms: ner_config.timeout_ms,
        max_seq_length: ner_config.max_seq_length,
        confidence_threshold: ner_config.confidence_threshold,
        execution: ner_config.execution,
        merge_strategy: ner_config.merge_strategy,
    })
    .map_err(|e| {
        BootstrapError::Sanitization(EvaluateError::RuntimeFailure(format!(
            "NER engine init failed: {e}"
        )))
    })?;

    let adapter = Arc::new(NerAdapter::new(
        ner_engine,
        NerAdapterConfig {
            enabled: true,
            fail_mode: NerFailMode::FailOpen,
            entity_types: vec![
                pokrov_ner::NerEntityType::Person,
                pokrov_ner::NerEntityType::Organization,
            ],
            timeout_ms: ner_config.timeout_ms,
            execution_mode: ner_config.execution,
            num_models,
        },
    ));

    let mut ner_profile_types =
        std::collections::HashMap::<String, Vec<pokrov_ner::NerEntityType>>::new();
    let mut ner_profile_fail_modes = std::collections::HashMap::<String, NerFailMode>::new();
    for (profile_id, profile_cfg) in &ner_config.profiles {
        let fail_mode = match profile_cfg.fail_mode {
            pokrov_config::model::NerFailMode::FailOpen => NerFailMode::FailOpen,
            pokrov_config::model::NerFailMode::FailClosed => NerFailMode::FailClosed,
        };
        ner_profile_fail_modes.insert(profile_id.clone(), fail_mode);

        let types: Vec<pokrov_ner::NerEntityType> = profile_cfg
            .entity_types
            .iter()
            .filter_map(|s| serde_json::from_value(serde_json::json!(s)).ok())
            .collect();
        if !types.is_empty() {
            ner_profile_types.insert(profile_id.clone(), types);
        }
    }

    let mut engine = engine
        .with_ner(adapter)
        .with_ner_profiles(ner_profile_types)
        .with_ner_fail_modes(ner_profile_fail_modes)
        .with_ner_llm_skip_filter(ner_config.skip_llm_tools_and_system);

    if !ner_config.skip_fields.is_empty() {
        let patterns: Result<Vec<regex::Regex>, _> = ner_config
            .skip_fields
            .iter()
            .map(|p| {
                regex::Regex::new(p).map_err(|e| {
                    BootstrapError::Sanitization(EvaluateError::RuntimeFailure(format!(
                        "NER skip_fields pattern invalid: {e}"
                    )))
                })
            })
            .collect();
        engine = engine.with_ner_skip_fields(patterns?);
    }

    if !ner_config.strip_values.is_empty() {
        let patterns: Result<Vec<regex::Regex>, _> = ner_config
            .strip_values
            .iter()
            .map(|p| {
                regex::Regex::new(p).map_err(|e| {
                    BootstrapError::Sanitization(EvaluateError::RuntimeFailure(format!(
                        "NER strip_values pattern invalid: {e}"
                    )))
                })
            })
            .collect();
        engine = engine.with_ner_strip_values(patterns?);
    }

    if !ner_config.exclude_entity_patterns.is_empty() {
        let patterns: Result<Vec<regex::Regex>, _> = ner_config
            .exclude_entity_patterns
            .iter()
            .map(|p| {
                regex::Regex::new(p).map_err(|e| {
                    BootstrapError::Sanitization(EvaluateError::RuntimeFailure(format!(
                        "NER exclude_entity_patterns pattern invalid: {e}"
                    )))
                })
            })
            .collect();
        engine = engine.with_ner_exclude_entity_patterns(patterns?);
    }

    Ok(engine)
}
