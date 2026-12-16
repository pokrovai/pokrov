use std::sync::Arc;

use http::{HeaderMap, HeaderName, HeaderValue};
use pokrov_config::model::GuardCarrier;
use serde_json::json;

use super::{
    error_type_token, extract_error_fields, sanitize_response_headers,
    strip_secret_error_fields, MetaValue, MAX_ERROR_BODY_BYTES,
};
use crate::{
    redaction::SecretScrubber,
    types::{CodexCredentials, RouteMatchKind, RouteResolution},
};

fn extract(value: serde_json::Value) -> Vec<(&'static str, MetaValue)> {
    extract_error_fields(&serde_json::to_vec(&value).expect("json body"))
}

fn field<'a>(
    fields: &'a [(&'static str, MetaValue)],
    name: &str,
) -> Option<&'a MetaValue> {
    fields.iter().find(|(key, _)| *key == name).map(|(_, value)| value)
}

fn token(value: &str) -> MetaValue {
    MetaValue::Token(value.to_string())
}

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("header name"),
            HeaderValue::from_str(value).expect("header value"),
        );
    }
    map
}

#[test]
fn extract_keeps_all_valid_allowlisted_fields() {
    let fields = extract(json!({
        "error": {
            "type": "usage_limit_reached",
            "code": "rate_limit_exceeded",
            "plan_type": "plus",
            "message": "The usage limit has been reached, please retry (soon).",
            "resets_at": 1797429612,
            "resets_in_seconds": 5469,
            "limit_window_minutes": 300,
            "eligible_promo": null,
            "extra": {"nested": ["object"]}
        }
    }));
    assert_eq!(field(&fields, "type"), Some(&token("usage_limit_reached")));
    assert_eq!(field(&fields, "code"), Some(&token("rate_limit_exceeded")));
    assert_eq!(field(&fields, "plan_type"), Some(&token("plus")));
    assert_eq!(
        field(&fields, "message"),
        Some(&token("The usage limit has been reached, please retry (soon)."))
    );
    assert_eq!(field(&fields, "resets_at"), Some(&MetaValue::Number(1797429612)));
    assert_eq!(field(&fields, "resets_in_seconds"), Some(&MetaValue::Number(5469)));
    assert_eq!(field(&fields, "limit_window_minutes"), Some(&MetaValue::Number(300)));
    assert_eq!(fields.len(), 7, "unknown fields must be dropped: {fields:?}");
    assert_eq!(error_type_token(&fields), Some("usage_limit_reached"));
}

#[test]
fn extract_rejects_invalid_tokens_messages_and_numbers() {
    for bad in ["", "UPPER", "1start", "_start", "has-hyphen", "with space", &"a".repeat(65)] {
        let fields = extract(json!({"error": {"type": bad}}));
        assert!(fields.is_empty(), "type must reject {bad:?}");
    }
    let fields = extract(json!({
        "error": {
            "type": "a",
            "plan_type": &"b".repeat(64),
            "code": "mixed_Case"
        }
    }));
    assert_eq!(field(&fields, "type"), Some(&token("a")));
    assert_eq!(field(&fields, "plan_type"), Some(&token(&"b".repeat(64))));
    assert_eq!(field(&fields, "code"), None);

    let valid_chars = "Letters space .,;:!?'()\"";
    let fields = extract(json!({"error": {"message": valid_chars}}));
    assert_eq!(field(&fields, "message"), Some(&token(valid_chars)));
    for bad in [
        "has digit 1",
        "has-hyphen",
        "has_underscore",
        "path/to",
        "back\\slash",
        "user@example",
        "a=b",
        "non ascii café",
        "",
        "control\nline",
        &"a".repeat(201),
    ] {
        let fields = extract(json!({"error": {"message": bad}}));
        assert!(fields.is_empty(), "message must reject {bad:?}");
    }
    let fields = extract(json!({"error": {"message": 42}}));
    assert!(fields.is_empty(), "non-string message must be dropped");

    for bad in [
        json!(-1),
        json!(1.5),
        json!("1797429612"),
        json!(true),
        json!(null),
        json!([1]),
        json!({"value": 1}),
        json!(1_000_000_000_001u64),
    ] {
        let fields = extract(json!({
            "error": {"resets_at": bad, "resets_in_seconds": bad, "limit_window_minutes": bad}
        }));
        assert!(fields.is_empty(), "number field must reject {bad}");
    }
    let fields = extract(json!({
        "error": {"resets_at": 0, "resets_in_seconds": 1_000_000_000_000u64}
    }));
    assert_eq!(field(&fields, "resets_at"), Some(&MetaValue::Number(0)));
    assert_eq!(
        field(&fields, "resets_in_seconds"),
        Some(&MetaValue::Number(1_000_000_000_000))
    );
}

#[test]
fn extract_bounds_body_size_and_requires_valid_json() {
    assert!(extract_error_fields(b"not json").is_empty());
    assert!(extract_error_fields(b"[]").is_empty());
    let valid = br#"{"error":{"type":"usage_limit_reached"}}"#;
    let mut padded = valid.to_vec();
    padded.resize(MAX_ERROR_BODY_BYTES, b' ');
    assert_eq!(
        extract_error_fields(&padded),
        vec![("type", token("usage_limit_reached"))],
        "exactly 8192 bytes is accepted"
    );
    padded.push(b' ');
    assert!(
        extract_error_fields(&padded).is_empty(),
        "bodies larger than 8192 bytes yield no fields"
    );
}

#[test]
fn extract_falls_back_to_top_level_type_and_code_only() {
    let fields = extract(json!({
        "type": "top_type",
        "code": "top_code",
        "message": "Top message",
        "plan_type": "plus",
        "resets_at": 10,
        "error": "not an object"
    }));
    assert_eq!(fields, vec![("type", token("top_type")), ("code", token("top_code"))]);

    let fields = extract(json!({"type": "top_only", "message": "ignored"}));
    assert_eq!(fields, vec![("type", token("top_only"))]);

    let fields = extract(json!({
        "type": "ignored_root_type",
        "error": {"code": "error_code"}
    }));
    assert_eq!(fields, vec![("code", token("error_code"))]);
    assert_eq!(error_type_token(&fields), None);
}

#[test]
fn sanitize_headers_keeps_only_allowlisted_quota_headers() {
    let sanitized = sanitize_response_headers(&headers(&[
        ("X-Codex-Plan-Type", "plus"),
        ("x-codex-active-limit", "5_hour"),
        ("x-codex-limit-reached", "true"),
        ("x-codex-primary-used-percent", "100"),
        ("x-codex-primary-reset-after-seconds", "5470"),
        ("x-codex-secondary-used-percent", "12.5"),
        ("x-codex-credits-balance", "7"),
        ("x-codex-additional-limit", "ok"),
        ("x-codex-code-review-used", "0"),
        ("x-codex-bengalfox-value", "A-z_0.9"),
        ("retry-after", "30"),
        ("x-codex-turn-state", "secret-turn"),
        ("x-codex-window-id", "secret-window"),
        ("x-codex-beta-features", "secret-beta"),
        ("x-codex-routing-hint", "secret-route"),
        ("x-codex-parent-thread-id", "secret-thread"),
        ("set-cookie", "session=secret"),
        ("cookie", "session=secret"),
        ("x-provider-detail", "secret-detail"),
        ("content-type", "application/json"),
    ]), &SecretScrubber::default());
    assert_eq!(sanitized.len(), 11, "only allowlisted headers: {sanitized:?}");
    for (name, expected) in [
        ("x-codex-plan-type", "plus"),
        ("x-codex-active-limit", "5_hour"),
        ("x-codex-limit-reached", "true"),
        ("x-codex-primary-used-percent", "100"),
        ("x-codex-primary-reset-after-seconds", "5470"),
        ("x-codex-secondary-used-percent", "12.5"),
        ("x-codex-credits-balance", "7"),
        ("x-codex-additional-limit", "ok"),
        ("x-codex-code-review-used", "0"),
        ("x-codex-bengalfox-value", "A-z_0.9"),
        ("retry-after", "30"),
    ] {
        assert_eq!(
            sanitized.get(name).and_then(|value| value.to_str().ok()),
            Some(expected),
            "header {name}"
        );
    }
    for name in [
        "x-codex-turn-state",
        "x-codex-window-id",
        "x-codex-beta-features",
        "x-codex-routing-hint",
        "x-codex-parent-thread-id",
        "set-cookie",
        "cookie",
        "x-provider-detail",
        "content-type",
    ] {
        assert!(!sanitized.contains_key(name), "header {name} must be dropped");
    }
    assert!(sanitized.keys().all(|name| name.as_str() == name.as_str().to_ascii_lowercase()));
}

#[test]
fn sanitize_headers_rejects_invalid_values_and_caps_at_32() {
    for (name, value) in [
        ("retry-after", "Wed, 21 Oct 2015 07:28:00 GMT"),
        ("retry-after", "12345678"),
        ("retry-after", ""),
        ("x-codex-plan-type", "plus extra"),
        ("x-codex-active-limit", "space value"),
        ("x-codex-limit-reached", &"a".repeat(65)),
        ("x-codex-credits-balance", ""),
    ] {
        let sanitized =
            sanitize_response_headers(&headers(&[(name, value)]), &SecretScrubber::default());
        assert!(
            sanitized.is_empty(),
            "header {name}={value:?} must be rejected: {sanitized:?}"
        );
    }
    assert_eq!(
        sanitize_response_headers(&headers(&[("retry-after", "1234567")]), &SecretScrubber::default())
            .len(),
        1
    );
    assert_eq!(
        sanitize_response_headers(
            &headers(&[("x-codex-plan-type", &"a".repeat(64))]),
            &SecretScrubber::default(),
        )
        .len(),
        1
    );

    let mut many = HeaderMap::new();
    for index in 0..40 {
        many.insert(
            HeaderName::from_bytes(format!("x-codex-primary-h{index}").as_bytes())
                .expect("name"),
            HeaderValue::from_str(&index.to_string()).expect("value"),
        );
    }
    let sanitized = sanitize_response_headers(&many, &SecretScrubber::default());
    assert_eq!(sanitized.len(), 32);
    assert!(sanitized.keys().all(|name| name.as_str().starts_with("x-codex-primary-")));

    let over_long = format!("x-codex-primary-{}", "a".repeat(64));
    let mut long_headers = HeaderMap::new();
    long_headers.insert(
        HeaderName::from_bytes(over_long.as_bytes()).expect("header name"),
        HeaderValue::from_static("1"),
    );
    assert!(
        sanitize_response_headers(&long_headers, &SecretScrubber::default()).is_empty(),
        "forwarded header names longer than 64 bytes must be rejected"
    );
}

fn native_scrubber(pool: &str, corporate: &str, numeric: &str) -> SecretScrubber {
    let mut headers = HeaderMap::new();
    for (name, value) in [("x-upstream-api-key", corporate), ("x-extra-static", numeric)] {
        let mut value = HeaderValue::from_str(value).expect("header value");
        value.set_sensitive(true);
        headers.insert(HeaderName::from_static(name), value);
    }
    let route = RouteResolution {
        provider_id: "codex-static".to_string(),
        provider_profile_id: None,
        base_url: "http://127.0.0.1:8080/backend-api/codex".to_string(),
        effective_upstream_path: "/responses".to_string(),
        codex_passthrough: true,
        upstream_auth_mode: Some(pokrov_config::UpstreamAuthMode::Static),
        canonical_model: "gpt-5.4".to_string(),
        match_kind: RouteMatchKind::Canonical,
        matched_pattern: None,
        api_key: Some(pool.to_string()),
        upstream_headers: Arc::new(headers),
        timeout_ms: 1_000,
        retry_budget: 0,
        output_sanitization: true,
        guard_carrier: GuardCarrier::None,
        guard_plan: None,
        stream_sanitization_max_buffer_bytes: 1024,
    };
    let credentials = CodexCredentials::from_static_key(pool.to_string());
    SecretScrubber::for_codex(&route, &credentials)
}

#[test]
fn codex_static_metadata_filters_secret_values_before_emission() {
    let scrubber = native_scrubber("zqxjwvkn", "mplkjhgf", "1234567890");
    let mut fields = extract(json!({
        "error": {
            "type": "usage_zqxjwvkn",
            "code": "code_mplkjhgf",
            "plan_type": "plan_zqxjwvkn_mplkjhgf",
            "message": "The usage limit zqxjwvkn mplkjhgf reached",
            "resets_at": 1234567890u64,
            "resets_in_seconds": 42,
            "limit_window_minutes": 300
        }
    }));
    strip_secret_error_fields(&mut fields, &scrubber);
    assert_eq!(fields.len(), 2, "only safe numbers survive: {fields:?}");
    assert_eq!(field(&fields, "resets_in_seconds"), Some(&MetaValue::Number(42)));
    assert_eq!(field(&fields, "limit_window_minutes"), Some(&MetaValue::Number(300)));
    for removed in ["type", "code", "plan_type", "message", "resets_at"] {
        assert_eq!(field(&fields, removed), None, "{removed} must be removed");
    }
    assert_eq!(error_type_token(&fields), None, "removed type must not be emitted");

    let mut safe = extract(json!({
        "error": {
            "type": "usage_limit_reached",
            "message": "The usage limit has been reached",
            "resets_at": 1797429612
        }
    }));
    strip_secret_error_fields(&mut safe, &scrubber);
    assert_eq!(error_type_token(&safe), Some("usage_limit_reached"));
    assert_eq!(field(&safe, "resets_at"), Some(&MetaValue::Number(1797429612)));

    let sanitized = sanitize_response_headers(&headers(&[
        ("x-codex-plan-type", "plan_zqxjwvkn"),
        ("x-codex-primary-zqxjwvkn", "100"),
        ("x-codex-primary-used-percent", "1234567890"),
        ("x-codex-secondary-used-percent", "12.5"),
        ("retry-after", "30"),
        ("x-codex-active-limit", "5_hour"),
    ]), &scrubber);
    assert_eq!(sanitized.len(), 3, "secret headers removed: {sanitized:?}");
    for name in ["x-codex-plan-type", "x-codex-primary-zqxjwvkn", "x-codex-primary-used-percent"] {
        assert!(!sanitized.contains_key(name), "{name} must be filtered");
    }
    for (name, expected) in [
        ("x-codex-secondary-used-percent", "12.5"),
        ("retry-after", "30"),
        ("x-codex-active-limit", "5_hour"),
    ] {
        assert_eq!(sanitized.get(name).and_then(|value| value.to_str().ok()), Some(expected));
    }
}
