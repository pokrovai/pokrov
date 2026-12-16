//! Shared fixtures for native Codex handler tests.
//!
//! The scripted provider uses the repository's raw TCP convention so every test
//! controls upstream responses, captures requests and uses synthetic secrets.

use std::{
    collections::BTreeMap,
    sync::{mpsc, mpsc::Receiver, Arc},
};

use http::{HeaderMap, HeaderValue};
use pokrov_config::{
    model::{LlmConfig, ResponseMetadataMode},
    UpstreamAuthMode,
};
use pokrov_core::{
    types::{
        CategoryActions, CustomRule, DetectionCategory, EvaluationMode, EvaluatorConfig,
        PolicyAction, PolicyProfile,
    },
    SanitizationEngine,
};
use pokrov_metrics::{hooks::SharedRuntimeMetricsHooks, registry::RuntimeMetricsRegistry};
use serde_json::{json, Value};

use crate::{
    audit::LLMAuditEvent,
    errors::LLMProxyError,
    handler::LLMProxyHandler,
    routing::ProviderRouteTable,
    types::{CodexCredentials, CodexEndpoint, CodexRequestAuth, LLMProxyResponse},
};

use super::{CodexAudit, PreparedCodexRequest};

pub(crate) const CORPORATE_HEADER_NAME: &str = "X-Upstream-Api-Key";
pub(crate) const CORPORATE_SECRET: &str = "corporate-key-sentinel-7a4f";
const PROVIDER_ID: &str = "corporate";
const DEFAULT_PROFILE: &str = "strict";

mod provider;
pub(crate) use provider::{
    spawn_scripted_provider, CapturedRequest, ResponseScript, ScriptedProvider,
};

pub(crate) fn spawn_responding_provider<F>(responder: F) -> ScriptedProvider
where
    F: FnOnce(&CapturedRequest) -> ResponseScript + Send + 'static,
{
    provider::spawn_responding_provider(responder)
}

pub(crate) fn credentials(bearer: &str, account: &str) -> CodexCredentials {
    CodexCredentials::new(
        bearer.to_string(),
        HeaderValue::from_str(account).expect("account header value should be valid"),
    )
}

#[cfg(feature = "llm_payload_trace")]
pub(crate) fn native_routes(base_url: &str, output_sanitization: bool) -> ProviderRouteTable {
    native_routes_with_limit(base_url, output_sanitization, 1_048_576)
}

pub(crate) fn native_routes_with_limit(
    base_url: &str,
    output_sanitization: bool,
    stream_limit: usize,
) -> ProviderRouteTable {
    let value = json!({
        "providers": [{
            "id": PROVIDER_ID,
            "base_url": base_url,
            "upstream_path": "/responses",
            "codex_passthrough": true,
            "auth": {
                "api_key": "",
                "headers": { CORPORATE_HEADER_NAME: "env:UPSTREAM_API_KEY" }
            },
            "timeout_ms": 5000,
            "retry_budget": 0,
            "enabled": true
        }],
        "routes": [{
            "model": "gpt-5.4",
            "provider_id": PROVIDER_ID,
            "aliases": ["codex/gpt-5.4"],
            "output_sanitization": output_sanitization,
            "enabled": true
        }],
        "defaults": {
            "profile_id": DEFAULT_PROFILE,
            "output_sanitization": output_sanitization,
            "stream_sanitization_max_buffer_bytes": stream_limit
        }
    });
    let mut config: LlmConfig =
        serde_json::from_value(value).expect("test config should deserialize");
    config.providers[0].upstream_auth_mode = Some(UpstreamAuthMode::Passthrough);
    let headers = BTreeMap::from([(
        PROVIDER_ID.to_string(),
        BTreeMap::from([(CORPORATE_HEADER_NAME.to_string(), CORPORATE_SECRET.to_string())]),
    )]);
    ProviderRouteTable::from_config(&config, &BTreeMap::new(), &headers)
        .expect("route table should build")
}

pub(crate) fn native_handler(
    base_url: &str,
    engine: Option<SanitizationEngine>,
    output_sanitization: bool,
    metrics: Arc<RuntimeMetricsRegistry>,
) -> LLMProxyHandler {
    native_handler_with_limit(base_url, engine, output_sanitization, metrics, 1_048_576)
}

pub(crate) fn native_handler_with_limit(
    base_url: &str,
    engine: Option<SanitizationEngine>,
    output_sanitization: bool,
    metrics: Arc<RuntimeMetricsRegistry>,
    stream_limit: usize,
) -> LLMProxyHandler {
    LLMProxyHandler::new(
        engine.map(Arc::new),
        metrics,
        native_routes_with_limit(base_url, output_sanitization, stream_limit),
        ResponseMetadataMode::Enabled,
        #[cfg(feature = "llm_payload_trace")]
        None,
    )
    .expect("handler should build")
}

#[cfg(feature = "llm_payload_trace")]
pub(crate) fn native_handler_with_trace(
    base_url: &str,
    engine: Option<SanitizationEngine>,
    output_sanitization: bool,
    metrics: Arc<RuntimeMetricsRegistry>,
    sink: crate::trace::LlmPayloadTraceSink,
) -> LLMProxyHandler {
    LLMProxyHandler::new(
        engine.map(Arc::new),
        metrics,
        native_routes(base_url, output_sanitization),
        ResponseMetadataMode::Enabled,
        Some(sink),
    )
    .expect("handler should build")
}

pub(crate) fn custom_rule(
    rule_id: &str,
    pattern: &str,
    action: PolicyAction,
    template: Option<&str>,
) -> CustomRule {
    CustomRule {
        rule_id: rule_id.to_string(),
        category: DetectionCategory::Custom,
        pattern: pattern.to_string(),
        action,
        priority: 100,
        replacement_template: template.map(str::to_string),
        enabled: true,
        deterministic: None,
    }
}

pub(crate) fn marker_engine(extra: Vec<CustomRule>) -> SanitizationEngine {
    let mut rules = vec![custom_rule(
        "custom.marker",
        "SECRET-[0-9]+",
        PolicyAction::Replace,
        Some("[PKV_TOKEN]"),
    )];
    rules.extend(extra);
    rule_engine(rules, Some("codex-json-test-key"))
}

pub(crate) fn rule_engine(
    rules: Vec<CustomRule>,
    rehydration_key: Option<&str>,
) -> SanitizationEngine {
    let profile = PolicyProfile {
        profile_id: DEFAULT_PROFILE.to_string(),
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
    };
    SanitizationEngine::new(EvaluatorConfig {
        default_profile: DEFAULT_PROFILE.to_string(),
        rehydration_key: rehydration_key.map(str::to_string),
        profiles: BTreeMap::from([(DEFAULT_PROFILE.to_string(), profile)]),
    })
    .expect("engine should build")
}

pub(crate) fn allow_engine() -> SanitizationEngine {
    rule_engine(Vec::new(), None)
}

pub(crate) fn request_payload(text: &str) -> Value {
    json!({
        "model": "gpt-5.4",
        "stream": false,
        "instructions": "follow the operator instructions",
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": text}]
        }]
    })
}

pub(crate) fn input_text(payload: &Value) -> &str {
    payload["input"][0]["content"][0]["text"]
        .as_str()
        .expect("input text should be a string")
}

pub(crate) fn token_from_payload(payload: &Value) -> String {
    extract_token(input_text(payload))
}

pub(crate) fn message_output(text: &str) -> Value {
    json!({
        "id": "msg_1", "type": "message", "role": "assistant",
        "content": [{"type": "output_text", "text": text}]
    })
}

pub(crate) fn function_call_output(name: &str, arguments: Value) -> Value {
    json!({
        "id": "fc_1", "type": "function_call", "call_id": "call_1", "name": name,
        "arguments": serde_json::to_string(&arguments).expect("arguments should serialize")
    })
}

pub(crate) fn native_response_body(
    id: impl Into<String>,
    object: &str,
    status: &str,
    output: Value,
) -> Value {
    json!({
        "id": id.into(), "object": object, "status": status, "output": output,
        "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
    })
}

pub(crate) fn extract_token(text: &str) -> String {
    const PREFIX: &str = "__PKV_";
    let start = text.find(PREFIX).expect("text should contain a marker token");
    let rest = &text[start + PREFIX.len()..];
    let suffix = rest.find("__").expect("token should have a closing suffix");
    text[start..start + PREFIX.len() + suffix + 2].to_string()
}

pub(crate) type CapturedAudit = (LLMAuditEvent, Option<&'static str>);

pub(crate) fn audit_for(
    metrics: &Arc<RuntimeMetricsRegistry>,
    request_id: &str,
    endpoint: CodexEndpoint,
) -> (CodexAudit, Receiver<CapturedAudit>) {
    let (sender, receiver) = mpsc::channel();
    let hooks: SharedRuntimeMetricsHooks = metrics.clone();
    let mut audit = CodexAudit::new(request_id.to_string(), endpoint, hooks);
    audit.set_event_sender(sender);
    (audit, receiver)
}

pub(crate) fn prepare_request(
    handler: &LLMProxyHandler,
    audit: &mut CodexAudit,
    request_id: &str,
    endpoint: CodexEndpoint,
    payload: Value,
) -> Result<PreparedCodexRequest, LLMProxyError> {
    handler.prepare_codex(
        request_id,
        endpoint,
        payload,
        DEFAULT_PROFILE,
        UpstreamAuthMode::Passthrough,
        UpstreamAuthMode::Passthrough,
        audit,
    )
}

pub(crate) async fn handle_native_json(
    handler: &LLMProxyHandler,
    metrics: &Arc<RuntimeMetricsRegistry>,
    request_id: &str,
    endpoint: CodexEndpoint,
    payload: Value,
    bearer: &str,
    account: &str,
) -> (Result<LLMProxyResponse, LLMProxyError>, CapturedAudit) {
    let (mut audit, receiver) = audit_for(metrics, request_id, endpoint);
    let prepared = prepare_request(handler, &mut audit, request_id, endpoint, payload)
        .expect("native request should prepare");
    let result = handler
        .handle_codex_json(
            request_id.to_string(),
            endpoint,
            prepared,
            credentials(bearer, account),
            audit,
        )
        .await;
    (result, single_event(receiver))
}

pub(crate) async fn handle_native_stream(
    handler: &LLMProxyHandler,
    metrics: &Arc<RuntimeMetricsRegistry>,
    request_id: &str,
    endpoint: CodexEndpoint,
    payload: Value,
    bearer: &str,
    account: &str,
) -> (Result<LLMProxyResponse, LLMProxyError>, Receiver<CapturedAudit>) {
    let (audit, receiver) = audit_for(metrics, request_id, endpoint);
    let result = handler
        .handle_codex(
            request_id.to_string(),
            endpoint,
            payload,
            DEFAULT_PROFILE,
            UpstreamAuthMode::Passthrough,
            Some(CodexRequestAuth::Passthrough(credentials(bearer, account))),
            HeaderMap::new(),
            audit,
        )
        .await;
    (result, receiver)
}

pub(crate) fn single_event(receiver: Receiver<CapturedAudit>) -> CapturedAudit {
    let events: Vec<_> = receiver.try_iter().collect();
    assert_eq!(events.len(), 1, "expected exactly one terminal audit event");
    events.into_iter().next().expect("terminal audit event")
}

pub(crate) fn assert_single_dispatch(
    provider: &ScriptedProvider,
    path: &str,
    bearer: &str,
    account: &str,
) -> Value {
    let requests = provider.requests();
    assert_eq!(requests.len(), 1, "native request must dispatch exactly once");
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, path);
    let expected_authorization = format!("Bearer {bearer}");
    assert_eq!(request.values("authorization"), vec![expected_authorization.as_str()]);
    assert_eq!(request.values("chatgpt-account-id"), vec![account]);
    assert_eq!(request.values("x-upstream-api-key"), vec![CORPORATE_SECRET]);
    assert!(request.values("x-pokrov-api-key").is_empty());
    request.json_body()
}
