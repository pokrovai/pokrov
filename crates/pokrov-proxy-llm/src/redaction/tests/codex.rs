use std::sync::Arc;

use http::header::{HeaderMap, HeaderName, HeaderValue};
use pokrov_config::model::GuardCarrier;

use super::{SecretScrubber, REDACTED};
use crate::types::{CodexCredentials, RouteMatchKind, RouteResolution};

fn codex_route(header_name: &str, header_value: &str) -> RouteResolution {
    let mut value = HeaderValue::from_str(header_value).expect("test header should be valid");
    value.set_sensitive(true);
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_bytes(header_name.as_bytes()).expect("test header name should be valid"),
        value,
    );

    RouteResolution {
        provider_id: "codex-native-provider".to_string(),
        provider_profile_id: None,
        base_url: "https://codex-gateway.example/v1".to_string(),
        effective_upstream_path: "/responses".to_string(),
        codex_passthrough: true,
        upstream_auth_mode: None,
        canonical_model: "gpt-5.4".to_string(),
        match_kind: RouteMatchKind::Canonical,
        matched_pattern: None,
        api_key: None,
        upstream_headers: Arc::new(headers),
        timeout_ms: 1_000,
        retry_budget: 0,
        output_sanitization: true,
        guard_carrier: GuardCarrier::None,
        guard_plan: None,
        stream_sanitization_max_buffer_bytes: 1024,
    }
}

#[test]
fn codex_scrubber_redacts_json_escaped_overlapping_credentials() {
    let bearer = "oauth\"-\\-sentinel";
    let account = "account\"-\\-sentinel";
    let corporate = format!("{bearer}-corporate");
    let route = codex_route("x-upstream-api-key", &corporate);
    let credentials = CodexCredentials::new(
        bearer.to_string(),
        HeaderValue::from_str(account).expect("account header should be valid"),
    );
    assert!(credentials.account_id().expect("account header").is_sensitive());
    let scrubber = SecretScrubber::for_codex(&route, &credentials);

    let mut payload = serde_json::json!({
        "oauth": bearer,
        "account": account,
        "corporate": corporate,
        "overlap": format!("{corporate}/{bearer}"),
    });
    let escaped_fixture = payload.to_string();
    assert!(escaped_fixture.contains("\\\""), "fixture must require JSON escaping");
    assert!(escaped_fixture.contains("\\\\"), "fixture must require JSON escaping");

    assert!(scrubber.redact_json_in_place(&mut payload));
    let redacted = payload.to_string();

    assert_eq!(payload["oauth"], REDACTED);
    assert_eq!(payload["account"], REDACTED);
    assert_eq!(payload["corporate"], REDACTED);
    assert_eq!(payload["overlap"], format!("{REDACTED}/{REDACTED}"));
    for secret in [bearer, account, corporate.as_str()] {
        let serialized = serde_json::to_string(secret).expect("secret should serialize");
        let escaped = serialized.trim_matches('"');
        assert!(!redacted.contains(escaped), "escaped secret survived: {escaped}");
    }
}

#[test]
fn codex_scrubber_retains_nonempty_short_credentials() {
    let route = codex_route("x-upstream-api-key", "w");
    let credentials = CodexCredentials::new("q".to_string(), HeaderValue::from_static("z"));
    let scrubber = SecretScrubber::for_codex(&route, &credentials);
    let mut payload = serde_json::json!({"bearer": "q", "account": "z", "corporate": "w"});

    assert!(scrubber.redact_json_in_place(&mut payload));
    assert_eq!(payload["bearer"], REDACTED);
    assert_eq!(payload["account"], REDACTED);
    assert_eq!(payload["corporate"], REDACTED);

    let legacy = SecretScrubber::new(["q", "z", "w"]);
    assert!(legacy.is_empty(), "the legacy scrubber keeps its four-byte floor");
}

#[test]
fn codex_scrubber_static_registers_pool_and_all_header_values() {
    let pool = "pool-key\"-\\-static-7f21";
    let corporate = format!("{pool}-corporate");
    let extra = "extra-header-secret-3b90";
    let mut headers = HeaderMap::new();
    for (name, value) in [
        ("x-upstream-api-key", corporate.as_str()),
        ("x-extra-static", extra),
    ] {
        let mut value = HeaderValue::from_str(value).expect("header value should be valid");
        value.set_sensitive(true);
        headers.insert(HeaderName::from_static(name), value);
    }
    let mut route = codex_route("x-upstream-api-key", &corporate);
    route.upstream_headers = Arc::new(headers);
    let credentials = CodexCredentials::from_static_key(pool.to_string());
    assert!(credentials.account_id().is_none());
    let scrubber = SecretScrubber::for_codex(&route, &credentials);

    assert!(scrubber.contains_secret(pool.as_bytes()));
    assert!(scrubber.contains_secret(corporate.as_bytes()));
    assert!(scrubber.contains_secret(extra.as_bytes()));

    let mut payload = serde_json::json!({
        "secret_key": pool,
        pool: "value-for-secret-key",
        "nested": {
            corporate.clone(): format!("overlap-{corporate}-{pool}-{extra}"),
            "corporate_value": corporate,
            "escaped": pool,
            "extra_value": extra,
        },
    });
    let escaped_fixture = payload.to_string();
    assert!(escaped_fixture.contains("\\\""), "fixture must require JSON escaping");
    assert!(escaped_fixture.contains("\\\\"), "fixture must require JSON escaping");

    assert!(scrubber.redact_json_in_place(&mut payload));
    let redacted = payload.to_string();

    assert_eq!(payload["secret_key"], REDACTED);
    assert!(payload.get(pool).is_none(), "secret-bearing key must be redacted");
    assert_eq!(payload[REDACTED], "value-for-secret-key");
    assert_eq!(payload["nested"]["corporate_value"], REDACTED);
    assert_eq!(payload["nested"]["escaped"], REDACTED);
    assert_eq!(payload["nested"]["extra_value"], REDACTED);
    assert_eq!(
        payload["nested"][REDACTED],
        format!("overlap-{REDACTED}-{REDACTED}-{REDACTED}")
    );
    for secret in [pool, corporate.as_str(), extra] {
        let serialized = serde_json::to_string(secret).expect("secret should serialize");
        let escaped = serialized.trim_matches('"');
        assert!(!redacted.contains(escaped), "escaped secret survived: {escaped}");
    }

    let short_route = codex_route("x-upstream-api-key", "w");
    let short_credentials = CodexCredentials::from_static_key("q".to_string());
    let short_scrubber = SecretScrubber::for_codex(&short_route, &short_credentials);
    assert!(short_scrubber.contains_secret(b"q"));
    assert!(short_scrubber.contains_secret(b"w"));
    let mut short_payload = serde_json::json!({"bearer": "q", "corporate": "w"});
    assert!(short_scrubber.redact_json_in_place(&mut short_payload));
    assert_eq!(short_payload["bearer"], REDACTED);
    assert_eq!(short_payload["corporate"], REDACTED);
}
