//! Success-marker holding, post-DONE fail-closed behavior and continuation order.

use super::*;

#[tokio::test]
async fn done_then_block_payload_is_invalid_without_policy() {
    let allow = content_frame("hello");
    let done = "data: [DONE]\n\n";
    let block = content_frame("block-me");
    let source: SseBodyStream =
        futures_util::stream::iter([Ok::<_, reqwest::Error>(Bytes::from(format!(
            "{allow}{done}{block}"
        )))])
        .boxed();
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let stream = sanitized_chat_stream(
        FrameReader::new(source, 4096),
        live_policy(),
        RehydrationMap::new(),
        audit(&metrics),
    );

    let body = collect_body(stream).await;
    let mut expected = allow.into_bytes();
    expected.extend_from_slice(UPSTREAM_ERROR_FRAME);
    assert_eq!(body, expected);
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.llm_action_block_total, 0, "the post-DONE frame must not be evaluated");
    assert_eq!(snapshot.llm_blocked_requests_total, 0);
}

#[tokio::test]
async fn done_then_transport_error_suppresses_the_success_marker() {
    let allow = content_frame("hello");
    let done = "data: [DONE]\n\n";
    let source = instrumented_source(
        vec![
            Ok(Bytes::from(format!("{allow}{done}"))),
            Err(transport_error()),
        ],
        Arc::new(AtomicUsize::new(0)),
    );
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let stream = sanitized_chat_stream(
        FrameReader::new(source, 4096),
        live_policy(),
        RehydrationMap::new(),
        audit(&metrics),
    );

    let body = collect_body(stream).await;
    let mut expected = allow.into_bytes();
    expected.extend_from_slice(UPSTREAM_ERROR_FRAME);
    assert_eq!(body, expected);
    assert_eq!(metrics.snapshot().llm_action_allow_total, 1);
}

#[tokio::test]
async fn done_then_clean_eof_emits_the_marker_last() {
    let allow = content_frame("hello");
    let done = "data: [DONE]\n\n";
    let source: SseBodyStream = futures_util::stream::iter([Ok::<_, reqwest::Error>(Bytes::from(
        format!("{allow}{done}"),
    ))])
    .boxed();
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let stream = sanitized_chat_stream(
        FrameReader::new(source, 4096),
        live_policy(),
        RehydrationMap::new(),
        audit(&metrics),
    );

    let body = collect_body(stream).await;
    let mut expected = allow.into_bytes();
    expected.extend_from_slice(done.as_bytes());
    assert_eq!(body, expected);
    assert_eq!(metrics.snapshot().llm_action_allow_total, 1);
}

#[tokio::test]
async fn data_after_done_in_the_same_frame_fails_closed() {
    let source: SseBodyStream = futures_util::stream::iter([Ok::<_, reqwest::Error>(Bytes::from(
        "data: [DONE]\ndata: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"late\"}}]}\n\n",
    ))])
    .boxed();
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let stream = sanitized_chat_stream(
        FrameReader::new(source, 4096),
        live_policy(),
        RehydrationMap::new(),
        audit(&metrics),
    );

    assert_eq!(collect_body(stream).await, UPSTREAM_ERROR_FRAME);
}

#[tokio::test]
async fn data_after_done_in_the_next_frame_fails_closed() {
    let source: SseBodyStream = futures_util::stream::iter([Ok::<_, reqwest::Error>(Bytes::from(
        format!("data: [DONE]\n\n{}", content_frame("late")),
    ))])
    .boxed();
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let stream = sanitized_chat_stream(
        FrameReader::new(source, 4096),
        live_policy(),
        RehydrationMap::new(),
        audit(&metrics),
    );

    assert_eq!(collect_body(stream).await, UPSTREAM_ERROR_FRAME);
}

#[tokio::test]
async fn post_done_failure_forwards_continuation_before_terminal_error() {
    let done = "data: [DONE]\r\n\r";
    let late = content_frame("late");
    let source: SseBodyStream = futures_util::stream::iter([
        Ok::<_, reqwest::Error>(Bytes::from(done)),
        Ok(Bytes::from(format!("\n{late}"))),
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
    let mut expected = vec![b'\n'];
    expected.extend_from_slice(UPSTREAM_ERROR_FRAME);
    assert_eq!(body, expected);
    assert!(!body.windows(6).any(|window| window == b"[DONE]"));
}

#[tokio::test]
async fn held_done_marker_is_dropped_on_cancellation() {
    let allow = content_frame("hello");
    let done = "data: [DONE]\n\n";
    let source: SseBodyStream = futures_util::stream::iter([Ok::<_, reqwest::Error>(Bytes::from(
        format!("{allow}{done}"),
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

    let delivered = stream.next().await.expect("prefix frame").expect("approved prefix");
    assert_eq!(&delivered[..], allow.as_bytes());
    let waiting = tokio::time::timeout(Duration::from_millis(10), stream.next()).await;
    assert!(waiting.is_err(), "the driver holds [DONE] and waits for finalization");
    drop(stream);

    assert_eq!(metrics.snapshot().llm_action_allow_total, 1);
    assert_eq!(metrics.snapshot().llm_blocked_requests_total, 0);
}

#[tokio::test]
async fn control_only_frame_after_done_is_dropped() {
    let allow = content_frame("hello");
    let source: SseBodyStream = futures_util::stream::iter([Ok::<_, reqwest::Error>(Bytes::from(
        format!("{allow}data: [DONE]\n\n: keepalive\n\n"),
    ))])
    .boxed();
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let stream = sanitized_chat_stream(
        FrameReader::new(source, 4096),
        live_policy(),
        RehydrationMap::new(),
        audit(&metrics),
    );

    let mut expected = allow.into_bytes();
    expected.extend_from_slice(b"data: [DONE]\n\n");
    assert_eq!(collect_body(stream).await, expected);
    assert_eq!(metrics.snapshot().llm_action_allow_total, 1);
}


#[tokio::test]
async fn application_data_before_done_in_one_frame_fails_without_release() {
    let (map, _) = map_with("acme-corp");
    let frame = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"__PKV_TOKEN__\"}}]}\n",
        "data: [DONE]\n\n"
    );
    let source: SseBodyStream =
        futures_util::stream::iter([Ok::<_, reqwest::Error>(Bytes::from(frame))]).boxed();
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let stream = sanitized_chat_stream(
        FrameReader::new(source, 4096),
        live_policy(),
        map,
        audit(&metrics),
    );

    let body = collect_body(stream).await;
    assert_eq!(body, UPSTREAM_ERROR_FRAME);
    assert!(!body.windows(6).any(|window| window == b"__PKV_"));
    assert!(!body.windows(6).any(|window| window == b"[DONE]"));
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.rehydrated_tokens_total, 0);
    assert_eq!(snapshot.unrestored_tokens_total, 0);
}

#[tokio::test]
async fn lone_cr_delimiter_keeps_marker_and_trailing_lf_in_order() {
    let payload = json!({
        "choices": [{"index": 0, "delta": {"content": "hello"}}]
    })
    .to_string();
    let body = format!("data: {payload}\r\r\ndata: [DONE]\r\r\n");
    let source: SseBodyStream = futures_util::stream::iter([Ok::<_, reqwest::Error>(Bytes::from(
        body.clone(),
    ))])
    .boxed();
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let stream = sanitized_chat_stream(
        FrameReader::new(source, 4096),
        live_policy(),
        RehydrationMap::new(),
        audit(&metrics),
    );

    assert_eq!(collect_body(stream).await, body.as_bytes());
    assert_eq!(metrics.snapshot().llm_action_allow_total, 1);
}
