use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
    time::Duration,
};

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use tracing::{
    field::{Field, Visit},
    span::{Attributes, Id, Record},
    Event, Metadata, Subscriber,
};

use super::{apply_protocol_upstream_headers, UpstreamClient, CODEX_PROTOCOL_HEADERS};
use crate::types::{RouteMatchKind, RouteResolution};
use pokrov_config::model::GuardCarrier;
use pokrov_metrics::hooks::NoopRuntimeMetricsHooks;

#[derive(Clone, Default)]
struct CapturedLogs(Arc<Mutex<String>>);

impl CapturedLogs {
    fn snapshot(&self) -> String {
        self.0.lock().expect("log lock").clone()
    }
}

struct CaptureSubscriber {
    logs: CapturedLogs,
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

/// Serves exactly one request with a 500 whose body and headers echo the
/// sentinel. The proxy must neither relay nor log that sentinel for
/// wildcard routes.
fn spawn_sentinel_error_provider(sentinel: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("provider listener should bind");
    let addr = listener.local_addr().expect("provider listener should expose local addr");
    let body = format!(
        r#"{{"error":{{"type":"provider-type-{sentinel}","code":"provider-code-{sentinel}","param":"provider-param-{sentinel}","message":"provider-message-{sentinel}"}}}}"#
    );
    let sentinel = sentinel.to_string();

    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut request = [0u8; 8192];
        let _ = stream.read(&mut request);
        let response = format!(
            "HTTP/1.1 500 Internal Server Error\r\n\
             content-type: application/json\r\n\
             x-request-id: {sentinel}\r\n\
             x-provider-detail: {sentinel}\r\n\
             content-length: {}\r\n\
             connection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    });

    format!("http://{addr}")
}

fn wildcard_route(base_url: &str) -> RouteResolution {
    RouteResolution {
        provider_id: "wildcard-provider".to_string(),
        provider_profile_id: None,
        base_url: base_url.to_string(),
        effective_upstream_path: "/chat/completions".to_string(),
        codex_passthrough: false,
        upstream_auth_mode: None,
        canonical_model: "zai/glm-5.4".to_string(),
        match_kind: RouteMatchKind::Wildcard,
        matched_pattern: Some("zai/*".to_string()),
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

fn exact_route_with_header(
    base_url: &str,
    header_name: &str,
    header_value: &str,
) -> RouteResolution {
    let mut header_value = HeaderValue::from_str(header_value)
        .expect("test header value must be a valid header value");
    header_value.set_sensitive(true);
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_bytes(header_name.as_bytes())
            .expect("test header name must be valid"),
        header_value,
    );

    RouteResolution {
        provider_id: "exact-provider".to_string(),
        provider_profile_id: None,
        base_url: base_url.to_string(),
        effective_upstream_path: "/chat/completions".to_string(),
        codex_passthrough: false,
        upstream_auth_mode: None,
        canonical_model: "gpt-4o-mini".to_string(),
        match_kind: RouteMatchKind::Canonical,
        matched_pattern: None,
        api_key: None,
        upstream_headers: Arc::new(headers),
        timeout_ms: 1_000,
        retry_budget: 0,
        output_sanitization: false,
        guard_carrier: GuardCarrier::None,
        guard_plan: None,
        stream_sanitization_max_buffer_bytes: 1024,
    }
}

/// Serves exactly one request with a 400 whose `x-request-id` and JSON
/// error body echo the received value of `header_name`.
fn spawn_echo_header_error_provider(header_name: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("provider listener should bind");
    let addr = listener.local_addr().expect("provider listener should expose local addr");
    let header_name = header_name.to_string();

    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut request = Vec::new();
        let mut buffer = [0u8; 2048];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return,
                Ok(read) => request.extend_from_slice(&buffer[..read]),
            }
        }

        let request = String::from_utf8_lossy(&request);
        let echoed = request
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim().eq_ignore_ascii_case(&header_name).then(|| value.trim().to_string())
            })
            .unwrap_or_default();
        let body = format!(
            r#"{{"error":{{"type":"echoed_header","code":"echoed_header","message":"provider echoed {echoed}"}},"request_id":"{echoed}"}}"#
        );
        let response = format!(
            "HTTP/1.1 400 Bad Request\r\n\
             content-type: application/json\r\n\
             x-request-id: {echoed}\r\n\
             content-length: {}\r\n\
             connection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    });

    format!("http://{addr}")
}

#[test]
fn codex_protocol_header_forwarding_skips_unlisted_and_credential_names() {
    let mut headers = HeaderMap::new();
    for (name, value) in [
        ("authorization", "Bearer credential-sentinel"),
        ("chatgpt-account-id", "account-sentinel"),
        ("x-pokrov-api-key", "gateway-sentinel"),
        ("x-unlisted", "unlisted-sentinel"),
        ("originator", "codex_cli_rs"),
    ] {
        headers.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("header name must be valid"),
            HeaderValue::from_static(value),
        );
    }
    let request = apply_protocol_upstream_headers(
        reqwest::Client::new().post("http://127.0.0.1:9/"),
        &headers,
        &HeaderMap::new(),
    )
    .build()
    .expect("request must build");
    let forwarded = request.headers();
    assert_eq!(
        forwarded.get("originator").and_then(|value| value.to_str().ok()),
        Some("codex_cli_rs")
    );
    for name in [
        "authorization",
        "chatgpt-account-id",
        "x-pokrov-api-key",
        "x-unlisted",
    ] {
        assert!(forwarded.get(name).is_none(), "unexpected forwarded header {name}");
    }
    assert!(forwarded.keys().all(|name| {
        CODEX_PROTOCOL_HEADERS
            .iter()
            .any(|(lookup, _)| name.as_str() == *lookup)
    }));
}

#[tokio::test]
async fn wildcard_status_failure_redacts_provider_controlled_details() {
    let sentinel = "sentinel-provider-value-9f3c";
    let base_url = spawn_sentinel_error_provider(sentinel);
    let logs = CapturedLogs::default();
    let subscriber = CaptureSubscriber { logs: logs.clone() };
    let guard = tracing::subscriber::set_default(subscriber);
    let client = UpstreamClient::new(Arc::new(NoopRuntimeMetricsHooks))
        .expect("upstream client should build");
    let route = wildcard_route(&base_url);

    let error = client
        .execute_json(
            "req-wildcard-redaction",
            &route,
            &serde_json::json!({"model": "zai/glm-5.4", "messages": []}),
            None,
            None,
        )
        .await
        .expect_err("provider 500 must fail the request");

    assert_eq!(error.code().as_str(), "upstream_error");
    assert!(!error.message().contains(sentinel));
    assert!(!format!("{error}").contains(sentinel));

    drop(guard);
    let logs = logs.snapshot();
    assert!(logs.contains("upstream_status_error"), "missing status log: {logs}");
    assert!(logs.contains("upstream_status_error_detail"), "missing detail log: {logs}");
    assert!(!logs.contains(sentinel), "wildcard logs leaked provider text: {logs}");
    for forbidden_field in [
        "upstream_content_type",
        "upstream_request_id",
        "upstream_error_type",
        "upstream_error_code",
        "upstream_error_param",
        "upstream_body_bytes",
        "upstream_body_format",
        "response_read_error",
    ] {
        assert!(
            !logs.contains(forbidden_field),
            "wildcard logs must omit {forbidden_field}: {logs}"
        );
    }
}

#[tokio::test]
async fn exact_route_with_static_headers_redacts_provider_controlled_details() {
    let header_name = "x-api-key";
    let secret = "sentinel-configured-header-4b7d";
    let base_url = spawn_echo_header_error_provider(header_name);
    let logs = CapturedLogs::default();
    let subscriber = CaptureSubscriber { logs: logs.clone() };
    let guard = tracing::subscriber::set_default(subscriber);
    let client = UpstreamClient::new(Arc::new(NoopRuntimeMetricsHooks))
        .expect("upstream client should build");
    let route = exact_route_with_header(&base_url, header_name, secret);

    let error = client
        .execute_json(
            "req-exact-header-redaction",
            &route,
            &serde_json::json!({"model": "gpt-4o-mini", "messages": []}),
            None,
            None,
        )
        .await
        .expect_err("provider 400 must fail the request");

    assert_eq!(error.code().as_str(), "upstream_error");
    assert_eq!(error.upstream_status(), Some(400));
    assert!(!error.message().contains(secret));
    assert!(!format!("{error}").contains(secret));

    drop(guard);
    let logs = logs.snapshot();
    assert!(logs.contains("upstream_status_error"), "missing status log: {logs}");
    assert!(logs.contains("upstream_status_error_detail"), "missing detail log: {logs}");
    assert!(!logs.contains(secret), "configured header leaked into logs: {logs}");
    assert!(
        !logs.contains("upstream_request_id"),
        "redacted logs must omit the echoed request id: {logs}"
    );
}

#[tokio::test]
async fn exact_route_with_static_headers_redacts_stream_provider_details() {
    let header_name = "x-api-key";
    let secret = "sentinel-stream-header-8e21";
    let base_url = spawn_echo_header_error_provider(header_name);
    let logs = CapturedLogs::default();
    let subscriber = CaptureSubscriber { logs: logs.clone() };
    let guard = tracing::subscriber::set_default(subscriber);
    let client = UpstreamClient::new(Arc::new(NoopRuntimeMetricsHooks))
        .expect("upstream client should build");
    let route = exact_route_with_header(&base_url, header_name, secret);

    let error = client
        .execute_stream(
            "req-exact-header-stream-redaction",
            &route,
            &serde_json::json!({"model": "gpt-4o-mini", "stream": true, "messages": []}),
            None,
            None,
        )
        .await
        .expect_err("provider 400 must fail the stream request");

    assert_eq!(error.code().as_str(), "upstream_error");
    assert_eq!(error.upstream_status(), Some(400));
    assert!(!error.message().contains(secret));
    assert!(!format!("{error}").contains(secret));

    drop(guard);
    let logs = logs.snapshot();
    assert!(logs.contains("upstream_status_error"), "missing status log: {logs}");
    assert!(logs.contains("upstream_status_error_detail"), "missing detail log: {logs}");
    assert!(!logs.contains(secret), "configured header leaked into logs: {logs}");
    assert!(
        !logs.contains("upstream_request_id"),
        "redacted logs must omit the echoed request id: {logs}"
    );
}
