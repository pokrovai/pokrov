use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use pokrov_proxy_llm::errors::LLMProxyError;

use super::{validate_codex_headers, validate_static_codex_headers};
use crate::{
    app::{GatewayAuthContext, GatewayAuthMechanism},
    error::ApiError,
};

fn gateway_auth(
    authenticated: bool,
    mechanism: Option<GatewayAuthMechanism>,
) -> GatewayAuthContext {
    GatewayAuthContext {
        authenticated,
        auth_subject: authenticated.then(|| "gw_subject".to_string()),
        auth_mechanism: mechanism,
        failure_reason: (!authenticated).then_some("invalid_gateway_auth"),
    }
}

fn api_key_auth() -> GatewayAuthContext {
    gateway_auth(true, Some(GatewayAuthMechanism::ApiKey))
}

fn bearer_auth() -> GatewayAuthContext {
    gateway_auth(true, Some(GatewayAuthMechanism::Bearer))
}

fn valid_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("x-pokrov-api-key", HeaderValue::from_static("gateway-key"));
    headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer oauth-token"));
    headers.insert("chatgpt-account-id", HeaderValue::from_static(" acct-1 "));
    headers
}

fn non_text_value() -> HeaderValue {
    HeaderValue::from_bytes(b"\x80").expect("obs-text header value should build")
}

fn assert_code<T: std::fmt::Debug>(result: Result<T, ApiError>, status: StatusCode, code: &str) {
    let error = result.expect_err("header validation must reject");
    assert_eq!(error.status, status, "unexpected status for {code}");
    assert_eq!(error.code, code);
    assert!(!error.message.is_empty());
}

#[test]
fn codex_headers_require_independent_gateway_and_bearer() {
    let headers = valid_headers();
    let validated = validate_codex_headers(&headers, &api_key_auth(), "req-1")
        .expect("complete independent credentials should validate");
    assert_eq!(validated.account_id, HeaderValue::from_static("acct-1"));
    assert!(validated.account_id.is_sensitive());
    assert_eq!(validated.bearer, "oauth-token");

    let mut headers = valid_headers();
    headers.remove("x-pokrov-api-key");
    assert_code(
        validate_codex_headers(&headers, &api_key_auth(), "req-1"),
        StatusCode::UNAUTHORIZED,
        "gateway_unauthorized",
    );

    let unauthenticated = gateway_auth(false, Some(GatewayAuthMechanism::ApiKey));
    assert_code(
        validate_codex_headers(&valid_headers(), &unauthenticated, "req-1"),
        StatusCode::UNAUTHORIZED,
        "gateway_unauthorized",
    );

    let mechanisms = [
        GatewayAuthMechanism::Bearer,
        GatewayAuthMechanism::InternalMtls,
        GatewayAuthMechanism::MeshMtls,
    ];
    for mechanism in mechanisms {
        let auth = gateway_auth(true, Some(mechanism));
        assert_code(
            validate_codex_headers(&valid_headers(), &auth, "req-1"),
            StatusCode::UNAUTHORIZED,
            "passthrough_requires_api_key_gateway_auth",
        );
        let mut headers = valid_headers();
        headers.remove("x-pokrov-api-key");
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer gateway-bearer"));
        assert_code(
            validate_codex_headers(&headers, &auth, "req-1"),
            StatusCode::UNAUTHORIZED,
            "passthrough_requires_api_key_gateway_auth",
        );
    }

    let mut no_auth = HeaderMap::new();
    no_auth.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic abc"));
    assert_code(
        validate_codex_headers(&no_auth, &unauthenticated, "req-1"),
        StatusCode::UNAUTHORIZED,
        "gateway_unauthorized",
    );

    let mut missing_bearer_and_account = valid_headers();
    missing_bearer_and_account.remove(header::AUTHORIZATION);
    missing_bearer_and_account.remove("chatgpt-account-id");
    assert_code(
        validate_codex_headers(&missing_bearer_and_account, &api_key_auth(), "req-1"),
        StatusCode::UNPROCESSABLE_ENTITY,
        "upstream_credential_missing",
    );

    let mut missing_account = valid_headers();
    missing_account.remove("chatgpt-account-id");
    assert_code(
        validate_codex_headers(&missing_account, &api_key_auth(), "req-1"),
        StatusCode::BAD_REQUEST,
        "invalid_request",
    );
}

#[test]
fn codex_headers_reject_duplicate_and_invalid_values() {
    let mut duplicate_gateway = valid_headers();
    duplicate_gateway.append("x-pokrov-api-key", HeaderValue::from_static("gateway-key"));
    assert_code(
        validate_codex_headers(&duplicate_gateway, &api_key_auth(), "req-1"),
        StatusCode::UNAUTHORIZED,
        "gateway_unauthorized",
    );

    let mut blank_gateway = valid_headers();
    blank_gateway.insert("x-pokrov-api-key", HeaderValue::from_static("   "));
    assert_code(
        validate_codex_headers(&blank_gateway, &api_key_auth(), "req-1"),
        StatusCode::UNAUTHORIZED,
        "gateway_unauthorized",
    );

    let mut non_text_gateway = valid_headers();
    non_text_gateway.insert("x-pokrov-api-key", non_text_value());
    assert_code(
        validate_codex_headers(&non_text_gateway, &api_key_auth(), "req-1"),
        StatusCode::UNAUTHORIZED,
        "gateway_unauthorized",
    );

    for malformed in [
        "Bearer",
        "Bearer   ",
        "Basic abc",
        "Bearer abc?def",
        "Bearer =abc",
        "Bearer abc=def",
        "Bearer oauth-token ",
        "Bearer token-a, token-b",
        "Bearer token-a token-b",
        "Bearer\t oauth-token",
    ] {
        let mut headers = valid_headers();
        headers.insert(header::AUTHORIZATION, HeaderValue::from_str(malformed).expect("value"));
        assert_code(
            validate_codex_headers(&headers, &api_key_auth(), "req-1"),
            StatusCode::UNPROCESSABLE_ENTITY,
            "upstream_credential_invalid",
        );
    }

    let mut non_text_bearer = valid_headers();
    non_text_bearer.insert(header::AUTHORIZATION, non_text_value());
    assert_code(
        validate_codex_headers(&non_text_bearer, &api_key_auth(), "req-1"),
        StatusCode::UNPROCESSABLE_ENTITY,
        "upstream_credential_invalid",
    );

    let mut duplicate_bearer = valid_headers();
    duplicate_bearer.append(header::AUTHORIZATION, HeaderValue::from_static("Bearer second"));
    assert_code(
        validate_codex_headers(&duplicate_bearer, &api_key_auth(), "req-1"),
        StatusCode::UNPROCESSABLE_ENTITY,
        "upstream_credential_invalid",
    );

    for invalid_account in ["", "   ", "acct-a, acct-b", "acct a"] {
        let mut headers = valid_headers();
        headers.insert("chatgpt-account-id", HeaderValue::from_str(invalid_account).expect("value"));
        assert_code(
            validate_codex_headers(&headers, &api_key_auth(), "req-1"),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        );
    }

    let mut non_text_account = valid_headers();
    non_text_account.insert("chatgpt-account-id", non_text_value());
    assert_code(
        validate_codex_headers(&non_text_account, &api_key_auth(), "req-1"),
        StatusCode::BAD_REQUEST,
        "invalid_request",
    );

    let mut duplicate_account = valid_headers();
    duplicate_account.append("chatgpt-account-id", HeaderValue::from_static("acct-2"));
    assert_code(
        validate_codex_headers(&duplicate_account, &api_key_auth(), "req-1"),
        StatusCode::BAD_REQUEST,
        "invalid_request",
    );
}

#[test]
fn codex_headers_accept_rfc6750_b64token() {
    for value in [
        "Bearer abc-._~+/123==",
        "bearer abc-._~+/123==",
        "BEARER abc-._~+/123==",
        "Bearer   abc-._~+/123==",
        "bearer    abc-._~+/123==",
    ] {
        let mut headers = valid_headers();
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static(value));
        let validated = validate_codex_headers(&headers, &api_key_auth(), "req-1")
            .expect("valid bearer form should validate");
        assert_eq!(validated.bearer, "abc-._~+/123==", "value: {value}");
        assert_eq!(validated.account_id, HeaderValue::from_static("acct-1"));
    }
}

#[test]
fn codex_headers_ignore_inbound_corporate_key() {
    let mut headers = valid_headers();
    headers.insert("x-upstream-api-key", HeaderValue::from_static("inbound-corporate"));
    let validated = validate_codex_headers(&headers, &api_key_auth(), "req-1")
        .expect("inbound corporate header must not affect validation");
    assert_eq!(validated.account_id, HeaderValue::from_static("acct-1"));

    headers.append("x-upstream-api-key", HeaderValue::from_static("   "));
    headers.append("x-upstream-api-key", non_text_value());
    assert!(validate_codex_headers(&headers, &api_key_auth(), "req-1").is_ok());

    let mut corporate_only = HeaderMap::new();
    corporate_only.insert("x-upstream-api-key", HeaderValue::from_static("gateway-key"));
    corporate_only.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer oauth-token"));
    corporate_only.insert("chatgpt-account-id", HeaderValue::from_static("acct-1"));
    assert_code(
        validate_codex_headers(&corporate_only, &gateway_auth(false, Some(GatewayAuthMechanism::ApiKey)), "req-1"),
        StatusCode::UNAUTHORIZED,
        "gateway_unauthorized",
    );
}

#[test]
fn codex_static_headers_accept_gateway_key_or_gateway_bearer() {
    let mut api_key_headers = HeaderMap::new();
    api_key_headers.insert("x-pokrov-api-key", HeaderValue::from_static("gateway-key"));
    api_key_headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer extra-oauth-token"),
    );
    validate_static_codex_headers(&api_key_headers, &api_key_auth(), "req-1")
        .expect("dedicated gateway key validates and extra OAuth bearer is not selected");

    let mut bearer_headers = HeaderMap::new();
    bearer_headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer gateway-bearer-token"),
    );
    validate_static_codex_headers(&bearer_headers, &bearer_auth(), "req-2")
        .expect("authenticated gateway bearer should validate");
}

#[test]
fn codex_static_headers_reject_account_presence() {
    let mut base = HeaderMap::new();
    base.insert("x-pokrov-api-key", HeaderValue::from_static("gateway-key"));
    base.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer extra-oauth-token"));
    validate_static_codex_headers(&base, &api_key_auth(), "req-base")
        .expect("dedicated gateway key without account should validate");

    for account in ["acct-1", "", "   ", "acct-a, acct-b"] {
        let mut headers = base.clone();
        headers.insert("chatgpt-account-id", HeaderValue::from_str(account).expect("value"));
        assert_code(
            validate_static_codex_headers(&headers, &api_key_auth(), "req-1"),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        );
    }

    let mut repeated = base.clone();
    repeated.append("chatgpt-account-id", HeaderValue::from_static("acct-1"));
    repeated.append("chatgpt-account-id", HeaderValue::from_static("acct-2"));
    assert_code(
        validate_static_codex_headers(&repeated, &api_key_auth(), "req-1"),
        StatusCode::BAD_REQUEST,
        "invalid_request",
    );

    let mut non_text = base.clone();
    non_text.insert("chatgpt-account-id", non_text_value());
    assert_code(
        validate_static_codex_headers(&non_text, &api_key_auth(), "req-1"),
        StatusCode::BAD_REQUEST,
        "invalid_request",
    );

    let mut bearer_with_account = HeaderMap::new();
    bearer_with_account.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer gateway-bearer-token"),
    );
    bearer_with_account.insert("chatgpt-account-id", HeaderValue::from_static("acct-1"));
    assert_code(
        validate_static_codex_headers(&bearer_with_account, &bearer_auth(), "req-1"),
        StatusCode::BAD_REQUEST,
        "invalid_request",
    );
}

#[test]
fn codex_static_headers_reject_missing_or_ambiguous_gateway() {
    let mut base = HeaderMap::new();
    base.insert("x-pokrov-api-key", HeaderValue::from_static("gateway-key"));
    base.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer extra-oauth-token"));

    let unauthenticated = gateway_auth(false, Some(GatewayAuthMechanism::ApiKey));
    assert_code(
        validate_static_codex_headers(&base, &unauthenticated, "req-1"),
        StatusCode::UNAUTHORIZED,
        "gateway_unauthorized",
    );
    assert_code(
        validate_static_codex_headers(&HeaderMap::new(), &gateway_auth(false, None), "req-1"),
        StatusCode::UNAUTHORIZED,
        "gateway_unauthorized",
    );
    assert_code(
        validate_static_codex_headers(&base, &gateway_auth(true, None), "req-1"),
        StatusCode::UNAUTHORIZED,
        "gateway_unauthorized",
    );

    for mechanism in [GatewayAuthMechanism::InternalMtls, GatewayAuthMechanism::MeshMtls] {
        assert_code(
            validate_static_codex_headers(
                &base,
                &gateway_auth(true, Some(mechanism)),
                "req-1",
            ),
            StatusCode::UNAUTHORIZED,
            "gateway_unauthorized",
        );
    }

    let mut missing = base.clone();
    missing.remove("x-pokrov-api-key");
    assert_code(
        validate_static_codex_headers(&missing, &api_key_auth(), "req-1"),
        StatusCode::UNAUTHORIZED,
        "gateway_unauthorized",
    );

    let mut duplicate = base.clone();
    duplicate.append("x-pokrov-api-key", HeaderValue::from_static("second-key"));
    assert_code(
        validate_static_codex_headers(&duplicate, &api_key_auth(), "req-1"),
        StatusCode::UNAUTHORIZED,
        "gateway_unauthorized",
    );

    let mut blank = base.clone();
    blank.insert("x-pokrov-api-key", HeaderValue::from_static("   "));
    assert_code(
        validate_static_codex_headers(&blank, &api_key_auth(), "req-1"),
        StatusCode::UNAUTHORIZED,
        "gateway_unauthorized",
    );

    let mut non_text = base.clone();
    non_text.insert("x-pokrov-api-key", non_text_value());
    assert_code(
        validate_static_codex_headers(&non_text, &api_key_auth(), "req-1"),
        StatusCode::UNAUTHORIZED,
        "gateway_unauthorized",
    );

    let mut missing_auth = HeaderMap::new();
    missing_auth.insert("x-upstream-api-key", HeaderValue::from_static("hostile-corporate"));
    assert_code(
        validate_static_codex_headers(&missing_auth, &bearer_auth(), "req-1"),
        StatusCode::UNAUTHORIZED,
        "gateway_unauthorized",
    );

    let mut multiple_auth = HeaderMap::new();
    multiple_auth.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer gateway-token"),
    );
    multiple_auth.append(header::AUTHORIZATION, HeaderValue::from_static("Bearer second-token"));
    assert_code(
        validate_static_codex_headers(&multiple_auth, &bearer_auth(), "req-1"),
        StatusCode::UNAUTHORIZED,
        "gateway_unauthorized",
    );

    let mut non_text_auth = HeaderMap::new();
    non_text_auth.insert(header::AUTHORIZATION, non_text_value());
    assert_code(
        validate_static_codex_headers(&non_text_auth, &bearer_auth(), "req-1"),
        StatusCode::UNAUTHORIZED,
        "gateway_unauthorized",
    );
}

#[test]
fn codex_protocol_headers_extract_allowlisted_and_reject_invalid() {
    let mut headers = HeaderMap::new();
    let allowed = [
        ("openai-beta", " responses=experimental "), ("originator", "codex_cli_rs"),
        ("user-agent", "agent/1.0"), ("version", "1.0"),
        ("session_id", "session"), ("conversation_id", "conversation"),
        ("x-codex-turn-state", "turn-state"), ("x-codex-turn-metadata", "turn-meta"),
        ("x-codex-window-id", "window"), ("x-codex-beta-features", "beta"),
        ("x-codex-routing-hint", "hint"), ("x-client-request-id", "client-request"),
    ];
    for (name, value) in allowed {
        headers.insert(name, HeaderValue::from_static(value));
    }
    for name in [
        "authorization", "chatgpt-account-id", "x-pokrov-api-key", "x-upstream-api-key",
        "x-api-key", "cookie", "host", "content-type", "content-length", "connection",
        "transfer-encoding", "accept", "accept-encoding", "x-unlisted",
    ] {
        headers.insert(name, HeaderValue::from_static("ignored"));
    }
    let forwarded = super::codex_protocol_headers(&headers).expect("allowlisted headers validate");
    assert_eq!(forwarded.len(), 12);
    let beta = forwarded.get("openai-beta").and_then(|value| value.to_str().ok());
    assert_eq!(beta, Some("responses=experimental"));
    assert!(!forwarded.contains_key("cookie") && !forwarded.contains_key("authorization"));
    let mut duplicate = HeaderMap::new();
    duplicate.insert("user-agent", HeaderValue::from_static("sentinel-a"));
    duplicate.append("user-agent", HeaderValue::from_static("sentinel-b"));
    let error = super::codex_protocol_headers(&duplicate).expect_err("duplicate must reject");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(error.code, "invalid_request");
    assert!(error.message.contains("User-Agent") && !error.message.contains("sentinel"));
    for bad in ["", "   "] {
        let mut blank = HeaderMap::new();
        blank.insert("session_id", HeaderValue::from_str(bad).expect("value"));
        assert!(super::codex_protocol_headers(&blank).is_err());
    }
    let mut too_long = HeaderMap::new();
    too_long.insert("originator", HeaderValue::from_str(&"a".repeat(8193)).expect("value"));
    assert!(super::codex_protocol_headers(&too_long).expect_err("oversized").message.contains("Originator"));
    let mut total = HeaderMap::new();
    total.insert("originator", HeaderValue::from_str(&"a".repeat(8192)).expect("value"));
    total.insert("session_id", HeaderValue::from_str(&"b".repeat(8192)).expect("value"));
    total.insert("x-client-request-id", HeaderValue::from_static("c"));
    assert!(super::codex_protocol_headers(&total).expect_err("total").message.contains("X-Client-Request-Id"));
}

#[test]
fn codex_errors_preserve_provider_account_status() {
    for status in [401u16, 403, 429] {
        let error = LLMProxyError::upstream_error_with_status(
            "req-1",
            Some("corporate".to_string()),
            Some(status),
            "provider-detail-sentinel",
        );
        let mapped = ApiError::from_llm_proxy_for_codex(error);
        assert_eq!(mapped.status, StatusCode::from_u16(status).expect("status"));
        assert_eq!(mapped.code, "upstream_error");
        assert_eq!(mapped.message, "upstream request failed");
        assert_eq!(mapped.request_id, "req-1");
        assert!(!mapped.message.contains("provider-detail-sentinel"));
    }

    for status in [400u16, 404, 500] {
        let error = LLMProxyError::upstream_error_with_status(
            "req-1",
            Some("corporate".to_string()),
            Some(status),
            "provider-detail-sentinel",
        );
        let mapped = ApiError::from_llm_proxy_for_codex(error);
        assert_eq!(mapped.status, StatusCode::BAD_GATEWAY);
        assert_eq!(mapped.code, "upstream_error");
        assert_eq!(mapped.message, "upstream request failed");
    }

    let unavailable = LLMProxyError::upstream_unavailable_with_status(
        "req-1",
        Some("corporate".to_string()),
        Some(503),
        "provider-detail-sentinel",
    );
    let mapped = ApiError::from_llm_proxy_for_codex(unavailable);
    assert_eq!(mapped.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(mapped.code, "upstream_unavailable");
    assert_eq!(mapped.message, "upstream provider is unavailable");

    let route_unavailable =
        LLMProxyError::route_unavailable("req-1", Some("corporate".to_string()), "secret");
    let mapped = ApiError::from_llm_proxy_for_codex(route_unavailable);
    assert_eq!(mapped.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(mapped.code, "upstream_unavailable");

    let transport = LLMProxyError::upstream_error("req-1", Some("corporate".to_string()), "secret");
    let mapped = ApiError::from_llm_proxy_for_codex(transport);
    assert_eq!(mapped.status, StatusCode::BAD_GATEWAY);
    assert_eq!(mapped.code, "upstream_error");

    let not_routed = LLMProxyError::model_not_routed("req-1", "unmatched-model-sentinel");
    let mapped = ApiError::from_llm_proxy_for_codex(not_routed);
    assert_eq!(mapped.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(mapped.code, "model_not_routed");
    assert_eq!(mapped.message, "requested model is not routed to a configured provider");
    assert!(!mapped.message.contains("unmatched-model-sentinel"));

    let invalid = LLMProxyError::invalid_request("req-1", "untrusted-detail-sentinel");
    let mapped = ApiError::from_llm_proxy_for_codex(invalid);
    assert_eq!(mapped.status, StatusCode::BAD_REQUEST);
    assert_eq!(mapped.code, "invalid_request");
    assert!(!mapped.message.contains("untrusted-detail-sentinel"));

    let unsupported = LLMProxyError::invalid_request(
        "req-1",
        "native Codex passthrough does not support active prompt guards",
    );
    let mapped = ApiError::from_llm_proxy_for_codex(unsupported);
    assert_eq!(mapped.status, StatusCode::BAD_REQUEST);
    assert_eq!(mapped.code, "unsupported_request_subset");

    let blocked = LLMProxyError::policy_blocked("req-1", "policy-detail-sentinel");
    let mapped = ApiError::from_llm_proxy_for_codex(blocked);
    assert_eq!(mapped.status, StatusCode::FORBIDDEN);
    assert_eq!(mapped.code, "policy_blocked");
    assert_eq!(mapped.message, "Request blocked by policy");
}

mod credential_shape;
