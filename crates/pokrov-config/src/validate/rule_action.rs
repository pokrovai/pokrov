use std::collections::HashSet;

use pokrov_core::rehydrate::REVERSIBLE_TEMPLATE;
use regex::Regex;

use super::dictionary;
use crate::{
    error::ValidationIssue,
    model::{
        CategoryAction, CustomRuleConfig, DeterministicRecognizerConfig, RuleAction,
        SanitizationProfile,
    },
};

/// Marker templates the engine reserves for its own replacements; a configured
/// constant carrying one would be reinterpreted on the way upstream.
const RESERVED_CONSTANT_TEMPLATES: [&str; 2] = [REVERSIBLE_TEMPLATE, "[ID_HASH]"];

/// Prefix of every reserved marker, including the substitution placeholders
/// the engine mints for dictionary rules.
const RESERVED_CONSTANT_PREFIX: &str = "[PKV_";

/// Validates one custom rule: identity, the pattern required by every action
/// except `dictionary`, and the single data field the action owns.
pub(super) fn validate_custom_rule(
    profile_id: &str,
    idx: usize,
    allow_empty_matches: bool,
    rule: &CustomRuleConfig,
    issues: &mut Vec<ValidationIssue>,
) {
    let base_path = format!("sanitization.profiles.{profile_id}.custom_rules[{idx}]");

    if rule.id.trim().is_empty() {
        issues.push(ValidationIssue::new(format!("{base_path}.id"), "must not be empty"));
    }

    validate_pattern(&base_path, allow_empty_matches, rule, issues);
    validate_rule_constant(&base_path, rule, issues);
    validate_rule_dictionary(&base_path, rule, issues);
}

/// Validates the `pattern` field against the rule's action.
fn validate_pattern(
    base_path: &str,
    allow_empty_matches: bool,
    rule: &CustomRuleConfig,
    issues: &mut Vec<ValidationIssue>,
) {
    let path = format!("{base_path}.pattern");

    if rule.action == RuleAction::Dictionary {
        if rule.pattern.is_some() {
            issues.push(ValidationIssue::new(path, "must not be set when action is dictionary"));
        }
        return;
    }

    let Some(pattern) = rule.pattern.as_deref() else {
        issues.push(ValidationIssue::new(path, "is required unless action is dictionary"));
        return;
    };
    if pattern.trim().is_empty() {
        issues.push(ValidationIssue::new(path, "must not be empty"));
        return;
    }

    let Ok(matcher) = Regex::new(pattern) else {
        issues.push(ValidationIssue::new(path, "must be a valid regular expression"));
        return;
    };
    if !allow_empty_matches && matcher.is_match("") {
        issues.push(ValidationIssue::new(
            path,
            "must not produce empty matches unless allow_empty_matches=true",
        ));
    }
}

/// Validates that `constant` is present exactly for `action: constant` and
/// carries usable text.
fn validate_rule_constant(
    base_path: &str,
    rule: &CustomRuleConfig,
    issues: &mut Vec<ValidationIssue>,
) {
    let path = format!("{base_path}.constant");

    if rule.action == RuleAction::Constant {
        if rule.constant.is_none() {
            issues.push(ValidationIssue::new(&path, "is required when action is constant"));
        } else {
            validate_constant(&path, rule.constant.as_deref(), issues);
        }
    } else if rule.constant.is_some() {
        issues.push(ValidationIssue::new(&path, "is allowed only when action is constant"));
    }
}

/// Validates that `dictionary` is present exactly for `action: dictionary` and
/// carries usable entries.
fn validate_rule_dictionary(
    base_path: &str,
    rule: &CustomRuleConfig,
    issues: &mut Vec<ValidationIssue>,
) {
    let path = format!("{base_path}.dictionary");

    if rule.action == RuleAction::Dictionary {
        match rule.dictionary.as_ref() {
            None => {
                issues.push(ValidationIssue::new(&path, "is required when action is dictionary"))
            }
            Some(words) if words.is_empty() => {
                issues.push(ValidationIssue::new(&path, "must contain at least one word"))
            }
            Some(words) => dictionary::validate_dictionary(&path, words, issues),
        }
    } else if rule.dictionary.is_some() {
        issues.push(ValidationIssue::new(&path, "is allowed only when action is dictionary"));
    }
}

/// Validates the action and `constant` field of a deterministic recognizer.
pub(super) fn validate_recognizer_action(
    base_path: &str,
    recognizer: &DeterministicRecognizerConfig,
    issues: &mut Vec<ValidationIssue>,
) {
    if recognizer.action == RuleAction::Dictionary {
        issues.push(ValidationIssue::new(
            format!("{base_path}.action"),
            "action dictionary is not supported for deterministic_recognizers",
        ));
    }

    let path = format!("{base_path}.constant");
    if recognizer.action == RuleAction::Constant {
        if recognizer.constant.is_none() {
            issues.push(ValidationIssue::new(&path, "is required when action is constant"));
        } else {
            validate_constant(&path, recognizer.constant.as_deref(), issues);
        }
    } else if recognizer.constant.is_some() {
        issues.push(ValidationIssue::new(&path, "is allowed only when action is constant"));
    }
}

/// Validates the text of a present `constant` field.
pub(super) fn validate_constant(
    path: &str,
    value: Option<&str>,
    issues: &mut Vec<ValidationIssue>,
) {
    let Some(value) = value else {
        return;
    };

    if value.trim().is_empty() {
        issues.push(ValidationIssue::new(path, "must not be empty"));
        return;
    }

    let reserved =
        RESERVED_CONSTANT_TEMPLATES.contains(&value) || value.starts_with(RESERVED_CONSTANT_PREFIX);
    if reserved {
        issues.push(ValidationIssue::new(path, "must not use reserved [PKV_ marker syntax"));
    }
}

/// Rejects a word that an earlier dictionary rule of the same profile already
/// declares, ignoring case. Both rules would match the same text and only one
/// of them could ever fire for it.
pub(super) fn validate_dictionary_uniqueness(
    profile_id: &str,
    rules: &[CustomRuleConfig],
    issues: &mut Vec<ValidationIssue>,
) {
    let mut seen_words: HashSet<String> = HashSet::new();
    for (idx, rule) in rules.iter().enumerate() {
        if rule.action != RuleAction::Dictionary {
            continue;
        }
        let Some(words) = rule.dictionary.as_ref() else {
            continue;
        };
        for (word_idx, word) in words.keys().enumerate() {
            if !word.is_empty() && seen_words.contains(&word.to_lowercase()) {
                issues.push(ValidationIssue::new(
                    format!(
                        "sanitization.profiles.{profile_id}.custom_rules[{idx}].dictionary[{word_idx}].key"
                    ),
                    "must be unique across the dictionary rules of a profile ignoring case",
                ));
            }
        }
        seen_words.extend(words.keys().map(|word| word.to_lowercase()));
    }
}

/// Whether a profile needs key material for reversible `token` or `dictionary`
/// output, regardless of whether the producing rule is enabled.
pub(crate) fn profile_uses_rehydration_key(profile: &SanitizationProfile) -> bool {
    profile.categories.pii == CategoryAction::Token
        || profile
            .custom_rules
            .iter()
            .any(|rule| matches!(rule.action, RuleAction::Token | RuleAction::Dictionary))
        || profile
            .deterministic_recognizers
            .iter()
            .any(|recognizer| recognizer.action == RuleAction::Token)
}

#[cfg(test)]
#[path = "rule_action_tests.rs"]
mod tests;
