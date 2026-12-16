//! Driver helper enums and frame identity predicates.

use super::super::{NativeFrame, NativeStreamFailure};
use super::super::super::NativeOutputFailure;
use super::super::terminal::NativeTerminal;
use super::{DriverState, EvalTerminal};

impl DriverState {
    pub(super) fn commit_after_eval(&mut self) {
        loop {
            let Some(eval) = self.eval.as_mut() else {
                return;
            };
            eval.sync_states();
            eval.observations.report(&mut self.audit);
            let frames = eval.pending.drain_ready();
            let mut drain_failure = None;
            for frame in frames {
                match frame.encode(self.max_buffer_bytes) {
                    Ok(bytes) => {
                        self.identity.observe(&frame);
                        self.output.push_back(bytes);
                    }
                    Err(failure) => {
                        drain_failure = Some(failure);
                        break;
                    }
                }
            }
            if let Some(failure) = drain_failure {
                eval.fail_stream(failure, FailureSource::Driver);
            }
            match eval.terminal.take() {
                None => return,
                Some(EvalTerminal::Local(terminal)) => {
                    eval.sync_states();
                    eval.observations.report(&mut self.audit);
                    self.audit.finish(terminal.stream_end());
                    self.active = false;
                    eval.discard_unapproved();
                    self.reader = None;
                    if let Some(frame) = terminal.local_failure_frame(&self.identity) {
                        self.output.push_back(frame);
                    }
                    return;
                }
                Some(EvalTerminal::Provider(terminal)) => {
                    if !eval.pending.is_empty() {
                        eval.fail_stream(
                            NativeStreamFailure::invalid_frame(),
                            FailureSource::Driver,
                        );
                        continue;
                    }
                    eval.sync_states();
                    eval.observations.report(&mut self.audit);
                    self.audit.finish(terminal.stream_end());
                    self.active = false;
                    eval.discard_unapproved();
                    self.reader = None;
                    return;
                }
            }
        }
    }

    pub(super) fn fail_input(&mut self, failure: NativeStreamFailure) {
        if let Some(eval) = self.eval.as_mut() {
            eval.fail_stream(failure, FailureSource::Driver);
            self.commit_after_eval();
        }
    }

    pub(super) fn fail_worker(&mut self) {
        self.eval = None;
        self.audit.finish(NativeTerminal::EvaluationError.stream_end());
        self.active = false;
        self.reader = None;
        if let Some(frame) = NativeTerminal::EvaluationError.local_failure_frame(&self.identity) {
            self.output.push_back(frame);
        }
    }
}

/// Which request-owned state produced a bounded stream failure.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FailureSource {
    Text,
    Arguments,
    Driver,
}

/// Approval failure from one complete event or terminal snapshot.
pub(super) enum ApproveError {
    Output(NativeOutputFailure),
    Stream(NativeStreamFailure),
}

/// Terminal reconciliation failure with its owning state.
pub(super) enum TerminalError {
    Text(NativeStreamFailure),
    Arguments(NativeStreamFailure),
    Shape(NativeStreamFailure),
}

pub(super) fn is_text_event(event_type: &str) -> bool {
    matches!(
        event_type,
        "response.output_text.delta"
            | "response.output_text.done"
            | "response.refusal.delta"
            | "response.refusal.done"
            | "response.reasoning_text.delta"
            | "response.reasoning_text.done"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_summary_text.done"
            | "response.custom_tool_call_input.delta"
            | "response.custom_tool_call_input.done"
    )
}

pub(super) fn item_identity(frame: &NativeFrame) -> Option<(String, u64)> {
    let object = frame.value().as_object()?;
    let output_index = object.get("output_index")?.as_u64()?;
    let item_id = object
        .get("item")?
        .get("id")?
        .as_str()
        .filter(|id| !id.trim().is_empty())?
        .to_string();
    Some((item_id, output_index))
}
