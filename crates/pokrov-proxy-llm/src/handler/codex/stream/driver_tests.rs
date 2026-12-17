//! Pull-driven native Codex SSE driver tests.

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use bytes::Bytes;
use futures_util::StreamExt;
use pokrov_core::rehydrate::RehydrationMap;
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use serde_json::{json, Value};

use crate::{
    handler::codex::{
        test_support::{allow_engine, audit_for, single_event},
        NativeOutputPolicy,
    },
    redaction::SecretScrubber,
    stream::FrameReader,
    types::{CodexEndpoint, SseBodyStream},
};

use super::native_responses_stream;

const REQUEST_ID: &str = "req-codex-stream";
const BUFFER_LIMIT: usize = 64 * 1024;

/// Shared source gate that counts polls, signals release and records drop.
pub(super) struct SourceGate {
    pub(super) polls: AtomicUsize,
    drops: AtomicUsize,
    released: AtomicBool,
    notify: tokio::sync::Notify,
}

impl SourceGate {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            polls: AtomicUsize::new(0),
            drops: AtomicUsize::new(0),
            released: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        })
    }

    pub(super) fn release(&self) {
        self.released.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub(super) fn drops(&self) -> usize {
        self.drops.load(Ordering::SeqCst)
    }
}

struct DropSignal(Arc<SourceGate>);

impl Drop for DropSignal {
    fn drop(&mut self) {
        self.0.drops.fetch_add(1, Ordering::SeqCst);
    }
}

/// Controlled upstream source: yields fixed chunks, then stays pending until
/// the test releases it.
fn controlled_source(chunks: Vec<Bytes>, gate: Arc<SourceGate>) -> SseBodyStream {
    let items = chunks.into_iter().map(Ok::<_, reqwest::Error>).collect();
    controlled_items(items, gate)
}

fn controlled_items(
    items: Vec<Result<Bytes, reqwest::Error>>,
    gate: Arc<SourceGate>,
) -> SseBodyStream {
    let items = VecDeque::from(items);
    let drop_guard = DropSignal(Arc::clone(&gate));
    futures_util::stream::unfold(
        (items, gate, drop_guard),
        |(mut items, gate, drop)| async move {
            gate.polls.fetch_add(1, Ordering::SeqCst);
            if let Some(item) = items.pop_front() {
                return Some((item, (items, gate, drop)));
            }
            loop {
                if gate.released.load(Ordering::SeqCst) {
                    return None;
                }
                gate.notify.notified().await;
            }
        },
    )
    .boxed()
}

pub(super) fn blocking_policy() -> NativeOutputPolicy {
    NativeOutputPolicy {
        evaluator: Arc::new(crate::handler::codex::test_support::rule_engine(
            vec![crate::handler::codex::test_support::custom_rule(
                "custom.block",
                "block-me",
                pokrov_core::types::PolicyAction::Block,
                None,
            )],
            None,
        )),
        request_id: REQUEST_ID.to_string(),
        profile_id: "strict".to_string(),
        enabled: true,
        scrubber: SecretScrubber::default(),
        rehydration: RehydrationMap::new(),
    }
}

pub(super) fn policy(enabled: bool) -> NativeOutputPolicy {
    NativeOutputPolicy {
        evaluator: Arc::new(allow_engine()),
        request_id: REQUEST_ID.to_string(),
        profile_id: "strict".to_string(),
        enabled,
        scrubber: SecretScrubber::default(),
        rehydration: RehydrationMap::new(),
    }
}

pub(super) fn event_frame(event_type: &str, mut value: Value) -> Bytes {
    value["type"] = Value::String(event_type.to_string());
    let data = serde_json::to_string(&value).expect("event serializes");
    Bytes::from(format!("event: {event_type}\ndata: {data}\n\n"))
}

pub(super) fn created(sequence: u64) -> Bytes {
    event_frame(
        "response.created",
        json!({
            "sequence_number": sequence,
            "response": {"id": "resp_stream_1", "object": "response", "status": "in_progress", "output": []}
        }),
    )
}

pub(super) fn delivered_events(body: &[u8]) -> Vec<Value> {
    String::from_utf8(body.to_vec())
        .expect("rendered stream is utf-8")
        .split("\n\n")
        .filter_map(|frame| {
            frame
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .and_then(|data| serde_json::from_str(data).ok())
        })
        .collect()
}

pub(super) async fn collect_body(stream: SseBodyStream) -> Vec<u8> {
    let items: Vec<Result<Bytes, reqwest::Error>> = stream.collect().await;
    items
        .into_iter()
        .flat_map(|item| item.expect("driver yields ordinary Ok bytes").to_vec())
        .collect()
}

pub(super) fn stream_for(
    chunks: Vec<Bytes>,
    gate: Arc<SourceGate>,
    policy: NativeOutputPolicy,
    metrics: &Arc<RuntimeMetricsRegistry>,
) -> (SseBodyStream, std::sync::mpsc::Receiver<(crate::audit::LLMAuditEvent, Option<&'static str>)>) {
    stream_with_limit(chunks, gate, policy, metrics, BUFFER_LIMIT)
}

pub(super) fn stream_with_limit(
    chunks: Vec<Bytes>,
    gate: Arc<SourceGate>,
    policy: NativeOutputPolicy,
    metrics: &Arc<RuntimeMetricsRegistry>,
    limit: usize,
) -> (SseBodyStream, std::sync::mpsc::Receiver<(crate::audit::LLMAuditEvent, Option<&'static str>)>) {
    let (audit, receiver) = audit_for(metrics, REQUEST_ID, CodexEndpoint::Responses);
    let reader = FrameReader::new(controlled_source(chunks, gate), limit);
    (native_responses_stream(reader, policy, audit, limit), receiver)
}

fn transport_error() -> reqwest::Error {
    reqwest::Client::new()
        .get("not a url")
        .build()
        .expect_err("invalid URL must fail before transport")
}

#[tokio::test]
async fn codex_stream_delivers_first_approved_event_before_eof() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let (mut stream, receiver) =
        stream_for(vec![created(1)], Arc::clone(&gate), policy(true), &metrics);

    let first = tokio::time::timeout(Duration::from_secs(1), stream.next())
        .await
        .expect("the first approved event must arrive while upstream is open")
        .expect("the source yields one frame")
        .expect("approved frame bytes");
    let events = delivered_events(&first);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "response.created");
    assert_eq!(events[0]["response"]["id"], "resp_stream_1");

    let pending = tokio::time::timeout(Duration::from_millis(20), stream.next()).await;
    assert!(pending.is_err(), "the driver must not wait for EOF to release the first event");

    gate.release();
    let tail = delivered_events(&collect_body(stream).await);
    assert_eq!(tail.len(), 1, "clean EOF without a native terminal is a failure");
    assert_eq!(tail[0]["type"], "response.failed");
    assert_eq!(tail[0]["response"]["error"]["code"], "upstream_error");
    assert_eq!(gate.drops(), 1);
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("invalid_frame"));
}

#[tokio::test]
async fn codex_stream_preserves_native_event_order() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let added = event_frame(
        "response.output_item.added",
        json!({
            "sequence_number": 2,
            "output_index": 0,
            "item": {"id": "msg_1", "type": "message", "role": "assistant", "content": []}
        }),
    );
    let delta = event_frame(
        "response.output_text.delta",
        json!({
            "sequence_number": 3, "item_id": "msg_1", "output_index": 0,
            "content_index": 0, "delta": "hello "
        }),
    );
    let delta_tail = event_frame(
        "response.output_text.delta",
        json!({
            "sequence_number": 3, "item_id": "msg_1", "output_index": 0,
            "content_index": 0, "delta": "native"
        }),
    );
    let done = event_frame(
        "response.output_text.done",
        json!({
            "sequence_number": 4, "item_id": "msg_1", "output_index": 0,
            "content_index": 0, "text": "hello native"
        }),
    );
    let item_done = event_frame(
        "response.output_item.done",
        json!({
            "sequence_number": 5, "output_index": 0,
            "item": {
                "id": "msg_1", "type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "hello native"}]
            }
        }),
    );
    let completed = event_frame(
        "response.completed",
        json!({
            "sequence_number": 6,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "completed",
                "output": [{
                    "id": "msg_1", "type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": "hello native"}]
                }]
            }
        }),
    );
    let chunks = vec![created(1), added, delta, delta_tail, done, item_done, completed];
    let (stream, receiver) =
        stream_for(chunks, Arc::clone(&gate), policy(false), &metrics);

    let events = delivered_events(&collect_body(stream).await);
    let types: Vec<&str> = events.iter().filter_map(|value| value["type"].as_str()).collect();
    assert_eq!(
        types,
        vec![
            "response.created",
            "response.output_item.added",
            "response.output_text.delta",
            "response.output_text.delta",
            "response.output_text.done",
            "response.output_item.done",
            "response.completed",
        ]
    );
    assert_eq!(events[2]["delta"], "hello ");
    assert_eq!(events[1]["item"]["id"], "msg_1");
    assert_eq!(events[6]["response"]["status"], "completed");
    assert!(events.iter().all(|value| value["type"] != "[DONE]"));
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("complete"));
}

#[tokio::test]
async fn codex_stream_rejects_malformed_or_truncated_input() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let provider_text = "provider-malformed-sentinel";
    let chunks = vec![Bytes::from(format!("data: {{\"type\":\"{provider_text}\"\n\n"))];
    let (stream, receiver) =
        stream_for(chunks, Arc::clone(&gate), policy(true), &metrics);

    let body = collect_body(stream).await;
    let text = String::from_utf8(body).expect("failure stream is utf-8");
    assert!(!text.contains(provider_text), "provider bytes must never escape: {text}");
    let events = delivered_events(text.as_bytes());
    assert_eq!(events.len(), 1, "exactly one terminal failure frame");
    assert_eq!(events[0]["type"], "response.failed");
    assert_eq!(events[0]["response"]["status"], "failed");
    assert_eq!(events[0]["response"]["error"]["code"], "upstream_error");
    assert_eq!(
        events[0]["response"]["error"]["message"],
        "upstream stream failed"
    );
    assert!(text.ends_with("\n\n"), "the terminal frame ends the stream");
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("invalid_frame"));
}

#[tokio::test]
async fn codex_stream_handles_transport_and_delta_splits() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let created_text = format!(
        "\u{feff}event: response.created\r\ndata: {}\r\n\r\n",
        serde_json::to_string(&json!({
            "type": "response.created",
            "sequence_number": 1,
            "response": {"id": "resp_stream_1", "object": "response", "status": "in_progress", "output": []}
        }))
        .expect("created serializes")
    );
    let delta = event_frame(
        "response.output_text.delta",
        json!({
            "sequence_number": 2, "item_id": "msg_1", "output_index": 0,
            "content_index": 0, "delta": "café"
        }),
    );
    let done = event_frame(
        "response.output_text.done",
        json!({
            "sequence_number": 3, "item_id": "msg_1", "output_index": 0,
            "content_index": 0, "text": "café"
        }),
    );
    let item_done = event_frame(
        "response.output_item.done",
        json!({
            "sequence_number": 4,
            "output_index": 0,
            "item": {
                "id": "msg_1", "type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "café"}]
            }
        }),
    );
    let completed = event_frame(
        "response.completed",
        json!({
            "sequence_number": 5,
            "response": {
                "id": "resp_stream_1", "object": "response", "status": "completed",
                "output": [{
                    "id": "msg_1", "type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": "café"}]
                }]
            }
        }),
    );
    let delta_text = String::from_utf8(delta.to_vec()).expect("delta is utf-8");
    let raw = [
        created_text.as_bytes(),
        delta.as_ref(),
        done.as_ref(),
        item_done.as_ref(),
        completed.as_ref(),
    ]
    .concat();
    // One cut splits the CRLF delimiter and the other splits the two-byte
    // UTF-8 character inside the delta payload.
    let utf8_cut = created_text.len() + delta_text.find('é').expect("accent present") + 1;
    let cuts = [created_text.len() - 1, utf8_cut];
    let chunks = vec![
        Bytes::copy_from_slice(&raw[..cuts[0]]),
        Bytes::copy_from_slice(&raw[cuts[0]..cuts[1]]),
        Bytes::copy_from_slice(&raw[cuts[1]..]),
    ];
    let (stream, receiver) = stream_for(chunks, Arc::clone(&gate), policy(false), &metrics);
    let events = delivered_events(&collect_body(stream).await);
    assert_eq!(events[1]["delta"], "café");
    assert_eq!(events.last().expect("completed event")["type"], "response.completed");
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("complete"));

    let transport = SourceGate::new();
    let partial = created(1);
    let split = partial.len() / 2;
    let trailing = event_frame(
        "response.output_text.delta",
        json!({"sequence_number": 2, "item_id": "msg_1", "output_index": 0,
               "content_index": 0, "delta": "trailing-sentinel"}),
    );
    let items = vec![
        Ok(Bytes::copy_from_slice(&partial[..split])),
        Err(transport_error()),
        Ok(trailing),
    ];
    let (audit, receiver) = audit_for(&metrics, REQUEST_ID, CodexEndpoint::Responses);
    let reader = FrameReader::new(controlled_items(items, Arc::clone(&transport)), BUFFER_LIMIT);
    let body = collect_body(native_responses_stream(reader, policy(false), audit, BUFFER_LIMIT)).await;
    let text = String::from_utf8(body).expect("failure stream is utf-8");
    assert!(!text.contains("trailing-sentinel"));
    let events = delivered_events(text.as_bytes());
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "response.failed");
    assert_eq!(events[0]["response"]["error"]["code"], "upstream_error");
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("transport_error"));
}

#[tokio::test]
async fn codex_stream_limit_is_cumulative() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let created_frame = created(1);
    let delta = event_frame(
        "response.output_text.delta",
        json!({"sequence_number": 2, "item_id": "msg_1", "output_index": 0,
               "content_index": 0, "delta": "a"}),
    );
    let trailing = event_frame(
        "response.output_text.delta",
        json!({"sequence_number": 3, "item_id": "msg_1", "output_index": 0,
               "content_index": 0, "delta": "trailing-sentinel"}),
    );
    let limit = created_frame.len() + delta.len();
    let chunks = vec![created_frame, [delta.as_ref(), trailing.as_ref()].concat().into()];
    let (stream, receiver) =
        stream_with_limit(chunks, Arc::clone(&gate), policy(false), &metrics, limit);
    let text = String::from_utf8(collect_body(stream).await).expect("stream is utf-8");
    assert!(!text.contains("trailing-sentinel"));
    let events = delivered_events(text.as_bytes());
    let types: Vec<&str> = events.iter().filter_map(|value| value["type"].as_str()).collect();
    assert_eq!(
        types,
        vec![
            "response.created",
            "response.output_text.delta",
            "response.failed"
        ]
    );
    assert_eq!(events[2]["response"]["error"]["code"], "upstream_error");
    assert_eq!(gate.polls.load(Ordering::SeqCst), 2);
    assert_eq!(gate.drops(), 1);
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("input_limit"));
}

#[tokio::test]
async fn codex_stream_cancellation_drops_source_once() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let first_gate = SourceGate::new();
    let (stream, receiver) =
        stream_for(vec![created(1)], Arc::clone(&first_gate), policy(true), &metrics);
    assert_eq!(first_gate.polls.load(Ordering::SeqCst), 0);
    drop(stream);
    assert_eq!(first_gate.polls.load(Ordering::SeqCst), 0);
    assert_eq!(first_gate.drops(), 1);
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("client_dropped"));

    let mid_gate = SourceGate::new();
    let (mut stream, receiver) =
        stream_for(vec![created(1)], Arc::clone(&mid_gate), policy(true), &metrics);
    let first = stream
        .next()
        .await
        .expect("approved event before cancellation")
        .expect("driver yields bytes");
    assert_eq!(delivered_events(&first)[0]["type"], "response.created");
    drop(stream);
    assert_eq!(mid_gate.polls.load(Ordering::SeqCst), 1);
    assert_eq!(mid_gate.drops(), 1);
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("client_dropped"));
}

mod live_streaming;
