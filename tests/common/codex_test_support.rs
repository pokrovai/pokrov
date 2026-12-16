//! Shared fixture for native Codex router integration tests.
//!
//! The app is built from a real router and a real `LLMProxyHandler` over
//! test-owned loopback HTTP routes. Captured request bodies, selected headers
//! and attempt counts stay inside this fixture.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    body::Body,
    http::{header, HeaderMap, HeaderValue, Request},
    response::Response,
    Router,
};
use futures_util::StreamExt;
use pokrov_api::{
    app::{
        build_router, AppState, AuthState, LlmProxyState, McpProxyState, RateLimitState,
        ResolvedApiKeyBinding, SanitizationState,
    },
    middleware::rate_limit::RateLimiter,
};
use pokrov_config::{
    model::{LlmConfig, ResponseMetadataMode},
    rate_limit::RateLimitProfile,
    IdentitySource, UpstreamAuthMode,
};
use pokrov_core::{
    types::{
        CategoryActions, CustomRule, DetectionCategory, EvaluationMode, EvaluatorConfig,
        PolicyAction, PolicyProfile,
    },
    SanitizationEngine,
};
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use pokrov_proxy_llm::{handler::LLMProxyHandler, routing::ProviderRouteTable};
use pokrov_runtime::lifecycle::RuntimeLifecycle;
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::llm_proxy_test_support::captured_logs;

#[path = "codex_test_support_provider.rs"]
mod provider;
pub use provider::{
    start_codex_provider, CapturedCodexRequest, CodexProviderHandle, CodexProviderResponse,
};

/// Synthetic gateway API key bound to the strict policy profile.
pub const GATEWAY_KEY: &str = "gateway-key";
/// Synthetic configuration-owned corporate key expected upstream.
pub const CORPORATE_SECRET: &str = "corporate-secret-sentinel";
/// Configured corporate header name.
pub const CORPORATE_HEADER: &str = "X-Upstream-Api-Key";
/// Model configured on the native Codex provider.
pub const NATIVE_MODEL: &str = "gpt-5.4";
/// Marker blocked only by the strict integration test profile.
pub const BLOCKED_MARKER: &str = "FORBIDDEN_MARKER";
/// Native Responses path.
pub const RESPONSES_PATH: &str = "/backend-api/codex/responses";
/// Native compact Responses path.
pub const COMPACT_PATH: &str = "/backend-api/codex/responses/compact";

#[derive(Clone)]
pub struct CodexAppOptions {
    pub provider_base_url: String,
    pub metrics: Arc<RuntimeMetricsRegistry>,
    pub gateway_keys: Vec<ResolvedApiKeyBinding>,
    pub identity_profile_bindings: BTreeMap<String, String>,
    pub identity_rate_limit_bindings: BTreeMap<String, String>,
    pub rate_limit_profile: Option<RateLimitProfile>,
    pub allow_single_bearer_passthrough: bool,
    pub upstream_auth_mode: UpstreamAuthMode,
    pub provider_auth_mode: Option<UpstreamAuthMode>,
    pub provider_api_key: Option<String>,
    pub corporate_secret: String,
    pub output_sanitization: bool,
    pub rehydration_key: Option<String>,
    pub strict_rules: Vec<CustomRule>,
    pub provider_retry_budget: u8,
    pub stream_sanitization_max_buffer_bytes: usize,
    pub response_metadata_mode: ResponseMetadataMode,
}

impl CodexAppOptions {
    pub fn new(provider_base_url: &str, metrics: Arc<RuntimeMetricsRegistry>) -> Self {
        Self {
            provider_base_url: provider_base_url.to_string(),
            metrics,
            gateway_keys: vec![ResolvedApiKeyBinding {
                key: GATEWAY_KEY.to_string(),
                profile: "strict".to_string(),
            }],
            identity_profile_bindings: BTreeMap::new(),
            identity_rate_limit_bindings: BTreeMap::new(),
            rate_limit_profile: None,
            allow_single_bearer_passthrough: false,
            upstream_auth_mode: UpstreamAuthMode::Static,
            provider_auth_mode: Some(UpstreamAuthMode::Passthrough),
            provider_api_key: None,
            corporate_secret: CORPORATE_SECRET.to_string(),
            output_sanitization: false,
            rehydration_key: None,
            strict_rules: Vec::new(),
            provider_retry_budget: 0,
            stream_sanitization_max_buffer_bytes: 1_048_576,
            response_metadata_mode: ResponseMetadataMode::Enabled,
        }
    }
}

fn policy_profile(profile_id: &str, block_marker: bool, extra_rules: &[CustomRule]) -> PolicyProfile {
    let mut custom_rules = if block_marker {
        vec![CustomRule {
            rule_id: "custom.integration_marker".to_string(),
            category: DetectionCategory::Custom,
            pattern: BLOCKED_MARKER.to_string(),
            action: PolicyAction::Block,
            priority: 100,
            replacement_template: None,
            enabled: true,
            deterministic: None,
        }]
    } else {
        Vec::new()
    };
    custom_rules.extend(extra_rules.iter().cloned());
    PolicyProfile {
        profile_id: profile_id.to_string(),
        mode_default: EvaluationMode::Enforce,
        category_actions: CategoryActions {
            secrets: PolicyAction::Allow,
            pii: PolicyAction::Allow,
            corporate_markers: PolicyAction::Allow,
            custom: PolicyAction::Allow,
        },
        mask_visible_suffix: 4,
        max_hits_per_request: 4096,
        custom_rules_enabled: true,
        disabled_builtin_rules: Vec::new(),
        custom_rules,
        ner_enabled: false,
        dictionary_rules: Vec::new(),
    }
}

fn integration_engine(options: &CodexAppOptions) -> Arc<SanitizationEngine> {
    let config = EvaluatorConfig {
        default_profile: "strict".to_string(),
        rehydration_key: options.rehydration_key.clone(),
        profiles: BTreeMap::from([
            ("minimal".to_string(), policy_profile("minimal", false, &[])),
            (
                "strict".to_string(),
                policy_profile("strict", true, &options.strict_rules),
            ),
        ]),
    };
    Arc::new(SanitizationEngine::new(config).expect("integration engine should build"))
}

fn native_config(base_url: &str, options: &CodexAppOptions) -> LlmConfig {
    let effective_mode = options.provider_auth_mode.unwrap_or(options.upstream_auth_mode);
    let api_key_ref = match effective_mode {
        UpstreamAuthMode::Static => "env:POKROV_CODEX_STATIC_POOL_KEY",
        UpstreamAuthMode::Passthrough => "",
    };
    let mut value = json!({
        "providers": [{
            "id": "corporate",
            "base_url": base_url,
            "upstream_path": "/responses",
            "codex_passthrough": true,
            "auth": {
                "api_key": api_key_ref,
                "headers": { CORPORATE_HEADER: "env:UNUSED_CORPORATE_KEY" }
            },
            "timeout_ms": 5000,
            "retry_budget": options.provider_retry_budget,
            "enabled": true
        }],
        "routes": [{
            "model": NATIVE_MODEL,
            "provider_id": "corporate",
            "aliases": ["codex/gpt-5.4"],
            "output_sanitization": options.output_sanitization,
            "enabled": true
        }],
        "defaults": {
            "profile_id": "strict",
            "output_sanitization": options.output_sanitization,
            "stream_sanitization_max_buffer_bytes": options.stream_sanitization_max_buffer_bytes
        }
    });
    if let Some(mode) = options.provider_auth_mode {
        value["providers"][0]["upstream_auth_mode"] = json!(mode);
    }
    serde_json::from_value(value).expect("route config should deserialize")
}

/// Builds the production router with a real native handler over loopback HTTP.
pub async fn codex_app(options: CodexAppOptions) -> Router {
    let config = native_config(&options.provider_base_url, &options);
    let resolved_headers = BTreeMap::from([(
        "corporate".to_string(),
        BTreeMap::from([(
            CORPORATE_HEADER.to_string(),
            options.corporate_secret.clone(),
        )]),
    )]);
    let mut resolved_keys = BTreeMap::new();
    if let Some(key) = options.provider_api_key.as_ref() {
        resolved_keys.insert("corporate".to_string(), key.clone());
    }
    codex_app_with_config(options, config, resolved_keys, resolved_headers).await
}

/// Builds the production router over an explicit route table configuration.
pub async fn codex_app_with_config(
    options: CodexAppOptions,
    config: LlmConfig,
    resolved_provider_keys: BTreeMap<String, String>,
    resolved_provider_headers: BTreeMap<String, BTreeMap<String, String>>,
) -> Router {
    let evaluator = integration_engine(&options);
    let routes = ProviderRouteTable::from_config(
        &config,
        &resolved_provider_keys,
        &resolved_provider_headers,
    )
    .expect("route table should build");
    let handler = LLMProxyHandler::new(
        Some(evaluator.clone()),
        options.metrics.clone(),
        routes,
        ResponseMetadataMode::Enabled,
    )
    .expect("native handler should build");
    let catalog_data: Vec<Value> = handler
        .model_catalog()
        .iter()
        .map(|entry| {
            json!({
                "id": entry.id,
                "object": "model",
                "created": 0,
                "owned_by": "pokrov"
            })
        })
        .collect();
    let catalog_payload = Arc::new(
        serde_json::to_vec(&json!({ "object": "list", "data": catalog_data }))
            .expect("model catalog should serialize"),
    );

    let lifecycle = Arc::new(RuntimeLifecycle::new());
    lifecycle.set_config_loaded(true).await;
    lifecycle.set_llm_routes_loaded(true).await;
    lifecycle.set_mcp_routes_loaded(true).await;
    lifecycle.mark_ready().await;

    let rate_limit = match options.rate_limit_profile {
        Some(profile) => RateLimitState {
            enabled: true,
            limiter: Some(Arc::new(RateLimiter::new(
                "strict".to_string(),
                BTreeMap::from([("strict".to_string(), profile)]),
            ))),
        },
        None => RateLimitState::default(),
    };

    build_router(AppState {
        lifecycle,
        metrics: options.metrics.clone(),
        metrics_registry: options.metrics.clone(),
        sanitization: SanitizationState {
            enabled: true,
            evaluator: Some(evaluator),
            api_key_bindings: Arc::new(options.gateway_keys),
        },
        rate_limit,
        llm: LlmProxyState {
            enabled: true,
            handler: Some(Arc::new(handler)),
            model_catalog_payload: Some(catalog_payload),
            response_metadata_mode: options.response_metadata_mode,
        },
        mcp: McpProxyState::default(),
        auth: AuthState {
            upstream_auth_mode: options.upstream_auth_mode,
            allow_single_bearer_passthrough: options.allow_single_bearer_passthrough,
            identity_resolution_order: Arc::new(vec![IdentitySource::XPokrovClientId]),
            identity_profile_bindings: Arc::new(options.identity_profile_bindings),
            identity_rate_limit_bindings: Arc::new(options.identity_rate_limit_bindings),
            ..AuthState::default()
        },
    })
}

/// Builds JSON headers for a native Codex request.
pub fn codex_headers(gateway_key: &str, bearer: &str, account: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        "x-pokrov-api-key",
        HeaderValue::from_str(gateway_key).expect("gateway key value"),
    );
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {bearer}")).expect("authorization value"),
    );
    headers.insert(
        "chatgpt-account-id",
        HeaderValue::from_str(account).expect("account header value"),
    );
    headers
}

/// Builds a POST request with a JSON body and explicit headers.
pub fn codex_request(path: &str, headers: HeaderMap, body: Value) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri(path)
        .body(Body::from(serde_json::to_vec(&body).expect("request body encodes")))
        .expect("request builds");
    *request.headers_mut() = headers;
    request
}

/// Runs one router request to completion of its response head.
pub async fn send_router(app: &Router, request: Request<Body>) -> Response {
    app.clone()
        .oneshot(request)
        .await
        .expect("router request completes")
}

/// Decodes one JSON response body.
pub async fn response_json(response: Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body decodes");
    serde_json::from_slice(&bytes).expect("response body must be JSON")
}

/// Parses delivered SSE data frames from one rendered stream body.
pub fn sse_events(text: &str) -> Vec<Value> {
    text.split("\n\n")
        .filter_map(|frame| {
            frame
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .and_then(|data| serde_json::from_str(data).ok())
        })
        .collect()
}

/// Formats one native SSE event frame.
pub fn sse_event_frame(event_type: &str, mut value: Value) -> String {
    value["type"] = Value::from(event_type);
    format!(
        "event: {event_type}\ndata: {}\n\n",
        serde_json::to_string(&value).expect("event serializes")
    )
}

/// Formats the first approved native lifecycle event.
pub fn sse_created(sequence: u64, id: &str) -> String {
    sse_event_frame(
        "response.created",
        json!({
            "sequence_number": sequence,
            "response": {"id": id, "object": "response", "status": "in_progress", "output": []}
        }),
    )
}

/// Builds a streaming native Codex request with explicit credentials.
pub fn stream_codex_request(
    request_id: &str,
    bearer: &str,
    account: &str,
    payload: Value,
) -> Request<Body> {
    let mut headers = codex_headers(GATEWAY_KEY, bearer, account);
    headers.insert(
        "x-request-id",
        HeaderValue::from_str(request_id).expect("request id"),
    );
    codex_request(RESPONSES_PATH, headers, payload)
}

/// Reads one data stream to EOF and returns its UTF-8 body.
pub async fn read_data_stream(mut stream: axum::body::BodyDataStream) -> String {
    let mut bytes = Vec::new();
    while let Some(chunk) = tokio::time::timeout(Duration::from_secs(3), stream.next())
        .await
        .expect("stream chunk arrives before timeout")
    {
        bytes.extend_from_slice(&chunk.expect("stream chunk succeeds"));
    }
    String::from_utf8(bytes).expect("stream bytes are utf-8")
}

/// Collects metadata-only audit records for one request ID.
pub fn audit_records(logs: &str, request_id: &str) -> Vec<Value> {
    logs.lines()
        .filter(|line| line.contains(request_id))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| {
            event["fields"]["action"].as_str() == Some("audit")
                && event["fields"]["request_id"].as_str() == Some(request_id)
        })
        .collect()
}

/// Waits for the one terminal audit record of a request.
pub async fn wait_terminal_audit(logs: &Arc<Mutex<Vec<u8>>>, request_id: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let records = audit_records(&captured_logs(logs), request_id);
        if records.len() == 1 {
            return records.into_iter().next().expect("terminal audit record");
        }
        assert!(records.is_empty(), "duplicate audit records for {request_id}: {records:?}");
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for one terminal audit for {request_id}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Waits until the mock provider observes its response stream drop once.
pub async fn wait_for_stream_drop(provider: &CodexProviderHandle) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while provider.stream_drop_count() == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "mock provider stream was not dropped after cancellation"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(provider.stream_drop_count(), 1);
}
