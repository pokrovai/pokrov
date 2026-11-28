use std::{
    io::{self, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, LazyLock, Mutex,
    },
};

use axum::{
    body::Body,
    extract::State,
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::IntoResponse,
    routing::post,
    Json, Router,
};
use futures_util::StreamExt;
use serde_json::Value;
use tempfile::NamedTempFile;
use tokio::{
    net::TcpListener,
    sync::{oneshot, Mutex as AsyncMutex},
};

#[path = "prompt_guard_test_support.rs"]
mod prompt_guard_test_support;

pub use prompt_guard_test_support::{
    fixed_chat_completion_body, guard_dispatch_events, metrics_body, prompt_guard_dispatch_counts,
    prompt_guard_dispatch_metric_lines, MockProviderStep, MockProviderStepBody,
};

#[derive(Clone)]
struct MockState {
    mode: MockProviderMode,
    requests: Arc<AsyncMutex<Vec<CapturedChatRequest>>>,
    hits: Arc<AtomicUsize>,
    redirect_target_hits: Arc<AtomicUsize>,
}

#[derive(Debug, Clone)]
pub enum MockProviderMode {
    Json {
        status: u16,
        body: Value,
    },
    Sse {
        status: u16,
        body: String,
    },
    /// Emits the response as separate HTTP chunks with an inter-chunk delay,
    /// so stream-boundary behavior (e.g. tokens split mid-chunk) is
    /// exercised deterministically.
    SseChunked {
        status: u16,
        chunks: Vec<String>,
        delay_ms: u64,
    },
    /// Streams the given chunks and then fails the response body mid-flight
    /// so the client observes a truncated stream; exercises upstream-error
    /// tail flushing on the passthrough path. `delay_ms` separates the last
    /// data chunk from the error so response headers reliably flush first.
    SseAbort {
        status: u16,
        chunks: Vec<String>,
        delay_ms: u64,
    },
    /// Consumes one step per received request in order, so retry and
    /// rejection sequences are deterministic. Steps are indexed by the
    /// pre-increment hit counter; a request beyond the script receives a
    /// bounded `500` exhaustion response.
    Scripted {
        steps: Vec<MockProviderStep>,
    },
    /// Returns the last user message content as the assistant content so tests
    /// can assert on the exact upstream view of a request payload.
    EchoJson {
        status: u16,
    },
    /// Echoes the received `authorization` and `x-api-key` values back in a
    /// 200 JSON or SSE body so tests can verify credential redaction.
    EchoAuth {
        status: u16,
        stream: bool,
    },
    /// Returns an error whose `x-request-id` header and JSON body echo the
    /// received value of the named request header. Tests use this to prove
    /// provider-controlled diagnostics never relay a secret-backed header.
    EchoHeaderError {
        status: u16,
        header_name: String,
    },
    /// Returns a redirect status with an optional `Location` header. The body
    /// is a marker so tests can prove the proxy never relays redirect content.
    Redirect {
        status: u16,
        location: Option<String>,
    },
}

pub struct MockProviderHandle {
    pub base_url: String,
    requests: Arc<AsyncMutex<Vec<CapturedChatRequest>>>,
    hits: Arc<AtomicUsize>,
    redirect_target_hits: Arc<AtomicUsize>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl MockProviderHandle {
    pub fn request_count(&self) -> usize {
        self.hits.load(Ordering::Relaxed)
    }

    /// Hits on the distinct same-origin redirect-target path.
    pub fn redirect_target_request_count(&self) -> usize {
        self.redirect_target_hits.load(Ordering::Relaxed)
    }

    pub async fn captured_requests(&self) -> Vec<Value> {
        self.requests.lock().await.iter().map(|request| request.body.clone()).collect()
    }

    pub async fn captured_authorization_headers(&self) -> Vec<Option<String>> {
        self.requests.lock().await.iter().map(|request| request.authorization.clone()).collect()
    }

    pub async fn captured_x_api_key_headers(&self) -> Vec<Option<String>> {
        self.requests.lock().await.iter().map(|request| request.x_api_key.clone()).collect()
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = self.task.await;
    }
}

pub async fn start_mock_provider(mode: MockProviderMode) -> MockProviderHandle {
    let requests = Arc::new(AsyncMutex::new(Vec::<CapturedChatRequest>::new()));
    let hits = Arc::new(AtomicUsize::new(0));
    let redirect_target_hits = Arc::new(AtomicUsize::new(0));
    let state = MockState {
        mode,
        requests: requests.clone(),
        hits: hits.clone(),
        redirect_target_hits: redirect_target_hits.clone(),
    };

    let app = Router::new()
        .route("/v1/chat/completions", post(mock_chat_completions))
        .route("/v1/redirect-target", post(mock_redirect_target))
        .with_state(state);

    let listener =
        TcpListener::bind("127.0.0.1:0").await.expect("mock provider listener should bind");
    let addr = listener.local_addr().expect("mock provider listener should expose local addr");

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let server = axum::serve(listener, app).with_graceful_shutdown(async {
            let _ = shutdown_rx.await;
        });
        let _ = server.await;
    });

    MockProviderHandle {
        base_url: format!("http://{addr}/v1"),
        requests,
        hits,
        redirect_target_hits,
        shutdown_tx: Some(shutdown_tx),
        task,
    }
}

async fn mock_redirect_target(State(state): State<MockState>) -> impl IntoResponse {
    state.redirect_target_hits.fetch_add(1, Ordering::Relaxed);
    (StatusCode::OK, Json(serde_json::json!({"ok": true})))
}

async fn mock_chat_completions(
    State(state): State<MockState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let echo_body = body.clone();
    let attempt = state.hits.fetch_add(1, Ordering::Relaxed);
    state.requests.lock().await.push(CapturedChatRequest {
        body,
        authorization: headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
        x_api_key: headers
            .get("x-api-key")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
    });

    match state.mode {
        MockProviderMode::Json { status, ref body } => {
            json_http_response(status, body.clone())
        }
        MockProviderMode::Sse { status, ref body } => {
            sse_http_response(status, body.clone())
        }
        MockProviderMode::SseChunked { status, ref chunks, delay_ms } => {
            sse_chunked_http_response(status, chunks.clone(), delay_ms)
        }
        MockProviderMode::SseAbort { status, ref chunks, delay_ms } => {
            sse_abort_http_response(status, chunks.clone(), delay_ms)
        }
        MockProviderMode::Scripted { ref steps } => {
            let Some(step) = steps.get(attempt) else {
                // An unexpected extra attempt is visible to the test instead
                // of silently reusing the last step.
                return json_http_response(
                    500,
                    serde_json::json!({
                        "error": {
                            "type": "mock_script_exhausted",
                            "message": format!(
                                "scripted provider has no step for attempt {attempt}"
                            )
                        }
                    }),
                );
            };
            let mut response = match &step.body {
                MockProviderStepBody::Json(body) => {
                    json_http_response(step.status, body.clone())
                }
                MockProviderStepBody::Sse(body) => sse_http_response(step.status, body.clone()),
                MockProviderStepBody::SseChunked { chunks, delay_ms } => {
                    sse_chunked_http_response(step.status, chunks.clone(), *delay_ms)
                }
                MockProviderStepBody::SseAbort { chunks, delay_ms } => {
                    sse_abort_http_response(step.status, chunks.clone(), *delay_ms)
                }
            };
            apply_scripted_headers(&mut response, &step.headers);
            response
        }
        MockProviderMode::EchoJson { status } => {
            let content = last_user_message_text(&echo_body).unwrap_or_default();
            let model = echo_body.get("model").and_then(Value::as_str).unwrap_or("mock-model");
            (
                StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
                Json(serde_json::json!({
                    "id": "chatcmpl-echo",
                    "object": "chat.completion",
                    "created": 1,
                    "model": model,
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": content},
                        "finish_reason": "stop"
                    }]
                })),
            )
                .into_response()
        }
        MockProviderMode::EchoAuth { status, stream } => {
            let authorization = headers
                .get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            let x_api_key = headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            let echoed = format!("authorization={authorization};x-api-key={x_api_key}");

            if stream {
                let event = serde_json::json!({
                    "choices": [{"index": 0, "delta": {"content": echoed}}]
                });
                let body = format!("data: {event}\n\ndata: [DONE]\n\n");
                let mut response = axum::response::Response::new(Body::from(body));
                *response.status_mut() =
                    StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
                response.headers_mut().insert(
                    header::CONTENT_TYPE,
                    header::HeaderValue::from_static("text/event-stream"),
                );
                response
            } else {
                (
                    StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
                    Json(serde_json::json!({
                        "id": "chatcmpl-echo-auth",
                        "object": "chat.completion",
                        "created": 1,
                        "model": echo_body
                            .get("model")
                            .and_then(Value::as_str)
                            .unwrap_or("mock-model"),
                        "choices": [{
                            "index": 0,
                            "message": {"role": "assistant", "content": echoed},
                            "finish_reason": "stop"
                        }]
                    })),
                )
                    .into_response()
            }
        }
        MockProviderMode::EchoHeaderError { status, ref header_name } => {
            let echoed = headers
                .get(header_name.as_str())
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();
            let body = serde_json::json!({
                "error": {
                    "type": "echoed_header",
                    "code": "echoed_header",
                    "message": format!("provider echoed {echoed}")
                },
                "request_id": echoed,
            });
            let mut response = axum::response::Response::new(Body::from(body.to_string()));
            *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("application/json"),
            );
            response.headers_mut().insert(
                "x-request-id",
                HeaderValue::from_str(&echoed)
                    .expect("echoed header value must be a valid header value"),
            );
            response
        }
        MockProviderMode::Redirect { status, ref location } => {
            let mut response = axum::response::Response::new(Body::from(
                "redirect-body-must-not-be-relayed",
            ));
            *response.status_mut() =
                StatusCode::from_u16(status).unwrap_or(StatusCode::FOUND);
            if let Some(location) = location {
                response.headers_mut().insert(
                    header::LOCATION,
                    header::HeaderValue::from_str(location)
                        .expect("mock redirect location must be a valid header value"),
                );
            }
            response
        }
    }
}

fn json_http_response(status: u16, body: Value) -> axum::response::Response {
    (StatusCode::from_u16(status).unwrap_or(StatusCode::OK), Json(body)).into_response()
}

fn sse_http_response(status: u16, body: String) -> axum::response::Response {
    let mut response = axum::response::Response::new(Body::from(body));
    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/event-stream"),
    );
    response
}

fn sse_chunked_http_response(
    status: u16,
    chunks: Vec<String>,
    delay_ms: u64,
) -> axum::response::Response {
    let stream = futures_util::stream::iter(chunks.into_iter().enumerate()).then(
        move |(index, chunk)| async move {
            if index > 0 && delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }
            Ok::<_, std::io::Error>(bytes::Bytes::from(chunk))
        },
    );
    let mut response = axum::response::Response::new(Body::from_stream(stream));
    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/event-stream"),
    );
    response
}

fn sse_abort_http_response(
    status: u16,
    chunks: Vec<String>,
    delay_ms: u64,
) -> axum::response::Response {
    let data = futures_util::stream::iter(
        chunks.into_iter().map(|chunk| Ok::<_, std::io::Error>(bytes::Bytes::from(chunk))),
    );
    // A body-stream error makes hyper abort the chunked response without a
    // terminating chunk — the proxy sees a stream error. The delay lets
    // headers and the first chunk flush to the client first.
    let stream = data.chain(futures_util::stream::once(async move {
        if delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        }
        Err::<bytes::Bytes, _>(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "mock upstream abort",
        ))
    }));
    let mut response = axum::response::Response::new(Body::from_stream(stream));
    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/event-stream"),
    );
    response
}

fn apply_scripted_headers(
    response: &mut axum::response::Response,
    headers: &[(String, String)],
) {
    for (name, value) in headers {
        response.headers_mut().insert(
            HeaderName::from_bytes(name.as_bytes())
                .unwrap_or_else(|error| panic!("invalid scripted header name {name:?}: {error}")),
            HeaderValue::from_str(value)
                .unwrap_or_else(|error| panic!("invalid scripted header value: {error}")),
        );
    }
}

fn last_user_message_text(body: &Value) -> Option<&str> {
    let messages = body.get("messages")?.as_array()?;
    messages.iter().rev().find_map(|message| {
        if message.get("role").and_then(Value::as_str) != Some("user") {
            return None;
        }
        message.get("content").and_then(Value::as_str)
    })
}

#[derive(Debug, Clone)]
struct CapturedChatRequest {
    body: Value,
    authorization: Option<String>,
    x_api_key: Option<String>,
}

pub fn write_key_file(value: &str) -> PathBuf {
    let mut file = NamedTempFile::new().expect("key file should be created");
    file.write_all(value.as_bytes()).expect("key file should be written");
    file.into_temp_path().keep().expect("key file path should persist")
}

pub fn write_runtime_config(content: &str) -> PathBuf {
    let mut file = NamedTempFile::new().expect("config file should be created");
    file.write_all(content.as_bytes()).expect("config file should be written");
    file.into_temp_path().keep().expect("config file path should persist")
}

type CaptureBuffers = Arc<Mutex<Vec<Arc<Mutex<Vec<u8>>>>>>;

fn capture_buffers() -> &'static CaptureBuffers {
    static BUFFERS: LazyLock<CaptureBuffers> =
        LazyLock::new(|| Arc::new(Mutex::new(Vec::new())));
    &BUFFERS
}

static CAPTURE_INIT: LazyLock<()> = LazyLock::new(|| {
    let writer = CaptureWriter { buffers: Arc::clone(capture_buffers()) };
    let subscriber = pokrov_runtime::observability::json_subscriber_with_writer("info", writer);
    if let Err(error) = tracing::subscriber::set_global_default(subscriber) {
        panic!(
            "failed to install the process-wide test log capture subscriber: {error}; a non-test global subscriber was installed earlier"
        );
    }
});

/// Installs the process-wide fan-out capture subscriber without registering a
/// buffer.
///
/// Call this before any in-process production observability initializer so the
/// test subscriber deterministically wins. Concurrent first calls share one
/// initialization; once installed, later calls are no-ops.
pub fn ensure_global_log_capture_installed() {
    let _ = &*CAPTURE_INIT;
}

/// Installs the process-wide JSON log capture subscriber and registers a fresh
/// buffer for this call.
///
/// The subscriber fans every later event out to all registered buffers, so a
/// test sees the events it triggers regardless of which test installed the
/// global subscriber first. Callers keep per-request filtering. Installation
/// is attempted once; a pre-existing non-test subscriber is reported instead
/// of returning a buffer that would silently stay empty.
pub fn install_global_log_capture() -> Arc<Mutex<Vec<u8>>> {
    ensure_global_log_capture_installed();

    let buffer = Arc::new(Mutex::new(Vec::new()));
    capture_buffers()
        .lock()
        .expect("log capture registry lock")
        .push(Arc::clone(&buffer));
    buffer
}

pub fn captured_logs(buffer: &Arc<Mutex<Vec<u8>>>) -> String {
    let bytes = buffer.lock().expect("log capture lock").clone();
    String::from_utf8(bytes).expect("captured logs should be utf-8")
}

struct CaptureWriter {
    buffers: CaptureBuffers,
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureWriter {
    type Writer = CaptureGuard;

    fn make_writer(&'a self) -> Self::Writer {
        CaptureGuard { buffers: Arc::clone(&self.buffers) }
    }
}

struct CaptureGuard {
    buffers: CaptureBuffers,
}

impl Write for CaptureGuard {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // Lock order is always registry first, then each buffer. No caller
        // acquires a per-buffer lock before the registry, so this cannot
        // invert with registration or `captured_logs`.
        let buffers = self.buffers.lock().expect("log capture registry lock");
        for buffer in buffers.iter() {
            buffer.lock().expect("log capture lock").extend_from_slice(bytes);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
