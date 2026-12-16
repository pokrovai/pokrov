use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

use axum::{
    body::{Body, Bytes},
    extract::State,
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::{
    net::TcpListener,
    sync::{oneshot, Mutex as AsyncMutex, Semaphore},
};

#[derive(Clone)]
pub enum CodexProviderResponse {
    Json {
        status: u16,
        body: Value,
    },
    JsonWithHeaders {
        status: u16,
        headers: Vec<(String, String)>,
        body: Value,
    },
    RawWithHeaders {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    },
    GatedSse {
        head: String,
        tail: String,
    },
    SseChunks {
        chunks: Vec<String>,
        abort: bool,
    },
    SseChunksWithHeaders {
        chunks: Vec<String>,
        headers: Vec<(String, String)>,
    },
    // Event-stream chunks served without a Content-Type header, as emitted by
    // upstreams behind reverse proxies that strip the media type.
    UnlabeledSse {
        chunks: Vec<String>,
    },
    GatedAbort {
        head: String,
    },
    EchoToken {
        id: String,
        object: String,
    },
    Redirect {
        location: String,
    },
}

#[derive(Debug, Clone)]
pub struct CapturedCodexRequest {
    pub method: String,
    pub path: String,
    headers: BTreeMap<String, Vec<String>>,
    body: Value,
}

impl CapturedCodexRequest {
    /// Returns every captured value for one selected header name.
    pub fn values(&self, name: &str) -> Vec<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(|values| values.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }

    /// Returns the parsed request body captured from the mock provider.
    pub fn json_body(&self) -> &Value {
        &self.body
    }

    /// Reports whether any captured header carries the exact value.
    pub fn contains_value(&self, value: &str) -> bool {
        self.headers.values().flatten().any(|existing| existing == value)
    }
}

#[derive(Clone)]
struct CodexMockState {
    responses: Arc<AsyncMutex<VecDeque<CodexProviderResponse>>>,
    captured: Arc<AsyncMutex<Vec<CapturedCodexRequest>>>,
    hits: Arc<AtomicUsize>,
    redirect_hits: Arc<AtomicUsize>,
    stream_drops: Arc<AtomicUsize>,
    gate: Arc<Semaphore>,
}

pub struct CodexProviderHandle {
    pub base_url: String,
    captured: Arc<AsyncMutex<Vec<CapturedCodexRequest>>>,
    hits: Arc<AtomicUsize>,
    redirect_hits: Arc<AtomicUsize>,
    stream_drops: Arc<AtomicUsize>,
    gate: Arc<Semaphore>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl CodexProviderHandle {
    /// Number of provider requests received across all mock endpoints.
    pub fn request_count(&self) -> usize {
        self.hits.load(Ordering::Relaxed)
    }

    /// Number of requests reaching the redirect target endpoint.
    pub fn redirect_target_request_count(&self) -> usize {
        self.redirect_hits.load(Ordering::Relaxed)
    }

    /// Number of mock response streams observed as dropped.
    pub fn stream_drop_count(&self) -> usize {
        self.stream_drops.load(Ordering::SeqCst)
    }

    /// Returns the captured provider requests in arrival order.
    pub async fn captured_requests(&self) -> Vec<CapturedCodexRequest> {
        self.captured.lock().await.clone()
    }

    /// Releases one gated SSE response tail.
    pub fn release_stream(&self) {
        self.gate.add_permits(1);
    }

    /// Stops the mock provider task.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = self.task.await;
    }
}

/// Starts an Axum loopback mock provider serving native Codex routes.
pub async fn start_codex_provider(responses: Vec<CodexProviderResponse>) -> CodexProviderHandle {
    let captured = Arc::new(AsyncMutex::new(Vec::new()));
    let hits = Arc::new(AtomicUsize::new(0));
    let redirect_hits = Arc::new(AtomicUsize::new(0));
    let stream_drops = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(Semaphore::new(0));
    let state = CodexMockState {
        responses: Arc::new(AsyncMutex::new(VecDeque::from(responses))),
        captured: captured.clone(),
        hits: hits.clone(),
        redirect_hits: redirect_hits.clone(),
        stream_drops: stream_drops.clone(),
        gate: gate.clone(),
    };

    let app = Router::new()
        .route("/v1/responses", post(mock_responses))
        .route("/v1/responses/compact", post(mock_compact))
        .route("/v1/redirect-target", post(mock_redirect_target))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("mock provider bind");
    let addr = listener.local_addr().expect("mock provider local addr");
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let server = axum::serve(listener, app).with_graceful_shutdown(async {
            let _ = shutdown_rx.await;
        });
        let _ = server.await;
    });

    CodexProviderHandle {
        base_url: format!("http://{addr}/v1"),
        captured,
        hits,
        redirect_hits,
        stream_drops,
        gate,
        shutdown_tx: Some(shutdown_tx),
        task,
    }
}

async fn mock_responses(
    State(state): State<CodexMockState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    dispatch_codex(state, "/v1/responses", headers, body).await
}

async fn mock_compact(
    State(state): State<CodexMockState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    dispatch_codex(state, "/v1/responses/compact", headers, body).await
}

async fn mock_redirect_target(State(state): State<CodexMockState>) -> impl IntoResponse {
    state.redirect_hits.fetch_add(1, Ordering::Relaxed);
    Json(json!({"ok": true}))
}

async fn dispatch_codex(
    state: CodexMockState,
    path: &str,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    state.hits.fetch_add(1, Ordering::Relaxed);
    let parsed = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let token = extract_reversible_token(&parsed);
    let captured = CapturedCodexRequest {
        method: "POST".to_string(),
        path: path.to_string(),
        headers: capture_selected_headers(&headers),
        body: parsed,
    };
    state.captured.lock().await.push(captured);
    let response = state.responses.lock().await.pop_front().unwrap_or_else(|| {
        CodexProviderResponse::Json {
            status: 500,
            body: json!({"error": {"message": "codex provider script exhausted"}}),
        }
    });
    respond(state, response, token)
}

fn extract_reversible_token(body: &Value) -> Option<String> {
    let text = serde_json::to_string(body).ok()?;
    let start = text.find("__PKV_")?;
    let rest = &text[start + "__PKV_".len()..];
    let end = rest.find("__")?;
    Some(text[start..start + "__PKV_".len() + end + 2].to_string())
}

fn capture_selected_headers(headers: &HeaderMap) -> BTreeMap<String, Vec<String>> {
    let mut selected = BTreeMap::new();
    for name in headers.keys() {
        let values: Vec<String> = headers
            .get_all(name)
            .iter()
            .filter_map(|value| value.to_str().ok().map(str::to_string))
            .collect();
        if !values.is_empty() {
            selected.insert(name.as_str().to_string(), values);
        }
    }
    selected
}

struct DropCounter(Arc<AtomicUsize>);

impl Drop for DropCounter {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn sse_response(body: Body) -> Response {
    let mut out = Response::new(body);
    *out.status_mut() = StatusCode::OK;
    out.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    out
}

fn attach_headers(response: &mut Response, headers: Vec<(String, String)>) {
    for (name, value) in headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            response.headers_mut().insert(name, value);
        }
    }
}

fn respond(
    state: CodexMockState,
    response: CodexProviderResponse,
    token: Option<String>,
) -> Response {
    let stream_drops = state.stream_drops.clone();
    match response {
        CodexProviderResponse::Json { status, body } => (
            StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(body),
        )
            .into_response(),
        CodexProviderResponse::JsonWithHeaders { status, headers, body } => {
            let mut out = Json(body).into_response();
            *out.status_mut() =
                StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            attach_headers(&mut out, headers);
            out
        }
        CodexProviderResponse::RawWithHeaders { status, headers, body } => {
            let mut out = Response::new(Body::from(body));
            *out.status_mut() =
                StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            attach_headers(&mut out, headers);
            out
        }
        CodexProviderResponse::GatedSse { head, tail } => {
            let gate = state.gate.clone();
            let guard = DropCounter(stream_drops);
            let first = futures_util::stream::once(async move {
                Ok::<Bytes, std::io::Error>(Bytes::from(head))
            });
            let second = futures_util::stream::once(async move {
                let _guard = guard;
                match gate.acquire().await {
                    Ok(permit) => {
                        permit.forget();
                        Ok(Bytes::from(tail))
                    }
                    Err(_) => Ok(Bytes::new()),
                }
            });
            sse_response(Body::from_stream(first.chain(second)))
        }
        CodexProviderResponse::SseChunks { chunks, abort } => {
            let guard = DropCounter(stream_drops);
            let mut items: VecDeque<Result<Bytes, std::io::Error>> =
                chunks.into_iter().map(|chunk| Ok(Bytes::from(chunk))).collect();
            if abort {
                items.push_back(Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "mock stream abort",
                )));
            }
            let stream = futures_util::stream::unfold(
                (items, guard),
                |(mut items, guard)| async move {
                    items.pop_front().map(|item| (item, (items, guard)))
                },
            );
            sse_response(Body::from_stream(stream))
        }
        CodexProviderResponse::SseChunksWithHeaders { chunks, headers } => {
            let guard = DropCounter(stream_drops);
            let items: VecDeque<Result<Bytes, std::io::Error>> =
                chunks.into_iter().map(|chunk| Ok(Bytes::from(chunk))).collect();
            let stream = futures_util::stream::unfold(
                (items, guard),
                |(mut items, guard)| async move {
                    items.pop_front().map(|item| (item, (items, guard)))
                },
            );
            let mut out = sse_response(Body::from_stream(stream));
            attach_headers(&mut out, headers);
            out
        }
        CodexProviderResponse::UnlabeledSse { chunks } => {
            let guard = DropCounter(stream_drops);
            let items: VecDeque<Result<Bytes, std::io::Error>> =
                chunks.into_iter().map(|chunk| Ok(Bytes::from(chunk))).collect();
            let stream = futures_util::stream::unfold(
                (items, guard),
                |(mut items, guard)| async move {
                    items.pop_front().map(|item| (item, (items, guard)))
                },
            );
            Response::new(Body::from_stream(stream))
        }
        CodexProviderResponse::GatedAbort { head } => {
            let gate = state.gate.clone();
            let guard = DropCounter(stream_drops);
            let first = futures_util::stream::once(async move {
                Ok::<Bytes, std::io::Error>(Bytes::from(head))
            });
            let second = futures_util::stream::once(async move {
                let _guard = guard;
                if let Ok(permit) = gate.acquire().await {
                    permit.forget();
                }
                Err::<Bytes, std::io::Error>(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "mock stream aborted",
                ))
            });
            sse_response(Body::from_stream(first.chain(second)))
        }
        CodexProviderResponse::EchoToken { id, object } => {
            let token = token.unwrap_or_default();
            let arguments = json!({
                "token": token,
                "escaped": format!("quote\"{token}")
            });
            Json(json!({
                "id": id,
                "object": object,
                "status": "completed",
                "output": [
                    {
                        "id": "msg_1",
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": format!("reply for {token}")}]
                    },
                    {
                        "id": "fc_1",
                        "type": "function_call",
                        "call_id": "call_1",
                        "name": "lookup",
                        "arguments": serde_json::to_string(&arguments).expect("arguments serialize")
                    }
                ]
            }))
            .into_response()
        }
        CodexProviderResponse::Redirect { location } => {
            let mut out = Response::new(Body::from("redirect-body-must-not-be-relayed"));
            *out.status_mut() = StatusCode::TEMPORARY_REDIRECT;
            if let Ok(value) = HeaderValue::from_str(&location) {
                out.headers_mut().insert(header::LOCATION, value);
            }
            out
        }
    }
}
