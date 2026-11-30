//! Bounded SSE frame reader for the live sanitized Chat path.
//!
//! The reader owns the raw upstream byte stream and yields one complete SSE
//! frame at a time (blank-line delimiter included) or the clean unterminated
//! tail at EOF. One cumulative upstream byte budget is charged in wire order —
//! never per frame — and bytes beyond that budget are discarded only after any
//! complete frame that ended inside it has been returned. Admitted transport
//! bytes are copied once into an amortized buffer bounded by the cap; a
//! completed frame freezes that buffer without another copy, and an oversized
//! transport chunk is sliced to the remaining budget rather than copied whole
//! just to reject it.

use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use pokrov_core::rehydrate::event_boundary_end;

use crate::types::SseBodyStream;

/// One SSE frame returned by [`FrameReader::next_frame`].
pub(crate) struct SourceFrame {
    /// Frame bytes, including the blank-line delimiter when present.
    pub(crate) bytes: Bytes,
    /// Absolute byte offset where this frame starts in the upstream stream.
    pub(crate) start: usize,
    pub(crate) kind: SourceFrameKind,
    /// Wire bytes that precede `bytes` and complete the previous frame's
    /// delimiter (at most one LF). They are forwarded before the frame and are
    /// excluded from this frame's body, `start` and restoration-size input.
    pub(crate) continuation: Bytes,
}

impl std::fmt::Debug for SourceFrame {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SourceFrame")
            .field("bytes_len", &self.bytes.len())
            .field("start", &self.start)
            .field("kind", &self.kind)
            .field("continuation_len", &self.continuation.len())
            .finish()
    }
}

/// Whether a frame ended at a blank-line delimiter or at clean EOF.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceFrameKind {
    /// Delimited frame.
    Complete,
    /// Unterminated clean EOF tail; it must not be treated as dispatchable.
    CleanEofTail,
}

/// Frame-reader failure: transport failure or the cumulative input limit.
#[derive(Debug)]
pub(crate) enum FrameReadError {
    Transport(#[allow(dead_code)] reqwest::Error),
    InputLimit,
}

/// Pull-driven reader yielding one frame at a time.
pub(crate) struct FrameReader {
    source: SseBodyStream,
    max_input_bytes: usize,
    /// Unconsumed upstream bytes starting at absolute offset `consumed`.
    /// `BytesMut` keeps appends amortized; extracted frames freeze cheaply.
    pending: BytesMut,
    /// Bytes before this offset in `pending` are known to contain no boundary.
    scanned: usize,
    /// Absolute offset of `pending[0]` in the upstream stream.
    consumed: usize,
    /// LF that completes a delimiter whose last delivered byte was a lone CR.
    continuation: Bytes,
    /// The previous frame ended with CR; the next byte decides whether an LF
    /// belongs to that delimiter.
    awaiting_continuation: bool,
    /// Test-only count of bytes made available to the boundary scanner from
    /// the retained cursor; proves a later chunk does not rescan its prefix.
    #[cfg(test)]
    scanned_bytes: usize,
    /// Some upstream bytes were discarded because they exceeded the limit.
    limit_exceeded: bool,
    eof: bool,
    done: bool,
}

impl FrameReader {
    pub(crate) fn new(source: SseBodyStream, max_input_bytes: usize) -> Self {
        Self {
            source,
            max_input_bytes,
            pending: BytesMut::new(),
            scanned: 0,
            consumed: 0,
            continuation: Bytes::new(),
            awaiting_continuation: false,
            #[cfg(test)]
            scanned_bytes: 0,
            limit_exceeded: false,
            eof: false,
            done: false,
        }
    }

    /// Returns the next frame without polling for EOF unless a frame needs
    /// more transport bytes to complete (or the clean tail is returned).
    pub(crate) async fn next_frame(&mut self) -> Result<Option<SourceFrame>, FrameReadError> {
        loop {
            if self.done {
                return Ok(None);
            }
            if self.awaiting_continuation {
                if self.pending.is_empty() {
                    if self.eof {
                        self.awaiting_continuation = false;
                    }
                } else {
                    self.resolve_continuation();
                }
            }
            if let Some(frame) = self.take_complete_frame() {
                return Ok(Some(frame));
            }
            if self.limit_exceeded {
                self.done = true;
                return Err(FrameReadError::InputLimit);
            }
            if self.eof {
                self.done = true;
                if self.pending.is_empty() && self.continuation.is_empty() {
                    return Ok(None);
                }
                // An empty body with a continuation still forwards the
                // delimiter-completion byte in wire order.
                return Ok(Some(self.take_tail()));
            }
            match self.source.next().await {
                Some(Ok(chunk)) => self.absorb(chunk),
                Some(Err(error)) => {
                    self.done = true;
                    return Err(FrameReadError::Transport(error));
                }
                None => self.eof = true,
            }
        }
    }

    /// Returns the first delimited frame in `pending`, if any. Bytes before
    /// the trailing CR/LF run cannot start a future boundary, so a negative
    /// scan resumes there instead of re-scanning the whole buffer.
    fn take_complete_frame(&mut self) -> Option<SourceFrame> {
        if self.pending.is_empty() {
            return None;
        }
        #[cfg(test)]
        {
            self.scanned_bytes =
                self.scanned_bytes.saturating_add(self.pending.len().saturating_sub(self.scanned));
        }
        let Some(offset) = event_boundary_end(&self.pending[self.scanned..]) else {
            self.scanned = self.pending.len().saturating_sub(trailing_eol_len(&self.pending));
            return None;
        };
        let end = self.scanned + offset;
        let start = self.consumed;
        let bytes = self.pending.split_to(end).freeze();
        let continuation = std::mem::take(&mut self.continuation);
        let ends_with_cr = bytes.last() == Some(&b'\r');
        self.consumed = self.consumed.saturating_add(end);
        self.scanned = 0;
        self.awaiting_continuation = ends_with_cr;
        if ends_with_cr && !self.pending.is_empty() {
            self.resolve_continuation();
        }
        Some(SourceFrame { bytes, start, kind: SourceFrameKind::Complete, continuation })
    }

    /// Admits at most the remaining cumulative budget from `chunk`. Bytes past
    /// the budget are dropped while remembering that the upstream stream
    /// exceeded it, so frames ending inside the budget are still delivered.
    fn absorb(&mut self, chunk: Bytes) {
        if chunk.is_empty() {
            return;
        }
        let used = self.consumed.saturating_add(self.pending.len());
        let remaining = self.max_input_bytes.saturating_sub(used);
        if chunk.len() > remaining {
            self.limit_exceeded = true;
        }
        let take = chunk.len().min(remaining);
        if take == 0 {
            return;
        }
        if self.pending.len().checked_add(take).is_none() {
            self.limit_exceeded = true;
            return;
        }
        if self.pending.is_empty() {
            self.scanned = 0;
        }
        self.pending.extend_from_slice(&chunk[..take]);
    }

    fn take_tail(&mut self) -> SourceFrame {
        let bytes = std::mem::take(&mut self.pending).freeze();
        let start = self.consumed;
        self.consumed = self.consumed.saturating_add(bytes.len());
        self.scanned = 0;
        let continuation = std::mem::take(&mut self.continuation);
        SourceFrame { bytes, start, kind: SourceFrameKind::CleanEofTail, continuation }
    }

    /// Consumes the optional LF that completes a delimiter whose final
    /// delivered byte was a lone CR. It is charged to the stream offset and
    /// kept for the next frame; it never enters that frame's body or scan.
    fn resolve_continuation(&mut self) {
        debug_assert!(self.awaiting_continuation);
        if self.pending.first() == Some(&b'\n') {
            let byte = self.pending.split_to(1).freeze();
            self.consumed = self.consumed.saturating_add(byte.len());
            self.continuation = byte;
            self.scanned = 0;
        }
        self.awaiting_continuation = false;
    }
}

/// Length of the trailing run of CR/LF bytes, which may still grow into a
/// delimiter when more transport bytes arrive.
fn trailing_eol_len(bytes: &[u8]) -> usize {
    bytes.iter().rev().take_while(|byte| matches!(byte, b'\r' | b'\n')).count()
}

#[cfg(test)]
mod tests;
