//! Single-event credential scrub shared by the buffered and live SSE paths.
//!
//! The buffered body/stream entry points frame events themselves; the live
//! frame reader hands one complete frame at a time to [`scrub_sse_frame`] so
//! the two paths never stack framers. The live scrub classifies every physical
//! line once, never joins or collapses `data:` lines, and preserves every line
//! ending, field and the trailing delimiter.

use std::borrow::Cow;

use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::Value;

use super::SecretScrubber;
use crate::types::SseBodyStream;

/// Generic terminal event for an SSE event that exceeds the configured buffer
/// limit. It never contains provider-controlled data.
pub(crate) const INPUT_LIMIT_FRAME: &[u8] = b"data: {\"error\":{\"code\":\"upstream_error\",\"message\":\"upstream stream exceeded the configured buffer limit\"}}\n\n";

/// Redacts a complete buffered SSE body. Events with no secret are returned
/// byte-for-byte; changed events keep their original separator.
pub fn redact_sse_body<'a>(body: &'a str, scrubber: &SecretScrubber) -> Cow<'a, str> {
    if scrubber.is_empty() || body.is_empty() {
        return Cow::Borrowed(body);
    }

    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    let mut changed = false;
    while let Some((event, delimiter, tail)) = split_sse_event(rest) {
        match redact_sse_event(event, scrubber) {
            Cow::Borrowed(_) => out.push_str(event),
            Cow::Owned(redacted) => {
                changed = true;
                out.push_str(&redacted);
            }
        }
        out.push_str(delimiter);
        rest = tail;
    }
    if !rest.is_empty() {
        match redact_sse_event(rest, scrubber) {
            Cow::Borrowed(_) => out.push_str(rest),
            Cow::Owned(redacted) => {
                changed = true;
                out.push_str(&redacted);
            }
        }
    }

    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(body)
    }
}

/// Wraps a live upstream SSE byte stream with the same event redaction.
pub fn redact_sse_stream(
    stream: SseBodyStream,
    scrubber: SecretScrubber,
    max_event_bytes: usize,
) -> SseBodyStream {
    struct State {
        stream: SseBodyStream,
        buffer: Vec<u8>,
        scrubber: SecretScrubber,
        max_event_bytes: usize,
        pending_error: Option<reqwest::Error>,
        done: bool,
    }

    futures_util::stream::unfold(
        State {
            stream,
            buffer: Vec::new(),
            scrubber,
            max_event_bytes: max_event_bytes.max(1),
            pending_error: None,
            done: false,
        },
        |mut state| async move {
            if state.done {
                return None;
            }
            if let Some(error) = state.pending_error.take() {
                state.done = true;
                return Some((Err(error), state));
            }

            loop {
                if let Some((event, delimiter)) = take_sse_event(&mut state.buffer) {
                    if event.len() > state.max_event_bytes {
                        state.done = true;
                        return Some((Ok(Bytes::from_static(INPUT_LIMIT_FRAME)), state));
                    }
                    let mut out = match redact_sse_event_bytes(&event, &state.scrubber) {
                        Some(redacted) => redacted,
                        None => event,
                    };
                    out.extend_from_slice(&delimiter);
                    return Some((Ok(Bytes::from(out)), state));
                }
                if pending_event_len(&state.buffer) > state.max_event_bytes {
                    // Fail closed for an unterminated oversized event: a
                    // credential may be split at the boundary, and forwarding
                    // a fragment would leak it. Surface a generic terminal
                    // event instead of silently completing. A trailing
                    // partial delimiter is not part of the event size.
                    state.done = true;
                    state.buffer.clear();
                    return Some((Ok(Bytes::from_static(INPUT_LIMIT_FRAME)), state));
                }

                match state.stream.next().await {
                    Some(Ok(chunk)) => state.buffer.extend_from_slice(&chunk),
                    Some(Err(error)) => {
                        if state.buffer.is_empty() {
                            state.done = true;
                            return Some((Err(error), state));
                        }
                        // Flush the buffered partial event before surfacing
                        // the upstream error, matching the prior tail-first
                        // transport semantics.
                        let event = std::mem::take(&mut state.buffer);
                        let out = match redact_sse_event_bytes(&event, &state.scrubber) {
                            Some(redacted) => redacted,
                            None => event,
                        };
                        state.pending_error = Some(error);
                        return Some((Ok(Bytes::from(out)), state));
                    }
                    None => {
                        state.done = true;
                        if state.buffer.is_empty() {
                            return None;
                        }
                        let event = std::mem::take(&mut state.buffer);
                        let out = match redact_sse_event_bytes(&event, &state.scrubber) {
                            Some(redacted) => redacted,
                            None => event,
                        };
                        return Some((Ok(Bytes::from(out)), state));
                    }
                }
            }
        },
    )
    .boxed()
}

/// `None` means the event has no known secret and can be forwarded exactly.
fn redact_sse_event_bytes(event: &[u8], scrubber: &SecretScrubber) -> Option<Vec<u8>> {
    match std::str::from_utf8(event) {
        Ok(text) => match redact_sse_event(text, scrubber) {
            Cow::Borrowed(_) => None,
            Cow::Owned(redacted) => Some(redacted.into_bytes()),
        },
        Err(_) => match scrubber.redact_bytes(event) {
            Cow::Borrowed(_) => None,
            Cow::Owned(redacted) => Some(redacted),
        },
    }
}

fn redact_sse_event<'a>(event: &'a str, scrubber: &SecretScrubber) -> Cow<'a, str> {
    if event.is_empty() {
        return Cow::Borrowed(event);
    }

    let (bom, body) = match event.strip_prefix('\u{feff}') {
        Some(body) => ("\u{feff}", body),
        None => ("", event),
    };

    let mut lines = Vec::new();
    let mut data_indices = Vec::new();
    let mut data_values = Vec::new();

    for (index, line) in sse_lines(body).into_iter().enumerate() {
        let line = line.to_string();
        if let Some(value) = line.strip_prefix("data:") {
            let value = value.strip_prefix(' ').unwrap_or(value);
            data_indices.push(index);
            data_values.push(value.to_string());
        } else if line == "data" {
            data_indices.push(index);
            data_values.push(String::new());
        }
        lines.push(line);
    }

    let mut changed = false;
    for (index, line) in lines.iter_mut().enumerate() {
        if data_indices.contains(&index) {
            continue;
        }
        if let Some((field, value)) = line.split_once(':') {
            if let Cow::Owned(redacted) = scrubber.redact_str(value) {
                *line = format!("{field}:{redacted}");
                changed = true;
            }
        } else if let Cow::Owned(redacted) = scrubber.redact_str(line) {
            *line = redacted;
            changed = true;
        }
    }

    if data_values.is_empty() {
        return if changed {
            Cow::Owned(format!("{bom}{}", lines.join("\n")))
        } else {
            Cow::Borrowed(event)
        };
    }

    let joined = data_values.join("\n");
    if let Ok(mut value) = serde_json::from_str::<Value>(&joined) {
        changed |= scrubber.redact_json_in_place(&mut value);
        if !changed {
            return Cow::Borrowed(event);
        }
        let serialized = serde_json::to_string(&value)
            .unwrap_or_else(|_| scrubber.redact_str(&joined).into_owned());
        let mut output = Vec::with_capacity(lines.len());
        let mut replaced = false;
        for (index, line) in lines.into_iter().enumerate() {
            if data_indices.contains(&index) {
                if !replaced {
                    output.push(format!("data: {serialized}"));
                    replaced = true;
                }
                continue;
            }
            output.push(line);
        }
        return Cow::Owned(format!("{bom}{}", output.join("\n")));
    }

    let data_redacted = scrubber.redact_str(&joined);
    if let Cow::Owned(redacted) = data_redacted {
        let redacted_lines: Vec<&str> = redacted.split('\n').collect();
        let mut output = Vec::with_capacity(lines.len());
        let mut replaced = false;
        for (index, line) in lines.into_iter().enumerate() {
            if data_indices.contains(&index) {
                if !replaced {
                    for value in &redacted_lines {
                        output.push(format!("data: {value}"));
                    }
                    replaced = true;
                }
                continue;
            }
            output.push(line);
        }
        return Cow::Owned(format!("{bom}{}", output.join("\n")));
    }

    if changed {
        Cow::Owned(format!("{bom}{}", lines.join("\n")))
    } else {
        Cow::Borrowed(event)
    }
}

fn sse_lines(event: &str) -> Vec<&str> {
    let bytes = event.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'\r' => {
                lines.push(&event[start..index]);
                index += if bytes.get(index + 1) == Some(&b'\n') { 2 } else { 1 };
                start = index;
            }
            b'\n' => {
                lines.push(&event[start..index]);
                index += 1;
                start = index;
            }
            _ => index += 1,
        }
    }
    if start < event.len() {
        lines.push(&event[start..]);
    }
    lines
}

/// Event bytes currently buffered, excluding a suffix that may be the start
/// of a split SSE delimiter.
fn pending_event_len(buffer: &[u8]) -> usize {
    let suffix = if buffer.ends_with(b"\r\n") {
        2
    } else if buffer.ends_with(b"\n") || buffer.ends_with(b"\r") {
        1
    } else {
        0
    };
    buffer.len().saturating_sub(suffix)
}

fn sse_delimiter_len(bytes: &[u8], index: usize) -> Option<usize> {
    if bytes[index] == b'\n' && bytes.get(index + 1) == Some(&b'\n') {
        return Some(2);
    }
    if bytes[index] == b'\r' && bytes.get(index + 1) == Some(&b'\r') {
        return Some(2);
    }
    if bytes[index] == b'\r'
        && bytes.get(index + 1) == Some(&b'\n')
        && bytes.get(index + 2) == Some(&b'\r')
        && bytes.get(index + 3) == Some(&b'\n')
    {
        return Some(4);
    }
    if bytes[index] == b'\r'
        && bytes.get(index + 1) == Some(&b'\n')
        && bytes.get(index + 2) == Some(&b'\r')
    {
        return Some(3);
    }
    if bytes[index] == b'\r'
        && bytes.get(index + 1) == Some(&b'\n')
        && bytes.get(index + 2) == Some(&b'\n')
    {
        return Some(3);
    }
    if bytes[index] == b'\n'
        && bytes.get(index + 1) == Some(&b'\r')
        && bytes.get(index + 2) == Some(&b'\n')
    {
        return Some(3);
    }
    if bytes[index] == b'\n' && bytes.get(index + 1) == Some(&b'\r') {
        return Some(2);
    }
    None
}

/// Finds the next SSE terminator and returns `(event, delimiter, tail)`.
fn split_sse_event(input: &str) -> Option<(&str, &str, &str)> {
    let bytes = input.as_bytes();
    for index in 0..bytes.len() {
        if let Some(len) = sse_delimiter_len(bytes, index) {
            return Some((&input[..index], &input[index..index + len], &input[index + len..]));
        }
    }
    None
}

fn take_sse_event(buffer: &mut Vec<u8>) -> Option<(Vec<u8>, Vec<u8>)> {
    for index in 0..buffer.len() {
        if let Some(len) = sse_delimiter_len(buffer, index) {
            let mut drained: Vec<u8> = buffer.drain(..index + len).collect();
            let delimiter = drained.split_off(index);
            return Some((drained, delimiter));
        }
    }
    None
}

/// Scrubs one complete SSE frame, one physical line at a time, while
/// preserving every line ending, field, empty data field, comment, unknown
/// field and the trailing delimiter. Only the absolute-start BOM is stripped
/// for classification; a later BOM stays ordinary line content.
///
/// `data:`/bare-`data` payloads are handled independently: valid JSON has its
/// decoded keys and values scrubbed and is re-serialized on its own line; a
/// non-JSON payload is left byte-identical so live policy fails closed on it
/// instead of repairing it. Non-data field values still get exact-string
/// redaction. Physical data lines are never joined or collapsed. Returns
/// `None` when nothing changed so the caller can forward the original bytes.
pub(crate) fn scrub_sse_frame(
    frame: &[u8],
    scrubber: &SecretScrubber,
    stream_start: bool,
) -> Option<Vec<u8>> {
    if frame.is_empty() || scrubber.is_empty() {
        return None;
    }
    match std::str::from_utf8(frame) {
        Ok(text) => scrub_sse_frame_text(text, scrubber, stream_start),
        // Live policy rejects non-UTF-8 before this point. The byte fallback
        // still redacts each physical line without interpreting JSON.
        Err(_) => scrub_sse_frame_bytes(frame, scrubber),
    }
}

fn scrub_sse_frame_text(
    text: &str,
    scrubber: &SecretScrubber,
    stream_start: bool,
) -> Option<Vec<u8>> {
    let (bom, content) = if stream_start {
        match text.strip_prefix('\u{feff}') {
            Some(content) => ("\u{feff}", content),
            None => ("", text),
        }
    } else {
        ("", text)
    };
    let mut out = String::with_capacity(text.len());
    out.push_str(bom);
    let mut changed = false;
    let mut cursor = 0usize;
    while cursor < content.len() {
        let (line, ending, next) = next_sse_line(content, cursor);
        cursor = next;
        match scrub_line(line, scrubber) {
            Cow::Borrowed(_) => out.push_str(line),
            Cow::Owned(redacted) => {
                changed = true;
                out.push_str(&redacted);
            }
        }
        out.push_str(ending);
    }
    changed.then(|| out.into_bytes())
}

/// Scrubs one physical line exactly once. Data payloads are classified in
/// place instead of through an index list. A data payload that fails JSON
/// parsing is never rewritten: literal redaction could repair malformed JSON
/// into an approved payload, so the line reaches live policy unchanged and
/// fails closed there.
fn scrub_line<'a>(line: &'a str, scrubber: &SecretScrubber) -> Cow<'a, str> {
    if let Some(after) = line.strip_prefix("data:") {
        let (space, payload) = match after.strip_prefix(' ') {
            Some(payload) => (" ", payload),
            None => ("", after),
        };
        let trimmed = ascii_trim(payload);
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return Cow::Borrowed(line);
        }
        let Ok(mut value) = serde_json::from_str::<Value>(trimmed) else {
            return Cow::Borrowed(line);
        };
        if !scrubber.redact_json_in_place(&mut value) {
            return Cow::Borrowed(line);
        }
        let Ok(serialized) = serde_json::to_string(&value) else {
            return Cow::Borrowed(line);
        };
        return Cow::Owned(format!("data:{space}{serialized}"));
    }
    if line == "data" {
        return Cow::Borrowed(line);
    }
    if let Some((field, value)) = line.split_once(':') {
        return match scrubber.redact_str(value) {
            Cow::Borrowed(_) => Cow::Borrowed(line),
            Cow::Owned(redacted) => Cow::Owned(format!("{field}:{redacted}")),
        };
    }
    scrubber.redact_str(line)
}

/// ASCII whitespace classification for data payloads. NBSP and other Unicode
/// whitespace are not control markers; they must reach the JSON parse and fail.
fn ascii_trim(value: &str) -> &str {
    value.trim_matches(|character: char| character == ' ' || character == '\t')
}

fn scrub_sse_frame_bytes(frame: &[u8], scrubber: &SecretScrubber) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(frame.len());
    let mut changed = false;
    let mut start = 0usize;
    while start < frame.len() {
        let (line_end, ending_end) = next_byte_line(frame, start);
        let line = &frame[start..line_end];
        match scrubber.redact_bytes(line) {
            Cow::Borrowed(_) => out.extend_from_slice(line),
            Cow::Owned(redacted) => {
                changed = true;
                out.extend_from_slice(&redacted);
            }
        }
        out.extend_from_slice(&frame[line_end..ending_end]);
        start = ending_end;
    }
    changed.then_some(out)
}

fn next_byte_line(frame: &[u8], start: usize) -> (usize, usize) {
    let mut index = start;
    while index < frame.len() {
        match frame[index] {
            b'\n' => return (index, index + 1),
            b'\r' if frame.get(index + 1) == Some(&b'\n') => return (index, index + 2),
            b'\r' => return (index, index + 1),
            _ => index += 1,
        }
    }
    (frame.len(), frame.len())
}

/// Splits one physical line, returning the content, its exact ending (LF,
/// CRLF, or lone CR), and the next line offset.
fn next_sse_line(text: &str, start: usize) -> (&str, &str, usize) {
    let bytes = text.as_bytes();
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            b'\n' => return (&text[start..index], &text[index..index + 1], index + 1),
            b'\r' if bytes.get(index + 1) == Some(&b'\n') => {
                return (&text[start..index], &text[index..index + 2], index + 2);
            }
            b'\r' => return (&text[start..index], &text[index..index + 1], index + 1),
            _ => index += 1,
        }
    }
    (&text[start..], "", bytes.len())
}
