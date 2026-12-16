//! Safe reconstruction of provider-supplied error objects.
//!
//! Provider error payloads can carry diagnostic text, arbitrary members or
//! non-string values. Native responses expose only a fixed public message and
//! allowlisted public codes; every other member is dropped.

use serde_json::{Map, Value};

/// Fixed replacement for untrusted provider diagnostics.
pub(crate) const SAFE_FAILED_MESSAGE: &str = "upstream provider reported a failed response";

/// Public fallback code for an unrecognized provider error code.
const FALLBACK_ERROR_CODE: &str = "upstream_error";

/// Public incomplete reasons that are safe to expose to native clients.
const ALLOWED_INCOMPLETE_REASONS: &[&str] = &["content_filter", "max_output_tokens"];

/// Public provider error codes that are safe to expose to native clients.
const ALLOWED_PROVIDER_CODES: &[&str] = &[
    "authentication_error",
    "content_policy_violation",
    "context_length_exceeded",
    "insufficient_quota",
    "invalid_api_key",
    "invalid_prompt",
    "invalid_request_error",
    "invalid_type",
    "invalid_value",
    "missing_required_parameter",
    "model_not_found",
    "not_found_error",
    "permission_error",
    "policy_blocked",
    "previous_response_not_found",
    "rate_limit_error",
    "rate_limit_exceeded",
    "server_error",
    "unsupported_value",
    "upstream_error",
];

/// Diagnostics withdrawn from a native envelope or terminal event.
#[derive(Default)]
pub(crate) struct SafeDiagnostics {
    top_error: Option<Value>,
    top_incomplete: Option<Value>,
    response_error: Option<Value>,
    response_incomplete: Option<Value>,
}

/// Removes provider diagnostics before policy evaluation and restoration.
pub(crate) fn withdraw_provider_diagnostics(value: &mut Value) -> SafeDiagnostics {
    let Some(object) = value.as_object_mut() else {
        return SafeDiagnostics::default();
    };
    let top_error = object.remove("error").map(sanitize_error);
    let top_incomplete = object
        .remove("incomplete_details")
        .map(sanitize_incomplete_details);
    let mut response_error = None;
    let mut response_incomplete = None;
    if let Some(Value::Object(response)) = object.get_mut("response") {
        response_error = response.remove("error").map(sanitize_error);
        response_incomplete = response
            .remove("incomplete_details")
            .map(sanitize_incomplete_details);
    }
    SafeDiagnostics { top_error, top_incomplete, response_error, response_incomplete }
}

/// Inserts only fixed or allowlisted diagnostics after output restoration.
pub(crate) fn reinsert_provider_diagnostics(value: &mut Value, diagnostics: SafeDiagnostics) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    if let Some(error) = diagnostics.top_error {
        object.insert("error".to_string(), error);
    }
    if let Some(details) = diagnostics.top_incomplete {
        object.insert("incomplete_details".to_string(), details);
    }
    if let Some(Value::Object(response)) = object.get_mut("response") {
        if let Some(error) = diagnostics.response_error {
            response.insert("error".to_string(), error);
        }
        if let Some(details) = diagnostics.response_incomplete {
            response.insert("incomplete_details".to_string(), details);
        }
    }
}

fn sanitize_incomplete_details(details: Value) -> Value {
    match details {
        Value::Null => Value::Null,
        Value::Object(fields) => {
            let mut rebuilt = Map::new();
            if let Some(reason) = fields
                .get("reason")
                .and_then(Value::as_str)
                .filter(|reason| ALLOWED_INCOMPLETE_REASONS.contains(reason))
            {
                rebuilt.insert("reason".to_string(), Value::String(reason.to_string()));
            }
            Value::Object(rebuilt)
        }
        _ => Value::Object(Map::new()),
    }
}

fn sanitize_error(error: Value) -> Value {
    match error {
        Value::Null => Value::Null,
        Value::Object(fields) => {
            let code = fields
                .get("code")
                .and_then(Value::as_str)
                .filter(|code| ALLOWED_PROVIDER_CODES.contains(code))
                .unwrap_or(FALLBACK_ERROR_CODE);
            let mut rebuilt = Map::new();
            rebuilt.insert("code".to_string(), Value::String(code.to_string()));
            rebuilt.insert(
                "message".to_string(),
                Value::String(SAFE_FAILED_MESSAGE.to_string()),
            );
            Value::Object(rebuilt)
        }
        _ => Value::String(SAFE_FAILED_MESSAGE.to_string()),
    }
}
