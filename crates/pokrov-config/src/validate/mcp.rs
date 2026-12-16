use std::collections::HashSet;

use crate::{
    error::ValidationIssue,
    model::{McpConfig, McpServerDefinition, ToolArgumentConstraints},
};

use super::llm::is_valid_provider_base_url;

pub(super) fn validate_mcp(
    config: Option<&McpConfig>,
    sanitization_enabled: bool,
    issues: &mut Vec<ValidationIssue>,
) {
    let Some(config) = config else {
        return;
    };

    // `sanitize_arguments` promises pseudonymized tool arguments; without the
    // sanitization engine the handler would forward raw arguments upstream.
    // Reject the misconfiguration at load time — the MCP handler also fails
    // closed at runtime as a second barrier.
    if !sanitization_enabled {
        if config.defaults.sanitize_arguments {
            issues.push(ValidationIssue::new(
                "mcp.defaults.sanitize_arguments",
                "requires sanitization.enabled: true",
            ));
        }
        for (idx, server) in config.servers.iter().enumerate() {
            for (tool, policy) in &server.tools {
                if policy.sanitize_arguments == Some(true) {
                    issues.push(ValidationIssue::new(
                        format!("mcp.servers[{idx}].tools.{tool}.sanitize_arguments"),
                        "requires sanitization.enabled: true",
                    ));
                }
            }
        }
    }

    if config.servers.is_empty() {
        issues.push(ValidationIssue::new("mcp.servers", "must contain at least one server"));
    }

    if !matches!(config.defaults.profile_id.as_str(), "minimal" | "strict" | "custom") {
        issues.push(ValidationIssue::new(
            "mcp.defaults.profile_id",
            "must be one of minimal|strict|custom",
        ));
    }

    if !(100..=120_000).contains(&config.defaults.upstream_timeout_ms) {
        issues.push(ValidationIssue::new(
            "mcp.defaults.upstream_timeout_ms",
            "must be in range 100..=120000",
        ));
    }

    let mut server_ids = HashSet::new();
    let mut enabled_endpoints = HashSet::new();
    for (idx, server) in config.servers.iter().enumerate() {
        let server_path = format!("mcp.servers[{idx}]");
        validate_mcp_server(idx, server, issues);

        if !server_ids.insert(server.id.clone()) {
            issues.push(ValidationIssue::new(format!("{server_path}.id"), "must be unique"));
        }

        if server.enabled && !enabled_endpoints.insert(server.endpoint.clone()) {
            issues.push(ValidationIssue::new(
                format!("{server_path}.endpoint"),
                "must be unique for enabled servers",
            ));
        }
    }
}

fn validate_mcp_server(
    idx: usize,
    server: &McpServerDefinition,
    issues: &mut Vec<ValidationIssue>,
) {
    let server_path = format!("mcp.servers[{idx}]");

    if server.id.len() < 2 || server.id.len() > 64 {
        issues.push(ValidationIssue::new(
            format!("{server_path}.id"),
            "length must be in range 2..=64",
        ));
    }

    if !server.id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-') {
        issues.push(ValidationIssue::new(
            format!("{server_path}.id"),
            "must match ^[a-zA-Z0-9_\\-]+$",
        ));
    }

    if !is_valid_provider_base_url(&server.endpoint) {
        issues.push(ValidationIssue::new(
            format!("{server_path}.endpoint"),
            "must be a valid http/https URL",
        ));
    }

    let mut allowed_tools = HashSet::new();
    for (tool_idx, tool) in server.allowed_tools.iter().enumerate() {
        if tool.trim().is_empty() {
            issues.push(ValidationIssue::new(
                format!("{server_path}.allowed_tools[{tool_idx}]"),
                "must not be empty",
            ));
        }
        if !allowed_tools.insert(tool.clone()) {
            issues.push(ValidationIssue::new(
                format!("{server_path}.allowed_tools[{tool_idx}]"),
                "duplicate tool id",
            ));
        }
    }

    if server.enabled && server.allowed_tools.is_empty() {
        issues.push(ValidationIssue::new(
            format!("{server_path}.allowed_tools"),
            "must contain at least one tool id when server is enabled",
        ));
    }

    let mut blocked_tools = HashSet::new();
    for (tool_idx, tool) in server.blocked_tools.iter().enumerate() {
        if tool.trim().is_empty() {
            issues.push(ValidationIssue::new(
                format!("{server_path}.blocked_tools[{tool_idx}]"),
                "must not be empty",
            ));
        }
        if !blocked_tools.insert(tool.clone()) {
            issues.push(ValidationIssue::new(
                format!("{server_path}.blocked_tools[{tool_idx}]"),
                "duplicate tool id",
            ));
        }

        if allowed_tools.contains(tool) {
            issues.push(ValidationIssue::new(
                format!("{server_path}.blocked_tools[{tool_idx}]"),
                "blocked tool cannot be listed in allowed_tools",
            ));
        }
    }

    for (tool_name, policy) in &server.tools {
        if !server.allowed_tools.iter().any(|name| name == tool_name) {
            issues.push(ValidationIssue::new(
                format!("{server_path}.tools.{tool_name}"),
                "tool policy key must reference an allowlisted tool",
            ));
        }

        if let Some(schema) = policy.argument_schema.as_ref() {
            if !schema.is_object() {
                issues.push(ValidationIssue::new(
                    format!("{server_path}.tools.{tool_name}.argument_schema"),
                    "must be a JSON object schema fragment",
                ));
            }
        }

        validate_mcp_constraints(
            &format!("{server_path}.tools.{tool_name}.argument_constraints"),
            &policy.argument_constraints,
            issues,
        );
    }
}

fn validate_mcp_constraints(
    path: &str,
    constraints: &ToolArgumentConstraints,
    issues: &mut Vec<ValidationIssue>,
) {
    if let Some(max_depth) = constraints.max_depth {
        if max_depth == 0 || max_depth > 16 {
            issues
                .push(ValidationIssue::new(format!("{path}.max_depth"), "must be in range 1..=16"));
        }
    }

    if let Some(max_string_length) = constraints.max_string_length {
        if max_string_length == 0 || max_string_length > 16_384 {
            issues.push(ValidationIssue::new(
                format!("{path}.max_string_length"),
                "must be in range 1..=16384",
            ));
        }
    }

    let required: HashSet<&str> = constraints.required_keys.iter().map(String::as_str).collect();
    for (idx, key) in constraints.forbidden_keys.iter().enumerate() {
        if required.contains(key.as_str()) {
            issues.push(ValidationIssue::new(
                format!("{path}.forbidden_keys[{idx}]"),
                "must not overlap with required_keys",
            ));
        }
    }
}
