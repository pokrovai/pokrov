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
    http::{header, HeaderMap, HeaderValue, StatusCode},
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
    state.hits.fetch_add(1, Ordering::Relaxed);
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
            (StatusCode::from_u16(status).unwrap_or(StatusCode::OK), Json(body.clone()))
                .into_response()
        }
        MockProviderMode::Sse { status, ref body } => {
            let mut response = axum::response::Response::new(Body::from(body.clone()));
            *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("text/event-stream"),
            );
            response
        }
        MockProviderMode::SseChunked { status, ref chunks, delay_ms } => {
            let chunks = chunks.clone();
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
        MockProviderMode::SseAbort { status, ref chunks, delay_ms } => {
            let chunks = chunks.clone();
            let data = futures_util::stream::iter(
                chunks.into_iter().map(|chunk| Ok::<_, std::io::Error>(bytes::Bytes::from(chunk))),
            );
            // A body-stream error makes hyper abort the chunked response
            // without a terminating chunk — the proxy sees a stream error. The
            // delay lets headers and the first chunk flush to the client first.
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

/// Installs one process-wide JSON log capture for this test binary and returns
/// its shared buffer. Later calls return the same buffer; the subscriber is
/// installed once because tracing allows only one global default.
pub fn install_global_log_capture() -> Arc<Mutex<Vec<u8>>> {
    static BUFFER: LazyLock<Arc<Mutex<Vec<u8>>>> = LazyLock::new(|| {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let writer = CaptureWriter { buffer: Arc::clone(&buffer) };
        let subscriber = pokrov_runtime::observability::json_subscriber_with_writer("info", writer);
        let _ = tracing::subscriber::set_global_default(subscriber);
        buffer
    });

    Arc::clone(&BUFFER)
}

pub fn captured_logs(buffer: &Arc<Mutex<Vec<u8>>>) -> String {
    let bytes = buffer.lock().expect("log capture lock").clone();
    String::from_utf8(bytes).expect("captured logs should be utf-8")
}

struct CaptureWriter {
    buffer: Arc<Mutex<Vec<u8>>>,
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureWriter {
    type Writer = CaptureGuard;

    fn make_writer(&'a self) -> Self::Writer {
        CaptureGuard { buffer: Arc::clone(&self.buffer) }
    }
}

struct CaptureGuard {
    buffer: Arc<Mutex<Vec<u8>>>,
}

impl Write for CaptureGuard {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.buffer.lock().expect("log capture lock").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
