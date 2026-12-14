use std::path::{Path, PathBuf};

use crate::{
    error::{ConfigError, ValidationIssue},
    model::RuntimeConfig,
    validate::validate_runtime_config,
};

// Only sections without serde defaults are spelled out; the minimal, strict
// and custom profiles keep their default values unless overridden below.
const HEADER: &str = r#"server:
  host: 127.0.0.1
  port: 8080
logging:
  level: info
  format: json
shutdown:
  drain_timeout_ms: 1000
  grace_period_ms: 1000
sanitization:
  enabled: true
  default_profile: custom
"#;

const DEFAULT_CATEGORIES: &str = "      categories:
        secrets: mask
        pii: allow
        corporate_markers: allow
";

fn categories_yaml(
    secrets: &str,
    pii: &str,
    corporate_markers: &str,
    custom: Option<&str>,
) -> String {
    let mut block = format!(
        "      categories:
        secrets: {secrets}
        pii: {pii}
        corporate_markers: {corporate_markers}
"
    );
    if let Some(custom) = custom {
        block.push_str(&format!("        custom: {custom}\n"));
    }
    block
}

fn fixture_with_body(body: &str, rehydration_key: Option<&Path>) -> RuntimeConfig {
    let key_line = rehydration_key
        .map(|path| format!("  rehydration_key: \"file:{}\"\n", path.display()))
        .unwrap_or_default();
    let yaml = format!(
        "{HEADER}{key_line}  profiles:
    custom:
{body}"
    );

    serde_yaml::from_str(&yaml).expect("rule action validation fixture must parse")
}

fn fixture(custom_rules: &str, rehydration_key: Option<&Path>) -> RuntimeConfig {
    let block = if custom_rules.is_empty() {
        String::new()
    } else {
        format!("      custom_rules:\n{custom_rules}")
    };

    fixture_with_body(&format!("{DEFAULT_CATEGORIES}{block}"), rehydration_key)
}

fn fixture_with_recognizers(recognizers: &str, rehydration_key: Option<&Path>) -> RuntimeConfig {
    fixture_with_body(
        &format!("{DEFAULT_CATEGORIES}      deterministic_recognizers:\n{recognizers}"),
        rehydration_key,
    )
}

fn custom_rule(
    id: &str,
    action: &str,
    pattern: Option<&str>,
    constant: Option<&str>,
    dictionary: Option<&[(&str, &str)]>,
) -> String {
    let mut block =
        format!("      - id: {id}\n        category: custom\n        action: {action}\n");
    if let Some(pattern) = pattern {
        block.push_str(&format!("        pattern: '{pattern}'\n"));
    }
    if let Some(constant) = constant {
        block.push_str(&format!("        constant: '{constant}'\n"));
    }
    if let Some(entries) = dictionary {
        if entries.is_empty() {
            block.push_str("        dictionary: {}\n");
        } else {
            block.push_str("        dictionary:\n");
            for (word, stand_in) in entries {
                block.push_str(&format!("            '{word}': '{stand_in}'\n"));
            }
        }
    }
    block
}

fn recognizer(id: &str, action: &str, constant: Option<&str>) -> String {
    let mut block =
        format!("        - id: {id}\n          category: custom\n          action: {action}\n");
    if let Some(constant) = constant {
        block.push_str(&format!("          constant: '{constant}'\n"));
    }
    block
}

fn write_key_file(test_name: &str) -> PathBuf {
    // File refs keep the test independent of process environment; the test
    // name keeps parallel tests from sharing one path.
    let path = std::env::temp_dir()
        .join(format!("pokrov-validate-rule-action-{test_name}-{}.key", std::process::id()));
    std::fs::write(&path, "unit-test-key-material-0123456789abcdef")
        .expect("temp key file should be written");
    path
}

fn issues_for_config(config: &RuntimeConfig) -> Vec<ValidationIssue> {
    match validate_runtime_config(config, Path::new("config.yaml")) {
        Ok(()) => Vec::new(),
        Err(ConfigError::Validation { issues, .. }) => issues,
        Err(other) => panic!("unexpected config error: {other}"),
    }
}

fn assert_single_issue(config: &RuntimeConfig, field: &str, message: &str) {
    let issues = issues_for_config(config);
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].field, field);
    assert_eq!(issues[0].message, message);
}

fn assert_parse_error(body: &str, expected: &str) {
    let yaml = format!(
        "{HEADER}  profiles:
    custom:
{body}"
    );

    let rendered = serde_yaml::from_str::<RuntimeConfig>(&yaml)
        .expect_err("an invalid spelling must fail configuration deserialization")
        .to_string();
    assert!(rendered.contains(expected), "{rendered}");
}

#[test]
fn accepts_each_action_with_exactly_its_fields() {
    let key_path = write_key_file("each-action");
    let pattern = Some(r"\bsecret\b");
    let rules = [
        custom_rule("allow", "allow", pattern, None, None),
        custom_rule("mask", "mask", pattern, None, None),
        custom_rule("redact", "redact", pattern, None, None),
        custom_rule("block", "block", pattern, None, None),
        custom_rule("token", "token", pattern, None, None),
        custom_rule("hash", "hash", pattern, None, None),
        custom_rule("constant", "constant", pattern, Some("CONST"), None),
        custom_rule("dictionary", "dictionary", None, None, Some(&[("secret", "st4nd-in")])),
    ]
    .concat();

    let issues = issues_for_config(&fixture(&rules, Some(&key_path)));
    assert!(issues.is_empty(), "expected every action to validate, got {issues:?}");

    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_missing_pattern_unless_dictionary() {
    let key_path = write_key_file("missing-pattern");
    let actions = ["allow", "mask", "redact", "block", "token", "hash", "constant"];
    let mut rules = String::new();
    for action in actions {
        let constant = (action == "constant").then_some("CONST");
        rules.push_str(&custom_rule(action, action, None, constant, None));
    }
    rules.push_str(&custom_rule(
        "dictionary",
        "dictionary",
        None,
        None,
        Some(&[("secret", "st4nd-in")]),
    ));

    let issues = issues_for_config(&fixture(&rules, Some(&key_path)));
    assert_eq!(issues.len(), actions.len(), "{issues:?}");
    for (idx, issue) in issues.iter().enumerate() {
        assert_eq!(
            issue.field,
            format!("sanitization.profiles.custom.custom_rules[{idx}].pattern")
        );
        assert_eq!(issue.message, "is required unless action is dictionary");
    }

    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_pattern_on_dictionary_rule() {
    let key_path = write_key_file("dictionary-pattern");
    let rules = custom_rule(
        "dictionary",
        "dictionary",
        Some(r"\bsecret\b"),
        None,
        Some(&[("secret", "st4nd-in")]),
    );

    assert_single_issue(
        &fixture(&rules, Some(&key_path)),
        "sanitization.profiles.custom.custom_rules[0].pattern",
        "must not be set when action is dictionary",
    );

    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_constant_field_misuse() {
    let key_path = write_key_file("constant-misuse");
    let actions = ["allow", "mask", "redact", "block", "token", "hash", "dictionary"];
    let mut rules = String::new();
    for action in actions {
        let pattern = (action != "dictionary").then_some(r"\bsecret\b");
        let dictionary = (action == "dictionary").then_some([("secret", "st4nd-in")]);
        rules.push_str(&custom_rule(
            action,
            action,
            pattern,
            Some("CONST"),
            dictionary.as_ref().map(|entries| entries.as_slice()),
        ));
    }
    rules.push_str(&custom_rule("constant", "constant", Some(r"\bsecret\b"), None, None));

    let issues = issues_for_config(&fixture(&rules, Some(&key_path)));
    assert_eq!(issues.len(), actions.len() + 1, "{issues:?}");
    for (idx, issue) in issues.iter().enumerate().take(actions.len()) {
        assert_eq!(
            issue.field,
            format!("sanitization.profiles.custom.custom_rules[{idx}].constant")
        );
        assert_eq!(issue.message, "is allowed only when action is constant");
    }
    let required = &issues[actions.len()];
    assert_eq!(
        required.field,
        format!("sanitization.profiles.custom.custom_rules[{}].constant", actions.len())
    );
    assert_eq!(required.message, "is required when action is constant");

    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_empty_constant() {
    let rules = custom_rule("constant", "constant", Some(r"\bsecret\b"), Some(""), None);

    assert_single_issue(
        &fixture(&rules, None),
        "sanitization.profiles.custom.custom_rules[0].constant",
        "must not be empty",
    );
}

#[test]
fn rejects_reserved_constant_syntax() {
    let constants = ["[PKV_TOKEN]", "[ID_HASH]", "[PKV_SUBST:x]"];
    let mut rules = String::new();
    for (idx, constant) in constants.iter().enumerate() {
        rules.push_str(&custom_rule(
            &format!("constant-{idx}"),
            "constant",
            Some(r"\bsecret\b"),
            Some(constant),
            None,
        ));
    }

    let issues = issues_for_config(&fixture(&rules, None));
    assert_eq!(issues.len(), constants.len(), "{issues:?}");
    for (idx, issue) in issues.iter().enumerate() {
        assert_eq!(
            issue.field,
            format!("sanitization.profiles.custom.custom_rules[{idx}].constant")
        );
        assert_eq!(issue.message, "must not use reserved [PKV_ marker syntax");
    }
}

#[test]
fn rejects_dictionary_field_misuse() {
    let key_path = write_key_file("dictionary-misuse");
    let actions = ["allow", "mask", "redact", "block", "token", "hash", "constant"];
    let mut rules = String::new();
    for action in actions {
        let constant = (action == "constant").then_some("CONST");
        rules.push_str(&custom_rule(
            action,
            action,
            Some(r"\bsecret\b"),
            constant,
            Some(&[("word", "st4nd-in")]),
        ));
    }
    rules.push_str(&custom_rule("dictionary", "dictionary", None, None, None));

    let issues = issues_for_config(&fixture(&rules, Some(&key_path)));
    assert_eq!(issues.len(), actions.len() + 1, "{issues:?}");
    for (idx, issue) in issues.iter().enumerate().take(actions.len()) {
        assert_eq!(
            issue.field,
            format!("sanitization.profiles.custom.custom_rules[{idx}].dictionary")
        );
        assert_eq!(issue.message, "is allowed only when action is dictionary");
    }
    let required = &issues[actions.len()];
    assert_eq!(
        required.field,
        format!("sanitization.profiles.custom.custom_rules[{}].dictionary", actions.len())
    );
    assert_eq!(required.message, "is required when action is dictionary");

    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_empty_dictionary() {
    let key_path = write_key_file("empty-dictionary");
    let rules = custom_rule("dictionary", "dictionary", None, None, Some(&[]));

    assert_single_issue(
        &fixture(&rules, Some(&key_path)),
        "sanitization.profiles.custom.custom_rules[0].dictionary",
        "must contain at least one word",
    );

    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_dictionary_action_for_recognizers() {
    let recognizers = recognizer("words", "dictionary", None);

    assert_single_issue(
        &fixture_with_recognizers(&recognizers, None),
        "sanitization.profiles.custom.deterministic_recognizers[0].action",
        "action dictionary is not supported for deterministic_recognizers",
    );
}

#[test]
fn requires_constant_for_constant_recognizers() {
    let recognizers = recognizer("constant", "constant", None);

    assert_single_issue(
        &fixture_with_recognizers(&recognizers, None),
        "sanitization.profiles.custom.deterministic_recognizers[0].constant",
        "is required when action is constant",
    );
}

#[test]
fn rejects_constant_on_other_recognizer_actions() {
    let key_path = write_key_file("recognizer-constant-misuse");
    for action in ["allow", "mask", "redact", "block", "token", "hash"] {
        let recognizers = recognizer("rule", action, Some("CONST"));
        let issues = issues_for_config(&fixture_with_recognizers(&recognizers, Some(&key_path)));
        assert_eq!(issues.len(), 1, "{action}: {issues:?}");
        assert_eq!(
            issues[0].field,
            "sanitization.profiles.custom.deterministic_recognizers[0].constant"
        );
        assert_eq!(issues[0].message, "is allowed only when action is constant");
    }

    let recognizers = recognizer("rule", "dictionary", Some("CONST"));
    let issues = issues_for_config(&fixture_with_recognizers(&recognizers, None));
    assert_eq!(issues.len(), 2, "{issues:?}");
    assert_eq!(issues[0].field, "sanitization.profiles.custom.deterministic_recognizers[0].action");
    assert_eq!(
        issues[0].message,
        "action dictionary is not supported for deterministic_recognizers"
    );
    assert_eq!(
        issues[1].field,
        "sanitization.profiles.custom.deterministic_recognizers[0].constant"
    );
    assert_eq!(issues[1].message, "is allowed only when action is constant");

    std::fs::remove_file(&key_path).ok();
}

#[test]
fn token_category_action_is_limited_to_pii() {
    let key_path = write_key_file("token-category");
    let pii_token = categories_yaml("mask", "token", "mask", None);
    let issues = issues_for_config(&fixture_with_body(&pii_token, Some(&key_path)));
    assert!(issues.is_empty(), "token is valid for pii, got {issues:?}");

    for (category, body) in [
        ("secrets", categories_yaml("token", "allow", "mask", None)),
        ("corporate_markers", categories_yaml("mask", "allow", "token", None)),
        ("custom", categories_yaml("mask", "allow", "mask", Some("token"))),
    ] {
        let issues = issues_for_config(&fixture_with_body(&body, None));
        assert_eq!(issues.len(), 1, "{category}: {issues:?}");
        assert_eq!(issues[0].field, format!("sanitization.profiles.custom.categories.{category}"));
        assert_eq!(issues[0].message, "token action is allowed only for the pii category");
    }

    std::fs::remove_file(&key_path).ok();
}

#[test]
fn requires_rehydration_key_for_token_or_dictionary() {
    let message = "must be set when any profile uses action token or dictionary";
    let rule_token = custom_rule("token", "token", Some(r"\bsecret\b"), None, None);
    let rule_dictionary =
        custom_rule("dictionary", "dictionary", None, None, Some(&[("secret", "st4nd-in")]));
    // A disabled producer still requires the key, exactly like an enabled one.
    let disabled = |rule: &str| format!("{rule}        enabled: false\n");
    let cases = [
        fixture(&rule_token, None),
        fixture(&disabled(&rule_token), None),
        fixture_with_recognizers(&recognizer("token", "token", None), None),
        fixture_with_body(&categories_yaml("mask", "token", "mask", None), None),
        fixture(&rule_dictionary, None),
        fixture(&disabled(&rule_dictionary), None),
    ];

    for config in cases {
        assert_single_issue(&config, "sanitization.rehydration_key", message);
    }
}

#[test]
fn accepts_missing_key_without_token_or_dictionary() {
    let rules = [
        custom_rule("mask", "mask", Some(r"\bsecret\b"), None, None),
        custom_rule("hash", "hash", Some(r"\bsecret\b"), None, None),
        custom_rule("constant", "constant", Some(r"\bsecret\b"), Some("CONST"), None),
    ]
    .concat();

    let issues = issues_for_config(&fixture(&rules, None));
    assert!(issues.is_empty(), "no token or dictionary means no key, got {issues:?}");
}

#[test]
fn rejects_unknown_fields_and_old_spellings_at_load() {
    let rule = |action: &str, extra: &str| {
        format!(
            "{DEFAULT_CATEGORIES}      custom_rules:
        - id: legacy
          category: custom
          pattern: 'abc'
          action: {action}
{extra}"
        )
    };

    assert_parse_error(&rule("replace", ""), "unknown variant");
    assert_parse_error(
        "      categories:
        secrets: mask
        pii: replace
        corporate_markers: mask
",
        "unknown variant",
    );
    assert_parse_error(
        "      categories:
        secrets: mask
        pii: pkv
        corporate_markers: mask
",
        "unknown variant",
    );
    assert_parse_error(&rule("mask", "          replacement: '[PKV_TOKEN]'\n"), "unknown field");
    assert_parse_error(
        &format!(
            "{DEFAULT_CATEGORIES}      reversible_substitutions:
        secret: 'с3кр3т'
"
        ),
        "unknown field",
    );
    assert_parse_error(&rule("mask", "          stray_option: true\n"), "unknown field");
    assert_parse_error(
        "      categories:
        secrets: mask
        pii: allow
        corporate_markers: mask
        stray_option: mask
",
        "unknown field",
    );
    assert_parse_error(
        &format!(
            "{DEFAULT_CATEGORIES}      deterministic_recognizers:
        - id: legacy
          category: custom
          action: mask
          replacement: '[PKV_TOKEN]'
"
        ),
        "unknown field",
    );
}

#[test]
fn debug_never_prints_dictionary_words_or_stand_ins() {
    let key_path = write_key_file("debug");
    let rules = custom_rule(
        "dictionary",
        "dictionary",
        None,
        None,
        Some(&[("sentinel-word-4d2a", "sentinel-st4nd-7b3c")]),
    );
    let config = fixture(&rules, Some(&key_path));
    let rule = &config.sanitization.profiles.custom.custom_rules[0];

    let rule_debug = format!("{rule:?}");
    let config_debug = format!("{config:?}");
    for rendered in [&rule_debug, &config_debug] {
        assert!(!rendered.contains("sentinel-word-4d2a"), "{rendered}");
        assert!(!rendered.contains("sentinel-st4nd-7b3c"), "{rendered}");
    }
    assert!(rule_debug.contains("dictionary: 1"), "{rule_debug}");

    std::fs::remove_file(&key_path).ok();
}
