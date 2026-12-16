//! Native Codex envelope validation, enforcement and structural protection tests.

use std::{
    collections::BTreeMap,
    sync::{mpsc, mpsc::Receiver, Arc},
};

use pokrov_config::{
    model::{
        GuardCarrier, GuardIdList, GuardPrecedence, LlmConfig, PromptGuardConfig,
        PromptGuardDefinition, ResponseMetadataMode,
    },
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
    handler::{
        codex::{CodexAudit, PreparedCodexRequest},
        streaming::passthrough::StreamEnd,
        LLMProxyHandler,
    },
    routing::ProviderRouteTable,
    types::CodexEndpoint,
};

const REQUEST_ID: &str = "req-codex-input";
const GUARD_ERROR: &str = "native Codex passthrough does not support active prompt guards";

fn base_config_with_mode(mode: Option<UpstreamAuthMode>) -> LlmConfig {
    let value = json!({
        "providers": [{
            "id": "corporate", "base_url": "https://codex-gateway.corp.example/v1",
            "upstream_path": "/responses", "codex_passthrough": true,
            "auth": {"api_key": "",
                "headers": {"X-Upstream-Api-Key": "env:UPSTREAM_API_KEY"}},
            "timeout_ms": 30000, "retry_budget": 0, "enabled": true
        }],
        "routes": [{
            "model": "gpt-5.4", "provider_id": "corporate",
            "aliases": ["codex/gpt-5.4"], "output_sanitization": true, "enabled": true
        }],
        "defaults": {
            "profile_id": "strict", "output_sanitization": true,
            "stream_sanitization_max_buffer_bytes": 1048576
        }
    });
    let mut config: LlmConfig =
        serde_json::from_value(value).expect("test config should deserialize");
    config.providers[0].upstream_auth_mode = mode;
    config
}

fn base_config() -> LlmConfig {
    base_config_with_mode(Some(UpstreamAuthMode::Passthrough))
}

fn routes_for(config: &LlmConfig) -> ProviderRouteTable {
    let headers = BTreeMap::from([(
        "corporate".to_string(),
        BTreeMap::from([("X-Upstream-Api-Key".to_string(), "corporate-secret".to_string())]),
    )]);
    ProviderRouteTable::from_config(config, &BTreeMap::new(), &headers)
        .expect("route table should build")
}

fn handler_with(
    config: LlmConfig,
    engine: Option<SanitizationEngine>,
    metrics: Arc<RuntimeMetricsRegistry>,
) -> LLMProxyHandler {
    LLMProxyHandler::new(
        engine.map(Arc::new),
        metrics,
        routes_for(&config),
        ResponseMetadataMode::Enabled,
        #[cfg(feature = "llm_payload_trace")]
        None,
    )
    .expect("handler should build")
}

fn profile_with_rules(rules: Vec<CustomRule>, max_hits: u32) -> PolicyProfile {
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
        max_hits_per_request: max_hits,
        custom_rules_enabled: true,
        disabled_builtin_rules: Vec::new(),
        custom_rules: rules,
        ner_enabled: false,
        dictionary_rules: Vec::new(),
    }
}

fn custom_rule(pattern: &str, action: PolicyAction) -> CustomRule {
    CustomRule {
        rule_id: "custom.codex_input_test".to_string(),
        category: DetectionCategory::Custom,
        pattern: pattern.to_string(),
        action,
        priority: 100,
        replacement_template: (action == PolicyAction::Replace)
            .then(|| "[PKV_TOKEN]".to_string()),
        enabled: true,
        deterministic: None,
    }
}

fn engine_with_profile(profile: PolicyProfile, rehydration_key: Option<&str>) -> SanitizationEngine {
    let profile_id = profile.profile_id.clone();
    SanitizationEngine::new(EvaluatorConfig {
        default_profile: profile_id.clone(),
        rehydration_key: rehydration_key.map(str::to_string),
        profiles: BTreeMap::from([(profile_id, profile)]),
    })
    .expect("engine should build")
}

fn allow_engine() -> SanitizationEngine {
    engine_with_profile(profile_with_rules(Vec::new(), 4096), None)
}

fn rule_engine(pattern: &str, action: PolicyAction, rehydration_key: Option<&str>) -> SanitizationEngine {
    engine_with_profile(profile_with_rules(vec![custom_rule(pattern, action)], 4096), rehydration_key)
}

fn secret_block_engine() -> SanitizationEngine {
    let mut profile = profile_with_rules(Vec::new(), 1);
    profile.category_actions = CategoryActions {
        secrets: PolicyAction::Block,
        pii: PolicyAction::Redact,
        corporate_markers: PolicyAction::Mask,
        custom: PolicyAction::Redact,
    };
    engine_with_profile(profile, None)
}

fn audit_for(metrics: &Arc<RuntimeMetricsRegistry>, endpoint: CodexEndpoint)
    -> (CodexAudit, Receiver<(LLMAuditEvent, Option<&'static str>)>) {
    let (sender, receiver) = mpsc::channel();
    let hooks: SharedRuntimeMetricsHooks = metrics.clone();
    let mut audit = CodexAudit::new(REQUEST_ID.to_string(), endpoint, hooks);
    audit.set_event_sender(sender);
    (audit, receiver)
}

fn prepare(handler: &LLMProxyHandler, metrics: &Arc<RuntimeMetricsRegistry>, endpoint: CodexEndpoint,
    payload: Value) -> (Result<PreparedCodexRequest, LLMProxyError>, Vec<(LLMAuditEvent, Option<&'static str>)>) {
    let (mut audit, receiver) = audit_for(metrics, endpoint);
    let result = handler.prepare_codex(
        REQUEST_ID,
        endpoint,
        payload,
        "strict",
        UpstreamAuthMode::Passthrough, UpstreamAuthMode::Passthrough,
        &mut audit,
    );
    match &result {
        Ok(_) => audit.finish(StreamEnd::Complete),
        Err(error) => audit.reject(error.code().as_str()),
    }
    drop(audit);
    (result, receiver.try_iter().collect())
}

fn expect_input_blocked(result: Result<PreparedCodexRequest, LLMProxyError>,
    events: &[(LLMAuditEvent, Option<&'static str>)]) -> (LLMProxyError, LLMAuditEvent) {
    let error = result.err().expect("request should be blocked");
    assert!(matches!(error, LLMProxyError::PolicyBlocked { .. }), "unexpected error {error:?}");
    assert_eq!(error.code().as_str(), "policy_blocked");
    let (event, outcome) = events.first().expect("terminal audit event");
    assert_eq!(*outcome, Some("input_blocked"));
    assert!(event.blocked);
    assert_eq!(event.final_action, PolicyAction::Block);
    (error, event.clone())
}

fn native_message_input(text: &str) -> Value {
    json!([{
        "type": "message", "role": "user",
        "content": [{"type": "input_text", "text": text}]
    }])
}
fn minimal_payload() -> Value {
    json!({
        "model": "gpt-5.4", "stream": false,
        "instructions": "follow the operator instructions",
        "input": native_message_input("hello")
    })
}

#[test]
fn codex_input_preserves_native_envelope() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let handler = handler_with(base_config(), Some(allow_engine()), metrics.clone());
    let arguments = json!({"query": "café", "limit": 3, "exact": true});
    let item_payload = json!({
        "model": "codex/gpt-5.4", "stream": false,
        "instructions": "Follow the operator instructions.",
        "input": [
            {"type": "message", "role": "user",
             "content": [{"type": "input_text", "text": "hello"}]},
            {"type": "message", "role": "assistant", "content": "previous answer"},
            {"type": "function_call", "id": "fc_1", "call_id": "call_1",
             "name": "lookup", "arguments": arguments.to_string()},
            {"type": "function_call_output", "call_id": "call_1",
             "output": "{\"result\":\"ok\"}"},
            {"type": "item_reference", "id": "item_1"}
        ],
        "tools": [
            {"type": "function", "name": "lookup", "description": "Lookup tool",
             "strict": false,
             "parameters": {"type": "object",
                "properties": {"query": {"type": "string", "description": "Search query"}},
                "required": ["query"]}},
            {"type": "custom", "name": "apply_patch", "description": "Patch tool",
             "format": {"type": "grammar", "definition": "start: patch"}}
        ],
        "tool_choice": {"type": "function", "name": "lookup"},
        "reasoning": {"effort": "medium", "summary": "auto"},
        "include": ["reasoning.encrypted_content"],
        "metadata": {"profile": "minimal", "trace_id": "trace-1"},
        "previous_response_id": "resp_prev_1",
        "parallel_tool_calls": true, "store": false
    });
    let (result, _) = prepare(&handler, &metrics, CodexEndpoint::Responses, item_payload.clone());
    let prepared = result.expect("native envelope should prepare");
    assert_eq!(prepared.payload["model"], "gpt-5.4");
    assert_eq!(prepared.route.canonical_model, "gpt-5.4");
    assert_eq!(prepared.profile_id, "strict");
    assert!(!prepared.stream);
    assert!(prepared.payload.get("messages").is_none());
    assert_eq!(
        prepared.payload.as_object().expect("object").len(),
        item_payload.as_object().expect("object").len()
    );
    for field in ["instructions", "tools", "tool_choice", "reasoning", "include",
        "metadata", "previous_response_id", "parallel_tool_calls", "store"] {
        assert_eq!(prepared.payload[field], item_payload[field], "field {field}");
    }
    for index in [0usize, 1, 3, 4] {
        assert_eq!(prepared.payload["input"][index], item_payload["input"][index]);
    }
    let reparsed: Value = serde_json::from_str(
        prepared.payload["input"][2]["arguments"].as_str().expect("arguments string"),
    ).expect("arguments JSON");
    assert_eq!(reparsed, arguments);
    assert!(prepared.rehydration.is_empty());

    let string_payload = json!({
        "model": "gpt-5.4", "stream": false, "instructions": null,
        "input": "plain native string input"
    });
    let (result, _) = prepare(&handler, &metrics, CodexEndpoint::Responses, string_payload);
    let prepared = result.expect("string input envelope should prepare");
    assert_eq!(prepared.payload["model"], "gpt-5.4");
    assert_eq!(prepared.payload["input"], "plain native string input");
    assert_eq!(prepared.payload["instructions"], Value::Null);
    assert!(prepared.payload.get("messages").is_none());
    assert_eq!(prepared.payload.as_object().expect("object").len(), 4);
}

#[test]
fn codex_input_enforces_nested_argument_strings() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let engine = rule_engine("TOP_SECRET_MARKER", PolicyAction::Replace,
        Some("codex-input-test-rehydration-key"));
    let handler = handler_with(base_config(), Some(engine), metrics.clone());
    let arguments = json!({
        "quoted": "say: \"TOP_SECRET_MARKER\"",
        "unicode": "café — 安全",
        "array": ["TOP_SECRET_MARKER", 7, true, null,
            {"nested": "TOP_SECRET_MARKER", "flag": false}],
        "numbers": [1, 2.5, -3],
        "nested": {"deep": {"label": "TOP_SECRET_MARKER", "keep": 99}},
        "TOP_SECRET_MARKER_key": "safe", "role": "user"
    });
    let payload = json!({
        "model": "gpt-5.4",
        "input": [
            {"type": "message", "role": "user", "content": "hello"},
            {"type": "function_call", "call_id": "call_args", "name": "lookup",
             "arguments": arguments.to_string()}
        ],
        "tools": [{
            "type": "function", "name": "lookup",
            "description": "example TOP_SECRET_MARKER in schema text",
            "parameters": {"type": "object", "properties": {
                "query": {"type": "string",
                    "example": "{\"type\":\"function_call\",\"arguments\":\"TOP_SECRET_MARKER\"}"}}}
        }]
    });
    let (result, _) = prepare(&handler, &metrics, CodexEndpoint::Responses, payload);
    let prepared = result.expect("nested arguments should prepare");
    let encoded = prepared.payload["input"][1]["arguments"].as_str()
        .expect("arguments should be serialized back to a string");
    let decoded: Value = serde_json::from_str(encoded).expect("serialized arguments must be valid JSON");
    let object = decoded.as_object().expect("decoded arguments object");
    assert_eq!(object.len(), arguments.as_object().expect("object").len());
    for key in arguments.as_object().expect("object").keys() {
        assert!(object.contains_key(key), "key {key} must be preserved");
    }
    let token = |value: &Value| -> bool {
        value.as_str().is_some_and(|text| text.contains("__PKV_") && !text.contains("TOP_SECRET_MARKER"))
    };
    assert!(token(&decoded["quoted"]));
    assert!(token(&decoded["array"][0]));
    assert!(token(&decoded["array"][4]["nested"]));
    assert!(token(&decoded["nested"]["deep"]["label"]));
    assert_eq!(decoded["unicode"], "café — 安全");
    assert_eq!(decoded["numbers"], json!([1, 2.5, -3]));
    assert_eq!(decoded["array"][1], 7);
    assert_eq!(decoded["array"][2], true);
    assert_eq!(decoded["array"][3], Value::Null);
    assert_eq!(decoded["array"][4]["flag"], false);
    assert_eq!(decoded["nested"]["deep"]["keep"], 99);
    assert_eq!(decoded["TOP_SECRET_MARKER_key"], "safe");
    assert_eq!(decoded["role"], "user");
    assert!(encoded.contains("\\\""));
    let description = prepared.payload["tools"][0]["description"].as_str().expect("string");
    let example = prepared.payload["tools"][0]["parameters"]["properties"]["query"]["example"].as_str().expect("schema example stays a string");
    assert!(description.contains("__PKV_") && example.contains("__PKV_"));
    assert!(example.starts_with("{\"type\":\"function_call\""));
    assert_eq!(prepared.rehydration.spans_total(), 6);
    assert!(!prepared.rehydration.is_empty());
}

#[test]
fn codex_input_rejects_invalid_envelopes() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let handler = handler_with(base_config(), Some(allow_engine()), metrics.clone());
    let cases = vec![
        ("root array", CodexEndpoint::Responses, json!(["not", "an", "object"])),
        ("missing model", CodexEndpoint::Responses, json!({"input": "hello"})),
        ("blank model", CodexEndpoint::Responses, json!({"model": "   ", "input": "hello"})),
        ("non-string model", CodexEndpoint::Responses, json!({"model": 42, "input": "hello"})),
        ("missing input", CodexEndpoint::Responses, json!({"model": "gpt-5.4"})),
        ("object input", CodexEndpoint::Responses,
            json!({"model": "gpt-5.4", "input": {"role": "user", "content": "hi"}})),
        ("numeric input", CodexEndpoint::Responses, json!({"model": "gpt-5.4", "input": 42})),
        ("empty input array", CodexEndpoint::Responses, json!({"model": "gpt-5.4", "input": []})),
        ("ambiguous input item", CodexEndpoint::Responses,
            json!({"model": "gpt-5.4", "input": [{"foo": 1}]})),
        ("message missing content", CodexEndpoint::Responses,
            json!({"model": "gpt-5.4", "input": [{"role": "user"}]})),
        ("message bad content", CodexEndpoint::Responses,
            json!({"model": "gpt-5.4", "input": [{"role": "user", "content": 42}]})),
        ("non-boolean stream", CodexEndpoint::Responses,
            json!({"model": "gpt-5.4", "input": "hi", "stream": "true"})),
        ("non-string instructions", CodexEndpoint::Responses,
            json!({"model": "gpt-5.4", "input": "hi", "instructions": 42})),
        ("malformed arguments", CodexEndpoint::Responses, json!({
            "model": "gpt-5.4",
            "input": [{"type": "function_call", "call_id": "call_1", "name": "lookup",
                "arguments": "{broken EXCERPT_SENTINEL"}]
        })),
        ("non-string arguments", CodexEndpoint::Responses, json!({
            "model": "gpt-5.4",
            "input": [{"type": "function_call", "call_id": "call_1", "name": "lookup",
                "arguments": {"already": "decoded"}}]
        })),
        ("compact streaming", CodexEndpoint::Compact,
            json!({"model": "gpt-5.4", "input": "hi", "stream": true})),
    ];
    for (name, endpoint, payload) in cases {
        let (result, _) = prepare(&handler, &metrics, endpoint, payload);
        let error = result.err().unwrap_or_else(|| panic!("{name} should be rejected"));
        assert!(matches!(error, LLMProxyError::InvalidRequest { .. }),
            "{name}: unexpected error {error:?}");
        if name == "malformed arguments" {
            assert!(!error.message().contains("EXCERPT_SENTINEL"));
        }
    }
    let compact = json!({"model": "gpt-5.4", "input": "hello", "stream": false});
    let (result, _) = prepare(&handler, &metrics, CodexEndpoint::Compact, compact);
    assert!(!result.expect("non-streaming compact request should prepare").stream);
    let compact_without_stream = json!({"model": "gpt-5.4", "input": "hello"});
    let (result, _) = prepare(&handler, &metrics, CodexEndpoint::Compact, compact_without_stream);
    assert!(!result.expect("compact without stream should prepare").stream);
    let (result, _) = prepare(&handler, &metrics, CodexEndpoint::Responses, minimal_payload());
    assert!(result.is_ok(), "baseline native envelope should remain valid");
}
fn structural_payload() -> Value {
    json!({
        "model": "gpt-5.4",
        "input": [
            {"type": "message", "role": "user",
             "content": [{"type": "input_text", "text": "hello"}]},
            {"type": "function_call", "call_id": "call-keep-123", "name": "shell_keep",
             "arguments": "{\"q\":\"safe\"}"}
        ],
        "tools": [{"type": "function", "name": "shell_keep", "description": "tool"}],
        "tool_choice": "auto"
    })
}

#[test]
fn codex_input_blocks_structural_mutation() {
    let cases = [
        ("model", "gpt-5.4"), ("call_id", "call-keep-123"), ("tool name", "shell_keep"),
        ("item type", "function_call"), ("role", "user"),
    ];
    for (name, pattern) in cases {
        let metrics = Arc::new(RuntimeMetricsRegistry::default());
        let engine = rule_engine(pattern, PolicyAction::Redact, None);
        let handler = handler_with(base_config(), Some(engine), metrics.clone());
        let (result, events) = prepare(&handler, &metrics, CodexEndpoint::Responses, structural_payload());
        let (error, event) = expect_input_blocked(result, &events);
        assert_eq!(error.code().as_str(), "policy_blocked", "{name}");
        assert_eq!(event.block_reason, Some("input_policy_blocked"), "{name}");
        let snapshot = metrics.snapshot();
        assert_eq!((snapshot.llm_blocked_requests_total, snapshot.blocked_evaluations_total), (1, 1), "{name}");
    }

    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let engine = rule_engine("free_", PolicyAction::Redact, None);
    let handler = handler_with(base_config(), Some(engine), metrics.clone());
    let mut payload = structural_payload();
    payload["input"][1]["arguments"] = Value::String(json!({
        "role": "free_role", "type": "free_type",
        "call_id": "free_call", "name": "free_name"
    }).to_string());
    let (result, _) = prepare(&handler, &metrics, CodexEndpoint::Responses, payload);
    let prepared = result.expect("free-form argument members are not protocol fields");
    let decoded: Value = serde_json::from_str(
        prepared.payload["input"][1]["arguments"].as_str().expect("arguments string"),
    ).expect("arguments JSON");
    for key in ["role", "type", "call_id", "name"] {
        assert!(!decoded[key].as_str().expect("string").contains("free_"), "{key} should be sanitized");
    }
    assert_eq!(prepared.payload["input"][0]["role"], "user");
    assert_eq!(prepared.payload["input"][1]["call_id"], "call-keep-123");
    assert_eq!(prepared.payload["input"][1]["name"], "shell_keep");
    assert_eq!(prepared.payload["tools"][0]["name"], "shell_keep");
}

fn guard_config(
    provider_guards: Option<&[&str]>,
    route_guards: Option<&[&str]>,
    carrier: Option<GuardCarrier>,
    with_definition: bool,
) -> LlmConfig {
    let mut config = base_config();
    if with_definition {
        config.prompt_guards = Some(PromptGuardConfig {
            definitions: vec![PromptGuardDefinition {
                id: "codex_guard".to_string(),
                precedence: GuardPrecedence::OperatorFirst,
                text: "guard body".to_string(),
            }],
        });
    }
    config.providers[0].guards = provider_guards
        .map(|ids| GuardIdList(ids.iter().map(|id| (*id).to_string()).collect()));
    config.providers[0].guard_carrier = carrier;
    config.routes[0].guards = route_guards
        .map(|ids| GuardIdList(ids.iter().map(|id| (*id).to_string()).collect()));
    config
}

#[test]
fn codex_input_rejects_active_chat_guards() {
    for (name, config) in [
        ("inherited active guards", guard_config(Some(&["codex_guard"]), None, None, true)),
        ("carrier none with active plan",
            guard_config(Some(&["codex_guard"]), None, Some(GuardCarrier::None), true)),
    ] {
        let metrics = Arc::new(RuntimeMetricsRegistry::default());
        let engine = rule_engine("BLOCK_MARKER", PolicyAction::Block, None);
        let handler = handler_with(config, Some(engine), metrics.clone());
        let mut payload = minimal_payload();
        payload["input"] = json!([{"type": "message", "role": "user", "content": "BLOCK_MARKER"}]);
        let (result, _) = prepare(&handler, &metrics, CodexEndpoint::Responses, payload);
        let error = result.err().unwrap_or_else(|| panic!("{name} should be rejected"));
        assert_eq!(error.message(), GUARD_ERROR, "{name}: unexpected message for {error:?}");
        assert_eq!(error.code().as_str(), "invalid_request");
        assert_eq!(metrics.snapshot().blocked_evaluations_total, 0);
    }
    for (name, config) in [
        ("route guards empty override",
            guard_config(Some(&["codex_guard"]), Some(&[]), None, true)),
        ("definitions without activation",
            guard_config(None, None, Some(GuardCarrier::System), true)),
    ] {
        let metrics = Arc::new(RuntimeMetricsRegistry::default());
        let handler = handler_with(config, Some(allow_engine()), metrics.clone());
        let (result, _) = prepare(&handler, &metrics, CodexEndpoint::Responses, minimal_payload());
        let prepared = result.unwrap_or_else(|error| panic!("{name} should prepare: {error:?}"));
        assert!(prepared.route.guard_plan.is_none(), "{name}");
    }
}

#[test]
fn codex_input_requires_complete_enforcement() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let mut config = base_config();
    config.routes[0].output_sanitization = Some(false);
    let handler = handler_with(config, None, metrics.clone());
    let (result, events) = prepare(&handler, &metrics, CodexEndpoint::Responses, minimal_payload());
    let (_error, event) = expect_input_blocked(result, &events);
    assert_eq!(event.rule_hits_total, 0);
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.blocked_evaluations_total, 1);
    assert_eq!(snapshot.llm_blocked_requests_total, 1);

    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let mut config = base_config();
    config.routes[0].output_sanitization = Some(false);
    let engine = rule_engine("BLOCK_MARKER", PolicyAction::Block, None);
    let handler = handler_with(config, Some(engine), metrics.clone());
    let mut payload = minimal_payload();
    payload["input"] = json!([{"type": "message", "role": "user", "content": "BLOCK_MARKER"}]);
    let (result, events) = prepare(&handler, &metrics, CodexEndpoint::Responses, payload);
    let (_error, event) = expect_input_blocked(result, &events);
    assert!(event.rule_hits_total >= 1);
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.blocked_evaluations_total, 1);
    assert_eq!(snapshot.llm_blocked_requests_total, 1);

    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let handler = handler_with(base_config(), Some(secret_block_engine()), metrics.clone());
    let payload = json!({
        "model": "gpt-5.4", "stream": false,
        "instructions": "sk-instruction123 alice@example.com", "input": "hello"
    });
    let (result, events) = prepare(&handler, &metrics, CodexEndpoint::Responses, payload);
    expect_input_blocked(result, &events);
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.blocked_evaluations_total, 1);
    assert_eq!(snapshot.llm_blocked_requests_total, 1);
}

