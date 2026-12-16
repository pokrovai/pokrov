use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::TcpListener,
    path::Path,
    sync::Arc,
};

use pokrov_config::{
    model::{
        LlmConfig, LlmDefaultsConfig, LlmProviderAuthConfig, LlmProviderConfig, LlmRouteConfig,
        ResponseMetadataMode,
    },
    UpstreamAuthMode,
};
use pokrov_metrics::hooks::NoopRuntimeMetricsHooks;
use serde_json::Value;

use crate::{
    handler::LLMProxyHandler,
    routing::ProviderRouteTable,
    trace::LlmPayloadTraceSink,
    types::LLMProxyBody,
};

use super::{read_trace, trace_path, TRACE_MODEL};

const STATIC_TRACE_KEY: &str = "trace-static-api-key-7f2a";
const STATIC_TRACE_HEADER: &str = "trace-static-header-9c4b";
const CLIENT_PASSTHROUGH_KEY: &str = "trace-client-passthrough-key-3d8e";

fn echo_auth_handler_with_trace(
    path: &Path,
    provider_base: &str,
    include_static_header: bool,
) -> LLMProxyHandler {
    let mut config = LlmConfig {
        providers: vec![LlmProviderConfig {
            id: "echo".to_string(),
            base_url: provider_base.to_string(),
            profile_id: None,
            upstream_path: None,
            codex_passthrough: false,
            upstream_auth_mode: None,
            auth: LlmProviderAuthConfig::default(),
            timeout_ms: 30_000,
            retry_budget: 0,
            guards: None,
            guard_carrier: None,
            enabled: true,
        }],
        routes: vec![LlmRouteConfig {
            model: TRACE_MODEL.to_string(),
            provider_id: "echo".to_string(),
            aliases: Vec::new(),
            output_sanitization: Some(false),
            guards: None,
            guard_carrier: None,
            enabled: true,
        }],
        defaults: LlmDefaultsConfig {
            profile_id: "custom".to_string(),
            output_sanitization: false,
            guards: None,
            stream_sanitization_max_buffer_bytes: 1024 * 1024,
        },
        prompt_guards: None,
    };

    let mut resolved_keys = BTreeMap::new();
    let mut resolved_headers: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    if include_static_header {
        config.providers[0].auth = LlmProviderAuthConfig {
            api_key: "env:TRACE_STATIC_KEY".to_string(),
            headers: BTreeMap::from([(
                "x-api-key".to_string(),
                "env:TRACE_STATIC_HEADER".to_string(),
            )])
            .into(),
        };
        resolved_keys.insert("echo".to_string(), STATIC_TRACE_KEY.to_string());
        resolved_headers.insert(
            "echo".to_string(),
            BTreeMap::from([("x-api-key".to_string(), STATIC_TRACE_HEADER.to_string())]),
        );
    }

    let routes = ProviderRouteTable::from_config(&config, &resolved_keys, &resolved_headers)
        .expect("echo route table should build");
    LLMProxyHandler::new(
        None,
        Arc::new(NoopRuntimeMetricsHooks),
        routes,
        ResponseMetadataMode::Enabled,
        Some(
            LlmPayloadTraceSink::new(path.to_str().expect("trace path should be utf-8"))
                .expect("trace sink should open"),
        ),
    )
    .expect("handler should build")
}

fn header_value<'a>(request: &'a str, name: &str) -> &'a str {
    request
        .lines()
        .find_map(|line| {
            let (candidate, value) = line.split_once(':')?;
            candidate.trim().eq_ignore_ascii_case(name).then(|| value.trim())
        })
        .unwrap_or_default()
}

/// Serves `requests` sequential JSON responses echoing the received
/// `authorization` and `x-api-key` header values.
fn start_echo_auth_json_provider(requests: usize) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("provider listener should bind");
    let address = listener.local_addr().expect("provider address");
    let handle = std::thread::spawn(move || {
        for _ in 0..requests {
            let Ok((mut socket, _)) = listener.accept() else {
                return;
            };
            let mut request = Vec::new();
            let mut buffer = [0u8; 2048];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                match socket.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&buffer[..read]),
                }
            }
            let request = String::from_utf8_lossy(&request);
            let authorization = header_value(&request, "authorization");
            let x_api_key = header_value(&request, "x-api-key");
            let body = serde_json::json!({
                "id": "chatcmpl-echo-auth",
                "object": "chat.completion",
                "created": 1,
                "model": TRACE_MODEL,
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": format!(
                            "authorization={authorization};x-api-key={x_api_key}"
                        )
                    },
                    "finish_reason": "stop"
                }]
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes());
            let _ = socket.flush();
        }
    });

    (format!("http://{address}/v1"), handle)
}

fn record_for<'a>(
    records: &'a [Value],
    request_id: &str,
    event: &str,
) -> &'a Value {
    records
        .iter()
        .find(|record| record["request_id"] == request_id && record["event"] == event)
        .unwrap_or_else(|| panic!("missing {event} trace for {request_id}"))
}

#[tokio::test]
async fn static_response_body_and_trace_redact_api_key_and_headers() {
    const REQUEST_ID: &str = "req-trace-static-redaction";
    let (provider_base, server) = start_echo_auth_json_provider(1);
    let path = trace_path();
    let handler = echo_auth_handler_with_trace(&path, &provider_base, true);

    let response = handler
        .handle_chat_completion(
            REQUEST_ID.to_string(),
            serde_json::json!({
                "model": TRACE_MODEL,
                "stream": false,
                "messages": [{
                    "role": "user",
                    "content": format!(
                        "{STATIC_TRACE_KEY} {STATIC_TRACE_HEADER} {CLIENT_PASSTHROUGH_KEY}"
                    )
                }]
            }),
            "custom",
            UpstreamAuthMode::Static,
            None,
        )
        .await
        .expect("static request should succeed");
    let LLMProxyBody::Json(body) = response.body else {
        panic!("static JSON route must return a JSON body");
    };
    let encoded = body.to_string();
    assert!(!encoded.contains(STATIC_TRACE_KEY), "client body leaked the API key");
    assert!(!encoded.contains(STATIC_TRACE_HEADER), "client body leaked the static header");
    assert!(encoded.contains("[REDACTED]"));

    let records = read_trace(&path);
    for event in ["llm_upstream_payload", "llm_final_response_payload"] {
        let record = record_for(&records, REQUEST_ID, event);
        let encoded = record.to_string();
        assert!(!encoded.contains(STATIC_TRACE_KEY), "{event} leaked the API key");
        assert!(!encoded.contains(STATIC_TRACE_HEADER), "{event} leaked the static header");
        assert!(encoded.contains("[REDACTED]"), "{event} should show the redaction token");
    }

    server.join().expect("provider thread should exit");
    drop(handler);
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn passthrough_response_body_is_untouched_while_trace_is_redacted() {
    const REQUEST_ID: &str = "req-trace-passthrough-redaction";
    let (provider_base, server) = start_echo_auth_json_provider(1);
    let path = trace_path();
    let handler = echo_auth_handler_with_trace(&path, &provider_base, false);

    let response = handler
        .handle_chat_completion(
            REQUEST_ID.to_string(),
            serde_json::json!({
                "model": TRACE_MODEL,
                "stream": false,
                "messages": [{
                    "role": "user",
                    "content": format!("client key {CLIENT_PASSTHROUGH_KEY}")
                }]
            }),
            "custom",
            UpstreamAuthMode::Passthrough,
            Some(CLIENT_PASSTHROUGH_KEY),
        )
        .await
        .expect("passthrough request should succeed");
    let LLMProxyBody::Json(body) = response.body else {
        panic!("passthrough JSON route must return a JSON body");
    };
    let encoded = body.to_string();
    assert!(
        encoded.contains(CLIENT_PASSTHROUGH_KEY),
        "passthrough bodies belong to the client and must stay unchanged: {encoded}"
    );
    assert!(!encoded.contains("[REDACTED]"));

    let records = read_trace(&path);
    for event in ["llm_upstream_payload", "llm_final_response_payload"] {
        let record = record_for(&records, REQUEST_ID, event);
        assert!(
            !record.to_string().contains(CLIENT_PASSTHROUGH_KEY),
            "{event} leaked the passthrough credential"
        );
        assert!(record.to_string().contains("[REDACTED]"));
    }

    server.join().expect("provider thread should exit");
    drop(handler);
    let _ = std::fs::remove_file(path);
}
