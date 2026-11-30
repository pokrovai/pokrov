//! Post-commit terminal SSE behavior for live sanitized Chat tool streams.

use reqwest::header::CONTENT_TYPE;

use crate::llm_proxy_test_support::MockProviderMode;
use super::*;

const POLICY_BLOCKED_FRAME: &str = concat!(
    "data: {\"error\":{\"code\":\"policy_blocked\",",
    "\"message\":\"Stream output blocked by policy.\"}}\n\n"
);

const UPSTREAM_ERROR_FRAME: &str = concat!(
    "data: {\"error\":{\"code\":\"upstream_error\",",
    "\"message\":\"upstream stream failed\"}}\n\n"
);

#[tokio::test]
async fn terminal_errors_prevent_restoration() {
    let token = token_for(TOOL_FRAGMENT);
    let restorable = argument_event(&format!("{{\"q\":\"{token}\"}}"), 0, 0, "\n");
    let mut block_body = restorable.clone();
    block_body.push_str(&argument_event("{\"text\":\"block-me\"}", 0, 1, "\n"));
    let block_harness = PolicyHarness::start(block_body).await;
    let blocked = block_harness.post(POLICY_ROUTE, "minimal").await;
    assert_eq!(blocked.status(), StatusCode::OK, "headers commit before the first frame");
    assert_eq!(
        blocked.headers().get(CONTENT_TYPE).and_then(|value| value.to_str().ok()),
        Some("text/event-stream"),
        "a post-commit block must stay SSE"
    );
    let body = blocked.text().await.expect("terminal stream body expected");
    let (frames, tail) = split_complete_frames(&body);
    assert!(tail.is_empty(), "all fixture frames are terminated: {body:?}");
    assert_eq!(frames.len(), 2, "restored prefix plus one terminal frame: {body:?}");
    let restored: Value =
        serde_json::from_str(&assembled_arguments_for(frames[0], 0, 0))
            .expect("restored arguments JSON");
    assert_eq!(restored["q"], TOOL_FRAGMENT);
    assert_eq!(frames[1], POLICY_BLOCKED_FRAME);
    assert!(!body.contains("[DONE]"), "a block suppresses the success marker");
    assert!(!body.contains("__PKV_"));
    let metrics = block_harness.metrics().await;
    assert_eq!(counter_value(&metrics, "pokrov_rehydrated_tokens_total"), Some(1));
    block_harness.shutdown().await;
    let abort_harness = PolicyHarness::start_with_mode(MockProviderMode::SseAbort {
        status: 200,
        chunks: vec![restorable],
        delay_ms: 10,
    })
    .await;
    let aborted = abort_harness.post(POLICY_ROUTE, "strict").await;
    assert_eq!(aborted.status(), StatusCode::OK, "the prefix commits before the abort");
    assert_eq!(
        aborted.headers().get(CONTENT_TYPE).and_then(|value| value.to_str().ok()),
        Some("text/event-stream"),
        "an aborted live stream must stay SSE"
    );
    let body = aborted.text().await.expect("terminal stream body expected");
    let (frames, tail) = split_complete_frames(&body);
    assert!(tail.is_empty(), "all fixture frames are terminated: {body:?}");
    assert_eq!(frames.len(), 2, "restored prefix plus one terminal frame: {body:?}");
    let restored: Value = serde_json::from_str(&assembled_arguments_for(frames[0], 0, 0))
        .expect("restored arguments JSON");
    assert_eq!(restored["q"], TOOL_FRAGMENT);
    assert_eq!(frames[1], UPSTREAM_ERROR_FRAME);
    let metrics = abort_harness.metrics().await;
    assert_eq!(counter_value(&metrics, "pokrov_rehydrated_tokens_total"), Some(1));
    abort_harness.shutdown().await;
}

#[tokio::test]
async fn output_policy_transform_and_block_win() {
    let token = token_for(TOOL_FRAGMENT);

    let transform_harness = PolicyHarness::start(token_stream("\n", &token)).await;
    let transformed = transform_harness.post(POLICY_ROUTE, "custom").await;
    assert_eq!(transformed.status(), StatusCode::OK);
    let transformed = transformed.text().await.expect("transformed body expected");
    assert!(transformed.contains("[POLICY]"), "transform rule must rewrite the token");
    assert!(!transformed.contains("acme"), "a transformed token must not restore");
    let metrics = transform_harness.metrics().await;
    assert_eq!(counter_value(&metrics, "pokrov_rehydrated_tokens_total"), Some(0));
    assert_eq!(counter_value(&metrics, "pokrov_unrestored_tokens_total"), Some(0));
    transform_harness.shutdown().await;
    let block_body = argument_event("{\"text\":\"block-me\"}", 0, 0, "\n");
    let block_harness = PolicyHarness::start(block_body).await;
    let blocked = block_harness.post(POLICY_ROUTE, "minimal").await;
    assert_eq!(blocked.status(), StatusCode::OK);
    assert_eq!(
        blocked.headers().get(CONTENT_TYPE).and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );
    let body = blocked.text().await.expect("terminal stream body expected");
    assert_eq!(body, POLICY_BLOCKED_FRAME);
    let metrics = block_harness.metrics().await;
    assert_eq!(counter_value(&metrics, "pokrov_rehydrated_tokens_total"), Some(0));
    block_harness.shutdown().await;
    let ambiguous = sse_event(
        concat!(
            "{\"id\":\"chatcmpl-block\",\"choices\":[{\"index\":0,",
            "\"delta\":{\"tool_calls\":[{\"index\":0,\"index\":0,",
            "\"function\":{\"arguments\":\"block-me\"}}]},",
            "\"finish_reason\":null}]}"
        ),
        "\n",
    );
    let ambiguous_harness = PolicyHarness::start(ambiguous).await;
    let blocked = ambiguous_harness.post(POLICY_ROUTE, "minimal").await;
    assert_eq!(blocked.status(), StatusCode::OK);
    let body = blocked.text().await.expect("terminal stream body expected");
    assert_eq!(body, POLICY_BLOCKED_FRAME);
    let metrics = ambiguous_harness.metrics().await;
    assert_eq!(counter_value(&metrics, "pokrov_rehydrated_tokens_total"), Some(0));
    ambiguous_harness.shutdown().await;
}
