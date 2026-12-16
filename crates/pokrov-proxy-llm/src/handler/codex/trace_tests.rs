//! Feature-gated proof that native Codex payloads never reach the payload
//! trace sink for JSON, stream, compact, retry and failed attempts.

use std::{collections::BTreeMap, path::Path, sync::Arc, time::{SystemTime, UNIX_EPOCH}};

use futures_util::StreamExt;
use pokrov_config::{
    model::{LlmConfig, ResponseMetadataMode},
    UpstreamAuthMode,
};
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};

use crate::{
    handler::LLMProxyHandler,
    routing::ProviderRouteTable,
    trace::LlmPayloadTraceSink,
    types::{CodexEndpoint, LLMProxyBody},
};

use super::test_support::{
    allow_engine, handle_native_json, handle_native_stream, message_output,
    native_response_body, request_payload, single_event, spawn_scripted_provider,
    ResponseScript, CORPORATE_SECRET,
};

fn trace_path() -> std::path::PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "pokrov-codex-native-trace-{}-{stamp}.ndjson",
        std::process::id()
    ))
}

fn routes(native_base: &str, legacy_base: &str, retry_budget: u8) -> ProviderRouteTable {
    let value = json!({
        "providers": [
            {
                "id": "corporate",
                "base_url": native_base,
                "upstream_path": "/responses",
                "codex_passthrough": true,
                "upstream_auth_mode": "passthrough",
                "auth": {
                    "api_key": "",
                    "headers": {"X-Upstream-Api-Key": "env:UPSTREAM_API_KEY"}
                },
                "timeout_ms": 5000,
                "retry_budget": retry_budget,
                "enabled": true
            },
            {
                "id": "openai",
                "base_url": legacy_base,
                "auth": {"api_key": "env:OPENAI_API_KEY"},
                "timeout_ms": 5000,
                "retry_budget": 0,
                "enabled": true
            }
        ],
        "routes": [
            {
                "model": "gpt-5.4",
                "provider_id": "corporate",
                "aliases": ["codex/gpt-5.4"],
                "output_sanitization": false,
                "enabled": true
            },
            {
                "model": "gpt-4o-mini",
                "provider_id": "openai",
                "output_sanitization": false,
                "enabled": true
            }
        ],
        "defaults": {
            "profile_id": "strict",
            "output_sanitization": false,
            "stream_sanitization_max_buffer_bytes": 1_048_576
        }
    });
    let config: LlmConfig =
        serde_json::from_value(value).expect("trace route config deserializes");
    let keys = BTreeMap::from([("openai".to_string(), "legacy-key-sentinel".to_string())]);
    let headers = BTreeMap::from([(
        "corporate".to_string(),
        BTreeMap::from([("X-Upstream-Api-Key".to_string(), CORPORATE_SECRET.to_string())]),
    )]);
    ProviderRouteTable::from_config(&config, &keys, &headers).expect("routes build")
}

fn handler_with_trace(
    native_base: &str,
    legacy_base: &str,
    retry_budget: u8,
    metrics: Arc<RuntimeMetricsRegistry>,
    sink: LlmPayloadTraceSink,
) -> LLMProxyHandler {
    LLMProxyHandler::new(
        Some(Arc::new(allow_engine())),
        metrics,
        routes(native_base, legacy_base, retry_budget),
        ResponseMetadataMode::Enabled,
        Some(sink),
    )
    .expect("trace handler builds")
}

fn read_trace(path: &Path) -> Vec<Value> {
    let content = std::fs::read_to_string(path).expect("trace file readable");
    content
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("trace record JSON"))
        .collect()
}

fn chat_completion_body() -> Value {
    json!({
        "id": "chatcmpl-trace-control",
        "object": "chat.completion",
        "created": 1,
        "model": "gpt-4o-mini",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "control-answer-sentinel"},
            "finish_reason": "stop"
        }]
    })
}

fn stream_events() -> String {
    let created = json!({
        "type": "response.created",
        "sequence_number": 1,
        "response": {
            "id": "resp_native_stream_trace",
            "object": "response",
            "status": "in_progress",
            "output": []
        }
    });
    let completed = json!({
        "type": "response.completed",
        "sequence_number": 2,
        "response": {
            "id": "resp_native_stream_trace",
            "object": "response",
            "status": "completed",
            "output": []
        }
    });
    format!(
        "event: response.created\ndata: {created}\n\nevent: response.completed\ndata: {completed}\n\n"
    )
}

fn compact_body() -> Value {
    json!({
        "id": "resp_native_compact_trace",
        "object": "response.compaction",
        "status": "completed",
        "output": []
    })
}

#[tokio::test]
async fn codex_trace_suppresses_json_stream_compact_and_retry_payloads() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let legacy_provider = spawn_scripted_provider(vec![ResponseScript::json(
        chat_completion_body().to_string(),
    )]);
    let native_provider = spawn_scripted_provider(vec![
        ResponseScript::json(
            native_response_body(
                "resp_native_json_trace",
                "response",
                "completed",
                json!([message_output("native-json-output-sentinel")]),
            )
            .to_string(),
        ),
        ResponseScript::event_stream(stream_events()),
        ResponseScript::json(compact_body().to_string()),
        ResponseScript::status(
            429,
            "Too Many Requests",
            json!({"error": "native-retry-failed-attempt-sentinel"}).to_string(),
        )
        .with_header("retry-after", "0"),
        ResponseScript::json(
            native_response_body(
                "resp_native_retry_trace",
                "response",
                "completed",
                json!([message_output("native-retry-output-sentinel")]),
            )
            .to_string(),
        ),
        ResponseScript::status(
            400,
            "Bad Request",
            json!({"error": "native-failed-attempt-sentinel"}).to_string(),
        ),
    ]);
    let path = trace_path();
    let sink = LlmPayloadTraceSink::new(path.to_str().expect("trace path UTF-8"))
        .expect("trace sink opens");
    let handler = handler_with_trace(
        &native_provider.base_url,
        &legacy_provider.base_url,
        1,
        metrics.clone(),
        sink,
    );

    handler
        .handle_chat_completion(
            "req-trace-control".to_string(),
            json!({
                "model": "gpt-4o-mini",
                "stream": false,
                "messages": [{"role": "user", "content": "control-request-sentinel"}]
            }),
            "strict",
            UpstreamAuthMode::Static,
            None,
        )
        .await
        .expect("ordinary traceable control succeeds");
    let control_records = read_trace(&path);
    assert!(
        control_records.iter().any(|record| {
            record["request_id"] == "req-trace-control"
                && record["event"] == "llm_upstream_payload"
        }),
        "control must write a request payload trace: {control_records:?}"
    );
    assert!(
        control_records.iter().any(|record| {
            record["request_id"] == "req-trace-control"
                && record["event"] == "llm_final_response_payload"
        }),
        "control must write a response payload trace: {control_records:?}"
    );

    let (result, (_, outcome)) = handle_native_json(
        &handler,
        &metrics,
        "req-native-json-trace",
        CodexEndpoint::Responses,
        request_payload("native-json-body-sentinel"),
        "oauth-native-json-trace",
        "account-native-json-trace",
    )
    .await;
    assert!(result.is_ok());
    assert_eq!(outcome, Some("complete"));
    assert_eq!(native_provider.request_count(), 1);

    let mut stream_payload = request_payload("native-stream-body-sentinel");
    stream_payload["stream"] = json!(true);
    let (result, receiver) = handle_native_stream(
        &handler,
        &metrics,
        "req-native-stream-trace",
        CodexEndpoint::Responses,
        stream_payload,
        "oauth-native-stream-trace",
        "account-native-stream-trace",
    )
    .await;
    let response = result.expect("native stream response succeeds");
    let LLMProxyBody::SseStream(mut stream) = response.body else {
        panic!("native stream must return an SSE stream");
    };
    let mut delivered = Vec::new();
    while let Some(chunk) = stream.next().await {
        delivered.extend_from_slice(&chunk.expect("native stream chunk"));
    }
    let delivered = String::from_utf8(delivered).expect("stream UTF-8");
    assert!(delivered.contains("response.completed"));
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("complete"));
    assert_eq!(native_provider.request_count(), 2);

    let (result, (_, outcome)) = handle_native_json(
        &handler,
        &metrics,
        "req-native-compact-trace",
        CodexEndpoint::Compact,
        request_payload("native-compact-body-sentinel"),
        "oauth-native-compact-trace",
        "account-native-compact-trace",
    )
    .await;
    assert!(result.is_ok());
    assert_eq!(outcome, Some("complete"));
    assert_eq!(native_provider.request_count(), 3);

    let (result, (_, outcome)) = handle_native_json(
        &handler,
        &metrics,
        "req-native-retry-trace",
        CodexEndpoint::Responses,
        request_payload("native-retry-body-sentinel"),
        "oauth-native-retry-trace",
        "account-native-retry-trace",
    )
    .await;
    assert!(result.is_ok(), "retry after failed attempt should succeed");
    assert_eq!(outcome, Some("complete"));
    assert_eq!(native_provider.request_count(), 5, "retry made two attempts");

    let (result, (_, outcome)) = handle_native_json(
        &handler,
        &metrics,
        "req-native-failed-trace",
        CodexEndpoint::Responses,
        request_payload("native-failed-body-sentinel"),
        "oauth-native-failed-trace",
        "account-native-failed-trace",
    )
    .await;
    assert!(result.is_err());
    assert_eq!(outcome, Some("upstream_rejected"));
    assert_eq!(native_provider.request_count(), 6);

    let records = read_trace(&path);
    let native_ids = [
        "req-native-json-trace",
        "req-native-stream-trace",
        "req-native-compact-trace",
        "req-native-retry-trace",
        "req-native-failed-trace",
    ];
    for record in &records {
        let request_id = record["request_id"].as_str().unwrap_or_default();
        assert!(
            !native_ids.contains(&request_id),
            "native request ID reached payload trace: {record}"
        );
    }
    let raw_trace = std::fs::read_to_string(&path).expect("trace readable");
    for sentinel in [
        "native-json-body-sentinel",
        "native-json-output-sentinel",
        "native-stream-body-sentinel",
        "native-compact-body-sentinel",
        "native-retry-body-sentinel",
        "native-retry-failed-attempt-sentinel",
        "native-failed-attempt-sentinel",
        "oauth-native-json-trace",
        "account-native-json-trace",
    ] {
        assert!(!raw_trace.contains(sentinel), "native sentinel reached trace: {sentinel}");
    }
    assert_eq!(
        records
            .iter()
            .filter(|record| record["request_id"] == "req-trace-control")
            .count(),
        control_records.len(),
        "control records remain stable with an active sink"
    );
    let _ = std::fs::remove_file(&path);
}
