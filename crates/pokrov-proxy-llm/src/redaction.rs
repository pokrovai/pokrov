//! Exact-value secret redaction for JSON and SSE payloads.
//!
//! The scrubber holds resolved secret byte strings (`auth.api_key`, every
//! `auth.headers` value, and the selected request credential). It never parses
//! provider error shapes: buffered JSON and SSE `data` JSON are redacted at
//! decoded string values and object keys. Legacy buffered SSE keeps its
//! exact-byte fallback for non-JSON data; the live per-frame scrub leaves
//! malformed data byte-identical so output policy fails closed instead of
//! repairing it.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::Arc,
};

use serde_json::Value;

use crate::types::{CodexCredentials, RouteResolution};

/// Token written in place of every exact secret occurrence.
pub const REDACTED: &str = "[REDACTED]";

/// Secrets shorter than this are ignored: replacing a four-byte-or-shorter
/// value would corrupt ordinary payload text far more often than it protects a
/// real credential.
const MIN_SECRET_LEN: usize = 4;

/// Native Codex credentials are protocol-owned values, so every nonempty byte
/// string is exact-match sensitive even when the legacy floor would skip it.
const MIN_CODEX_SECRET_LEN: usize = 1;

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
        Self::from_secrets(secrets, MIN_SECRET_LEN)
    }

    /// Collects the native route's configuration-owned header values plus the
    /// request-scoped OAuth bearer and account identity.
    ///
    /// Unlike the legacy constructor, every nonempty value is retained so a
    /// short credential cannot survive native response scrubbing.
    pub fn for_codex(route: &RouteResolution, credentials: &CodexCredentials) -> Self {
        let header_values = route.upstream_headers.values().map(|value| value.as_bytes());
        Self::from_secrets(
            header_values
                .chain(std::iter::once(credentials.bearer().as_bytes()))
                .chain(credentials.account_id().map(|value| value.as_bytes()).into_iter()),
            MIN_CODEX_SECRET_LEN,
        )
    }

    fn from_secrets<I, S>(secrets: I, min_len: usize) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        let mut unique = BTreeSet::new();
        for secret in secrets {
            let bytes = secret.as_ref();
            if bytes.len() >= min_len {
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

    /// Longest prefix of `pending` that can be redacted and emitted without
    /// splitting or extending an exact secret match.
    ///
    /// A trailing suffix that could still grow into a secret, including a
    /// complete shorter secret that prefixes a longer one, is withheld. The
    /// returned length is always a valid UTF-8 boundary.
    pub fn safe_prefix_len(&self, pending: &str) -> usize {
        if self.secrets.is_empty() {
            return pending.len();
        }
        let bytes = pending.as_bytes();
        let max_secret = self.secrets.first().map_or(0, Vec::len);
        let mut index = 0usize;
        while index < bytes.len() {
            let remaining = &bytes[index..];
            if remaining.len() < max_secret && self.is_proper_prefix(remaining) {
                break;
            }
            if let Some(length) = self.match_len(remaining) {
                index += length;
                continue;
            }
            let step = pending[index..].chars().next().map_or(1, char::len_utf8);
            index += step;
        }
        floor_char_boundary(pending, index)
    }

    /// Whether `tail` is a non-empty strict prefix of any known secret.
    fn is_proper_prefix(&self, tail: &[u8]) -> bool {
        if tail.is_empty() {
            return false;
        }
        self.secrets
            .iter()
            .any(|secret| secret.len() > tail.len() && secret.starts_with(tail))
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

    pub(crate) fn contains_secret(&self, value: &[u8]) -> bool {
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

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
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
            // Each redacted base remembers the next suffix it should try, so a
            // run of colliding keys never restarts the search at `#2`.
            let mut next_suffix: BTreeMap<String, u32> = BTreeMap::new();
            for (key, item) in changed_keys {
                let base = scrubber.redact_str(&key).into_owned();
                let candidate = if !map.contains_key(&base) {
                    base
                } else {
                    let next = next_suffix.entry(base.clone()).or_insert(2);
                    loop {
                        let suffix = *next;
                        let candidate = format!("{base}#{suffix}");
                        *next = suffix.saturating_add(1);
                        if !map.contains_key(&candidate) {
                            break candidate;
                        }
                    }
                };
                map.insert(candidate, item);
                changed = true;
            }
            changed
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

mod sse;

pub use sse::{redact_sse_body, redact_sse_stream};
pub(crate) use sse::{scrub_sse_frame, INPUT_LIMIT_FRAME};

#[cfg(test)]
mod tests;
