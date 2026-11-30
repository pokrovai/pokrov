//! SSE-aware restore pass shared by the buffered and passthrough streaming
//! paths.
//!
//! Upstream bytes are buffered into complete events (split on blank lines,
//! LF/CRLF/CR line endings alike) so `data:` payloads that parse as JSON can
//! be restored leaf-wise and re-serialized — a restored fragment containing
//! `"`, `\`, or a newline is correctly escaped by serde and can never inject
//! a phantom SSE event. `choices[].delta.content` and
//! `choices[].delta.reasoning_content` strings join per-`(choice, field)`
//! carries, so a token the model splits across two delta events still
//! resolves into its original field and interleaved `n`-choice streams never
//! cross-contaminate. `response.output_text.delta` text uses its own carry.
//! Chat Completions mode additionally parses
//! `choices[].delta.tool_calls[].function.arguments` as inner JSON and holds
//! only a bounded trailing token prefix per `(choice, tool)` pair. Non-JSON
//! lines restore as plain text under a newline guard that reverts any
//! substitution which would break SSE framing.

use std::collections::BTreeMap;

use serde_json::Value;

use super::{
    count_unrestored_markers, rehydrate_text, rehydrate_value, RehydrateReport, RehydrationMap,
};

mod chat_text;
mod stream;
mod tool_arguments;

use chat_text::{ChatEnvelope, ChatTextPass};

pub use stream::SseStreamRehydrator;
pub use tool_arguments::has_ambiguous_chat_tool_members;

/// Byte budget for one unterminated SSE event. A stream that never emits a
/// blank-line terminator would grow the rehydration buffer without bound;
/// past the cap the buffered bytes are flushed verbatim so tokens inside
/// stay unresolved (fail-visible) and count as unrestored markers.
pub const MAX_EVENT_BUFFER_BYTES: usize = 1 << 20;

/// Distinct text legs (`choices[].index` × `content`/`reasoning_content`,
/// responses text) tracked simultaneously. Beyond the cap text is restored
/// without carry join — tokens split across extra legs stay visible and count
/// as unrestored. Choices without an explicit index never own a carry.
const MAX_CARRY_KEYS: usize = 128;

/// Chat Completions delta text leg restored through an independent token
/// carry. The field name also selects the writeback member and the synthetic
/// event field, so a reasoning fragment can never surface as visible content.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ChatTextField {
    /// `choices[].delta.content`.
    Content,
    /// `choices[].delta.reasoning_content`.
    ReasoningContent,
}

impl ChatTextField {
    const ALL: [Self; 2] = [Self::Content, Self::ReasoningContent];

    /// JSON member name of the field inside a chunk delta.
    fn key(self) -> &'static str {
        match self {
            Self::Content => "content",
            Self::ReasoningContent => "reasoning_content",
        }
    }
}

/// End index (exclusive) of the first complete SSE event in `buffer`:
/// content lines terminated by a blank line. Recognizes LF, CRLF, and
/// lone-CR line endings, so `\r\n\r\n` and `\r\r` terminate events just as
/// `\n\n` does.
pub fn event_boundary_end(buffer: &[u8]) -> Option<usize> {
    let mut cursor = 0;
    while cursor < buffer.len() {
        let line_end = match buffer[cursor] {
            b'\n' => cursor + 1,
            b'\r' if buffer.get(cursor + 1) == Some(&b'\n') => cursor + 2,
            b'\r' => cursor + 1,
            _ => {
                cursor += 1;
                continue;
            }
        };
        match buffer.get(line_end) {
            Some(&b'\n') => return Some(line_end + 1),
            Some(&b'\r') => {
                return Some(if buffer.get(line_end + 1) == Some(&b'\n') {
                    line_end + 2
                } else {
                    line_end + 1
                });
            }
            _ => cursor = line_end,
        }
    }
    None
}

/// Identity of a text stream whose token carry is tracked independently.
/// Multi-choice (`n > 1`) chat chunks share one event but stream one delta
/// per `choices[].index` and text field; mixing their carries would corrupt
/// both. A choice without an explicit index cannot be mapped safely on the
/// wire, so it never owns a carry.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CarryKey {
    /// One text field of a choice with an explicit `choices[].index`.
    ChatText {
        choice: i64,
        field: ChatTextField,
    },
    /// Top-level `delta` text of `response.output_text.delta` events
    /// emitted by the buffered `/v1/responses` conversion.
    ResponsesText,
}

/// Stateful per-event rehydrator. Owns the request map so it can live inside
/// a `'static` response stream; the buffered path wraps it around a cloned
/// map instead.
pub struct EventRehydrator {
    map: RehydrationMap,
    delta_carry: BTreeMap<CarryKey, String>,
    restored_total: u32,
    unrestored_total: u32,
    /// Identity envelope of the last restored Chat chunk, reused by
    /// `[DONE]`/end-of-stream carry flushes and cleared at those terminal
    /// boundaries so a reused restorer cannot leak it to another response.
    chat_envelope: Option<ChatEnvelope>,
    /// Present only for streaming Chat Completions responses; holds the
    /// bounded per-pair inner-JSON parsers and suffix envelope.
    chat_arguments: Option<tool_arguments::ArgumentStreams>,
}

impl EventRehydrator {
    pub fn new(map: RehydrationMap) -> Self {
        Self {
            map,
            delta_carry: BTreeMap::new(),
            restored_total: 0,
            unrestored_total: 0,
            chat_envelope: None,
            chat_arguments: None,
        }
    }

    /// Chat Completions mode: identical to [`Self::new`] for text fields,
    /// plus bounded incremental restoration of tokens inside
    /// `choices[].delta.tool_calls[].function.arguments` inner JSON.
    pub fn new_chat_completions(map: RehydrationMap) -> Self {
        Self { chat_arguments: Some(tool_arguments::ArgumentStreams::new()), ..Self::new(map) }
    }

    /// Cumulative restore counters over all processed events.
    pub fn report(&self) -> RehydrateReport {
        RehydrateReport { restored: self.restored_total, unrestored: self.unrestored_total }
    }

    /// Whether any argument pair retains a trailing token prefix. Parser
    /// records alone do not count as pending output.
    pub(crate) fn has_pending_arguments(&self) -> bool {
        self.chat_arguments.as_ref().is_some_and(tool_arguments::ArgumentStreams::has_pending)
    }

    /// Whether this rehydrator was built for streaming Chat Completions.
    pub(crate) fn is_chat_completions(&self) -> bool {
        self.chat_arguments.is_some()
    }

    /// Processes one SSE event block (without its blank-line terminator) and
    /// returns the event text. Text carries of a terminating choice are
    /// flushed with that choice's `finish_reason`: ahead of the frame when it
    /// carries no text, after its last text and before a re-emitted finish
    /// notification otherwise. `[DONE]` and a responses terminal type flush
    /// their carries ahead of the marker.
    pub fn rehydrate_event(&mut self, block: &str) -> String {
        if self.chat_arguments.is_some() {
            return tool_arguments::rehydrate_chat_event(self, block);
        }
        let mut terminal = false;
        let mut prelude: Vec<String> = Vec::new();
        let mut trailing: Vec<String> = Vec::new();
        let mut lines = Vec::new();

        for line in block.lines() {
            let Some(data) = line.strip_prefix("data:") else {
                lines.push(self.rehydrate_plain_line(line));
                continue;
            };
            let payload = data.trim();
            if payload == "[DONE]" {
                terminal = true;
                lines.push(line.to_string());
                continue;
            }
            match serde_json::from_str::<Value>(payload) {
                Ok(json) => {
                    let rendered = self.rehydrate_json_event(line, json);
                    prelude.extend(rendered.prelude);
                    trailing.extend(rendered.trailing);
                    lines.push(rendered.line);
                }
                Err(_) => lines.push(self.rehydrate_plain_line(line)),
            }
        }

        if terminal {
            prelude.extend(self.flush_all_carries());
        }

        render_event(prelude, lines.join("\n"), trailing)
    }

    /// Emits every pending token-prefix carry as synthetic delta events when
    /// the stream ended without a terminal event to flush them through.
    pub fn finish(&mut self) -> Vec<String> {
        if self.chat_arguments.is_some() {
            return tool_arguments::finish_chat(self);
        }
        self.flush_all_carries()
    }

    /// Drains pending argument suffixes and text carries without ending the
    /// response identity. Mid-stream barriers (oversize/ambiguous bypass,
    /// error drains) use this so later synthetic chunks keep the cached
    /// envelope; only `[DONE]` and clean EOF reset it.
    pub(crate) fn drain_carries(&mut self) -> Vec<String> {
        if self.chat_arguments.is_some() {
            let mut events = tool_arguments::flush_pending_arguments(self);
            events.extend(chat_text::drain_all_carries(self));
            events
        } else {
            chat_text::drain_all_carries(self)
        }
    }

    /// Ends the response identity at a clean terminal boundary.
    pub(crate) fn clear_chat_envelope(&mut self) {
        self.chat_envelope = None;
    }

    /// Restores a JSON `data:` payload leaf-wise. Chat delta text fields are
    /// detached before the generic pass so carry-merged output is never
    /// re-scanned, then reattached afterwards; Responses text keeps its own
    /// carry. Returns the rendered line plus synthetic events that must
    /// precede (`prelude`) or follow (`trailing`) it.
    fn rehydrate_json_event(&mut self, line: &str, mut json: Value) -> RenderedEvent {
        let has_choices = json.get("choices").and_then(Value::as_array).is_some();
        let mut responses_text = None;
        if !has_choices
            && json.get("type").and_then(Value::as_str) == Some("response.output_text.delta")
        {
            if let Some(Value::String(delta)) = json.get_mut("delta") {
                responses_text = Some(std::mem::take(delta));
            }
        }
        let responses_terminal =
            json.get("type").and_then(Value::as_str).is_some_and(is_terminal_responses_type);

        let text = ChatTextPass::detach(&mut json);
        let (mut restored, leaf) = rehydrate_value(json, &self.map);
        self.accumulate(leaf);
        let mut changed = leaf.restored > 0;

        let outcome = text.restore(self, &mut restored);
        changed |= outcome.changed;
        let mut prelude = outcome.before;
        let trailing = outcome.after;

        if let Some(content) = responses_text {
            let processed =
                chat_text::process_delta_content(self, CarryKey::ResponsesText, &content);
            changed |= processed != content;
            if let Some(target) = restored.pointer_mut("/delta") {
                *target = Value::String(processed);
            }
        }
        if responses_terminal {
            prelude.extend(chat_text::flush_carries(self, &[CarryKey::ResponsesText]));
        }

        let line = match serde_json::to_string(&restored) {
            Ok(encoded) if changed => format!("data: {encoded}"),
            // Byte-faithful output when nothing was restored.
            _ => line.to_string(),
        };
        RenderedEvent { line, prelude, trailing }
    }

    /// Drains every pending carry — used at `[DONE]`, end of stream, and
    /// ahead of a forwarded upstream error.
    fn flush_all_carries(&mut self) -> Vec<String> {
        chat_text::flush_all_carries(self)
    }

    /// Counts `__PKV_` markers in bytes emitted unrestored (verbatim
    /// overflow, error-path passthrough, carry flushes).
    fn note_unrestored_markers(&mut self, bytes: &[u8]) {
        self.unrestored_total =
            self.unrestored_total.saturating_add(count_unrestored_markers(bytes, &self.map));
    }

    /// Restores a non-JSON line. When a substituted fragment would introduce
    /// a raw CR/LF — splitting the event or creating a phantom one — the
    /// substitution is reverted so the marker stays visible instead.
    fn rehydrate_plain_line(&mut self, line: &str) -> String {
        let (restored, report) = rehydrate_text(line, &self.map);
        self.accumulate(report);
        if report.restored > 0 && (restored.contains('\n') || restored.contains('\r')) {
            self.restored_total -= report.restored;
            self.unrestored_total += report.restored;
            return line.to_string();
        }
        restored
    }

    fn accumulate(&mut self, report: RehydrateReport) {
        self.restored_total = self.restored_total.saturating_add(report.restored);
        self.unrestored_total = self.unrestored_total.saturating_add(report.unrestored);
    }
}

/// Whether a `/v1/responses` lifecycle event ends the text stream: terminal
/// states and per-item `*.done` markers.
fn is_terminal_responses_type(event_type: &str) -> bool {
    event_type.ends_with(".done")
        || matches!(event_type, "response.completed" | "response.failed" | "response.incomplete")
}

/// One restored event line plus synthetic events the shared Chat text pass
/// placed before or after it.
struct RenderedEvent {
    line: String,
    prelude: Vec<String>,
    trailing: Vec<String>,
}

/// Joins a rendered event line with its before/after synthetic events.
fn render_event(prelude: Vec<String>, line: String, trailing: Vec<String>) -> String {
    let body =
        if prelude.is_empty() { line } else { format!("{}\n\n{line}", prelude.join("\n\n")) };
    if trailing.is_empty() {
        body
    } else {
        format!("{body}\n\n{}", trailing.join("\n\n"))
    }
}

#[cfg(test)]
mod tests;
