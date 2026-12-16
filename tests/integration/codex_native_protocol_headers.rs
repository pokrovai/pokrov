use std::{collections::BTreeMap, sync::Arc};

use axum::{
    body::Body,
    http::{header, HeaderMap, HeaderName, HeaderValue, Request, StatusCode},
    Router,
};
use pokrov_config::{model::LlmConfig, UpstreamAuthMode};
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};

use crate::codex_test_support::{
    codex_app, codex_app_with_config, codex_request, read_data_stream, response_json, send_router,
    start_codex_provider, CapturedCodexRequest, CodexAppOptions, CodexProviderResponse,
    COMPACT_PATH, CORPORATE_SECRET, GATEWAY_KEY, NATIVE_MODEL, RESPONSES_PATH,
};

const POOL_KEY: &str = "protocol-pool-key-sentinel";
const STATIC_UA_VALUE: &str = "configured-user-agent-sentinel/9.9";
const STATIC_TURN_VALUE: &str = "configured-turn-state-sentinel";

const PROTOCOL_HEADERS: [(&str, &str); 12] = [
    ("OpenAI-Beta", "responses=experimental"),
    ("Originator", "codex_cli_rs"),
    ("User-Agent", "codex_cli_rs/0.1"),
    ("Version", "0.99.0"),
    ("session_id", "session-protocol-alpha"),
    ("conversation_id", "conversation-protocol-beta"),
    ("X-Codex-Turn-State", "turn-state-gamma"),
    ("X-Codex-Turn-Metadata", "turn-metadata-delta"),
    ("X-Codex-Window-Id", "window-epsilon"),
    ("X-Codex-Beta-Features", "beta-one,beta-two"),
    ("X-Codex-Routing-Hint", "routing-hint-zeta"),
    ("X-Client-Request-Id", "client-request-eta"),
];

fn assert_protocol_forwarded(request: &CapturedCodexRequest) {
    for (name, value) in PROTOCOL_HEADERS {
        let lower = name.to_ascii_lowercase();
        assert_eq!(request.values(&lower), vec![value], "missing forwarded header {name}");
    }
}

fn sse_completed(id: &str) -> String {
    use crate::codex_test_support::{sse_created, sse_event_frame};
    let mut out = sse_created(1, id);
    out.push_str(&sse_event_frame(
        "response.completed",
        json!({
            "sequence_number": 2,
            "response": {"id": id, "object": "response", "status": "completed", "output": []}
        }),
    ));
    out
}

fn insert_header(headers: &mut HeaderMap, name: &str, value: &str) {
    headers.insert(
        HeaderName::from_bytes(name.as_bytes()).expect("header name"),
        HeaderValue::from_str(value).expect("header value"),
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Static,
    Passthrough,
}

fn options_for(mode: Mode, base_url: &str, metrics: Arc<RuntimeMetricsRegistry>) -> CodexAppOptions {
    let mut options = CodexAppOptions::new(base_url, metrics);
    if mode == Mode::Static {
        options.provider_auth_mode = Some(UpstreamAuthMode::Static);
        options.provider_api_key = Some(POOL_KEY.to_string());
    }
    options
}

fn base_headers(mode: Mode, request_id: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert("x-pokrov-api-key", HeaderValue::from_static(GATEWAY_KEY));
    headers.insert("x-request-id", HeaderValue::from_str(request_id).expect("request id"));
    if mode == Mode::Passthrough {
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer oauth-protocol"));
        headers.insert("chatgpt-account-id", HeaderValue::from_static("acct-protocol"));
    }
    headers
}

fn native_success(id: &str) -> Value {
    json!({
        "id": id,
        "object": "response",
        "status": "completed",
        "output": [{
            "id": "msg_protocol",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "protocol ok"}]
        }]
    })
}

#[tokio::test]
async fn codex_native_protocol_headers_forwarded() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![CodexProviderResponse::Json {
        status: 200,
        body: native_success("resp-protocol-json"),
    }])
    .await;
    let app = codex_app(CodexAppOptions::new(&provider.base_url, metrics)).await;

    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert("x-pokrov-api-key", HeaderValue::from_static(GATEWAY_KEY));
    headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer oauth-protocol"));
    headers.insert("chatgpt-account-id", HeaderValue::from_static("acct-protocol"));
    headers.insert("x-request-id", HeaderValue::from_static("req-protocol-forwarded"));
    headers.insert("x-upstream-api-key", HeaderValue::from_static("hostile-corporate-sentinel"));
    headers.insert("x-custom-unlisted", HeaderValue::from_static("unlisted-sentinel"));
    for (name, value) in PROTOCOL_HEADERS {
        insert_header(&mut headers, name, value);
    }

    let response = send_router(
        &app,
        codex_request(
            RESPONSES_PATH,
            headers,
            json!({"model": NATIVE_MODEL, "stream": false, "input": "hello protocol"}),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_json(response).await, native_success("resp-protocol-json"));
    assert_eq!(provider.request_count(), 1);

    let captured = provider.captured_requests().await;
    let request = &captured[0];
    assert_eq!(request.path, "/v1/responses");
    assert_protocol_forwarded(request);
    assert!(request.values("x-pokrov-api-key").is_empty());
    assert!(request.values("x-request-id").is_empty());
    assert!(request.values("x-custom-unlisted").is_empty());
    assert_eq!(request.values("x-upstream-api-key"), vec![CORPORATE_SECRET]);
    assert_eq!(request.values("authorization"), vec!["Bearer oauth-protocol"]);
    assert_eq!(request.values("chatgpt-account-id"), vec!["acct-protocol"]);
    let content_type = request.values("content-type");
    assert!(
        content_type.iter().all(|value| *value == "application/json" || value.starts_with("application/json;")),
        "unexpected upstream content-type: {content_type:?}"
    );
    provider.shutdown().await;
}

async fn assert_invalid_request(
    app: &Router,
    request: Request<Body>,
    expected_header: &str,
    forbidden_value: Option<&str>,
) {
    let response = send_router(app, request).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response_json(response).await;
    assert_eq!(body["error"]["code"], "invalid_request", "{body}");
    let message = body["error"]["message"].as_str().expect("error message");
    assert!(message.contains(expected_header), "message must name {expected_header}: {message}");
    if let Some(value) = forbidden_value {
        assert!(!message.contains(value), "message leaked value: {message}");
        assert!(!body.to_string().contains(value), "body leaked value: {body}");
    }
}

#[tokio::test]
async fn codex_native_protocol_headers_never_forward_credentials() {
    let forbidden = [
        ("x-api-key", "client-api-key-sentinel"),
        ("cookie", "cookie-sentinel"),
        ("host", "host-sentinel.invalid"),
        ("content-type", "application/json; charset=utf-8"),
        ("connection", "hop-connection-sentinel"),
        ("transfer-encoding", "hop-transfer-sentinel"),
        ("accept", "accept-sentinel"),
        ("accept-encoding", "accept-encoding-sentinel"),
        ("proxy-authorization", "proxy-authorization-sentinel"),
        ("keep-alive", "keep-alive-sentinel"),
        ("te", "te-sentinel"),
        ("trailer", "trailer-sentinel"),
        ("upgrade", "upgrade-sentinel"),
        ("proxy-connection", "proxy-connection-sentinel"),
        ("x-upstream-api-key", "hostile-corporate-sentinel"),
        ("x-custom-unlisted", "unlisted-sentinel"),
        ("x-codex-unknown", "unknown-sentinel"),
    ];
    for mode in [Mode::Static, Mode::Passthrough] {
        let metrics = Arc::new(RuntimeMetricsRegistry::default());
        let provider = start_codex_provider(vec![CodexProviderResponse::Json {
            status: 200,
            body: native_success("resp-protocol-credentials"),
        }])
        .await;
        let app = codex_app(options_for(mode, &provider.base_url, metrics)).await;
        let request_id = format!("req-protocol-credentials-{mode:?}");
        let mut headers = base_headers(mode, &request_id);
        if mode == Mode::Static {
            headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer client-oauth-sentinel"));
        }
        insert_header(&mut headers, "Originator", "allowed-originator");
        insert_header(&mut headers, "session_id", "allowed-session");
        for (name, value) in forbidden {
            insert_header(&mut headers, name, value);
        }
        let response = send_router(
            &app,
            codex_request(
                RESPONSES_PATH,
                headers,
                json!({"model": NATIVE_MODEL, "stream": false, "input": "credentials"}),
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "{mode:?}");
        assert_eq!(
            response_json(response).await,
            native_success("resp-protocol-credentials")
        );
        assert_eq!(provider.request_count(), 1);
        let captured = provider.captured_requests().await;
        let request = &captured[0];
        assert_eq!(request.values("originator"), vec!["allowed-originator"]);
        assert_eq!(request.values("session_id"), vec!["allowed-session"]);
        assert!(request.values("x-pokrov-api-key").is_empty());
        assert!(request.values("x-request-id").is_empty());
        assert_eq!(request.values("x-upstream-api-key"), vec![CORPORATE_SECRET]);
        let expected_auth = match mode {
            Mode::Static => format!("Bearer {POOL_KEY}"),
            Mode::Passthrough => "Bearer oauth-protocol".to_string(),
        };
        assert_eq!(request.values("authorization"), vec![expected_auth.as_str()]);
        match mode {
            Mode::Static => assert!(request.values("chatgpt-account-id").is_empty()),
            Mode::Passthrough => {
                assert_eq!(request.values("chatgpt-account-id"), vec!["acct-protocol"]);
            }
        }
        for (name, value) in forbidden {
            assert!(!request.contains_value(value), "{mode:?}: forwarded {name} value");
        }
        if mode == Mode::Static {
            assert!(!request.contains_value("Bearer client-oauth-sentinel"));
        }
        assert!(
            request.values("content-type").iter().all(|value| *value == "application/json"),
            "{mode:?}: client content-type forwarded"
        );
        provider.shutdown().await;
    }
}

#[tokio::test]
async fn codex_native_protocol_headers_reject_invalid_values() {
    for mode in [Mode::Static, Mode::Passthrough] {
        let metrics = Arc::new(RuntimeMetricsRegistry::default());
        let provider = start_codex_provider(Vec::new()).await;
        let app = codex_app(options_for(mode, &provider.base_url, metrics)).await;

        let id = format!("req-protocol-duplicate-{mode:?}");
        let mut duplicate = base_headers(mode, &id);
        duplicate.insert("user-agent", HeaderValue::from_static("duplicate-sentinel-a"));
        duplicate.append("user-agent", HeaderValue::from_static("duplicate-sentinel-b"));
        let request = codex_request(
            RESPONSES_PATH,
            duplicate,
            json!({"model": "unmatched-model-sentinel", "stream": false, "input": "invalid"}),
        );
        assert_invalid_request(&app, request, "User-Agent", Some("duplicate-sentinel")).await;

        let id = format!("req-protocol-empty-{mode:?}");
        let mut empty = base_headers(mode, &id);
        empty.insert("session_id", HeaderValue::from_static(""));
        let request = codex_request(
            RESPONSES_PATH,
            empty,
            json!({"model": NATIVE_MODEL, "stream": false, "input": "invalid"}),
        );
        assert_invalid_request(&app, request, "session_id", None).await;

        let id = format!("req-protocol-blank-{mode:?}");
        let mut blank = base_headers(mode, &id);
        blank.insert("conversation_id", HeaderValue::from_static("   "));
        let request = codex_request(
            COMPACT_PATH,
            blank,
            json!({"model": NATIVE_MODEL, "stream": false, "input": "invalid"}),
        );
        assert_invalid_request(&app, request, "conversation_id", None).await;

        let id = format!("req-protocol-nontext-{mode:?}");
        let mut nontext = base_headers(mode, &id);
        let value = HeaderValue::from_bytes(b"\x80nontext-sentinel").expect("value");
        nontext.insert("version", value);
        let request = codex_request(
            RESPONSES_PATH,
            nontext,
            json!({"model": NATIVE_MODEL, "stream": false, "input": "invalid"}),
        );
        assert_invalid_request(&app, request, "Version", Some("nontext-sentinel")).await;

        let id = format!("req-protocol-oversized-{mode:?}");
        let mut oversized = base_headers(mode, &id);
        let prefix = "oversized-sentinel-";
        let long_value = format!("{prefix}{}", "x".repeat(8193 - prefix.len()));
        assert_eq!(long_value.len(), 8193);
        oversized.insert(
            "originator",
            HeaderValue::from_str(&long_value).expect("oversized value"),
        );
        let request = codex_request(
            RESPONSES_PATH,
            oversized,
            json!({"model": NATIVE_MODEL, "stream": false, "input": "invalid"}),
        );
        assert_invalid_request(&app, request, "Originator", Some("oversized-sentinel")).await;

        let id = format!("req-protocol-total-{mode:?}");
        let mut total = base_headers(mode, &id);
        total.insert("originator", HeaderValue::from_str(&"a".repeat(8192)).expect("value"));
        total.insert("session_id", HeaderValue::from_str(&"b".repeat(8192)).expect("value"));
        total.insert("x-client-request-id", HeaderValue::from_static("c"));
        let request = codex_request(
            RESPONSES_PATH,
            total,
            json!({"model": NATIVE_MODEL, "stream": false, "input": "invalid"}),
        );
        assert_invalid_request(&app, request, "X-Client-Request-Id", None).await;

        assert_eq!(provider.request_count(), 0, "{mode:?}: invalid header dispatched");
        provider.shutdown().await;
    }
}

fn override_config(base_url: &str, mode: Mode) -> LlmConfig {
    let auth_mode = match mode {
        Mode::Static => "static",
        Mode::Passthrough => "passthrough",
    };
    let api_key = match mode {
        Mode::Static => "env:STATIC_POOL_KEY",
        Mode::Passthrough => "",
    };
    serde_json::from_value(json!({
        "providers": [{
            "id": "corporate",
            "base_url": base_url,
            "upstream_path": "/responses",
            "codex_passthrough": true,
            "upstream_auth_mode": auth_mode,
            "auth": {
                "api_key": api_key,
                "headers": {
                    "X-Upstream-Api-Key": "env:STATIC_CORPORATE",
                    "User-Agent": "env:STATIC_UA",
                    "X-Codex-Turn-State": "env:STATIC_TURN"
                }
            },
            "timeout_ms": 5000,
            "retry_budget": 0,
            "enabled": true
        }],
        "routes": [{
            "model": NATIVE_MODEL,
            "provider_id": "corporate",
            "aliases": [],
            "output_sanitization": false,
            "enabled": true
        }],
        "defaults": {
            "profile_id": "strict",
            "output_sanitization": false,
            "stream_sanitization_max_buffer_bytes": 1048576
        }
    }))
    .expect("override config deserializes")
}

#[tokio::test]
async fn codex_native_protocol_headers_static_overrides_forwarded() {
    for mode in [Mode::Static, Mode::Passthrough] {
        let metrics = Arc::new(RuntimeMetricsRegistry::default());
        let provider = start_codex_provider(vec![CodexProviderResponse::Json {
            status: 200,
            body: native_success("resp-protocol-override"),
        }])
        .await;
        let keys = match mode {
            Mode::Static => BTreeMap::from([("corporate".to_string(), POOL_KEY.to_string())]),
            Mode::Passthrough => BTreeMap::new(),
        };
        let configured_headers = BTreeMap::from([(
            "corporate".to_string(),
            BTreeMap::from([
                ("X-Upstream-Api-Key".to_string(), CORPORATE_SECRET.to_string()),
                ("User-Agent".to_string(), STATIC_UA_VALUE.to_string()),
                ("X-Codex-Turn-State".to_string(), STATIC_TURN_VALUE.to_string()),
            ]),
        )]);
        let app = codex_app_with_config(
            options_for(mode, &provider.base_url, metrics),
            override_config(&provider.base_url, mode),
            keys,
            configured_headers,
        )
        .await;

        let id = format!("req-protocol-override-{mode:?}");
        let mut headers = base_headers(mode, &id);
        insert_header(&mut headers, "User-Agent", "client-user-agent-must-lose");
        insert_header(&mut headers, "X-Codex-Turn-State", "client-turn-must-lose");
        insert_header(&mut headers, "session_id", "client-session-kept");
        insert_header(&mut headers, "Originator", "client-originator-kept");
        let response = send_router(
            &app,
            codex_request(
                RESPONSES_PATH,
                headers,
                json!({"model": NATIVE_MODEL, "stream": false, "input": "override"}),
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "{mode:?}");
        assert_eq!(
            response_json(response).await,
            native_success("resp-protocol-override")
        );
        assert_eq!(provider.request_count(), 1);
        let captured = provider.captured_requests().await;
        let request = &captured[0];
        assert_eq!(request.values("user-agent"), vec![STATIC_UA_VALUE], "{mode:?}");
        assert_eq!(
            request.values("x-codex-turn-state"),
            vec![STATIC_TURN_VALUE],
            "{mode:?}"
        );
        assert_eq!(request.values("session_id"), vec!["client-session-kept"]);
        assert_eq!(request.values("originator"), vec!["client-originator-kept"]);
        assert_eq!(request.values("x-upstream-api-key"), vec![CORPORATE_SECRET]);
        assert!(!request.contains_value("client-user-agent-must-lose"));
        assert!(!request.contains_value("client-turn-must-lose"));
        provider.shutdown().await;
    }
}

#[tokio::test]
async fn codex_native_protocol_headers_static_mode_sse_compact() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let compact_body = json!({
        "id": "resp-protocol-compact",
        "object": "response.compaction",
        "status": "completed",
        "output": []
    });
    let provider = start_codex_provider(vec![
        CodexProviderResponse::SseChunks {
            chunks: vec![sse_completed("resp-protocol-sse")],
            abort: false,
        },
        CodexProviderResponse::Json { status: 200, body: compact_body.clone() },
        CodexProviderResponse::Json {
            status: 200,
            body: native_success("resp-protocol-boundary"),
        },
    ])
    .await;
    let app = codex_app(options_for(Mode::Static, &provider.base_url, metrics)).await;
    let mut headers = base_headers(Mode::Static, "req-protocol-static-sse");
    for (name, value) in PROTOCOL_HEADERS {
        insert_header(&mut headers, name, value);
    }
    let request = codex_request(
        RESPONSES_PATH,
        headers,
        json!({"model": NATIVE_MODEL, "stream": true, "input": "sse"}),
    );
    let response = send_router(&app, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = read_data_stream(response.into_body().into_data_stream()).await;
    assert!(text.contains("response.completed"), "SSE missing completion: {text}");

    let mut headers = base_headers(Mode::Static, "req-protocol-static-compact");
    for (name, value) in PROTOCOL_HEADERS {
        insert_header(&mut headers, name, value);
    }
    let request = codex_request(
        COMPACT_PATH,
        headers,
        json!({"model": NATIVE_MODEL, "stream": false, "input": "compact"}),
    );
    let response = send_router(&app, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_json(response).await, compact_body);

    let boundary = "b".repeat(8192);
    let mut headers = base_headers(Mode::Static, "req-protocol-static-boundary");
    insert_header(&mut headers, "session_id", &boundary);
    let request = codex_request(
        RESPONSES_PATH,
        headers,
        json!({"model": NATIVE_MODEL, "stream": false, "input": "boundary"}),
    );
    let response = send_router(&app, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_json(response).await, native_success("resp-protocol-boundary"));

    assert_eq!(provider.request_count(), 3);
    let captured = provider.captured_requests().await;
    assert_eq!(captured[0].path, "/v1/responses");
    assert_eq!(captured[1].path, "/v1/responses/compact");
    assert_eq!(captured[2].path, "/v1/responses");
    for request in &captured[..2] {
        assert_protocol_forwarded(request);
        assert_eq!(request.values("authorization"), vec![format!("Bearer {POOL_KEY}").as_str()]);
        assert!(request.values("chatgpt-account-id").is_empty());
        assert_eq!(request.values("x-upstream-api-key"), vec![CORPORATE_SECRET]);
    }
    assert_eq!(captured[2].values("session_id"), vec![boundary.as_str()]);
    provider.shutdown().await;
}
