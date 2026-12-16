//! Native Codex dispatch tests for configured static credentials.

use http::{HeaderMap, StatusCode};
use pokrov_config::UpstreamAuthMode;
use serde_json::json;

use crate::{
    redaction::SecretScrubber,
    types::{CodexCredentials, CodexEndpoint},
};

use super::support::{
    codex_headers, codex_route, spawn_scripted_provider, upstream_client, ResponseScript,
};

#[tokio::test]
async fn codex_dispatch_static_sends_only_configured_credentials() {
    let pool_key = "pool-static-key-sentinel-8d3f";
    let corporate = "static-corporate-sentinel-2c7b";
    let extra = "static-extra-sentinel-6e1a";
    let provider = spawn_scripted_provider(vec![
        ResponseScript::status(429, "Too Many Requests", "").with_header("retry-after", "0"),
        ResponseScript::json(r#"{"id":"static-response"}"#),
    ]);
    let base_url = format!("{}/v1", provider.base_url);
    let mut route = codex_route(&base_url, "/responses", 1, codex_headers(corporate, extra));
    route.upstream_auth_mode = Some(UpstreamAuthMode::Static);
    route.api_key = Some(pool_key.to_string());
    assert!(route.upstream_headers.values().all(http::HeaderValue::is_sensitive));
    let credentials = CodexCredentials::from_static_key(pool_key.to_string());
    assert!(credentials.account_id().is_none());
    let payload = json!({
        "model": "gpt-5.4",
        "stream": false,
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "native static body"}]
        }],
        "x-upstream-api-key": "inbound-header-value-never-forwarded"
    });
    let client = upstream_client();
    let expected_auth = format!("Bearer {pool_key}");

    let response = client
        .execute_codex(
            "req-codex-static-dispatch",
            &route,
            CodexEndpoint::Responses,
            &payload,
            &credentials,
            &HeaderMap::new(),
            &SecretScrubber::default(),
        )
        .await
        .expect("static native request should succeed after a pre-handoff retry");
    assert_eq!(response.status, StatusCode::OK);
    let body = response.body.text().await.expect("response body should be readable");
    assert!(body.contains("static-response"));

    let requests = provider.requests();
    assert_eq!(requests.len(), 2, "both retry attempts must use the configured credentials");
    for request in &requests {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v1/responses");
        assert_eq!(request.values("authorization"), vec![expected_auth.as_str()]);
        assert_eq!(request.values("x-upstream-api-key"), vec![corporate]);
        assert_eq!(request.values("x-static-extra"), vec![extra]);
        assert!(request.values("chatgpt-account-id").is_empty());
        assert!(request.values("x-pokrov-api-key").is_empty());
        assert_eq!(request.json_body(), payload);
        assert!(!request
            .values("authorization")
            .iter()
            .any(|value| value.contains("inbound-header-value-never-forwarded")));
    }

    let compact_provider =
        spawn_scripted_provider(vec![ResponseScript::json(r#"{"id":"static-compact"}"#)]);
    let compact_base = format!("{}/v1", compact_provider.base_url);
    let compact_route = codex_route(
        &compact_base,
        "/responses",
        0,
        codex_headers(corporate, extra),
    );
    let response = client
        .execute_codex(
            "req-codex-static-compact",
            &compact_route,
            CodexEndpoint::Compact,
            &payload,
            &credentials,
            &HeaderMap::new(),
            &SecretScrubber::default(),
        )
        .await
        .expect("static compact request should succeed");
    assert_eq!(response.status, StatusCode::OK);
    let compact_requests = compact_provider.requests();
    assert_eq!(compact_requests.len(), 1);
    let request = &compact_requests[0];
    assert_eq!(request.path, "/v1/responses/compact");
    assert_eq!(request.values("authorization"), vec![expected_auth.as_str()]);
    assert_eq!(request.values("x-upstream-api-key"), vec![corporate]);
    assert_eq!(request.values("x-static-extra"), vec![extra]);
    assert!(request.values("chatgpt-account-id").is_empty());
    assert!(request.values("x-pokrov-api-key").is_empty());
    assert_eq!(request.json_body(), payload);
}
