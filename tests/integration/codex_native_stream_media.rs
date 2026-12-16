//! Native stream delivery when the upstream labels its SSE response unusually.

use std::sync::Arc;

use axum::http::StatusCode;
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::json;

use crate::{
    codex_test_support::{
        codex_app, read_data_stream, send_router, sse_created, sse_event_frame, sse_events,
        start_codex_provider, stream_codex_request, CodexAppOptions, CodexProviderResponse,
        NATIVE_MODEL,
    },
    llm_proxy_test_support::install_global_log_capture,
};

fn streaming_request(request_id: &str) -> axum::http::Request<axum::body::Body> {
    stream_codex_request(
        request_id,
        "oauth-stream-media",
        "acct-stream-media",
        json!({"model": NATIVE_MODEL, "stream": true, "input": "hello"}),
    )
}

// Reverse proxies may drop Content-Type on successful SSE responses; a
// streaming request is still delivered as a native event stream.
#[tokio::test]
async fn codex_native_stream_upstream_without_content_type_is_delivered() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![CodexProviderResponse::UnlabeledSse {
        chunks: vec![
            sse_created(0, "resp_unlabeled"),
            sse_event_frame(
                "response.completed",
                json!({
                    "sequence_number": 1,
                    "response": {
                        "id": "resp_unlabeled",
                        "object": "response",
                        "status": "completed",
                        "output": []
                    }
                }),
            ),
        ],
    }])
    .await;
    let mut options = CodexAppOptions::new(&provider.base_url, metrics);
    options.output_sanitization = true;
    let app = codex_app(options).await;
    let _logs = install_global_log_capture();

    let response = send_router(&app, streaming_request("req-unlabeled")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body_stream = response.into_body().into_data_stream();
    let events = sse_events(&read_data_stream(body_stream).await);
    let types: Vec<&str> = events
        .iter()
        .filter_map(|event| event["type"].as_str())
        .collect();
    assert_eq!(types, vec!["response.created", "response.completed"]);
    assert_eq!(provider.request_count(), 1);
}

// An upstream that answers a streaming request with another declared media
// type fails closed before any provider content reaches the client.
#[tokio::test]
async fn codex_native_stream_upstream_declaring_json_is_rejected() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = start_codex_provider(vec![CodexProviderResponse::JsonWithHeaders {
        status: 200,
        headers: vec![("content-type".to_string(), "application/json".to_string())],
        body: json!({"error": {"message": "json-media-sentinel"}}),
    }])
    .await;
    let mut options = CodexAppOptions::new(&provider.base_url, metrics);
    options.output_sanitization = true;
    let app = codex_app(options).await;
    let _logs = install_global_log_capture();

    let response = send_router(&app, streaming_request("req-json-media")).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("error body");
    let text = String::from_utf8(body.to_vec()).expect("utf-8");
    assert!(
        !text.contains("json-media-sentinel"),
        "provider content must not be relayed: {text:?}"
    );
}
