use std::collections::BTreeMap;
use bytes::Bytes;
use pokrov_core::{
    rehydrate::{
        event_boundary_end, RehydrationMap, SseStreamRehydrator, TokenDeriver,
        MAX_EVENT_BUFFER_BYTES,
    },
    types::{
        CategoryActions, CustomRule, DetectionCategory, EvaluationMode, EvaluatorConfig,
        PolicyAction, PolicyProfile,
    },
    SanitizationEngine,
};
use crate::{
    errors::LLMProxyError,
    redaction::SecretScrubber,
    stream::{
        inspect_chat_frame, restore_complete_frame, FrameOutcome, SourceFrame,
        SourceFrameKind,
    },
};
use super::{rehydrate_chat_sse_stream, sanitize_chat_sse_stream, BarrierKind};
fn engine() -> SanitizationEngine {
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
        custom_rules: Vec::new(),
        custom_rules_enabled: false,
        disabled_builtin_rules: Vec::new(),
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
fn token_map(fragment: &str) -> (RehydrationMap, String) {
    let deriver = TokenDeriver::new(b"chat-policy-test-key");
    let mut map = RehydrationMap::new();
    let token = map.token_for(&deriver, fragment);
    (map, token)
}
fn event(arguments: &str, ending: &str) -> String {
    let payload = serde_json::json!({
        "id": "c1",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "m",
        "choices": [{
            "index": 0,
            "delta": {"tool_calls": [{
                "index": 0,
                "function": {"arguments": arguments}
            }]},
            "finish_reason": null
        }]
    });
    format!("data: {payload}{ending}{ending}")
}
fn content_event(content: &str, ending: &str) -> String {
    let payload = serde_json::json!({
        "id": "c1",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "m",
        "choices": [{
            "index": 0,
            "delta": {"content": content},
            "finish_reason": null
        }]
    });
    format!("data: {payload}{ending}{ending}")
}
fn reasoning_event(content: &str, ending: &str) -> String {
    let payload = serde_json::json!({
        "id": "c1",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "m",
        "choices": [{
            "index": 0,
            "delta": {"reasoning_content": content},
            "finish_reason": null
        }]
    });
    format!("data: {payload}{ending}{ending}")
}
fn choice_field(body: &str, choice_index: u64, field: &str) -> String {
    let mut out = String::new();
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data:") else { continue };
        let Ok(payload) = serde_json::from_str::<serde_json::Value>(data.trim()) else {
            continue;
        };
        let Some(choices) = payload.get("choices").and_then(serde_json::Value::as_array) else {
            continue;
        };
        for choice in choices {
            if choice.get("index").and_then(serde_json::Value::as_u64) != Some(choice_index) {
                continue;
            }
            if let Some(value) = choice
                .get("delta")
                .and_then(|delta| delta.get(field))
                .and_then(serde_json::Value::as_str)
            {
                out.push_str(value);
            }
        }
    }
    out
}

fn assembled_arguments(body: &str) -> String {
    let mut assembled = String::new();
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data:") else { continue };
        let Ok(payload) = serde_json::from_str::<serde_json::Value>(data.trim()) else {
            continue;
        };
        let Some(choices) = payload.get("choices").and_then(serde_json::Value::as_array) else {
            continue;
        };
        for choice in choices {
            let Some(calls) = choice
                .get("delta")
                .and_then(|delta| delta.get("tool_calls"))
                .and_then(serde_json::Value::as_array)
            else {
                continue;
            };
            for call in calls {
                if let Some(arguments) = call
                    .get("function")
                    .and_then(|function| function.get("arguments"))
                    .and_then(serde_json::Value::as_str)
                {
                    assembled.push_str(arguments);
                }
            }
        }
    }
    assembled
}

#[test]
fn preserves_crlf_frames_and_restores_split_argument_tokens() {
    let (map, token) = token_map("acme\"corp");
    let split = 12;
    let body = format!(
        "{}{}\r\n\r\ndata: [DONE]\r\n\r\n",
        event(&format!("{{\"q\":\"{}", &token[..split]), "\r\n"),
        event(&format!("{}\"}}", &token[split..]), "\r\n"),
    );

    let sanitized = sanitize_chat_sse_stream("req", "strict", &body, &engine())
        .expect("chat policy should succeed");
    assert!(sanitized.source_barriers.is_empty());
    assert!(sanitized.body.contains("\r\n\r\n"));

    let (restored, report) = rehydrate_chat_sse_stream(sanitized, map);
    assert_eq!(report.restored, 1);
    assert!(!restored.contains("__PKV_"));
    let arguments: serde_json::Value =
        serde_json::from_str(&assembled_arguments(&restored)).expect("inner JSON stays valid");
    assert_eq!(arguments["q"], "acme\"corp");
}

#[test]
fn duplicate_member_frame_records_post_policy_barrier() {
    let body = concat!(
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,",
        "\"delta\":{\"tool_calls\":[{\"index\":0,\"index\":0,",
        "\"function\":{\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\r\n\r\n",
        "data: {\"id\":\"tail\"}"
    );
    let sanitized = sanitize_chat_sse_stream("req", "strict", body, &engine())
        .expect("chat policy should succeed");
    assert_eq!(sanitized.source_barriers.len(), 1);
    let (barrier, kind) = &sanitized.source_barriers[0];
    assert_eq!(*kind, BarrierKind::Ambiguous);
    let frame = &sanitized.body[barrier.clone()];
    assert!(frame.contains("\"index\":0"));
    assert!(!frame.contains("\"index\":0,\"index\":0"));
    assert!(frame.ends_with("\r\n\r\n"));
    // The unterminated tail stays unterminated after policy re-encoding.
    assert!(!sanitized.body.ends_with("\r\n\r\n"));
}

#[test]
fn raw_tail_does_not_restore_arguments() {
    let (map, token) = token_map("acme\"corp");
    let tail = event(&format!("{{\"q\":\"{token}\"}}"), "");
    let sanitized = sanitize_chat_sse_stream("req", "strict", &tail, &engine())
        .expect("chat policy should succeed");
    assert!(sanitized.source_barriers.is_empty());
    let (restored, report) = rehydrate_chat_sse_stream(sanitized, map);
    assert_eq!(report.restored, 0);
    assert_eq!(report.unrestored, 1, "the literal raw-tail marker must be counted");
    assert!(restored.contains(&token));
    assert!(!restored.ends_with("\n\n"));
}

#[test]
fn policy_growth_at_event_budget_keeps_restoration() {
    let (map, token) = token_map("acme\"corp");
    let split = 12;
    let make_payload = |filler: usize| {
        serde_json::json!({
            "id": "c1",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0,
                    "function": {"arguments": format!("{{\"q\":\"{}", &token[..split])}
                }]},
                "finish_reason": null
            }],
            "filler": "x".repeat(filler)
        })
    };
    let base_len = make_payload(0).to_string().len();
    let filler = MAX_EVENT_BUFFER_BYTES - "data:".len() - base_len;
    let payload = make_payload(filler).to_string();
    let first = format!("data:{payload}\n\n");
    assert_eq!(first.trim_end_matches('\n').len(), MAX_EVENT_BUFFER_BYTES);
    let body = format!("{first}{}", event(&format!("{}\"}}", &token[split..]), "\n"));

    let sanitized = sanitize_chat_sse_stream("req", "strict", &body, &engine())
        .expect("chat policy should succeed");
    assert!(sanitized.source_barriers.is_empty());
    let first_end = sanitized.body.find("\n\n").expect("first frame delimiter") + 2;
    assert_eq!(
        sanitized.body[..first_end].trim_end_matches('\n').len(),
        MAX_EVENT_BUFFER_BYTES + 1,
        "policy normalization must grow the pre-restore frame past the source cap"
    );

    let (restored, report) = rehydrate_chat_sse_stream(sanitized, map);
    assert_eq!(report.restored, 1);
    let arguments: serde_json::Value =
        serde_json::from_str(&assembled_arguments(&restored)).expect("inner JSON stays valid");
    assert_eq!(arguments["q"], "acme\"corp");
}

#[test]
fn raw_tail_after_text_carry_stays_unterminated() {
    let (map, token) = token_map("acme\"corp");
    let split = 12;
    let first = content_event(&format!("use {}", &token[..split]), "\n");
    let tail = event("{\"tail\":\"plain\"}", "");
    let body = format!("{first}{tail}");

    let sanitized = sanitize_chat_sse_stream("req", "strict", &body, &engine())
        .expect("chat policy should succeed");
    assert!(sanitized.source_barriers.is_empty());
    let (restored, _) = rehydrate_chat_sse_stream(sanitized, map);

    // The raw tail is appended after the finish() carries and keeps its
    // exact bytes: no synthetic terminator may turn it into a new event.
    assert!(restored.ends_with(&tail));
    assert!(!restored.ends_with("\n\n"));
    let carry_and_frames = &restored[..restored.len() - tail.len()];
    assert!(carry_and_frames.ends_with("\n\n"));
    assert_eq!(carry_and_frames.matches("__PKV_").count(), 1);

    let carry_frame = carry_and_frames
        .trim_end_matches('\n')
        .rsplit("\n\n")
        .next()
        .expect("synthetic carry frame");
    let payload: serde_json::Value =
        serde_json::from_str(carry_frame.strip_prefix("data: ").expect("data frame"))
            .expect("synthetic carry JSON");
    assert_eq!(payload["choices"][0]["delta"]["content"], &token[..split]);
}

#[test]
fn buffered_block_keeps_policy_error_contract() {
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
        custom_rules: vec![CustomRule {
            rule_id: "custom.block".to_string(),
            category: DetectionCategory::Custom,
            pattern: "BLOCKME".to_string(),
            action: PolicyAction::Block,
            priority: 100,
            replacement_template: None,
            enabled: true,
            deterministic: None,
        }],
        custom_rules_enabled: true,
        disabled_builtin_rules: Vec::new(),
        ner_enabled: false,
        dictionary_rules: Vec::new(),
    };
    let engine = SanitizationEngine::new(EvaluatorConfig {
        default_profile: "strict".to_string(),
        rehydration_key: None,
        profiles: BTreeMap::from([("strict".to_string(), profile)]),
    })
    .expect("engine should build");

    let body = content_event("BLOCKME", "\n");
    let error = match sanitize_chat_sse_stream("req", "strict", &body, &engine) {
        Err(error) => error,
        Ok(_) => panic!("blocked frame must keep the buffered error contract"),
    };
    assert!(matches!(error, LLMProxyError::PolicyBlocked { .. }));
}


fn parity_engine() -> SanitizationEngine {
    let rule = |id: &str, pattern: &str, action: PolicyAction, replacement: Option<&str>| {
        CustomRule {
            rule_id: id.to_string(),
            category: DetectionCategory::Custom,
            pattern: pattern.to_string(),
            action,
            priority: 100,
            replacement_template: replacement.map(str::to_string),
            enabled: true,
            deterministic: None,
        }
    };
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
        custom_rules: vec![
            rule("custom.token_a", "acme\"corp", PolicyAction::Replace, Some("[PKV_TOKEN]")),
            rule("custom.token_b", "globex\"corp", PolicyAction::Replace, Some("[PKV_TOKEN]")),
            rule("custom.token_c", "initech\"corp", PolicyAction::Replace, Some("[PKV_TOKEN]")),
            rule("custom.mask", "mask-me-1234", PolicyAction::Mask, None),
            rule("custom.redact", "redact-me", PolicyAction::Redact, None),
            rule("custom.replace", "replace-me", PolicyAction::Replace, Some("REPLACED")),
        ],
        ner_enabled: false,
        dictionary_rules: Vec::new(),
    };
    SanitizationEngine::new(EvaluatorConfig {
        default_profile: "strict".to_string(),
        rehydration_key: Some("chat-policy-test-key".to_string()),
        profiles: BTreeMap::from([("strict".to_string(), profile)]),
    })
    .expect("parity engine should build")
}

fn multi_token_map() -> (RehydrationMap, String, String, String, String) {
    let deriver = TokenDeriver::new(b"chat-policy-test-key");
    let mut map = RehydrationMap::new();
    let token_a = map.token_for(&deriver, "acme\"corp");
    let token_b = map.token_for(&deriver, "globex\"corp");
    let token_c = map.token_for(&deriver, "initech\"corp");
    let token_d = map.token_for(&deriver, "cross\"choice");
    (map, token_a, token_b, token_c, token_d)
}

fn live_restore(body: &str, map: RehydrationMap) -> String {
    let engine = parity_engine();
    let scrubber = SecretScrubber::new(Vec::<&str>::new());
    let mut rehydrator = SseStreamRehydrator::new_chat_completions(map);
    let bytes = body.as_bytes();
    let mut cursor = 0usize;
    let mut output = Vec::new();
    while let Some(offset) = event_boundary_end(&bytes[cursor..]) {
        let end = cursor + offset;
        let frame = SourceFrame {
            bytes: Bytes::copy_from_slice(&bytes[cursor..end]),
            start: cursor,
            kind: SourceFrameKind::Complete,
            continuation: Bytes::new(),
        };
        match inspect_chat_frame(frame, &scrubber, "req-live", "strict", &engine) {
            FrameOutcome::Approved(approved) => output.extend(restore_complete_frame(
                &mut rehydrator,
                &approved.bytes,
                approved.barrier,
            )),
            FrameOutcome::Blocked(totals) => {
                panic!("parity fixture must not block: {totals:?}")
            }
            FrameOutcome::Failed(failure, totals) => {
                panic!("parity fixture must not fail: {failure:?} {totals:?}")
            }
        }
        cursor = end;
    }
    output.extend(rehydrator.finish());
    String::from_utf8(output).expect("live output is utf-8")
}

#[test]
fn buffered_and_live_policy_restoration_agree_across_fields() {
    let (buffered_map, token_a, token_b, token_c, token_d) = multi_token_map();
    let (live_map, _, _, _, _) = multi_token_map();
    let split = 12;
    let mut body = String::new();
    body.push_str(&content_event("allow start ", "\n"));
    body.push_str(&content_event(&token_a[..split], "\n"));
    body.push_str(&content_event(&token_a[split..], "\n"));
    body.push_str(&content_event(&format!("cross {}", &token_d[..split]), "\n"));
    body.push_str(&content_event("mask-me-1234 redact-me replace-me", "\n"));
    body.push_str(&content_event("redact-", "\n"));
    body.push_str(&content_event("me", "\n"));
    body.push_str(&reasoning_event("reason ", "\n"));
    body.push_str(&reasoning_event(&token_b[..split], "\n"));
    body.push_str(&reasoning_event(&format!("{} done", &token_b[split..]), "\n"));
    body.push_str(&event(&format!("{{\"q\":\"{}", &token_c[..split]), "\n"));
    body.push_str(&event(&format!("{}\"}}", &token_c[split..]), "\n"));
    body.push_str(&format!(
        "data: {}\n\n",
        serde_json::json!({
            "choices": [{
                "index": 1,
                "delta": {"content": format!("choice-one mask-me-1234 {}", &token_d[split..])},
                "finish_reason": null
            }]
        })
    ));
    body.push_str(&format!(
        "data: {}\n\n",
        serde_json::json!({"meta": {"deep": "redact-me"}})
    ));
    body.push_str("data: [DONE]\n\n");

    let sanitized = sanitize_chat_sse_stream("req-buffered", "strict", &body, &parity_engine())
        .expect("buffered Chat policy should succeed");
    let (buffered, report) = rehydrate_chat_sse_stream(sanitized, buffered_map);
    let live = live_restore(&body, live_map);

    assert_eq!(live, buffered);
    assert_eq!(report.restored, 3);
    assert_eq!(report.unrestored, 1);
    let content = choice_field(&live, 0, "content");
    assert_eq!(
        content,
        format!(
            "allow start acme\"corpcross {}********1234 [REDACTED] REPLACEDredact-me",
            &token_d[..split]
        )
    );
    assert_eq!(
        choice_field(&live, 0, "reasoning_content"),
        "reason globex\"corp done"
    );
    assert_eq!(
        choice_field(&live, 1, "content"),
        format!("choice-one ********1234 {}", &token_d[split..])
    );
    let arguments: serde_json::Value =
        serde_json::from_str(&assembled_arguments(&live)).expect("tool arguments stay JSON");
    assert_eq!(arguments["q"], "initech\"corp");
    assert!(live.contains("__PKV_"), "cross-field fragments stay literal");
    assert!(!live.contains(&token_d));
    assert!(!live.contains("cross\"choice"), "cross-choice split must not restore");
    assert!(live.contains(&token_d[..split]));
}

#[test]
fn same_choice_cross_field_splits_do_not_restore() {
    let split = 12;
    for content_first in [true, false] {
        let (buffered_map, token) = token_map("acme\"corp");
        let (live_map, _) = token_map("acme\"corp");
        let mut body = String::new();
        if content_first {
            body.push_str(&content_event(&token[..split], "\n"));
            body.push_str(&reasoning_event(&token[split..], "\n"));
        } else {
            body.push_str(&reasoning_event(&token[..split], "\n"));
            body.push_str(&content_event(&token[split..], "\n"));
        }
        body.push_str("data: [DONE]\n\n");
        let sanitized = sanitize_chat_sse_stream("req-buffered", "strict", &body, &parity_engine())
            .expect("buffered Chat policy should succeed");
        let (buffered, report) = rehydrate_chat_sse_stream(sanitized, buffered_map);
        let live = live_restore(&body, live_map);
        assert_eq!(live, buffered);
        assert_eq!(report.restored, 0, "cross-field halves must not restore");
        assert_eq!(report.unrestored, 1);
        assert!(live.contains("__PKV_"), "the literal half must stay visible");
        assert!(!live.contains("acme\"corp"));
        for field in ["content", "reasoning_content"] {
            assert!(!choice_field(&live, 0, field).contains("acme\"corp"));
        }
    }
}

#[test]
fn reasoning_aliases_are_policy_leaves_without_cross_event_carry() {
    let (buffered_map, token) = token_map("acme\"corp");
    let (live_map, _) = token_map("acme\"corp");
    let split = 12;
    let mut body = String::new();
    for (field, value) in [
        ("reasoning", "redact-me"),
        ("reasoning", &token[..split]),
        ("reasoning", &token[split..]),
        ("thinking", "mask-me-1234"),
    ] {
        body.push_str(&format!(
            "data: {}\n\n",
            serde_json::json!({
                "choices": [{"index": 0, "delta": {field: value}, "finish_reason": null}]
            })
        ));
    }
    body.push_str("data: [DONE]\n\n");
    let sanitized = sanitize_chat_sse_stream("req-buffered", "strict", &body, &parity_engine())
        .expect("buffered Chat policy should succeed");
    let (buffered, report) = rehydrate_chat_sse_stream(sanitized, buffered_map);
    let live = live_restore(&body, live_map);
    assert_eq!(live, buffered);
    assert!(live.contains("[REDACTED]"));
    assert!(live.contains("********1234"));
    assert!(!live.contains("acme\\\"corp"));
    assert!(live.contains("__PKV_"), "alias fragments have no carry");
    assert_eq!(report.restored, 0);
    assert_eq!(report.unrestored, 1);
}
