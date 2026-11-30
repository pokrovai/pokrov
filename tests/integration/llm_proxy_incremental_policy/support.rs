//! Shared fixtures for the incremental Chat output-policy tests.

use std::{
    io,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};
use axum::{
    body::Body,
    extract::State,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Router,
};
use bytes::Bytes;
use futures_util::StreamExt;
use pokrov_core::{
    rehydrate::{event_boundary_end, RehydrationMap, TokenDeriver},
    types::{
        CategoryActions, CustomRule, DetectionCategory, EvaluateRequest, EvaluationMode,
        EvaluatorConfig, PathClass, PolicyAction, PolicyProfile,
    },
    SanitizationEngine,
};
use pokrov_runtime::bootstrap::RuntimeHandle;
use serde_json::{json, Value};
use tokio::{
    net::TcpListener,
    sync::{oneshot, Notify},
    time::sleep,
};
use crate::llm_proxy_test_support::{write_key_file, write_runtime_config};
pub const RUNTIME_KEY: &str = "incremental-policy-test-key";
pub const PROVIDER_KEY: &str = "incremental-provider-key-7f21";
pub const REHYDRATION_KEY: &str = "incremental-rehydration-key-9a44";
pub const MODEL: &str = "incremental-policy";
pub const PROFILE: &str = "custom";
pub const FRAGMENT_A: &str = "acme\"corp";
pub const FRAGMENT_B: &str = "globex\"corp";
pub const FRAGMENT_C: &str = "initech\"corp";
pub const AUDIT_PAYLOAD_SENTINEL: &str = "PAYLOAD-SENTINEL-DO-NOT-LOG";
pub const POST_LIMIT_SENTINEL: &str = "POST-LIMIT-PROVIDER-SENTINEL";
pub const TRANSPORT_PARTIAL_SENTINEL: &str = "PARTIAL-TRANSPORT-SENTINEL";
pub const LATE_BLOCK_SENTINEL: &str = "BLOCKED-LATER-SENTINEL";

pub const UPSTREAM_ERROR_FRAME: &str =
    "data: {\"error\":{\"code\":\"upstream_error\",\"message\":\"upstream stream failed\"}}\n\n";
pub const INPUT_LIMIT_FRAME: &str = concat!(
    "data: {\"error\":{\"code\":\"upstream_error\",",
    "\"message\":\"upstream stream exceeded the configured buffer limit\"}}\n\n"
);
pub const POLICY_BLOCKED_FRAME: &str = concat!(
    "data: {\"error\":{\"code\":\"policy_blocked\",",
    "\"message\":\"Stream output blocked by policy.\"}}\n\n"
);

#[derive(Clone)]
pub enum ProviderMode {
    Static { body: Vec<u8>, chunk_size: usize, abort_after: Option<usize> },
    Gated { prefix: Vec<u8>, suffix: Vec<u8> },
}

impl ProviderMode {
    pub fn static_body(body: impl Into<Vec<u8>>) -> Self {
        Self::Static { body: body.into(), chunk_size: usize::MAX, abort_after: None }
    }

    pub fn chunked(body: impl Into<Vec<u8>>, chunk_size: usize) -> Self {
        Self::Static { body: body.into(), chunk_size: chunk_size.max(1), abort_after: None }
    }

    pub fn aborted(body: impl Into<Vec<u8>>, abort_after: usize) -> Self {
        Self::Static { body: body.into(), chunk_size: 64, abort_after: Some(abort_after.max(1)) }
    }

    pub fn gated(prefix: impl Into<Vec<u8>>, suffix: impl Into<Vec<u8>>) -> Self {
        Self::Gated { prefix: prefix.into(), suffix: suffix.into() }
    }
}

#[derive(Clone)]
struct ProviderState {
    mode: ProviderMode,
    gate: Arc<Notify>,
    hits: Arc<AtomicUsize>,
}

pub struct TestProvider {
    pub base_url: String,
    gate: Arc<Notify>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl TestProvider {
    pub async fn start(mode: ProviderMode) -> Self {
        let gate = Arc::new(Notify::new());
        let hits = Arc::new(AtomicUsize::new(0));
        let state = ProviderState { mode, gate: Arc::clone(&gate), hits };
        let app = Router::new()
            .route("/v1/chat/completions", post(provider_handler))
            .with_state(state);
        let listener =
            TcpListener::bind("127.0.0.1:0").await.expect("test provider listener should bind");
        let addr = listener.local_addr().expect("test provider address");
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                })
                .await;
        });
        Self {
            base_url: format!("http://{addr}/v1"),
            gate,
            shutdown_tx: Some(shutdown_tx),
            task,
        }
    }

    pub fn release(&self) {
        self.gate.notify_one();
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = self.task.await;
    }
}

async fn provider_handler(State(state): State<ProviderState>, _body: Bytes) -> Response {
    state.hits.fetch_add(1, Ordering::Relaxed);
    let stream = match state.mode.clone() {
        ProviderMode::Static { body, chunk_size, abort_after } => {
            let end = abort_after.unwrap_or(body.len()).min(body.len());
            let mut items: Vec<Result<Bytes, io::Error>> = Vec::new();
            let mut offset = 0usize;
            while offset < end {
                let next = (offset + chunk_size).min(end);
                items.push(Ok(Bytes::copy_from_slice(&body[offset..next])));
                offset = next;
            }
            let chunks = futures_util::stream::iter(items);
            if abort_after.is_some() {
                // Let response headers reach the client before the body error,
                // mirroring a provider transport failure mid-stream.
                chunks
                    .chain(futures_util::stream::once(async {
                        sleep(std::time::Duration::from_millis(10)).await;
                        Err(io::Error::new(io::ErrorKind::BrokenPipe, "provider abort"))
                    }))
                    .boxed()
            } else {
                chunks.boxed()
            }
        }
        ProviderMode::Gated { prefix, suffix } => {
            let gate = Arc::clone(&state.gate);
            let prefix = futures_util::stream::once(async move {
                Ok::<_, io::Error>(Bytes::from(prefix))
            });
            let suffix = futures_util::stream::once(async move {
                gate.notified().await;
                Ok::<_, io::Error>(Bytes::from(suffix))
            });
            prefix.chain(suffix).boxed()
        }
    };
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(stream),
    )
        .into_response()
}

pub fn token_for(fragment: &str) -> String {
    let deriver = TokenDeriver::new(REHYDRATION_KEY.as_bytes());
    let mut map = RehydrationMap::new();
    map.token_for(&deriver, fragment)
}

pub fn runtime_config(provider_base: &str, max_buffer_bytes: usize) -> String {
    let runtime_key = write_key_file(RUNTIME_KEY);
    let provider_key = write_key_file(PROVIDER_KEY);
    let rehydration_key = write_key_file(REHYDRATION_KEY);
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
      profile: {profile}
sanitization:
  enabled: true
  default_profile: {profile}
  rehydration_key: file:{rehydration_key}
  profiles:
    {profile}:
      mode_default: enforce
      categories:
        secrets: allow
        pii: allow
        corporate_markers: allow
        custom: allow
      mask_visible_suffix: 4
      custom_rules:
        - id: custom.token_a
          category: custom
          pattern: 'acme"corp'
          action: replace
          replacement: "[PKV_TOKEN]"
          priority: 100
          enabled: true
        - id: custom.token_b
          category: custom
          pattern: 'globex"corp'
          action: replace
          replacement: "[PKV_TOKEN]"
          priority: 100
          enabled: true
        - id: custom.token_c
          category: custom
          pattern: 'initech"corp'
          action: replace
          replacement: "[PKV_TOKEN]"
          priority: 100
          enabled: true
        - id: custom.mask
          category: custom
          pattern: "mask-me-1234"
          action: mask
          priority: 200
          enabled: true
        - id: custom.redact
          category: custom
          pattern: "redact-me"
          action: redact
          priority: 200
          enabled: true
        - id: custom.replace
          category: custom
          pattern: "replace-me"
          action: replace
          replacement: "REPLACED"
          priority: 200
          enabled: true
        - id: custom.block
          category: custom
          pattern: "block-me"
          action: block
          priority: 300
          enabled: true
llm:
  providers:
    - id: incremental
      base_url: {provider_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
  routes:
    - model: {model}
      provider_id: incremental
      output_sanitization: true
      enabled: true
  defaults:
    profile_id: {profile}
    output_sanitization: true
    stream_sanitization_max_buffer_bytes: {max_buffer_bytes}
"#,
        runtime_key = runtime_key.display(),
        provider_key = provider_key.display(),
        rehydration_key = rehydration_key.display(),
        profile = PROFILE,
        model = MODEL,
        max_buffer_bytes = max_buffer_bytes,
    )
}

pub async fn start_runtime(provider_base: &str, max_buffer_bytes: usize) -> RuntimeHandle {
    let config_path = write_runtime_config(&runtime_config(provider_base, max_buffer_bytes));
    pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start")
}

pub fn chat_request(content: &str, stream: bool) -> Value {
    json!({
        "model": MODEL,
        "stream": stream,
        "messages": [{"role": "user", "content": content}],
        "metadata": {"profile": PROFILE}
    })
}

pub fn content_event(content: &str) -> String {
    sse_event(&json!({
        "id": "chatcmpl-incremental",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": MODEL,
        "choices": [{"index": 0, "delta": {"content": content}, "finish_reason": null}]
    }))
}

pub fn reasoning_event(content: &str) -> String {
    sse_event(&json!({
        "id": "chatcmpl-incremental",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": MODEL,
        "choices": [{
            "index": 0,
            "delta": {"reasoning_content": content},
            "finish_reason": null
        }]
    }))
}

pub fn tool_event(arguments: &str) -> String {
    sse_event(&json!({
        "id": "chatcmpl-incremental",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": MODEL,
        "choices": [{
            "index": 0,
            "delta": {"tool_calls": [{
                "index": 0,
                "id": "call_incremental",
                "type": "function",
                "function": {"name": "lookup", "arguments": arguments}
            }]},
            "finish_reason": null
        }]
    }))
}

pub fn sse_event(payload: &Value) -> String {
    format!("data: {}\n\n", serde_json::to_string(payload).expect("SSE payload should serialize"))
}

pub fn done_event() -> String {
    "data: [DONE]\n\n".to_string()
}

pub fn split_frames(body: &str) -> (Vec<&str>, &str) {
    let bytes = body.as_bytes();
    let mut frames = Vec::new();
    let mut cursor = 0usize;
    while let Some(offset) = event_boundary_end(&bytes[cursor..]) {
        let end = cursor + offset;
        frames.push(&body[cursor..end]);
        cursor = end;
    }
    (frames, &body[cursor..])
}

pub fn frame_values(body: &str) -> Vec<Value> {
    split_frames(body)
        .0
        .into_iter()
        .flat_map(|frame| frame.lines())
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .filter(|payload| *payload != "[DONE]")
        .map(|payload| {
            serde_json::from_str(payload)
                .unwrap_or_else(|error| panic!("SSE payload must stay JSON: {error}"))
        })
        .collect()
}

pub fn content_values(body: &str, field: &str) -> String {
    let mut out = String::new();
    for payload in frame_values(body) {
        let Some(choices) = payload.get("choices").and_then(Value::as_array) else { continue };
        for choice in choices {
            if let Some(value) = choice
                .get("delta")
                .and_then(|delta| delta.get(field))
                .and_then(Value::as_str)
            {
                out.push_str(value);
            }
        }
    }
    out
}

pub fn content_for_choice(body: &str, choice_index: u64, field: &str) -> String {
    let mut out = String::new();
    for payload in frame_values(body) {
        let Some(choices) = payload.get("choices").and_then(Value::as_array) else { continue };
        for choice in choices {
            if choice.get("index").and_then(Value::as_u64) != Some(choice_index) {
                continue;
            }
            if let Some(value) = choice
                .get("delta")
                .and_then(|delta| delta.get(field))
                .and_then(Value::as_str)
            {
                out.push_str(value);
            }
        }
    }
    out
}

pub fn tool_arguments_for_choice(body: &str, choice_index: u64) -> String {
    let mut out = String::new();
    for payload in frame_values(body) {
        let Some(choices) = payload.get("choices").and_then(Value::as_array) else { continue };
        for choice in choices {
            if choice.get("index").and_then(Value::as_u64) != Some(choice_index) {
                continue;
            }
            let Some(calls) = choice
                .get("delta")
                .and_then(|delta| delta.get("tool_calls"))
                .and_then(Value::as_array)
            else {
                continue;
            };
            for call in calls {
                if let Some(arguments) = call
                    .get("function")
                    .and_then(|function| function.get("arguments"))
                    .and_then(Value::as_str)
                {
                    out.push_str(arguments);
                }
            }
        }
    }
    out
}

pub fn parity_profile() -> PolicyProfile {
    let rule = |id: &str,
                pattern: &str,
                action: PolicyAction,
                replacement: Option<&str>| CustomRule {
        rule_id: id.to_string(),
        category: DetectionCategory::Custom,
        pattern: pattern.to_string(),
        action,
        priority: 100,
        replacement_template: replacement.map(str::to_string),
        enabled: true,
        deterministic: None,
    };
    PolicyProfile {
        profile_id: PROFILE.to_string(),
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
        custom_rules: vec![
            rule("custom.token_a", "acme\"corp", PolicyAction::Replace, Some("[PKV_TOKEN]")),
            rule("custom.token_b", "globex\"corp", PolicyAction::Replace, Some("[PKV_TOKEN]")),
            rule("custom.token_c", "initech\"corp", PolicyAction::Replace, Some("[PKV_TOKEN]")),
            rule("custom.mask", "mask-me-1234", PolicyAction::Mask, None),
            rule("custom.redact", "redact-me", PolicyAction::Redact, None),
            rule("custom.replace", "replace-me", PolicyAction::Replace, Some("REPLACED")),
            rule("custom.block", "block-me", PolicyAction::Block, None),
        ],
        ner_enabled: false,
    }
}
pub fn parity_engine() -> SanitizationEngine {
    let profile = parity_profile();
    SanitizationEngine::new(EvaluatorConfig {
        default_profile: PROFILE.to_string(),
        rehydration_key: Some(REHYDRATION_KEY.to_string()),
        profiles: std::collections::BTreeMap::from([(PROFILE.to_string(), profile)]),
    })
    .expect("parity engine should build")
}
pub fn input_policy_summary(
    engine: &SanitizationEngine,
    content: &str,
) -> (u32, PolicyAction, u32) {
    let outcome = engine
        .evaluate_with_rehydration(EvaluateRequest {
            request_id: "req-incremental".to_string(),
            profile_id: PROFILE.to_string(),
            mode: EvaluationMode::Enforce,
            payload: json!({"messages": [{"role": "user", "content": content}]}),
            path_class: PathClass::Llm,
            effective_language: "en".to_string(),
            entity_scope_filters: Vec::new(),
            recognizer_family_filters: Vec::new(),
            allowlist_additions: Vec::new(),
        })
        .expect("input evaluation should succeed");
    let spans = outcome.rehydration.spans_total();
    (
        outcome.result.decision.rule_hits_total,
        outcome.result.decision.final_action,
        spans,
    )
}
pub fn audit_events(logs: &str, request_id: &str) -> Vec<Value> {
    logs.lines()
        .filter(|line| line.contains(request_id))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| {
            event["fields"]["action"].as_str() == Some("audit")
                && event["fields"]["request_id"].as_str() == Some(request_id)
        })
        .collect()
}
pub async fn wait_for_audit(logs: &Arc<Mutex<Vec<u8>>>, request_id: &str) -> String {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let text = crate::llm_proxy_test_support::captured_logs(logs);
        if !audit_events(&text, request_id).is_empty() {
            return text;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for terminal audit for {request_id}: {text}"
        );
        sleep(std::time::Duration::from_millis(10)).await;
    }
}
