use std::collections::HashSet;

use crate::{
    error::ValidationIssue,
    model::{GuardIdList, LlmConfig, PromptGuardDefinition},
};

const MAX_DEFINITIONS: usize = 64;
const MAX_ACTIVATION_IDS: usize = 16;
const MAX_TEXT_BYTES: usize = 4096;
const MAX_ID_BYTES: usize = 64;
const BUILT_IN_GUARD_ID: &str = "preserve-pkv";
const RESERVED_FRAMING_PREFIX: &str = "[[PKV-GUARD:";
const GUARD_ID_SYNTAX: &str = "^[a-z0-9][a-z0-9_-]{0,63}$";

/// Validates guard definitions and every activation scope before inheritance.
///
/// Overridden lists, disabled providers and disabled routes are validated so
/// a bad reference cannot become dormant configuration. Diagnostics use only
/// field paths, numeric indices and fixed messages; guard text and unknown
/// identifiers are never interpolated.
pub(crate) fn validate_guard_config(config: &LlmConfig, issues: &mut Vec<ValidationIssue>) {
    let definitions = config
        .prompt_guards
        .as_ref()
        .map(|prompt_guards| prompt_guards.definitions.as_slice())
        .unwrap_or(&[]);

    validate_definitions(definitions, issues);

    let mut definition_ids = HashSet::new();
    for definition in definitions {
        definition_ids.insert(definition.id.as_str());
    }
    definition_ids.insert(BUILT_IN_GUARD_ID);

    validate_guard_list("llm.defaults", config.defaults.guards.as_ref(), &definition_ids, issues);

    for (idx, provider) in config.providers.iter().enumerate() {
        validate_guard_list(
            &format!("llm.providers[{idx}]"),
            provider.guards.as_ref(),
            &definition_ids,
            issues,
        );
    }

    for (idx, route) in config.routes.iter().enumerate() {
        validate_guard_list(
            &format!("llm.routes[{idx}]"),
            route.guards.as_ref(),
            &definition_ids,
            issues,
        );
    }
}

fn validate_definitions(
    definitions: &[PromptGuardDefinition],
    issues: &mut Vec<ValidationIssue>,
) {
    let definitions_path = "llm.prompt_guards.definitions";

    if definitions.len() > MAX_DEFINITIONS {
        issues.push(ValidationIssue::new(
            definitions_path,
            "must contain at most 64 definitions",
        ));
    }

    let mut seen_ids = HashSet::new();
    for (idx, definition) in definitions.iter().enumerate() {
        let definition_path = format!("{definitions_path}[{idx}]");
        let id_path = format!("{definition_path}.id");

        if !is_valid_guard_id(&definition.id) {
            issues.push(ValidationIssue::new(
                id_path.clone(),
                format!("must match guard id syntax {GUARD_ID_SYNTAX}"),
            ));
        } else if definition.id == BUILT_IN_GUARD_ID {
            issues.push(ValidationIssue::new(
                id_path.clone(),
                "must not shadow the built-in preserve-pkv guard",
            ));
        }

        if !seen_ids.insert(definition.id.as_str()) {
            issues.push(ValidationIssue::new(id_path, "must be unique"));
        }

        validate_guard_text(&format!("{definition_path}.text"), &definition.text, issues);
    }
}

fn validate_guard_text(path: &str, text: &str, issues: &mut Vec<ValidationIssue>) {
    if text.trim().is_empty() {
        issues.push(ValidationIssue::new(path, "must not be blank"));
    }

    if text.len() > MAX_TEXT_BYTES {
        issues.push(ValidationIssue::new(
            path,
            "must be at most 4096 UTF-8 bytes",
        ));
    }

    if text.bytes().any(is_forbidden_control_byte) {
        issues.push(ValidationIssue::new(
            path,
            "must not contain ASCII control characters other than LF, CR or tab",
        ));
    }

    if text.contains(RESERVED_FRAMING_PREFIX) {
        issues.push(ValidationIssue::new(
            path,
            "must not contain the reserved guard framing prefix",
        ));
    }
}

fn validate_guard_list(
    scope_path: &str,
    list: Option<&GuardIdList>,
    definition_ids: &HashSet<&str>,
    issues: &mut Vec<ValidationIssue>,
) {
    let Some(list) = list else {
        return;
    };

    let list_path = format!("{scope_path}.guards");
    if list.0.len() > MAX_ACTIVATION_IDS {
        issues.push(ValidationIssue::new(
            list_path.clone(),
            "must contain at most 16 ids before deduplication",
        ));
    }

    for (idx, id) in list.0.iter().enumerate() {
        let entry_path = format!("{list_path}[{idx}]");
        if !is_valid_guard_id(id) {
            issues.push(ValidationIssue::new(
                entry_path,
                format!("must match guard id syntax {GUARD_ID_SYNTAX}"),
            ));
            continue;
        }

        if !definition_ids.contains(id.as_str()) {
            issues.push(ValidationIssue::new(
                entry_path,
                "must reference a declared guard or preserve-pkv",
            ));
        }
    }
}

fn is_valid_guard_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_ID_BYTES {
        return false;
    }

    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }

    bytes.iter().all(|byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
    })
}

fn is_forbidden_control_byte(byte: u8) -> bool {
    matches!(byte, 0x00..=0x08 | 0x0b | 0x0c | 0x0e..=0x1f | 0x7f)
}

#[cfg(test)]
#[path = "guards_tests.rs"]
mod tests;
