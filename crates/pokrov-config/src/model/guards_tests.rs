use crate::{
    model::{
        GuardCarrier, GuardIdList, GuardPrecedence, LlmConfig, PromptGuardConfig,
    },
    validate::validate_guard_config,
};

const BASE: &str = r#"providers:
  - id: p1
    base_url: https://api.example/v1
    enabled: true
routes:
  - model: model-a
    provider_id: p1
defaults:
  profile_id: strict
  output_sanitization: false
"#;

fn parse_top_level(block: &str) -> Result<LlmConfig, serde_yaml::Error> {
    serde_yaml::from_str(&format!("{BASE}{block}"))
}

fn parse_prompt_guards(body: &str) -> Result<LlmConfig, serde_yaml::Error> {
    parse_top_level(&format!("prompt_guards:\n{body}"))
}

fn parse_definitions(block: &str) -> Result<LlmConfig, serde_yaml::Error> {
    parse_prompt_guards(&format!("  definitions:\n{block}"))
}

fn provider_line(line: &str) -> Result<LlmConfig, serde_yaml::Error> {
    let yaml = BASE.replace(
        "    enabled: true\nroutes:",
        &format!("    enabled: true\n    {line}\nroutes:"),
    );
    serde_yaml::from_str(&yaml)
}

fn route_line(line: &str) -> Result<LlmConfig, serde_yaml::Error> {
    let yaml = BASE.replace(
        "    provider_id: p1\n",
        &format!("    provider_id: p1\n    {line}\n"),
    );
    serde_yaml::from_str(&yaml)
}

fn defaults_line(line: &str) -> Result<LlmConfig, serde_yaml::Error> {
    let yaml = BASE.replace(
        "  output_sanitization: false\n",
        &format!("  output_sanitization: false\n  {line}\n"),
    );
    serde_yaml::from_str(&yaml)
}

#[test]
fn prompt_guard_config_presence_matrix() {
    let config = parse_top_level("").expect("baseline config must parse");
    assert!(config.prompt_guards.is_none());
    assert!(config.defaults.guards.is_none());
    assert!(config.providers[0].guards.is_none());
    assert!(config.providers[0].guard_carrier.is_none());
    assert!(config.routes[0].guards.is_none());
    assert!(config.routes[0].guard_carrier.is_none());

    // Prompt guard definitions are an optional map, not an optional scalar.
    for block in [
        "prompt_guards: null",
        "prompt_guards: ~",
        "prompt_guards:",
        "prompt_guards: \"\"",
        "prompt_guards: []",
        "prompt_guards: 42",
        "prompt_guards: \"null\"",
    ] {
        assert!(parse_top_level(block).is_err(), "must reject {block:?}");
    }

    let config = parse_top_level("prompt_guards: {}").expect("empty map must parse");
    assert_eq!(config.prompt_guards, Some(PromptGuardConfig::default()));

    for block in [
        "prompt_guards:\n  builtin_precedence: client-first",
        "prompt_guards:\n  definitions: []\n  definitions: []",
        "prompt_guards:\n  definitions: []\n  unknown_key: value",
    ] {
        assert!(parse_top_level(block).is_err(), "must reject {block:?}");
    }

    // Definitions: absent or empty is valid; every other present shape fails.
    let config = parse_prompt_guards("  unknown: value");
    assert!(config.is_err(), "prompt_guards must reject unknown fields");

    let config = parse_prompt_guards("  definitions: []").expect("empty definitions must parse");
    assert_eq!(
        config.prompt_guards.expect("prompt_guards present").definitions,
        Vec::new()
    );

    for value in ["null", "~", "", "\"\"", "\"null\"", "{}", "42", "true"] {
        let body = format!("  definitions: {value}");
        assert!(parse_prompt_guards(&body).is_err(), "must reject definitions {value:?}");
    }

    // Definition elements must be maps with strict string fields.
    for block in [
        "    - null",
        "    - \"not-a-map\"",
        "    - 42",
        "    - []",
    ] {
        assert!(parse_definitions(block).is_err(), "must reject definition {block:?}");
    }

    for block in [
        "    - id: dup\n      id: dup\n      precedence: client-first\n      text: body",
        "    - id: unknown\n      precedence: client-first\n      text: body\n      extra: value",
        "    - id: null\n      precedence: client-first\n      text: body",
        "    - id: 42\n      precedence: client-first\n      text: body",
        "    - id: valid\n      precedence: client-first\n      text: null",
        "    - id: valid\n      precedence: client-first\n      text: 42",
        "    - id: valid\n      precedence: null\n      text: body",
        "    - id: valid\n      precedence: 1\n      text: body",
        "    - id: valid\n      precedence: invalid\n      text: body",
    ] {
        assert!(parse_definitions(block).is_err(), "must reject definition {block:?}");
    }

    // A quoted "null" remains literal text and receives normal field validation.
    let config = parse_definitions(
        "    - id: \"null\"\n      precedence: client-first\n      text: \"null\"",
    )
    .expect("quoted null must remain literal text");
    let definitions = &config.prompt_guards.as_ref().expect("prompt_guards").definitions;
    assert_eq!(definitions[0].id, "null");
    assert_eq!(definitions[0].text, "null");
    assert_eq!(definitions[0].precedence, GuardPrecedence::ClientFirst);

    let mut config = config;
    config.defaults.guards = Some(GuardIdList(vec!["null".to_string()]));
    let mut issues = Vec::new();
    validate_guard_config(&config, &mut issues);
    assert!(issues.is_empty(), "quoted null must pass normal validation: {issues:?}");

    // Activation lists reject null, empty scalars and wrong container types
    // at every applicable scope.
    for line in [
        "guards: null",
        "guards: ~",
        "guards:",
        "guards: \"\"",
        "guards: \"null\"",
        "guards: {}",
        "guards: 42",
    ] {
        assert!(provider_line(line).is_err(), "provider must reject {line:?}");
        assert!(route_line(line).is_err(), "route must reject {line:?}");
        assert!(defaults_line(line).is_err(), "defaults must reject {line:?}");
    }

    for line in ["guards: [null]", "guards: [1]", "guards: [true]", "guards: [{id: x}]"] {
        assert!(provider_line(line).is_err(), "provider must reject {line:?}");
        assert!(route_line(line).is_err(), "route must reject {line:?}");
        assert!(defaults_line(line).is_err(), "defaults must reject {line:?}");
    }

    let config = provider_line("guards: []").expect("empty provider list must parse");
    assert_eq!(config.providers[0].guards, Some(GuardIdList(Vec::new())));
    let config = route_line("guards: [\"null\"]").expect("quoted null id must parse");
    assert_eq!(config.routes[0].guards, Some(GuardIdList(vec!["null".to_string()])));
    let config = defaults_line("guards: [guard-a]").expect("defaults list must parse");
    assert_eq!(config.defaults.guards, Some(GuardIdList(vec!["guard-a".to_string()])));

    // Carriers reject absent values and wrong types while accepting exactly
    // the five declared spellings.
    for line in [
        "guard_carrier: null",
        "guard_carrier: ~",
        "guard_carrier:",
        "guard_carrier: \"\"",
        "guard_carrier: \"null\"",
        "guard_carrier: []",
        "guard_carrier: {}",
        "guard_carrier: 42",
        "guard_carrier: \"system \"",
        "guard_carrier: single",
    ] {
        assert!(provider_line(line).is_err(), "provider must reject {line:?}");
        assert!(route_line(line).is_err(), "route must reject {line:?}");
    }

    for (value, expected) in [
        ("none", GuardCarrier::None),
        ("system", GuardCarrier::System),
        ("developer", GuardCarrier::Developer),
        ("single-system", GuardCarrier::SingleSystem),
        ("single-developer", GuardCarrier::SingleDeveloper),
    ] {
        let line = format!("guard_carrier: {value}");
        let config = provider_line(&line).expect("provider carrier must parse");
        assert_eq!(config.providers[0].guard_carrier, Some(expected));
        let config = route_line(&line).expect("route carrier must parse");
        assert_eq!(config.routes[0].guard_carrier, Some(expected));
    }
}
