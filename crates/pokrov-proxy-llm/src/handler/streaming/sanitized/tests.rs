//! Pull-driven sanitized Chat driver tests: approved-to-block, first-frame
//! block, partial-read transport failure, empty maps, and cancellation.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use futures_util::StreamExt;
use pokrov_config::{
    model::{
        LlmConfig, LlmDefaultsConfig, LlmProviderAuthConfig, LlmProviderConfig, LlmRouteConfig,
        ResponseMetadataMode,
    },
    UpstreamAuthMode,
};
use pokrov_core::{
    rehydrate::{RehydrationMap, TokenDeriver},
    types::{
        CategoryActions, CustomRule, DetectionCategory, EvaluationMode, EvaluatorConfig,
        PolicyAction, PolicyProfile,
    },
    SanitizationEngine,
};
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::json;

use crate::{
    handler::LLMProxyHandler,
    redaction::SecretScrubber,
    routing::ProviderRouteTable,
    stream::FrameReader,
    types::{SseBodyStream, UpstreamCredentialOrigin},
};

use super::super::passthrough::StreamAuditContext;
use super::{sanitized_chat_stream, LiveChatPolicy, POLICY_BLOCKED_FRAME, UPSTREAM_ERROR_FRAME};

fn engine_with_rules(custom_rules: Vec<CustomRule>) -> SanitizationEngine {
    let profile = PolicyProfile {
        profile_id: "strict".to_string(),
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
    };
    SanitizationEngine::new(EvaluatorConfig {
        default_profile: "strict".to_string(),
        rehydration_key: None,
        profiles: BTreeMap::from([("strict".to_string(), profile)]),
    })
    .expect("engine should build")
}

fn block_rule() -> CustomRule {
    CustomRule {
        rule_id: "custom.block".to_string(),
        category: DetectionCategory::Custom,
        pattern: "block-me".to_string(),
        action: PolicyAction::Block,
        priority: 100,
        replacement_template: None,
        enabled: true,
        deterministic: None,
    }
}

fn policy_engine() -> SanitizationEngine {
    engine_with_rules(vec![block_rule()])
}

fn budget_block_engine() -> SanitizationEngine {
    let mut replacement = block_rule();
    replacement.rule_id = "custom.budget_block".to_string();
    replacement.action = PolicyAction::Replace;
    replacement.replacement_template = Some("L".repeat(200_000));
    engine_with_rules(vec![block_rule(), replacement])
}

fn live_policy() -> LiveChatPolicy {
    LiveChatPolicy::new(
        Arc::new(policy_engine()),
        "req-driver".to_string(),
        "strict".to_string(),
        SecretScrubber::new(["provider-secret"]),
    )
}

fn audit(metrics: &Arc<RuntimeMetricsRegistry>) -> StreamAuditContext {
    let config = LlmConfig {
        providers: vec![LlmProviderConfig {
            id: "driver".to_string(),
            base_url: "http://127.0.0.1:1".to_string(),
            profile_id: None,
            upstream_path: None,
            codex_passthrough: false,
            upstream_auth_mode: None,
            auth: LlmProviderAuthConfig::default(),
            timeout_ms: 1_000,
            retry_budget: 0,
            guards: None,
            guard_carrier: None,
            enabled: true,
        }],
        routes: vec![LlmRouteConfig {
            model: "gpt-driver".to_string(),
            provider_id: "driver".to_string(),
            aliases: Vec::new(),
            output_sanitization: Some(true),
            guards: None,
            guard_carrier: None,
            enabled: true,
        }],
        defaults: LlmDefaultsConfig {
            profile_id: "strict".to_string(),
            output_sanitization: true,
            guards: None,
            stream_sanitization_max_buffer_bytes: 4096,
        },
        prompt_guards: None,
    };
    let routes = ProviderRouteTable::from_config(&config, &BTreeMap::new(), &BTreeMap::new())
        .expect("driver routes should build");
    let route = routes.resolve("req-driver", "gpt-driver").expect("driver route should resolve");
    let handler = LLMProxyHandler::new(
        None,
        metrics.clone(),
        routes,
        ResponseMetadataMode::Enabled,
        #[cfg(feature = "llm_payload_trace")]
        None,
    )
    .expect("handler should build");
    handler.stream_audit(
        "/v1/chat/completions",
        "req-driver",
        "strict",
        "gpt-driver",
        &route,
        PolicyAction::Allow,
        0,
        200,
        Instant::now(),
        0,
        UpstreamAuthMode::Static,
        UpstreamCredentialOrigin::Config,
        0,
    )
}

fn content_frame(content: &str) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices": [{"index": 0, "delta": {"content": content}}]})
    )
}

fn map_with(fragment: &str) -> (RehydrationMap, String) {
    let deriver = TokenDeriver::new(b"driver-test-key");
    let mut map = RehydrationMap::new();
    let token = map.token_for(&deriver, fragment);
    (map, token)
}

fn instrumented_source(
    items: Vec<Result<Bytes, reqwest::Error>>,
    polls: Arc<AtomicUsize>,
) -> SseBodyStream {
    let items = VecDeque::from(items);
    futures_util::stream::unfold(
        (items, polls),
        |(mut items, polls)| async move {
            polls.fetch_add(1, Ordering::SeqCst);
            items.pop_front().map(|item| (item, (items, polls)))
        },
    )
    .boxed()
}

struct DropSignal(Arc<std::sync::atomic::AtomicBool>);

impl Drop for DropSignal {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn dropping_instrumented_source(
    items: Vec<Result<Bytes, reqwest::Error>>,
    polls: Arc<AtomicUsize>,
    dropped: Arc<std::sync::atomic::AtomicBool>,
) -> SseBodyStream {
    let items = VecDeque::from(items);
    futures_util::stream::unfold(
        (items, polls, DropSignal(dropped)),
        |(mut items, polls, guard)| async move {
            polls.fetch_add(1, Ordering::SeqCst);
            items.pop_front().map(|item| (item, (items, polls, guard)))
        },
    )
    .boxed()
}

async fn collect_body(stream: SseBodyStream) -> Vec<u8> {
    let items: Vec<Result<Bytes, reqwest::Error>> = stream.collect().await;
    items
        .into_iter()
        .flat_map(|item| item.expect("driver yields ordinary Ok bytes").to_vec())
        .collect()
}

fn transport_error() -> reqwest::Error {
    reqwest::Client::new()
        .get("not a url")
        .build()
        .expect_err("invalid URL must fail before transport")
}

#[tokio::test]
async fn approved_frame_then_late_block_is_terminal_and_stops_source_polling() {
    let polls = Arc::new(AtomicUsize::new(0));
    let allow = content_frame("hello");
    let block = content_frame("block-me");
    let source = instrumented_source(
        vec![
            Ok(Bytes::from(allow.clone())),
            Ok(Bytes::from(block)),
            Ok(Bytes::from("data: [DONE]\n\n")),
        ],
        Arc::clone(&polls),
    );
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let stream = sanitized_chat_stream(
        FrameReader::new(source, 4096),
        live_policy(),
        RehydrationMap::new(),
        audit(&metrics),
    );

    let body = collect_body(stream).await;
    assert!(body.starts_with(allow.as_bytes()), "the approved prefix must be delivered first");
    assert!(body.ends_with(POLICY_BLOCKED_FRAME), "the block stays terminal: {body:?}");
    assert!(!body.windows(6).any(|window| window == b"[DONE]"), "no success marker after a block");
    assert_eq!(
        polls.load(Ordering::SeqCst),
        2,
        "the trailing item is never polled after the block"
    );

    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.llm_action_block_total, 1);
    assert_eq!(snapshot.llm_blocked_requests_total, 1);
    assert_eq!(snapshot.llm_upstream_2xx_total, 1);
}

#[tokio::test]
async fn retained_block_over_budget_emits_policy_terminal_and_metric() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let source: SseBodyStream = futures_util::stream::iter([Ok::<_, reqwest::Error>(Bytes::from(
        content_frame("block-me"),
    ))])
    .boxed();
    let policy = LiveChatPolicy::new(
        Arc::new(budget_block_engine()),
        "req-driver".to_string(),
        "strict".to_string(),
        SecretScrubber::default(),
    );
    let stream = sanitized_chat_stream(
        FrameReader::new(source, 4096),
        policy,
        RehydrationMap::new(),
        audit(&metrics),
    );

    assert_eq!(collect_body(stream).await, POLICY_BLOCKED_FRAME);
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.llm_action_block_total, 1);
    assert_eq!(snapshot.llm_blocked_requests_total, 1);
}

#[tokio::test]
async fn first_frame_block_emits_only_the_policy_error() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let source: SseBodyStream = futures_util::stream::iter([Ok::<_, reqwest::Error>(Bytes::from(
        format!("{}{}", content_frame("block-me"), "data: [DONE]\n\n"),
    ))])
    .boxed();
    let stream = sanitized_chat_stream(
        FrameReader::new(source, 4096),
        live_policy(),
        RehydrationMap::new(),
        audit(&metrics),
    );

    let body = collect_body(stream).await;
    assert_eq!(body, POLICY_BLOCKED_FRAME);
    assert_eq!(metrics.snapshot().llm_blocked_requests_total, 1);
}

#[tokio::test]
async fn partial_read_transport_failure_discards_partial_bytes_and_stops_polling() {
    let polls = Arc::new(AtomicUsize::new(0));
    let trailing = content_frame("must-not-be-forwarded");
    let source = instrumented_source(
        vec![
            Ok(Bytes::from_static(b"data: {\"choices\":[{\"index\":0,")),
            Err(transport_error()),
            Ok(Bytes::from(trailing)),
        ],
        Arc::clone(&polls),
    );
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let stream = sanitized_chat_stream(
        FrameReader::new(source, 4096),
        live_policy(),
        RehydrationMap::new(),
        audit(&metrics),
    );

    let body = collect_body(stream).await;
    assert_eq!(body, UPSTREAM_ERROR_FRAME);
    assert!(!body.windows(7).any(|window| window == b"choices"), "partial bytes must not escape");
    assert_eq!(polls.load(Ordering::SeqCst), 2, "the trailing source item is never polled");
    assert_eq!(metrics.snapshot().llm_action_allow_total, 1);
}

#[tokio::test]
async fn terminal_block_releases_the_upstream_reader_before_the_next_poll() {
    let polls = Arc::new(AtomicUsize::new(0));
    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let allow = content_frame("hello");
    let block = content_frame("block-me");
    let source = dropping_instrumented_source(
        vec![
            Ok(Bytes::from(allow.clone())),
            Ok(Bytes::from(block)),
            Ok(Bytes::from("data: [DONE]\n\n")),
        ],
        Arc::clone(&polls),
        Arc::clone(&released),
    );
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let mut stream = sanitized_chat_stream(
        FrameReader::new(source, 4096),
        live_policy(),
        RehydrationMap::new(),
        audit(&metrics),
    );

    let first = stream.next().await.expect("first frame").expect("approved frame");
    assert!(String::from_utf8_lossy(&first).contains("hello"));
    let terminal = stream.next().await.expect("terminal frame").expect("terminal bytes");
    assert!(terminal.ends_with(POLICY_BLOCKED_FRAME));
    assert!(released.load(Ordering::SeqCst), "terminal transition drops the upstream reader");
    assert_eq!(polls.load(Ordering::SeqCst), 2, "no provider poll after the block");
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn cr_delimiter_continuation_precedes_the_terminal_frame() {
    let allow = content_frame("hello").replace("\n\n", "\r\n\r");
    let block = content_frame("block-me");
    let source: SseBodyStream = futures_util::stream::iter([
        Ok::<_, reqwest::Error>(Bytes::from(allow.clone())),
        Ok(Bytes::from(format!("\n{block}"))),
    ])
    .boxed();
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let stream = sanitized_chat_stream(
        FrameReader::new(source, 4096),
        live_policy(),
        RehydrationMap::new(),
        audit(&metrics),
    );

    let body = collect_body(stream).await;
    let expected = format!("{allow}\n{}", String::from_utf8_lossy(POLICY_BLOCKED_FRAME));
    assert_eq!(body, expected.as_bytes());
    assert!(body.ends_with(POLICY_BLOCKED_FRAME));
}

#[tokio::test]
async fn approved_frame_is_restored_when_a_map_exists() {
    let (map, token) = map_with("acme-corp");
    let source: SseBodyStream = futures_util::stream::iter([Ok::<_, reqwest::Error>(Bytes::from(
        content_frame(&token),
    ))])
    .boxed();
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let stream = sanitized_chat_stream(
        FrameReader::new(source, 4096),
        live_policy(),
        map,
        audit(&metrics),
    );

    let body = collect_body(stream).await;
    let text = String::from_utf8(body).expect("restored body is utf-8");
    assert!(text.contains("acme-corp"), "the original must be restored");
    assert!(!text.contains("__PKV_"), "no token may leak");
    assert_eq!(metrics.snapshot().rehydrated_tokens_total, 1);
}

#[tokio::test]
async fn clean_eof_tail_stays_unterminated_and_has_no_done_marker() {
    let tail = format!(
        "data: {}",
        json!({"choices": [{"index": 0, "delta": {"content": "tail"}}]})
    );
    let source: SseBodyStream =
        futures_util::stream::iter([Ok::<_, reqwest::Error>(Bytes::from(tail.clone()))]).boxed();
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let stream = sanitized_chat_stream(
        FrameReader::new(source, 4096),
        live_policy(),
        RehydrationMap::new(),
        audit(&metrics),
    );

    let body = collect_body(stream).await;
    assert_eq!(body, tail.as_bytes());
    assert!(!body.ends_with(b"\n\n"), "the tail must not gain a delimiter");
    assert!(!body.windows(6).any(|window| window == b"[DONE]"));
    assert_eq!(metrics.snapshot().llm_action_allow_total, 1);
}

#[tokio::test]
async fn dropped_before_first_poll_does_not_read_or_emit_output() {
    let polls = Arc::new(AtomicUsize::new(0));
    let source = instrumented_source(
        vec![Ok(Bytes::from(content_frame("hello")))],
        Arc::clone(&polls),
    );
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let stream = sanitized_chat_stream(
        FrameReader::new(source, 4096),
        live_policy(),
        RehydrationMap::new(),
        audit(&metrics),
    );
    assert_eq!(polls.load(Ordering::SeqCst), 0, "construction must not read ahead");
    drop(stream);
    assert_eq!(polls.load(Ordering::SeqCst), 0, "drop must not poll the source");

    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.llm_action_allow_total, 1, "drop records the bounded cancellation");
    assert_eq!(snapshot.llm_blocked_requests_total, 0);
}


#[tokio::test]
async fn dropped_while_waiting_for_more_upstream_records_client_dropped() {
    let first = content_frame("hello");
    let source: SseBodyStream = futures_util::stream::iter([Ok::<_, reqwest::Error>(Bytes::from(
        first,
    ))])
    .chain(futures_util::stream::pending())
    .boxed();
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let mut stream = sanitized_chat_stream(
        FrameReader::new(source, 4096),
        live_policy(),
        RehydrationMap::new(),
        audit(&metrics),
    );

    let delivered = stream.next().await.expect("first frame").expect("approved frame");
    assert!(String::from_utf8_lossy(&delivered).contains("hello"));
    let waiting = tokio::time::timeout(Duration::from_millis(10), stream.next()).await;
    assert!(waiting.is_err(), "the source remains pending after the first frame");
    drop(stream);

    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.llm_action_allow_total, 1);
    assert_eq!(snapshot.llm_blocked_requests_total, 0);
}

mod marker;
