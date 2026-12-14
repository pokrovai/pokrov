use std::path::{Path, PathBuf};

use pokrov_core::rehydrate::MAX_SUBSTITUTION_BYTES;

use crate::{
    error::{ConfigError, ValidationIssue},
    model::RuntimeConfig,
    validate::validate_runtime_config,
};

const BASE_PATH: &str = "sanitization.profiles.custom.custom_rules[0].dictionary";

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

fn fixture(entries: &[(&str, &str)], rehydration_key: Option<&Path>) -> RuntimeConfig {
    let key_line = rehydration_key
        .map(|path| format!("  rehydration_key: \"file:{}\"\n", path.display()))
        .unwrap_or_default();
    let custom_rules = if entries.is_empty() {
        String::new()
    } else {
        let mut block = String::from(
            "      custom_rules:
        - id: words
          category: custom
          action: dictionary
          dictionary:
",
        );
        for (key, value) in entries {
            block.push_str(&format!("            \"{key}\": \"{value}\"\n"));
        }
        block
    };
    let yaml = format!(
        "{HEADER}{key_line}  profiles:
    custom:
      categories:
        secrets: mask
        pii: allow
        corporate_markers: allow
{custom_rules}"
    );

    serde_yaml::from_str(&yaml).expect("dictionary validation fixture must parse")
}

fn fixture_with_rules(rules: &[&[(&str, &str)]], rehydration_key: Option<&Path>) -> RuntimeConfig {
    let key_line = rehydration_key
        .map(|path| format!("  rehydration_key: \"file:{}\"\n", path.display()))
        .unwrap_or_default();
    let mut custom_rules = String::from("      custom_rules:\n");
    for (idx, entries) in rules.iter().enumerate() {
        custom_rules.push_str(&format!(
            "        - id: words-{idx}
          category: custom
          action: dictionary
          dictionary:
"
        ));
        for (key, value) in entries.iter() {
            custom_rules.push_str(&format!("            \"{key}\": \"{value}\"\n"));
        }
    }
    let yaml = format!(
        "{HEADER}{key_line}  profiles:
    custom:
      categories:
        secrets: mask
        pii: allow
        corporate_markers: allow
{custom_rules}"
    );

    serde_yaml::from_str(&yaml).expect("dictionary validation fixture must parse")
}

fn write_key_file(test_name: &str) -> PathBuf {
    // File refs keep the test independent of process environment; the test
    // name keeps parallel tests from sharing one path.
    let path = std::env::temp_dir()
        .join(format!("pokrov-validate-substitutions-{test_name}-{}.key", std::process::id()));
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

fn issues_for(entries: &[(&str, &str)], rehydration_key: Option<&Path>) -> Vec<ValidationIssue> {
    issues_for_config(&fixture(entries, rehydration_key))
}

#[test]
fn accepts_valid_map_with_resolvable_key() {
    let key_path = write_key_file("valid");
    let issues = issues_for(&[("secret", "с3кр3т"), ("api_key", "ключ-1")], Some(&key_path));
    assert!(issues.is_empty(), "expected a valid map, got {issues:?}");
    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_a_word_repeated_in_two_dictionary_rules() {
    let key_path = write_key_file("cross-rule-duplicate");
    let config =
        fixture_with_rules(&[&[("secret", "st4nd-1")], &[("Secret", "st4nd-2")]], Some(&key_path));
    let issues = issues_for_config(&config);

    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].field, "sanitization.profiles.custom.custom_rules[1].dictionary[0].key");
    assert_eq!(
        issues[0].message,
        "must be unique across the dictionary rules of a profile ignoring case"
    );

    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_dictionary_rule_without_rehydration_key() {
    let issues = issues_for(&[("secret", "с3кр3т")], None);
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].field, "sanitization.rehydration_key");
    assert_eq!(issues[0].message, "must be set when any profile uses action token or dictionary");
}

#[test]
fn rejects_empty_key_and_empty_value() {
    let key_path = write_key_file("empty");
    let issues = issues_for(&[("", "stand-in-value"), ("ok", "")], Some(&key_path));
    assert_eq!(issues.len(), 2, "{issues:?}");
    assert_eq!(issues[0].field, format!("{BASE_PATH}[0].key"));
    assert_eq!(issues[0].message, "must not be empty");
    assert_eq!(issues[1].field, format!("{BASE_PATH}[1].value"));
    assert_eq!(issues[1].message, "must not be empty");
    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_control_characters() {
    let key_path = write_key_file("control");
    // The escapes live in the YAML source so the parsed map holds U+0009 in a
    // value and U+007F in a key.
    let issues = issues_for(&[("alpha", "va\\tlue"), ("del\\u007fkey", "okay")], Some(&key_path));
    assert_eq!(issues.len(), 2, "{issues:?}");
    assert_eq!(issues[0].field, format!("{BASE_PATH}[0].value"));
    assert!(issues[0].message.contains("control characters"));
    assert_eq!(issues[1].field, format!("{BASE_PATH}[1].key"));
    assert!(issues[1].message.contains("control characters"));
    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_value_over_64_bytes_and_accepts_exactly_64() {
    let key_path = write_key_file("max-bytes");

    let too_long = "a".repeat(65);
    let issues = issues_for(&[("secret", too_long.as_str())], Some(&key_path));
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].field, format!("{BASE_PATH}[0].value"));
    assert!(issues[0].message.contains("64"), "{issues:?}");

    let exact = "b".repeat(64);
    let issues = issues_for(&[("secret", exact.as_str())], Some(&key_path));
    assert!(issues.is_empty(), "a 64-byte value is allowed, got {issues:?}");
    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_value_that_expands_beyond_the_bound_when_case_mapped() {
    let key_path = write_key_file("case-mapped-expansion");
    // 32 copies of U+0390 occupy 64 bytes as written, while its upper-case
    // form is three characters per input character.
    let value = "\u{0390}".repeat(32);
    assert_eq!(value.len(), 64);

    let issues = issues_for(&[("secret", value.as_str())], Some(&key_path));
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].field, format!("{BASE_PATH}[0].value"));
    assert_eq!(
        issues[0].message,
        format!("must stay within {MAX_SUBSTITUTION_BYTES} bytes after any change of case")
    );
    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_value_without_a_cased_character() {
    let key_path = write_key_file("uncased-value");
    let issues = issues_for(&[("secret", "123456")], Some(&key_path));
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].field, format!("{BASE_PATH}[0].value"));
    assert_eq!(issues[0].message, "must contain at least one cased character");
    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_value_shorter_than_four_bytes() {
    let key_path = write_key_file("short-value");

    let issues = issues_for(&[("secret", "abc")], Some(&key_path));
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].field, format!("{BASE_PATH}[0].value"));
    assert_eq!(issues[0].message, "must be at least 4 bytes");

    let issues = issues_for(&[("secret", "abcd")], Some(&key_path));
    assert!(issues.is_empty(), "a 4-byte value is allowed, got {issues:?}");
    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_values_containing_marker_syntax() {
    let key_path = write_key_file("marker-syntax");
    let issues = issues_for(&[("alpha", "x__PKV_y"), ("beta", "[PKV_x")], Some(&key_path));
    assert_eq!(issues.len(), 2, "{issues:?}");
    assert_eq!(issues[0].field, format!("{BASE_PATH}[0].value"));
    assert!(issues[0].message.contains("marker"));
    assert_eq!(issues[1].field, format!("{BASE_PATH}[1].value"));
    assert!(issues[1].message.contains("marker"));
    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_value_equal_to_any_key() {
    let key_path = write_key_file("value-equals-key");
    // The first value repeats its own key exactly; the second matches another
    // entry's key ignoring case.
    let issues = issues_for(
        &[("gamma", "gamma"), ("other", "SECRET"), ("secret", "с3кр3т")],
        Some(&key_path),
    );
    assert_eq!(issues.len(), 2, "{issues:?}");
    assert_eq!(issues[0].field, format!("{BASE_PATH}[0].value"));
    assert_eq!(issues[1].field, format!("{BASE_PATH}[1].value"));
    assert!(issues.iter().all(|issue| issue.message.contains("key")));
    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_value_containing_a_key() {
    let key_path = write_key_file("value-contains-key");
    // The first value hides its own key; the last hides another entry's key,
    // both with different case than the configured key.
    let issues = issues_for(
        &[("alpha", "keep-ALPHA-here"), ("beta", "plain"), ("gamma", "wrap-BETA-inner")],
        Some(&key_path),
    );
    assert_eq!(issues.len(), 2, "{issues:?}");
    assert_eq!(issues[0].field, format!("{BASE_PATH}[0].value"));
    assert_eq!(issues[1].field, format!("{BASE_PATH}[2].value"));
    for issue in &issues {
        assert_eq!(issue.message, "must not contain a substitution key ignoring case");
    }

    let rendered = issues
        .iter()
        .map(|issue| format!("{}: {}", issue.field, issue.message))
        .collect::<Vec<_>>()
        .join("; ");
    for leaked in
        ["alpha", "ALPHA", "beta", "BETA", "gamma", "keep-ALPHA-here", "plain", "wrap-BETA-inner"]
    {
        assert!(!rendered.contains(leaked), "{leaked} leaked into {rendered}");
    }
    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_duplicate_keys_ignoring_case() {
    let key_path = write_key_file("duplicate-keys");
    // "SECRET" sorts before "secret", so the later entry is the lower-case key.
    let issues = issues_for(&[("secret", "one1"), ("SECRET", "two2")], Some(&key_path));
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].field, format!("{BASE_PATH}[1].key"));
    assert_eq!(issues[0].message, "must be unique across entries ignoring case");
    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_value_that_occurs_inside_a_key() {
    let key_path = write_key_file("value-inside-key");
    // The first value reassembles another entry's key; the second matches its
    // own key as a substring.
    let issues = issues_for(
        &[("alpha", "top_"), ("beta_value", "beta"), ("top_secret", "zeta1")],
        Some(&key_path),
    );
    assert_eq!(issues.len(), 2, "{issues:?}");
    assert_eq!(issues[0].field, format!("{BASE_PATH}[0].value"));
    assert_eq!(issues[1].field, format!("{BASE_PATH}[1].value"));
    for issue in &issues {
        assert_eq!(issue.message, "must not occur inside a substitution key ignoring case");
    }
    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_values_that_collide_in_another_case_form() {
    let key_path = write_key_file("case-form-collision");
    // U+00DF upper-cases to "SS", so these values mint the same UPPER stand-in.
    let issues = issues_for(&[("alpha", "ßß"), ("beta", "ssss")], Some(&key_path));
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].field, format!("{BASE_PATH}[1].value"));
    assert_eq!(issues[0].message, "must be unique across entries ignoring case");
    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_case_insensitive_duplicate_values() {
    let key_path = write_key_file("duplicate-values");
    let issues = issues_for(&[("alpha", "Value"), ("beta", "value")], Some(&key_path));
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].field, format!("{BASE_PATH}[1].value"));
    assert!(issues[0].message.contains("unique"));
    std::fs::remove_file(&key_path).ok();
}

#[test]
fn rejects_prefix_related_values() {
    let key_path = write_key_file("prefix-values");
    let issues = issues_for(&[("alpha", "с3кр3т"), ("beta", "с3кр3тs")], Some(&key_path));
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].field, format!("{BASE_PATH}[0].value"));
    assert!(issues[0].message.contains("prefix"));
    std::fs::remove_file(&key_path).ok();
}

#[test]
fn profile_without_dictionary_rule_needs_no_rehydration_key() {
    let issues = issues_for(&[], None);
    assert!(
        issues.is_empty(),
        "a profile without a dictionary rule must not require a key, got {issues:?}"
    );
}

#[test]
fn issues_never_echo_key_or_value_text() {
    let key_path = write_key_file("no-echo");
    let long_value = format!("sentinel-value-9f3a{}", "x".repeat(64));
    let issues = issues_for(
        &[
            ("sentinel-key-9f3a", long_value.as_str()),
            ("sentinel-key-2b7c", "sentinel-value-2b7c__PKV_"),
            ("sentinel-key-3c9d", "sentinel\\u0001value"),
        ],
        Some(&key_path),
    );
    assert_eq!(issues.len(), 3, "{issues:?}");

    let rendered = issues
        .iter()
        .map(|issue| format!("{}: {}", issue.field, issue.message))
        .collect::<Vec<_>>()
        .join("; ");
    for sentinel in [
        "sentinel-key-9f3a",
        "sentinel-value-9f3a",
        "sentinel-key-2b7c",
        "sentinel-value-2b7c",
        "sentinel-key-3c9d",
        "sentinel-value",
    ] {
        assert!(!rendered.contains(sentinel), "{sentinel} leaked into {rendered}");
    }
    std::fs::remove_file(&key_path).ok();
}
