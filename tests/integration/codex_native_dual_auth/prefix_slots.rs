use super::*;

#[tokio::test]
async fn codex_native_dual_longest_prefix_wins() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let static_provider = start_codex_provider(vec![
        CodexProviderResponse::Json {
            status: 200,
            body: native_success("resp-dual-shared-static"),
        },
        CodexProviderResponse::Json {
            status: 200,
            body: native_success("resp-dual-team-static"),
        },
    ])
    .await;
    let passthrough_provider = start_codex_provider(vec![
        CodexProviderResponse::Json {
            status: 200,
            body: native_success("resp-dual-shared-passthrough"),
        },
        CodexProviderResponse::Json {
            status: 200,
            body: native_success("resp-dual-team-alpha"),
        },
    ])
    .await;
    let app = codex_app_with_config(
        options(&static_provider.base_url, metrics),
        wildcard_config(&static_provider.base_url, &passthrough_provider.base_url),
        resolved_keys(),
        resolved_headers(),
    )
    .await;

    let (status, body) = send_status_body(
        &app,
        codex_request(
            RESPONSES_PATH,
            gateway_key_headers("req-dual-shared-static"),
            payload("shared-team/topic"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], "resp-dual-shared-static");
    assert_eq!(static_provider.request_count(), 1);
    assert_eq!(passthrough_provider.request_count(), 0);

    let headers = with_account(
        with_oauth(gateway_key_headers("req-dual-shared-passthrough"), "client-oauth"),
        "client-account",
    );
    let (status, body) = send_status_body(
        &app,
        codex_request(RESPONSES_PATH, headers, payload("shared-team/topic")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], "resp-dual-shared-passthrough");
    assert_eq!(passthrough_provider.request_count(), 1);

    // The longer passthrough-only prefix wins even when the credential shape
    // is static (no account); the passthrough contract then rejects it.
    let headers = with_oauth(gateway_key_headers("req-dual-longest-account"), "client-oauth");
    let (status, body) = send_status_body(
        &app,
        codex_request(RESPONSES_PATH, headers, payload("team/alpha-v2")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_api_error(&body, "invalid_request", INVALID_ACCOUNT_MESSAGE);
    assert_eq!(static_provider.request_count(), 1);
    assert_eq!(passthrough_provider.request_count(), 1);

    let headers = with_account(
        with_oauth(gateway_key_headers("req-dual-longest-pass"), "client-oauth"),
        "client-account",
    );
    let (status, body) = send_status_body(
        &app,
        codex_request(RESPONSES_PATH, headers, payload("team/alpha-v2")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], "resp-dual-team-alpha");
    assert_eq!(passthrough_provider.request_count(), 2);

    let (status, body) = send_status_body(
        &app,
        codex_request(
            RESPONSES_PATH,
            gateway_key_headers("req-dual-team-static"),
            payload("team/beta"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], "resp-dual-team-static");
    assert_eq!(static_provider.request_count(), 2);

    let headers = with_account(
        with_oauth(gateway_key_headers("req-dual-team-account"), "client-oauth"),
        "client-account",
    );
    let (status, body) = send_status_body(
        &app,
        codex_request(RESPONSES_PATH, headers, payload("team/beta")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_api_error(&body, "invalid_request", STATIC_ACCOUNT_FORBIDDEN_MESSAGE);
    assert_eq!(static_provider.request_count(), 2);
    assert_eq!(passthrough_provider.request_count(), 2);

    let static_requests = static_provider.captured_requests().await;
    assert_eq!(static_requests.len(), 2);
    assert_eq!(static_requests[0].json_body()["model"], "shared-team/topic");
    assert_eq!(static_requests[1].json_body()["model"], "team/beta");
    for request in &static_requests {
        assert_eq!(request.values("authorization"), vec![format!("Bearer {STATIC_KEY}").as_str()]);
        assert_eq!(request.values("x-dual-provider-header"), vec![STATIC_HEADER_VALUE]);
        assert!(request.values("chatgpt-account-id").is_empty());
    }
    let passthrough_requests = passthrough_provider.captured_requests().await;
    assert_eq!(passthrough_requests.len(), 2);
    assert_eq!(passthrough_requests[0].json_body()["model"], "shared-team/topic");
    assert_eq!(passthrough_requests[1].json_body()["model"], "team/alpha-v2");
    for request in &passthrough_requests {
        assert_eq!(request.values("authorization"), vec!["Bearer client-oauth"]);
        assert_eq!(request.values("chatgpt-account-id"), vec!["client-account"]);
        assert_eq!(
            request.values("x-dual-provider-header"),
            vec![PASSTHROUGH_HEADER_VALUE]
        );
    }
    static_provider.shutdown().await;
    passthrough_provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_dual_unusable_slot_does_not_fallback() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let static_provider = start_codex_provider(Vec::new()).await;
    let passthrough_provider = start_codex_provider(vec![CodexProviderResponse::Json {
        status: 200,
        body: native_success("resp-dual-pass-after-unusable"),
    }])
    .await;
    let app = codex_app_with_config(
        options(&static_provider.base_url, metrics),
        dual_config(&static_provider.base_url, &passthrough_provider.base_url),
        BTreeMap::new(),
        resolved_headers(),
    )
    .await;

    let (status, body) = send_status_body(
        &app,
        codex_request(
            RESPONSES_PATH,
            gateway_key_headers("req-dual-unusable-static"),
            payload(DUAL_MODEL),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "upstream_unavailable");
    assert_eq!(static_provider.request_count(), 0);
    assert_eq!(passthrough_provider.request_count(), 0, "unusable static slot must not fall back");

    let headers = with_account(
        with_oauth(gateway_key_headers("req-dual-unusable-pass"), "client-oauth"),
        "client-account",
    );
    let (status, body) = send_status_body(
        &app,
        codex_request(RESPONSES_PATH, headers, payload(DUAL_MODEL)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], "resp-dual-pass-after-unusable");
    assert_eq!(static_provider.request_count(), 0);
    assert_eq!(passthrough_provider.request_count(), 1);
    let captured = passthrough_provider.captured_requests().await;
    assert_eq!(captured[0].values("authorization"), vec!["Bearer client-oauth"]);
    assert_eq!(captured[0].values("chatgpt-account-id"), vec!["client-account"]);
    assert_eq!(captured[0].values("x-dual-provider-header"), vec![PASSTHROUGH_HEADER_VALUE]);
    static_provider.shutdown().await;
    passthrough_provider.shutdown().await;
}
