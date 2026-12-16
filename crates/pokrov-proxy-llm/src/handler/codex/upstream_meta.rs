//! Allow-listed upstream error and quota metadata for native Codex requests.
//!
//! Only fields with fixed semantics and simple syntax and a small set of
//! quota headers are forwarded. Every value is validated here, so arbitrary
//! provider text, diagnostics, credentials or headers can never reach the
//! client or logs.
//!
//! `UpstreamErrorMetadata` and `MetaValue` are public only because
//! `pokrov-api` consumes `LLMProxyError::upstream_meta()` across crates; every
//! value stored in them must come from these validation functions.

use http::HeaderMap;
use serde_json::{Map, Value};

use crate::redaction::SecretScrubber;

pub(crate) const MAX_ERROR_BODY_BYTES: usize = 8192;

const MAX_FORWARDED_HEADERS: usize = 32;
const MAX_HEADER_NAME_BYTES: usize = 64;
const MAX_NUMBER_VALUE: u64 = 1_000_000_000_000;
const MAX_MESSAGE_BYTES: usize = 200;
const MAX_TOKEN_BYTES: usize = 64;
const MAX_HEADER_TOKEN_BYTES: usize = 64;
const MAX_RETRY_AFTER_BYTES: usize = 7;
const CODEX_TOKEN_PREFIXES: [&str; 6] = [
    "x-codex-primary-",
    "x-codex-secondary-",
    "x-codex-credits-",
    "x-codex-additional-",
    "x-codex-code-review-",
    "x-codex-bengalfox-",
];

/// Validated value of one forwarded upstream error field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetaValue {
    /// Validated lowercase token or safe ASCII error message.
    Token(String),
    /// Validated bounded JSON integer.
    Number(u64),
}

/// Sanitized metadata collected from one native upstream error response.
#[derive(Debug, Clone)]
pub struct UpstreamErrorMetadata {
    /// Allow-listed fields in deterministic validation order.
    pub fields: Vec<(&'static str, MetaValue)>,
    /// Sanitized response headers collected before consuming the error body.
    pub headers: HeaderMap,
}

/// Extracts the allow-listed fields from one bounded provider error body.
///
/// The error object is preferred; without an error object only the top-level
/// `type` and `code` fallback fields are considered. Invalid JSON or an
/// oversized body yields no fields.
pub(crate) fn extract_error_fields(body: &[u8]) -> Vec<(&'static str, MetaValue)> {
    if body.len() > MAX_ERROR_BODY_BYTES {
        return Vec::new();
    }
    let Ok(Value::Object(root)) = serde_json::from_slice(body) else {
        return Vec::new();
    };
    let (object, top_level_only) = match root.get("error") {
        Some(Value::Object(error)) => (error, false),
        _ => (&root, true),
    };

    let mut fields = Vec::new();
    push_token(&mut fields, object, "type");
    push_token(&mut fields, object, "code");
    if top_level_only {
        return fields;
    }
    push_token(&mut fields, object, "plan_type");
    if let Some(message) = object.get("message").and_then(Value::as_str) {
        if is_message(message) {
            fields.push(("message", MetaValue::Token(message.to_string())));
        }
    }
    for name in ["resets_at", "resets_in_seconds", "limit_window_minutes"] {
        if let Some(number) = object.get(name).and_then(number_value) {
            fields.push((name, MetaValue::Number(number)));
        }
    }
    fields
}

/// Copies only allow-listed quota headers with validated values, excluding
/// any header name or value containing a known secret.
///
/// Names are matched case-insensitively and emitted in lowercase canonical
/// form. At most 32 headers are copied; everything else is dropped.
pub(crate) fn sanitize_response_headers(
    headers: &HeaderMap,
    scrubber: &SecretScrubber,
) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in headers {
        if out.len() >= MAX_FORWARDED_HEADERS {
            break;
        }
        let Some(kind) = header_kind(name.as_str()) else {
            continue;
        };
        if out.contains_key(name) || scrubber.contains_secret(name.as_str().as_bytes()) {
            continue;
        }
        let Ok(text) = value.to_str() else {
            continue;
        };
        if scrubber.contains_secret(text.as_bytes()) {
            continue;
        }
        let allowed = match kind {
            HeaderKind::RetryAfter => is_retry_after(text),
            HeaderKind::CodexToken => is_header_token(text),
        };
        if !allowed {
            continue;
        }
        // `HeaderMap` names are already lowercase canonical names, and the
        // ASCII checks above guarantee the original value remains valid.
        out.insert(name.clone(), value.clone());
    }
    out
}

/// Removes allow-listed error fields whose validated value contains a known
/// secret. Field names are fixed, so only values are compared; removed fields
/// are never replaced with placeholder tokens.
pub(crate) fn strip_secret_error_fields(
    fields: &mut Vec<(&'static str, MetaValue)>,
    scrubber: &SecretScrubber,
) {
    fields.retain(|(_, value)| match value {
        MetaValue::Token(token) => !scrubber.contains_secret(token.as_bytes()),
        MetaValue::Number(number) => !number_contains_secret(*number, scrubber),
    });
}

/// Compares a bounded metadata integer's decimal digits against known secrets
/// using a fixed stack buffer so traversal never allocates.
fn number_contains_secret(mut number: u64, scrubber: &SecretScrubber) -> bool {
    if number == 0 {
        return scrubber.contains_secret(b"0");
    }
    let mut buffer = [0u8; 20];
    let mut index = buffer.len();
    while number > 0 {
        index -= 1;
        buffer[index] = b'0' + (number % 10) as u8;
        number /= 10;
    }
    scrubber.contains_secret(&buffer[index..])
}

/// Returns the validated `type` token for metadata-only logging.
pub(crate) fn error_type_token<'a>(
    fields: &'a [(&'static str, MetaValue)],
) -> Option<&'a str> {
    fields.iter().find_map(|(name, value)| {
        if *name != "type" {
            return None;
        }
        match value {
            MetaValue::Token(token) => Some(token.as_str()),
            MetaValue::Number(_) => None,
        }
    })
}

fn push_token(
    fields: &mut Vec<(&'static str, MetaValue)>,
    object: &Map<String, Value>,
    name: &'static str,
) {
    if let Some(token) = object.get(name).and_then(Value::as_str) {
        if is_token(token) {
            fields.push((name, MetaValue::Token(token.to_string())));
        }
    }
}

fn is_token(value: &str) -> bool {
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() || value.len() > MAX_TOKEN_BYTES {
        return false;
    }
    bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

fn number_value(value: &Value) -> Option<u64> {
    let number = value.as_u64()?;
    (number <= MAX_NUMBER_VALUE).then_some(number)
}

fn is_message(value: &str) -> bool {
    if value.is_empty() || value.len() > MAX_MESSAGE_BYTES {
        return false;
    }
    value.bytes().all(|byte| {
        byte.is_ascii_alphabetic()
            || byte == b' '
            || matches!(
                byte,
                b'.' | b',' | b';' | b':' | b'!' | b'?' | b'\'' | b'(' | b')' | b'"'
            )
    })
}

enum HeaderKind {
    RetryAfter,
    CodexToken,
}

fn header_kind(name: &str) -> Option<HeaderKind> {
    if name.len() > MAX_HEADER_NAME_BYTES {
        return None;
    }
    match name {
        "retry-after" => Some(HeaderKind::RetryAfter),
        "x-codex-plan-type" | "x-codex-active-limit" | "x-codex-limit-reached" => {
            Some(HeaderKind::CodexToken)
        }
        _ if CODEX_TOKEN_PREFIXES.iter().any(|prefix| name.starts_with(prefix)) => {
            Some(HeaderKind::CodexToken)
        }
        _ => None,
    }
}

fn is_retry_after(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_RETRY_AFTER_BYTES
        && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_header_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_HEADER_TOKEN_BYTES
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
        })
}

#[cfg(test)]
#[path = "upstream_meta_tests.rs"]
mod tests;
