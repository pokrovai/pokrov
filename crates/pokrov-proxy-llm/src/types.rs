use std::{borrow::Cow, collections::BTreeMap, sync::Arc};

use bytes::Bytes;
use futures_util::stream::BoxStream;
use http::{HeaderMap, HeaderValue, StatusCode};
use pokrov_config::{model::GuardCarrier, UpstreamAuthMode};
use pokrov_core::types::PolicyAction;
use serde::Serialize;
use serde_json::Value;

use crate::guards::CompiledGuardPlan;

pub const CHAT_COMPLETIONS_UPSTREAM_PATH: &str = "/chat/completions";
pub const ALLOWED_ROLES: [&str; 5] = ["system", "developer", "user", "assistant", "tool"];
pub const RESPONSES_ENDPOINT: &str = "/v1/responses";

const CODEX_RESPONSES_PATH: &str = "/backend-api/codex/responses";
const CODEX_COMPACT_PATH: &str = "/backend-api/codex/responses/compact";

/// Native Codex Responses operation selected by the inbound route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexEndpoint {
    Responses,
    Compact,
}

impl CodexEndpoint {
    /// Returns the exact inbound HTTP route path for this operation.
    pub fn path(self) -> &'static str {
        match self {
            Self::Responses => CODEX_RESPONSES_PATH,
            Self::Compact => CODEX_COMPACT_PATH,
        }
    }

    /// Composes the configured provider upstream path for this operation.
    ///
    /// Ordinary responses reuse the configured path without allocating;
    /// compact requests append the fixed `/compact` suffix.
    pub fn upstream_path<'a>(self, configured: &'a str) -> Cow<'a, str> {
        match self {
            Self::Responses => Cow::Borrowed(configured),
            Self::Compact => Cow::Owned(format!("{configured}/compact")),
        }
    }
}

/// Request-scoped native Codex credentials.
///
/// The account header is marked sensitive at construction, and the type
/// intentionally implements neither `Debug` nor `Serialize` so credential
/// material cannot enter logs or audit records.
pub struct CodexCredentials {
    bearer: String,
    account_id: Option<HeaderValue>,
}

impl CodexCredentials {
    /// Creates request-owned credentials and marks the account header
    /// sensitive.
    pub fn new(bearer: String, mut account_id: HeaderValue) -> Self {
        account_id.set_sensitive(true);
        Self { bearer, account_id: Some(account_id) }
    }

    /// Creates configured static credentials without an account identity.
    /// Only the proxy constructs configured credentials.
    pub(crate) fn from_static_key(bearer: String) -> Self {
        Self { bearer, account_id: None }
    }

    /// Returns the selected bearer token, either request OAuth or a configured
    /// static key.
    pub(crate) fn bearer(&self) -> &str {
        &self.bearer
    }

    /// Returns the validated, sensitive account identity header value when the
    /// credentials came from a request.
    pub(crate) fn account_id(&self) -> Option<&HeaderValue> {
        self.account_id.as_ref()
    }
}

/// Request-scoped native Codex authentication selection.
///
/// `Static` selects the configured key of the resolved static provider; the
/// passthrough variant carries request-owned credentials. The type
/// intentionally implements neither `Debug` nor `Serialize` so credential
/// material cannot enter logs or audit records.
pub enum CodexRequestAuth {
    Static,
    Passthrough(CodexCredentials),
}

#[derive(Debug, Clone)]
pub struct LLMRequestEnvelope {
    pub request_id: String,
    pub model: String,
    pub messages: Vec<LLMMessage>,
    pub stream: bool,
    pub profile_hint: Option<String>,
    pub metadata_tags: BTreeMap<String, String>,
    pub original_payload: Value,
}

#[derive(Debug, Clone)]
pub struct ResponsesCompatibilityRequest {
    pub model: String,
    pub input: Value,
    pub stream: bool,
    pub metadata: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct ResponsesCompatibilityOutputItem {
    pub output_type: &'static str,
    pub role: String,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct LLMMessage {
    pub role: String,
    pub content: MessageContent,
    pub name: Option<String>,
}

#[derive(Debug, Clone)]
pub enum MessageContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

#[derive(Debug, Clone)]
pub struct ContentBlock {
    pub block_type: String,
    pub text: Option<String>,
    pub json: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteMatchKind {
    Canonical,
    Alias,
    Wildcard,
}

#[derive(Debug, Clone)]
pub struct RouteResolution {
    pub provider_id: String,
    pub provider_profile_id: Option<String>,
    pub base_url: String,
    pub effective_upstream_path: String,
    /// Whether the provider serves only the native Codex passthrough routes.
    pub codex_passthrough: bool,
    /// Provider-scoped override of the global upstream authentication mode.
    pub upstream_auth_mode: Option<UpstreamAuthMode>,
    pub canonical_model: String,
    pub match_kind: RouteMatchKind,
    pub matched_pattern: Option<String>,
    pub api_key: Option<String>,
    pub upstream_headers: Arc<HeaderMap>,
    pub timeout_ms: u64,
    pub retry_budget: u8,
    pub output_sanitization: bool,
    /// Effective carrier even when no guard plan is compiled for the route.
    pub guard_carrier: GuardCarrier,
    /// Immutable plan; `None` keeps the route guard-free.
    pub guard_plan: Option<Arc<CompiledGuardPlan>>,
    pub stream_sanitization_max_buffer_bytes: usize,
}

impl RouteResolution {
    /// Resolves the provider-scoped upstream auth mode against the global default.
    pub fn effective_auth_mode(&self, global: UpstreamAuthMode) -> UpstreamAuthMode {
        self.upstream_auth_mode.unwrap_or(global)
    }
}

#[derive(Debug, Clone)]
pub struct UpstreamRequestContext {
    pub request_id: String,
    pub provider_id: String,
    pub endpoint: String,
    pub timeout_ms: u64,
    pub stream: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamCredentialOrigin {
    Config,
    Request,
}

#[derive(Debug, Clone)]
pub struct SelectedUpstreamCredential {
    pub token: String,
    pub origin: UpstreamCredentialOrigin,
}

#[derive(Debug, Clone, Serialize)]
pub struct AuthAuditMetadata {
    pub auth_mode: UpstreamAuthMode,
    pub credential_origin: UpstreamCredentialOrigin,
}

#[derive(Debug, Clone, Serialize)]
pub struct LLMResponseMetadata {
    pub profile: String,
    pub sanitized_input: bool,
    pub sanitized_output: bool,
    pub action: PolicyAction,
    pub rule_hits: u32,
    pub estimated_token_units: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_token_units: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

pub enum LLMProxyBody {
    Json(Value),
    Sse(String),
    SseStream(SseBodyStream),
}

pub struct LLMProxyResponse {
    pub request_id: String,
    pub status: StatusCode,
    /// Sanitized forwarded headers; empty unless a native handler populated it.
    pub headers: HeaderMap,
    pub body: LLMProxyBody,
}

#[derive(Debug, Clone)]
pub struct UpstreamJsonResponse {
    pub status: StatusCode,
    pub body: Value,
}

pub type SseBodyStream = BoxStream<'static, Result<Bytes, reqwest::Error>>;

#[derive(Debug)]
pub struct UpstreamStreamResponse {
    pub status: StatusCode,
    pub body: reqwest::Response,
}
