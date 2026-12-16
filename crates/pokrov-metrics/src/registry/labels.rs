pub(super) fn constrain_route(route: &str) -> &str {
    match route {
        "/health" => "/health",
        "/ready" => "/ready",
        "/metrics" => "/metrics",
        "/v1/sanitize/evaluate" => "/v1/sanitize/evaluate",
        "/v1/chat/completions" => "/v1/chat/completions",
        "/v1/models" => "/v1/models",
        "/v1/responses" => "/v1/responses",
        "/backend-api/codex/responses" => "/backend-api/codex/responses",
        "/backend-api/codex/responses/compact" => "/backend-api/codex/responses/compact",
        "/v1/mcp/tool-call" => "/v1/mcp/tool-call",
        "/v1/mcp/tools/{toolName}/invoke" => "/v1/mcp/tools/{toolName}/invoke",
        _ => "other",
    }
}

pub(super) fn constrain_path_class(path_class: &str) -> &str {
    match path_class {
        "runtime" | "sanitization" | "llm" | "mcp" => path_class,
        _ => "other",
    }
}

pub(super) fn constrain_decision(decision: &str) -> &str {
    match decision {
        "allowed" | "masked" | "redacted" | "blocked" | "errored" => decision,
        _ => "errored",
    }
}

pub(super) fn constrain_rate_limit_decision(decision: &str) -> &str {
    match decision {
        "blocked" | "dry_run" => decision,
        _ => "blocked",
    }
}

pub(super) fn constrain_limit_kind(kind: &str) -> &str {
    match kind {
        "requests" | "token_units" => kind,
        _ => "requests",
    }
}

pub(super) fn constrain_profile(profile: &str) -> &str {
    match profile {
        "minimal" | "strict" | "custom" => profile,
        _ => "custom",
    }
}

pub(super) fn constrain_block_reason(reason: &str) -> &str {
    match reason {
        "policy" | "rate_limit" | "runtime_draining" | "invalid_request" => reason,
        _ => "policy",
    }
}

pub(super) fn constrain_provider(provider: &str) -> &str {
    match provider {
        "openai" | "anthropic" | "mcp" | "unknown" => provider,
        _ => "other",
    }
}

pub(super) fn constrain_error_class(error_class: &str) -> &str {
    match error_class {
        "upstream_4xx" | "upstream_5xx" | "transport" | "timeout" => error_class,
        _ => "transport",
    }
}

pub(super) fn constrain_pi_source(source: &str) -> &str {
    match source {
        "mcp_tool_output"
        | "mcp_tool_description"
        | "mcp_resource"
        | "mcp_prompt"
        | "rag"
        | "external" => source,
        _ => "other",
    }
}

pub(super) fn constrain_pi_provider(provider: &str) -> &str {
    match provider {
        "onnx" | "static" | "none" => provider,
        _ => "other",
    }
}

pub(super) fn constrain_pi_decision(decision: &str) -> &str {
    match decision {
        "allow" | "block" => decision,
        _ => "allow",
    }
}

pub(super) fn constrain_pi_fail_mode(fail_mode: &str) -> &str {
    match fail_mode {
        "fail_open" | "fail_closed" => fail_mode,
        _ => "fail_open",
    }
}

/// Model ids are operator-configured strings, not an enum; keep only
/// conventional model-name characters and cap the length so a malformed id
/// cannot grow the label space.
pub(super) fn constrain_pi_model(model: &str) -> &str {
    let valid = !model.is_empty()
        && model.len() <= 128
        && model.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'));
    if valid {
        model
    } else {
        "other"
    }
}

pub(super) fn constrain_auth_mode(value: &str) -> &str {
    match value {
        "static" => "static",
        "passthrough" => "passthrough",
        _ => "unknown",
    }
}

pub(super) fn constrain_auth_stage(value: &str) -> &str {
    match value {
        "gateway_auth" => "gateway_auth",
        "upstream_credentials" => "upstream_credentials",
        _ => "other",
    }
}

pub(super) fn constrain_auth_decision(value: &str) -> &str {
    match value {
        "pass" => "pass",
        "fail" => "fail",
        _ => "other",
    }
}

pub(super) fn status_class(status: u16) -> &'static str {
    match status {
        100..=199 => "1xx",
        200..=299 => "2xx",
        300..=399 => "3xx",
        400..=499 => "4xx",
        500..=599 => "5xx",
        _ => "other",
    }
}
