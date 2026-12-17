//! Enabled-policy live native text streaming tests.

use http::HeaderMap;
use pokrov_config::model::GuardCarrier;
use pokrov_metrics::registry::RuntimeMetricsRegistry;

use crate::{
    handler::codex::test_support::single_event,
    types::{CodexCredentials, RouteMatchKind, RouteResolution},
};

use super::super::driver_tests::{
    collect_body, created, delivered_events, event_frame as driver_event_frame,
    policy as driver_policy, stream_with_limit, SourceGate,
};
use super::*;

fn codex_scrubber(secret: &str) -> SecretScrubber {
    let route = RouteResolution {
        provider_id: "codex-static".to_string(),
        provider_profile_id: None,
        base_url: "http://127.0.0.1:8080/backend-api/codex".to_string(),
        effective_upstream_path: "/responses".to_string(),
        codex_passthrough: true,
        upstream_auth_mode: Some(pokrov_config::UpstreamAuthMode::Static),
        canonical_model: "gpt-5.4".to_string(),
        match_kind: RouteMatchKind::Canonical,
        matched_pattern: None,
        api_key: None,
        upstream_headers: Arc::new(HeaderMap::new()),
        timeout_ms: 1_000,
        retry_budget: 0,
        output_sanitization: true,
        guard_carrier: GuardCarrier::None,
        guard_plan: None,
        stream_sanitization_max_buffer_bytes: 1024,
    };
    let credentials = CodexCredentials::from_static_key(secret.to_string());
    SecretScrubber::for_codex(&route, &credentials)
}

#[test]
fn codex_text_streams_pieces_under_enabled_policy() {
    let engine = rule_engine(
        vec![custom_rule("custom.block", "HIDDEN-[0-9]+", PolicyAction::Block, None)],
        None,
    );
    let block_policy =
        policy(true, Some(engine), SecretScrubber::default(), RehydrationMap::new());
    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    accept_text(&mut state, delta_frame(TextKind::OutputText, "msg", 0, 0, "safe HID"), &mut pending, &block_policy).unwrap();
    let first = drain(&mut pending);
    assert_eq!(first.len(), 1, "first delta releases before done");
    let first_delta = first[0].value()["delta"].as_str().expect("delta string").to_string();
    assert_eq!(first_delta, "safe HID");
    accept_text(&mut state, delta_frame(TextKind::OutputText, "msg", 0, 0, "DEN-42 danger"), &mut pending, &block_policy).unwrap();
    let second = drain(&mut pending);
    assert_eq!(second.len(), 1, "second delta releases before done");
    let second_delta = second[0].value()["delta"].as_str().expect("delta string").to_string();
    assert_eq!(second_delta, "DEN-42 danger");
    let full = "safe HIDDEN-42 danger";
    assert_eq!(format!("{first_delta}{second_delta}"), full);
    accept_text(&mut state, done_frame(TextKind::OutputText, "msg", 0, 0, json!(full)), &mut pending, &block_policy).unwrap();
    let frames = drain(&mut pending);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].event_type(), "response.output_text.done");
    assert_eq!(frames[0].value()["text"], full);
    state.finish_item("msg", 0, &mut pending, &block_policy).unwrap();
    assert!(drain(&mut pending).is_empty());

    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    let failure = accept_text(
        &mut state,
        delta_frame(TextKind::OutputText, "msg", 0, 0, "bad HIDDEN-42 danger"),
        &mut pending,
        &block_policy,
    )
    .expect_err("within-frame block must fail");
    assert_eq!(failure.kind(), NativeStreamFailureKind::PolicyBlocked);
    assert_eq!(failure.observations().final_action, PolicyAction::Block);
    assert!(failure.observations().rule_hits_total >= 1);
    assert!(drain(&mut pending).is_empty(), "blocked field released nothing");
}

#[test]
fn codex_text_enabled_scrubs_every_secret_split() {
    let (map, token) = token_map("acme-corp");
    let scrubber = SecretScrubber::new(["corp-secret-extended", "corp-secret"]);
    let text = format!("前缀 corp-secret-extended café {token} 🙂 corp-secret end");
    let expected = ordered_scrub_restore(&scrubber, &map, &text);
    let engine = rule_engine(Vec::new(), None);
    for cut in (0..=text.len()).filter(|cut| text.is_char_boundary(*cut)) {
        let (first, second) = text.split_at(cut);
        let policy = policy(true, Some(engine.clone()), scrubber.clone(), map.clone());
        let mut state = NativeTextState::new(64 * 1024);
        let mut pending = PendingEvents::new(64 * 1024);
        accept_text(
            &mut state,
            delta_frame(TextKind::OutputText, "msg", 0, 0, first),
            &mut pending,
            &policy,
        )
        .expect("first delta");
        accept_text(
            &mut state,
            delta_frame(TextKind::OutputText, "msg", 0, 0, second),
            &mut pending,
            &policy,
        )
        .expect("second delta");
        state.finish_item("msg", 0, &mut pending, &policy).expect("finish");
        let frames = drain(&mut pending);
        let output = delta_text(&frames);
        assert_eq!(output, expected, "split at {cut}");
        assert!(!output.contains("corp-secret"), "secret leaked at {cut}");
        assert!(!output.contains("__PKV_"), "token leaked at {cut}");
    }
    assert_eq!(expected.matches("[REDACTED]").count(), 2);

    let marker_scrubber = SecretScrubber::new(["__PKV_"]);
    let overlap = format!("A {token} B");
    let overlap_expected = ordered_scrub_restore(&marker_scrubber, &map, &overlap);
    let marker_policy = policy(true, Some(engine.clone()), marker_scrubber, map.clone());
    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    let (first, second) = overlap.split_at(overlap.len() / 2);
    accept_text(&mut state, delta_frame(TextKind::OutputText, "msg", 0, 0, first), &mut pending, &marker_policy).unwrap();
    accept_text(&mut state, delta_frame(TextKind::OutputText, "msg", 0, 0, second), &mut pending, &marker_policy).unwrap();
    state.finish_item("msg", 0, &mut pending, &marker_policy).unwrap();
    let output = delta_text(&drain(&mut pending));
    assert_eq!(output, overlap_expected);
    assert!(!output.contains("__PKV_"));

    let escaped = parse_payload(
        r#"{"type":"response.output_text.delta","item_id":"msg","output_index":0,"content_index":0,"delta":"caf\u00e9 \ud83d\ude42"}"#,
    );
    let escaped_policy = policy(true, Some(engine), SecretScrubber::default(), RehydrationMap::new());
    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    let expected = escaped.value()["delta"].as_str().unwrap().to_string();
    assert_eq!(expected, "café 🙂");
    accept_text(&mut state, escaped, &mut pending, &escaped_policy).unwrap();
    state.finish_item("msg", 0, &mut pending, &escaped_policy).unwrap();
    assert_eq!(delta_text(&drain(&mut pending)), expected);
}

#[test]
fn codex_text_enabled_restores_split_token() {
    let (map, token) = token_map("acme-corp");
    let raw = format!("start {token} end");
    let expected = rehydrate_text(&raw, &map).0;
    assert_eq!(expected, "start acme-corp end");
    let token_offset = "start ".len();
    let (first, rest) = raw.split_at(token_offset + 8);
    let (second, third) = rest.split_at(8);
    let policy = policy(true, Some(rule_engine(Vec::new(), None)), SecretScrubber::default(), map);
    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    accept_text(&mut state, delta_frame(TextKind::OutputText, "msg", 0, 0, first), &mut pending, &policy).unwrap();
    assert!(drain(&mut pending).is_empty(), "partial marker is held back");
    accept_text(&mut state, delta_frame(TextKind::OutputText, "msg", 0, 0, second), &mut pending, &policy).unwrap();
    let frames = drain(&mut pending);
    assert_eq!(frames.len(), 1, "safe prefix releases before done");
    assert_eq!(frames[0].value()["delta"], "start ");
    accept_text(&mut state, delta_frame(TextKind::OutputText, "msg", 0, 0, third), &mut pending, &policy).unwrap();
    let frames = drain(&mut pending);
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].value()["delta"], "");
    assert_eq!(frames[1].value()["delta"], "acme-corp end");
    let released = format!(
        "{}{}{}",
        "start ",
        frames[0].value()["delta"].as_str().unwrap(),
        frames[1].value()["delta"].as_str().unwrap()
    );
    assert_eq!(released, expected);
    assert!(!released.contains("__PKV_"));
    state.finish_item("msg", 0, &mut pending, &policy).unwrap();
    assert!(drain(&mut pending).is_empty());
}

#[test]
fn codex_text_done_repeats_released_concat() {
    let engine = rule_engine(
        vec![custom_rule("custom.block", "HIDDEN-[0-9]+", PolicyAction::Block, None)],
        None,
    );
    let blocking = policy(true, Some(engine), SecretScrubber::default(), RehydrationMap::new());
    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    accept_text(&mut state, delta_frame(TextKind::OutputText, "msg", 0, 0, "safe HID"), &mut pending, &blocking).unwrap();
    accept_text(&mut state, delta_frame(TextKind::OutputText, "msg", 0, 0, "DEN-42 danger"), &mut pending, &blocking).unwrap();
    let deltas = drain(&mut pending);
    let concat = delta_text(&deltas);
    assert_eq!(concat, "safe HIDDEN-42 danger");
    accept_text(&mut state, done_frame(TextKind::OutputText, "msg", 0, 0, json!("safe HIDDEN-42 danger")), &mut pending, &blocking).unwrap();
    let done = drain(&mut pending);
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].event_type(), "response.output_text.done");
    assert_eq!(done[0].value()["text"].as_str(), Some(concat.as_str()));

    let part = event_frame(
        "response.content_part.done",
        json!({
            "item_id": "msg",
            "output_index": 0,
            "content_index": 0,
            "part": {
                "type": "output_text",
                "text": "safe HIDDEN-42 danger"
            }
        }),
    );
    state.accept_part_done(part, TextKind::OutputText, &mut pending, &blocking).unwrap();
    let parts = drain(&mut pending);
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].event_type(), "response.content_part.done");
    assert_eq!(parts[0].value()["part"]["text"].as_str(), Some(concat.as_str()));

    let conflict = event_frame(
        "response.content_part.done",
        json!({
            "item_id": "msg",
            "output_index": 0,
            "content_index": 0,
            "part": {
                "type": "output_text",
                "text": "safe HIDDEN-99 danger"
            }
        }),
    );
    let failure = state
        .accept_part_done(conflict, TextKind::OutputText, &mut pending, &blocking)
        .expect_err("conflicting repeat must fail");
    assert_eq!(failure.kind(), NativeStreamFailureKind::InvalidFrame);
    assert!(drain(&mut pending).is_empty());
}

#[test]
fn codex_text_enabled_block_survives_marker_holdback() {
    let (map, _token) = token_map("acme-corp");
    assert!(!map.is_empty());
    let engine = rule_engine(
        vec![custom_rule("custom.block", "BLOCK_ME_", PolicyAction::Block, None)],
        None,
    );
    let blocking = policy(true, Some(engine), SecretScrubber::default(), map);
    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    let failure = accept_text(
        &mut state,
        delta_frame(TextKind::OutputText, "msg", 0, 0, "BLOCK_ME_"),
        &mut pending,
        &blocking,
    )
    .expect_err("blocked delta must fail before marker holdback splits it");
    assert_eq!(failure.kind(), NativeStreamFailureKind::PolicyBlocked);
    assert!(drain(&mut pending).is_empty(), "blocked text released nothing");
}

#[test]
fn codex_text_enabled_block_survives_credential_holdback() {
    let (map, _token) = token_map("acme-corp");
    assert!(!map.is_empty());
    let engine = rule_engine(
        vec![custom_rule("custom.block", "BLOCK_ME_$", PolicyAction::Block, None)],
        None,
    );
    let blocking = policy(true, Some(engine), SecretScrubber::new(["ME_42"]), map);
    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    accept_text(
        &mut state,
        delta_frame(TextKind::OutputText, "msg", 0, 0, "BLOCK_ME_"),
        &mut pending,
        &blocking,
    )
    .expect("credential prefix defers policy evaluation");
    assert!(drain(&mut pending).is_empty(), "held delta released nothing");
    let failure = accept_text(
        &mut state,
        delta_frame(TextKind::OutputText, "msg", 0, 0, "oops"),
        &mut pending,
        &blocking,
    )
    .expect_err("resolved credential prefix must expose the blocked match");
    assert_eq!(failure.kind(), NativeStreamFailureKind::PolicyBlocked);
    assert!(drain(&mut pending).is_empty(), "blocked frames released nothing");
}

#[test]
fn codex_text_frames_evaluate_separately() {
    let (map, _token) = token_map("acme-corp");
    let engine = rule_engine(
        vec![custom_rule(
            "custom.replace",
            "BLOCK_ME_$",
            PolicyAction::Replace,
            Some("Y"),
        )],
        None,
    );
    let rewriting = policy(true, Some(engine), SecretScrubber::new(["ME_42"]), map);
    let mut state = NativeTextState::new(64 * 1024);
    let mut pending = PendingEvents::new(64 * 1024);
    accept_text(
        &mut state,
        delta_frame(TextKind::OutputText, "msg", 0, 0, "BLOCK_ME_"),
        &mut pending,
        &rewriting,
    )
    .expect("first delta accepted");
    assert!(drain(&mut pending).is_empty(), "held delta releases nothing");
    accept_text(
        &mut state,
        delta_frame(TextKind::OutputText, "msg", 0, 0, "oops"),
        &mut pending,
        &rewriting,
    )
    .expect("second delta accepted");
    accept_text(
        &mut state,
        done_frame(TextKind::OutputText, "msg", 0, 0, json!("BLOCK_ME_oops")),
        &mut pending,
        &rewriting,
    )
    .expect("done accepted");
    let frames = drain(&mut pending);
    let deltas: Vec<&str> = frames
        .iter()
        .filter(|frame| frame.event_type().ends_with(".delta"))
        .map(|frame| frame.value()["delta"].as_str().expect("delta string"))
        .collect();
    assert_eq!(deltas, vec!["Y", "oops"]);
    let done = frames
        .iter()
        .find(|frame| frame.event_type() == "response.output_text.done")
        .expect("done event");
    assert_eq!(done.value()["text"], "Yoops");
}

#[test]
fn codex_text_recurring_credential_prefix_tails_scale() {
    let delta = format!("m{}a", "x".repeat(78));
    assert_eq!(delta.len(), 80);
    for enabled in [false, true] {
        let policy = policy(
            enabled,
            Some(rule_engine(Vec::new(), None)),
            codex_scrubber("ab"),
            RehydrationMap::new(),
        );
        let mut state = NativeTextState::new(2 * 1024 * 1024);
        let mut pending = PendingEvents::new(2 * 1024 * 1024);
        let mut released = String::new();
        let mut full = String::new();
        for index in 0..1500 {
            accept_text(
                &mut state,
                delta_frame(TextKind::OutputText, "msg", 0, 0, &delta),
                &mut pending,
                &policy,
            )
            .expect("delta accepted");
            let frames = drain(&mut pending);
            if index > 0 {
                assert!(
                    frames.iter().any(|frame| {
                        frame.event_type().ends_with(".delta")
                            && frame.value()["delta"]
                                .as_str()
                                .is_some_and(|delta| !delta.is_empty())
                    }),
                    "every drain after the first delta must release a non-empty delta in mode {enabled}"
                );
            }
            released.push_str(&delta_text(&frames));
            full.push_str(&delta);
        }
        accept_text(
            &mut state,
            done_frame(TextKind::OutputText, "msg", 0, 0, json!(full)),
            &mut pending,
            &policy,
        )
        .expect("done accepted");
        let frames = drain(&mut pending);
        released.push_str(&delta_text(&frames));
        let done = frames.last().expect("done event");
        assert_eq!(done.event_type(), "response.output_text.done");
        assert_eq!(done.value()["text"].as_str(), Some(released.as_str()));
        assert_eq!(released.len(), 1500 * 80);
        assert!(!released.contains("ab"), "credential leaked in mode {enabled}");
    }

    let first = format!("m{}a", "x".repeat(78));
    let second = format!("b{}a", "y".repeat(78));
    let expected = format!("m{}[REDACTED]{}a", "x".repeat(78), "y".repeat(78));
    for enabled in [false, true] {
        let policy = policy(
            enabled,
            Some(rule_engine(Vec::new(), None)),
            codex_scrubber("ab"),
            RehydrationMap::new(),
        );
        let mut state = NativeTextState::new(64 * 1024);
        let mut pending = PendingEvents::new(64 * 1024);
        accept_text(
            &mut state,
            delta_frame(TextKind::OutputText, "msg", 0, 0, &first),
            &mut pending,
            &policy,
        )
        .expect("first delta accepted");
        assert!(drain(&mut pending).is_empty(), "held delta releases nothing");
        accept_text(
            &mut state,
            delta_frame(TextKind::OutputText, "msg", 0, 0, &second),
            &mut pending,
            &policy,
        )
        .expect("second delta accepted");
        accept_text(
            &mut state,
            done_frame(
                TextKind::OutputText,
                "msg",
                0,
                0,
                json!(format!("{first}{second}")),
            ),
            &mut pending,
            &policy,
        )
        .expect("done accepted");
        let frames = drain(&mut pending);
        let released = delta_text(&frames);
        assert_eq!(released.matches("[REDACTED]").count(), 1, "mode {enabled}");
        assert_eq!(released, expected, "mode {enabled}");
        assert!(!released.contains("ab"), "credential leaked in mode {enabled}");
        let done = frames.last().expect("done event");
        assert_eq!(done.event_type(), "response.output_text.done");
        assert_eq!(done.value()["text"].as_str(), Some(released.as_str()));
    }
}

#[tokio::test]
async fn codex_text_large_held_frame_uses_own_budget() {
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let gate = SourceGate::new();
    let source = format!("{}ax", "m".repeat(70 * 1024 - 1));
    let first = &source[..70 * 1024];
    assert_eq!(first.as_bytes().last(), Some(&b'a'));
    let mut output_policy = driver_policy(true);
    output_policy.scrubber = codex_scrubber("ab");
    let item = json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "output_text", "text": source.as_str()}],
    });
    let chunks = vec![
        created(1),
        driver_event_frame(
            "response.output_text.delta",
            json!({
                "sequence_number": 2, "item_id": "msg_1", "output_index": 0,
                "content_index": 0, "delta": first,
            }),
        ),
        driver_event_frame(
            "response.output_text.delta",
            json!({
                "sequence_number": 3, "item_id": "msg_1", "output_index": 0,
                "content_index": 0, "delta": "x",
            }),
        ),
        driver_event_frame(
            "response.output_text.done",
            json!({
                "sequence_number": 4, "item_id": "msg_1", "output_index": 0,
                "content_index": 0, "text": source.as_str(),
            }),
        ),
        driver_event_frame(
            "response.output_item.done",
            json!({"sequence_number": 5, "output_index": 0, "item": item.clone()}),
        ),
        driver_event_frame(
            "response.completed",
            json!({
                "sequence_number": 6,
                "response": {
                    "id": "resp_stream_1", "object": "response", "status": "completed",
                    "output": [item],
                }
            }),
        ),
    ];
    let (stream, receiver) = stream_with_limit(
        chunks,
        gate,
        output_policy,
        &metrics,
        4 * 1024 * 1024,
    );
    let events = delivered_events(&collect_body(stream).await);
    let mut released = String::new();
    for event in &events {
        if event["type"] == "response.output_text.delta" {
            released.push_str(event["delta"].as_str().expect("delta string"));
        }
    }
    assert_eq!(released, source, "released concat equals source byte-for-byte");
    assert!(!released.contains("ab"), "credential leaked");
    let done = events
        .iter()
        .find(|event| event["type"] == "response.output_text.done")
        .expect("done event delivered");
    assert_eq!(done["text"], source);
    assert!(
        events.iter().all(|event| event["type"] != "response.failed"),
        "large held frame must not fail closed"
    );
    let (_, outcome) = single_event(receiver);
    assert_eq!(outcome, Some("complete"));
}
