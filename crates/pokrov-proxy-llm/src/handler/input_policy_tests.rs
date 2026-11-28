use std::{collections::BTreeMap, sync::Arc};

use pokrov_config::{
    model::{
        LlmConfig, LlmDefaultsConfig, LlmProviderConfig, LlmRouteConfig, ResponseMetadataMode,
    },
    UpstreamAuthMode,
};
use pokrov_core::{
    types::{CategoryActions, EvaluationMode, EvaluatorConfig, PolicyAction, PolicyProfile},
    SanitizationEngine,
};
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::json;

use super::LLMProxyHandler;
use crate::{errors::LLMProxyError, routing::ProviderRouteTable};

fn llm_config() -> LlmConfig {
    LlmConfig {
        providers: vec![LlmProviderConfig {
            id: "openai".to_string(),
            base_url: "http://127.0.0.1:1".to_string(),
            profile_id: None,
            upstream_path: None,
            auth: Default::default(),
            timeout_ms: 30_000,
            retry_budget: 0,
            guards: None,
            guard_carrier: None,
            enabled: true,
        }],
        routes: vec![LlmRouteConfig {
            model: "gpt-4o-mini".to_string(),
            provider_id: "openai".to_string(),
            aliases: Vec::new(),
            output_sanitization: Some(false),
            guards: None,
            guard_carrier: None,
            enabled: true,
        }],
        defaults: LlmDefaultsConfig {
            profile_id: "strict".to_string(),
            output_sanitization: false,
            guards: None,
            stream_sanitization_max_buffer_bytes: 1024 * 1024,
        },
        prompt_guards: None,
    }
}

fn engine_with_secret_blocks() -> SanitizationEngine {
    let profile = PolicyProfile {
        profile_id: "strict".to_string(),
        mode_default: EvaluationMode::Enforce,
        category_actions: CategoryActions {
            secrets: PolicyAction::Block,
            pii: PolicyAction::Redact,
            corporate_markers: PolicyAction::Mask,
            custom: PolicyAction::Redact,
        },
        mask_visible_suffix: 4,
        max_hits_per_request: 1,
        custom_rules_enabled: true,
        disabled_builtin_rules: Vec::new(),
        custom_rules: Vec::new(),
        ner_enabled: false,
    };

    SanitizationEngine::new(EvaluatorConfig {
        default_profile: "strict".to_string(),
        rehydration_key: None,
        profiles: BTreeMap::from([("strict".to_string(), profile)]),
    })
    .expect("engine should build")
}

fn handler(metrics: Arc<RuntimeMetricsRegistry>) -> LLMProxyHandler {
    let routes = ProviderRouteTable::from_config(
        &llm_config(),
        &BTreeMap::new(),
        &BTreeMap::new(),
    )
    .expect("route table should build");

    LLMProxyHandler::new(
        Some(Arc::new(engine_with_secret_blocks())),
        metrics,
        routes,
        ResponseMetadataMode::Enabled,
        #[cfg(feature = "llm_payload_trace")]
        None,
    )
    .expect("handler should build")
}

#[tokio::test]
async fn truncation_reason_and_blocked_evaluation_count_once_when_block_also_retained() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let handler = handler(metrics.clone());

    // The instruction retains a blocking secret hit and also discards a
    // qualifying PII match at the shared cap.
    let result = handler
        .handle_responses(
            "hook-both".to_string(),
            json!({
                "model": "gpt-4o-mini",
                "stream": false,
                "instructions": "sk-instruction123 alice@example.com",
                "input": "hello"
            }),
            "strict",
            UpstreamAuthMode::Static,
            None,
        )
        .await;
    assert!(matches!(result, Err(LLMProxyError::PolicyBlocked { .. })));

    let after_both = metrics.snapshot();
    assert_eq!(after_both.blocked_evaluations_total, 1);
    assert_eq!(after_both.llm_blocked_requests_total, 1);

    // An ordinary block with no discarded qualifying match still counts once.
    let result = handler
        .handle_responses(
            "hook-ordinary".to_string(),
            json!({
                "model": "gpt-4o-mini",
                "stream": false,
                "instructions": "token sk-test-12345678",
                "input": "hello"
            }),
            "strict",
            UpstreamAuthMode::Static,
            None,
        )
        .await;
    assert!(matches!(result, Err(LLMProxyError::PolicyBlocked { .. })));

    let after_ordinary = metrics.snapshot();
    assert_eq!(after_ordinary.blocked_evaluations_total, 2);
    assert_eq!(after_ordinary.llm_blocked_requests_total, 2);
}
