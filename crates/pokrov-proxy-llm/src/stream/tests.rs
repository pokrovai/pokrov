use std::collections::BTreeMap;

use pokrov_core::{
    types::{
        CategoryActions, EvaluateRequest, EvaluationMode, EvaluatorConfig, PathClass,
        PolicyAction, PolicyProfile,
    },
    SanitizationEngine,
};

use pokrov_core::rehydrate::MAX_EVENT_BUFFER_BYTES;

use super::{
    convert_chat_sse_to_responses_sse, convert_single_chat_sse_event, sanitize_sse_stream,
    ResponsesChunkConverter,
};

fn engine() -> SanitizationEngine {
    let strict = PolicyProfile {
        profile_id: "strict".to_string(),
        mode_default: EvaluationMode::Enforce,
        category_actions: CategoryActions {
            secrets: PolicyAction::Redact,
            pii: PolicyAction::Redact,
            corporate_markers: PolicyAction::Redact,
            custom: PolicyAction::Redact,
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
        profiles: BTreeMap::from([("strict".to_string(), strict)]),
    })
    .expect("engine should build")
}

#[test]
fn preserves_done_frame_and_sanitizes_json_events() {
    let stream = "data: {\"delta\":\"token sk-test-12345678\"}\n\ndata: [DONE]\n\n";
    let result = sanitize_sse_stream("req-1", "strict", stream, &engine())
        .expect("stream should sanitize");

    assert!(result.body.contains("[DONE]"));
    assert!(result.body.contains("[REDACTED]") || result.body.contains('*'));
}

#[test]
fn sanitizer_uses_llm_path_class() {
    let eval = engine()
        .evaluate(EvaluateRequest {
            request_id: "req-2".to_string(),
            profile_id: "strict".to_string(),
            mode: EvaluationMode::Enforce,
            payload: serde_json::json!({"text": "hello"}),
            path_class: PathClass::Llm,
            effective_language: "en".to_string(),
            entity_scope_filters: Vec::new(),
            recognizer_family_filters: Vec::new(),
            allowlist_additions: Vec::new(),
        })
        .expect("evaluation should succeed");

    assert_eq!(eval.audit.path_class, PathClass::Llm);
}

#[test]
fn converts_chat_sse_events_into_responses_delta_events() {
    let stream =
        "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\ndata: [DONE]\n\n";
    let converted = convert_chat_sse_to_responses_sse("req-1", stream)
        .expect("stream conversion should succeed");

    assert!(converted.contains("\"type\":\"response.output_text.delta\""));
    assert!(converted.contains("\"delta\":\"hello\""));
    assert!(converted.contains("\"request_id\":\"req-1\""));
    assert!(converted.contains("data: [DONE]"));
}

#[test]
fn preserves_non_json_sse_chunks_during_conversion() {
    let stream = "data: {malformed-json}\n\ndata: [DONE]\n\n";
    let converted = convert_chat_sse_to_responses_sse("req-2", stream)
        .expect("stream conversion should preserve malformed chunks");
    assert!(converted.contains("data: {malformed-json}"));
    assert!(converted.contains("data: [DONE]"));
}

#[test]
fn converts_responses_stream_chunk_by_chunk_across_boundaries() {
    let mut converter = ResponsesChunkConverter::new("req-3");
    let first = converter.feed(br#"data: {"choices":[{"delta":{"content":"he"}}]"#);
    assert!(first.is_empty());

    let second = converter.feed(b"}\n\ndata: [DONE]\n\n");

    let converted = String::from_utf8(second).expect("converted chunk should be utf-8");
    assert!(converted.contains("\"type\":\"response.output_text.delta\""));
    assert!(converted.contains("\"delta\":\"he\""));
    assert!(converted.contains("\"request_id\":\"req-3\""));
    assert!(converted.contains("data: [DONE]"));
    assert!(converter.finish().is_empty());
}

#[test]
fn converter_passthrough_keeps_split_boundary() {
    // An oversized event whose terminator is split across the flush must
    // not swallow the following event into passthrough — the next chat
    // event still converts into responses format.
    // `\r\n\r` alone is already a complete boundary (lone-CR blank
    // line), so only true terminator splits are exercised.
    for (first_eol, rest_eol) in [("\n", "\n"), ("\r\n", "\r\n"), ("\r", "\r")] {
        let mut converter = ResponsesChunkConverter::new("req-split");
        let mut flood = vec![b'x'; MAX_EVENT_BUFFER_BYTES + 1];
        flood.extend_from_slice(first_eol.as_bytes());
        let out = converter.feed(&flood);
        assert!(out.len() < flood.len(), "trailing EOL prefix retained");

        converter.feed(
            format!("{rest_eol}data: {{\"choices\":[{{\"delta\":{{\"content\":\"hi\"}}}}]}}")
                .as_bytes(),
        );
        let out = converter.feed(b"\n\n");
        let text = String::from_utf8(out).expect("converted output should be utf-8");
        assert!(
            text.contains("\"type\":\"response.output_text.delta\""),
            "terminator {first_eol:?}{rest_eol:?}: {text}"
        );
        assert!(converter.finish().is_empty());
    }
}

#[test]
fn converter_emits_event_with_terminator_split_at_any_point() {
    // Same incremental-cursor guarantee as the rehydrator: every split
    // position of the terminator still converts on `feed`, not at EOF.
    for terminator in ["\r\n\r\n", "\r\r", "\n\n"] {
        let event = format!(
            "{delta}{terminator}",
            delta = r#"data: {"choices":[{"delta":{"content":"hi"}}]}"#
        );
        for split in 0..=terminator.len() {
            let (head, tail) = event.split_at(event.len() - terminator.len() + split);
            let mut converter = ResponsesChunkConverter::new("req-split-ok");
            let mut out = converter.feed(head.as_bytes());
            out.extend(converter.feed(tail.as_bytes()));
            let text = String::from_utf8(out).expect("converted output should be utf-8");
            assert!(
                text.contains("\"type\":\"response.output_text.delta\""),
                "terminator {terminator:?} split at {split}: {text}"
            );
            converter.finish();
        }
    }
}

#[test]
fn converter_flushes_pending_tail_at_stream_end() {
    let mut converter = ResponsesChunkConverter::new("req-4");
    // Upstream dies mid-event: the partial bytes must not be dropped.
    converter.feed(br#"data: {"choices":[{"delta":{"content":"trun"#);

    let tail = converter.finish();
    let text = String::from_utf8(tail).expect("tail should be utf-8");
    assert!(text.contains("trun"), "tail must preserve received bytes: {text}");
}

#[test]
fn converter_maps_provider_error_event_to_responses_failed() {
    let converted = convert_single_chat_sse_event(
        "req-error",
        "data: {\"error\":{\"code\":\"upstream_error\",\"message\":\"limit\"}}",
    );

    assert!(converted.contains("\"type\":\"response.failed\""));
    assert!(!converted.contains("response.output_text.delta"));
    assert!(converted.contains("upstream_error"));
}
