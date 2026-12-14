//! Live one-frame policy tests: scrub-before-policy, per-line evaluation,
//! block/failure staging, source barriers, framing preservation and staging
//! growth.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use bytes::Bytes;
use futures_util::StreamExt;
use pokrov_core::{
    rehydrate::{RehydrationMap, SseStreamRehydrator, TokenDeriver, MAX_EVENT_BUFFER_BYTES},
    types::{
        CategoryActions, CustomRule, DetectionCategory, EvaluationMode, EvaluatorConfig,
        PolicyAction, PolicyProfile,
    },
    SanitizationEngine,
};
use serde_json::{json, Value};

use super::super::policy::{evaluate_policy_payload, sanitize_chat_sse_stream};
use super::super::restore::restore_complete_frame;
use super::{inspect_chat_frame, ApprovedFrame, FrameFailure, FrameOutcome, PolicyTotals};
use crate::redaction::SecretScrubber;
use crate::stream::{BarrierKind, FrameReader, SourceFrame, SourceFrameKind};
use crate::types::SseBodyStream;

fn profile(actions: CategoryActions) -> PolicyProfile {
    PolicyProfile {
        profile_id: "strict".to_string(),
        mode_default: EvaluationMode::Enforce,
        category_actions: actions,
        mask_visible_suffix: 4,
        max_hits_per_request: 4096,
        custom_rules: Vec::new(),
        custom_rules_enabled: false,
        disabled_builtin_rules: Vec::new(),
        ner_enabled: false,
        dictionary_rules: Vec::new(),
    }
}

fn allow_actions() -> CategoryActions {
    CategoryActions {
        secrets: PolicyAction::Allow,
        pii: PolicyAction::Allow,
        corporate_markers: PolicyAction::Allow,
        custom: PolicyAction::Allow,
    }
}

fn redact_actions() -> CategoryActions {
    CategoryActions {
        secrets: PolicyAction::Redact,
        pii: PolicyAction::Redact,
        corporate_markers: PolicyAction::Redact,
        custom: PolicyAction::Redact,
    }
}

fn build(profile: PolicyProfile) -> SanitizationEngine {
    SanitizationEngine::new(EvaluatorConfig {
        default_profile: profile.profile_id.clone(),
        rehydration_key: None,
        profiles: BTreeMap::from([(profile.profile_id.clone(), profile)]),
    })
    .expect("engine should build")
}

fn allow_engine() -> SanitizationEngine {
    build(profile(allow_actions()))
}

fn redact_engine() -> SanitizationEngine {
    build(profile(redact_actions()))
}

fn rule(pattern: &str, action: PolicyAction, template: Option<&str>) -> CustomRule {
    CustomRule {
        rule_id: format!("custom.{pattern}"),
        category: DetectionCategory::Custom,
        pattern: pattern.to_string(),
        action,
        priority: 100,
        replacement_template: template.map(str::to_string),
        enabled: true,
        deterministic: None,
    }
}

fn scrubber(secrets: &[&str]) -> SecretScrubber {
    SecretScrubber::new(secrets.iter().copied())
}

fn content_event(content: &str) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices": [{"index": 0, "delta": {"content": content}}]})
    )
}

fn complete(bytes: &[u8]) -> SourceFrame {
    SourceFrame {
        bytes: Bytes::copy_from_slice(bytes),
        start: 0,
        kind: SourceFrameKind::Complete,
        continuation: Bytes::new(),
    }
}

fn inspect(bytes: &[u8], scrubber: &SecretScrubber, engine: &SanitizationEngine) -> FrameOutcome {
    inspect_chat_frame(complete(bytes), scrubber, "req-live", "strict", engine)
}

fn approve(outcome: FrameOutcome) -> ApprovedFrame {
    match outcome {
        FrameOutcome::Approved(frame) => frame,
        other => panic!("expected approved, got {other:?}"),
    }
}

fn first_payload(bytes: &[u8]) -> Value {
    let text = std::str::from_utf8(bytes).expect("utf-8");
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let line = text
        .lines()
        .find(|line| line.starts_with("data: ") && !line.contains("[DONE]"))
        .expect("data line");
    serde_json::from_str(line.strip_prefix("data: ").expect("data prefix")).expect("payload")
}

#[test]
fn ordinary_frame_matches_buffered_sanitizer() {
    let engine = redact_engine();
    let event = content_event("contact sk-live-12345678 now");
    let approved = approve(inspect(event.as_bytes(), &scrubber(&[]), &engine));

    let buffered =
        sanitize_chat_sse_stream("req-live", "strict", &event, &engine).expect("buffered");
    assert_eq!(approved.bytes.as_ref(), buffered.body.as_bytes());
    assert_eq!(approved.totals.final_action, buffered.final_action);
    assert_eq!(approved.totals.rule_hits_total, buffered.rule_hits_total);
    assert_eq!(approved.barrier, None);
    assert_eq!(approved.kind, SourceFrameKind::Complete);
    assert!(!first_payload(&approved.bytes).to_string().contains("sk-live-12345678"));

    let input: Value = serde_json::from_str(
        event.strip_prefix("data: ").expect("data prefix").trim_end(),
    )
    .expect("input payload");
    let evaluated =
        evaluate_policy_payload("req-live", "strict", input, &engine).expect("evaluation");
    assert_eq!(
        first_payload(&approved.bytes),
        serde_json::from_str::<Value>(&evaluated.encoded).expect("encoded payload")
    );
}

#[test]
fn credential_scrub_covers_control_and_decoded_json() {
    let engine = allow_engine();
    let secret = "sk-live-123456";
    let event = format!(
        "event: note {secret}\ndata: {}\n\n",
        json!({ secret: secret, "text": secret })
    );
    let approved = approve(inspect(event.as_bytes(), &scrubber(&[secret]), &engine));
    let text = String::from_utf8(approved.bytes.to_vec()).expect("utf-8");

    assert!(!text.contains(secret), "scrubbed frame must not echo the secret");
    assert!(text.starts_with("event: note [REDACTED]\n"));
    assert!(text.contains("[REDACTED]"));
    let payload = first_payload(&approved.bytes);
    assert!(!payload.to_string().contains(secret));
}

#[test]
fn block_on_a_later_line_suppresses_every_byte() {
    let mut profile = profile(allow_actions());
    profile.custom_rules_enabled = true;
    profile.custom_rules = vec![
        rule("SAFEHIT", PolicyAction::Redact, None),
        rule("BLOCKME", PolicyAction::Block, None),
    ];
    let engine = build(profile);
    let event = format!(
        "data: {}\ndata: {}\n\n",
        json!({"choices": [{"index": 0, "delta": {"content": "SAFEHIT"}}]}),
        json!({"choices": [{"index": 0, "delta": {"content": "BLOCKME"}}]})
    );

    match inspect(event.as_bytes(), &scrubber(&[]), &engine) {
        FrameOutcome::Blocked(totals) => {
            assert_eq!(totals.final_action, PolicyAction::Block);
            assert!(totals.rule_hits_total >= 2, "prior and blocking hits retained");
        }
        other => panic!("expected block, got {other:?}"),
    }
}

#[test]
fn later_invalid_line_keeps_prior_totals_without_releasing_bytes() {
    let mut profile = profile(allow_actions());
    profile.custom_rules_enabled = true;
    profile.custom_rules = vec![rule("SAFEHIT", PolicyAction::Redact, None)];
    let engine = build(profile);
    let event = format!(
        "data: {}\ndata: not-json\n\n",
        json!({"choices": [{"index": 0, "delta": {"content": "SAFEHIT"}}]})
    );

    match inspect(event.as_bytes(), &scrubber(&[]), &engine) {
        FrameOutcome::Failed(FrameFailure::InvalidFrame, totals) => {
            assert_eq!(totals.final_action, PolicyAction::Redact);
            assert_eq!(totals.rule_hits_total, 1);
        }
        other => panic!("expected invalid-frame failure, got {other:?}"),
    }
}

#[test]
fn evaluation_failure_is_bounded_and_unreleased() {
    let event = content_event("hello");
    let outcome = inspect_chat_frame(
        complete(event.as_bytes()),
        &scrubber(&[]),
        "req-live",
        "missing-profile",
        &allow_engine(),
    );
    match outcome {
        FrameOutcome::Failed(FrameFailure::Evaluation, totals) => {
            assert_eq!(totals, PolicyTotals::default());
        }
        other => panic!("expected evaluation failure, got {other:?}"),
    }
}

#[test]
fn invalid_utf8_and_non_json_data_fail_closed() {
    for bytes in [b"data: \xff\xfe\n\n".as_slice(), b"data: not-json\n\n"] {
        match inspect(bytes, &scrubber(&[]), &allow_engine()) {
            FrameOutcome::Failed(FrameFailure::InvalidFrame, totals) => {
                assert_eq!(totals, PolicyTotals::default());
            }
            other => panic!("expected invalid frame, got {other:?}"),
        }
    }
}

#[test]
fn keepalive_control_lines_and_done_are_preserved() {
    let engine = allow_engine();
    let keepalive = b": keepalive\n\n";
    let approved = approve(inspect(keepalive, &scrubber(&[]), &engine));
    assert_eq!(approved.bytes.as_ref(), keepalive);

    let event = "event: message\r\nid: 7\r\nx-unknown: value\r\ndata: [DONE]\r\n\r\n";
    let approved = approve(inspect(event.as_bytes(), &scrubber(&[]), &engine));
    assert!(approved.success_marker);
    let text = String::from_utf8(approved.bytes.to_vec()).expect("utf-8");
    assert!(text.starts_with("event: message\r\nid: 7\r\nx-unknown: value\r\n"));
    assert!(text.contains("data: [DONE]\r\n\r\n"));
}

#[test]
fn initial_bom_is_preserved_and_not_parsed_as_payload() {
    let engine = allow_engine();
    let payload = json!({"choices": [{"index": 0, "delta": {"content": "hi"}}]});
    let event = format!("\u{feff}data: {payload}\n\n");
    let approved = approve(inspect(event.as_bytes(), &scrubber(&[]), &engine));
    assert!(approved.bytes.starts_with(b"\xEF\xBB\xBF"));
    assert_eq!(first_payload(&approved.bytes)["choices"][0]["delta"]["content"], "hi");
}

#[test]
fn clean_tail_is_evaluated_but_stays_unterminated() {
    let engine = allow_engine();
    let payload = json!({"choices": [{"index": 0, "delta": {"content": "tail"}}]});
    let event = format!("data: {payload}");
    let outcome = inspect_chat_frame(
        SourceFrame {
            bytes: Bytes::copy_from_slice(event.as_bytes()),
            start: 0,
            kind: SourceFrameKind::CleanEofTail,
            continuation: Bytes::new(),
        },
        &scrubber(&[]),
        "req-live",
        "strict",
        &engine,
    );
    let approved = approve(outcome);
    assert_eq!(approved.kind, SourceFrameKind::CleanEofTail);
    assert!(!approved.bytes.ends_with(b"\n\n"));
    assert_eq!(first_payload(&approved.bytes)["choices"][0]["delta"]["content"], "tail");
}

#[test]
fn scrub_reencoding_keeps_raw_duplicate_member_barrier() {
    let engine = allow_engine();
    let secret = "sk-live-123456";
    let duplicate = format!(
        "{{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{secret}\",\
         \"tool_calls\":[{{\"index\":0,\"index\":0,\"function\":\
         {{\"arguments\":\"{{}}\"}}}}]}}}}]}}"
    );
    let event = format!("data: {duplicate}\n\n");
    let approved = approve(inspect(event.as_bytes(), &scrubber(&[secret]), &engine));
    assert_eq!(approved.barrier, Some(BarrierKind::Ambiguous));
    assert!(!String::from_utf8(approved.bytes.to_vec()).unwrap().contains(secret));
}

#[test]
fn raw_oversize_wins_and_ignores_scrub_shrinkage() {
    let secret = "S".repeat(64);
    let repeats = MAX_EVENT_BUFFER_BYTES / secret.len() + 64;
    let content = secret.repeat(repeats);
    let content_json = serde_json::to_string(&content).expect("content JSON");
    // Duplicate members make the raw frame ambiguous too; oversize wins.
    let event = format!(
        "data: {{\"choices\":[{{\"index\":0,\"index\":0,\"delta\":\
         {{\"content\":{content_json}}}}}]}}\n\n"
    );
    assert!(event.len() > MAX_EVENT_BUFFER_BYTES);
    let scrubber = SecretScrubber::new([secret]);

    let approved = approve(inspect(event.as_bytes(), &scrubber, &allow_engine()));
    assert_eq!(approved.barrier, Some(BarrierKind::Oversize));
    assert!(
        approved.bytes.len() < MAX_EVENT_BUFFER_BYTES,
        "scrubbed frame shrank below the restoration threshold"
    );
}

fn expansion_engine() -> SanitizationEngine {
    let expansion = "L".repeat(4096);
    let mut profile = profile(allow_actions());
    profile.custom_rules_enabled = true;
    profile.custom_rules = vec![rule("Z", PolicyAction::Replace, Some(&expansion))];
    build(profile)
}

#[test]
fn policy_growth_above_the_restoration_threshold_stays_ordinary() {
    let engine = expansion_engine();
    // Padding raises the per-frame staging budget above the 1 MiB result.
    let payload = json!({
        "pad": "p".repeat(200_000),
        "choices": [{"index": 0, "delta": {"content": "Z".repeat(300)}}]
    });
    let event = format!("data: {payload}\n\n");
    assert!(event.len() < MAX_EVENT_BUFFER_BYTES);

    let approved = approve(inspect(event.as_bytes(), &scrubber(&[]), &engine));
    assert_eq!(approved.barrier, None, "raw source was below the threshold");
    assert!(
        approved.bytes.len() > MAX_EVENT_BUFFER_BYTES,
        "policy expansion grows the approved frame past the restoration threshold"
    );
    assert!(approved.totals.rule_hits_total >= 1);
}

#[test]
fn staging_budget_allows_a_replacement_within_the_cap() {
    let engine = expansion_engine();
    let event = content_event(&"Z".repeat(5));
    let approved = approve(inspect(event.as_bytes(), &scrubber(&[]), &engine));
    assert!(approved.bytes.len() > event.len());
    assert_eq!(approved.totals.rule_hits_total, 5);
}

#[test]
fn staging_budget_aborts_many_expanded_data_lines() {
    let engine = expansion_engine();
    let line = || {
        format!(
            "data: {}",
            json!({"choices": [{"index": 0, "delta": {"content": "Z".repeat(10)}}]})
        )
    };
    let lines: Vec<String> = (0..8).map(|_| line()).collect();
    let event = format!("{}\n\n", lines.join("\n"));

    match inspect(event.as_bytes(), &scrubber(&[]), &engine) {
        FrameOutcome::Failed(FrameFailure::StagingLimit, totals) => {
            assert!(totals.rule_hits_total >= 10);
        }
        other => panic!("expected staging limit, got {other:?}"),
    }
}

#[test]
fn approved_frame_runs_through_the_shared_restorer() {
    let deriver = TokenDeriver::new(b"live-policy-test-key");
    let mut map = RehydrationMap::new();
    let token = map.token_for(&deriver, "acme-corp");
    let event = content_event(&format!("use {token} now"));
    let approved = approve(inspect(event.as_bytes(), &scrubber(&[]), &allow_engine()));

    let mut rehydrator = SseStreamRehydrator::new_chat_completions(map);
    let restored = restore_complete_frame(&mut rehydrator, &approved.bytes, approved.barrier);
    let text = String::from_utf8(restored).expect("utf-8");
    assert!(text.contains("use acme-corp now"));
    assert!(!text.contains("__PKV_"));
}

#[test]
fn multi_data_lines_stay_separate_after_scrub() {
    let secret = "sk-live-123456";
    let escaped = "sk\\u002dlive\\u002d123456";
    let event =
        format!("data: {{\"text\":\"{escaped}\"}}\r\ndata: {{\"text\":\"clean\"}}\r\n\r\n");
    let approved = approve(inspect(event.as_bytes(), &scrubber(&[secret]), &allow_engine()));
    let text = String::from_utf8(approved.bytes.to_vec()).expect("utf-8");

    assert_eq!(text.matches("data:").count(), 2, "physical lines never collapse");
    assert!(!text.contains(secret));
    assert!(text.contains("data: {\"text\":\"clean\"}\r\n"));
    assert!(text.ends_with("\r\n\r\n"));
}

#[test]
fn nbsp_only_data_is_not_a_keepalive() {
    let event = "data: \u{a0}\n\n";
    match inspect(event.as_bytes(), &scrubber(&[]), &allow_engine()) {
        FrameOutcome::Failed(FrameFailure::InvalidFrame, totals) => {
            assert_eq!(totals, PolicyTotals::default());
        }
        other => panic!("expected invalid frame, got {other:?}"),
    }
}

#[test]
fn malformed_data_lines_are_not_joined_by_scrub() {
    let secret = "sk-live-123456";
    let event = format!("data: {{\"a\":\"{secret}\",\ndata: \"b\":1}}\n\n");
    match inspect(event.as_bytes(), &scrubber(&[secret]), &allow_engine()) {
        FrameOutcome::Failed(FrameFailure::InvalidFrame, _) => {}
        other => panic!("expected invalid frame, got {other:?}"),
    }
}

#[test]
fn empty_data_field_is_preserved_with_real_data() {
    let event = "data:\ndata: {\"text\":\"clean\"}\n\n";
    let approved = approve(inspect(event.as_bytes(), &scrubber(&[]), &allow_engine()));
    let text = String::from_utf8(approved.bytes.to_vec()).expect("utf-8");

    assert_eq!(text.matches("data:").count(), 2);
    assert!(text.starts_with("data:\n"));
    assert!(text.contains("data: {\"text\":\"clean\"}\n\n"));
}

#[test]
fn noninitial_bom_stays_ordinary_line_content() {
    let event = "\u{feff}data: {\"text\":\"clean\"}\n\n";
    let frame = SourceFrame {
        bytes: Bytes::copy_from_slice(event.as_bytes()),
        start: 10,
        kind: SourceFrameKind::Complete,
        continuation: Bytes::new(),
    };
    let approved = approve(inspect_chat_frame(
        frame,
        &scrubber(&[]),
        "req-live",
        "strict",
        &allow_engine(),
    ));

    assert_eq!(approved.bytes.as_ref(), event.as_bytes());
    assert_eq!(approved.barrier, None);
}

#[tokio::test]
async fn split_crlf_continuation_preserves_next_frame_decision() {
    let first = Bytes::from_static(b"data: {}\r\n\r");
    let body = format!(": {}", "x".repeat(MAX_EVENT_BUFFER_BYTES - 2));
    assert_eq!(body.len(), MAX_EVENT_BUFFER_BYTES);
    let second = Bytes::from(format!("{body}\n\n"));
    let mut wire = first.to_vec();
    wire.push(b'\n');
    wire.extend_from_slice(&second);

    let polls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&polls);
    let chunks = VecDeque::from([first.clone(), Bytes::copy_from_slice(&wire[first.len()..])]);
    let source: SseBodyStream = futures_util::stream::unfold(
        (chunks, counter),
        |(mut chunks, counter)| async move {
            counter.fetch_add(1, Ordering::SeqCst);
            chunks
                .pop_front()
                .map(|chunk| (Ok::<_, reqwest::Error>(chunk), (chunks, counter)))
        },
    )
    .boxed();
    let mut reader = FrameReader::new(source, MAX_EVENT_BUFFER_BYTES * 4);

    let first_frame = reader.next_frame().await.expect("read").expect("first");
    assert_eq!(first_frame.start, 0);
    assert_eq!(polls.load(Ordering::SeqCst), 1, "no EOF poll for the first frame");
    let next = reader.next_frame().await.expect("read").expect("second");
    assert_eq!(polls.load(Ordering::SeqCst), 2, "the LF resolves with the next frame");
    assert_eq!(next.continuation, Bytes::from_static(b"\n"));
    assert_eq!(next.start, first.len() + 1);
    assert_eq!(next.bytes, second);
    assert!(!next.bytes.starts_with(b"\n"));

    let mut reassembled = first_frame.bytes.to_vec();
    reassembled.extend_from_slice(&next.continuation);
    reassembled.extend_from_slice(&next.bytes);
    assert_eq!(reassembled, wire, "the LF is forwarded exactly once");

    let engine = allow_engine();
    let approved = approve(inspect_chat_frame(
        next,
        &scrubber(&[]),
        "req-live",
        "strict",
        &engine,
    ));
    assert_eq!(approved.continuation, Bytes::from_static(b"\n"));
    assert_eq!(approved.barrier, None, "the continuation must not count toward the body");

    let coalesced_source: SseBodyStream = futures_util::stream::iter(vec![Ok::<
        Bytes,
        reqwest::Error,
    >(Bytes::copy_from_slice(&wire))])
    .boxed();
    let mut coalesced_reader =
        FrameReader::new(coalesced_source, MAX_EVENT_BUFFER_BYTES * 4);
    let _first = coalesced_reader.next_frame().await.expect("read").expect("first");
    let coalesced_next = coalesced_reader.next_frame().await.expect("read").expect("second");
    assert_eq!(coalesced_next.bytes, approved.bytes);
    assert_eq!(coalesced_next.start, approved.start);
    let coalesced = approve(inspect_chat_frame(
        coalesced_next,
        &scrubber(&[]),
        "req-live",
        "strict",
        &engine,
    ));
    assert_eq!(coalesced.barrier, approved.barrier);
}
