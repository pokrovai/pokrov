//! Exact-value secret redaction for JSON and SSE payloads.
//!
//! The scrubber holds resolved secret byte strings (`auth.api_key`, every
//! `auth.headers` value, and the selected request credential). It never parses
//! provider error shapes: buffered JSON and SSE `data` JSON are redacted at
//! decoded string values and object keys, while non-JSON SSE data falls back
//! to exact-byte replacement.

use std::{borrow::Cow, collections::BTreeSet, fmt, sync::Arc};

use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::Value;

use crate::types::{RouteResolution, SseBodyStream};

/// Token written in place of every exact secret occurrence.
pub const REDACTED: &str = "[REDACTED]";

/// Generic terminal event for an SSE event that exceeds the configured buffer
/// limit. It never contains provider-controlled data.
const OVERSIZED_EVENT: &[u8] = b"data: {\"error\":{\"code\":\"upstream_error\",\"message\":\"upstream stream exceeded the configured buffer limit\"}}\n\n";

/// Secrets shorter than this are ignored: replacing a four-byte-or-shorter
/// value would corrupt ordinary payload text far more often than it protects a
/// real credential.
const MIN_SECRET_LEN: usize = 4;

/// Immutable set of exact byte-string secrets, ordered longest-first so
/// overlapping matches always resolve to the longest secret at a position.
#[derive(Clone, Default)]
pub struct SecretScrubber {
    secrets: Arc<[Vec<u8>]>,
}

impl fmt::Debug for SecretScrubber {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never expose secret material through Debug formatting.
        formatter.debug_struct("SecretScrubber").field("secrets", &self.secrets.len()).finish()
    }
}

impl SecretScrubber {
    /// Builds a scrubber from arbitrary byte-string secrets. Empty and
    /// sub-minimum (under four bytes) values are dropped, duplicates are
    /// removed, and the survivors are sorted longest-first.
    pub fn new<I, S>(secrets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        let mut unique = BTreeSet::new();
        for secret in secrets {
            let bytes = secret.as_ref();
            if bytes.len() >= MIN_SECRET_LEN {
                unique.insert(bytes.to_vec());
            }
        }

        let mut sorted: Vec<Vec<u8>> = unique.into_iter().collect();
        sorted.sort_by(|left, right| {
            right.len().cmp(&left.len()).then_with(|| left.cmp(right))
        });

        Self { secrets: Arc::from(sorted) }
    }

    /// Collects the route's resolved secret material plus the credential that
    /// will be sent upstream.
    pub fn from_route(route: &RouteResolution, request_credential: Option<&str>) -> Self {
        let api_key = route.api_key.as_deref();
        // Header values are opaque bytes: `to_str` rejects valid UTF-8 bytes
        // that are legal on the wire, which would silently skip redaction.
        let header_values = route.upstream_headers.values().map(|value| value.as_bytes());
        Self::new(
            api_key
                .into_iter()
                .map(str::as_bytes)
                .chain(header_values)
                .chain(request_credential.into_iter().map(str::as_bytes)),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.secrets.is_empty()
    }

    /// Replaces every exact secret occurrence in `value`, borrowing when no
    /// secret matched.
    pub fn redact_str<'a>(&self, value: &'a str) -> Cow<'a, str> {
        if self.is_empty() || !self.contains_secret(value.as_bytes()) {
            return Cow::Borrowed(value);
        }

        let mut out = Vec::with_capacity(value.len());
        self.redact_into(value.as_bytes(), &mut out);
        // Exact byte matches keep replacement offsets on UTF-8 boundaries: a
        // valid UTF-8 secret can never begin on a continuation byte.
        Cow::Owned(String::from_utf8(out).expect("secret redaction preserves UTF-8"))
    }

    /// Exact-byte replacement for non-UTF-8 SSE fallback.
    pub fn redact_bytes<'a>(&self, value: &'a [u8]) -> Cow<'a, [u8]> {
        if self.is_empty() || !self.contains_secret(value) {
            return Cow::Borrowed(value);
        }

        let mut out = Vec::with_capacity(value.len());
        self.redact_into(value, &mut out);
        Cow::Owned(out)
    }

    /// Redacts every string value and object key reachable from `value`.
    /// Returns `true` when at least one leaf changed.
    pub fn redact_json_in_place(&self, value: &mut Value) -> bool {
        if self.is_empty() {
            return false;
        }
        redact_json_value(self, value)
    }

    /// Returns a redacted deep copy of `value`.
    #[cfg(feature = "llm_payload_trace")]
    pub fn redact_json(&self, value: &Value) -> Value {
        let mut redacted = value.clone();
        self.redact_json_in_place(&mut redacted);
        redacted
    }

    fn contains_secret(&self, value: &[u8]) -> bool {
        self.secrets
            .iter()
            .any(|secret| value.windows(secret.len()).any(|window| window == secret.as_slice()))
    }

    fn redact_into(&self, value: &[u8], out: &mut Vec<u8>) {
        let mut index = 0usize;
        while index < value.len() {
            match self.match_len(&value[index..]) {
                Some(len) => {
                    out.extend_from_slice(REDACTED.as_bytes());
                    index += len;
                }
                None => {
                    out.push(value[index]);
                    index += 1;
                }
            }
        }
    }

    fn match_len(&self, remaining: &[u8]) -> Option<usize> {
        // Longest-first ordering makes the first match the longest one.
        self.secrets
            .iter()
            .find(|secret| remaining.starts_with(secret.as_slice()))
            .map(Vec::len)
    }
}

fn redact_json_value(scrubber: &SecretScrubber, value: &mut Value) -> bool {
    match value {
        Value::String(text) => match scrubber.redact_str(text) {
            Cow::Borrowed(_) => false,
            Cow::Owned(redacted) => {
                *text = redacted;
                true
            }
        },
        Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= redact_json_value(scrubber, item);
            }
            changed
        }
        Value::Object(map) => {
            let mut changed = false;
            for item in map.values_mut() {
                changed |= redact_json_value(scrubber, item);
            }
            if !map.keys().any(|key| scrubber.contains_secret(key.as_bytes())) {
                return changed;
            }

            let original = std::mem::take(map);
            let mut changed_keys = Vec::new();
            for (key, item) in original {
                if scrubber.contains_secret(key.as_bytes()) {
                    changed_keys.push((key, item));
                } else {
                    // Reserve untouched names first so a rewritten key never
                    // displaces an existing `[REDACTED]` member.
                    map.insert(key, item);
                }
            }
            for (key, item) in changed_keys {
                let base = scrubber.redact_str(&key).into_owned();
                let mut candidate = base.clone();
                let mut suffix = 2u32;
                while map.contains_key(&candidate) {
                    candidate = format!("{base}#{suffix}");
                    suffix += 1;
                }
                map.insert(candidate, item);
                changed = true;
            }
            changed
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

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
                        return Some((Ok(Bytes::from_static(OVERSIZED_EVENT)), state));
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
                    return Some((Ok(Bytes::from_static(OVERSIZED_EVENT)), state));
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

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use futures_util::StreamExt;
    use serde_json::json;

    use super::{
        redact_sse_body, redact_sse_stream, SecretScrubber, SseBodyStream, REDACTED,
    };

    fn scrubber(secrets: &[&str]) -> SecretScrubber {
        SecretScrubber::new(secrets.iter().copied())
    }

    #[test]
    fn redacts_exact_secret_occurrences() {
        let scrubber = scrubber(&["sk-live-123456"]);
        let redacted = scrubber.redact_str("key=sk-live-123456 end");

        assert_eq!(redacted, format!("key={REDACTED} end"));
    }

    #[test]
    fn redacts_multiple_and_overlapping_secrets_longest_first() {
        let scrubber = scrubber(&["abcd", "abcdef", "bcde"]);
        let redacted = scrubber.redact_str("xxabcdefyybcdezzabcd");

        assert_eq!(redacted, format!("xx{REDACTED}yy{REDACTED}zz{REDACTED}"));
    }

    #[test]
    fn no_secret_borrows_the_original_value() {
        let scrubber = scrubber(&["sk-live-123456"]);
        let redacted = scrubber.redact_str("nothing sensitive here");

        assert!(matches!(redacted, std::borrow::Cow::Borrowed(_)));
        assert_eq!(redacted, "nothing sensitive here");
    }

    #[test]
    fn ignores_empty_short_and_duplicate_secrets() {
        let scrubber = scrubber(&["", "abc", "abcd", "abcd"]);
        let redacted = scrubber.redact_str("abc abcd");

        assert_eq!(redacted, format!("abc {REDACTED}"));
    }

    #[test]
    fn redacts_json_string_values_and_keys() {
        let scrubber = scrubber(&["json-secret-value"]);
        let mut payload = json!({
            "json-secret-value": "prefix-json-secret-value-suffix",
            "nested": [{"text": "json-secret-value"}, 42, null],
        });

        assert!(scrubber.redact_json_in_place(&mut payload));
        let encoded = payload.to_string();

        assert!(!encoded.contains("json-secret-value"));
        assert!(encoded.contains(REDACTED));
        assert_eq!(payload["nested"][0]["text"], REDACTED);
    }

    #[test]
    fn json_key_collision_preserves_untouched_key() {
        let scrubber = scrubber(&["SECRET"]);
        let mut payload = json!({"SECRET": 1, "[REDACTED]": 2});

        assert!(scrubber.redact_json_in_place(&mut payload));

        assert_eq!(payload["[REDACTED]"], 2);
        assert_eq!(payload.as_object().expect("object").len(), 2);
    }

    #[test]
    fn non_ascii_secret_text_is_redacted() {
        let secret = "é-secret";
        let scrubber = SecretScrubber::new([secret]);

        let redacted = scrubber.redact_str("prefix é-secret suffix");

        assert!(!redacted.contains(secret));
        assert!(redacted.contains(REDACTED));
    }

    #[test]
    fn sse_body_redacts_decoded_json_strings_and_keys() {
        let scrubber = scrubber(&["key/secret-1234", "json-secret"]);
        let body = concat!(
            "event: message\n",
            "data: {\"json-secret\":\"prefix key\\/secret-1234 suffix\",\"text\":\"caf\\u00e9-key\"}\n",
            "\n",
            "data: [DONE]\n\n"
        );

        let redacted = redact_sse_body(body, &scrubber);
        let payload = redacted
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .filter(|line| line.starts_with('{'))
            .expect("JSON data line");

        assert!(!redacted.contains("key/secret-1234"));
        assert!(!redacted.contains("key\\/secret-1234"));
        assert!(!redacted.contains("json-secret"));
        assert!(redacted.contains(REDACTED));
        assert!(redacted.contains("data: [DONE]"));
        assert!(serde_json::from_str::<serde_json::Value>(payload).is_ok());
    }

    #[test]
    fn sse_body_preserves_data_field_when_it_matches_a_secret() {
        let scrubber = scrubber(&["data"]);
        let redacted = redact_sse_body("data: {\"text\":\"data\"}\n\n", &scrubber);
        let payload = redacted
            .strip_prefix("data: ")
            .expect("data line")
            .trim_end_matches('\n');

        assert!(redacted.starts_with("data: "));
        assert!(!redacted.contains("\"data\""));
        assert!(serde_json::from_str::<serde_json::Value>(payload).is_ok());
    }

    #[test]
    fn sse_body_preserves_bare_json_literals() {
        let scrubber = scrubber(&["null"]);
        let redacted = redact_sse_body("data: {\"x\":null,\"text\":\"null\"}\n\n", &scrubber);
        let payload = redacted
            .strip_prefix("data: ")
            .expect("data line")
            .trim_end_matches('\n');

        assert!(redacted.contains("\"x\":null"));
        assert!(!redacted.contains("\"null\""));
        assert!(serde_json::from_str::<serde_json::Value>(payload).is_ok());
    }

    #[test]
    fn sse_body_leaves_non_json_data_untouched_when_no_secret_matches() {
        let scrubber = scrubber(&["sk-secret"]);
        let redacted = redact_sse_body("data: [DONE]\n\n", &scrubber);

        assert_eq!(redacted, "data: [DONE]\n\n");
    }

    #[test]
    fn sse_body_handles_cr_only_line_endings() {
        let scrubber = scrubber(&["key/secret-1234"]);
        let body = "event: message\rdata: {\"text\":\"key\\/secret-1234\"}\r\r";

        let redacted = redact_sse_body(body, &scrubber);

        assert!(!redacted.contains("key/secret-1234"));
        assert!(!redacted.contains("key\\/secret-1234"));
        assert!(redacted.contains(REDACTED));
    }

    #[test]
    fn sse_body_handles_lf_cr_boundary() {
        let scrubber = scrubber(&["key/secret-1234"]);
        let body = "data: {\"text\":\"key\\/secret-1234\"}\n\rdata: {\"text\":\"key\\/secret-1234\"}\n\n";

        let redacted = redact_sse_body(body, &scrubber);

        assert!(!redacted.contains("key/secret-1234"));
        assert!(!redacted.contains("key\\/secret-1234"));
        assert_eq!(redacted.matches(REDACTED).count(), 2);
    }

    #[test]
    fn sse_body_handles_bom_and_mixed_line_endings() {
        let scrubber = scrubber(&["key/secret-1234"]);
        let body = "\u{feff}data: {\"text\":\"key\\/secret-1234\"}\r\n\r";

        let redacted = redact_sse_body(body, &scrubber);

        assert!(redacted.starts_with('\u{feff}'));
        assert!(!redacted.contains("key/secret-1234"));
        assert!(!redacted.contains("key\\/secret-1234"));
        assert!(redacted.contains(REDACTED));
    }

    #[tokio::test]
    async fn oversized_live_event_fails_closed() {
        let stream: SseBodyStream = futures_util::stream::iter(vec![
            Ok(Bytes::from_static(b"data: {\"text\":\"oversized-")),
            Ok(Bytes::from_static(b"secret\"}")),
        ])
        .boxed();

        let redacted = redact_sse_stream(stream, scrubber(&["oversized-secret"]), 8);
        let items: Vec<_> = redacted.collect().await;
        let body = items
            .into_iter()
            .map(|item| item.expect("stream chunk"))
            .fold(Vec::new(), |mut acc, chunk| {
                acc.extend_from_slice(&chunk);
                acc
            });
        let body = String::from_utf8(body).expect("utf-8");

        assert!(body.contains("upstream stream exceeded"));
        assert!(!body.contains("oversized-secret"));
    }

    #[tokio::test]
    async fn exact_limit_event_with_split_delimiter_is_forwarded() {
        let stream: SseBodyStream = futures_util::stream::iter(vec![
            Ok(Bytes::from_static(b"data: 1234\n")),
            Ok(Bytes::from_static(b"\n")),
        ])
        .boxed();

        let redacted =
            redact_sse_stream(stream, scrubber(&["unrelated-secret"]), "data: 1234".len());
        let items: Vec<_> = redacted.collect().await;
        let body = items
            .into_iter()
            .map(|item| item.expect("stream chunk"))
            .fold(Vec::new(), |mut acc, chunk| {
                acc.extend_from_slice(&chunk);
                acc
            });

        assert_eq!(String::from_utf8(body).expect("utf-8"), "data: 1234\n\n");
    }

    #[tokio::test]
    async fn complete_oversized_live_event_surfaces_error() {
        let stream: SseBodyStream = futures_util::stream::iter(vec![Ok(Bytes::from_static(
            b"data: {\"text\":\"oversized-secret\"}\n\n",
        ))])
        .boxed();

        let redacted = redact_sse_stream(stream, scrubber(&["oversized-secret"]), 8);
        let items: Vec<_> = redacted.collect().await;
        let body = items
            .into_iter()
            .map(|item| item.expect("stream chunk"))
            .fold(Vec::new(), |mut acc, chunk| {
                acc.extend_from_slice(&chunk);
                acc
            });
        let body = String::from_utf8(body).expect("utf-8");

        assert!(body.contains("upstream stream exceeded"));
        assert!(!body.contains("oversized-secret"));
    }

    #[tokio::test]
    async fn sse_stream_redacts_event_split_across_chunks() {
        let stream: SseBodyStream = futures_util::stream::iter(vec![
            Ok(Bytes::from_static(b"data: {\"text\":\"split-")),
            Ok(Bytes::from_static(b"secret\"}\n\ndata: [DONE]\n\n")),
        ])
        .boxed();

        let redacted = redact_sse_stream(stream, scrubber(&["split-secret"]), 1024);
        let items: Vec<_> = redacted.collect().await;
        let body = items
            .into_iter()
            .map(|item| item.expect("stream chunk"))
            .fold(Vec::new(), |mut acc, chunk| {
                acc.extend_from_slice(&chunk);
                acc
            });
        let body = String::from_utf8(body).expect("utf-8");

        assert!(!body.contains("split-secret"));
        assert!(body.contains(REDACTED));
        assert!(body.contains("data: [DONE]"));
    }

    #[tokio::test]
    async fn sse_stream_redacts_partial_event_at_eof() {
        let stream: SseBodyStream = futures_util::stream::iter(vec![Ok(Bytes::from_static(
            b"data: {\"text\":\"partial-secret\"}",
        ))])
        .boxed();

        let redacted = redact_sse_stream(stream, scrubber(&["partial-secret"]), 1024);
        let items: Vec<_> = redacted.collect().await;
        let body = items
            .into_iter()
            .map(|item| item.expect("stream chunk"))
            .fold(Vec::new(), |mut acc, chunk| {
                acc.extend_from_slice(&chunk);
                acc
            });
        let body = String::from_utf8(body).expect("utf-8");

        assert!(!body.contains("partial-secret"));
        assert!(body.contains(REDACTED));
    }
}
