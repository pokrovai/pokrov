use axum::{
    http::{header::HeaderName, HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
    Json,
};
use pokrov_config::model::ResponseMetadataMode;
use pokrov_proxy_llm::{
    errors::{LLMErrorCode, LLMProxyError},
    handler::codex::upstream_meta::MetaValue,
};
use pokrov_proxy_mcp::errors::McpProxyError;
use tracing::warn;

use crate::app::RateLimitDecision;

const RETRY_AFTER: HeaderName = HeaderName::from_static("retry-after");
const X_RATE_LIMIT_LIMIT: HeaderName = HeaderName::from_static("x-ratelimit-limit");
const X_RATE_LIMIT_REMAINING: HeaderName = HeaderName::from_static("x-ratelimit-remaining");
const X_RATE_LIMIT_RESET: HeaderName = HeaderName::from_static("x-ratelimit-reset");

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub request_id: String,
    pub allowed: Option<bool>,
    pub details: Option<serde_json::Value>,
    pub rate_limit: Option<RateLimitDecision>,
    pub response_metadata_mode: ResponseMetadataMode,
    pub upstream_fields: Vec<(&'static str, MetaValue)>,
    pub upstream_headers: HeaderMap,
}

impl ApiError {
    fn new(
        status: StatusCode,
        code: &'static str,
        request_id: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            request_id: request_id.into(),
            allowed: None,
            details: None,
            rate_limit: None,
            response_metadata_mode: ResponseMetadataMode::Enabled,
            upstream_fields: Vec::new(),
            upstream_headers: HeaderMap::new(),
        }
    }

    pub fn invalid_request(request_id: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", request_id, message)
    }

    pub fn unsupported_request_subset(
        request_id: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "unsupported_request_subset", request_id, message)
    }

    pub fn unauthorized(request_id: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", request_id, message)
    }

    pub fn gateway_unauthorized(request_id: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "gateway_unauthorized",
            request_id,
            "Client is not authorized to use Pokrov gateway",
        )
    }

    pub fn upstream_credential_missing(request_id: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "upstream_credential_missing",
            request_id,
            "Upstream provider credential is required for passthrough mode",
        )
    }

    pub fn passthrough_requires_api_key_gateway_auth(request_id: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "passthrough_requires_api_key_gateway_auth",
            request_id,
            "Passthrough mode requires gateway auth via X-Pokrov-Api-Key",
        )
    }

    pub fn upstream_credential_invalid(request_id: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "upstream_credential_invalid",
            request_id,
            "Upstream provider credential is invalid",
        )
    }

    pub fn responses_stream_terminated(request_id: impl Into<String>) -> Self {
        Self::new(
            StatusCode::BAD_GATEWAY,
            "upstream_error",
            request_id,
            "responses stream terminated due to upstream stream error",
        )
    }

    pub fn payload_too_large(request_id: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, "invalid_request", request_id, message)
    }

    pub fn invalid_profile(request_id: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_profile", request_id, message)
    }

    pub fn internal(request_id: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", request_id, message)
    }

    pub fn rate_limit_exceeded(request_id: impl Into<String>, decision: RateLimitDecision) -> Self {
        let mut error = Self::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_exceeded",
            request_id,
            "Request rejected by rate-limit policy",
        );
        error.rate_limit = Some(decision);
        error
    }

    pub fn runtime_not_ready(request_id: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "runtime_not_ready", request_id, message)
    }

    pub fn from_llm_proxy(error: LLMProxyError) -> Self {
        warn!(
            component = "api",
            action = "llm_proxy_error",
            request_id = %error.request_id(),
            error_code = error.code().as_str(),
            status = %error.status_code(),
            provider_id = ?error.provider_id(),
            upstream_status = ?error.upstream_status(),
            error = %error,
            "llm proxy request failed"
        );

        Self::new(
            error.status_code(),
            error.code().as_str(),
            error.request_id().to_string(),
            error.message(),
        )
    }

    pub fn from_llm_proxy_for_responses(error: LLMProxyError) -> Self {
        let mut mapped = Self::from_llm_proxy(error);
        if mapped.code == "invalid_request" && mapped.message.contains("minimal responses subset") {
            mapped.code = "unsupported_request_subset";
        }
        mapped
    }

    /// Maps native Codex proxy failures without formatting provider
    /// diagnostics or unmatched client model text into logs or responses.
    pub fn from_llm_proxy_for_codex(error: LLMProxyError) -> Self {
        let unsupported = matches!(
            &error,
            LLMProxyError::InvalidRequest { message, .. }
                if message.contains("does not support active prompt guards")
                    || message.contains("minimal responses subset")
        );
        let status = match error.code() {
            LLMErrorCode::UpstreamError
                if matches!(error.upstream_status(), Some(401 | 403 | 429)) =>
            {
                error
                    .upstream_status()
                    .and_then(|status| StatusCode::from_u16(status).ok())
                    .unwrap_or(StatusCode::BAD_GATEWAY)
            }
            _ => error.status_code(),
        };
        let (code, message) = match error.code() {
            LLMErrorCode::InvalidRequest if unsupported => (
                "unsupported_request_subset",
                "request uses an unsupported native Codex subset",
            ),
            LLMErrorCode::InvalidRequest => ("invalid_request", "invalid native Codex request"),
            LLMErrorCode::Unauthorized => ("unauthorized", "client is not authorized"),
            LLMErrorCode::PolicyBlocked => ("policy_blocked", "Request blocked by policy"),
            LLMErrorCode::ModelNotRouted => (
                "model_not_routed",
                "requested model is not routed to a configured provider",
            ),
            LLMErrorCode::AliasConflict => ("alias_conflict", "provider route alias conflict"),
            LLMErrorCode::UpstreamError => ("upstream_error", "upstream request failed"),
            LLMErrorCode::UpstreamUnavailable => {
                ("upstream_unavailable", "upstream provider is unavailable")
            }
        };
        let (upstream_fields, upstream_headers) = match error.upstream_meta() {
            Some(meta) => (meta.fields.clone(), meta.headers.clone()),
            None => (Vec::new(), HeaderMap::new()),
        };
        warn!(
            component = "api",
            action = "llm_proxy_error",
            request_id = %error.request_id(),
            error_code = error.code().as_str(),
            status = %status.as_u16(),
            provider_id = ?error.provider_id(),
            upstream_status = ?error.upstream_status(),
            "native codex proxy request failed"
        );
        let mut mapped = Self::new(status, code, error.request_id().to_string(), message);
        mapped.upstream_fields = upstream_fields;
        mapped.upstream_headers = upstream_headers;
        mapped
    }

    pub fn from_mcp_proxy(error: McpProxyError) -> Self {
        warn!(
            component = "api",
            action = "mcp_proxy_error",
            request_id = %error.request_id(),
            error_code = error.code().as_str(),
            status = %error.status_code(),
            upstream_status = ?error.upstream_status(),
            error = %error,
            "mcp proxy request failed"
        );

        let mut mapped = Self::new(
            error.status_code(),
            error.code().as_str(),
            error.request_id().to_string(),
            error.message(),
        );
        mapped.allowed = Some(false);
        mapped.details = error.details().and_then(|details| serde_json::to_value(details).ok());
        mapped
    }

    pub fn with_response_metadata_mode(mut self, mode: ResponseMetadataMode) -> Self {
        self.response_metadata_mode = mode;
        self
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> axum::response::Response {
        let mut payload = serde_json::Map::from_iter([(
            "request_id".to_string(),
            serde_json::Value::String(self.request_id),
        )]);

        if let Some(allowed) = self.allowed {
            payload.insert("allowed".to_string(), serde_json::Value::Bool(allowed));
        }

        let mut error = serde_json::Map::from_iter([
            ("code".to_string(), serde_json::Value::String(self.code.to_string())),
            ("message".to_string(), serde_json::Value::String(self.message)),
        ]);

        if let Some(details) = self.details {
            error.insert("details".to_string(), details);
        }

        // Forwarded provider fields are siblings of code/message; only the
        // upstream-error path may replace the generic code and message.
        let replace_generic = self.code == "upstream_error";
        for (name, value) in self.upstream_fields {
            if matches!(name, "code" | "message") && !replace_generic {
                continue;
            }
            let forwarded = match value {
                MetaValue::Token(token) => serde_json::Value::String(token),
                MetaValue::Number(number) => serde_json::Value::Number(number.into()),
            };
            error.insert(name.to_string(), forwarded);
        }

        payload.insert("error".to_string(), serde_json::Value::Object(error));

        if self.response_metadata_mode == ResponseMetadataMode::Enabled {
            payload.insert(
                "pokrov".to_string(),
                serde_json::json!({
                    "error_code": self.code,
                }),
            );
        }

        if let Some(rate_limit) = self.rate_limit {
            payload.insert(
                "retry_after_ms".to_string(),
                serde_json::Value::Number(rate_limit.retry_after_ms.into()),
            );
            payload.insert("limit".to_string(), serde_json::Value::Number(rate_limit.limit.into()));
            payload.insert(
                "remaining".to_string(),
                serde_json::Value::Number(rate_limit.remaining.into()),
            );
            payload.insert(
                "reset_at".to_string(),
                serde_json::Value::Number(rate_limit.reset_at_unix_ms.into()),
            );
        }

        let mut response = (self.status, Json(serde_json::Value::Object(payload))).into_response();
        let has_rate_limit_retry_after = self.rate_limit.is_some();
        if let Some(rate_limit) = self.rate_limit {
            let retry_after_seconds = retry_after_header_seconds(rate_limit.retry_after_ms);
            if let Ok(value) = HeaderValue::from_str(&retry_after_seconds.to_string()) {
                response.headers_mut().insert(RETRY_AFTER, value);
            }
            if let Ok(value) = HeaderValue::from_str(&rate_limit.limit.to_string()) {
                response.headers_mut().insert(X_RATE_LIMIT_LIMIT, value);
            }
            if let Ok(value) = HeaderValue::from_str(&rate_limit.remaining.to_string()) {
                response.headers_mut().insert(X_RATE_LIMIT_REMAINING, value);
            }
            let reset_seconds = reset_header_seconds(rate_limit.reset_at_unix_ms);
            if let Ok(value) = HeaderValue::from_str(&reset_seconds.to_string()) {
                response.headers_mut().insert(X_RATE_LIMIT_RESET, value);
            }
        }
        for (name, value) in &self.upstream_headers {
            if *name == RETRY_AFTER && has_rate_limit_retry_after {
                continue;
            }
            response.headers_mut().insert(name.clone(), value.clone());
        }

        response
    }
}

fn retry_after_header_seconds(retry_after_ms: u64) -> u64 {
    (retry_after_ms.saturating_add(999) / 1000).max(1)
}

fn reset_header_seconds(reset_at_unix_ms: u64) -> u64 {
    reset_at_unix_ms / 1000
}

#[cfg(test)]
mod tests {
    use axum::{
        http::{HeaderMap, HeaderValue},
        response::IntoResponse,
    };
    use pokrov_config::{
        model::ResponseMetadataMode,
        rate_limit::RateLimitEnforcementMode,
    };
    use pokrov_proxy_llm::{
        errors::LLMProxyError,
        handler::codex::upstream_meta::{MetaValue, UpstreamErrorMetadata},
    };
    use serde_json::Value;

    use crate::app::{RateLimitDecision, RateLimitReason};

    use super::{retry_after_header_seconds, ApiError, RETRY_AFTER, X_RATE_LIMIT_RESET};

    async fn response_json(response: axum::response::Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("error body");
        serde_json::from_slice(&bytes).expect("json error")
    }

    fn metadata(
        fields: Vec<(&'static str, MetaValue)>,
        headers: &[(&'static str, &'static str)],
    ) -> UpstreamErrorMetadata {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.insert(
                axum::http::HeaderName::from_bytes(name.as_bytes()).expect("name"),
                HeaderValue::from_str(value).expect("value"),
            );
        }
        UpstreamErrorMetadata { fields, headers: map }
    }

    #[tokio::test]
    async fn codex_upstream_error_forwards_validated_fields_and_headers() {
        let mut error = LLMProxyError::upstream_error_with_status(
            "req-1",
            Some("corporate".to_string()),
            Some(429),
            "provider detail",
        );
        if let LLMProxyError::UpstreamError { upstream_meta, .. } = &mut error {
            *upstream_meta = Some(Box::new(metadata(
                vec![
                    ("type", MetaValue::Token("usage_limit_reached".to_string())),
                    ("code", MetaValue::Token("provider_code".to_string())),
                    ("message", MetaValue::Token("Provider message".to_string())),
                    ("resets_at", MetaValue::Number(1797429612)),
                ],
                &[("retry-after", "12"), ("x-codex-plan-type", "plus")],
            )));
        }
        let response = ApiError::from_llm_proxy_for_codex(error).into_response();
        assert_eq!(response.headers().get(RETRY_AFTER).unwrap(), "12");
        assert_eq!(response.headers().get("x-codex-plan-type").unwrap(), "plus");
        let body = response_json(response).await;
        assert_eq!(body["error"]["code"], "provider_code");
        assert_eq!(body["error"]["message"], "Provider message");
        assert_eq!(body["error"]["type"], "usage_limit_reached");
        assert_eq!(body["error"]["resets_at"], 1797429612);
        assert_eq!(body["pokrov"]["error_code"], "upstream_error");
    }

    #[tokio::test]
    async fn codex_forwarded_fields_keep_generic_code_for_non_upstream_errors() {
        let mut error = ApiError::invalid_request("req-2", "safe message");
        error.upstream_fields = vec![
            ("code", MetaValue::Token("provider_code".to_string())),
            ("message", MetaValue::Token("Provider message".to_string())),
            ("type", MetaValue::Token("provider_type".to_string())),
        ];
        error.response_metadata_mode = ResponseMetadataMode::Suppressed;
        let body = response_json(error.into_response()).await;
        assert_eq!(body["error"]["code"], "invalid_request");
        assert_eq!(body["error"]["message"], "safe message");
        assert_eq!(body["error"]["type"], "provider_type");
        assert!(body.get("pokrov").is_none());
    }

    #[tokio::test]
    async fn rate_limit_retry_after_wins_over_forwarded_retry_after() {
        let decision = RateLimitDecision {
            allowed: false,
            reason: RateLimitReason::RequestBudgetExhausted,
            retry_after_ms: 1500,
            limit: 10,
            remaining: 0,
            reset_at_unix_ms: 1_700_000_000_000,
            enforcement_mode: RateLimitEnforcementMode::Enforce,
        };
        let mut error = ApiError::rate_limit_exceeded("req-3", decision);
        error.upstream_headers.insert(RETRY_AFTER, HeaderValue::from_static("99"));
        error.upstream_headers.insert("x-codex-plan-type", HeaderValue::from_static("plus"));
        let response = error.into_response();
        assert_eq!(response.headers().get(RETRY_AFTER).unwrap(), "2");
        assert_eq!(response.headers().get("x-codex-plan-type").unwrap(), "plus");
        let body = response_json(response).await;
        assert_eq!(body["error"]["code"], "rate_limit_exceeded");
    }

    #[test]
    fn retry_after_seconds_uses_ceiling_rounding() {
        assert_eq!(retry_after_header_seconds(0), 1);
        assert_eq!(retry_after_header_seconds(1), 1);
        assert_eq!(retry_after_header_seconds(1000), 1);
        assert_eq!(retry_after_header_seconds(1500), 2);
    }

    #[test]
    fn rate_limit_response_headers_use_ceiling_retry_after_seconds() {
        let decision = RateLimitDecision {
            allowed: false,
            reason: RateLimitReason::RequestBudgetExhausted,
            retry_after_ms: 1500,
            limit: 10,
            remaining: 0,
            reset_at_unix_ms: 1_700_000_000_000,
            enforcement_mode: RateLimitEnforcementMode::Enforce,
        };

        let response = ApiError::rate_limit_exceeded("request-1", decision).into_response();
        let header = response.headers().get(RETRY_AFTER).and_then(|value| value.to_str().ok());
        let reset_header =
            response.headers().get(X_RATE_LIMIT_RESET).and_then(|value| value.to_str().ok());

        assert_eq!(header, Some("2"));
        assert_eq!(reset_header, Some("1700000000"));
    }
}
