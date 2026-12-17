//! Large function-call argument delta slot distribution tests.

use super::*;

use crate::handler::codex::test_support::single_event;
use pokrov_metrics::registry::RuntimeMetricsRegistry;

use super::super::driver_tests::{
    collect_body, created, delivered_events, event_frame as sse_frame, policy as driver_policy,
    stream_with_limit, SourceGate,
};

const LIMIT: usize = 5 * 1024 * 1024;

fn growing_policy(replacement: &str) -> NativeOutputPolicy {
    NativeOutputPolicy {
        evaluator: Arc::new(rule_engine(
            vec![custom_rule(
                "custom.grow",
                "GROW",
                PolicyAction::Replace,
                Some(replacement),
            )],
            None,
        )),
        request_id: "req-codex-stream".to_string(),
        profile_id: "strict".to_string(),
        enabled: true,
        scrubber: SecretScrubber::default(),
        rehydration: RehydrationMap::new(),
    }
}

fn large_call_chunks(source: &str, delta_size: usize) -> Vec<Bytes> {
    let mut chunks = vec![created(1)];
    let mut sequence = 2u64;
    chunks.push(sse_frame(
        "response.output_item.added",
        json!({
            "sequence_number": sequence,
            "output_index": 0,
            "item": {
                "id": "fc_1",
                "type": "function_call",
                "call_id": "call_1",
                "name": "patch",
                "arguments": ""
            }
        }),
    ));
    sequence += 1;
    for chunk in source.as_bytes().chunks(delta_size) {
        let delta = std::str::from_utf8(chunk).expect("source chunks stay on char boundaries");
        chunks.push(sse_frame(
            "response.function_call_arguments.delta",
            json!({
                "sequence_number": sequence,
                "item_id": "fc_1",
                "output_index": 0,
                "delta": delta
            }),
        ));
        sequence += 1;
    }
    chunks.push(sse_frame(
        "response.function_call_arguments.done",
        json!({
            "sequence_number": sequence,
            "item_id": "fc_1",
            "output_index": 0,
            "arguments": source
        }),
    ));
    sequence += 1;
    chunks.push(sse_frame(
        "response.completed",
        json!({
            "sequence_number": sequence,
            "response": {
                "id": "resp_stream_1",
                "object": "response",
                "status": "completed",
                "output": [{
                    "id": "fc_1",
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "patch",
                    "arguments": source
                }]
            }
        }),
    ));
    chunks
}

async fn run_call(
    source: &str,
    delta_size: usize,
    policy: NativeOutputPolicy,
) -> (Vec<Value>, Option<&'static str>) {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let chunks = large_call_chunks(source, delta_size);
    let (stream, receiver) =
        stream_with_limit(chunks, Arc::clone(&gate), policy, &metrics, LIMIT);
    let body = String::from_utf8(collect_body(stream).await).expect("stream is utf-8");
    let events = delivered_events(body.as_bytes());
    let (_, outcome) = single_event(receiver);
    (events, outcome)
}

fn assert_released_forms(events: &[Value], expected: &Value) -> String {
    let done_args = events
        .iter()
        .find(|event| event["type"] == "response.function_call_arguments.done")
        .expect("done event")["arguments"]
        .as_str()
        .expect("done arguments")
        .to_string();
    let mut concat = String::new();
    for event in events {
        if event["type"] == "response.function_call_arguments.delta" {
            assert_eq!(event["item_id"], "fc_1");
            concat.push_str(event["delta"].as_str().expect("delta string"));
        }
    }
    assert_eq!(concat, done_args);
    assert_eq!(
        serde_json::from_str::<Value>(&done_args).expect("done arguments decode"),
        *expected
    );
    assert_eq!(
        serde_json::from_str::<Value>(&concat).expect("delta concat decodes"),
        *expected
    );
    let completed = events.last().expect("completed event");
    assert_eq!(completed["type"], "response.completed");
    assert_eq!(
        completed["response"]["output"][0]["arguments"].as_str(),
        Some(done_args.as_str())
    );
    done_args
}

#[tokio::test]
async fn codex_arguments_large_approved_spread_across_delta_slots() {
    let source_value = json!({"patch": "a".repeat(110_000)});
    let source = serde_json::to_string(&source_value).expect("source serializes");
    assert!(source.len() >= 100 * 1024);
    let (events, outcome) = run_call(&source, 80, driver_policy(true)).await;
    assert_eq!(outcome, Some("complete"));
    assert_released_forms(&events, &source_value);
}

#[tokio::test]
async fn codex_arguments_large_replacement_spread_across_delta_slots() {
    let prefix = "a".repeat(60_000);
    let suffix = "b".repeat(50_000);
    let source_value = json!({"patch": format!("{prefix}GROW{suffix}")});
    let source = serde_json::to_string(&source_value).expect("source serializes");
    assert!(source.len() >= 100 * 1024);
    let expansion = "G".repeat(30_000);
    let expected = json!({"patch": format!("{prefix}{expansion}{suffix}")});
    let (events, outcome) = run_call(&source, 80, growing_policy(&expansion)).await;
    assert_eq!(outcome, Some("complete"));
    let done_args = assert_released_forms(&events, &expected);
    assert!(done_args.len() > source.len());
    assert!(done_args.len() >= 100 * 1024);
}

#[tokio::test]
async fn codex_arguments_large_single_delta_completes() {
    let source_value = json!({"patch": "s".repeat(110_000)});
    let source = serde_json::to_string(&source_value).expect("source serializes");
    assert!(source.len() >= 100 * 1024);
    let (events, outcome) = run_call(&source, source.len(), driver_policy(true)).await;
    assert_eq!(outcome, Some("complete"));
    assert_released_forms(&events, &source_value);
}
