//! Pull-driven native Codex SSE driver.
//!
//! One response at a time under downstream demand: release already-approved
//! events first, then read and process the next source frame. Text, reasoning
//! and function-call state stay request-owned and bounded. A local failure
//! becomes one fixed `response.failed` event and ends the stream; a genuine
//! provider terminal is forwarded after its content was approved.

use std::collections::VecDeque;

use bytes::Bytes;
use futures_util::StreamExt;
use pokrov_core::rehydrate::RehydrateReport;
use serde_json::Value;

use crate::{
    stream::{FrameReadError, FrameReader, SourceFrame},
    types::SseBodyStream,
};

use super::super::{
    ApprovedNativeValue, CodexAudit, NativeOutputFailure, NativeOutputPolicy,
};
use super::terminal::{
    output_failure_terminal, reinsert_approved_arguments, reinsert_approved_custom_inputs,
    NativeTerminal, ObservationTracker, TerminalIdentity,
};
use super::remainder::{put_held_fields, take_held_fields, FieldSegment, HeldField};
use super::text::collect_item_texts;
use super::{
    staging_output_cap, NativeArguments, NativeFrame, NativeStreamFailure,
    NativeStreamObservations, NativeTextState, PendingEvents, TextKind,
};

mod support;
mod terminal;
use support::{
    is_text_event, item_identity, ApproveError, FailureSource, TerminalError,
};
use terminal::{item_family, item_identity_ref};

struct DriverState {
    reader: Option<FrameReader>,
    audit: CodexAudit,
    eval: Option<EvalState>,
    output: VecDeque<Bytes>,
    identity: TerminalIdentity,
    max_buffer_bytes: usize,
    active: bool,
}

struct EvalState {
    pending: PendingEvents,
    text: NativeTextState,
    arguments: NativeArguments,
    policy: Option<NativeOutputPolicy>,
    observations: ObservationTracker,
    terminal: Option<EvalTerminal>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ItemFamily {
    Text,
    FunctionCall,
    CustomToolCall,
    Other,
}

enum EvalTerminal {
    Local(NativeTerminal),
    Provider(NativeTerminal),
}

#[derive(Default)]
struct TerminalApprovals {
    arguments: Vec<(usize, String)>,
    custom_inputs: Vec<(usize, String)>,
    texts: Vec<HeldField>,
}

impl Drop for DriverState {
    fn drop(&mut self) {
        if self.active {
            self.audit.finish(NativeTerminal::ClientDropped.stream_end());
        }
    }
}

/// Drives one native Codex SSE response under downstream demand.
pub(crate) fn native_responses_stream(
    reader: FrameReader,
    policy: NativeOutputPolicy,
    audit: CodexAudit,
    max_buffer_bytes: usize,
) -> SseBodyStream {
    let state = DriverState {
        reader: Some(reader),
        audit,
        eval: Some(EvalState {
            pending: PendingEvents::new(max_buffer_bytes),
            text: NativeTextState::new(max_buffer_bytes),
            arguments: NativeArguments::new(max_buffer_bytes),
            policy: Some(policy),
            observations: ObservationTracker::new(),
            terminal: None,
        }),
        output: VecDeque::new(),
        identity: TerminalIdentity::default(),
        max_buffer_bytes,
        active: true,
    };
    futures_util::stream::unfold(state, |mut state| async move {
        loop {
            if let Some(bytes) = state.output.pop_front() {
                return Some((Ok(bytes), state));
            }
            if state.reader.is_none() {
                return None;
            }
            let next = {
                let Some(reader) = state.reader.as_mut() else {
                    return None;
                };
                reader.next_frame().await
            };
            match next {
                Ok(Some(source)) => {
                    let Some(mut eval) = state.eval.take() else {
                        return None;
                    };
                    match tokio::task::spawn_blocking(move || {
                        eval.accept_source(source);
                        eval
                    })
                    .await
                    {
                        Ok(next_eval) => {
                            state.eval = Some(next_eval);
                            state.commit_after_eval();
                        }
                        Err(_) => state.fail_worker(),
                    }
                }
                Ok(None) => state.fail_input(NativeStreamFailure::invalid_frame()),
                Err(FrameReadError::InputLimit) => state.fail_input(
                    NativeStreamFailure::input_limit(NativeStreamObservations::default()),
                ),
                Err(FrameReadError::Transport(_)) => state.fail_input(
                    NativeStreamFailure::transport_failed(NativeStreamObservations::default()),
                ),
            }
        }
    })
    .boxed()
}


impl EvalState {
    fn accept_source(&mut self, source: SourceFrame) {
        let admitted = source.bytes.len();
        let frame = match NativeFrame::parse(source) {
            Ok(Some(frame)) => frame,
            Ok(None) => return,
            Err(failure) => {
                self.fail_stream(failure, FailureSource::Driver);
                return;
            }
        };
        let Some(budget) = staging_output_cap(admitted) else {
            self.fail_stream(
                NativeStreamFailure::input_limit(NativeStreamObservations::default()),
                FailureSource::Driver,
            );
            return;
        };
        self.dispatch(frame, budget);
    }

    fn dispatch(&mut self, frame: NativeFrame, budget: usize) {
        let event_type = frame.event_type().to_string();
        if is_text_event(&event_type) {
            self.accept_text(frame);
            return;
        }
        match event_type.as_str() {
            "response.output_item.added" | "response.output_item.done" => {
                let done = event_type == "response.output_item.done";
                let item_type = frame
                    .value()
                    .get("item")
                    .and_then(|item| item.get("type"))
                    .and_then(Value::as_str);
                if done || item_type == Some("function_call") {
                    let Some((item_id, output_index)) = item_identity_ref(&frame) else {
                        self.fail_stream(
                            NativeStreamFailure::invalid_frame(),
                            FailureSource::Driver,
                        );
                        return;
                    };
                    let Some(item) = frame.value().get("item") else {
                        self.fail_stream(
                            NativeStreamFailure::invalid_frame(),
                            FailureSource::Driver,
                        );
                        return;
                    };
                    if let Err(failure) =
                        self.text
                            .bind_item_identity(item_id, output_index, item_family(item))
                    {
                        self.fail_stream(failure, FailureSource::Text);
                        return;
                    }
                }
                match item_type {
                    Some("function_call") => self.accept_arguments(frame),
                    Some("custom_tool_call") => self.accept_custom_item(frame, done),
                    _ => self.accept_item(frame, budget, done),
                }
            }
            "response.function_call_arguments.delta"
            | "response.function_call_arguments.done" => self.accept_arguments(frame),
            "response.content_part.done" | "response.reasoning_summary_part.done" => {
                self.accept_part_done(frame, budget)
            }
            "response.completed" => self.accept_terminal(frame, NativeTerminal::Completed, budget),
            "response.incomplete" => self.accept_terminal(frame, NativeTerminal::Incomplete, budget),
            "response.failed" => {
                self.accept_terminal(frame, NativeTerminal::ProviderFailed, budget)
            }
            "error" => self.accept_error_event(),
            other if other.ends_with(".delta") => {
                self.fail_stream(NativeStreamFailure::invalid_frame(), FailureSource::Driver);
            }
            _ => self.accept_complete(frame, budget, Vec::new()),
        }
    }

    fn accept_part_done(&mut self, frame: NativeFrame, budget: usize) {
        let part_type = frame
            .value()
            .get("part")
            .and_then(|part| part.get("type"))
            .and_then(Value::as_str);
        let Some(kind) = part_type
            .and_then(|part_type| TextKind::part_event_kind(frame.event_type(), part_type))
        else {
            self.accept_complete(frame, budget, Vec::new());
            return;
        };
        let Some(policy) = self.policy.as_ref() else {
            self.fail_stream(NativeStreamFailure::invalid_frame(), FailureSource::Driver);
            return;
        };
        match self.text.accept_part_done(frame, kind, &mut self.pending, policy) {
            Ok(()) => self.commit_approved(),
            Err(failure) => self.fail_stream(failure, FailureSource::Text),
        }
    }

    fn accept_text(&mut self, frame: NativeFrame) {
        let Some(policy) = self.policy.as_ref() else {
            self.fail_stream(NativeStreamFailure::invalid_frame(), FailureSource::Driver);
            return;
        };
        let frame_source_bytes = frame.source_bytes();
        match self.text.accept(frame, frame_source_bytes, &mut self.pending, policy) {
            Ok(()) => self.commit_approved(),
            Err(failure) => self.fail_stream(failure, FailureSource::Text),
        }
    }

    fn accept_arguments(&mut self, frame: NativeFrame) {
        let Some(policy) = self.policy.as_ref() else {
            self.fail_stream(NativeStreamFailure::invalid_frame(), FailureSource::Driver);
            return;
        };
        match self.arguments.accept(frame, &mut self.pending, policy) {
            Ok(()) => self.commit_approved(),
            Err(failure) => self.fail_stream(failure, FailureSource::Arguments),
        }
    }

    fn accept_custom_item(&mut self, frame: NativeFrame, done: bool) {
        let Some(policy) = self.policy.as_ref() else {
            self.fail_stream(NativeStreamFailure::invalid_frame(), FailureSource::Driver);
            return;
        };
        let result = if done {
            self.text.accept_custom_item_done(frame, &mut self.pending, policy)
        } else {
            self.text.accept_custom_item_added(frame, &mut self.pending, policy)
        };
        match result {
            Ok(()) => self.commit_approved(),
            Err(failure) => self.fail_stream(failure, FailureSource::Text),
        }
    }

    fn accept_item(&mut self, frame: NativeFrame, budget: usize, done: bool) {
        let identity = item_identity(&frame);
        let Some((item_id, output_index)) = identity else {
            self.fail_stream(NativeStreamFailure::invalid_frame(), FailureSource::Driver);
            return;
        };
        let mut texts = Vec::new();
        if done {
            let Some(item) = frame.value().get("item") else {
                self.fail_stream(NativeStreamFailure::invalid_frame(), FailureSource::Driver);
                return;
            };
            if let Err(failure) =
                self.text
                    .bind_item_identity(&item_id, output_index, item_family(item))
            {
                self.fail_stream(failure, FailureSource::Text);
                return;
            }
            let Some(policy) = self.policy.as_ref() else {
                self.fail_stream(NativeStreamFailure::invalid_frame(), FailureSource::Driver);
                return;
            };
            let fields = match collect_item_texts(
                item,
                vec![FieldSegment::Key("item")],
                &item_id,
                output_index,
            ) {
                Ok(fields) => fields,
                Err(failure) => {
                    self.fail_stream(failure, FailureSource::Text);
                    return;
                }
            };
            texts = match self
                .text
                .resolve_item_texts(fields, &mut self.pending, policy)
            {
                Ok(texts) => texts,
                Err(failure) => {
                    self.fail_stream(failure, FailureSource::Text);
                    return;
                }
            };
            if let Err(failure) =
                self.text
                    .finish_item(&item_id, output_index, &mut self.pending, policy)
            {
                self.fail_stream(failure, FailureSource::Text);
                return;
            }
        }
        self.accept_complete(frame, budget, texts);
    }

    fn accept_error_event(&mut self) {
        self.sync_states();
        self.finish_local(NativeTerminal::ProviderFailed);
    }

    fn accept_complete(&mut self, frame: NativeFrame, budget: usize, held: Vec<HeldField>) {
        match self.approve_complete(frame, budget, held) {
            Ok(()) => self.commit_approved(),
            Err(ApproveError::Output(failure)) => self.fail_output(failure),
            Err(ApproveError::Stream(failure)) => {
                self.fail_stream(failure, FailureSource::Driver)
            }
        }
    }

    fn approve_complete(
        &mut self,
        mut frame: NativeFrame,
        budget: usize,
        held: Vec<HeldField>,
    ) -> Result<(), ApproveError> {
        let policy = self
            .policy
            .as_ref()
            .ok_or_else(|| ApproveError::Stream(NativeStreamFailure::invalid_frame()))?;
        let mut value = std::mem::replace(frame.value_mut(), Value::Null);
        if !held.is_empty() {
            take_held_fields(&mut value, &held)
                .map_err(|_| ApproveError::Stream(NativeStreamFailure::invalid_frame()))?;
        }
        let approved = policy
            .process_value(value, Some(budget))
            .map_err(ApproveError::Output)?;
        let ApprovedNativeValue { mut value, final_action, rule_hits_total, restoration } = approved;
        if !held.is_empty() {
            put_held_fields(&mut value, &held)
                .map_err(|_| ApproveError::Stream(NativeStreamFailure::invalid_frame()))?;
        }
        frame.set_value(value).map_err(ApproveError::Stream)?;
        let slot = self.pending.push(frame).map_err(ApproveError::Stream)?;
        self.pending.approve(slot).map_err(ApproveError::Stream)?;
        self.observations
            .add_event(final_action, rule_hits_total, restoration);
        Ok(())
    }

    fn accept_terminal(
        &mut self,
        mut frame: NativeFrame,
        terminal: NativeTerminal,
        budget: usize,
    ) {
        let approvals = match self.prepare_terminal(&mut frame, terminal) {
            Ok(approvals) => approvals,
            Err(TerminalError::Text(failure)) => {
                self.fail_stream(failure, FailureSource::Text);
                return;
            }
            Err(TerminalError::Arguments(failure)) => {
                self.fail_stream(failure, FailureSource::Arguments);
                return;
            }
            Err(TerminalError::Shape(failure)) => {
                self.fail_stream(failure, FailureSource::Driver);
                return;
            }
        };
        let mut value = std::mem::replace(frame.value_mut(), Value::Null);
        if take_held_fields(&mut value, &approvals.texts).is_err() {
            self.fail_stream(NativeStreamFailure::invalid_frame(), FailureSource::Driver);
            return;
        }
        let (mut value, final_action, hits, restoration) = {
            let Some(policy) = self.policy.as_ref() else {
                self.fail_stream(NativeStreamFailure::invalid_frame(), FailureSource::Driver);
                return;
            };
            match policy.process_value(value, Some(budget)) {
                Ok(ApprovedNativeValue {
                    value,
                    final_action,
                    rule_hits_total,
                    restoration,
                }) => (value, final_action, rule_hits_total, restoration),
                Err(failure) => {
                    self.fail_output(failure);
                    return;
                }
            }
        };
        if put_held_fields(&mut value, &approvals.texts).is_err()
            || reinsert_approved_arguments(&mut value, &approvals.arguments).is_err()
            || reinsert_approved_custom_inputs(&mut value, &approvals.custom_inputs).is_err()
        {
            self.fail_stream(NativeStreamFailure::invalid_frame(), FailureSource::Driver);
            return;
        }
        if let Err(failure) = frame.set_value(value) {
            self.fail_stream(failure, FailureSource::Driver);
            return;
        }
        let slot = match self.pending.push(frame) {
            Ok(slot) => slot,
            Err(failure) => {
                self.fail_stream(failure, FailureSource::Driver);
                return;
            }
        };
        if let Err(failure) = self.pending.approve(slot) {
            self.fail_stream(failure, FailureSource::Driver);
            return;
        }
        self.observations.add_event(final_action, hits, restoration);
        self.sync_states();
        self.terminal = Some(EvalTerminal::Provider(terminal));
    }

    fn commit_approved(&mut self) {
        self.sync_states();
    }

    fn sync_states(&mut self) {
        self.observations.sync_text(self.text.observations());
        self.observations.sync_arguments(self.arguments.observations());
    }

    fn fail_stream(&mut self, failure: NativeStreamFailure, source: FailureSource) {
        self.sync_states();
        let observations = failure.observations();
        if matches!(source, FailureSource::Text) {
            let current = self.text.observations();
            self.observations.add_event(
                observations.final_action,
                observations.rule_hits_total.saturating_sub(current.rule_hits_total),
                RehydrateReport {
                    restored: observations
                        .restoration
                        .restored
                        .saturating_sub(current.restoration.restored),
                    unrestored: observations
                        .restoration
                        .unrestored
                        .saturating_sub(current.restoration.unrestored),
                },
            );
        } else if matches!(source, FailureSource::Arguments) {
            let current = self.arguments.observations();
            self.observations.add_event(
                observations.final_action,
                observations.rule_hits_total.saturating_sub(current.rule_hits_total),
                RehydrateReport {
                    restored: observations
                        .restoration
                        .restored
                        .saturating_sub(current.restoration.restored),
                    unrestored: observations
                        .restoration
                        .unrestored
                        .saturating_sub(current.restoration.unrestored),
                },
            );
        }
        let terminal = NativeTerminal::from_failure_kind(failure.kind());
        self.finish_local(terminal);
    }

    fn fail_output(&mut self, failure: NativeOutputFailure) {
        self.sync_states();
        self.observations
            .add_event(failure.final_action, failure.rule_hits_total, failure.restoration);
        self.finish_local(output_failure_terminal(failure.cause));
    }

    fn finish_local(&mut self, terminal: NativeTerminal) {
        self.terminal = Some(EvalTerminal::Local(terminal));
        self.discard_unapproved();
    }

    fn discard_unapproved(&mut self) {
        self.policy = None;
        self.pending = PendingEvents::new(0);
        self.text = NativeTextState::new(0);
        self.arguments = NativeArguments::new(0);
    }
}

