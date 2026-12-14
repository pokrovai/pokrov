//! Dictionary rules: literal word occurrences are replaced upstream by
//! case-preserving stand-in values and restored byte-exactly from the
//! request-scoped `RehydrationMap`. A rule id is the operator's id; a
//! replacement template carries only the entry position, never the word or the
//! stand-in.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use regex::Regex;

use super::RehydrationMap;
use crate::{
    detection::{deterministic::pattern::compile_pattern, CompiledCustomRule},
    types::{DetectionCategory, DictionaryRule, EvaluateError, PolicyAction, PolicyProfile},
};

/// Constant shown by evaluation/dry-run paths when no request-scoped map can
/// own a substitution variant. It marks the substitution rule without
/// emitting a stand-in value that could not be restored.
pub const SUBSTITUTION_PLACEHOLDER: &str = "[PKV_SUBST]";

/// Maximum configured byte length of a substitution value. Startup validation
/// and the transform output budget use it to bound every rendered variant.
pub const MAX_SUBSTITUTION_BYTES: usize = 64;

/// One compiled dictionary entry: a case-insensitive literal matcher, its
/// stand-in value, the operator rule identity it reports, and the entry
/// position used by the index-only `[PKV_SUBST:<index>]` replacement template.
#[derive(Clone)]
pub struct CompiledSubstitution {
    index: usize,
    rule_id: String,
    category: DetectionCategory,
    priority: u16,
    key: String,
    value: String,
    matcher: Regex,
}

impl fmt::Debug for CompiledSubstitution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CompiledSubstitution(***)")
    }
}

impl CompiledSubstitution {
    /// Index-only replacement template for entry `index`.
    pub fn template(index: usize) -> String {
        format!("[PKV_SUBST:{index}]")
    }

    /// Parses exactly the canonical `[PKV_SUBST:<index>]` template shape.
    pub fn template_index(template: &str) -> Option<usize> {
        let inner = template.strip_prefix("[PKV_SUBST:")?.strip_suffix(']')?;
        let index = inner.parse::<usize>().ok()?;
        (Self::template(index) == template).then_some(index)
    }

    /// Configured literal key. Never exported to metadata.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Configured stand-in value. Never exported to metadata.
    pub fn value(&self) -> &str {
        &self.value
    }

    /// Rule identity shared by every generated rule of one dictionary rule.
    pub(crate) fn rule_id(&self) -> &str {
        &self.rule_id
    }

    /// Ordinary `replace` custom rule that detects the key case-insensitively
    /// and renders the index-only substitution template.
    pub(crate) fn substitution_rule(&self) -> CompiledCustomRule {
        CompiledCustomRule {
            rule_id: self.rule_id.clone(),
            category: self.category,
            action: PolicyAction::Replace,
            priority: self.priority,
            replacement_template: Some(Self::template(self.index)),
            matcher: self.matcher.clone(),
            deterministic: None,
            deterministic_context: None,
            deterministic_allowlist: None,
        }
    }

    /// Replaces every key occurrence in `fragment` by its case-matched
    /// variant, records `variant → original` in the request map and counts
    /// each substituted occurrence. Occurrences whose variant cannot be
    /// carried or is already owned by another original stay verbatim.
    pub(crate) fn substitute(&self, fragment: &str, map: &mut RehydrationMap) -> String {
        let mut rendered: Option<String> = None;
        let mut cursor = 0;

        for matched in self.matcher.find_iter(fragment) {
            let original = matched.as_str();
            let Some(variant) = self.variant_for(original) else {
                continue;
            };
            if map.substitutions.mark_activated(self.index) {
                self.activate_canonical_neighbours(&mut map.substitutions);
            }
            if !map.substitutions.claim(&variant, original) {
                continue;
            }
            let output = rendered.get_or_insert_with(String::new);
            output.push_str(&fragment[cursor..matched.start()]);
            output.push_str(&variant);
            cursor = matched.end();
            map.spans_total = map.spans_total.saturating_add(1);
        }

        match rendered {
            Some(mut output) => {
                output.push_str(&fragment[cursor..]);
                output
            }
            None => fragment.to_string(),
        }
    }

    /// Case-matched variant for one actual occurrence. Equal-length values
    /// carry case per character (which covers mixed case); other values fall
    /// back to the three canonical whole-string classes.
    fn variant_for(&self, original: &str) -> Option<String> {
        if self.key.chars().count() == self.value.chars().count() {
            let mut variant = String::with_capacity(self.value.len());
            for (source, stand_in) in original.chars().zip(self.value.chars()) {
                if source.is_uppercase() {
                    variant.extend(stand_in.to_uppercase());
                } else {
                    variant.extend(stand_in.to_lowercase());
                }
            }
            return Some(variant);
        }

        let has_upper = original.chars().any(char::is_uppercase);
        let has_lower = original.chars().any(char::is_lowercase);
        if !has_upper {
            return Some(self.value.to_lowercase());
        }
        if !has_lower {
            return Some(self.value.to_uppercase());
        }
        let mut chars = original.chars();
        let first_is_upper = chars.next().is_some_and(char::is_uppercase);
        if first_is_upper && !chars.any(char::is_uppercase) {
            return Some(capitalize(&self.value.to_lowercase()));
        }
        None
    }

    /// Registers the lower, UPPER and Capitalized neighbours of this entry as
    /// synthetic entries so a model that changes the case still restores.
    /// Existing variants are never replaced.
    fn activate_canonical_neighbours(&self, table: &mut SubstitutionTable) {
        let lower_value = self.value.to_lowercase();
        let lower_key = self.key.to_lowercase();
        table.insert_synthetic(&lower_value, &lower_key);
        table.insert_synthetic(&self.value.to_uppercase(), &self.key.to_uppercase());
        table.insert_synthetic(&capitalize(&lower_value), &capitalize(&lower_key));
    }
}

/// Compiles every enabled dictionary rule of the profile, in configured rule
/// order and `BTreeMap` key order. Entry indexes increase across rules.
pub fn compile_substitutions(
    profile: &PolicyProfile,
) -> Result<Vec<CompiledSubstitution>, EvaluateError> {
    let mut compiled = Vec::new();
    for rule in profile.dictionary_rules.iter().filter(|rule| rule.enabled) {
        compiled.extend(compile_dictionary_rule(rule, &profile.profile_id, compiled.len())?);
    }
    Ok(compiled)
}

/// Index-only error for a missing key or value; the text must never echo the
/// configured material.
fn empty_field_error(profile_id: &str, rule_id: &str, index: usize, field: &str) -> EvaluateError {
    EvaluateError::InvalidProfile(format!(
        "profile '{profile_id}' dictionary rule '{rule_id}' entry [{index}] {field} must not be empty"
    ))
}

/// Compiles the entries of one dictionary rule in `BTreeMap` key order.
/// Messages name the rule and the entry position only: neither words nor
/// stand-in values are echoed.
pub(crate) fn compile_dictionary_rule(
    rule: &DictionaryRule,
    profile_id: &str,
    first_index: usize,
) -> Result<Vec<CompiledSubstitution>, EvaluateError> {
    rule.words
        .iter()
        .enumerate()
        .map(|(offset, (key, value))| {
            let index = first_index + offset;
            if key.is_empty() {
                return Err(empty_field_error(profile_id, &rule.rule_id, offset, "key"));
            }
            if value.is_empty() {
                return Err(empty_field_error(profile_id, &rule.rule_id, offset, "value"));
            }
            // A case-mapped variant must stay inside the byte bound every
            // streaming buffer and holdback window is sized for.
            if widest_case_mapped_len(value) > MAX_SUBSTITUTION_BYTES {
                return Err(EvaluateError::InvalidProfile(format!(
                    "profile '{profile_id}' dictionary rule '{}' entry [{offset}] value case-mapped form exceeds {MAX_SUBSTITUTION_BYTES} bytes",
                    rule.rule_id
                )));
            }
            let expression = format!("(?i){}", regex::escape(key));
            // The regex error is dropped on purpose: its text can echo the key.
            let matcher = compile_pattern(&expression).map_err(|_| {
                EvaluateError::InvalidProfile(format!(
                    "profile '{profile_id}' dictionary rule '{}' entry [{offset}] pattern could not be compiled",
                    rule.rule_id
                ))
            })?;
            Ok(CompiledSubstitution {
                index,
                rule_id: rule.rule_id.clone(),
                category: rule.category,
                priority: rule.priority,
                key: key.clone(),
                value: value.clone(),
                matcher,
            })
        })
        .collect()
}

/// Widest byte length the value can take under the lower, UPPER or
/// Capitalized whole-string class or under the per-character case carry:
/// each character contributes its longer upper- or lower-case form.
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

/// Uppercases the first character of an already-lowercased string.
fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut capitalized = String::new();
    capitalized.extend(first.to_uppercase());
    capitalized.push_str(chars.as_str());
    capitalized
}

#[derive(Clone)]
struct SubstitutionEntry {
    original: String,
    synthetic: bool,
}

/// Lazily allocated two-byte prefilter: a 256-entry lead-byte table and, for
/// every lead byte, the 256-bit set of admissible second bytes. A one-byte
/// variant makes every second byte admissible.
#[derive(Clone)]
struct Prefilter {
    lead_bytes: [bool; 256],
    second_bytes: [[u64; 4]; 256],
}

impl Prefilter {
    fn new() -> Self {
        Self { lead_bytes: [false; 256], second_bytes: [[0u64; 4]; 256] }
    }

    fn insert(&mut self, variant: &str) {
        let bytes = variant.as_bytes();
        let Some(&lead) = bytes.first() else {
            return;
        };
        self.lead_bytes[lead as usize] = true;
        match bytes.get(1) {
            Some(&second) => {
                self.second_bytes[lead as usize][(second as usize) / 64] |=
                    1u64 << ((second as usize) % 64);
            }
            None => self.second_bytes[lead as usize] = [u64::MAX; 4],
        }
    }

    /// Whether a variant can start with `lead` and, when known, `second`.
    fn admits(&self, lead: u8, second: Option<u8>) -> bool {
        if !self.lead_bytes[lead as usize] {
            return false;
        }
        match second {
            Some(second) => {
                self.second_bytes[lead as usize][(second as usize) / 64]
                    & (1u64 << ((second as usize) % 64))
                    != 0
            }
            None => true,
        }
    }
}

/// Per-request variant → original table. The prefilter is allocated on the
/// first registered variant, so maps without substitutions stay small.
#[derive(Clone, Default)]
pub(crate) struct SubstitutionTable {
    entries: BTreeMap<String, SubstitutionEntry>,
    activated: BTreeSet<usize>,
    prefilter: Option<Box<Prefilter>>,
}

impl SubstitutionTable {
    /// Whether at least one variant (actual or synthetic) is registered.
    pub(crate) fn is_active(&self) -> bool {
        !self.entries.is_empty()
    }

    /// Number of registered variants.
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Marks entry `index` as activated and reports whether this call was the
    /// first activation in the request.
    fn mark_activated(&mut self, index: usize) -> bool {
        self.activated.insert(index)
    }

    /// Registers `variant → original` unless the variant is already taken.
    fn insert_synthetic(&mut self, variant: &str, original: &str) {
        if self.entries.contains_key(variant) {
            return;
        }
        self.insert_variant(variant, original, true);
    }

    /// Claims `variant → original` for an actual occurrence. A free variant is
    /// inserted, a matching original is accepted, a synthetic entry is
    /// replaced, and a variant owned by another actual original is refused.
    fn claim(&mut self, variant: &str, original: &str) -> bool {
        if !self.entries.contains_key(variant) {
            self.insert_variant(variant, original, false);
            return true;
        }
        let entry = self.entries.get_mut(variant).expect("presence was checked");
        if entry.original == original {
            entry.synthetic = false;
            true
        } else if entry.synthetic {
            entry.original = original.to_string();
            entry.synthetic = false;
            true
        } else {
            false
        }
    }

    fn insert_variant(&mut self, variant: &str, original: &str, synthetic: bool) {
        self.index_variant(variant);
        self.entries.insert(
            variant.to_string(),
            SubstitutionEntry { original: original.to_string(), synthetic },
        );
    }

    fn index_variant(&mut self, variant: &str) {
        if variant.is_empty() {
            return;
        }
        self.prefilter.get_or_insert_with(|| Box::new(Prefilter::new())).insert(variant);
    }

    /// Earliest complete variant at or after the start of `data`, with its
    /// offset and original. Bytes are scanned without UTF-8 validation.
    pub(crate) fn find(&self, data: &[u8]) -> Option<(usize, &str, &str)> {
        if self.entries.is_empty() {
            return None;
        }
        let prefilter = self.prefilter.as_deref()?;
        for offset in 0..data.len() {
            if !prefilter.admits(data[offset], data.get(offset + 1).copied()) {
                continue;
            }
            if let Some((variant, original)) = self.longest_variant_at(&data[offset..]) {
                return Some((offset, variant, original));
            }
        }
        None
    }

    /// Whether `tail` is a proper byte prefix of at least one stored variant.
    /// The two-byte prefilter rejects almost every position without touching
    /// the table, so a streaming tail scan stays cheap.
    pub(crate) fn is_prefix(&self, tail: &[u8]) -> bool {
        if tail.is_empty() {
            return false;
        }
        let Some(prefilter) = self.prefilter.as_deref() else {
            return false;
        };
        if !prefilter.admits(tail[0], tail.get(1).copied()) {
            return false;
        }
        self.entries.iter().any(|(variant, _)| {
            let bytes = variant.as_bytes();
            bytes.len() > tail.len() && bytes.starts_with(tail)
        })
    }

    /// Longest stored variant that is a byte prefix of `tail`.
    fn longest_variant_at(&self, tail: &[u8]) -> Option<(&str, &str)> {
        let mut best: Option<(&str, &SubstitutionEntry)> = None;
        for (variant, entry) in &self.entries {
            if tail.starts_with(variant.as_bytes())
                && best.is_none_or(|(current, _)| variant.len() > current.len())
            {
                best = Some((variant.as_str(), entry));
            }
        }
        best.map(|(variant, entry)| (variant, entry.original.as_str()))
    }
}

#[cfg(test)]
mod tests;
