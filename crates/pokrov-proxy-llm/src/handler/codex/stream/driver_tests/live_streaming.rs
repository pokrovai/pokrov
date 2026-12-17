//! Native driver liveness and scale tests under enabled output policy.

use super::*;

const MEGABYTE: usize = 1024 * 1024;
const DELTA_CHUNK_BYTES: usize = 80;
// The cumulative upstream budget must cover the delta framing plus the three
// full text repeats in done, item-done and terminal events.
const MEGABYTE_STREAM_LIMIT: usize = 8 * 1024 * 1024;

#[tokio::test]
async fn codex_stream_streams_first_delta_under_enabled_policy() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let delta = event_frame(
        "response.output_text.delta",
        json!({
            "sequence_number": 2, "item_id": "msg_1", "output_index": 0,
            "content_index": 0, "delta": "first-live-delta"
        }),
    );
    let (mut stream, receiver) =
        stream_for(vec![created(1), delta], Arc::clone(&gate), policy(true), &metrics);

    let first = tokio::time::timeout(Duration::from_secs(1), stream.next())
        .await
        .expect("created event must arrive while upstream is open")
        .expect("source yields created")
        .expect("approved frame bytes");
    assert_eq!(delivered_events(&first)[0]["type"], "response.created");

    let second = tokio::time::timeout(Duration::from_secs(1), stream.next())
        .await
        .expect("enabled-policy delta must arrive before EOF")
        .expect("source yields delta")
        .expect("approved delta bytes");
    let events = delivered_events(&second);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "response.output_text.delta");
    assert_eq!(events[0]["delta"], "first-live-delta");
    assert_eq!(gate.drops(), 0, "upstream stays open after the delta releases");

    let pending = tokio::time::timeout(Duration::from_millis(20), stream.next()).await;
    assert!(pending.is_err(), "the driver must not wait for EOF to release the delta");
    assert_eq!(gate.drops(), 0, "upstream stays open while downstream waits");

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
async fn codex_stream_completes_megabyte_answer_through_tiny_deltas() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let answer = "m".repeat(MEGABYTE);
    let mut chunks = Vec::new();
    chunks.push(created(1));
    let mut sequence = 2u64;
    for piece in answer.as_bytes().chunks(DELTA_CHUNK_BYTES) {
        chunks.push(event_frame(
            "response.output_text.delta",
            json!({
                "sequence_number": sequence,
                "item_id": "msg_1",
                "output_index": 0,
                "content_index": 0,
                "delta": std::str::from_utf8(piece).expect("chunk is utf-8"),
            }),
        ));
        sequence += 1;
    }
    chunks.push(event_frame(
        "response.output_text.done",
        json!({
            "sequence_number": sequence,
            "item_id": "msg_1",
            "output_index": 0,
            "content_index": 0,
            "text": answer.as_str(),
        }),
    ));
    sequence += 1;
    let item = json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "output_text", "text": answer.as_str()}],
    });
    chunks.push(event_frame(
        "response.output_item.done",
        json!({
            "sequence_number": sequence,
            "output_index": 0,
            "item": item.clone(),
        }),
    ));
    sequence += 1;
    chunks.push(event_frame(
        "response.completed",
        json!({
            "sequence_number": sequence,
            "response": {
                "id": "resp_stream_1",
                "object": "response",
                "status": "completed",
                "output": [item],
            }
        }),
    ));

    let (stream, receiver) =
        stream_with_limit(chunks, Arc::clone(&gate), policy(true), &metrics, MEGABYTE_STREAM_LIMIT);
    let events = delivered_events(&collect_body(stream).await);
    let failure_code = events
        .last()
        .and_then(|event| event["response"]["error"]["code"].as_str())
        .unwrap_or("none");
    assert!(
        events.iter().all(|event| event["type"] != "response.failed"),
        "megabyte answer must not fail closed: {failure_code}"
    );
    let mut released = String::with_capacity(MEGABYTE);
    for event in &events {
        if event["type"] == "response.output_text.delta" {
            released.push_str(event["delta"].as_str().expect("delta string"));
        }
    }
    assert_eq!(released.len(), MEGABYTE);
    assert!(released == answer, "released deltas must reconstruct the answer");
    let done = events
        .iter()
        .find(|event| event["type"] == "response.output_text.done")
        .expect("done event delivered");
    let done_text = done["text"].as_str().expect("done text string");
    assert_eq!(done_text.len(), MEGABYTE);
    assert!(done_text == released, "done text must equal the concatenated deltas");
    assert_eq!(events.last().expect("terminal event")["type"], "response.completed");
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("complete"));
}
