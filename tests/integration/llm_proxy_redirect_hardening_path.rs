use std::time::Duration;

use reqwest::StatusCode;

use super::llm_proxy_test_support::{
    start_mock_provider, write_key_file, write_runtime_config, MockProviderHandle,
    MockProviderMode,
};

const REDIRECT_BODY_MARKER: &str = "redirect-body-must-not-be-relayed";

fn redirect_config(
    runtime_key: &std::path::Path,
    provider_key: &std::path::Path,
    provider_base: &str,
    retry_budget: u8,
) -> String {
    format!(
        r#"
server:
  host: 127.0.0.1
  port: 0
logging:
  level: info
  format: json
shutdown:
  drain_timeout_ms: 300
  grace_period_ms: 900
security:
  api_keys:
    - key: file:{runtime_key}
      profile: strict
sanitization:
  enabled: false
llm:
  providers:
    - id: redirect-provider
      base_url: {provider_base}
      auth:
        api_key: file:{provider_key}
      timeout_ms: 1000
      retry_budget: {retry_budget}
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: redirect-provider
      output_sanitization: false
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
"#,
        runtime_key = runtime_key.display(),
        provider_key = provider_key.display(),
        provider_base = provider_base,
        retry_budget = retry_budget,
    )
}

async fn start_redirect_runtime(
    source: &MockProviderHandle,
    retry_budget: u8,
) -> (pokrov_runtime::bootstrap::RuntimeHandle, reqwest::Client) {
    let runtime_key_path = write_key_file("llm-test-key");
    let provider_key_path = write_key_file("provider-redirect-key");
    let config_path = write_runtime_config(&redirect_config(
        &runtime_key_path,
        &provider_key_path,
        &source.base_url,
        retry_budget,
    ));

    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .expect("client should build");
    (handle, client)
}

// `http::Uri` (and therefore tower-http's redirect resolver) accepts a port
// above u16::MAX, but `url::Url` rejects it. reqwest builds every redirect
// target with `Url`, so this Location reaches its builder-error path instead
// of being returned as an unresolved 3xx like `http://[::1`.
const URI_VALID_REQWEST_INVALID_LOCATION: &str = "http://example.com:99999/v1/chat/completions";

async fn assert_redirect_failure(response: reqwest::Response, forbidden: Option<&str>) {
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(
        response.headers().get("location").is_none(),
        "client response must not expose the upstream Location header"
    );
    let body = response.text().await.expect("error body should be readable");
    assert!(!body.contains(REDIRECT_BODY_MARKER), "redirect body must not be relayed");
    let parsed: serde_json::Value =
        serde_json::from_str(&body).expect("error body should be structured JSON");
    assert_eq!(parsed["error"]["code"], "upstream_error", "unexpected error body: {body}");
    if let Some(forbidden) = forbidden {
        assert!(
            !body.contains(forbidden),
            "client response must not expose redirect target {forbidden}: {body}"
        );
    }
}

fn redirect_request_body() -> serde_json::Value {
    serde_json::json!({
        "model": "gpt-4o-mini",
        "stream": false,
        "messages": [{"role": "user", "content": "hello"}]
    })
}

#[tokio::test]
async fn location_fixture_reaches_reqwest_builder_error_but_plain_redirect_does_not() {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client should build");

    let rejecting = start_mock_provider(MockProviderMode::Redirect {
        status: 307,
        location: Some(URI_VALID_REQWEST_INVALID_LOCATION.to_string()),
    })
    .await;
    let error = client
        .post(format!("{}/chat/completions", rejecting.base_url))
        .json(&redirect_request_body())
        .send()
        .await
        .expect_err("URI-valid but Url-invalid Location must fail during redirect construction");
    assert!(error.is_builder(), "expected reqwest builder error, got: {error}");
    rejecting.shutdown().await;

    let plain = start_mock_provider(MockProviderMode::Redirect {
        status: 307,
        location: Some("/v1/redirect-target".to_string()),
    })
    .await;
    let response = client
        .post(format!("{}/chat/completions", plain.base_url))
        .json(&redirect_request_body())
        .send()
        .await
        .expect("a plain redirect must return the unfollowed 3xx response");
    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
    plain.shutdown().await;
}

#[derive(Clone, Copy)]
enum RedirectKind {
    CrossOrigin,
    SameOriginDistinctPath,
    MissingLocation,
    UrlRejectedLocation,
}

#[tokio::test]
async fn llm_proxy_rejects_cross_origin_same_origin_missing_and_url_rejected_redirects() {
    for (label, status, kind) in [
        ("cross_origin_307", 307u16, RedirectKind::CrossOrigin),
        ("cross_origin_308", 308, RedirectKind::CrossOrigin),
        ("same_origin_distinct_path", 307, RedirectKind::SameOriginDistinctPath),
        ("missing_location", 302, RedirectKind::MissingLocation),
        ("url_rejected_location", 307, RedirectKind::UrlRejectedLocation),
    ] {
        let target = if matches!(kind, RedirectKind::CrossOrigin) {
            Some(
                start_mock_provider(MockProviderMode::Json {
                    status: 200,
                    body: serde_json::json!({
                        "id": "chatcmpl-target",
                        "object": "chat.completion",
                        "created": 1,
                        "model": "gpt-4o-mini",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "target"}}]
                    }),
                })
                .await,
            )
        } else {
            None
        };
        let location = match kind {
            RedirectKind::CrossOrigin => {
                Some(format!("{}/chat/completions", target.as_ref().expect("target").base_url))
            }
            RedirectKind::SameOriginDistinctPath => Some("/v1/redirect-target".to_string()),
            RedirectKind::MissingLocation => None,
            RedirectKind::UrlRejectedLocation => {
                Some(URI_VALID_REQWEST_INVALID_LOCATION.to_string())
            }
        };
        let source = start_mock_provider(MockProviderMode::Redirect {
            status,
            location: location.clone(),
        })
        .await;
        let (handle, client) = start_redirect_runtime(&source, 3).await;

        for stream in [false, true] {
            let response = client
                .post(format!("{}/v1/chat/completions", handle.base_url()))
                .header("authorization", "Bearer llm-test-key")
                .json(&serde_json::json!({
                    "model": "gpt-4o-mini",
                    "stream": stream,
                    "messages": [{"role": "user", "content": "hello"}]
                }))
                .send()
                .await
                .expect("request should complete");
            assert_redirect_failure(response, location.as_deref()).await;
        }

        // Each request reaches the configured endpoint exactly once; the retry
        // budget stays untouched because redirects are a hard failure.
        assert_eq!(
            source.request_count(),
            2,
            "{label}: configured endpoint must be hit once per JSON/stream request"
        );
        assert_eq!(
            source.redirect_target_request_count(),
            0,
            "{label}: same-origin redirect target path must never be hit"
        );
        if let Some(target) = &target {
            assert_eq!(target.request_count(), 0, "{label}: redirect target must not be hit");
        }

        handle.shutdown().await.expect("shutdown should succeed");
        source.shutdown().await;
        if let Some(target) = target {
            target.shutdown().await;
        }
    }
}
