use std::{collections::BTreeMap, path::Path};

use pokrov_core::types::{DetectionCategory, EvaluationMode};

use super::validate_runtime_config;
use crate::model::{
    ApiKeyBinding, AuthConfig, CategoryAction, CategoryActionsConfig, CustomRuleConfig,
    DeterministicPatternConfig, DeterministicRecognizerConfig, IdentityConfig, IdentitySource,
    LlmConfig, LlmDefaultsConfig, LlmProviderAuthConfig, LlmProviderConfig, LlmRouteConfig,
    LogFormat, LogLevel, LoggingConfig, McpConfig, McpDefaultsConfig, McpServerDefinition,
    McpToolPolicy, ObservabilityConfig, RuleAction, RuntimeConfig, SanitizationConfig,
    SanitizationProfile, SanitizationProfiles, SecurityConfig, ServerConfig, ShutdownConfig,
    TlsServerConfig, ToolArgumentConstraints, UpstreamAuthMode,
};

fn valid_config() -> RuntimeConfig {
    RuntimeConfig {
        server: ServerConfig {
            host: "127.0.0.1".to_string(),
            port: 8080,
            tls: TlsServerConfig::default(),
        },
        logging: LoggingConfig {
            level: LogLevel::Info,
            format: LogFormat::Json,
            component: "runtime".to_string(),
        },
        observability: ObservabilityConfig::default(),
        shutdown: ShutdownConfig { drain_timeout_ms: 5000, grace_period_ms: 10000 },
        security: SecurityConfig {
            fail_on_unresolved_api_keys: false,
            fail_on_unresolved_provider_keys: false,
            api_keys: vec![ApiKeyBinding {
                key: "env:POKROV_API_KEY".to_string(),
                profile: "strict".to_string(),
            }],
        },
        auth: AuthConfig { upstream_auth_mode: UpstreamAuthMode::Static, ..AuthConfig::default() },
        identity: IdentityConfig {
            resolution_order: vec![
                IdentitySource::GatewayAuthSubject,
                IdentitySource::XPokrovClientId,
                IdentitySource::IngressIdentity,
            ],
            profile_bindings: std::collections::BTreeMap::new(),
            rate_limit_bindings: std::collections::BTreeMap::new(),
            required_for_policy: false,
            required_for_rate_limit: false,
            fallback_policy_profile: Some("strict".to_string()),
        },
        sanitization: SanitizationConfig {
            enabled: true,
            default_profile: "strict".to_string(),
            rehydration_key: None,
            rehydration_token_hex_len: 16,
            profiles: SanitizationProfiles {
                minimal: SanitizationProfile {
                    mode_default: EvaluationMode::Enforce,
                    categories: CategoryActionsConfig {
                        secrets: CategoryAction::Mask,
                        pii: CategoryAction::Allow,
                        corporate_markers: CategoryAction::Allow,
                        custom: None,
                    },
                    mask_visible_suffix: 4,
                    max_hits_per_request: 4096,
                    custom_rules: Vec::new(),
                    disabled_builtin_rules: Vec::new(),
                    deterministic_recognizers: Vec::new(),
                    allow_empty_matches: false,
                    ner_enabled: false,
                },
                strict: SanitizationProfile {
                    mode_default: EvaluationMode::Enforce,
                    categories: CategoryActionsConfig {
                        secrets: CategoryAction::Block,
                        pii: CategoryAction::Redact,
                        corporate_markers: CategoryAction::Mask,
                        custom: None,
                    },
                    mask_visible_suffix: 4,
                    max_hits_per_request: 4096,
                    custom_rules: Vec::new(),
                    disabled_builtin_rules: Vec::new(),
                    deterministic_recognizers: Vec::new(),
                    allow_empty_matches: false,
                    ner_enabled: true,
                },
                custom: SanitizationProfile {
                    mode_default: EvaluationMode::DryRun,
                    categories: CategoryActionsConfig {
                        secrets: CategoryAction::Redact,
                        pii: CategoryAction::Mask,
                        corporate_markers: CategoryAction::Mask,
                        custom: None,
                    },
                    mask_visible_suffix: 4,
                    max_hits_per_request: 4096,
                    custom_rules: vec![CustomRuleConfig {
                        id: "custom.pattern".to_string(),
                        category: DetectionCategory::Custom,
                        pattern: Some("(?i)project\\s+andromeda".to_string()),
                        action: RuleAction::Redact,
                        priority: 100,
                        constant: None,
                        dictionary: None,
                        enabled: true,
                    }],
                    disabled_builtin_rules: Vec::new(),
                    deterministic_recognizers: Vec::new(),
                    allow_empty_matches: false,
                    ner_enabled: false,
                },
            },
        },
        policies: None,
        llm: None,
        mcp: None,
        prompt_injection: crate::model::PromptInjectionConfig::default(),
        rate_limit: crate::rate_limit::RateLimitConfig::default(),
        response_envelope: crate::model::ResponseEnvelopeConfig::default(),
        #[cfg(feature = "ner")]
        ner: None,
    }
}

fn valid_llm_config() -> LlmConfig {
    LlmConfig {
        providers: vec![LlmProviderConfig {
            id: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            profile_id: None,
            upstream_path: Some("/chat/completions".to_string()),
            codex_passthrough: false,
            upstream_auth_mode: None,
            auth: LlmProviderAuthConfig {
                api_key: "env:OPENAI_API_KEY".to_string(),
                headers: BTreeMap::new().into(),
            },
            timeout_ms: 30_000,
            retry_budget: 1,
            guards: None,
            guard_carrier: None,
            enabled: true,
        }],
        routes: vec![LlmRouteConfig {
            model: "gpt-4o-mini".to_string(),
            provider_id: "openai".to_string(),
            aliases: vec!["openai/gpt-4o-mini".to_string()],
            output_sanitization: Some(true),
            guards: None,
            guard_carrier: None,
            enabled: true,
        }],
        defaults: LlmDefaultsConfig {
            profile_id: "strict".to_string(),
            output_sanitization: true,
            guards: None,
            stream_sanitization_max_buffer_bytes: 1024 * 1024,
        },
        prompt_guards: None,
    }
}

fn valid_mcp_config() -> McpConfig {
    McpConfig {
        defaults: McpDefaultsConfig {
            profile_id: "strict".to_string(),
            upstream_timeout_ms: 10_000,
            output_sanitization: true,
            sanitize_arguments: false,
        },
        servers: vec![McpServerDefinition {
            id: "repo-tools".to_string(),
            endpoint: "http://repo-tools.internal".to_string(),
            enabled: true,
            allowed_tools: vec!["read_file".to_string()],
            blocked_tools: Vec::new(),
            tools: std::collections::BTreeMap::from([(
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
    }
}

#[test]
fn accepts_valid_runtime_config() {
    let config = valid_config();
    validate_runtime_config(&config, Path::new("config.yaml")).expect("config should be valid");
}

#[test]
fn rejects_plaintext_secret() {
    let mut config = valid_config();
    config.security.api_keys[0].key = "plaintext".to_string();
    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("config should fail validation");
    assert!(error.to_string().contains("must use env:VAR or file:/path format"));
}

#[test]
fn rejects_invalid_shutdown_budget() {
    let mut config = valid_config();
    config.shutdown.drain_timeout_ms = 5000;
    config.shutdown.grace_period_ms = 1000;
    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("config should fail validation");
    assert!(error.to_string().contains("must be greater than or equal to drain_timeout_ms"));
}

#[test]
fn rejects_duplicate_api_bindings() {
    let mut config = valid_config();
    let duplicate = config.security.api_keys[0].clone();
    config.security.api_keys.push(duplicate);
    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("config should fail validation");
    assert!(error.to_string().contains("duplicate binding"));
}

#[test]
fn rejects_unknown_api_key_profile() {
    let mut config = valid_config();
    config.security.api_keys[0].profile = "unknown".to_string();
    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("config should fail validation");
    assert!(error.to_string().contains("must be one of minimal|strict|custom"));
}

#[test]
fn rejects_constant_rule_without_constant_field() {
    let mut config = valid_config();
    config.sanitization.profiles.custom.custom_rules[0].action = RuleAction::Constant;
    config.sanitization.profiles.custom.custom_rules[0].constant = None;

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("config should fail validation");

    assert!(error.to_string().contains("is required when action is constant"));
}

#[test]
fn rejects_token_rule_without_rehydration_key() {
    let mut config = valid_config();
    config.sanitization.profiles.custom.custom_rules[0].action = RuleAction::Token;
    config.sanitization.rehydration_key = None;

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("marker rule without key must fail closed");

    assert!(error.to_string().contains("sanitization.rehydration_key"));
}

#[test]
fn enforces_rehydration_token_hex_len_range() {
    for len in [0u8, 7, 65, 255] {
        let mut config = valid_config();
        config.sanitization.rehydration_token_hex_len = len;
        let error = validate_runtime_config(&config, Path::new("config.yaml"))
            .expect_err("out-of-range token body must fail validation");
        assert!(
            error.to_string().contains("sanitization.rehydration_token_hex_len"),
            "length {len}: {error}"
        );
    }
    for len in [8u8, 16, 64] {
        let mut config = valid_config();
        config.sanitization.rehydration_token_hex_len = len;
        validate_runtime_config(&config, Path::new("config.yaml"))
            .unwrap_or_else(|error| panic!("length {len} must be valid: {error}"));
    }

    // The value domain is enforced independently of the enable switch: a
    // disabled engine must not accept a length that would panic later.
    for len in [0u8, 7, 65, 255] {
        let mut config = valid_config();
        config.sanitization.enabled = false;
        config.sanitization.rehydration_token_hex_len = len;
        let error = validate_runtime_config(&config, Path::new("config.yaml"))
            .expect_err("out-of-range token body must fail validation when disabled");
        assert!(
            error.to_string().contains("sanitization.rehydration_token_hex_len"),
            "disabled length {len}: {error}"
        );
    }
    for len in [8u8, 16, 64] {
        let mut config = valid_config();
        config.sanitization.enabled = false;
        config.sanitization.rehydration_token_hex_len = len;
        validate_runtime_config(&config, Path::new("config.yaml"))
            .unwrap_or_else(|error| panic!("disabled length {len} must be valid: {error}"));
    }
}

#[test]
fn rejects_rehydration_key_with_invalid_reference_format() {
    let mut config = valid_config();
    config.sanitization.profiles.custom.custom_rules[0].action = RuleAction::Token;
    config.sanitization.rehydration_key = Some("plaintext-key".to_string());

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("non-secret-ref key must fail validation");

    assert!(error.to_string().contains("must use env:VAR or file:/path format"));
}

#[test]
fn accepts_token_rule_with_resolvable_rehydration_key() {
    // File refs keep the test independent of process environment.
    let key_path = std::env::temp_dir()
        .join(format!("pokrov-validate-rehydration-{}.key", std::process::id()));
    std::fs::write(&key_path, "unit-test-key-material-0123456789abcdef")
        .expect("temp key file should be written");

    let mut config = valid_config();
    config.sanitization.profiles.custom.custom_rules[0].action = RuleAction::Token;
    config.sanitization.rehydration_key = Some(format!("file:{}", key_path.display()));

    validate_runtime_config(&config, Path::new("config.yaml"))
        .expect("resolvable file: reference must pass validation");

    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_unresolvable_rehydration_key_reference() {
    let mut config = valid_config();
    config.sanitization.profiles.custom.custom_rules[0].action = RuleAction::Token;
    config.sanitization.rehydration_key =
        Some("env:POKROV_TEST_UNSET_REHYDRATION_KEY_9F3A".to_string());

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("unresolvable secret ref must fail validation");

    assert!(error.to_string().contains("cannot be resolved"));
}

#[test]
fn accepts_missing_rehydration_key_when_no_marker_rules() {
    let config = valid_config();
    validate_runtime_config(&config, Path::new("config.yaml"))
        .expect("no marker rules means the key is optional");
}

#[test]
fn rejects_short_rehydration_key_material() {
    // A short HMAC key is brute-forceable from a single known fragment/token
    // pair; validation must reject it rather than accept silently.
    let key_path =
        std::env::temp_dir().join(format!("pokrov-validate-weak-key-{}.key", std::process::id()));
    std::fs::write(&key_path, "x").expect("temp key file should be written");

    let mut config = valid_config();
    config.sanitization.profiles.custom.custom_rules[0].action = RuleAction::Token;
    config.sanitization.rehydration_key = Some(format!("file:{}", key_path.display()));

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("one-byte key material must fail validation");

    let rendered = error.to_string();
    assert!(rendered.contains("sanitization.rehydration_key"));
    assert!(rendered.contains("too short"));

    std::fs::remove_file(&key_path).ok();
}

#[test]
fn accepts_mcp_sanitize_arguments_when_sanitization_enabled() {
    let mut config = valid_config();
    config.mcp = Some(valid_mcp_config());
    config.mcp.as_mut().expect("mcp config").defaults.sanitize_arguments = true;

    validate_runtime_config(&config, Path::new("config.yaml"))
        .expect("sanitize_arguments is valid while sanitization is enabled");
}

#[test]
fn rejects_mcp_sanitize_arguments_when_sanitization_disabled() {
    // The handler would otherwise forward raw tool arguments upstream while
    // the operator believes pseudonymization is active — fail closed at load.
    let mut config = valid_config();
    config.sanitization.enabled = false;
    config.mcp = Some(valid_mcp_config());
    config.mcp.as_mut().expect("mcp config").defaults.sanitize_arguments = true;
    config.mcp.as_mut().expect("mcp config").servers[0]
        .tools
        .get_mut("read_file")
        .expect("tool policy")
        .sanitize_arguments = Some(true);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("sanitize_arguments without sanitization must fail");

    let rendered = error.to_string();
    assert!(rendered.contains("mcp.defaults.sanitize_arguments"));
    assert!(rendered.contains("mcp.servers[0].tools.read_file.sanitize_arguments"));
}

#[test]
fn accepts_valid_mcp_configuration() {
    let mut config = valid_config();
    config.mcp = Some(valid_mcp_config());

    validate_runtime_config(&config, Path::new("config.yaml"))
        .expect("mcp configuration should be valid");
}

#[test]
fn rejects_duplicate_mcp_server_ids() {
    let mut config = valid_config();
    let mut mcp = valid_mcp_config();
    mcp.servers.push(mcp.servers[0].clone());
    config.mcp = Some(mcp);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("duplicate mcp server ids must fail validation");

    assert!(error.to_string().contains("mcp.servers[1].id"));
    assert!(error.to_string().contains("must be unique"));
}

#[test]
fn rejects_tool_declared_in_both_allowed_and_blocked_lists() {
    let mut config = valid_config();
    let mut mcp = valid_mcp_config();
    mcp.servers[0].allowed_tools = vec!["read_file".to_string()];
    mcp.servers[0].blocked_tools = vec!["read_file".to_string()];
    config.mcp = Some(mcp);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("blocked>allowed conflicts must fail validation");

    assert!(error.to_string().contains("blocked tool cannot be listed in allowed_tools"));
}

#[test]
fn rejects_enabled_mcp_server_without_allowlisted_tools() {
    let mut config = valid_config();
    let mut mcp = valid_mcp_config();
    mcp.servers[0].allowed_tools.clear();
    mcp.servers[0].tools.clear();
    config.mcp = Some(mcp);

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("enabled MCP server without allowlisted tools must fail validation");

    assert!(error.to_string().contains("mcp.servers[0].allowed_tools"));
    assert!(error.to_string().contains("must contain at least one tool id when server is enabled"));
}

#[test]
fn rejects_duplicate_deterministic_recognizer_ids() {
    let mut config = valid_config();
    config.sanitization.profiles.strict.deterministic_recognizers = vec![
        DeterministicRecognizerConfig {
            id: "payment_card".to_string(),
            category: DetectionCategory::Secrets,
            action: RuleAction::Block,
            family_priority: 600,
            enabled: true,
            patterns: vec![DeterministicPatternConfig {
                id: "card_pattern".to_string(),
                expression: "\\b(?:\\d[ -]*?){13,16}\\b".to_string(),
                base_score: 200,
                validator: None,
                normalization: crate::model::DeterministicNormalizationMode::Preserve,
            }],
            denylist_exact: Vec::new(),
            allowlist_exact: Vec::new(),
            context: None,
            constant: None,
        },
        DeterministicRecognizerConfig {
            id: "payment_card".to_string(),
            category: DetectionCategory::Secrets,
            action: RuleAction::Block,
            family_priority: 600,
            enabled: true,
            patterns: Vec::new(),
            denylist_exact: Vec::new(),
            allowlist_exact: Vec::new(),
            context: None,
            constant: None,
        },
    ];

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("duplicate deterministic recognizer ids must fail validation");
    assert!(error.to_string().contains("deterministic_recognizers[1].id"));
}

#[test]
fn rejects_invalid_deterministic_pattern_expression() {
    let mut config = valid_config();
    config.sanitization.profiles.strict.deterministic_recognizers =
        vec![DeterministicRecognizerConfig {
            id: "invalid_pattern".to_string(),
            category: DetectionCategory::Secrets,
            action: RuleAction::Block,
            family_priority: 600,
            enabled: true,
            patterns: vec![DeterministicPatternConfig {
                id: "broken".to_string(),
                expression: "(".to_string(),
                base_score: 100,
                validator: None,
                normalization: crate::model::DeterministicNormalizationMode::Preserve,
            }],
            denylist_exact: Vec::new(),
            allowlist_exact: Vec::new(),
            context: None,
            constant: None,
        }];

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("invalid deterministic regex must fail validation");
    assert!(error.to_string().contains("deterministic_recognizers[0].patterns[0].expression"));
}

#[path = "validate/llm_tests.rs"]
mod llm_tests;

// Prefix-alias validation tests live in a sibling file to keep llm_tests bounded.
#[path = "validate/llm_prefix_alias_tests.rs"]
mod llm_prefix_alias_tests;

#[path = "validate/identity_tests.rs"]
mod identity_tests;

#[path = "validate/codex_tests.rs"]
mod codex_tests;
