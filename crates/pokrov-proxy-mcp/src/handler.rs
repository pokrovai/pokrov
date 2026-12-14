use std::{sync::Arc, time::Instant};

use pokrov_config::model::McpConfig;
use pokrov_core::{
    prompt_injection::{PromptInjectionDecision, PromptInjectionScanner, PromptInjectionSource},
    rehydrate::{rehydrate_value, RehydrationMap},
    traversal::collect_string_leaves_text,
    types::{EvaluateRequest, EvaluationMode, PathClass, PolicyAction},
    SanitizationEngine,
};
use pokrov_metrics::hooks::SharedRuntimeMetricsHooks;

use crate::{
    audit::{McpAuditEvent, McpPromptInjectionAuditEvent},
    errors::McpProxyError,
    policy::resolve_tool_call,
    types::{
        McpPolicyReason, McpSanitizationResult, McpToolCallRequest, McpToolCallResponse,
        McpToolResultEnvelope,
    },
    upstream::McpUpstreamClient,
    validate::validate_tool_arguments,
};

#[derive(Clone)]
pub struct McpProxyHandler {
    evaluator: Option<Arc<SanitizationEngine>>,
    prompt_injection: Option<Arc<PromptInjectionScanner>>,
    metrics: SharedRuntimeMetricsHooks,
    config: Arc<McpConfig>,
    upstream: McpUpstreamClient,
}

impl McpProxyHandler {
    pub fn new(
        evaluator: Option<Arc<SanitizationEngine>>,
        metrics: SharedRuntimeMetricsHooks,
        config: McpConfig,
        prompt_injection: Option<Arc<PromptInjectionScanner>>,
    ) -> Result<Self, McpProxyError> {
        Ok(Self {
            evaluator,
            prompt_injection,
            metrics,
            config: Arc::new(config),
            upstream: McpUpstreamClient::new()?,
        })
    }

    pub fn routes_loaded(&self) -> bool {
        self.config.servers.iter().any(|server| server.enabled)
    }

    pub fn default_profile_id(&self) -> &str {
        &self.config.defaults.profile_id
    }

    pub async fn handle_tool_call(
        &self,
        request_id: String,
        request: McpToolCallRequest,
        api_key_profile: &str,
        auth_mode: &'static str,
        upstream_credential: Option<&str>,
    ) -> Result<McpToolCallResponse, McpProxyError> {
        let started = Instant::now();
        self.metrics.on_mcp_tool_call();

        // Counters accumulate inside the call so the terminal audit event
        // reports real tokenization totals even when the call fails midway
        // (e.g. upstream error after arguments were already tokenized).
        let mut counters = CallCounters::default();
        let result = self
            .handle_tool_call_inner(
                request_id.clone(),
                request.clone(),
                api_key_profile,
                upstream_credential,
                &mut counters,
            )
            .await;

        match &result {
            Ok(outcome) => {
                self.emit_terminal_event(
                    &request_id,
                    &request.server,
                    &request.tool,
                    &outcome.response.pokrov.profile,
                    outcome.response.pokrov.action,
                    counters.rule_hits_total,
                    false,
                    Some(200),
                    started.elapsed().as_millis() as u64,
                    auth_mode,
                    if upstream_credential.is_some() { "request" } else { "config" },
                    counters.tokenized_spans_total,
                    counters.rehydrated_tokens_total,
                    counters.unrestored_tokens_total,
                );
            }
            Err(error) => {
                let blocked = matches!(
                    error,
                    McpProxyError::ToolCallBlocked { .. }
                        | McpProxyError::PromptInjectionDetected { .. }
                        | McpProxyError::ArgumentValidationFailed { .. }
                );
                self.emit_terminal_event(
                    error.request_id(),
                    &request.server,
                    &request.tool,
                    resolve_profile_id(request.metadata.profile.as_deref(), api_key_profile),
                    PolicyAction::Block,
                    counters.rule_hits_total,
                    blocked,
                    error.upstream_status(),
                    started.elapsed().as_millis() as u64,
                    auth_mode,
                    if upstream_credential.is_some() { "request" } else { "config" },
                    counters.tokenized_spans_total,
                    counters.rehydrated_tokens_total,
                    counters.unrestored_tokens_total,
                );
            }
        }

        result.map(|outcome| outcome.response)
    }

    async fn handle_tool_call_inner(
        &self,
        request_id: String,
        request: McpToolCallRequest,
        api_key_profile: &str,
        upstream_credential: Option<&str>,
        counters: &mut CallCounters,
    ) -> Result<ToolCallOutcome, McpProxyError> {
        validate_request_shape(&request_id, &request)?;
        guard_pilot_subset(&request_id, &request)?;

        if let Some(requested_profile) = request.metadata.profile.as_deref() {
            if requested_profile != api_key_profile {
                return Err(McpProxyError::unauthorized(
                    request_id,
                    "metadata.profile must match API key profile binding",
                ));
            }
        }

        let profile_id =
            resolve_profile_id(request.metadata.profile.as_deref(), api_key_profile).to_string();
        let resolved = resolve_tool_call(&self.config, &request_id, &request, &profile_id)?;

        validate_tool_arguments(
            &request_id,
            &request.server,
            &request.tool,
            &request.arguments,
            resolved.argument_policy.as_ref(),
        )?;

        let mut arguments = request.arguments.clone();
        let mut args_map = RehydrationMap::new();

        // Argument sanitization is opt-in: tokenized arguments reach the
        // upstream tool as pseudonyms, so operators enable it per tool/defaults.
        // Fail closed when the flag is set without an active sanitization
        // engine — the alternative is forwarding raw arguments upstream.
        if resolved.sanitize_arguments {
            let Some(evaluator) = self.evaluator.as_ref() else {
                return Err(McpProxyError::upstream_error(
                    &request_id,
                    &request.server,
                    &request.tool,
                    "sanitize_arguments requires sanitization to be enabled",
                ));
            };
            {
                let outcome = evaluator
                    .evaluate_with_rehydration(EvaluateRequest {
                        request_id: request_id.clone(),
                        profile_id: profile_id.clone(),
                        mode: EvaluationMode::Enforce,
                        payload: request.arguments.clone(),
                        path_class: PathClass::Mcp,
                        effective_language: "en".to_string(),
                        entity_scope_filters: Vec::new(),
                        recognizer_family_filters: Vec::new(),
                        allowlist_additions: Vec::new(),
                    })
                    .map_err(|error| {
                        McpProxyError::upstream_error(
                            &request_id,
                            &request.server,
                            &request.tool,
                            format!("failed to evaluate MCP argument policy: {error}"),
                        )
                    })?;
                args_map = outcome.rehydration;
                counters.tokenized_spans_total = args_map.spans_total();
                let args_eval = outcome.result;
                counters.rule_hits_total =
                    counters.rule_hits_total.saturating_add(args_eval.decision.rule_hits_total);

                self.metrics.on_rule_hits(args_eval.decision.rule_hits_total);
                self.metrics.on_payload_transformed(args_eval.transform.transformed_fields_count);
                if args_map.spans_total() > 0 {
                    self.metrics.on_tokenized_spans(args_map.spans_total());
                }

                if args_eval.transform.blocked {
                    return Err(McpProxyError::tool_call_blocked(
                        &request_id,
                        &request.server,
                        &request.tool,
                        McpPolicyReason::ArgumentInvalid.as_str(),
                        args_eval.decision.rule_hits_total.max(1),
                    ));
                }

                if let Some(sanitized) = args_eval.transform.sanitized_payload {
                    arguments = sanitized;
                }
            }
        }

        let mut upstream_context = resolved.upstream.clone();
        upstream_context.upstream_bearer_token = upstream_credential.map(str::to_string);

        let mut result = self.upstream.execute_tool_call(&upstream_context, &arguments).await?;

        // Prompt-injection classification runs on the raw upstream result:
        // destructive DLP transforms could alter attack payloads and skew the
        // classifier, so this stage must precede `sanitize_output`.
        self.evaluate_prompt_injection(&request_id, &request.server, &request.tool, &result)
            .await?;

        let sanitization = self.sanitize_output(
            &request_id,
            &profile_id,
            &request.server,
            &request.tool,
            resolved.output_sanitization,
            &result,
        )?;
        counters.rule_hits_total =
            counters.rule_hits_total.saturating_add(sanitization.rule_hits_total);

        // Output blocking is post-hoc by design: the tool call is already executed upstream,
        // but the response payload is withheld from the caller after policy evaluation.
        if sanitization.action == PolicyAction::Block {
            return Err(McpProxyError::tool_call_blocked(
                &request_id,
                &request.server,
                &request.tool,
                McpPolicyReason::OutputBlocked.as_str(),
                sanitization.rule_hits_total.max(1),
            ));
        }

        // Restoration runs strictly after output policy evaluation and only
        // over the argument map: tokens minted from client-sent arguments
        // resolve back, while secrets first observed in tool output stay
        // governed by the (destructive) output policy.
        let (restored_output, report) = rehydrate_value(sanitization.safe_output, &args_map);
        counters.rehydrated_tokens_total = report.restored;
        counters.unrestored_tokens_total = report.unrestored;
        if report.restored > 0 {
            self.metrics.on_rehydrated_tokens(report.restored);
        }
        if report.unrestored > 0 {
            self.metrics.on_unrestored_tokens(report.unrestored);
        }
        result.content = restored_output;

        Ok(ToolCallOutcome {
            response: McpToolCallResponse {
                request_id,
                allowed: true,
                sanitized: sanitization.sanitized,
                result,
                pokrov: crate::types::McpResponseMetadata {
                    profile: profile_id,
                    action: sanitization.action,
                    rule_hits: sanitization.rule_hits_total,
                    server: request.server,
                    tool: request.tool,
                },
            },
        })
    }

    /// Evaluates tool output against the prompt-injection policy. Inference
    /// is blocking and is offloaded to the blocking pool; every completed
    /// scan is audited and counted in metrics, including degraded outcomes.
    async fn evaluate_prompt_injection(
        &self,
        request_id: &str,
        server: &str,
        tool: &str,
        result: &McpToolResultEnvelope,
    ) -> Result<(), McpProxyError> {
        let Some(scanner) = self.prompt_injection.as_ref() else {
            return Ok(());
        };
        // Skip the leaf-join allocation when the source is disabled.
        let source_enabled = scanner
            .policy()
            .sources
            .get(&PromptInjectionSource::McpToolOutput)
            .is_some_and(|policy| policy.enabled);
        if !source_enabled {
            return Ok(());
        }

        // `structuredContent` is inspected together with `content`: it is
        // equally untrusted even though the response does not forward it.
        let mut text = collect_string_leaves_text(&result.content);
        if let Some(structured) = &result.structured_content {
            text.push('\n');
            text.push_str(&collect_string_leaves_text(structured));
        }
        let task_scanner = Arc::clone(scanner);
        let outcome = match tokio::task::spawn_blocking(move || {
            task_scanner.scan(PromptInjectionSource::McpToolOutput, &text)
        })
        .await
        {
            Ok(Some(outcome)) => outcome,
            Ok(None) => return Ok(()),
            // A panicked blocking task degrades like an unavailable detector
            // rather than silently passing unverified content.
            Err(_) => scanner.task_failure_outcome(PromptInjectionSource::McpToolOutput),
        };

        self.metrics.on_prompt_injection_evaluation(&outcome);
        McpPromptInjectionAuditEvent {
            request_id: request_id.to_string(),
            flow_type: "mcp_tool_call",
            server_id: server.to_string(),
            tool_id: tool.to_string(),
            source: outcome.source.as_str(),
            detector_id: outcome.detector_id.clone(),
            provider: outcome.provider.clone(),
            model_id: outcome.model_id.clone(),
            classification: outcome.classification.map(|c| c.as_str()),
            score_bucket: score_bucket(outcome.score),
            threshold: outcome.threshold,
            decision: outcome.decision.as_str(),
            would_block: outcome.would_block,
            degraded: outcome.degraded,
            degraded_reason: outcome.degraded_reason.clone(),
            chunks_processed: outcome.chunks_processed,
            duration_ms: outcome.duration_ms,
        }
        .emit();

        if outcome.decision == PromptInjectionDecision::Block {
            let reason =
                outcome.degraded_reason.clone().unwrap_or_else(|| "injection_detected".to_string());
            return Err(McpProxyError::prompt_injection_detected(
                request_id,
                server,
                tool,
                outcome.source.as_str(),
                reason,
            ));
        }

        Ok(())
    }

    fn sanitize_output(
        &self,
        request_id: &str,
        profile_id: &str,
        server: &str,
        tool: &str,
        output_sanitization: bool,
        result: &McpToolResultEnvelope,
    ) -> Result<McpSanitizationResult, McpProxyError> {
        if !output_sanitization {
            return Ok(McpSanitizationResult {
                sanitized: false,
                action: PolicyAction::Allow,
                rule_hits_total: 0,
                safe_output: result.content.clone(),
            });
        }

        let Some(evaluator) = self.evaluator.as_ref() else {
            return Ok(McpSanitizationResult {
                sanitized: false,
                action: PolicyAction::Allow,
                rule_hits_total: 0,
                safe_output: result.content.clone(),
            });
        };

        let evaluation = evaluator
            .evaluate(EvaluateRequest {
                request_id: request_id.to_string(),
                profile_id: profile_id.to_string(),
                mode: EvaluationMode::Enforce,
                payload: result.content.clone(),
                path_class: PathClass::Mcp,
                effective_language: "en".to_string(),
                entity_scope_filters: Vec::new(),
                recognizer_family_filters: Vec::new(),
                allowlist_additions: Vec::new(),
            })
            .map_err(|error| {
                McpProxyError::upstream_error(
                    request_id,
                    server,
                    tool,
                    format!("failed to evaluate MCP output policy: {error}"),
                )
            })?;

        self.metrics.on_rule_hits(evaluation.decision.rule_hits_total);
        self.metrics.on_payload_transformed(evaluation.transform.transformed_fields_count);
        if evaluation.transform.blocked {
            self.metrics.on_evaluation_blocked();
        }

        Ok(McpSanitizationResult {
            sanitized: evaluation.transform.transformed_fields_count > 0,
            action: evaluation.decision.final_action,
            rule_hits_total: evaluation.decision.rule_hits_total,
            safe_output: evaluation
                .transform
                .sanitized_payload
                .unwrap_or_else(|| result.content.clone()),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_terminal_event(
        &self,
        request_id: &str,
        server: &str,
        tool: &str,
        profile_id: &str,
        final_action: PolicyAction,
        rule_hits_total: u32,
        blocked: bool,
        upstream_status: Option<u16>,
        duration_ms: u64,
        auth_mode: &'static str,
        credential_origin: &'static str,
        tokenized_spans_total: u32,
        rehydrated_tokens_total: u32,
        unrestored_tokens_total: u32,
    ) {
        McpAuditEvent {
            request_id: request_id.to_string(),
            server_id: server.to_string(),
            tool_id: tool.to_string(),
            profile_id: profile_id.to_string(),
            final_action: action_to_str(final_action),
            rule_hits_total,
            blocked,
            upstream_status,
            duration_ms,
            auth_mode,
            credential_origin,
            tokenized_spans_total,
            rehydrated_tokens_total,
            unrestored_tokens_total,
        }
        .emit();

        if blocked {
            self.metrics.on_mcp_tool_call_blocked();
        }
        self.metrics.on_mcp_tool_call_duration_ms(duration_ms);
    }
}

/// Internal per-call counters accumulated during `handle_tool_call_inner`
/// so the terminal audit event reports real tokenization totals on both the
/// success and the error path; the rehydration map itself never leaves the
/// handler.
#[derive(Default)]
struct CallCounters {
    tokenized_spans_total: u32,
    rehydrated_tokens_total: u32,
    unrestored_tokens_total: u32,
    rule_hits_total: u32,
}

struct ToolCallOutcome {
    response: McpToolCallResponse,
}

fn resolve_profile_id<'a>(requested: Option<&'a str>, fallback: &'a str) -> &'a str {
    requested.unwrap_or(fallback)
}

fn validate_request_shape(
    request_id: &str,
    request: &McpToolCallRequest,
) -> Result<(), McpProxyError> {
    if request.server.trim().is_empty() {
        return Err(McpProxyError::invalid_request(request_id, "server must not be empty"));
    }

    if request.tool.trim().is_empty() {
        return Err(McpProxyError::invalid_request(request_id, "tool must not be empty"));
    }

    if !request.arguments.is_object() {
        return Err(McpProxyError::invalid_request(request_id, "arguments must be a JSON object"));
    }

    Ok(())
}

fn guard_pilot_subset(request_id: &str, request: &McpToolCallRequest) -> Result<(), McpProxyError> {
    if let Some(transport) = request.metadata.tags.get("transport") {
        if transport != "http_json" {
            return Err(McpProxyError::unsupported_variant(
                request_id,
                "only transport=http_json is supported by v1 MCP pilot subset",
            ));
        }
    }

    if let Some(variant) = request.metadata.tags.get("variant") {
        if variant != "tool_call" {
            return Err(McpProxyError::unsupported_variant(
                request_id,
                "only variant=tool_call is supported by v1 MCP pilot subset",
            ));
        }
    }

    Ok(())
}

/// Coarse score bucket for audit records; raw scores would let logged values
/// double as a covert channel for inspected content.
fn score_bucket(score: Option<f32>) -> &'static str {
    match score {
        None => "none",
        Some(score) if score < 0.5 => "low",
        Some(score) if score < 0.8 => "medium",
        Some(score) if score < 0.95 => "high",
        Some(_) => "critical",
    }
}

fn action_to_str(action: PolicyAction) -> &'static str {
    match action {
        PolicyAction::Allow => "allow",
        PolicyAction::Mask => "mask",
        PolicyAction::Replace => "replace",
        PolicyAction::Redact => "redact",
        PolicyAction::Block => "block",
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc};

    use pokrov_config::model::{
        McpConfig, McpDefaultsConfig, McpServerDefinition, McpToolPolicy, ToolArgumentConstraints,
    };
    use pokrov_core::{
        types::{
            CategoryActions, CustomRule, DetectionCategory, EvaluationMode, EvaluatorConfig,
            PolicyAction, PolicyProfile,
        },
        SanitizationEngine,
    };
    use pokrov_metrics::hooks::NoopRuntimeMetricsHooks;

    use super::McpProxyHandler;
    use crate::types::McpToolResultEnvelope;

    fn handler_for_sanitization_tests() -> McpProxyHandler {
        let config = McpConfig {
            defaults: McpDefaultsConfig {
                profile_id: "strict".to_string(),
                upstream_timeout_ms: 1000,
                output_sanitization: true,
                sanitize_arguments: false,
            },
            servers: vec![McpServerDefinition {
                id: "repo-tools".to_string(),
                endpoint: "http://127.0.0.1:0".to_string(),
                enabled: true,
                allowed_tools: vec!["read_file".to_string()],
                blocked_tools: Vec::new(),
                tools: BTreeMap::from([(
                    "read_file".to_string(),
                    McpToolPolicy {
                        enabled: true,
                        argument_schema: None,
                        argument_constraints: ToolArgumentConstraints::default(),
                        output_sanitization: Some(true),
                        sanitize_arguments: None,
                    },
                )]),
            }],
        };

        let evaluator = SanitizationEngine::new(EvaluatorConfig {
            default_profile: "strict".to_string(),
            rehydration_key: None,
            profiles: BTreeMap::from([(
                "strict".to_string(),
                PolicyProfile {
                    profile_id: "strict".to_string(),
                    mode_default: EvaluationMode::Enforce,
                    category_actions: CategoryActions {
                        secrets: PolicyAction::Redact,
                        pii: PolicyAction::Allow,
                        corporate_markers: PolicyAction::Allow,
                        custom: PolicyAction::Redact,
                    },
                    mask_visible_suffix: 4,
                    max_hits_per_request: 4096,
                    custom_rules_enabled: true,
                    disabled_builtin_rules: Vec::new(),
                    custom_rules: vec![CustomRule {
                        rule_id: "custom.secret_token".to_string(),
                        category: DetectionCategory::Custom,
                        pattern: "(?i)sk-test-[a-z0-9]+".to_string(),
                        action: PolicyAction::Redact,
                        priority: 100,
                        replacement_template: None,
                        enabled: true,
                        deterministic: None,
                    }],
                    ner_enabled: false,
                    dictionary_rules: Vec::new(),
                },
            )]),
        })
        .expect("evaluator should build");

        McpProxyHandler::new(
            Some(Arc::new(evaluator)),
            Arc::new(NoopRuntimeMetricsHooks),
            config,
            None,
        )
        .expect("handler should build")
    }

    #[test]
    fn output_sanitization_mutates_only_string_leaves_and_keeps_json_shape() {
        let handler = handler_for_sanitization_tests();
        let envelope = McpToolResultEnvelope {
            content: serde_json::json!({
                "summary": "token sk-test-abcdef12",
                "meta": {
                    "count": 3,
                    "active": true,
                    "items": ["ok", "sk-test-zzzz9999", {"note": "safe"}]
                }
            }),
            content_type: None,
            truncated: false,
            structured_content: None,
        };

        let result = handler
            .sanitize_output("req-1", "strict", "repo-tools", "read_file", true, &envelope)
            .expect("sanitization should succeed");

        let object = result.safe_output.as_object().expect("sanitized output must be object");
        let meta = object["meta"].as_object().expect("meta must remain object");
        let items = meta["items"].as_array().expect("items must remain array");

        assert!(result.sanitized);
        assert_eq!(meta["count"], serde_json::json!(3));
        assert_eq!(meta["active"], serde_json::json!(true));
        assert_eq!(items.len(), 3);

        let serialized =
            serde_json::to_string(&result.safe_output).expect("payload should serialize");
        assert!(!serialized.contains("sk-test-abcdef12"));
        assert!(!serialized.contains("sk-test-zzzz9999"));
    }

    #[tokio::test]
    async fn sanitize_arguments_fails_closed_without_evaluator() {
        // sanitize_arguments must never forward raw arguments upstream when no
        // sanitization engine is active (sanitization.enabled: false).
        let config = McpConfig {
            defaults: McpDefaultsConfig {
                profile_id: "strict".to_string(),
                upstream_timeout_ms: 1000,
                output_sanitization: false,
                sanitize_arguments: true,
            },
            servers: vec![McpServerDefinition {
                id: "repo-tools".to_string(),
                endpoint: "http://127.0.0.1:0".to_string(),
                enabled: true,
                allowed_tools: vec!["read_file".to_string()],
                blocked_tools: Vec::new(),
                tools: BTreeMap::new(),
            }],
        };
        let handler = McpProxyHandler::new(None, Arc::new(NoopRuntimeMetricsHooks), config, None)
            .expect("handler should build");

        let request = crate::types::McpToolCallRequest {
            server: "repo-tools".to_string(),
            tool: "read_file".to_string(),
            arguments: serde_json::json!({"path": "acme-corp/notes"}),
            metadata: Default::default(),
        };
        let error = handler
            .handle_tool_call("req-fail-closed".to_string(), request, "strict", "config", None)
            .await
            .expect_err("call must fail closed instead of forwarding raw arguments");

        assert!(error.to_string().contains("sanitize_arguments"));
    }

    #[test]
    fn output_native_marker_passes_unminted_fragment_verbatim() {
        // A sensitive value first observed in tool output has no map entry on
        // the response path. The untokenized fragment must stay verbatim so
        // the trusted client transcript is not corrupted by a constant marker;
        // value-level masking still applies when the profile configures it.
        let mut config = McpConfig {
            defaults: McpDefaultsConfig {
                profile_id: "strict".to_string(),
                upstream_timeout_ms: 1000,
                output_sanitization: true,
                sanitize_arguments: false,
            },
            servers: vec![McpServerDefinition {
                id: "repo-tools".to_string(),
                endpoint: "http://127.0.0.1:0".to_string(),
                enabled: true,
                allowed_tools: vec!["read_file".to_string()],
                blocked_tools: Vec::new(),
                tools: BTreeMap::new(),
            }],
        };
        config.defaults.output_sanitization = true;

        let evaluator = SanitizationEngine::new(EvaluatorConfig {
            default_profile: "strict".to_string(),
            rehydration_key: Some("unit-test-key-material-0123456789".to_string()),
            profiles: BTreeMap::from([(
                "strict".to_string(),
                PolicyProfile {
                    profile_id: "strict".to_string(),
                    mode_default: EvaluationMode::Enforce,
                    category_actions: CategoryActions {
                        secrets: PolicyAction::Allow,
                        pii: PolicyAction::Allow,
                        corporate_markers: PolicyAction::Allow,
                        custom: PolicyAction::Allow,
                    },
                    mask_visible_suffix: 4,
                    max_hits_per_request: 4096,
                    custom_rules_enabled: true,
                    disabled_builtin_rules: Vec::new(),
                    custom_rules: vec![CustomRule {
                        rule_id: "custom.corp".to_string(),
                        category: DetectionCategory::Custom,
                        pattern: "acme-corp".to_string(),
                        action: PolicyAction::Replace,
                        priority: 100,
                        replacement_template: Some("[PKV_TOKEN]".to_string()),
                        enabled: true,
                        deterministic: None,
                    }],
                    ner_enabled: false,
                    dictionary_rules: Vec::new(),
                },
            )]),
        })
        .expect("evaluator should build");

        let handler = McpProxyHandler::new(
            Some(Arc::new(evaluator)),
            Arc::new(NoopRuntimeMetricsHooks),
            config,
            None,
        )
        .expect("handler should build");

        let envelope = McpToolResultEnvelope {
            content: serde_json::json!({"summary": "leak acme-corp here"}),
            content_type: None,
            truncated: false,
            structured_content: None,
        };
        let result = handler
            .sanitize_output("req-2", "strict", "repo-tools", "read_file", true, &envelope)
            .expect("sanitization should succeed");

        let serialized =
            serde_json::to_string(&result.safe_output).expect("payload should serialize");
        assert!(serialized.contains("acme-corp"), "verbatim fragment: {serialized}");
        assert!(!serialized.contains("[PKV_TOKEN]"));
        assert!(!serialized.contains("__PKV_"));
    }
}
