//! Native Codex request-auth fail-closed tests.

use std::{collections::BTreeMap, sync::Arc};

use http::{HeaderMap, StatusCode};
use pokrov_config::{
    model::{LlmConfig, ResponseMetadataMode},
    UpstreamAuthMode,
};
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::json;

use crate::{
    errors::LLMProxyError,
    handler::LLMProxyHandler,
    routing::ProviderRouteTable,
    types::{CodexEndpoint, UpstreamCredentialOrigin},
};

use super::test_support::{allow_engine, audit_for, spawn_scripted_provider};

const REQUEST_ID: &str = "req-codex-auth";

#[tokio::test]
async fn codex_input_fails_closed_without_request_auth() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let provider = spawn_scripted_provider(Vec::new());
    let config: LlmConfig = serde_json::from_value(json!({
        "providers": [{
            "id": "corporate",
            "base_url": provider.base_url.clone(),
            "upstream_path": "/responses",
            "codex_passthrough": true,
            "upstream_auth_mode": "static",
            "auth": {"api_key": "env:STATIC_KEY", "headers": {}},
            "timeout_ms": 30000,
            "retry_budget": 0,
            "enabled": true
        }],
        "routes": [{
            "model": "gpt-5.4",
            "provider_id": "corporate",
            "output_sanitization": true,
            "enabled": true
        }],
        "defaults": {
            "profile_id": "strict",
            "output_sanitization": true,
            "stream_sanitization_max_buffer_bytes": 1048576
        }
    }))
    .expect("static config should deserialize");
    let keys = BTreeMap::from([("corporate".to_string(), "configured-key-sentinel".to_string())]);
    let routes = ProviderRouteTable::from_config(&config, &keys, &BTreeMap::new())
        .expect("static route table should build");
    let handler = LLMProxyHandler::new(
        Some(Arc::new(allow_engine())),
        metrics.clone(),
        routes,
        ResponseMetadataMode::Enabled,
        #[cfg(feature = "llm_payload_trace")]
        None,
    )
    .expect("handler should build");
    let (audit, receiver) = audit_for(&metrics, REQUEST_ID, CodexEndpoint::Responses);
    let error = match handler
        .handle_codex(
            REQUEST_ID.to_string(),
            CodexEndpoint::Responses,
            json!({"model": "gpt-5.4", "input": "hello"}),
            "strict",
            UpstreamAuthMode::Static,
            None,
            HeaderMap::new(),
            audit,
        )
        .await
    {
        Ok(_) => panic!("a resolved route without request auth must fail closed"),
        Err(error) => error,
    };
    assert!(matches!(error, LLMProxyError::InvalidRequest { .. }));
    assert_eq!(error.code().as_str(), "invalid_request");
    assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);
    assert_eq!(provider.request_count(), 0, "no upstream dispatch may occur");
    let events: Vec<_> = receiver.try_iter().collect();
    assert_eq!(events.len(), 1, "exactly one terminal audit event");
    assert_eq!(events[0].1, Some("rejected"));
    assert_eq!(events[0].0.block_reason, Some("invalid_request"));
    assert_eq!(events[0].0.auth_mode, "static");
    assert_eq!(events[0].0.credential_origin, UpstreamCredentialOrigin::Config);
}
