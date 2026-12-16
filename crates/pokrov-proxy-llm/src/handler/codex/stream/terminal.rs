//! Native Codex SSE terminal transitions.
//!
//! Local failures become one bounded `response.failed` event and end the
//! stream. Genuine provider terminals keep their native event and bounded
//! diagnostics; the driver never synthesizes a successful terminal.

use bytes::Bytes;
use pokrov_core::{rehydrate::RehydrateReport, types::PolicyAction};
use serde_json::{json, Map, Value};

use crate::handler::streaming::passthrough::StreamEnd;

use super::super::{CodexAudit, NativeOutputFailureCause};
use super::{NativeFrame, NativeStreamFailureKind, NativeStreamObservations};

/// Fixed bounded code and message for a late output-policy block.
pub(crate) const POLICY_BLOCKED_CODE: &str = "policy_blocked";
pub(crate) const POLICY_BLOCKED_MESSAGE: &str = "Stream output blocked by policy.";

/// Fixed bounded code and message for stream processing failures.
pub(crate) const UPSTREAM_ERROR_CODE: &str = "upstream_error";
pub(crate) const UPSTREAM_ERROR_MESSAGE: &str = "upstream stream failed";

/// Bounded terminal transition for one native SSE response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NativeTerminal {
    Completed,
    Incomplete,
    ProviderFailed,
    PolicyBlocked,
    InvalidFrame,
    InputLimit,
    EvaluationError,
    TransportError,
    ClientDropped,
}

impl NativeTerminal {
    pub(crate) fn from_failure_kind(kind: NativeStreamFailureKind) -> Self {
        match kind {
            NativeStreamFailureKind::PolicyBlocked => Self::PolicyBlocked,
            NativeStreamFailureKind::ProviderFailed => Self::ProviderFailed,
            NativeStreamFailureKind::InvalidFrame => Self::InvalidFrame,
            NativeStreamFailureKind::InputLimit => Self::InputLimit,
            NativeStreamFailureKind::EvaluationFailed => Self::EvaluationError,
            NativeStreamFailureKind::TransportFailed => Self::TransportError,
        }
    }

    pub(crate) fn stream_end(self) -> StreamEnd {
        match self {
            Self::Completed => StreamEnd::Complete,
            Self::Incomplete => StreamEnd::ProviderIncomplete,
            Self::ProviderFailed => StreamEnd::ProviderFailed,
            Self::PolicyBlocked => StreamEnd::PolicyBlocked,
            Self::InvalidFrame => StreamEnd::InvalidFrame,
            Self::InputLimit => StreamEnd::InputLimit,
            Self::EvaluationError => StreamEnd::EvaluationError,
            Self::TransportError => StreamEnd::TransportError,
            Self::ClientDropped => StreamEnd::ClientDropped,
        }
    }

    /// Returns the fixed local-failure frame for this transition.
    ///
    /// Only local failures synthesize an event. Genuine provider terminals
    /// pass their original frame through the output processor.
    pub(crate) fn local_failure_frame(self, identity: &TerminalIdentity) -> Option<Bytes> {
        let (code, message) = match self {
            Self::PolicyBlocked => (POLICY_BLOCKED_CODE, POLICY_BLOCKED_MESSAGE),
            Self::ProviderFailed
            | Self::InvalidFrame
            | Self::InputLimit
            | Self::EvaluationError
            | Self::TransportError => (UPSTREAM_ERROR_CODE, UPSTREAM_ERROR_MESSAGE),
            Self::Completed | Self::Incomplete | Self::ClientDropped => {
                return None;
            }
        };
        let mut response = Map::new();
        response.insert("object".to_string(), Value::String("response".to_string()));
        response.insert("status".to_string(), Value::String("failed".to_string()));
        response.insert(
            "error".to_string(),
            json!({"code": code, "message": message}),
        );
        response.insert("output".to_string(), Value::Array(Vec::new()));
        if let Some(id) = identity.response_id.as_ref() {
            response.insert("id".to_string(), Value::String(id.clone()));
        }
        let mut event = Map::new();
        event.insert("type".to_string(), Value::String("response.failed".to_string()));
        if let Some(sequence) = identity.next_sequence() {
            event.insert("sequence_number".to_string(), json!(sequence));
        }
        event.insert("response".to_string(), Value::Object(response));
        let data = serde_json::to_string(&Value::Object(event))
            .expect("fixed failure event serializes");
        Some(Bytes::from(format!("event: response.failed\ndata: {data}\n\n")))
    }
}

/// Identity and sequence already established by released native events.
#[derive(Default)]
pub(crate) struct TerminalIdentity {
    response_id: Option<String>,
    sequence_number: Option<u64>,
}

impl TerminalIdentity {
    /// Records identity and sequence from one frame released to downstream.
    pub(crate) fn observe(&mut self, frame: &NativeFrame) {
        let id = frame
            .value()
            .get("response")
            .and_then(|response| response.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty());
        if let Some(id) = id {
            if self.response_id.is_none() {
                self.response_id = Some(id.to_string());
            }
        }
        if let Some(sequence) = frame.sequence_number() {
            self.sequence_number = Some(sequence);
        }
    }

    fn next_sequence(&self) -> Option<u64> {
        self.sequence_number.and_then(|sequence| sequence.checked_add(1))
    }
}

/// Source state whose cumulative observations were already merged.
#[derive(Clone, Copy, Default)]
struct SourceSnapshot {
    hits: u32,
    restored: u32,
    unrestored: u32,
}

/// Request-total policy and restoration accounting.
pub(crate) struct ObservationTracker {
    action: PolicyAction,
    hits: u32,
    restoration: RehydrateReport,
    sent_hits: u32,
    text: SourceSnapshot,
    arguments: SourceSnapshot,
}

impl ObservationTracker {
    pub(crate) fn new() -> Self {
        Self {
            action: PolicyAction::Allow,
            hits: 0,
            restoration: RehydrateReport::default(),
            sent_hits: 0,
            text: SourceSnapshot::default(),
            arguments: SourceSnapshot::default(),
        }
    }

    pub(crate) fn add_event(
        &mut self,
        action: PolicyAction,
        hits: u32,
        restoration: RehydrateReport,
    ) {
        self.merge_action(action);
        self.hits = self.hits.saturating_add(hits);
        self.restoration.restored =
            self.restoration.restored.saturating_add(restoration.restored);
        self.restoration.unrestored =
            self.restoration.unrestored.saturating_add(restoration.unrestored);
    }

    pub(crate) fn sync_text(&mut self, observations: NativeStreamObservations) {
        let delta = Self::advance(&mut self.text, observations);
        self.merge_action(observations.final_action);
        self.apply_delta(delta);
    }

    pub(crate) fn sync_arguments(&mut self, observations: NativeStreamObservations) {
        let delta = Self::advance(&mut self.arguments, observations);
        self.merge_action(observations.final_action);
        self.apply_delta(delta);
    }

    pub(crate) fn report(&mut self, audit: &mut CodexAudit) {
        let delta = self.hits.saturating_sub(self.sent_hits);
        audit.observe_policy(self.action, delta);
        audit.observe_restoration(self.restoration);
        self.sent_hits = self.hits;
    }

    fn merge_action(&mut self, action: PolicyAction) {
        if action.strictness_rank() > self.action.strictness_rank() {
            self.action = action;
        }
    }

    fn advance(
        snapshot: &mut SourceSnapshot,
        observations: NativeStreamObservations,
    ) -> (u32, RehydrateReport) {
        let hits = observations.rule_hits_total.saturating_sub(snapshot.hits);
        let restored = observations
            .restoration
            .restored
            .saturating_sub(snapshot.restored);
        let unrestored = observations
            .restoration
            .unrestored
            .saturating_sub(snapshot.unrestored);
        snapshot.hits = observations.rule_hits_total;
        snapshot.restored = observations.restoration.restored;
        snapshot.unrestored = observations.restoration.unrestored;
        (hits, RehydrateReport { restored, unrestored })
    }

    fn apply_delta(&mut self, (hits, report): (u32, RehydrateReport)) {
        self.hits = self.hits.saturating_add(hits);
        self.restoration.restored =
            self.restoration.restored.saturating_add(report.restored);
        self.restoration.unrestored =
            self.restoration.unrestored.saturating_add(report.unrestored);
    }
}

/// Maps one native output failure to its bounded terminal transition.
pub(crate) fn output_failure_terminal(cause: NativeOutputFailureCause) -> NativeTerminal {
    match cause {
        NativeOutputFailureCause::PolicyBlocked
        | NativeOutputFailureCause::PolicyStructuralConflict => NativeTerminal::PolicyBlocked,
        NativeOutputFailureCause::RestorationBudgetExceeded => NativeTerminal::InputLimit,
        NativeOutputFailureCause::OutputBudgetExceeded
        | NativeOutputFailureCause::EvaluationFailed => NativeTerminal::EvaluationError,
        NativeOutputFailureCause::CredentialStructuralConflict => NativeTerminal::ProviderFailed,
        NativeOutputFailureCause::MalformedContent => NativeTerminal::InvalidFrame,
    }
}

/// Reinserts the single approved argument representation into a processed
/// terminal response after its function-call slots were removed.
pub(crate) fn reinsert_approved_arguments(
    value: &mut Value,
    approved: &[(usize, String)],
) -> Result<(), ()> {
    if approved.is_empty() {
        return Ok(());
    }
    let items = value
        .get_mut("response")
        .and_then(|response| response.get_mut("output"))
        .and_then(Value::as_array_mut)
        .ok_or(())?;
    for (index, arguments) in approved {
        let item = items.get_mut(*index).and_then(Value::as_object_mut).ok_or(())?;
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            return Err(());
        }
        item.insert("arguments".to_string(), Value::String(arguments.clone()));
    }
    Ok(())
}

/// Reinserts one approved custom tool input into a processed terminal response
/// after its item slots were removed.
pub(crate) fn reinsert_approved_custom_inputs(
    value: &mut Value,
    approved: &[(usize, String)],
) -> Result<(), ()> {
    if approved.is_empty() {
        return Ok(());
    }
    let items = value
        .get_mut("response")
        .and_then(|response| response.get_mut("output"))
        .and_then(Value::as_array_mut)
        .ok_or(())?;
    for (index, input) in approved {
        let item = items.get_mut(*index).and_then(Value::as_object_mut).ok_or(())?;
        if item.get("type").and_then(Value::as_str) != Some("custom_tool_call") {
            return Err(());
        }
        item.insert("input".to_string(), Value::String(input.clone()));
    }
    Ok(())
}

