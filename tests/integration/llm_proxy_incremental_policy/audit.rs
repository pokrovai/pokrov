//! Shared terminal-audit contract for incremental Chat failure tests.

use serde_json::Value;

use super::support::{
    audit_events, split_frames, AUDIT_PAYLOAD_SENTINEL, PROVIDER_KEY,
};

pub struct TerminalAuditExpectation {
    pub outcome: &'static str,
    pub upstream_status: &'static str,
    pub rule_hits_total: u64,
    pub tokenized_spans_total: u64,
    pub rehydrated_tokens_total: u64,
    pub unrestored_tokens_total: u64,
}

pub fn expected(
    outcome: &'static str,
    rule_hits_total: u64,
    tokenized_spans_total: u64,
    rehydrated_tokens_total: u64,
    unrestored_tokens_total: u64,
) -> TerminalAuditExpectation {
    TerminalAuditExpectation {
        outcome,
        upstream_status: "Some(200)",
        rule_hits_total,
        tokenized_spans_total,
        rehydrated_tokens_total,
        unrestored_tokens_total,
    }
}

pub fn assert_terminal_audit(
    logs: &str,
    request_id: &str,
    expected: TerminalAuditExpectation,
    sentinels: &[&str],
) -> Value {
    assert!(!logs.contains(AUDIT_PAYLOAD_SENTINEL), "audit/logs leaked payload text");
    assert!(!logs.contains(PROVIDER_KEY), "audit/logs leaked the provider credential");
    for sentinel in sentinels {
        assert!(!logs.contains(sentinel), "audit/logs leaked provider sentinel {sentinel}");
    }
    let audits = audit_events(logs, request_id);
    assert_eq!(audits.len(), 1, "one terminal audit expected for {request_id}: {logs}");
    let audit = audits.into_iter().next().expect("audit record");
    let fields = &audit["fields"];
    assert_eq!(fields["terminal_outcome"].as_str(), Some(expected.outcome));
    assert_eq!(fields["upstream_status"].as_str(), Some(expected.upstream_status));
    assert_eq!(fields["rule_hits_total"].as_u64(), Some(expected.rule_hits_total));
    assert_eq!(
        fields["tokenized_spans_total"].as_u64(),
        Some(expected.tokenized_spans_total)
    );
    assert_eq!(
        fields["rehydrated_tokens_total"].as_u64(),
        Some(expected.rehydrated_tokens_total)
    );
    assert_eq!(
        fields["unrestored_tokens_total"].as_u64(),
        Some(expected.unrestored_tokens_total)
    );
    audit
}

pub fn assert_single_done(body: &str) {
    assert_eq!(body.matches("[DONE]").count(), 1, "exactly one done marker: {body:?}");
    let (frames, tail) = split_frames(body);
    assert!(tail.is_empty(), "done body has an unconsumed tail: {tail:?}");
    assert_eq!(frames.last().copied(), Some("data: [DONE]\n\n"));
}

pub fn assert_no_done(body: &str) {
    assert_eq!(body.matches("[DONE]").count(), 0, "abort body has no done marker: {body:?}");
}
