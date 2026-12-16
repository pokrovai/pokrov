use super::*;

#[tokio::test]
async fn codex_native_dual_account_selects_passthrough() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let static_provider = start_codex_provider(Vec::new()).await;
    let passthrough_provider = start_codex_provider(vec![
        CodexProviderResponse::Json {
            status: 200,
            body: native_success("resp-dual-pass-1"),
        },
        CodexProviderResponse::Json {
            status: 200,
            body: native_success("resp-dual-pass-alias"),
        },
    ])
    .await;
    let app = codex_app_with_config(
        options(&static_provider.base_url, metrics),
        dual_config(&static_provider.base_url, &passthrough_provider.base_url),
        resolved_keys(),
        resolved_headers(),
    )
    .await;

    for (request_id, model, expected_id) in [
        ("req-dual-pass-1", DUAL_MODEL, "resp-dual-pass-1"),
        ("req-dual-pass-alias", DUAL_ALIAS, "resp-dual-pass-alias"),
    ] {
        let headers = with_inbound_corporate(
            with_account(
                with_oauth(gateway_key_headers(request_id), "client-oauth-token"),
                "client-account-id",
            ),
            "inbound-hostile-key",
        );
        let (status, body) =
            send_status_body(&app, codex_request(RESPONSES_PATH, headers, payload(model))).await;
        assert_eq!(status, StatusCode::OK, "{request_id}: {body}");
        assert_eq!(body["id"], expected_id, "{request_id}");
    }

    assert_eq!(static_provider.request_count(), 0, "passthrough shape must not select static");
    assert_eq!(passthrough_provider.request_count(), 2);
    let captured = passthrough_provider.captured_requests().await;
    for (request, expected_model) in captured
        .iter()
        .zip([DUAL_MODEL, "dual-alias-passthrough"])
    {
        assert_eq!(request.path, "/v1/responses");
        assert_eq!(request.values("authorization"), vec!["Bearer client-oauth-token"]);
        assert_eq!(request.values("chatgpt-account-id"), vec!["client-account-id"]);
        assert_eq!(
            request.values("x-dual-provider-header"),
            vec![PASSTHROUGH_HEADER_VALUE]
        );
        assert!(request.values("x-pokrov-api-key").is_empty());
        assert!(!request.contains_value("inbound-hostile-key"));
        assert_eq!(request.json_body()["model"], expected_model);
    }
    static_provider.shutdown().await;
    passthrough_provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_dual_gateway_key_only_selects_static() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let static_provider = start_codex_provider(vec![
        CodexProviderResponse::Json {
            status: 200,
            body: native_success("resp-dual-static-1"),
        },
        CodexProviderResponse::Json {
            status: 200,
            body: native_success("resp-dual-static-oauth-ignored"),
        },
        CodexProviderResponse::Json {
            status: 200,
            body: native_success("resp-dual-static-alias"),
        },
    ])
    .await;
    let passthrough_provider = start_codex_provider(Vec::new()).await;
    let app = codex_app_with_config(
        options(&static_provider.base_url, metrics),
        dual_config(&static_provider.base_url, &passthrough_provider.base_url),
        resolved_keys(),
        resolved_headers(),
    )
    .await;

    let (status, body) = send_status_body(
        &app,
        codex_request(
            RESPONSES_PATH,
            gateway_key_headers("req-dual-static-1"),
            payload(DUAL_MODEL),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], "resp-dual-static-1");

    let headers = with_inbound_corporate(
        with_oauth(gateway_key_headers("req-dual-static-oauth"), "ignored-oauth-token"),
        "inbound-hostile-key",
    );
    let (status, body) =
        send_status_body(&app, codex_request(RESPONSES_PATH, headers, payload(DUAL_MODEL))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], "resp-dual-static-oauth-ignored");

    let (status, body) = send_status_body(
        &app,
        codex_request(
            RESPONSES_PATH,
            gateway_key_headers("req-dual-static-alias"),
            payload(DUAL_ALIAS),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], "resp-dual-static-alias");

    assert_eq!(passthrough_provider.request_count(), 0, "static shape must not select passthrough");
    assert_eq!(static_provider.request_count(), 3);
    let captured = static_provider.captured_requests().await;
    for request in &captured {
        assert_eq!(request.values("authorization"), vec![format!("Bearer {STATIC_KEY}").as_str()]);
        assert!(request.values("chatgpt-account-id").is_empty());
        assert_eq!(request.values("x-dual-provider-header"), vec![STATIC_HEADER_VALUE]);
        assert!(request.values("x-pokrov-api-key").is_empty());
        assert!(!request.contains_value("ignored-oauth-token"));
        assert!(!request.contains_value("inbound-hostile-key"));
    }
    assert_eq!(captured[0].json_body()["model"], DUAL_MODEL);
    assert_eq!(captured[1].json_body()["model"], DUAL_MODEL);
    assert_eq!(captured[2].json_body()["model"], "dual-alias-static");
    static_provider.shutdown().await;
    passthrough_provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_dual_rejects_half_shapes_before_dispatch() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let static_provider = start_codex_provider(Vec::new()).await;
    let passthrough_provider = start_codex_provider(Vec::new()).await;
    let app = codex_app_with_config(
        options(&static_provider.base_url, metrics),
        dual_config(&static_provider.base_url, &passthrough_provider.base_url),
        resolved_keys(),
        resolved_headers(),
    )
    .await;

    let headers = with_account(gateway_key_headers("req-dual-missing-oauth"), "client-account");
    let (status, body) =
        send_status_body(&app, codex_request(RESPONSES_PATH, headers, payload(DUAL_MODEL))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "upstream_credential_missing");

    let gateway_oauth = format!("Bearer {GATEWAY_KEY}");
    for (request_id, authorization) in [
        ("req-dual-basic-oauth", "Basic abc".to_string()),
        ("req-dual-equals-gateway", gateway_oauth),
    ] {
        let headers = with_raw_authorization(
            with_account(gateway_key_headers(request_id), "client-account"),
            &authorization,
        );
        let (status, body) =
            send_status_body(&app, codex_request(RESPONSES_PATH, headers, payload(DUAL_MODEL))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{request_id}: {body}");
        assert_eq!(body["error"]["code"], "upstream_credential_invalid");
        assert!(!body.to_string().contains(GATEWAY_KEY), "{request_id}: {body}");
    }

    let mut duplicate_oauth = with_account(gateway_key_headers("req-dual-dup-oauth"), "client-account");
    duplicate_oauth.append(header::AUTHORIZATION, HeaderValue::from_static("Bearer oauth-one"));
    duplicate_oauth.append(header::AUTHORIZATION, HeaderValue::from_static("Bearer oauth-two"));
    let (status, body) = send_status_body(
        &app,
        codex_request(RESPONSES_PATH, duplicate_oauth, payload(DUAL_MODEL)),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "upstream_credential_invalid");

    for (request_id, account) in [
        ("req-dual-account-blank", ""),
        ("req-dual-account-space", "   "),
        ("req-dual-account-comma", "acct-a, acct-b"),
        ("req-dual-account-internal-space", "acct a"),
    ] {
        let headers = with_account(
            with_oauth(gateway_key_headers(request_id), "valid-oauth"),
            account,
        );
        let (status, body) =
            send_status_body(&app, codex_request(RESPONSES_PATH, headers, payload(DUAL_MODEL))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{request_id}: {body}");
        assert_api_error(&body, "invalid_request", INVALID_ACCOUNT_MESSAGE);
    }

    let mut duplicate_account = with_account(
        with_oauth(gateway_key_headers("req-dual-dup-account"), "valid-oauth"),
        "acct-1",
    );
    duplicate_account.append("chatgpt-account-id", HeaderValue::from_static("acct-2"));
    let mut non_text_account = with_oauth(
        gateway_key_headers("req-dual-nontext-account"),
        "valid-oauth",
    );
    non_text_account.insert(
        "chatgpt-account-id",
        HeaderValue::from_bytes(b"\x80").expect("non-text account"),
    );
    for (request_id, headers) in [
        ("req-dual-dup-account", duplicate_account),
        ("req-dual-nontext-account", non_text_account),
    ] {
        let (status, body) =
            send_status_body(&app, codex_request(RESPONSES_PATH, headers, payload(DUAL_MODEL))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{request_id}: {body}");
        assert_api_error(&body, "invalid_request", INVALID_ACCOUNT_MESSAGE);
    }

    let headers = with_account(
        with_oauth(gateway_key_headers("req-dual-static-only-account"), "valid-oauth"),
        "client-account",
    );
    let (status, body) = send_status_body(
        &app,
        codex_request(RESPONSES_PATH, headers, payload(STATIC_ONLY_MODEL)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_api_error(&body, "invalid_request", STATIC_ACCOUNT_FORBIDDEN_MESSAGE);

    let headers = with_oauth(
        gateway_key_headers("req-dual-passthrough-only-no-account"),
        "valid-oauth",
    );
    let (status, body) = send_status_body(
        &app,
        codex_request(RESPONSES_PATH, headers, payload(PASSTHROUGH_ONLY_MODEL)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_api_error(&body, "invalid_request", INVALID_ACCOUNT_MESSAGE);

    assert_eq!(static_provider.request_count(), 0, "rejections must not dispatch static");
    assert_eq!(passthrough_provider.request_count(), 0, "rejections must not dispatch passthrough");
    static_provider.shutdown().await;
    passthrough_provider.shutdown().await;
}

#[tokio::test]
async fn codex_native_dual_gateway_bearer_with_account_is_rejected() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let static_provider = start_codex_provider(vec![CodexProviderResponse::Json {
        status: 200,
        body: native_success("resp-dual-bearer-static"),
    }])
    .await;
    let passthrough_provider = start_codex_provider(Vec::new()).await;
    let mut options = options(&static_provider.base_url, metrics);
    options.allow_single_bearer_passthrough = true;
    let app = codex_app_with_config(
        options,
        dual_config(&static_provider.base_url, &passthrough_provider.base_url),
        resolved_keys(),
        resolved_headers(),
    )
    .await;

    let headers = with_account(
        with_raw_authorization(
            base_headers("req-dual-bearer-account"),
            &format!("Bearer {GATEWAY_KEY}"),
        ),
        "client-account",
    );
    let (status, body) =
        send_status_body(&app, codex_request(RESPONSES_PATH, headers, payload(DUAL_MODEL))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"]["code"], "passthrough_requires_api_key_gateway_auth");
    assert_eq!(static_provider.request_count(), 0, "account shape must not fall back to static");

    let headers = with_raw_authorization(
        base_headers("req-dual-bearer-static"),
        &format!("Bearer {GATEWAY_KEY}"),
    );
    let (status, body) =
        send_status_body(&app, codex_request(RESPONSES_PATH, headers, payload(DUAL_MODEL))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], "resp-dual-bearer-static");
    assert_eq!(passthrough_provider.request_count(), 0);
    assert_eq!(static_provider.request_count(), 1);
    let captured = static_provider.captured_requests().await;
    assert_eq!(captured[0].values("authorization"), vec![format!("Bearer {STATIC_KEY}").as_str()]);
    assert!(captured[0].values("chatgpt-account-id").is_empty());
    assert_eq!(captured[0].values("x-dual-provider-header"), vec![STATIC_HEADER_VALUE]);

    let mut mixed = with_raw_authorization(
        base_headers("req-dual-bearer-mixed"),
        &format!("Bearer {GATEWAY_KEY}"),
    );
    mixed.insert("x-pokrov-api-key", HeaderValue::from_static("   "));
    let (status, body) =
        send_status_body(&app, codex_request(RESPONSES_PATH, mixed, payload(DUAL_MODEL))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"]["code"], "gateway_unauthorized");
    assert_eq!(static_provider.request_count(), 1);
    assert_eq!(passthrough_provider.request_count(), 0);
    static_provider.shutdown().await;
    passthrough_provider.shutdown().await;
}
