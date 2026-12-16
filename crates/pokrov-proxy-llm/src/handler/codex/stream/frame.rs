//! Bounded native SSE frame parsing and encoding.

use std::io::{self, Write};

use bytes::Bytes;
use serde_json::{Map, Value};

use crate::stream::{SourceFrame, SourceFrameKind};

use super::{staging_output_cap, NativeStreamFailure, NativeStreamObservations};

/// One parsed native SSE application event.
pub(crate) struct NativeFrame {
    value: Value,
    event_type: String,
    event_named: bool,
    sequence_number: Option<u64>,
    source_start: usize,
    source_kind: SourceFrameKind,
    source_bytes: usize,
    continuation: Bytes,
}

impl NativeFrame {
    /// Parses one complete SSE frame into a JSON event object.
    ///
    /// Control-only frames return `Ok(None)`. Comments, unknown control lines
    /// and raw `data:` bytes are never retained. Malformed application data or
    /// an unterminated application tail is a controlled failure.
    pub(crate) fn parse(frame: SourceFrame) -> Result<Option<Self>, NativeStreamFailure> {
        let SourceFrame { bytes, start, kind, continuation } = frame;
        let source_bytes = bytes.len();
        let Ok(text) = std::str::from_utf8(&bytes) else {
            return Err(NativeStreamFailure::invalid_frame());
        };
        let content = if start == 0 {
            text.strip_prefix('\u{feff}').unwrap_or(text)
        } else {
            text
        };

        let mut data = String::new();
        let mut saw_data = false;
        let mut event_name: Option<&str> = None;
        let mut offset = 0usize;
        let raw = content.as_bytes();
        while offset < raw.len() {
            let mut end = offset;
            while end < raw.len() && raw[end] != b'\n' && raw[end] != b'\r' {
                end += 1;
            }
            let line = &content[offset..end];
            offset = if end < raw.len() && raw[end] == b'\r' && raw.get(end + 1) == Some(&b'\n') {
                end + 2
            } else {
                end + 1
            };
            if line.is_empty() {
                break;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = match line.split_once(':') {
                Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
                None => (line, ""),
            };
            match field {
                "data" => {
                    saw_data = true;
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(value);
                }
                "event" if !value.is_empty() => {
                    if event_name.is_some_and(|existing| existing != value) {
                        return Err(NativeStreamFailure::invalid_frame());
                    }
                    event_name = Some(value);
                }
                _ => {}
            }
        }

        if !saw_data || data.trim().is_empty() {
            return Ok(None);
        }
        if kind == SourceFrameKind::CleanEofTail || data.trim() == "[DONE]" {
            return Err(NativeStreamFailure::invalid_frame());
        }
        let value: Value = serde_json::from_str(&data)
            .map_err(|_| NativeStreamFailure::invalid_frame())?;
        let object = value.as_object().ok_or_else(NativeStreamFailure::invalid_frame)?;
        let event_type = event_type_of(object)?.to_string();
        if event_name.is_some_and(|name| name != event_type) {
            return Err(NativeStreamFailure::invalid_frame());
        }
        let sequence_number = match object.get("sequence_number") {
            None => None,
            Some(number) => Some(number.as_u64().ok_or_else(NativeStreamFailure::invalid_frame)?),
        };
        let event_named = event_name.is_some();
        Ok(Some(Self {
            value,
            event_type,
            event_named,
            sequence_number,
            source_start: start,
            source_kind: kind,
            source_bytes,
            continuation,
        }))
    }

    pub(crate) fn event_type(&self) -> &str {
        &self.event_type
    }

    #[cfg(test)]
    pub(crate) fn event_named(&self) -> bool {
        self.event_named
    }

    pub(crate) fn sequence_number(&self) -> Option<u64> {
        self.sequence_number
    }

    /// Admitted source byte count that bounds this frame's rendered output.
    pub(crate) fn source_bytes(&self) -> usize {
        self.source_bytes
    }

    pub(crate) fn value(&self) -> &Value {
        &self.value
    }

    pub(crate) fn value_mut(&mut self) -> &mut Value {
        &mut self.value
    }

    /// Replaces the event payload while preserving its native identity.
    pub(crate) fn set_value(&mut self, value: Value) -> Result<(), NativeStreamFailure> {
        let object = value.as_object().ok_or_else(NativeStreamFailure::invalid_frame)?;
        if event_type_of(object)? != self.event_type {
            return Err(NativeStreamFailure::invalid_frame());
        }
        self.value = value;
        Ok(())
    }

    /// Approximate retained size charged against bounded pending state.
    pub(crate) fn retained_bytes(&self) -> usize {
        self.value.to_string().len().saturating_add(self.continuation.len())
    }

    /// Encodes this event with a bounded rendered-output budget, never above
    /// the staging convention for its admitted source frame.
    pub(crate) fn encode(&self, max_bytes: usize) -> Result<Bytes, NativeStreamFailure> {
        let staging = staging_output_cap(self.source_bytes)
            .ok_or_else(|| NativeStreamFailure::input_limit(NativeStreamObservations::default()))?;
        let max_bytes = max_bytes.min(staging);
        let prefix = if self.event_named {
            format!("event: {}\ndata: ", self.event_type)
        } else {
            "data: ".to_string()
        };
        let fixed = prefix.len().saturating_add(2);
        if fixed > max_bytes {
            return Err(NativeStreamFailure::input_limit(NativeStreamObservations::default()));
        }
        let mut out = Vec::new();
        out.try_reserve(max_bytes.min(4096))
            .map_err(|_| NativeStreamFailure::input_limit(NativeStreamObservations::default()))?;
        out.extend_from_slice(prefix.as_bytes());
        let mut writer = LimitedWriter {
            out: &mut out,
            remaining: max_bytes - fixed,
            limit_hit: false,
        };
        let result = serde_json::to_writer(&mut writer, &self.value);
        if writer.limit_hit {
            return Err(NativeStreamFailure::input_limit(NativeStreamObservations::default()));
        }
        result.map_err(|_| NativeStreamFailure::invalid_frame())?;
        out.extend_from_slice(b"\n\n");
        Ok(Bytes::from(out))
    }
}

impl std::fmt::Debug for NativeFrame {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativeFrame")
            .field("type", &self.event_type)
            .field("event_named", &self.event_named)
            .field("source_start", &self.source_start)
            .field("source_kind", &self.source_kind)
            .field("value_len", &self.value.to_string().len())
            .finish()
    }
}

fn event_type_of(object: &Map<String, Value>) -> Result<&str, NativeStreamFailure> {
    object
        .get("type")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(NativeStreamFailure::invalid_frame)
}

struct LimitedWriter<'a> {
    out: &'a mut Vec<u8>,
    remaining: usize,
    limit_hit: bool,
}

impl Write for LimitedWriter<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if buffer.len() > self.remaining {
            self.limit_hit = true;
            return Err(io::Error::other("rendered output limit"));
        }
        if self.out.try_reserve(buffer.len()).is_err() {
            self.limit_hit = true;
            return Err(io::Error::other("rendered output capacity"));
        }
        self.out.extend_from_slice(buffer);
        self.remaining -= buffer.len();
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
