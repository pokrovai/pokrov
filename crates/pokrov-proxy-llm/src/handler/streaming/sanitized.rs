//! Pull-driven live sanitization for Chat Completions SSE.
//!
//! One response at a time: read a complete frame, evaluate it on the blocking
//! pool, restore approved bytes through the shared Chat rehydrator, and yield
//! only when the downstream asks. There is no producer task, read-ahead queue,
//! or per-token work. A frame that fails policy is the terminal transition for
//! that response; no later upstream frame is inspected.

use std::sync::Arc;

use bytes::Bytes;
use futures_util::StreamExt;
use pokrov_core::{
    rehydrate::{RehydrationMap, SseStreamRehydrator},
    SanitizationEngine,
};

use crate::{
    redaction::{SecretScrubber, INPUT_LIMIT_FRAME},
    stream::{
        frame_data_lines, inspect_chat_frame, restore_complete_frame, FrameFailure, FrameOutcome,
        FrameReadError, FrameReader, SourceFrameKind,
    },
    types::SseBodyStream,
};

use super::passthrough::{StreamAuditContext, StreamEnd};

/// Exact terminal frame for a policy block. No provider text or success
/// marker is appended; the driver ends immediately after this frame.
const POLICY_BLOCKED_FRAME: &[u8] = b"data: {\"error\":{\"code\":\"policy_blocked\",\
    \"message\":\"Stream output blocked by policy.\"}}\n\n";

/// Fixed non-policy terminal frame. The message is bounded and carries no
/// provider, evaluator, or payload detail.
const UPSTREAM_ERROR_FRAME: &[u8] = b"data: {\"error\":{\"code\":\"upstream_error\",\
    \"message\":\"upstream stream failed\"}}\n\n";

/// Prepends a source frame's delimiter-completion bytes to a fixed terminal
/// frame so a preceding lone-CR delimiter still ends on its optional LF.
fn terminal_with_continuation(continuation: &Bytes, terminal: &'static [u8]) -> Bytes {
    if continuation.is_empty() {
        return Bytes::from_static(terminal);
    }
    let mut output = Vec::with_capacity(continuation.len() + terminal.len());
    output.extend_from_slice(continuation);
    output.extend_from_slice(terminal);
    Bytes::from(output)
}

/// Request-scoped inputs shared by every frame of one live response.
pub(super) struct LiveChatPolicy {
    engine: Arc<SanitizationEngine>,
    request_id: String,
    profile_id: String,
    scrubber: SecretScrubber,
}

impl LiveChatPolicy {
    /// Creates the request-scoped evaluator, identifiers and credential scrubber
    /// used by one live sanitized Chat response.
    pub(super) fn new(
        engine: Arc<SanitizationEngine>,
        request_id: String,
        profile_id: String,
        scrubber: SecretScrubber,
    ) -> Self {
        Self { engine, request_id, profile_id, scrubber }
    }
}

/// Drives one sanitized Chat response under downstream demand.
///
/// Approved frames are observed for policy totals, restored through the same
/// dispatcher as the buffered path, and yielded immediately. A block emits one
/// fixed policy error frame; other failures emit one fixed upstream error
/// frame. Empty token maps skip only restoration: every frame is still
/// evaluated and every terminal transition is still audited.
pub(super) fn sanitized_chat_stream(
    reader: FrameReader,
    policy: LiveChatPolicy,
    map: RehydrationMap,
    audit: StreamAuditContext,
) -> SseBodyStream {
    let policy = Arc::new(policy);
    let rehydrator = if map.is_empty() {
        None
    } else {
        Some(SseStreamRehydrator::new_chat_completions(map))
    };

    struct HeldDone {
        prefix_continuation: Vec<u8>,
        trailing_continuation: Vec<u8>,
        bytes: Bytes,
        awaiting_lf: bool,
    }

    struct State {
        reader: Option<FrameReader>,
        policy: Arc<LiveChatPolicy>,
        rehydrator: Option<SseStreamRehydrator>,
        audit: StreamAuditContext,
        held_done: Option<HeldDone>,
        done: bool,
    }

    futures_util::stream::unfold(
        State { reader: Some(reader), policy, rehydrator, audit, held_done: None, done: false },
        move |mut state| async move {
            loop {
                if state.done {
                    return None;
                }
                let next_frame = match state.reader.as_mut() {
                    Some(reader) => reader.next_frame().await,
                    None => return None,
                };
                match next_frame {
                    Ok(Some(mut frame)) => {
                        let frame_continuation = frame.continuation.clone();
                        if let Some(held) = state.held_done.as_mut() {
                            if held.awaiting_lf {
                                held.trailing_continuation.extend_from_slice(&frame.continuation);
                                held.awaiting_lf = false;
                            }
                            frame.continuation = Bytes::new();
                        }
                        if state.held_done.is_some() {
                            // After a success marker, classify before policy:
                            // control/keepalive-only frames are dropped; any
                            // application payload or invalid UTF-8 fails
                            // closed without evaluation.
                            let control_only = frame_data_lines(&frame.bytes, frame.start == 0)
                                .is_some_and(|lines| !lines.application);
                            if !control_only {
                                state.audit.finish(StreamEnd::InvalidFrame);
                                state.rehydrator = None;
                                state.held_done = None;
                                state.reader = None;
                                state.done = true;
                                return Some((
                                    Ok(terminal_with_continuation(
                                        &frame_continuation,
                                        UPSTREAM_ERROR_FRAME,
                                    )),
                                    state,
                                ));
                            }
                            continue;
                        }
                        let clean_tail = frame.kind == SourceFrameKind::CleanEofTail;
                        let policy = Arc::clone(&state.policy);
                        let inspected = tokio::task::spawn_blocking(move || {
                            inspect_chat_frame(
                                frame,
                                &policy.scrubber,
                                &policy.request_id,
                                &policy.profile_id,
                                &policy.engine,
                            )
                        })
                        .await;
                        let outcome = match inspected {
                            Ok(outcome) => outcome,
                            Err(_) => {
                                state.audit.finish(StreamEnd::EvaluationError);
                                state.rehydrator = None;
                                state.held_done = None;
                                state.reader = None;
                                state.done = true;
                                return Some((
                                    Ok(terminal_with_continuation(
                                        &frame_continuation,
                                        UPSTREAM_ERROR_FRAME,
                                    )),
                                    state,
                                ));
                            }
                        };

                        match outcome {
                            FrameOutcome::Approved(frame) => {
                                state.audit.observe_policy(
                                    frame.totals.final_action,
                                    frame.totals.rule_hits_total,
                                );
                                if frame.success_marker {
                                    let awaiting_lf = frame.bytes.last() == Some(&b'\r');
                                    state.held_done = Some(HeldDone {
                                        prefix_continuation: frame.continuation.to_vec(),
                                        trailing_continuation: Vec::new(),
                                        bytes: frame.bytes,
                                        awaiting_lf,
                                    });
                                    continue;
                                }
                                let mut output = Vec::new();
                                output.extend_from_slice(&frame.continuation);
                                if clean_tail {
                                    let report = if let Some(rehydrator) = state.rehydrator.as_mut()
                                    {
                                        // Earlier carries come first, then the
                                        // approved raw tail stays unterminated.
                                        let mut restored = rehydrator.finish();
                                        restored.extend(rehydrator.feed(&frame.bytes));
                                        restored.extend(rehydrator.drain());
                                        output.extend(restored);
                                        Some(rehydrator.report())
                                    } else {
                                        output.extend_from_slice(&frame.bytes);
                                        None
                                    };
                                    if let Some(report) = report {
                                        state.audit.observe_restoration(report);
                                    }
                                    state.audit.finish(StreamEnd::Complete);
                                    state.reader = None;
                                    state.done = true;
                                    if output.is_empty() {
                                        return None;
                                    }
                                    return Some((Ok(Bytes::from(output)), state));
                                }

                                let report = if let Some(rehydrator) = state.rehydrator.as_mut()
                                {
                                    output.extend(restore_complete_frame(
                                        rehydrator,
                                        &frame.bytes,
                                        frame.barrier,
                                    ));
                                    Some(rehydrator.report())
                                } else {
                                    output.extend_from_slice(&frame.bytes);
                                    None
                                };
                                if let Some(report) = report {
                                    state.audit.observe_restoration(report);
                                }
                                if output.is_empty() {
                                    continue;
                                }
                                return Some((Ok(Bytes::from(output)), state));
                            }
                            FrameOutcome::Blocked(totals) => {
                                state
                                    .audit
                                    .observe_policy(totals.final_action, totals.rule_hits_total);
                                state.audit.finish(StreamEnd::PolicyBlocked);
                                state.rehydrator = None;
                                state.held_done = None;
                                state.reader = None;
                                state.done = true;
                                return Some((
                                    Ok(terminal_with_continuation(
                                        &frame_continuation,
                                        POLICY_BLOCKED_FRAME,
                                    )),
                                    state,
                                ));
                            }
                            FrameOutcome::Failed(failure, totals) => {
                                state
                                    .audit
                                    .observe_policy(totals.final_action, totals.rule_hits_total);
                                let (end, terminal) = match failure {
                                    FrameFailure::InvalidFrame => {
                                        (StreamEnd::InvalidFrame, UPSTREAM_ERROR_FRAME)
                                    }
                                    FrameFailure::Evaluation => {
                                        (StreamEnd::EvaluationError, UPSTREAM_ERROR_FRAME)
                                    }
                                    FrameFailure::StagingLimit => {
                                        (StreamEnd::EvaluationError, UPSTREAM_ERROR_FRAME)
                                    }
                                };
                                state.audit.finish(end);
                                state.rehydrator = None;
                                state.held_done = None;
                                state.reader = None;
                                state.done = true;
                                return Some((
                                    Ok(terminal_with_continuation(
                                        &frame_continuation,
                                        terminal,
                                    )),
                                    state,
                                ));
                            }
                        }
                    }
                    Ok(None) => {
                        let mut output = Vec::new();
                        let report = if let Some(held) = state.held_done.take() {
                            output.extend_from_slice(&held.prefix_continuation);
                            let report = if let Some(rehydrator) = state.rehydrator.as_mut() {
                                output.extend(rehydrator.finish());
                                Some(rehydrator.report())
                            } else {
                                None
                            };
                            output.extend_from_slice(&held.bytes);
                            output.extend_from_slice(&held.trailing_continuation);
                            report
                        } else if let Some(rehydrator) = state.rehydrator.as_mut() {
                            output.extend(rehydrator.finish());
                            Some(rehydrator.report())
                        } else {
                            None
                        };
                        if let Some(report) = report {
                            state.audit.observe_restoration(report);
                        }
                        state.audit.finish(StreamEnd::Complete);
                        state.reader = None;
                        state.done = true;
                        if output.is_empty() {
                            return None;
                        }
                        return Some((Ok(Bytes::from(output)), state));
                    }
                    Err(FrameReadError::InputLimit) => {
                        state.audit.finish(StreamEnd::InputLimit);
                        state.rehydrator = None;
                        state.held_done = None;
                        state.reader = None;
                        state.done = true;
                        return Some((Ok(Bytes::from_static(INPUT_LIMIT_FRAME)), state));
                    }
                    Err(FrameReadError::Transport(_)) => {
                        state.audit.finish(StreamEnd::TransportError);
                        state.rehydrator = None;
                        state.held_done = None;
                        state.reader = None;
                        state.done = true;
                        return Some((Ok(Bytes::from_static(UPSTREAM_ERROR_FRAME)), state));
                    }
                }
            }
        },
    )
    .boxed()
}

#[cfg(test)]
mod tests;
