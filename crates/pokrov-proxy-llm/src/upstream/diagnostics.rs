//! Bounded upstream diagnostics and error-summary extraction.
//!
//! Provider-controlled details are summarized only for routes that are safe
//! to log; redacted routes withhold content type, request ids and error text.

use serde_json::Value;

use crate::types::{RouteMatchKind, RouteResolution};

/// True when ordinary diagnostics must omit provider-controlled details:
/// wildcard routes forward a client-supplied model, routes with configured
/// secret-backed headers can have those values echoed back, and guarded
/// exchanges must keep guard-bearing payloads out of diagnostics entirely.
pub(crate) fn route_redacts_details(route: &RouteResolution) -> bool {
    route.match_kind == RouteMatchKind::Wildcard
        || !route.upstream_headers.is_empty()
        || route.guard_plan.is_some()
}

#[derive(Debug, Clone, Default)]
pub(super) struct UpstreamErrorSummary {
    pub(super) content_type: Option<String>,
    pub(super) request_id: Option<String>,
    pub(super) error_type: Option<String>,
    pub(super) error_code: Option<String>,
    pub(super) error_param: Option<String>,
    pub(super) error_message_present: bool,
    pub(super) error_message_len: Option<usize>,
    pub(super) top_level_keys: Vec<String>,
    pub(super) error_object_keys: Vec<String>,
    pub(super) body_bytes: usize,
    pub(super) body_format: &'static str,
    pub(super) response_read_error: Option<String>,
}

impl UpstreamErrorSummary {
    pub(super) fn from_headers(headers: &reqwest::header::HeaderMap) -> Self {
        Self {
            content_type: headers
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string),
            request_id: headers
                .get("x-request-id")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string),
            body_format: "unknown",
            ..Self::default()
        }
    }
}

pub(super) async fn summarize_upstream_error_response(
    response: reqwest::Response,
) -> UpstreamErrorSummary {
    let headers = response.headers().clone();
    let mut summary = UpstreamErrorSummary::from_headers(&headers);

    let body = match response.bytes().await {
        Ok(body) => body,
        Err(error) => {
            summary.response_read_error = Some(error.to_string());
            return summary;
        }
    };

    summary.body_bytes = body.len();
    if body.is_empty() {
        summary.body_format = "empty";
        return summary;
    }

    let parsed_json = serde_json::from_slice::<Value>(&body);
    let Ok(json) = parsed_json else {
        summary.body_format = "non_json";
        return summary;
    };
    summary.body_format = "json";

    let error_root = json.get("error").unwrap_or(&json);
    if let Value::Object(object) = &json {
        summary.top_level_keys = object.keys().cloned().collect();
    }
    if let Value::Object(object) = error_root {
        summary.error_object_keys = object.keys().cloned().collect();
    }

    summary.error_type = extract_string_field(error_root, &["type", "error_type", "reason"])
        .or_else(|| extract_string_field(&json, &["type", "error_type", "reason"]));
    summary.error_code = extract_string_or_number_field(error_root, &["code", "error_code"])
        .or_else(|| extract_string_or_number_field(&json, &["code", "error_code", "status"]));
    summary.error_param = extract_string_field(error_root, &["param", "error_param", "field"])
        .or_else(|| extract_string_field(&json, &["param", "error_param", "field"]));
    let message = extract_string_field(error_root, &["message", "error_description", "detail"])
        .or_else(|| extract_string_field(&json, &["message", "error_description", "detail"]));
    summary.error_message_present = message.is_some();
    summary.error_message_len = message.as_ref().map(|value| value.len());
    if summary.request_id.is_none() {
        summary.request_id = extract_string_field(&json, &["request_id", "id"]);
    }

    summary
}

fn extract_string_field(root: &Value, field_names: &[&str]) -> Option<String> {
    let Value::Object(object) = root else {
        return None;
    };

    for field in field_names {
        if let Some(Value::String(value)) = object.get(*field) {
            if !value.trim().is_empty() {
                return Some(value.clone());
            }
        }
    }

    None
}

fn extract_string_or_number_field(root: &Value, field_names: &[&str]) -> Option<String> {
    let Value::Object(object) = root else {
        return None;
    };

    for field in field_names {
        match object.get(*field) {
            Some(Value::String(value)) if !value.trim().is_empty() => return Some(value.clone()),
            Some(Value::Number(number)) => return Some(number.to_string()),
            _ => {}
        }
    }

    None
}
