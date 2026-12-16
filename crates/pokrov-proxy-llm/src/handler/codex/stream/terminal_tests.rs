//! Unit tests for native terminal transitions and bounded failure frames.

use bytes::Bytes;
use serde_json::{json, Value};

use crate::{
    handler::streaming::passthrough::StreamEnd,
    stream::{SourceFrame, SourceFrameKind},
};

use super::super::provider_error::{
    reinsert_provider_diagnostics, withdraw_provider_diagnostics, SAFE_FAILED_MESSAGE,
};
use super::driver_tests::{created, event_frame};
use super::terminal::{
    NativeTerminal, TerminalIdentity, POLICY_BLOCKED_CODE, POLICY_BLOCKED_MESSAGE,
    UPSTREAM_ERROR_CODE, UPSTREAM_ERROR_MESSAGE,
};
use super::NativeFrame;

fn source_frame(bytes: Bytes) -> SourceFrame {
    SourceFrame {
        bytes,
        start: 0,
        kind: SourceFrameKind::Complete,
        continuation: Bytes::new(),
    }
}

fn failure_event(frame: Bytes) -> Value {
    let text = String::from_utf8(frame.to_vec()).expect("failure frame is utf-8");
    let data = text
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .expect("failure frame has data");
    let value: Value = serde_json::from_str(data).expect("failure frame is JSON");
    assert_eq!(value["type"], "response.failed");
    value
}

#[test]
fn codex_stream_terminal_stream_end_mapping() {
    let cases = [
        (NativeTerminal::Completed, StreamEnd::Complete),
        (NativeTerminal::Incomplete, StreamEnd::ProviderIncomplete),
        (NativeTerminal::ProviderFailed, StreamEnd::ProviderFailed),
        (NativeTerminal::PolicyBlocked, StreamEnd::PolicyBlocked),
        (NativeTerminal::InvalidFrame, StreamEnd::InvalidFrame),
        (NativeTerminal::InputLimit, StreamEnd::InputLimit),
        (NativeTerminal::EvaluationError, StreamEnd::EvaluationError),
        (NativeTerminal::TransportError, StreamEnd::TransportError),
        (NativeTerminal::ClientDropped, StreamEnd::ClientDropped),
    ];
    for (terminal, expected) in cases {
        assert_eq!(terminal.stream_end(), expected);
    }
}

#[test]
fn codex_stream_terminal_local_failure_frames() {
    for terminal in [
        NativeTerminal::PolicyBlocked,
        NativeTerminal::ProviderFailed,
        NativeTerminal::InvalidFrame,
        NativeTerminal::InputLimit,
        NativeTerminal::EvaluationError,
        NativeTerminal::TransportError,
    ] {
        let frame = terminal
            .local_failure_frame(&TerminalIdentity::default())
            .expect("local failure has one synthesized frame");
        assert!(!frame.windows(8).any(|window| window == b"sentinel"));
        let event = failure_event(frame);
        assert_eq!(event["type"], "response.failed");
        assert_eq!(event["response"]["status"], "failed");
        assert_eq!(event["response"]["output"], json!([]));
        assert!(event["response"].get("id").is_none());
        assert!(event.get("sequence_number").is_none());
        let (code, message) = if terminal == NativeTerminal::PolicyBlocked {
            (POLICY_BLOCKED_CODE, POLICY_BLOCKED_MESSAGE)
        } else {
            (UPSTREAM_ERROR_CODE, UPSTREAM_ERROR_MESSAGE)
        };
        assert_eq!(event["response"]["error"]["code"], code);
        assert_eq!(event["response"]["error"]["message"], message);
    }
    for terminal in [
        NativeTerminal::Completed,
        NativeTerminal::Incomplete,
        NativeTerminal::ClientDropped,
    ] {
        assert!(terminal
            .local_failure_frame(&TerminalIdentity::default())
            .is_none());
    }
}

#[test]
fn codex_stream_terminal_identity() {
    let first = NativeFrame::parse(source_frame(created(3)))
        .expect("created frame parses")
        .expect("created frame is a data frame");
    let mut identity = TerminalIdentity::default();
    identity.observe(&first);
    let later = NativeFrame::parse(source_frame(event_frame(
        "response.output_text.delta",
        json!({"sequence_number": 5, "item_id": "msg_1", "output_index": 0,
               "content_index": 0, "delta": "safe"}),
    )))
    .expect("delta frame parses")
    .expect("delta frame is a data frame");
    identity.observe(&later);
    let event = failure_event(
        NativeTerminal::InvalidFrame
            .local_failure_frame(&identity)
            .expect("identity frame"),
    );
    assert_eq!(event["response"]["id"], "resp_stream_1");
    assert_eq!(event["sequence_number"], 6);
    assert_eq!(event["response"]["error"]["message"], UPSTREAM_ERROR_MESSAGE);
}

#[test]
fn codex_stream_terminal_failed_diagnostics() {
    let mut value = json!({
        "type": "response.failed",
        "response": {
            "id": "resp_stream_1",
            "status": "failed",
            "error": {
                "code": "server_error",
                "message": "sentinel-message",
                "detail": "sentinel-detail",
                "error_description": "sentinel-description",
                "param": ["sentinel-param"]
            }
        },
        "error": {"code": 42, "message": "sentinel-top", "extra": "sentinel-extra"}
    });
    let diagnostics = withdraw_provider_diagnostics(&mut value);
    assert!(!value.to_string().contains("sentinel"), "diagnostics remained before restoration");
    reinsert_provider_diagnostics(&mut value, diagnostics);
    let encoded = value.to_string();
    assert!(!encoded.contains("sentinel"), "provider diagnostics leaked: {encoded}");
    assert_eq!(
        value["response"]["error"],
        json!({"code": "server_error", "message": SAFE_FAILED_MESSAGE})
    );
    assert_eq!(
        value["error"],
        json!({"code": "upstream_error", "message": SAFE_FAILED_MESSAGE})
    );

    let mut primitive = json!({"type": "response.failed", "error": ["sentinel-array"]});
    let diagnostics = withdraw_provider_diagnostics(&mut primitive);
    reinsert_provider_diagnostics(&mut primitive, diagnostics);
    assert_eq!(primitive["error"], json!(SAFE_FAILED_MESSAGE));
    let mut null_error = json!({"type": "response.failed", "error": null});
    let diagnostics = withdraw_provider_diagnostics(&mut null_error);
    reinsert_provider_diagnostics(&mut null_error, diagnostics);
    assert_eq!(null_error["error"], Value::Null);

    let mut incomplete = json!({
        "type": "response.incomplete",
        "response": {
            "status": "incomplete",
            "error": {"code": "server_error", "message": "sentinel-message"},
            "incomplete_details": {
                "reason": "max_output_tokens",
                "extra": "sentinel-extra"
            }
        }
    });
    let diagnostics = withdraw_provider_diagnostics(&mut incomplete);
    reinsert_provider_diagnostics(&mut incomplete, diagnostics);
    assert_eq!(
        incomplete["response"]["error"],
        json!({"code": "server_error", "message": SAFE_FAILED_MESSAGE})
    );
    assert_eq!(
        incomplete["response"]["incomplete_details"],
        json!({"reason": "max_output_tokens"})
    );
    let mut unknown = json!({
        "type": "response.incomplete",
        "response": {"incomplete_details": {"reason": "provider-sentinel-reason"}}
    });
    let diagnostics = withdraw_provider_diagnostics(&mut unknown);
    reinsert_provider_diagnostics(&mut unknown, diagnostics);
    assert_eq!(unknown["response"]["incomplete_details"], json!({}));
    assert!(!unknown.to_string().contains("provider-sentinel-reason"));
}
