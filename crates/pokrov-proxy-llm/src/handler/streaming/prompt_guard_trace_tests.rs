//! Feature-gated evidence that a guarded route suppresses request, JSON
//! response and buffered-SSE payload traces for the whole exchange, including
//! omitted placements and retries, while guard-free controls still trace and
//! blocked requests produce no records at all.

use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use pokrov_config::model::{
    GuardCarrier, GuardIdList, GuardPrecedence, LlmConfig, LlmDefaultsConfig,
    LlmProviderAuthConfig, LlmProviderConfig, LlmRouteConfig, PromptGuardConfig,
    PromptGuardDefinition, ResponseMetadataMode,
};
use pokrov_config::UpstreamAuthMode;
use pokrov_core::{
    types::{
        CategoryActions, CustomRule, DetectionCategory, EvaluationMode, EvaluatorConfig,
        PolicyAction, PolicyProfile,
    },
    SanitizationEngine,
};
use futures_util::StreamExt;
use pokrov_metrics::hooks::NoopRuntimeMetricsHooks;
use serde_json::Value;

use crate::{
    handler::LLMProxyHandler,
    routing::ProviderRouteTable,
    trace::LlmPayloadTraceSink,
    types::LLMProxyBody,
};

const GUARD_TEXT: &str = "Trace suppression guard instruction.";
const TRACE_MODEL: &str = "gpt-4o-mini";
const BLOCK_SENTINEL: &str = "BLOCK-TRACE";

static TRACE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn trace_path() -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock should be after epoch")
        .as_nanos();
    let sequence = TRACE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "pokrov-prompt-guard-trace-{}-{stamp}-{sequence}.ndjson",
        std::process::id()
    ))
}

fn read_trace(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .expect("trace file should be readable")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("trace line should be JSON"))
        .collect()
}

fn records_for<'a>(records: &'a [Value], request_id: &str) -> Vec<&'a Value> {
    records.iter().filter(|record| record["request_id"] == request_id).collect()
}

fn guarded_routes(
    provider_base: &str,
    carrier: GuardCarrier,
    retry_budget: u8,
    output_sanitization: bool,
    guard_enabled: bool,
) -> ProviderRouteTable {
    let route = LlmRouteConfig {
        model: TRACE_MODEL.to_string(),
        provider_id: "trace".to_string(),
        aliases: Vec::new(),
        output_sanitization: Some(output_sanitization),
        guards: if guard_enabled { None } else { Some(GuardIdList(Vec::new())) },
        guard_carrier: Some(carrier),
        enabled: true,
    };
    let config = LlmConfig {
        providers: vec![LlmProviderConfig {
            id: "trace".to_string(),
            base_url: provider_base.to_string(),
            profile_id: None,
            upstream_path: None,
            auth: LlmProviderAuthConfig::default(),
            timeout_ms: 30_000,
            retry_budget,
            guards: None,
            guard_carrier: None,
            enabled: true,
        }],
        routes: vec![route],
        defaults: LlmDefaultsConfig {
            profile_id: "strict".to_string(),
            output_sanitization,
            guards: if guard_enabled {
                Some(GuardIdList(vec!["trace-guard".to_string()]))
            } else {
                None
            },
            stream_sanitization_max_buffer_bytes: 1024 * 1024,
        },
        prompt_guards: Some(PromptGuardConfig {
            definitions: vec![PromptGuardDefinition {
                id: "trace-guard".to_string(),
                precedence: GuardPrecedence::ClientFirst,
                text: GUARD_TEXT.to_string(),
            }],
        }),
    };
    ProviderRouteTable::from_config(&config, &BTreeMap::new(), &BTreeMap::new())
        .expect("trace route table should build")
}

fn handler_with_trace(
    path: &Path,
    routes: ProviderRouteTable,
    evaluator: Option<Arc<SanitizationEngine>>,
) -> LLMProxyHandler {
    LLMProxyHandler::new(
        evaluator,
        Arc::new(NoopRuntimeMetricsHooks),
        routes,
        ResponseMetadataMode::Suppressed,
        Some(
            LlmPayloadTraceSink::new(path.to_str().expect("trace path should be utf-8"))
                .expect("trace sink should open"),
        ),
    )
    .expect("handler should build")
}

/// A policy engine that blocks one deterministic sentinel before dispatch.
fn blocking_engine() -> SanitizationEngine {
    let profile = PolicyProfile {
        profile_id: "strict".to_string(),
        mode_default: EvaluationMode::Enforce,
        category_actions: CategoryActions {
            secrets: PolicyAction::Allow,
            pii: PolicyAction::Allow,
            corporate_markers: PolicyAction::Allow,
            custom: PolicyAction::Block,
        },
        mask_visible_suffix: 4,
        max_hits_per_request: 4096,
        custom_rules: vec![CustomRule {
            rule_id: "custom.block_trace".to_string(),
            category: DetectionCategory::Custom,
            pattern: BLOCK_SENTINEL.to_string(),
            action: PolicyAction::Block,
            priority: 100,
            replacement_template: None,
            enabled: true,
            deterministic: None,
        }],
        custom_rules_enabled: true,
        disabled_builtin_rules: Vec::new(),
        ner_enabled: false,
        dictionary_rules: Vec::new(),
    };
    SanitizationEngine::new(EvaluatorConfig {
        default_profile: "strict".to_string(),
        profiles: BTreeMap::from([("strict".to_string(), profile)]),
        rehydration_key: None,
    })
    .expect("blocking engine should build")
}

struct RawResponse {
    status: u16,
    content_type: &'static str,
    body: String,
}

struct RawProvider {
    base_url: String,
    requests: Arc<Mutex<Vec<String>>>,
    handle: std::thread::JoinHandle<()>,
}

impl RawProvider {
    fn captured_requests(&self) -> Vec<String> {
        self.requests.lock().expect("request lock").clone()
    }

    fn join(self) {
        self.handle.join().expect("provider thread should exit");
    }
}

fn read_http_request(socket: &mut TcpStream) -> String {
    let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
    let mut request = Vec::new();
    let mut buffer = [0u8; 2048];
    let header_end = loop {
        if let Some(position) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        match socket.read(&mut buffer) {
            Ok(0) | Err(_) => return String::from_utf8_lossy(&request).into_owned(),
            Ok(read) => request.extend_from_slice(&buffer[..read]),
        }
    };

    let headers = String::from_utf8_lossy(&request[..header_end]).into_owned();
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while request.len() < header_end + content_length {
        match socket.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => request.extend_from_slice(&buffer[..read]),
        }
    }

    String::from_utf8_lossy(&request).into_owned()
}

fn start_raw_provider(responses: Vec<RawResponse>) -> RawProvider {
    let listener = TcpListener::bind("127.0.0.1:0").expect("provider listener should bind");
    let address = listener.local_addr().expect("provider address");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = requests.clone();
    let handle = std::thread::spawn(move || {
        for response in responses {
            let Ok((mut socket, _)) = listener.accept() else {
                return;
            };
            let request = read_http_request(&mut socket);
            captured.lock().expect("request lock").push(request);
            let reason = match response.status {
                200 => "OK",
                503 => "Service Unavailable",
                _ => "Error",
            };
            let rendered = format!(
                "HTTP/1.1 {} {reason}\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                response.status,
                response.content_type,
                response.body.len(),
                response.body,
            );
            let _ = socket.write_all(rendered.as_bytes());
            let _ = socket.flush();
        }
    });
    RawProvider { base_url: format!("http://{address}/v1"), requests, handle }
}

fn json_success_body() -> String {
    serde_json::json!({
        "id": "chatcmpl-trace",
        "object": "chat.completion",
        "created": 1,
        "model": TRACE_MODEL,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "ok"},
            "finish_reason": "stop"
        }]
    })
    .to_string()
}

fn sse_success_body() -> String {
    "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n"
        .to_string()
}

async fn send_chat(
    handler: &LLMProxyHandler,
    request_id: &str,
    stream: bool,
    content: &str,
) -> crate::types::LLMProxyResponse {
    handler
        .handle_chat_completion(
            request_id.to_string(),
            serde_json::json!({
                "model": TRACE_MODEL,
                "stream": stream,
                "messages": [{"role": "user", "content": content}]
            }),
            "strict",
            UpstreamAuthMode::Static,
            None,
        )
        .await
        .expect("request should succeed")
}

#[tokio::test]
async fn trace_fallback_without_evaluator_fails_before_provider() {
    let path = trace_path();
    let provider = start_raw_provider(Vec::new());
    let handler = handler_with_trace(
        &path,
        guarded_routes(&provider.base_url, GuardCarrier::None, 0, true, false),
        None,
    );

    let error = match handler
        .handle_chat_completion(
            "req-trace-no-evaluator".to_string(),
            serde_json::json!({
                "model": TRACE_MODEL,
                "stream": true,
                "messages": [{"role": "user", "content": "hello"}]
            }),
            "strict",
            UpstreamAuthMode::Static,
            None,
        )
        .await
    {
        Ok(_) => panic!("buffered trace fallback without an evaluator must fail closed"),
        Err(error) => error,
    };
    assert_eq!(error.status_code().as_u16(), 502);
    assert_eq!(error.code().as_str(), "upstream_error");
    assert!(provider.captured_requests().is_empty(), "no upstream request may be sent");

    provider.join();
    drop(handler);
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn prompt_guard_trace_suppresses_guarded_exchanges() {
    let path = trace_path();

    // Sent placement, JSON response.
    let provider = start_raw_provider(vec![RawResponse {
        status: 200,
        content_type: "application/json",
        body: json_success_body(),
    }]);
    let handler = handler_with_trace(
        &path,
        guarded_routes(&provider.base_url, GuardCarrier::System, 0, false, true),
        None,
    );
    let response = send_chat(&handler, "guarded-sent-json", false, "hello").await;
    let LLMProxyBody::Json(_) = response.body else {
        panic!("JSON request must return a JSON body");
    };
    let captured = provider.captured_requests();
    assert_eq!(captured.len(), 1);
    assert!(captured[0].contains(GUARD_TEXT), "the guard must actually be sent");
    provider.join();
    drop(handler);

    // Omitted placement, JSON response.
    let provider = start_raw_provider(vec![RawResponse {
        status: 200,
        content_type: "application/json",
        body: json_success_body(),
    }]);
    let handler = handler_with_trace(
        &path,
        guarded_routes(&provider.base_url, GuardCarrier::None, 0, false, true),
        None,
    );
    let response = send_chat(&handler, "guarded-omitted-json", false, "hello").await;
    let LLMProxyBody::Json(_) = response.body else {
        panic!("omitted JSON request must return a JSON body");
    };
    let captured = provider.captured_requests();
    assert_eq!(captured.len(), 1);
    assert!(
        !captured[0].contains(GUARD_TEXT),
        "an omitted placement must not add guard text"
    );
    provider.join();
    drop(handler);

    // Retryable 503 then success: neither attempt may trace.
    let provider = start_raw_provider(vec![
        RawResponse {
            status: 503,
            content_type: "application/json",
            body: "{\"error\":{\"message\":\"retry\"}}".to_string(),
        },
        RawResponse {
            status: 200,
            content_type: "application/json",
            body: json_success_body(),
        },
    ]);
    let handler = handler_with_trace(
        &path,
        guarded_routes(&provider.base_url, GuardCarrier::System, 1, false, true),
        None,
    );
    let response = send_chat(&handler, "guarded-retry-json", false, "hello").await;
    let LLMProxyBody::Json(_) = response.body else {
        panic!("retried JSON request must return a JSON body");
    };
    let captured = provider.captured_requests();
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[0], captured[1], "retries must reuse the guarded payload");
    provider.join();
    drop(handler);

    // Guarded SSE response: guards suppress tracing, so the route stays on the
    // live sanitized driver even though a real sink is active.
    let provider = start_raw_provider(vec![RawResponse {
        status: 200,
        content_type: "text/event-stream",
        body: sse_success_body(),
    }]);
    let handler = handler_with_trace(
        &path,
        guarded_routes(&provider.base_url, GuardCarrier::System, 0, true, true),
        Some(Arc::new(blocking_engine())),
    );
    let response = send_chat(&handler, "guarded-live-sse", true, "hello").await;
    let LLMProxyBody::SseStream(mut stream) = response.body else {
        panic!("guarded SSE request must return a live SSE stream");
    };
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        body.extend_from_slice(&chunk.expect("live SSE chunk should be readable"));
    }
    assert!(!body.is_empty(), "live SSE body should carry provider bytes");
    let captured = provider.captured_requests();
    assert_eq!(captured.len(), 1);
    assert!(captured[0].contains(GUARD_TEXT));
    provider.join();
    drop(handler);

    // A blocked guarded request never dispatches and never traces.
    let handler = handler_with_trace(
        &path,
        guarded_routes("http://127.0.0.1:1", GuardCarrier::System, 0, false, true),
        Some(Arc::new(blocking_engine())),
    );
    let error = match handler
        .handle_chat_completion(
            "guarded-blocked".to_string(),
            serde_json::json!({
                "model": TRACE_MODEL,
                "stream": false,
                "messages": [{"role": "user", "content": format!("{BLOCK_SENTINEL} hello")}]
            }),
            "strict",
            UpstreamAuthMode::Static,
            None,
        )
        .await
    {
        Ok(_) => panic!("the sentinel must block before dispatch"),
        Err(error) => error,
    };
    assert_eq!(error.code().as_str(), "policy_blocked");
    drop(handler);

    // Guard-free controls prove the same sink was active.
    let provider = start_raw_provider(vec![RawResponse {
        status: 200,
        content_type: "application/json",
        body: json_success_body(),
    }]);
    let handler = handler_with_trace(
        &path,
        guarded_routes(&provider.base_url, GuardCarrier::System, 0, false, false),
        None,
    );
    let response = send_chat(&handler, "control-free-json", false, "hello").await;
    let LLMProxyBody::Json(_) = response.body else {
        panic!("guard-free JSON request must return a JSON body");
    };
    provider.join();
    drop(handler);

    let provider = start_raw_provider(vec![RawResponse {
        status: 200,
        content_type: "text/event-stream",
        body: sse_success_body(),
    }]);
    let handler = handler_with_trace(
        &path,
        guarded_routes(&provider.base_url, GuardCarrier::System, 0, true, false),
        Some(Arc::new(blocking_engine())),
    );
    let response = send_chat(&handler, "control-free-buffered-sse", true, "hello").await;
    let LLMProxyBody::Sse(body) = response.body else {
        panic!("guard-free buffered SSE request must return a buffered SSE body");
    };
    assert!(!body.is_empty());
    provider.join();
    drop(handler);

    let records = read_trace(&path);
    for request_id in [
        "guarded-sent-json",
        "guarded-omitted-json",
        "guarded-retry-json",
        "guarded-live-sse",
        "guarded-blocked",
    ] {
        assert!(
            records_for(&records, request_id).is_empty(),
            "{request_id} must not produce any payload trace: {:?}",
            records_for(&records, request_id)
        );
    }
    assert!(
        !records.iter().any(|record| record.to_string().contains(GUARD_TEXT)),
        "guard text must never reach the trace sink"
    );

    for (request_id, expect_response) in
        [("control-free-json", true), ("control-free-buffered-sse", true)]
    {
        let events: Vec<&str> = records_for(&records, request_id)
            .iter()
            .filter_map(|record| record["event"].as_str())
            .collect();
        assert!(
            events.contains(&"llm_upstream_payload"),
            "{request_id} control must prove the sink is active: {events:?}"
        );
        if expect_response {
            assert!(
                events.contains(&"llm_final_response_payload"),
                "{request_id} control must trace its response: {events:?}"
            );
        }
    }

    let _ = std::fs::remove_file(path);
}
