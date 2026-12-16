use crate::{
    error::ValidationIssue,
    model::{
        GuardIdList, GuardPrecedence, LlmConfig, LlmDefaultsConfig, LlmProviderAuthConfig,
        LlmProviderConfig, LlmRouteConfig, PromptGuardConfig, PromptGuardDefinition,
    },
    validate::validate_guard_config,
};

fn base_config() -> LlmConfig {
    LlmConfig {
        providers: vec![LlmProviderConfig {
            id: "p1".to_string(),
            base_url: "https://api.example/v1".to_string(),
            profile_id: None,
            upstream_path: None,
            codex_passthrough: false,
            upstream_auth_mode: None,
            auth: LlmProviderAuthConfig::default(),
            timeout_ms: 30_000,
            retry_budget: 0,
            guards: None,
            guard_carrier: None,
            enabled: true,
        }],
        routes: vec![LlmRouteConfig {
            model: "model-a".to_string(),
            provider_id: "p1".to_string(),
            aliases: Vec::new(),
            output_sanitization: None,
            guards: None,
            guard_carrier: None,
            enabled: true,
        }],
        defaults: LlmDefaultsConfig {
            profile_id: "strict".to_string(),
            output_sanitization: false,
            guards: None,
            stream_sanitization_max_buffer_bytes: 1024 * 1024,
        },
        prompt_guards: None,
    }
}

fn definition(id: &str, text: &str) -> PromptGuardDefinition {
    PromptGuardDefinition {
        id: id.to_string(),
        precedence: GuardPrecedence::ClientFirst,
        text: text.to_string(),
    }
}

fn with_definitions(mut config: LlmConfig, definitions: Vec<PromptGuardDefinition>) -> LlmConfig {
    config.prompt_guards = Some(PromptGuardConfig { definitions });
    config
}

fn guard_list(ids: &[&str]) -> Option<GuardIdList> {
    Some(GuardIdList(ids.iter().map(|id| (*id).to_string()).collect()))
}

fn issues_for(config: &LlmConfig) -> Vec<ValidationIssue> {
    let mut issues = Vec::new();
    validate_guard_config(config, &mut issues);
    issues
}

fn assert_valid(config: &LlmConfig) {
    let issues = issues_for(config);
    assert!(issues.is_empty(), "expected no issues, got {issues:?}");
}

fn assert_rejected(config: &LlmConfig, field: &str, message_fragment: &str) {
    let issues = issues_for(config);
    assert!(
        issues
            .iter()
            .any(|issue| issue.field == field && issue.message.contains(message_fragment)),
        "expected {field} containing {message_fragment:?}, got {issues:?}"
    );
}

#[test]
fn prompt_guard_config_bounds_and_references() {
    assert_valid(&base_config());

    // Guard IDs are lower-case ASCII, start with a letter or digit and fit in
    // 1..=64 bytes.
    for id in ["a", "0", "a-b_c9", &"a".repeat(64)] {
        let config = with_definitions(base_config(), vec![definition(id, "body")]);
        assert_valid(&config);
    }

    for id in [
        String::new(),
        "A".to_string(),
        "_a".to_string(),
        "-a".to_string(),
        "a.b".to_string(),
        "a b".to_string(),
        "é".to_string(),
        "a".repeat(65),
    ] {
        let config = with_definitions(base_config(), vec![definition(&id, "body")]);
        assert_rejected(
            &config,
            "llm.prompt_guards.definitions[0].id",
            "must match guard id syntax",
        );
    }

    let config = with_definitions(
        base_config(),
        vec![definition("dup", "one"), definition("dup", "two")],
    );
    assert_rejected(&config, "llm.prompt_guards.definitions[1].id", "must be unique");

    let config = with_definitions(base_config(), vec![definition("preserve-pkv", "body")]);
    assert_rejected(
        &config,
        "llm.prompt_guards.definitions[0].id",
        "must not shadow the built-in preserve-pkv guard",
    );

    let capped = (0..64)
        .map(|idx| definition(&format!("guard-{idx}"), "body"))
        .collect::<Vec<_>>();
    assert_valid(&with_definitions(base_config(), capped));

    let over_cap = (0..65)
        .map(|idx| definition(&format!("guard-{idx}"), "body"))
        .collect::<Vec<_>>();
    assert_rejected(
        &with_definitions(base_config(), over_cap),
        "llm.prompt_guards.definitions",
        "must contain at most 64 definitions",
    );

    let mut config = with_definitions(base_config(), vec![definition("guard-a", "body")]);
    config.defaults.guards = guard_list(&["guard-a"; 16]);
    assert_valid(&config);

    let mut config = with_definitions(base_config(), vec![definition("guard-a", "body")]);
    config.defaults.guards = guard_list(&["guard-a"; 17]);
    assert_rejected(
        &config,
        "llm.defaults.guards",
        "must contain at most 16 ids before deduplication",
    );

    // Text limits count UTF-8 bytes even when the schema counts characters.
    for text in ["a".repeat(4096), "é".repeat(2048)] {
        let config = with_definitions(base_config(), vec![definition("guard-a", &text)]);
        assert_valid(&config);
    }

    for text in ["a".repeat(4097), "é".repeat(2049)] {
        let config = with_definitions(base_config(), vec![definition("guard-a", &text)]);
        assert_rejected(
            &config,
            "llm.prompt_guards.definitions[0].text",
            "must be at most 4096 UTF-8 bytes",
        );
    }

    for text in ["", "   ", "\n\t\r"] {
        let config = with_definitions(base_config(), vec![definition("guard-a", text)]);
        assert_rejected(
            &config,
            "llm.prompt_guards.definitions[0].text",
            "must not be blank",
        );
    }

    for text in ["line\nbreak", "carriage\rreturn", "tab\tseparated"] {
        let config = with_definitions(base_config(), vec![definition("guard-a", text)]);
        assert_valid(&config);
    }

    for text in ["nul\u{0}byte", "escape\u{1b}byte", "delete\u{7f}byte"] {
        let config = with_definitions(base_config(), vec![definition("guard-a", text)]);
        assert_rejected(
            &config,
            "llm.prompt_guards.definitions[0].text",
            "must not contain ASCII control characters other than LF, CR or tab",
        );
    }

    for yaml in [
        "id: guard-a\nprecedence: operator\ntext: body",
        "id: guard-a\nprecedence: 1\ntext: body",
        "id: guard-a\nprecedence: null\ntext: body",
    ] {
        assert!(
            serde_yaml::from_str::<PromptGuardDefinition>(yaml).is_err(),
            "invalid precedence must fail deserialization: {yaml:?}"
        );
    }

    // Unknown references are rejected in every scope, including inactive
    // scopes and scopes later overridden by a more specific list.
    let mut config = base_config();
    config.defaults.guards = guard_list(&["missing-default"]);
    let issues = issues_for(&config);
    assert!(
        issues.iter().any(|issue| {
            issue.field == "llm.defaults.guards[0]"
                && issue.message.contains("must reference a declared guard or preserve-pkv")
        }),
        "defaults reference must fail: {issues:?}"
    );
    assert!(
        !issues
            .iter()
            .any(|issue| issue.message.contains("missing-default") || issue.field.contains("missing-default")),
        "unknown id must not be echoed: {issues:?}"
    );

    let mut config = base_config();
    config.providers[0].enabled = false;
    config.providers[0].guards = guard_list(&["missing-provider"]);
    assert_rejected(
        &config,
        "llm.providers[0].guards[0]",
        "must reference a declared guard or preserve-pkv",
    );

    let mut config = base_config();
    config.routes[0].enabled = false;
    config.routes[0].guards = guard_list(&["missing-route"]);
    assert_rejected(
        &config,
        "llm.routes[0].guards[0]",
        "must reference a declared guard or preserve-pkv",
    );

    let mut config = with_definitions(base_config(), vec![definition("guard-a", "body")]);
    config.providers[0].guards = guard_list(&["missing-provider"]);
    config.routes[0].guards = guard_list(&["guard-a"]);
    assert_rejected(
        &config,
        "llm.providers[0].guards[0]",
        "must reference a declared guard or preserve-pkv",
    );

    let mut config = with_definitions(base_config(), vec![definition("guard-a", "body")]);
    config.defaults.guards = guard_list(&["missing-default"]);
    config.providers[0].guards = guard_list(&["guard-a"]);
    assert_rejected(
        &config,
        "llm.defaults.guards[0]",
        "must reference a declared guard or preserve-pkv",
    );

    let mut config = base_config();
    config.defaults.guards = guard_list(&["preserve-pkv"]);
    assert_valid(&config);

    let mut config = base_config();
    config.defaults.guards = guard_list(&["Bad"]);
    assert_rejected(&config, "llm.defaults.guards[0]", "must match guard id syntax");

    let max_id = "a".repeat(64);
    let mut config = with_definitions(base_config(), vec![definition(&max_id, "body")]);
    config.defaults.guards = guard_list(&[max_id.as_str()]);
    assert_valid(&config);

    let overlong_id = "a".repeat(65);
    let mut config = with_definitions(base_config(), vec![definition("guard-a", "body")]);
    config.defaults.guards = guard_list(&[overlong_id.as_str()]);
    assert_rejected(&config, "llm.defaults.guards[0]", "must match guard id syntax");

    // Literal text is not interpreted as a secret reference or template.
    let literal = "env:OPENAI_API_KEY file:/tmp/operator example ${MISSING_VAR}";
    let config = with_definitions(base_config(), vec![definition("guard-a", literal)]);
    assert_valid(&config);
}

#[test]
fn prompt_guard_config_rejects_reserved_framing_prefix() {
    let body_sentinel = "OPERATOR-BODY-SENTINEL";
    for text in [
        "[[PKV-GUARD:CLIENT]]".to_string(),
        format!("leading {body_sentinel} [[PKV-GUARD:CLIENT-FIRST]] trailing"),
        "[[PKV-GUARD:".to_string(),
    ] {
        let config = with_definitions(base_config(), vec![definition("guard-a", &text)]);
        let issues = issues_for(&config);
        assert!(
            issues.iter().any(|issue| {
                issue.field == "llm.prompt_guards.definitions[0].text"
                    && issue.message.contains("reserved guard framing prefix")
            }),
            "reserved prefix must fail validation: {issues:?}"
        );

        for issue in &issues {
            assert!(
                !issue.message.contains(body_sentinel) && !issue.message.contains("[[PKV-GUARD:"),
                "diagnostic must not echo guard text: {issue:?}"
            );
        }
        assert!(
            !format!("{issues:?}").contains(body_sentinel),
            "diagnostic debug output must not echo guard text"
        );
    }

    for text in [
        "[[PKV-GUARD]]",
        "[[PKV-GUARD",
        "[[pkv-guard:",
        "[[PKV-GUARD :",
        "[ [PKV-GUARD:",
        "PKV-GUARD:",
    ] {
        let config = with_definitions(base_config(), vec![definition("guard-a", text)]);
        assert_valid(&config);
    }
}
