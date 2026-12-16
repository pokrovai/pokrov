//! Native Codex dispatch tests.
//!
//! The fixtures in the child module use the same raw TCP provider style as the
//! ordinary upstream tests: finite scripted responses and synthetic credentials,
//! so the native request can be inspected without a real provider.

use std::time::Duration;

use http::{HeaderMap, StatusCode};
use serde_json::json;

use crate::{redaction::SecretScrubber, types::CodexEndpoint};

mod static_auth;
mod support;

use support::{
    codex_headers, codex_route, credentials, spawn_scripted_provider, upstream_client,
    CaptureSubscriber, CapturedLogs, ResponseScript,
};

#[cfg(feature = "llm_payload_trace")]
use support::ordinary_route;

#[tokio::test]
async fn codex_dispatch_captures_native_path_and_exact_headers() {
    let corporate = "corp-key-sentinel-9d2f";
    let static_extra = "static-extra-sentinel-4a17";
    let inbound_substitute = "inbound-corporate-key-sentinel-6c33";
    let legacy_static_key = "legacy-static-key-sentinel-0d1e";
    let provider = spawn_scripted_provider(vec![
        ResponseScript::json(r#"{"id":"native-response-alpha"}"#),
        ResponseScript::json(r#"{"id":"native-response-beta"}"#),
    ]);
    let mut route =
        codex_route(&provider.base_url, "/responses", 0, codex_headers(corporate, static_extra));
    route.api_key = Some(legacy_static_key.to_string());
    let client = upstream_client();
    let first_payload =
        json!({"model": "gpt-5.4", "input": "alpha", "x-upstream-api-key": inbound_substitute});
    let second_payload =
        json!({"model": "gpt-5.4", "input": "beta", "x-upstream-api-key": inbound_substitute});
    let first_credentials = credentials("oauth-alpha-sentinel", "account-alpha-sentinel");
    assert!(first_credentials.account_id().expect("account header").is_sensitive());
    let second_credentials = credentials("oauth-beta-sentinel", "account-beta-sentinel");

    let first = client
        .execute_codex(
            "req-codex-alpha",
            &route,
            CodexEndpoint::Responses,
            &first_payload,
            &first_credentials,
            &HeaderMap::new(),
            &SecretScrubber::default(),
        )
        .await
        .expect("first native request should succeed");
    assert_eq!(first.status, StatusCode::OK);
    let first_body = first.body.text().await.expect("first native body should be readable");
    assert!(first_body.contains("native-response-alpha"));

    let second = client
        .execute_codex(
            "req-codex-beta",
            &route,
            CodexEndpoint::Responses,
            &second_payload,
            &second_credentials,
            &HeaderMap::new(),
            &SecretScrubber::default(),
        )
        .await
        .expect("second native request should succeed");
    assert_eq!(second.status, StatusCode::OK);
    let second_body = second.body.text().await.expect("second native body should be readable");
    assert!(second_body.contains("native-response-beta"));

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    for (request, bearer, account, payload) in [
        (&requests[0], "oauth-alpha-sentinel", "account-alpha-sentinel", &first_payload),
        (&requests[1], "oauth-beta-sentinel", "account-beta-sentinel", &second_payload),
    ] {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/responses");
        let authorization = request.values("authorization");
        let expected_authorization = format!("Bearer {bearer}");
        assert_eq!(authorization, vec![expected_authorization.as_str()]);
        assert_eq!(request.values("chatgpt-account-id"), vec![account]);
        assert_eq!(request.values("x-upstream-api-key"), vec![corporate]);
        assert_eq!(request.values("x-static-extra"), vec![static_extra]);
        assert!(request.values("x-pokrov-api-key").is_empty());
        assert!(
            !request.values("authorization").iter().any(|value| value.contains(legacy_static_key)),
            "the legacy static key must never become the native credential"
        );
        assert_eq!(request.json_body(), *payload);
    }

    // Neither request may install credentials into the shared route.
    assert_eq!(route.api_key.as_deref(), Some(legacy_static_key));
    let route_corporate = route
        .upstream_headers
        .get("x-upstream-api-key")
        .and_then(|value| value.to_str().ok());
    let route_extra = route
        .upstream_headers
        .get("x-static-extra")
        .and_then(|value| value.to_str().ok());
    assert_eq!(route_corporate, Some(corporate));
    assert_eq!(route_extra, Some(static_extra));
}

#[tokio::test]
async fn codex_dispatch_compact_preserves_base_prefix() {
    assert_eq!(CodexEndpoint::Responses.path(), "/backend-api/codex/responses");
    assert_eq!(CodexEndpoint::Compact.path(), "/backend-api/codex/responses/compact");
    assert!(matches!(
        CodexEndpoint::Responses.upstream_path("/responses"),
        std::borrow::Cow::Borrowed(path) if path == "/responses"
    ));
    match CodexEndpoint::Compact.upstream_path("/responses") {
        std::borrow::Cow::Owned(path) => assert_eq!(path, "/responses/compact"),
        std::borrow::Cow::Borrowed(path) => {
            panic!("compact upstream path must be owned, got {path}")
        }
    }

    let provider =
        spawn_scripted_provider(vec![ResponseScript::json(r#"{"id":"compact-response"}"#)]);
    let base_url = format!("{}/v1", provider.base_url);
    let route = codex_route(
        &base_url,
        "/responses",
        0,
        codex_headers("compact-corporate-key", "compact-extra"),
    );
    let payload = json!({"model": "gpt-5.4", "input": "compact me"});
    let response = upstream_client()
        .execute_codex(
            "req-codex-compact",
            &route,
            CodexEndpoint::Compact,
            &payload,
            &credentials("compact-oauth-token", "compact-account-id"),
            &HeaderMap::new(),
            &SecretScrubber::default(),
        )
        .await
        .expect("compact request should succeed");

    assert_eq!(response.status, StatusCode::OK);
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/responses/compact");
    assert_eq!(requests[0].values("authorization"), vec!["Bearer compact-oauth-token"]);
    assert_eq!(requests[0].values("chatgpt-account-id"), vec!["compact-account-id"]);
}

#[tokio::test]
async fn codex_dispatch_rejects_redirect_without_following() {
    let body_marker = "redirect-body-sentinel-e3a7";
    let provider = spawn_scripted_provider(vec![ResponseScript {
        status: 307,
        reason: "Temporary Redirect",
        headers: vec![
            ("location", "http://127.0.0.1:9/redirect-target".to_string()),
            ("content-type", "text/plain".to_string()),
        ],
        body: body_marker.to_string(),
    }]);
    let route = codex_route(
        &provider.base_url,
        "/responses",
        3,
        codex_headers("redirect-corporate-key", "redirect-extra"),
    );

    let error = upstream_client()
        .execute_codex(
            "req-codex-redirect",
            &route,
            CodexEndpoint::Responses,
            &json!({"model": "gpt-5.4", "input": "redirect me"}),
            &credentials("redirect-oauth-token", "redirect-account-id"),
            &HeaderMap::new(),
            &SecretScrubber::default(),
        )
        .await
        .expect_err("a redirect must fail the native request");

    assert_eq!(error.code().as_str(), "upstream_error");
    assert_eq!(error.upstream_status(), Some(307));
    assert_eq!(error.provider_id(), Some("codex-native-provider"));
    assert!(!format!("{error}").contains(body_marker));
    assert_eq!(provider.request_count(), 1, "redirects must not be retried");
    assert_eq!(provider.requests()[0].path, "/responses");
}

#[tokio::test]
async fn codex_dispatch_preserves_account_error_status() {
    let body_sentinel = "provider-error-body-sentinel-8b1c";
    let header_sentinel = "provider-error-header-sentinel-2f90";
    for (status, reason, expected_code) in [
        (401u16, "Unauthorized", "upstream_error"),
        (403, "Forbidden", "upstream_error"),
        (429, "Too Many Requests", "upstream_error"),
        (503, "Service Unavailable", "upstream_unavailable"),
    ] {
        let provider = spawn_scripted_provider(vec![ResponseScript {
            status,
            reason,
            headers: vec![
                ("content-type", "application/json".to_string()),
                ("x-provider-detail", header_sentinel.to_string()),
            ],
            body: format!(r#"{{"error":{{"message":"{body_sentinel}"}}}}"#),
        }]);
        let route = codex_route(
            &provider.base_url,
            "/responses",
            0,
            codex_headers("error-corporate-key", "error-extra"),
        );
        let logs = CapturedLogs::default();
        let guard = tracing::subscriber::set_default(CaptureSubscriber { logs: logs.clone() });
        let error = upstream_client()
            .execute_codex(
                "req-codex-status",
                &route,
                CodexEndpoint::Responses,
                &json!({"model": "gpt-5.4", "input": "status"}),
                &credentials("status-oauth-token", "status-account-id"),
                &HeaderMap::new(),
                &SecretScrubber::default(),
            )
            .await
            .expect_err("provider failure must fail the native request");
        drop(guard);

        assert_eq!(error.code().as_str(), expected_code, "status {status}");
        assert_eq!(error.upstream_status(), Some(status), "status {status}");
        assert_eq!(error.provider_id(), Some("codex-native-provider"));
        assert!(!format!("{error}").contains(body_sentinel));
        assert!(!error.message().contains(body_sentinel));
        assert_eq!(
            provider.request_count(),
            1,
            "status {status} must not retry with a zero budget"
        );

        let logs = logs.snapshot();
        assert!(logs.contains("upstream_status_error"), "missing status log: {logs}");
        assert!(!logs.contains(body_sentinel), "provider body leaked into logs: {logs}");
        assert!(!logs.contains(header_sentinel), "provider header leaked into logs: {logs}");
        assert!(
            !logs.contains("upstream_content_type"),
            "provider headers leaked into logs: {logs}"
        );
        assert!(
            !logs.contains("upstream_request_id"),
            "provider headers leaked into logs: {logs}"
        );
    }
}

#[tokio::test]
async fn codex_dispatch_retries_only_before_body_handoff() {
    let corporate = "retry-corporate-key";
    let retry_provider = spawn_scripted_provider(vec![
        ResponseScript::status(429, "Too Many Requests", "").with_header("retry-after", "0"),
        ResponseScript::json(r#"{"id":"retried-response"}"#),
    ]);
    let route = codex_route(
        &retry_provider.base_url,
        "/responses",
        1,
        codex_headers(corporate, "retry-extra"),
    );
    let client = upstream_client();
    let payload = json!({"model": "gpt-5.4", "input": "retry me"});
    let request_credentials = credentials("retry-oauth-token", "retry-account-id");
    // Keep this test's status log callsite subscribed so a parallel test's
    // capture subscriber observes the same enabled callsite.
    let logs = CapturedLogs::default();
    let _guard = tracing::subscriber::set_default(CaptureSubscriber { logs });

    let response = client
        .execute_codex(
            "req-codex-retry",
            &route,
            CodexEndpoint::Responses,
            &payload,
            &request_credentials,
            &HeaderMap::new(),
            &SecretScrubber::default(),
        )
        .await
        .expect("a retryable status should retry before handoff");
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(retry_provider.request_count(), 2);
    for request in retry_provider.requests() {
        assert_eq!(request.values("authorization"), vec!["Bearer retry-oauth-token"]);
        assert_eq!(request.values("chatgpt-account-id"), vec!["retry-account-id"]);
        assert_eq!(request.values("x-upstream-api-key"), vec![corporate]);
        assert_eq!(request.json_body(), payload);
    }
    let body = response.body.text().await.expect("retried response body should be readable");
    assert!(body.contains("retried-response"));

    let handoff_provider =
        spawn_scripted_provider(vec![ResponseScript::json(r#"{"id":"handoff-response"}"#)]);
    let handoff_route = codex_route(
        &handoff_provider.base_url,
        "/responses",
        3,
        codex_headers(corporate, "handoff-extra"),
    );
    let handoff = client
        .execute_codex(
            "req-codex-handoff",
            &handoff_route,
            CodexEndpoint::Responses,
            &payload,
            &request_credentials,
            &HeaderMap::new(),
            &SecretScrubber::default(),
        )
        .await
        .expect("a successful handoff must return immediately");
    assert_eq!(handoff.status, StatusCode::OK);
    assert_eq!(handoff_provider.request_count(), 1);
    let body = handoff.body.text().await.expect("handoff body should still be readable");
    assert!(body.contains("handoff-response"), "execute_codex must not consume the body");
    assert_eq!(
        handoff_provider.request_count(),
        1,
        "no request may be made after body handoff"
    );
}

#[cfg(feature = "llm_payload_trace")]
#[tokio::test]
async fn codex_dispatch_never_emits_request_payload_trace() {
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::trace::LlmPayloadTraceSink;

    let provider = spawn_scripted_provider(vec![
        ResponseScript::json(r#"{"choices":[]}"#),
        ResponseScript::json(r#"{"id":"native-trace-free"}"#),
    ]);
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_nanos();
    let trace_path = std::env::temp_dir().join(format!(
        "pokrov-codex-dispatch-trace-{}-{stamp}.ndjson",
        std::process::id()
    ));
    let sink = LlmPayloadTraceSink::new(trace_path.to_str().expect("trace path should be UTF-8"))
        .expect("trace sink should open");
    let client = upstream_client().with_payload_trace_sink(Some(sink));

    let ordinary_payload =
        json!({"model": "gpt-4o-mini", "marker": "ordinary-provider-trace-sentinel"});
    let ordinary_route = ordinary_route(&provider.base_url);
    client
        .execute_json("req-ordinary-trace", &ordinary_route, &ordinary_payload, None, None)
        .await
        .expect("the ordinary trace control should succeed");

    let native_payload =
        json!({"model": "gpt-5.4", "input": "native", "marker": "native-provider-trace-sentinel"});
    let native_route = codex_route(
        &provider.base_url,
        "/responses",
        0,
        codex_headers("trace-corporate-key", "trace-extra"),
    );
    let response = client
        .execute_codex(
            "req-native-trace",
            &native_route,
            CodexEndpoint::Responses,
            &native_payload,
            &credentials("trace-oauth-token", "trace-account-id"),
            &HeaderMap::new(),
            &SecretScrubber::default(),
        )
        .await
        .expect("native request should succeed");
    drop(response);

    let trace = std::fs::read_to_string(&trace_path).expect("trace file should be readable");
    let _ = std::fs::remove_file(&trace_path);
    assert_eq!(trace.lines().count(), 1, "only the ordinary provider may trace: {trace}");
    assert!(trace.contains("req-ordinary-trace"), "ordinary trace record is missing: {trace}");
    assert!(trace.contains("ordinary-provider-trace-sentinel"));
    assert!(trace.contains("\"event\":\"llm_upstream_payload\""));
    assert!(!trace.contains("req-native-trace"), "native request reached the trace sink: {trace}");
    assert!(!trace.contains("native-provider-trace-sentinel"));
    assert!(
        !trace.contains("\"endpoint\":\"/responses\""),
        "native endpoint reached the trace sink"
    );
}

#[test]
fn codex_error_body_read_timeout_is_bounded() {
    assert_eq!(super::codex::ERROR_BODY_READ_TIMEOUT, Duration::from_secs(2));
}

#[tokio::test]
async fn codex_error_with_empty_body_keeps_headers_only() {
    let provider = spawn_scripted_provider(vec![ResponseScript {
        status: 429,
        reason: "Too Many Requests",
        headers: vec![("x-codex-plan-type", "plus".to_string())],
        body: String::new(),
    }]);
    let route = codex_route(
        &provider.base_url,
        "/responses",
        0,
        codex_headers("empty-corporate-key", "empty-extra"),
    );
    let error = upstream_client()
        .execute_codex(
            "req-codex-empty-body",
            &route,
            CodexEndpoint::Responses,
            &json!({"model": "gpt-5.4", "input": "empty body"}),
            &credentials("empty-oauth-token", "empty-account-id"),
            &HeaderMap::new(),
            &SecretScrubber::default(),
        )
        .await
        .expect_err("provider 429 must fail the native request");

    assert_eq!(error.code().as_str(), "upstream_error");
    assert_eq!(error.upstream_status(), Some(429));
    let meta = error.upstream_meta().expect("429 metadata should be collected");
    assert!(meta.fields.is_empty(), "an empty body yields no fields");
    assert_eq!(
        meta.headers.get("x-codex-plan-type").and_then(|value| value.to_str().ok()),
        Some("plus")
    );
}

#[tokio::test]
async fn codex_error_message_matching_scrubber_secret_is_dropped() {
    let provider = spawn_scripted_provider(vec![ResponseScript {
        status: 429,
        reason: "Too Many Requests",
        headers: vec![
            ("content-type", "application/json".to_string()),
            ("x-codex-plan-type", "plus".to_string()),
        ],
        body: concat!(
            r#"{"error":{"type":"usage_limit_reached","#,
            r#""message":"The usage limit zqxjwvkn reached","#,
            r#""plan_type":"plus","resets_at":1797429612}}"#
        )
        .to_string(),
    }]);
    let route = codex_route(
        &provider.base_url,
        "/responses",
        0,
        codex_headers("scrub-corporate-key", "scrub-extra"),
    );
    let scrubber = SecretScrubber::new(["zqxjwvkn"]);
    let error = upstream_client()
        .execute_codex(
            "req-codex-scrub-secret",
            &route,
            CodexEndpoint::Responses,
            &json!({"model": "gpt-5.4", "input": "scrub me"}),
            &credentials("scrub-oauth-token", "scrub-account-id"),
            &HeaderMap::new(),
            &scrubber,
        )
        .await
        .expect_err("provider 429 must fail the native request");

    assert_eq!(error.upstream_status(), Some(429));
    let meta = error.upstream_meta().expect("429 metadata should be collected");
    assert!(
        meta.fields.iter().all(|(name, _)| *name != "message"),
        "message containing a known secret must be dropped: {:?}",
        meta.fields
    );
    let expected_type = crate::handler::codex::upstream_meta::MetaValue::Token(
        "usage_limit_reached".to_string(),
    );
    assert!(meta
        .fields
        .iter()
        .any(|(name, value)| *name == "type" && *value == expected_type));
    assert_eq!(
        meta.headers.get("x-codex-plan-type").and_then(|value| value.to_str().ok()),
        Some("plus")
    );
}
