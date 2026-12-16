//! Raw TCP provider and logging fixtures for native Codex dispatch tests.

use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
    time::Duration,
};

use http::header::{HeaderMap, HeaderName, HeaderValue};
use pokrov_config::{model::GuardCarrier, UpstreamAuthMode};
use pokrov_metrics::hooks::NoopRuntimeMetricsHooks;
use serde_json::Value;
use tracing::{
    field::{Field, Visit},
    span::{Attributes, Id, Record},
    Event, Metadata, Subscriber,
};

use super::super::UpstreamClient;
use crate::types::{CodexCredentials, RouteMatchKind, RouteResolution};

#[derive(Clone, Default)]
pub(super) struct CapturedLogs(Arc<Mutex<String>>);

impl CapturedLogs {
    pub(super) fn snapshot(&self) -> String {
        self.0.lock().expect("log lock").clone()
    }
}

pub(super) struct CaptureSubscriber {
    pub(super) logs: CapturedLogs,
}

impl Subscriber for CaptureSubscriber {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        struct FieldVisitor<'a>(&'a mut String);

        impl Visit for FieldVisitor<'_> {
            fn record_str(&mut self, field: &Field, value: &str) {
                use std::fmt::Write as _;
                let _ = write!(self.0, " {}={}", field.name(), value);
            }

            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                use std::fmt::Write as _;
                let _ = write!(self.0, " {}={:?}", field.name(), value);
            }
        }

        let mut line = String::new();
        event.record(&mut FieldVisitor(&mut line));
        line.push('\n');
        self.logs.0.lock().expect("log lock").push_str(&line);
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

#[derive(Debug, Clone)]
pub(super) struct CapturedRequest {
    pub(super) method: String,
    pub(super) path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl CapturedRequest {
    pub(super) fn values(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
            .collect()
    }

    pub(super) fn json_body(&self) -> Value {
        serde_json::from_slice(&self.body).expect("captured body should be JSON")
    }
}

#[derive(Debug, Clone)]
pub(super) struct ResponseScript {
    pub(super) status: u16,
    pub(super) reason: &'static str,
    pub(super) headers: Vec<(&'static str, String)>,
    pub(super) body: String,
}

impl ResponseScript {
    pub(super) fn json(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            reason: "OK",
            headers: vec![("content-type", "application/json".to_string())],
            body: body.into(),
        }
    }

    pub(super) fn status(status: u16, reason: &'static str, body: impl Into<String>) -> Self {
        Self {
            status,
            reason,
            headers: vec![("content-type", "application/json".to_string())],
            body: body.into(),
        }
    }

    pub(super) fn with_header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    fn encode(&self) -> Vec<u8> {
        let mut head = format!(
            "HTTP/1.1 {} {}\r\ncontent-length: {}\r\nconnection: close\r\n",
            self.status,
            self.reason,
            self.body.len()
        );
        for (name, value) in &self.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        let mut bytes = head.into_bytes();
        bytes.extend_from_slice(self.body.as_bytes());
        bytes
    }
}

pub(super) struct ScriptedProvider {
    pub(super) base_url: String,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
}

impl ScriptedProvider {
    pub(super) fn requests(&self) -> Vec<CapturedRequest> {
        self.requests.lock().expect("request capture lock").clone()
    }

    pub(super) fn request_count(&self) -> usize {
        self.requests.lock().expect("request capture lock").len()
    }
}

pub(super) fn spawn_scripted_provider(scripts: Vec<ResponseScript>) -> ScriptedProvider {
    let listener = TcpListener::bind("127.0.0.1:0").expect("provider listener should bind");
    let addr = listener.local_addr().expect("provider listener should expose local addr");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);

    std::thread::spawn(move || {
        for script in scripts {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let Some(request) = read_http_request(&mut stream) else {
                return;
            };
            captured.lock().expect("request capture lock").push(request);
            let _ = stream.write_all(&script.encode());
            let _ = stream.flush();
        }
    });

    ScriptedProvider { base_url: format!("http://{addr}"), requests }
}

fn read_http_request(stream: &mut std::net::TcpStream) -> Option<CapturedRequest> {
    let mut raw = Vec::new();
    let mut buffer = [0u8; 4096];
    while !raw.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            return None;
        }
        raw.extend_from_slice(&buffer[..read]);
    }

    let header_end = raw.windows(4).position(|window| window == b"\r\n\r\n")? + 4;
    let header_text = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next()?.to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines.filter(|line| !line.is_empty()) {
        let (name, value) = line.split_once(':')?;
        if name.trim().eq_ignore_ascii_case("content-length") {
            content_length = value.trim().parse().unwrap_or(0);
        }
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }

    let mut body = raw[header_end..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&buffer[..read]);
    }

    let mut request_parts = request_line.split(' ');
    let method = request_parts.next()?;
    let path = request_parts.next()?;
    Some(CapturedRequest { method: method.to_string(), path: path.to_string(), headers, body })
}

pub(super) fn codex_headers(corporate: &str, extra: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in [("x-upstream-api-key", corporate), ("x-static-extra", extra)] {
        let mut value = HeaderValue::from_str(value).expect("test header value should be valid");
        value.set_sensitive(true);
        headers.insert(HeaderName::from_static(name), value);
    }
    headers
}

pub(super) fn codex_route(
    base_url: &str,
    upstream_path: &str,
    retry_budget: u8,
    headers: HeaderMap,
) -> RouteResolution {
    RouteResolution {
        provider_id: "codex-native-provider".to_string(),
        provider_profile_id: None,
        base_url: base_url.to_string(),
        effective_upstream_path: upstream_path.to_string(),
        codex_passthrough: true,
        upstream_auth_mode: Some(UpstreamAuthMode::Passthrough),
        canonical_model: "gpt-5.4".to_string(),
        match_kind: RouteMatchKind::Canonical,
        matched_pattern: None,
        api_key: None,
        upstream_headers: Arc::new(headers),
        timeout_ms: 1_000,
        retry_budget,
        output_sanitization: true,
        guard_carrier: GuardCarrier::None,
        guard_plan: None,
        stream_sanitization_max_buffer_bytes: 1024,
    }
}

#[cfg(feature = "llm_payload_trace")]
pub(super) fn ordinary_route(base_url: &str) -> RouteResolution {
    RouteResolution {
        provider_id: "ordinary-provider".to_string(),
        provider_profile_id: None,
        base_url: base_url.to_string(),
        effective_upstream_path: "/chat/completions".to_string(),
        codex_passthrough: false,
        upstream_auth_mode: None,
        canonical_model: "gpt-4o-mini".to_string(),
        match_kind: RouteMatchKind::Canonical,
        matched_pattern: None,
        api_key: None,
        upstream_headers: Arc::new(HeaderMap::new()),
        timeout_ms: 1_000,
        retry_budget: 0,
        output_sanitization: false,
        guard_carrier: GuardCarrier::None,
        guard_plan: None,
        stream_sanitization_max_buffer_bytes: 1024,
    }
}

pub(super) fn credentials(bearer: &str, account: &str) -> CodexCredentials {
    CodexCredentials::new(
        bearer.to_string(),
        HeaderValue::from_str(account).expect("account header value should be valid"),
    )
}

pub(super) fn upstream_client() -> UpstreamClient {
    UpstreamClient::new(Arc::new(NoopRuntimeMetricsHooks)).expect("upstream client should build")
}
