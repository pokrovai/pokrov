use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use pokrov_config::UpstreamAuthMode;

use super::{assert_code, bearer_auth};
use super::super::validate_static_codex_headers;

#[test]
fn codex_credential_shape_follows_account_header_presence() {
    let no_account = HeaderMap::new();
    assert_eq!(
        super::super::codex_credential_shape(&no_account),
        UpstreamAuthMode::Static
    );

    for value in ["acct-1", "", "   ", "acct-a, acct-b", "acct a"] {
        let mut headers = HeaderMap::new();
        headers.insert(
            "chatgpt-account-id",
            HeaderValue::from_str(value).expect("account header value"),
        );
        assert_eq!(
            super::super::codex_credential_shape(&headers),
            UpstreamAuthMode::Passthrough,
            "account value {value:?}"
        );
    }

    let mut repeated = HeaderMap::new();
    repeated.insert("chatgpt-account-id", HeaderValue::from_static("acct-1"));
    repeated.append("chatgpt-account-id", HeaderValue::from_static("acct-2"));
    assert_eq!(
        super::super::codex_credential_shape(&repeated),
        UpstreamAuthMode::Passthrough
    );

    let mut non_text = HeaderMap::new();
    non_text.insert(
        "chatgpt-account-id",
        HeaderValue::from_bytes(b"\x80").expect("non-text header value"),
    );
    assert_eq!(
        super::super::codex_credential_shape(&non_text),
        UpstreamAuthMode::Passthrough
    );

    let mut unrelated = HeaderMap::new();
    unrelated.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer oauth"));
    unrelated.insert("x-pokrov-api-key", HeaderValue::from_static("gateway-key"));
    assert_eq!(
        super::super::codex_credential_shape(&unrelated),
        UpstreamAuthMode::Static
    );
}

#[test]
fn codex_static_gateway_bearer_with_api_key_header_is_rejected() {
    for value in ["gateway-key", "", "   "] {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer gateway-bearer"),
        );
        headers.insert(
            "x-pokrov-api-key",
            HeaderValue::from_str(value).expect("gateway key value"),
        );
        assert_code(
            validate_static_codex_headers(&headers, &bearer_auth(), "req-1"),
            StatusCode::UNAUTHORIZED,
            "gateway_unauthorized",
        );
    }

    let mut non_text = HeaderMap::new();
    non_text.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer gateway-bearer"),
    );
    non_text.insert(
        "x-pokrov-api-key",
        HeaderValue::from_bytes(b"\x80").expect("non-text header value"),
    );
    assert_code(
        validate_static_codex_headers(&non_text, &bearer_auth(), "req-1"),
        StatusCode::UNAUTHORIZED,
        "gateway_unauthorized",
    );

    let mut repeated = HeaderMap::new();
    repeated.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer gateway-bearer"),
    );
    repeated.append("x-pokrov-api-key", HeaderValue::from_static("first-key"));
    repeated.append("x-pokrov-api-key", HeaderValue::from_static("second-key"));
    assert_code(
        validate_static_codex_headers(&repeated, &bearer_auth(), "req-1"),
        StatusCode::UNAUTHORIZED,
        "gateway_unauthorized",
    );

    let mut bearer_only = HeaderMap::new();
    bearer_only.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer gateway-bearer"),
    );
    validate_static_codex_headers(&bearer_only, &bearer_auth(), "req-1")
        .expect("unambiguous gateway bearer without API key header validates");
}
