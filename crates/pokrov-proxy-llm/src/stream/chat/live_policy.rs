//! Atomic one-frame Chat output-policy operation for the live path.
//!
//! A complete frame is credential-scrubbed, every nonempty `data:` JSON
//! payload is evaluated independently, and the frame is rebuilt only when all
//! lines are approved. A block on any line suppresses the whole frame; a
//! failure after earlier approvals keeps their decision totals but releases no
//! bytes. Raw source oversize and duplicate-member ambiguity are captured
//! before scrubbing or policy can normalize them away, and ambiguity is checked
//! again on each scrubbed payload. Multiple physical `data:` lines are never
//! joined or collapsed, even when they would parse as one payload.
//!
//! Staging is per frame and never retained across frames. The finite budget is
//! `admitted_frame_bytes * 8 + 64 KiB`, separate from the reader's cumulative
//! upstream sanitization cap and from the core 1 MiB restoration threshold.
//! Output may grow through the active policy's replacement/mask/redaction sizes
//! and JSON re-serialization, so it is not claimed to fit the raw input cap.
//! The output policy uses the same non-tokenizing evaluation shape as the
//! buffered sanitizer, so request-map fragments do not contribute to staging.
//! Each data line receives the remaining frame budget; the core evaluator
//! bounds retained replacement templates and the pre-transform output bound,
//! and the capped writer enforces exact JSON/framing growth. Over-budget output
//! becomes a bounded failure instead of a panic.

use bytes::Bytes;
use pokrov_core::{
    rehydrate::{has_ambiguous_chat_tool_members, MAX_EVENT_BUFFER_BYTES},
    types::{EvaluateWithBudgetError, PolicyAction},
    SanitizationEngine,
};

use super::policy::{
    evaluate_policy_frame_payload_with_output_budget, next_frame_line, split_initial_bom,
};
use super::restore::BarrierKind;
use crate::redaction::{scrub_sse_frame, SecretScrubber};

use super::super::{SourceFrame, SourceFrameKind};

/// UTF-8 byte-order mark at the absolute start of the upstream stream.
const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

/// Classification of one frame's `data:` control versus application lines.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct FrameDataLines {
    pub(crate) application: bool,
    pub(crate) done: bool,
}

/// Classifies a raw frame before policy evaluation. `None` means the bytes are
/// not valid UTF-8 and must fail closed without evaluating any payload.
pub(crate) fn frame_data_lines(bytes: &[u8], stream_start: bool) -> Option<FrameDataLines> {
    let text = std::str::from_utf8(bytes).ok()?;
    let (_, content) = if stream_start { split_initial_bom(text) } else { ("", text) };
    Some(classify_data_lines(content))
}

fn classify_data_lines(text: &str) -> FrameDataLines {
    let bytes = text.as_bytes();
    let mut lines = FrameDataLines::default();
    let mut start = 0usize;
    while start < bytes.len() {
        let mut end = start;
        while end < bytes.len() && bytes[end] != b'\n' && bytes[end] != b'\r' {
            end += 1;
        }
        let line = &text[start..end];
        if let Some(value) = line.strip_prefix("data:") {
            let payload = ascii_trim(value);
            if payload == "[DONE]" {
                lines.done = true;
            } else if !payload.is_empty() {
                lines.application = true;
            }
        }
        if end == bytes.len() {
            break;
        }
        start = if bytes[end] == b'\r' && bytes.get(end + 1) == Some(&b'\n') {
            end + 2
        } else {
            end + 1
        };
    }
    lines
}

/// Per-frame staged-output budget: `frame_bytes * 8 + 64 KiB`. It is separate
/// from the cumulative upstream byte cap and from the core 1 MiB restoration
/// threshold; policy replacement sizes still determine actual growth.
const STAGING_FACTOR: usize = 8;
const STAGING_SLACK_BYTES: usize = 64 * 1024;

/// Decision totals for evaluations actually completed on one frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PolicyTotals {
    pub(crate) final_action: PolicyAction,
    pub(crate) rule_hits_total: u32,
}

impl Default for PolicyTotals {
    fn default() -> Self {
        Self { final_action: PolicyAction::Allow, rule_hits_total: 0 }
    }
}

impl PolicyTotals {
    fn record(&mut self, final_action: PolicyAction, rule_hits_total: u32) {
        if final_action.strictness_rank() > self.final_action.strictness_rank() {
            self.final_action = final_action;
        }
        self.rule_hits_total = self.rule_hits_total.saturating_add(rule_hits_total);
    }
}

/// Bounded failure class for a frame that cannot be released. No provider or
/// evaluator text is retained.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrameFailure {
    /// Invalid UTF-8 or a nonempty, uninspectable `data:` value.
    InvalidFrame,
    /// Evaluation or serialization failed.
    Evaluation,
    /// Staged output could not be reserved.
    StagingLimit,
}

/// A frame that passed every data line and may be dispatched after the shared
/// restoration dispatcher has run.
pub(crate) struct ApprovedFrame {
    pub(crate) bytes: Bytes,
    /// Wire bytes completing the previous delimiter (optional LF); they must
    /// be forwarded before `bytes`.
    pub(crate) continuation: Bytes,
    pub(crate) start: usize,
    pub(crate) kind: SourceFrameKind,
    pub(crate) barrier: Option<BarrierKind>,
    pub(crate) totals: PolicyTotals,
    /// A complete frame contained a `data: [DONE]` control line. The driver
    /// holds it until clean finalization so no later failure can follow it.
    pub(crate) success_marker: bool,
}

impl std::fmt::Debug for ApprovedFrame {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ApprovedFrame")
            .field("bytes_len", &self.bytes.len())
            .field("continuation_len", &self.continuation.len())
            .field("start", &self.start)
            .field("kind", &self.kind)
            .field("barrier", &self.barrier)
            .field("totals", &self.totals)
            .field("success_marker", &self.success_marker)
            .finish()
    }
}

/// Result of inspecting one source frame. Only `Approved` carries releasable
/// bytes; a block is not encoded as an error string.
pub(crate) enum FrameOutcome {
    Approved(ApprovedFrame),
    Blocked(PolicyTotals),
    Failed(FrameFailure, PolicyTotals),
}

impl std::fmt::Debug for FrameOutcome {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Approved(frame) => formatter.debug_tuple("Approved").field(frame).finish(),
            Self::Blocked(totals) => formatter.debug_tuple("Blocked").field(totals).finish(),
            Self::Failed(failure, totals) => {
                formatter.debug_tuple("Failed").field(failure).field(totals).finish()
            }
        }
    }
}

/// Inspects one complete frame. The caller must not dispatch `Blocked` or
/// `Failed` bytes because none are exposed.
pub(crate) fn inspect_chat_frame(
    frame: SourceFrame,
    scrubber: &SecretScrubber,
    request_id: &str,
    profile_id: &str,
    engine: &SanitizationEngine,
) -> FrameOutcome {
    let SourceFrame { bytes, start, kind, continuation } = frame;
    let stream_start = start == 0;
    let Ok(raw_text) = std::str::from_utf8(&bytes) else {
        return FrameOutcome::Failed(FrameFailure::InvalidFrame, PolicyTotals::default());
    };
    let source_oversize = source_exceeds_restoration_threshold(&bytes, stream_start);
    let source_ambiguous = !source_oversize && source_is_ambiguous(raw_text, stream_start);

    let scrubbed = scrub_sse_frame(&bytes, scrubber, stream_start);
    let scrubbed_bytes: &[u8] = scrubbed.as_deref().unwrap_or(&bytes);
    let Ok(text) = std::str::from_utf8(scrubbed_bytes) else {
        return FrameOutcome::Failed(FrameFailure::InvalidFrame, PolicyTotals::default());
    };

    let staging_cap = staged_output_cap(bytes.len());
    let mut totals = PolicyTotals::default();
    let mut rebuilt = String::new();
    let (bom, content) = if stream_start { split_initial_bom(text) } else { ("", text) };
    let flags = classify_data_lines(content);
    if flags.done && flags.application {
        // Holding a mixed frame would let the Chat restorer treat it as an
        // opaque multi-data event; fail before evaluating or releasing bytes.
        return FrameOutcome::Failed(FrameFailure::InvalidFrame, PolicyTotals::default());
    }
    if let Err(failure) = push_staged(&mut rebuilt, bom, staging_cap) {
        return FrameOutcome::Failed(failure, totals);
    }
    let mut scrubbed_ambiguous = false;
    let mut evaluated = false;
    let mut cursor = 0usize;
    while cursor < content.len() {
        let (line, ending, next) = next_frame_line(content, cursor);
        cursor = next;
        let Some(value) = line.strip_prefix("data:") else {
            if let Err(failure) = stage_line(&mut rebuilt, line, ending, staging_cap) {
                return FrameOutcome::Failed(failure, totals);
            }
            continue;
        };
        let payload = ascii_trim(value);
        if payload.is_empty() || payload == "[DONE]" {
            // Only ASCII space/tab trims are control markers; NBSP-only data
            // reaches the JSON parse below and fails closed.
            if let Err(failure) = stage_line(&mut rebuilt, line, ending, staging_cap) {
                return FrameOutcome::Failed(failure, totals);
            }
            continue;
        }
        // Re-check source-level ambiguity on the scrubbed payload: per-line
        // scrub re-encoding can change the bytes the raw check saw.
        if has_ambiguous_chat_tool_members(payload) {
            scrubbed_ambiguous = true;
        }
        let Ok(parsed) = serde_json::from_str(payload) else {
            return FrameOutcome::Failed(FrameFailure::InvalidFrame, totals);
        };
        let remaining_budget = staging_cap.saturating_sub(rebuilt.len());
        let evaluation = match evaluate_policy_frame_payload_with_output_budget(
            request_id,
            profile_id,
            parsed,
            engine,
            Some(remaining_budget),
        ) {
            Ok(evaluation) => evaluation,
            Err(EvaluateWithBudgetError::OutputBudgetExceeded) => {
                return FrameOutcome::Failed(FrameFailure::StagingLimit, totals);
            }
            Err(_) => return FrameOutcome::Failed(FrameFailure::Evaluation, totals),
        };
        totals.record(evaluation.final_action, evaluation.rule_hits_total);
        let Some(sanitized) = evaluation.sanitized_payload else {
            return FrameOutcome::Blocked(totals);
        };
        evaluated = true;
        if let Err(failure) =
            stage_json_payload(&mut rebuilt, &sanitized, ending, staging_cap)
        {
            return FrameOutcome::Failed(failure, totals);
        }
    }

    let barrier = if source_oversize {
        Some(BarrierKind::Oversize)
    } else if source_ambiguous || scrubbed_ambiguous {
        Some(BarrierKind::Ambiguous)
    } else {
        None
    };
    let bytes = if evaluated {
        Bytes::from(rebuilt.into_bytes())
    } else if let Some(scrubbed) = scrubbed {
        Bytes::from(scrubbed)
    } else {
        bytes
    };
    FrameOutcome::Approved(ApprovedFrame {
        bytes,
        continuation,
        start,
        kind,
        barrier,
        totals,
        success_marker: flags.done && kind == SourceFrameKind::Complete,
    })
}

/// Finite staged-output budget for one admitted frame.
fn staged_output_cap(frame_bytes: usize) -> usize {
    frame_bytes.saturating_mul(STAGING_FACTOR).saturating_add(STAGING_SLACK_BYTES)
}

/// Serializes one transformed payload directly into the frame buffer through
/// a capped fallible writer, so no temporary JSON string is created.
fn stage_json_payload(
    out: &mut String,
    value: &serde_json::Value,
    ending: &str,
    cap: usize,
) -> Result<(), FrameFailure> {
    let projected = out
        .len()
        .checked_add("data: ".len())
        .and_then(|length| length.checked_add(ending.len()))
        .ok_or(FrameFailure::StagingLimit)?;
    if projected > cap {
        return Err(FrameFailure::StagingLimit);
    }
    push_staged(out, "data: ", cap)?;
    let mut writer = StagedWriter::new(out, cap);
    let result = serde_json::to_writer(&mut writer, value);
    let limit_hit = writer.limit_hit;
    match result {
        Ok(()) => push_staged(out, ending, cap),
        Err(_) if limit_hit => Err(FrameFailure::StagingLimit),
        Err(_) => Err(FrameFailure::Evaluation),
    }
}

struct StagedWriter<'a> {
    out: &'a mut String,
    remaining: usize,
    limit_hit: bool,
}

impl<'a> StagedWriter<'a> {
    fn new(out: &'a mut String, cap: usize) -> Self {
        Self { remaining: cap.saturating_sub(out.len()), out, limit_hit: false }
    }
}

impl std::io::Write for StagedWriter<'_> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if buffer.len() > self.remaining {
            self.limit_hit = true;
            return Err(std::io::Error::other("staging limit"));
        }
        let Ok(text) = std::str::from_utf8(buffer) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "non-UTF-8 serialized payload",
            ));
        };
        if self.out.try_reserve(buffer.len()).is_err() {
            self.limit_hit = true;
            return Err(std::io::Error::other("staging capacity"));
        }
        self.out.push_str(text);
        self.remaining -= buffer.len();
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Reserves and appends one staged fragment, enforcing the finite frame cap.
fn push_staged(out: &mut String, value: &str, cap: usize) -> Result<(), FrameFailure> {
    let projected = out.len().checked_add(value.len()).ok_or(FrameFailure::StagingLimit)?;
    if projected > cap {
        return Err(FrameFailure::StagingLimit);
    }
    out.try_reserve(value.len()).map_err(|_| FrameFailure::StagingLimit)?;
    out.push_str(value);
    Ok(())
}

fn stage_line(
    out: &mut String,
    line: &str,
    ending: &str,
    cap: usize,
) -> Result<(), FrameFailure> {
    push_staged(out, line, cap)?;
    push_staged(out, ending, cap)
}

/// ASCII space/tab trim used for empty and `[DONE]` classification. Unicode
/// whitespace such as NBSP is deliberately not a control marker.
fn ascii_trim(value: &str) -> &str {
    value.trim_matches(|character: char| character == ' ' || character == '\t')
}

/// Core restoration size rule: the absolute-start BOM and the trailing
/// delimiter are excluded from the frame body length.
fn source_exceeds_restoration_threshold(bytes: &[u8], stream_start: bool) -> bool {
    let bom_len = if stream_start && bytes.starts_with(UTF8_BOM) { UTF8_BOM.len() } else { 0 };
    let end = bytes
        .iter()
        .rposition(|byte| !matches!(byte, b'\r' | b'\n'))
        .map_or(bom_len, |index| index + 1);
    end.saturating_sub(bom_len) > MAX_EVENT_BUFFER_BYTES
}

/// Duplicate-member ambiguity along tool-argument association paths, captured
/// from the raw source before scrub or policy normalization.
fn source_is_ambiguous(text: &str, stream_start: bool) -> bool {
    let (_, content) = if stream_start { split_initial_bom(text) } else { ("", text) };
    let mut cursor = 0usize;
    while cursor < content.len() {
        let (line, _, next) = next_frame_line(content, cursor);
        cursor = next;
        let Some(value) = line.strip_prefix("data:") else { continue };
        let payload = ascii_trim(value);
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        if has_ambiguous_chat_tool_members(payload) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod hardening_tests;
