//! End-to-end native Codex JSON and compact response processing tests.

use std::sync::Arc;

use http::StatusCode;
use pokrov_core::{rehydrate::RehydrationMap, types::PolicyAction};
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};
use tracing::{
    span::{Attributes, Id, Record},
    Event, Metadata, Subscriber,
};

struct EnabledSubscriber;

impl Subscriber for EnabledSubscriber {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, _event: &Event<'_>) {}

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

use crate::{
    errors::LLMProxyError,
    redaction::SecretScrubber,
    types::{CodexEndpoint, LLMProxyBody},
};

use super::{
    test_support::{
        allow_engine, assert_single_dispatch, custom_rule, function_call_output, handle_native_json,
        marker_engine, message_output, native_handler, native_response_body, request_payload,
        rule_engine, spawn_responding_provider, spawn_scripted_provider, token_from_payload,
        ResponseScript, CORPORATE_SECRET,
    },
    NativeOutputFailureCause, NativeOutputPolicy,
};

const MARKER: &str = "SECRET-123";
const REQUEST_ID: &str = "req-codex-json";

fn args_from(value: &Value) -> Value {
    serde_json::from_str(value.as_str().expect("arguments must stay a JSON string"))
        .expect("restored arguments must remain valid JSON")
}

#[tokio::test]
async fn codex_json_preserves_native_and_compact_shapes() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = spawn_responding_provider(|request| {
        let token = token_from_payload(&request.json_body());
        let mut body = native_response_body(
            format!("resp_{token}"),
            "response",
            "completed",
            json!([
                {"id": "rs_1", "type": "reasoning",
                 "summary": [{"type": "summary_text", "text": format!("reasoning {token}")}]},
                message_output(&format!("answer {token}")),
                function_call_output(
                    &format!("tool_{token}"),
                    json!({"query": token, "nested": {"value": format!("escaped {token}")}, "count": 2}),
                ),
            ]),
        );
        body["usage"] = json!({"input_tokens": 10, "output_tokens": 20, "total_tokens": 30});
        body["metadata"] = json!({format!("key_{token}"): format!("metadata {token}")});
        ResponseScript::json(body.to_string())
    });
    let handler = native_handler(&provider.base_url, Some(marker_engine(Vec::new())), true, metrics.clone());
    let (result, (event, outcome)) = handle_native_json(&handler, &metrics, REQUEST_ID, CodexEndpoint::Responses, request_payload(&format!("hello {MARKER}")), "oauth-json-token", "account-json-id").await;
    let response = result.expect("native response should succeed");
    assert_eq!(response.status, StatusCode::OK);
    let LLMProxyBody::Json(body) = response.body else {
        panic!("native response must be JSON");
    };
    let dispatched = assert_single_dispatch(&provider, "/responses", "oauth-json-token", "account-json-id");
    let token = token_from_payload(&dispatched);
    assert_eq!(dispatched["input"][0]["content"][0]["text"], format!("hello {token}"));
    assert_eq!(dispatched["model"], "gpt-5.4");
    assert_eq!(body["id"], format!("resp_{token}"));
    assert_eq!(body["object"], "response");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["usage"]["total_tokens"], 30);
    assert_eq!(body["output"][0]["summary"][0]["text"], format!("reasoning {MARKER}"));
    assert_eq!(body["output"][1]["content"][0]["text"], format!("answer {MARKER}"));
    assert_eq!(body["output"][2]["name"], format!("tool_{token}"));
    let arguments = args_from(&body["output"][2]["arguments"]);
    assert_eq!(arguments["query"], MARKER);
    assert_eq!(arguments["nested"]["value"], format!("escaped {MARKER}"));
    assert_eq!(arguments["count"], 2);
    let metadata = body["metadata"].as_object().expect("metadata object");
    assert_eq!(
        metadata.get(&format!("key_{token}")).and_then(Value::as_str),
        Some(format!("metadata {MARKER}").as_str())
    );
    assert!(body.get("choices").is_none());
    assert!(body.get("pokrov").is_none());
    assert!(body.get("request_id").is_none());
    assert_eq!(outcome, Some("complete"));
    assert_eq!(event.endpoint, "/backend-api/codex/responses");
    assert!(!event.stream);
    assert_eq!(event.upstream_status, Some(200));
    assert_eq!(event.final_action, PolicyAction::Replace);
    assert_eq!(event.rule_hits_total, 1);
    assert_eq!(event.rehydrated_tokens_total, 5);
    assert!(!event.blocked);

    let compact_provider = spawn_responding_provider(|request| {
        let token = token_from_payload(&request.json_body());
        let mut body = native_response_body(
            "resp_compact_001",
            "response.compaction",
            "completed",
            json!([
                {"id": "cmp_1", "type": "compaction", "encrypted_content": "opaque-compaction-payload"},
                function_call_output("lookup", json!({"note": token, "escaped": format!("v\"{token}")})),
            ]),
        );
        body["usage"] = json!({"input_tokens": 5, "output_tokens": 6, "total_tokens": 11});
        ResponseScript::json(body.to_string())
    });
    let compact_metrics = Arc::new(RuntimeMetricsRegistry::default());
    let compact_handler = native_handler(&compact_provider.base_url, Some(marker_engine(Vec::new())), true, compact_metrics.clone());
    let (result, (event, outcome)) = handle_native_json(&compact_handler, &compact_metrics, "req-codex-json-compact", CodexEndpoint::Compact, request_payload(&format!("hello {MARKER}")), "compact-oauth", "compact-account").await;
    let response = result.expect("compact response should succeed");
    assert_eq!(response.status, StatusCode::OK);
    let LLMProxyBody::Json(body) = response.body else {
        panic!("compact response must be JSON");
    };
    let dispatched = assert_single_dispatch(&compact_provider, "/responses/compact", "compact-oauth", "compact-account");
    let _token = token_from_payload(&dispatched);
    assert_eq!(body["id"], "resp_compact_001");
    assert_eq!(body["object"], "response.compaction");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["usage"]["total_tokens"], 11);
    assert_eq!(body["output"][0]["type"], "compaction");
    assert_eq!(body["output"][0]["encrypted_content"], "opaque-compaction-payload");
    let arguments = args_from(&body["output"][1]["arguments"]);
    assert_eq!(arguments["note"], MARKER);
    assert_eq!(arguments["escaped"], format!("v\"{MARKER}"));
    assert!(body.get("choices").is_none());
    assert!(body.get("request_id").is_none());
    assert_eq!(outcome, Some("complete"));
    assert_eq!(event.endpoint, "/backend-api/codex/responses/compact");
    assert_eq!(event.upstream_status, Some(200));
    assert_eq!(event.rehydrated_tokens_total, 2);
    assert!(!event.blocked);
}

#[tokio::test]
async fn codex_json_scrubs_before_policy_and_restores_after() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = spawn_responding_provider(|request| {
        let token = token_from_payload(&request.json_body());
        let text = format!("answer {token} credential oauth-json-sentinel-4c1a account-json-sentinel-9e2b {}", CORPORATE_SECRET);
        let mut body = native_response_body(
            "resp_scrub_order",
            "response",
            "completed",
            json!([
                message_output(&text),
                function_call_output(
                    "lookup",
                    json!({
                        "credential": "oauth-json-sentinel-4c1a",
                        "corporate": CORPORATE_SECRET,
                        "account": "account-json-sentinel-9e2b",
                        "marker": token
                    }),
                ),
            ]),
        );
        body["usage"] = json!({"input_tokens": 1, "output_tokens": 1, "total_tokens": 2});
        ResponseScript::json(body.to_string())
    });
    let rules = vec![custom_rule("custom.credential_block", "oauth-json-sentinel-4c1a", PolicyAction::Block, None)];
    let handler = native_handler(&provider.base_url, Some(marker_engine(rules)), true, metrics.clone());
    let (result, (event, outcome)) = handle_native_json(&handler, &metrics, REQUEST_ID, CodexEndpoint::Responses, request_payload(&format!("hello {MARKER}")), "oauth-json-sentinel-4c1a", "account-json-sentinel-9e2b").await;
    let response = result.expect("scrubbed response must not be blocked by policy");
    let LLMProxyBody::Json(body) = response.body else {
        panic!("native response must be JSON");
    };
    let serialized = body.to_string();
    assert!(!serialized.contains("oauth-json-sentinel-4c1a"));
    assert!(!serialized.contains("account-json-sentinel-9e2b"));
    assert!(!serialized.contains(CORPORATE_SECRET));
    assert!(serialized.contains("[REDACTED]"));
    let text = body["output"][0]["content"][0]["text"].as_str().expect("output text");
    assert!(text.contains(&format!("answer {MARKER} credential")));
    assert!(text.contains("[REDACTED]"));
    let arguments = args_from(&body["output"][1]["arguments"]);
    assert_eq!(arguments["credential"], "[REDACTED]");
    assert_eq!(arguments["corporate"], "[REDACTED]");
    assert_eq!(arguments["account"], "[REDACTED]");
    assert_eq!(arguments["marker"], MARKER);
    assert_eq!(outcome, Some("complete"));
    assert_eq!(event.final_action, PolicyAction::Replace);
    assert_eq!(event.rule_hits_total, 1);
    assert_eq!(event.rehydrated_tokens_total, 2);
    assert!(!event.blocked);

    let redact_provider = spawn_responding_provider(|request| {
        let token = token_from_payload(&request.json_body());
        let body = native_response_body("resp_redact_token", "response", "completed", json!([message_output(&format!("answer {token}"))]));
        ResponseScript::json(body.to_string())
    });
    let redact_rules = vec![custom_rule("custom.token_redact", r"__PKV_[0-9a-f]{16}__", PolicyAction::Redact, None)];
    let redact_handler = native_handler(&redact_provider.base_url, Some(marker_engine(redact_rules)), true, metrics.clone());
    let (result, (event, outcome)) = handle_native_json(&redact_handler, &metrics, "req-codex-json-redact", CodexEndpoint::Responses, request_payload(&format!("hello {MARKER}")), "oauth-redact", "account-redact").await;
    let response = result.expect("policy redaction must return sanitized body");
    let LLMProxyBody::Json(body) = response.body else {
        panic!("native response must be JSON");
    };
    assert_eq!(body["output"][0]["content"][0]["text"], "answer [REDACTED]");
    assert!(!body.to_string().contains(MARKER));
    assert_eq!(outcome, Some("complete"));
    assert_eq!(event.final_action, PolicyAction::Redact);
    assert_eq!(event.rule_hits_total, 2);
    assert_eq!(event.rehydrated_tokens_total, 0);
}

#[tokio::test]
async fn codex_json_disabled_output_still_scrubs_and_restores() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = spawn_responding_provider(|request| {
        let token = token_from_payload(&request.json_body());
        let body = native_response_body(
            "resp_disabled_output",
            "response",
            "completed",
            json!([
                message_output(&format!("answer {token} SECRET-999 oauth-disabled-sentinel")),
                function_call_output("lookup", json!({"marker": token, "keep": "SECRET-999"})),
            ]),
        );
        ResponseScript::json(body.to_string())
    });
    let handler = native_handler(&provider.base_url, Some(marker_engine(Vec::new())), false, metrics.clone());
    let (result, (event, outcome)) = handle_native_json(&handler, &metrics, REQUEST_ID, CodexEndpoint::Responses, request_payload(&format!("hello {MARKER}")), "oauth-disabled-sentinel", "account-disabled-sentinel").await;
    let response = result.expect("disabled output policy still returns the scrubbed response");
    let LLMProxyBody::Json(body) = response.body else {
        panic!("native response must be JSON");
    };
    let serialized = body.to_string();
    assert!(!serialized.contains("oauth-disabled-sentinel"));
    assert!(serialized.contains("[REDACTED]"));
    assert!(serialized.contains(&format!("answer {MARKER} SECRET-999")));
    let arguments = args_from(&body["output"][1]["arguments"]);
    assert_eq!(arguments["marker"], MARKER);
    assert_eq!(arguments["keep"], "SECRET-999");
    assert_eq!(outcome, Some("complete"));
    assert_eq!(event.final_action, PolicyAction::Replace);
    assert_eq!(event.rule_hits_total, 1);
    assert_eq!(event.rehydrated_tokens_total, 2);
}

#[tokio::test]
async fn codex_json_blocks_unsafe_repeated_fields() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = spawn_responding_provider(|_request| {
        let body = native_response_body(
            "resp_repeated_block",
            "response",
            "completed",
            json!([
                {"id": "rs_1", "type": "reasoning",
                 "summary": [{"type": "summary_text", "text": "reasoning BLOCK-ME"}]},
                message_output("answer BLOCK-ME"),
                function_call_output("lookup", json!({"query": "BLOCK-ME", "nested": "BLOCK-ME"})),
            ]),
        );
        ResponseScript::json(body.to_string())
    });
    let rules = vec![custom_rule("custom.block", "BLOCK-ME", PolicyAction::Block, None)];
    let handler = native_handler(&provider.base_url, Some(marker_engine(rules)), true, metrics.clone());
    let (result, (event, outcome)) = handle_native_json(&handler, &metrics, REQUEST_ID, CodexEndpoint::Responses, request_payload("hello"), "oauth-block", "account-block").await;
    let Err(error) = result else {
        panic!("policy must block repeated output content");
    };
    assert!(matches!(error, LLMProxyError::PolicyBlocked { .. }));
    assert_eq!(error.code().as_str(), "policy_blocked");
    assert_eq!(error.status_code(), StatusCode::FORBIDDEN);
    assert_eq!(outcome, Some("policy_blocked"));
    assert!(event.blocked);
    assert_eq!(event.final_action, PolicyAction::Block);
    assert_eq!(event.block_reason, Some("output_policy_blocked"));
    assert!(event.rule_hits_total >= 4, "all repeated fields must be scanned");
    assert_eq!(event.upstream_status, Some(200));
}

#[tokio::test]
async fn codex_json_preserves_upstream_account_failures() {
    let _guard = tracing::subscriber::set_default(EnabledSubscriber);
    for (status, reason) in [(401u16, "Unauthorized"), (403, "Forbidden"), (429, "Too Many Requests")] {
        let body_sentinel = "provider-account-body-sentinel-8b1c";
        let header_sentinel = "provider-account-header-sentinel-2f90";
        let provider = spawn_scripted_provider(vec![ResponseScript::status(
            status,
            reason,
            format!(r#"{{"error":{{"message":"{body_sentinel}"}}}}"#),
        )
        .with_header("x-provider-detail", header_sentinel)]);
        let metrics = Arc::new(RuntimeMetricsRegistry::default());
        let handler = native_handler(&provider.base_url, Some(allow_engine()), true, metrics.clone());
        let (result, (event, outcome)) = handle_native_json(&handler, &metrics, REQUEST_ID, CodexEndpoint::Responses, request_payload("hello"), "oauth-failure", "account-failure").await;
        let Err(error) = result else {
            panic!("upstream status must fail the request");
        };
        assert_eq!(error.code().as_str(), "upstream_error", "status {status}");
        assert_eq!(error.upstream_status(), Some(status), "status {status}");
        assert_eq!(error.provider_id(), Some("corporate"));
        assert!(!format!("{error}").contains(body_sentinel));
        assert!(!error.message().contains(body_sentinel));
        assert!(!error.message().contains(header_sentinel));
        assert_single_dispatch(&provider, "/responses", "oauth-failure", "account-failure");
        assert_eq!(provider.request_count(), 1);
        assert_eq!(outcome, Some("upstream_rejected"));
        assert_eq!(event.upstream_status, Some(status));
        assert!(!event.blocked);
        assert_eq!(event.final_action, PolicyAction::Allow);
        assert_eq!(event.rule_hits_total, 0);
    }
}

#[tokio::test]
async fn codex_json_preserves_provider_failed_and_incomplete_metadata() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let incomplete = spawn_scripted_provider(vec![ResponseScript::json(
        json!({
            "id": "resp_incomplete", "object": "response", "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"},
            "output": [message_output("partial")]
        })
        .to_string(),
    )]);
    let handler = native_handler(&incomplete.base_url, Some(allow_engine()), true, metrics.clone());
    let (result, (event, outcome)) = handle_native_json(&handler, &metrics, "req-codex-incomplete", CodexEndpoint::Responses, request_payload("hello"), "oauth-incomplete", "account-incomplete").await;
    let response = result.expect("incomplete native response must remain a native body");
    assert_eq!(response.status, StatusCode::OK);
    let LLMProxyBody::Json(body) = response.body else {
        panic!("incomplete response must be JSON");
    };
    assert_eq!(body["status"], "incomplete");
    assert_eq!(body["incomplete_details"]["reason"], "max_output_tokens");
    assert_eq!(body["output"][0]["content"][0]["text"], "partial");
    assert_eq!(outcome, Some("provider_incomplete"));
    assert!(!event.blocked);
    assert_eq!(event.upstream_status, Some(200));

    let diagnostic = "provider-diagnostic-sentinel-d93e";
    let failed = spawn_scripted_provider(vec![ResponseScript::json(
        json!({
            "id": "resp_failed", "object": "response", "status": "failed",
            "error": {
                "code": "server_error", "message": diagnostic,
                "detail": diagnostic, "param": ["provider-param-sentinel-51a0"],
                "extra": 7
            },
            "output": []
        })
        .to_string(),
    )]);
    let handler = native_handler(&failed.base_url, Some(allow_engine()), true, metrics.clone());
    let (result, (event, outcome)) = handle_native_json(&handler, &metrics, "req-codex-failed", CodexEndpoint::Responses, request_payload("hello"), "oauth-failed", "account-failed").await;
    let response = result.expect("failed native response must remain a native body");
    let LLMProxyBody::Json(body) = response.body else {
        panic!("failed response must be JSON");
    };
    assert_eq!(body["status"], "failed");
    assert_eq!(body["error"]["code"], "server_error");
    assert_ne!(body["error"]["message"], diagnostic);
    assert_eq!(
        body["error"].as_object().expect("rebuilt error object").len(),
        2,
        "arbitrary error members must be dropped"
    );
    assert!(!body.to_string().contains(diagnostic));
    assert!(!body.to_string().contains("provider-param-sentinel-51a0"));
    assert_eq!(outcome, Some("provider_failed"));
    assert!(!event.blocked);
    assert_eq!(event.upstream_status, Some(200));
}

#[tokio::test]
async fn codex_json_maps_malformed_and_invalid_upstream_content() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    for (body, expected_message) in [
        ("{not-json".to_string(), "upstream returned invalid JSON"),
        (
            json!({"choices": [{"message": "chat-shape-sentinel"}]}).to_string(),
            "upstream response is not a native response envelope",
        ),
        (
            json!({
                "id": "resp_bad_args", "object": "response", "status": "completed",
                "output": [{"id": "fc_1", "type": "function_call", "call_id": "call_1",
                            "name": "lookup", "arguments": "{"}]
            })
            .to_string(),
            "upstream returned malformed native function arguments",
        ),
    ] {
        let provider = spawn_scripted_provider(vec![ResponseScript::json(body)]);
        let handler = native_handler(&provider.base_url, Some(allow_engine()), true, metrics.clone());
        let (result, (event, outcome)) = handle_native_json(&handler, &metrics, REQUEST_ID, CodexEndpoint::Responses, request_payload("hello"), "oauth-malformed", "account-malformed").await;
        let Err(error) = result else {
            panic!("malformed provider content must fail");
        };
        assert_eq!(error.code().as_str(), "upstream_error");
        let display = format!("{error}");
        assert!(display.contains(expected_message), "unexpected error: {display}");
        assert!(!display.contains("chat-shape-sentinel"));
        assert_single_dispatch(&provider, "/responses", "oauth-malformed", "account-malformed");
        assert_eq!(outcome, Some("provider_failed"));
        assert!(!event.blocked);
        assert_eq!(event.upstream_status, Some(200));
    }
}

#[tokio::test]
async fn codex_json_rejects_structural_conflicts_and_distinguishes_budget_exhaustion() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let credential_provider = spawn_scripted_provider(vec![ResponseScript::json(
        json!({"id": "resp-oauth-struct-sentinel", "object": "response", "status": "completed", "output": []}).to_string(),
    )]);
    let handler = native_handler(&credential_provider.base_url, Some(allow_engine()), true, metrics.clone());
    let (result, (event, outcome)) = handle_native_json(&handler, &metrics, REQUEST_ID, CodexEndpoint::Responses, request_payload("hello"), "resp-oauth-struct-sentinel", "account-struct").await;
    let Err(error) = result else {
        panic!("credential scrub may not corrupt a protocol field");
    };
    assert_eq!(error.code().as_str(), "upstream_error");
    assert!(!format!("{error}").contains("resp-oauth-struct-sentinel"));
    assert_eq!(outcome, Some("provider_failed"));
    assert!(!event.blocked);

    let policy_provider = spawn_scripted_provider(vec![ResponseScript::json(
        json!({"id": "resp-policy-conflict", "object": "response", "status": "completed", "output": []}).to_string(),
    )]);
    let rules = vec![custom_rule("custom.id_redact", "resp-policy-conflict", PolicyAction::Redact, None)];
    let handler = native_handler(&policy_provider.base_url, Some(rule_engine(rules, None)), true, metrics.clone());
    let (result, (event, outcome)) = handle_native_json(&handler, &metrics, "req-codex-struct-policy", CodexEndpoint::Responses, request_payload("hello"), "oauth-struct-policy", "account-struct-policy").await;
    let Err(error) = result else {
        panic!("policy may not corrupt a protocol field");
    };
    assert!(matches!(error, LLMProxyError::PolicyBlocked { .. }));
    assert_eq!(outcome, Some("policy_blocked"));
    assert!(event.blocked);
    assert_eq!(event.rule_hits_total, 1);

    let budget_policy = NativeOutputPolicy {
        evaluator: Arc::new(rule_engine(vec![custom_rule("custom.budget", "Q+", PolicyAction::Redact, None)], None)),
        request_id: REQUEST_ID.to_string(),
        profile_id: "strict".to_string(),
        enabled: true,
        scrubber: SecretScrubber::default(),
        rehydration: RehydrationMap::new(),
    };
    let Err(failure) = budget_policy.process_value(json!({"content": "Q".repeat(300)}), Some(100)) else {
        panic!("oversized output must exhaust the budget");
    };
    assert_eq!(failure.cause, NativeOutputFailureCause::OutputBudgetExceeded);
    let approved = budget_policy
        .process_value(json!({"content": "QQ"}), Some(100))
        .expect("small output fits the budget");
    assert_eq!(approved.value["content"], "[REDACTED]");
    let block_policy = NativeOutputPolicy {
        evaluator: Arc::new(rule_engine(vec![custom_rule("custom.block", "Q", PolicyAction::Block, None)], None)),
        request_id: REQUEST_ID.to_string(),
        profile_id: "strict".to_string(),
        enabled: true,
        scrubber: SecretScrubber::default(),
        rehydration: RehydrationMap::new(),
    };
    let Err(failure) = block_policy.process_value(json!({"content": "Q"}), Some(0)) else {
        panic!("policy block must win over budget exhaustion");
    };
    assert_eq!(failure.cause, NativeOutputFailureCause::PolicyBlocked);
    assert_eq!(failure.final_action, PolicyAction::Block);
    assert_eq!(failure.rule_hits_total, 1);
}

#[cfg(feature = "llm_payload_trace")]
#[tokio::test]
async fn codex_json_never_emits_native_payload_trace() {
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::trace::LlmPayloadTraceSink;
    use super::test_support::native_handler_with_trace;

    let provider = spawn_scripted_provider(vec![ResponseScript::json(
        native_response_body("resp_trace_control", "response", "completed", json!([message_output("answer")])).to_string(),
    )]);
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_nanos();
    let trace_path = std::env::temp_dir().join(format!(
        "pokrov-codex-json-trace-{}-{stamp}.ndjson",
        std::process::id()
    ));
    let sink = LlmPayloadTraceSink::new(trace_path.to_str().expect("trace path should be UTF-8"))
        .expect("trace sink should open");
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let handler = native_handler_with_trace(&provider.base_url, Some(allow_engine()), true, metrics.clone(), sink);
    let (result, (_, outcome)) = handle_native_json(&handler, &metrics, "req-native-json-trace", CodexEndpoint::Responses, request_payload("native-request-trace-sentinel"), "oauth-trace-sentinel", "account-trace-sentinel").await;
    assert!(result.is_ok());
    assert_eq!(outcome, Some("complete"));
    let trace = std::fs::read_to_string(&trace_path).expect("trace file should be readable");
    let _ = std::fs::remove_file(&trace_path);
    assert!(trace.trim().is_empty(), "native exchange reached the trace sink: {trace}");
    assert!(!trace.contains("req-native-json-trace"));
    assert!(!trace.contains("native-request-trace-sentinel"));
}
