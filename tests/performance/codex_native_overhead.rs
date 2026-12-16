//! Release-mode overhead measurements for native Codex Responses passthrough.
//!
//! Each request is matched with the provider-reported processing interval so
//! the measured proxy overhead excludes controlled provider generation time.

use std::{sync::Arc, time::{Duration, Instant}};

use axum::{
    body::{Body, Bytes}, extract::State,
    http::{header, HeaderValue, StatusCode}, response::Response, routing::post, Router,
};
use futures_util::StreamExt;
use pokrov_core::types::{CustomRule, DetectionCategory, PolicyAction};
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};
use tokio::{net::TcpListener, sync::{oneshot, Mutex as AsyncMutex}};

use super::codex_test_support::{
    codex_app, sse_event_frame, sse_events, CodexAppOptions, COMPACT_PATH, GATEWAY_KEY,
    NATIVE_MODEL, RESPONSES_PATH,
};

const WARMUPS: usize = 3;
const SAMPLES: usize = 20;
const P95_BUDGET: Duration = Duration::from_millis(50);
const REVERSIBLE_MARKER: &str = "codex-native-overhead-secret-marker";

#[derive(Clone, Copy, Debug)]
struct ProviderInterval { first: Duration, total: Duration }
#[derive(Clone, Debug)]
struct ProviderRecord { path: &'static str, interval: ProviderInterval }

struct Server {
    base_url: String, records: Arc<AsyncMutex<Vec<ProviderRecord>>>,
    shutdown: Option<oneshot::Sender<()>>, task: tokio::task::JoinHandle<()>,
}
impl Server {
    async fn start(router: Router, records: Arc<AsyncMutex<Vec<ProviderRecord>>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener binds");
        let addr = listener.local_addr().expect("listener address");
        let (tx, rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let server = axum::serve(listener, router).with_graceful_shutdown(async {
                let _ = rx.await;
            });
            let _ = server.await;
        });
        Self {
            base_url: format!("http://{addr}"),
            records,
            shutdown: Some(tx),
            task,
        }
    }

    async fn record_count(&self) -> usize {
        self.records.lock().await.len()
    }

    async fn wait_record(&self, index: usize) -> ProviderRecord {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(record) = self.records.lock().await.get(index).cloned() {
                return record;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "provider record {index} did not arrive"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let _ = self.task.await;
    }
}

#[derive(Clone)]
struct ProviderState {
    records: Arc<AsyncMutex<Vec<ProviderRecord>>>, json_delay: Duration,
    event_delay: Duration, tool_events: bool,
}

async fn start_provider(
    json_delay: Duration,
    event_delay: Duration,
    tool_events: bool,
) -> Server {
    let records = Arc::new(AsyncMutex::new(Vec::new()));
    let state = ProviderState { records: records.clone(), json_delay, event_delay, tool_events };
    let router = Router::new()
        .route("/v1/responses", post(provider_responses))
        .route("/v1/responses/compact", post(provider_compact))
        .with_state(state);
    Server::start(router, records).await
}

async fn provider_responses(State(state): State<ProviderState>, body: Bytes) -> Response {
    handle_provider(state, "/v1/responses", body).await
}

async fn provider_compact(State(state): State<ProviderState>, body: Bytes) -> Response {
    handle_provider(state, "/v1/responses/compact", body).await
}

async fn handle_provider(state: ProviderState, path: &'static str, body: Bytes) -> Response {
    let arrived = Instant::now();
    let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let token = extract_token(&request);
    if request["stream"].as_bool().unwrap_or(false) {
        return streaming_response(state, path, arrived, &token);
    }
    let bytes = serde_json::to_vec(&json_response_body(path, &token))
        .expect("JSON response serializes");
    tokio::time::sleep(state.json_delay).await;
    let elapsed = arrived.elapsed();
    state.records.lock().await.push(ProviderRecord {
        path,
        interval: ProviderInterval { first: elapsed, total: elapsed },
    });
    let mut response = Response::new(Body::from(bytes));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

struct StreamState {
    frames: Vec<String>, index: usize, arrived: Instant, first: Option<Duration>,
    path: &'static str, records: Arc<AsyncMutex<Vec<ProviderRecord>>>, delay: Duration,
}

fn streaming_response(
    state: ProviderState,
    path: &'static str,
    arrived: Instant,
    token: &str,
) -> Response {
    let frames = stream_frames(state.tool_events, token);
    let stream = futures_util::stream::unfold(
        StreamState {
            frames,
            index: 0,
            arrived,
            first: None,
            path,
            records: state.records,
            delay: state.event_delay,
        },
        |mut state| async move {
            if state.index == state.frames.len() {
                let first = state.first.unwrap_or_else(|| state.arrived.elapsed());
                let total = state.arrived.elapsed();
                state.records.lock().await.push(ProviderRecord {
                    path: state.path,
                    interval: ProviderInterval { first, total },
                });
                return None;
            }
            if state.index > 0 {
                tokio::time::sleep(state.delay).await;
            }
            let at = state.arrived.elapsed();
            state.first.get_or_insert(at);
            let frame = state.frames[state.index].clone();
            state.index += 1;
            Some((Ok::<Bytes, std::io::Error>(Bytes::from(frame)), state))
        },
    );
    let mut response = Response::new(Body::from_stream(stream));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    response
}

fn extract_token(body: &Value) -> String {
    let text = serde_json::to_string(body).expect("request body serializes");
    let Some(start) = text.find("__PKV_") else {
        return String::new();
    };
    let rest = &text[start + "__PKV_".len()..];
    let Some(end) = rest.find("__") else {
        return String::new();
    };
    text[start..start + "__PKV_".len() + end + 2].to_string()
}

fn message_item(text: &str) -> Value {
    json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "output_text", "text": text}]
    })
}

fn function_call_item(arguments: &str) -> Value {
    json!({
        "id": "fc_1", "type": "function_call", "call_id": "call_1",
        "name": "lookup", "arguments": arguments
    })
}

fn json_response_body(path: &str, token: &str) -> Value {
    let object = if path.ends_with("/compact") { "response.compaction" } else { "response" };
    json!({
        "id": "resp_overhead",
        "object": object,
        "status": "completed",
        "output": [message_item(&format!("approved {token} response payload"))]
    })
}

fn stream_frames(tool_events: bool, token: &str) -> Vec<String> {
    let created = sse_event_frame(
        "response.created",
        json!({
            "sequence_number": 1,
            "response": {
                "id": "resp_overhead_stream", "object": "response",
                "status": "in_progress", "output": []
            }
        }),
    );
    if tool_events {
        let arguments =
            serde_json::to_string(&json!({"query": token, "limit": 3})).expect("arguments");
        let first_cut = arguments.len() / 3;
        let second_cut = (arguments.len() * 2) / 3;
        let (part_a, rest) = arguments.split_at(first_cut);
        let (part_b, part_c) = rest.split_at(second_cut - first_cut);
        let item = function_call_item(&arguments);
        return vec![
            created,
            sse_event_frame("response.output_item.added", json!({
                "sequence_number": 2, "output_index": 0,
                "item": {
                    "id": "fc_1", "type": "function_call",
                    "call_id": "call_1", "name": "lookup", "arguments": ""
                }
            })),
            sse_event_frame("response.function_call_arguments.delta", json!({
                "sequence_number": 3, "item_id": "fc_1", "output_index": 0, "delta": part_a
            })),
            sse_event_frame("response.function_call_arguments.delta", json!({
                "sequence_number": 4, "item_id": "fc_1", "output_index": 0, "delta": part_b
            })),
            sse_event_frame("response.function_call_arguments.delta", json!({
                "sequence_number": 5, "item_id": "fc_1", "output_index": 0, "delta": part_c
            })),
            sse_event_frame("response.function_call_arguments.done", json!({
                "sequence_number": 6, "item_id": "fc_1", "output_index": 0,
                "arguments": &arguments
            })),
            sse_event_frame("response.output_item.done", json!({
                "sequence_number": 7, "output_index": 0, "item": &item
            })),
            sse_event_frame("response.completed", json!({
                "sequence_number": 8,
                "response": {
                    "id": "resp_overhead_stream", "object": "response",
                    "status": "completed", "output": [&item]
                }
            })),
        ];
    }
    let text = format!("approved {token} streaming response");
    let item = message_item(&text);
    vec![
        created,
        sse_event_frame("response.output_item.added", json!({
            "sequence_number": 2, "output_index": 0,
            "item": {"id": "msg_1", "type": "message", "role": "assistant", "content": []}
        })),
        sse_event_frame("response.output_text.delta", json!({
            "sequence_number": 3, "item_id": "msg_1", "output_index": 0,
            "content_index": 0, "delta": &text
        })),
        sse_event_frame("response.output_text.done", json!({
            "sequence_number": 4, "item_id": "msg_1", "output_index": 0,
            "content_index": 0, "text": &text
        })),
        sse_event_frame("response.output_item.done", json!({
            "sequence_number": 5, "output_index": 0, "item": &item
        })),
        sse_event_frame("response.completed", json!({
            "sequence_number": 6,
            "response": {
                "id": "resp_overhead_stream", "object": "response",
                "status": "completed", "output": [&item]
            }
        })),
    ]
}

fn tool_catalog(count: usize) -> Value {
    Value::Array(
        (0..count)
            .map(|index| {
                json!({
                    "type": "function",
                    "name": format!("overhead_tool_{index}"),
                    "description": "Representative tool definition with schema for native overhead.",
                    "strict": true,
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": {"type": "string", "description": "Primary query text"},
                            "filters": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "field": {"type": "string"},
                                        "value": {"type": "string"},
                                        "operator": {"type": "string", "enum": ["eq", "contains"]}
                                    },
                                    "required": ["field", "value"],
                                    "additionalProperties": false
                                }
                            },
                            "limit": {"type": "integer", "minimum": 1, "maximum": 100}
                        },
                        "required": ["query"],
                        "additionalProperties": false
                    }
                })
            })
            .collect(),
    )
}

fn request_payload(stream: bool, tools: Value) -> Value {
    json!({
        "model": NATIVE_MODEL,
        "stream": stream,
        "instructions": "Use tools only when needed and keep results concise.",
        "input": format!("Handle {REVERSIBLE_MARKER} safely and return the requested result."),
        "tools": tools,
        "tool_choice": "auto",
        "reasoning": {"effort": "medium", "summary": "auto"},
        "include": ["reasoning.encrypted_content"],
        "parallel_tool_calls": true
    })
}

fn overhead_app_options(provider_base_url: &str) -> CodexAppOptions {
    let mut options = CodexAppOptions::new(
        &format!("{provider_base_url}/v1"),
        Arc::new(RuntimeMetricsRegistry::default()),
    );
    options.output_sanitization = true;
    options.rehydration_key = Some("codex-native-overhead-rehydration-key".to_string());
    options.strict_rules = vec![CustomRule {
        rule_id: "custom.overhead_reversible".to_string(),
        category: DetectionCategory::Custom,
        pattern: REVERSIBLE_MARKER.to_string(), action: PolicyAction::Replace,
        priority: 100, replacement_template: Some("[PKV_TOKEN]".to_string()),
        enabled: true, deterministic: None,
    }];
    options.stream_sanitization_max_buffer_bytes = 1_048_576;
    options
}

async fn post_json(client: &reqwest::Client, url: &str, payload: &Value) -> reqwest::Response {
    client
        .post(url)
        .header("x-pokrov-api-key", GATEWAY_KEY)
        .header("authorization", "Bearer oauth-overhead")
        .header("chatgpt-account-id", "acct-overhead")
        .json(payload)
        .send()
        .await
        .expect("request should complete")
}

async fn read_stream(
    response: reqwest::Response,
    started: Instant,
) -> (Duration, Duration, String, String) {
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    let mut first_at = None;
    let mut first_type = None;
    while let Some(chunk) = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("stream chunk arrives")
    {
        bytes.extend_from_slice(&chunk.expect("stream chunk succeeds"));
        if first_at.is_none() {
            if let Some(end) = bytes.windows(2).position(|window| window == b"\n\n") {
                let frame = String::from_utf8_lossy(&bytes[..end]);
                let event_type = frame
                    .lines()
                    .find_map(|line| line.strip_prefix("data: "))
                    .and_then(|data| serde_json::from_str::<Value>(data).ok())
                    .and_then(|value| value["type"].as_str().map(str::to_string));
                if let Some(event_type) = event_type {
                    first_at = Some(started.elapsed());
                    first_type = Some(event_type);
                }
            }
        }
    }
    let total = started.elapsed();
    let text = String::from_utf8(bytes).expect("stream bytes are UTF-8");
    (
        first_at.expect("first approved event arrives"),
        total,
        text,
        first_type.expect("first event type"),
    )
}

fn percentile(samples: &mut [Duration], p: usize) -> Duration {
    samples.sort_unstable();
    let index = ((samples.len() - 1) * p) / 100;
    samples[index]
}

fn assert_p95(label: &str, samples: &mut [Duration]) {
    assert!(!samples.is_empty(), "{label} requires measured samples");
    let p95 = percentile(samples, 95);
    eprintln!("codex_native_overhead {label} p95_ms={:.2}", p95.as_secs_f64() * 1000.0);
    assert!(
        p95 <= P95_BUDGET,
        "{label} proxy overhead p95 {p95:?} exceeds {P95_BUDGET:?}"
    );
}

async fn timed_stream(
    client: &reqwest::Client,
    url: &str,
    payload: &Value,
    server: &Server,
) -> (Duration, Duration, String, String) {
    let record_index = server.record_count().await;
    let started = Instant::now();
    let response = post_json(client, url, payload).await;
    assert_eq!(response.status(), StatusCode::OK);
    let (first, total, text, first_type) = read_stream(response, started).await;
    let record = server.wait_record(record_index).await;
    let first_overhead = first.saturating_sub(record.interval.first);
    let completion_overhead = total.saturating_sub(record.interval.total);
    (first_overhead, completion_overhead, text, format!("{first_type}|{}", record.path))
}

#[tokio::test]
async fn codex_native_overhead_json_compact_and_first_event() {
    let provider = start_provider(Duration::from_millis(25), Duration::from_millis(5), false).await;
    let app = Server::start(
        codex_app(overhead_app_options(&provider.base_url)).await,
        Arc::new(AsyncMutex::new(Vec::new())),
    )
    .await;
    let client = reqwest::Client::builder().timeout(Duration::from_secs(5))
        .build().expect("client builds");
    let json_payload = request_payload(false, tool_catalog(4));
    let stream_payload = request_payload(true, tool_catalog(4));
    let responses_url = format!("{}{RESPONSES_PATH}", app.base_url);
    let compact_url = format!("{}{COMPACT_PATH}", app.base_url);
    let mut json_overheads = Vec::new();
    let mut compact_overheads = Vec::new();
    let mut completion_overheads = Vec::new();
    let mut first_overheads = Vec::new();

    for index in 0..(WARMUPS + SAMPLES) {
        for (url, expected_path, overheads) in [
            (&responses_url, "/v1/responses", &mut json_overheads),
            (&compact_url, "/v1/responses/compact", &mut compact_overheads),
        ] {
            let record_index = provider.record_count().await;
            let started = Instant::now();
            let response = post_json(&client, url, &json_payload).await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = response.text().await.expect("JSON body");
            let elapsed = started.elapsed();
            assert!(body.contains(REVERSIBLE_MARKER));
            assert!(!body.contains("__PKV_"));
            let record = provider.wait_record(record_index).await;
            assert_eq!(record.path, expected_path);
            if index >= WARMUPS {
                overheads.push(elapsed.saturating_sub(record.interval.total));
            }
        }
        let (first, completion, text, meta) =
            timed_stream(&client, &responses_url, &stream_payload, &provider).await;
        assert_eq!(meta, "response.created|/v1/responses");
        assert!(text.contains(REVERSIBLE_MARKER));
        assert!(!text.contains("__PKV_"));
        if index >= WARMUPS {
            first_overheads.push(first);
            completion_overheads.push(completion);
        }
    }

    assert_p95("json", &mut json_overheads);
    assert_p95("compact", &mut compact_overheads);
    assert_p95("sse_completion", &mut completion_overheads);
    assert_p95("sse_first_event", &mut first_overheads);
    app.shutdown().await;
    provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_overhead_representative_tools() {
    let provider = start_provider(Duration::from_millis(15), Duration::from_millis(5), true).await;
    let app = Server::start(
        codex_app(overhead_app_options(&provider.base_url)).await,
        Arc::new(AsyncMutex::new(Vec::new())),
    )
    .await;
    let client = reqwest::Client::builder().timeout(Duration::from_secs(5))
        .build().expect("client builds");
    let payload = request_payload(true, tool_catalog(8));
    let url = format!("{}{RESPONSES_PATH}", app.base_url);
    let mut completions = Vec::new();
    let mut first_events = Vec::new();

    for index in 0..(WARMUPS + SAMPLES) {
        let (first, completion, text, meta) =
            timed_stream(&client, &url, &payload, &provider).await;
        assert_eq!(meta, "response.created|/v1/responses");
        assert!(!text.contains("__PKV_"));
        let events = sse_events(&text);
        assert!(events.iter().all(|event| event["type"] != "response.failed"));
        let terminal = events.last().expect("terminal event");
        assert_eq!(terminal["type"], "response.completed");
        let arguments = terminal["response"]["output"][0]["arguments"]
            .as_str()
            .expect("approved arguments");
        let parsed: Value = serde_json::from_str(arguments).expect("valid approved arguments");
        assert_eq!(parsed["query"], Value::String(REVERSIBLE_MARKER.to_string()));
        if index >= WARMUPS {
            first_events.push(first);
            completions.push(completion);
        }
    }

    assert_p95("tools_sse_completion", &mut completions);
    assert_p95("tools_sse_first_event", &mut first_events);
    app.shutdown().await;
    provider.shutdown().await;
}
