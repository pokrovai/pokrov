use std::collections::{BTreeMap, BTreeSet};

use pokrov_core::rehydrate::MAX_SUBSTITUTION_BYTES;

use crate::error::ValidationIssue;

/// Marker prefixes the restore engine reserves for minted tokens and
/// substitution placeholders; they must never occur inside a stand-in value.
const MARKER_PREFIXES: [&str; 2] = ["__PKV_", "[PKV_"];

/// Shortest stand-in; shorter text would be restored wherever it happens to
/// occur in a response, including protocol string values.
const MIN_SUBSTITUTION_VALUE_BYTES: usize = 4;

/// One usable entry reduced to the case forms every cross-entry check compares.
struct EntryForms {
    index: usize,
    lower_key: String,
    key_forms: Vec<String>,
    value_forms: Vec<String>,
}

impl EntryForms {
    fn new(index: usize, key: &str, value: &str) -> Self {
        Self {
            index,
            lower_key: key.to_lowercase(),
            key_forms: case_forms(key),
            value_forms: case_forms(value),
        }
    }
}

/// Validates one dictionary rule's literal word → stand-in value map.
///
/// Every diagnostic names the entry by its position in key order and never
/// interpolates word or stand-in text: both are operator secrets, and a value
/// that appears only upstream must not leak into a startup error.
pub(super) fn validate_dictionary(
    base_path: &str,
    words: &BTreeMap<String, String>,
    issues: &mut Vec<ValidationIssue>,
) {
    // Cross-entry checks run only on entries whose key and value passed the
    // per-entry checks, so one malformed entry cannot cascade into unrelated
    // ambiguity diagnostics.
    let mut entries: Vec<EntryForms> = Vec::new();

    for (index, (key, value)) in words.iter().enumerate() {
        let mut entry_is_usable = true;

        if key.is_empty() {
            issues.push(ValidationIssue::new(
                format!("{base_path}[{index}].key"),
                "must not be empty",
            ));
            entry_is_usable = false;
        }
        if has_control_characters(key) {
            issues.push(ValidationIssue::new(
                format!("{base_path}[{index}].key"),
                "must not contain control characters",
            ));
            entry_is_usable = false;
        }
        if has_control_characters(value) {
            issues.push(ValidationIssue::new(
                format!("{base_path}[{index}].value"),
                "must not contain control characters",
            ));
            entry_is_usable = false;
        }
        if value.is_empty() {
            issues.push(ValidationIssue::new(
                format!("{base_path}[{index}].value"),
                "must not be empty",
            ));
            entry_is_usable = false;
        } else {
            if value.len() < MIN_SUBSTITUTION_VALUE_BYTES {
                issues.push(ValidationIssue::new(
                    format!("{base_path}[{index}].value"),
                    format!("must be at least {MIN_SUBSTITUTION_VALUE_BYTES} bytes"),
                ));
                entry_is_usable = false;
            }
            if value.len() > MAX_SUBSTITUTION_BYTES {
                issues.push(ValidationIssue::new(
                    format!("{base_path}[{index}].value"),
                    format!("must be at most {MAX_SUBSTITUTION_BYTES} bytes"),
                ));
                entry_is_usable = false;
            } else if widest_case_mapped_len(value) > MAX_SUBSTITUTION_BYTES {
                issues.push(ValidationIssue::new(
                    format!("{base_path}[{index}].value"),
                    format!(
                        "must stay within {MAX_SUBSTITUTION_BYTES} bytes after any change of case"
                    ),
                ));
                entry_is_usable = false;
            }
            // Without a cased character every case form of the key maps to the
            // same stand-in, leaving the later occurrences unsubstituted.
            if !value.chars().any(|ch| ch.is_uppercase() || ch.is_lowercase()) {
                issues.push(ValidationIssue::new(
                    format!("{base_path}[{index}].value"),
                    "must contain at least one cased character",
                ));
                entry_is_usable = false;
            }
        }
        if MARKER_PREFIXES.iter().any(|prefix| value.contains(prefix)) {
            issues.push(ValidationIssue::new(
                format!("{base_path}[{index}].value"),
                "must not contain __PKV_ or [PKV_ marker syntax",
            ));
            entry_is_usable = false;
        }

        if entry_is_usable {
            entries.push(EntryForms::new(index, key, value));
        }
    }

    let key_forms: Vec<&str> =
        entries.iter().flat_map(|entry| entry.key_forms.iter().map(String::as_str)).collect();
    let mut flagged: BTreeSet<usize> = BTreeSet::new();

    // Two keys differing only in case compile to rules that match the same
    // text; only the earlier one can ever fire, so the later one is rejected.
    let mut seen_keys: BTreeSet<&str> = BTreeSet::new();
    for entry in &entries {
        if !seen_keys.insert(entry.lower_key.as_str()) {
            issues.push(ValidationIssue::new(
                format!("{base_path}[{}].key", entry.index),
                "must be unique across entries ignoring case",
            ));
        }
    }

    // A stand-in that equals a key form is the same text as that key.
    for entry in &entries {
        let equals_a_key = entry.value_forms.iter().any(|form| key_forms.contains(&form.as_str()));
        if equals_a_key {
            issues.push(ValidationIssue::new(
                format!("{base_path}[{}].value", entry.index),
                "must not equal a substitution key ignoring case",
            ));
            flagged.insert(entry.index);
        }
    }

    // Replacing a key inside an already-produced stand-in would break
    // byte-exact restoration and leave the key visible upstream.
    for entry in &entries {
        if flagged.contains(&entry.index) {
            continue;
        }
        let contains_a_key =
            entry.value_forms.iter().any(|form| key_forms.iter().any(|key| form.contains(*key)));
        if contains_a_key {
            issues.push(ValidationIssue::new(
                format!("{base_path}[{}].value", entry.index),
                "must not contain a substitution key ignoring case",
            ));
            flagged.insert(entry.index);
        }
    }

    // A stand-in that assembles a configured key upstream would be missed:
    // substituted text is never scanned for keys a second time.
    for entry in &entries {
        if flagged.contains(&entry.index) {
            continue;
        }
        let occurs_inside_a_key = entry
            .value_forms
            .iter()
            .any(|form| key_forms.iter().any(|key| key.contains(form.as_str())));
        if occurs_inside_a_key {
            issues.push(ValidationIssue::new(
                format!("{base_path}[{}].value", entry.index),
                "must not occur inside a substitution key ignoring case",
            ));
            flagged.insert(entry.index);
        }
    }

    // Two entries minting the same value form would restore each other's text.
    let mut seen_value_forms: BTreeSet<&str> = BTreeSet::new();
    for entry in &entries {
        if flagged.contains(&entry.index) {
            continue;
        }
        let shares_a_form =
            entry.value_forms.iter().any(|form| seen_value_forms.contains(form.as_str()));
        if shares_a_form {
            issues.push(ValidationIssue::new(
                format!("{base_path}[{}].value", entry.index),
                "must be unique across entries ignoring case",
            ));
            flagged.insert(entry.index);
            continue;
        }
        for form in &entry.value_forms {
            seen_value_forms.insert(form.as_str());
        }
    }

    // A value form that prefixes another entry's value form makes the
    // byte-exact restore ambiguous: the scan would stop at the shorter one.
    for entry in &entries {
        if flagged.contains(&entry.index) {
            continue;
        }
        let prefixes_another = entries.iter().any(|other| {
            other.index != entry.index
                && other.value_forms.iter().any(|other_form| {
                    entry.value_forms.iter().any(|form| {
                        other_form.len() > form.len() && other_form.starts_with(form.as_str())
                    })
                })
        });
        if prefixes_another {
            issues.push(ValidationIssue::new(
                format!("{base_path}[{}].value", entry.index),
                "must not be a prefix of another value ignoring case",
            ));
            flagged.insert(entry.index);
        }
    }
}

fn has_control_characters(value: &str) -> bool {
    value.chars().any(|ch| matches!(ch, '\u{0000}'..='\u{001F}' | '\u{007F}'))
}

/// Lower, upper and capitalized forms of one text, duplicates dropped.
fn case_forms(text: &str) -> Vec<String> {
    let lower = text.to_lowercase();
    let upper = text.to_uppercase();
    let capitalized = capitalize(&lower);
    let mut forms: Vec<String> = Vec::with_capacity(3);
    for form in [lower, upper, capitalized] {
        if !forms.contains(&form) {
            forms.push(form);
        }
    }
    forms
}

/// Uppercases the first character of an already-lowercased string.
fn capitalize(lowered: &str) -> String {
    let mut chars = lowered.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut capitalized = String::new();
    capitalized.extend(first.to_uppercase());
    capitalized.push_str(chars.as_str());
    capitalized
}

// The engine enforces the same bound in its entry compiler; this mirrors it
// locally so the operator sees a startup diagnostic instead of a runtime one.
fn widest_case_mapped_len(value: &str) -> usize {
    value
        .chars()
        .map(|character| {
            let upper: usize = character.to_uppercase().map(char::len_utf8).sum();
            let lower: usize = character.to_lowercase().map(char::len_utf8).sum();
            upper.max(lower)
        })
        .sum()
}

#[cfg(test)]
#[path = "dictionary_tests.rs"]
mod tests;
