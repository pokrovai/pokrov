use crate::{
    detection::deterministic::context::{apply_context_policy, ContextPolicy},
    detection::deterministic::lists::{
        build_allowlist_set, is_allowlisted_exact, normalize_exact_value,
    },
    detection::deterministic::pattern::compile_pattern,
    detection::deterministic::validation::{validate_candidate, ValidatorKind},
    traversal::visit_string_leaves,
    types::{
        DetectionCategory, DetectionHit, DetectionScan, DeterministicNormalizationMode,
        DeterministicRuleKind, DeterministicRuleMetadata, DeterministicValidatorKind, EvaluateError,
        OutputBudget, OutputBudgetExceeded, PolicyAction, PolicyProfile,
    },
};
use regex::{Regex, RegexBuilder};
use serde_json::Value;
use std::{collections::BTreeSet, fmt, sync::OnceLock};
#[derive(Clone)]
pub struct CompiledCustomRule {
    pub rule_id: String,
    pub category: DetectionCategory,
    pub action: PolicyAction,
    pub priority: u16,
    pub replacement_template: Option<String>,
    pub matcher: Regex,
    pub deterministic: Option<DeterministicRuleMetadata>,
    pub deterministic_context: Option<CompiledContextPolicy>,
    pub deterministic_allowlist: Option<BTreeSet<String>>,
}

impl fmt::Debug for CompiledCustomRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledCustomRule")
            .field("rule_id", &self.rule_id)
            .field("category", &self.category)
            .field("action", &self.action)
            .field("priority", &self.priority)
            .field("replacement_template", &self.replacement_template)
            // The regex Debug prints its source pattern, which can embed a
            // dictionary word; never render it.
            .field("matcher", &format_args!("Regex(***)"))
            .field("deterministic", &self.deterministic)
            .field("deterministic_context", &self.deterministic_context)
            .field("deterministic_allowlist", &self.deterministic_allowlist)
            .finish()
    }
}
#[derive(Debug)]
struct BuiltinRule {
    rule_id: &'static str,
    category: DetectionCategory,
    priority: u16,
    matcher: Regex,
    action_override: Option<PolicyAction>,
    replacement_template: Option<&'static str>,
    validator: DeterministicValidatorKind,
    normalization: DeterministicNormalizationMode,
    deterministic_context: Option<CompiledContextPolicy>,
    field_gate: Option<CompiledFieldGate>,
}
#[derive(Debug, Clone)]
pub struct CompiledContextPolicy {
    pub policy: ContextPolicy,
    pub window: u8,
}
#[derive(Debug, Clone)]
struct CompiledFieldGate {
    json_pointer_suffixes: Vec<String>,
}
#[derive(Debug, Clone, Copy)]
struct BuiltinFieldGateSpec {
    json_pointer_suffixes: &'static [&'static str],
}
#[derive(Debug, Clone, Copy)]
struct BuiltinContextSpec {
    positive_terms: &'static [&'static str],
    negative_terms: &'static [&'static str],
    score_boost: i16,
    score_penalty: i16,
    suppress_on_negative: bool,
    require_positive_match: bool,
    window: u8,
}
#[derive(Debug, Clone, Copy)]
struct BuiltinRuleSpec {
    rule_id: &'static str,
    category: DetectionCategory,
    priority: u16,
    pattern: &'static str,
    validator: DeterministicValidatorKind,
    normalization: DeterministicNormalizationMode,
    deterministic_context: Option<BuiltinContextSpec>,
    field_gate: Option<BuiltinFieldGateSpec>,
}
#[derive(Debug, Clone, Copy)]
struct RuleMatchContext<'a> {
    rule_id: &'a str,
    category: DetectionCategory,
    action: PolicyAction,
    priority: u16,
    replacement_template: Option<&'a str>,
    matcher: &'a Regex,
    validator: DeterministicValidatorKind,
    normalization: DeterministicNormalizationMode,
    deterministic_context: Option<&'a CompiledContextPolicy>,
    deterministic_allowlist: Option<&'a BTreeSet<String>>,
    field_gate: Option<&'a CompiledFieldGate>,
}
#[path = "runtime_builtins.rs"]
mod runtime_builtins;
use runtime_builtins::BUILTIN_RULES;
const REGEX_SIZE_LIMIT_BYTES: usize = 1024 * 1024;
// The generic domain detector otherwise treats file names such as
// `architecture.md` or `preflight.go` as domains when a path/listing context
// contains a positive term like `repo`. Keep file-like leaves untouched.
const FILE_EXTENSIONS: &[&str] = &[
    "bash", "c", "cc", "cfg", "class", "conf", "cpp", "cs", "css", "csv", "dll", "dylib", "env",
    "exe", "fish", "gif", "go", "gz", "h", "hpp", "htm", "html", "ico", "ini", "java", "jpeg",
    "jpg", "js", "json", "jsonl", "jsx", "kt", "kts", "less", "lock", "log", "m", "md", "mm",
    "mod", "o", "pdf", "php", "plist", "png", "ps1", "py", "rb", "rs", "scss", "service", "sh",
    "so", "sql", "svg", "swift", "tar", "timer", "toml", "ts", "tsv", "tsx", "txt", "wasm", "webp",
    "xml", "xz", "yaml", "yml", "zip", "zsh",
];
fn is_file_like_domain(candidate: &str) -> bool {
    let Some((_, extension)) = candidate.rsplit_once('.') else {
        return false;
    };
    FILE_EXTENSIONS.iter().any(|known| extension.eq_ignore_ascii_case(known))
}
pub fn compile_custom_rules(
    profile: &PolicyProfile,
) -> Result<Vec<CompiledCustomRule>, EvaluateError> {
    if !profile.custom_rules_enabled {
        return Ok(Vec::new());
    }
    profile
        .custom_rules
        .iter()
        .filter(|rule| rule.enabled)
        .map(|rule| {
            let matcher = compile_pattern(&rule.pattern).map_err(|error| {
                EvaluateError::InvalidProfile(format!(
                    "profile '{}' custom rule '{}' regex is invalid: {error}",
                    profile.profile_id, rule.rule_id
                ))
            })?;
            Ok(CompiledCustomRule {
                rule_id: rule.rule_id.clone(),
                category: rule.category,
                action: rule.action,
                priority: rule.priority,
                replacement_template: rule.replacement_template.clone(),
                matcher,
                deterministic: rule.deterministic.clone(),
                deterministic_context: compile_context_policy(rule.deterministic.as_ref()),
                deterministic_allowlist: compile_deterministic_allowlist(
                    profile,
                    &rule.rule_id,
                    rule.deterministic.as_ref(),
                ),
            })
        })
        .collect()
}
/// Scans the payload once and returns the retained hits together with whether
/// the profile's fine-grained hit cap was exhausted and the remaining
/// qualifying matches of a leaf were coalesced into single tail hits.
pub fn detect_payload(
    payload: &Value,
    profile: &PolicyProfile,
    custom_rules: &[CompiledCustomRule],
    allowlist_additions: &[String],
) -> DetectionScan {
    let outcome = detect_payload_with_output_budget(
        payload,
        profile,
        custom_rules,
        allowlist_additions,
        None,
    );
    debug_assert!(!outcome.budget_exceeded, "unbounded detection cannot exceed a budget");
    outcome.scan
}
/// Detection result that retains partial hits when an output budget stops a
/// scan. `budget_exceeded` is internal to the evaluator; public unbounded
/// detection always leaves it false.
pub(crate) struct BudgetedDetectionScan {
    pub(crate) scan: DetectionScan,
    pub(crate) budget_exceeded: bool,
}
pub(crate) fn detect_payload_with_output_budget(
    payload: &Value,
    profile: &PolicyProfile,
    custom_rules: &[CompiledCustomRule],
    allowlist_additions: &[String],
    output_budget: Option<&mut OutputBudget>,
) -> BudgetedDetectionScan {
    let builtin_rules = builtin_rules();
    let allowlist = build_allowlist_set(allowlist_additions);
    let mut state = DetectionState {
        allowlist: &allowlist,
        max_hits: usize::try_from(profile.max_hits_per_request).unwrap_or(usize::MAX),
        hit_limit_reached: false,
        hits: Vec::new(),
        output_budget,
        budget_exceeded: false,
    };
    visit_string_leaves(payload, &mut |json_pointer, text| {
        if state.budget_exceeded {
            return;
        }
        for rule in builtin_rules {
            if profile.disabled_builtin_rules.iter().any(|id| id == rule.rule_id) {
                continue;
            }
            if emit_rule_matches(
                json_pointer,
                text,
                builtin_rule_context(rule, profile),
                &mut state,
            )
            .is_err()
            {
                state.budget_exceeded = true;
                return;
            }
        }
        for rule in custom_rules {
            if emit_rule_matches(json_pointer, text, custom_rule_context(rule), &mut state)
                .is_err()
            {
                state.budget_exceeded = true;
                return;
            }
        }
    });
    if state.hit_limit_reached {
        tracing::warn!(
            profile_id = %profile.profile_id,
            max_hits_per_request = profile.max_hits_per_request,
            "detection fine-grained hit budget exhausted; remaining qualifying matches were coalesced into tail hits"
        );
    }
    BudgetedDetectionScan {
        scan: DetectionScan { hits: state.hits, hit_limit_reached: state.hit_limit_reached },
        budget_exceeded: state.budget_exceeded,
    }
}
struct DetectionState<'a> {
    allowlist: &'a BTreeSet<String>,
    max_hits: usize,
    hit_limit_reached: bool,
    hits: Vec<DetectionHit>,
    output_budget: Option<&'a mut OutputBudget>,
    budget_exceeded: bool,
}
fn emit_rule_matches(
    json_pointer: &str,
    text: &str,
    rule: RuleMatchContext<'_>,
    state: &mut DetectionState<'_>,
) -> Result<(), OutputBudgetExceeded> {
    if rule.field_gate.is_some_and(|field_gate| !field_gate.matches_json_pointer(json_pointer)) {
        return Ok(());
    }
    for matched in rule.matcher.find_iter(text) {
        if is_allowlisted_exact(state.allowlist, matched.as_str()) {
            continue;
        }
        if rule.rule_id == "builtin.pii.domain" && is_file_like_domain(matched.as_str()) {
            continue;
        }
        let candidate = needs_normalized_candidate(rule)
            .then(|| normalize_candidate(matched.as_str(), rule.normalization));
        if !validate_for_kind(rule.validator, candidate.as_deref()) {
            continue;
        }
        if let (Some(allowlist), Some(candidate)) =
            (rule.deterministic_allowlist, candidate.as_ref())
        {
            if allowlist.contains(candidate) {
                continue;
            }
        }
        let mut priority = rule.priority;
        if let Some(context) = rule.deterministic_context {
            let window =
                extract_context_window(text, matched.start(), matched.end(), context.window);
            let (score, suppressed, _) = apply_context_policy(
                &window,
                i16::try_from(rule.priority).unwrap_or(i16::MAX),
                &context.policy,
            );
            if suppressed {
                continue;
            }
            priority = score.max(0) as u16;
        }
        // The first qualifying match beyond the fine-grained cap is not
        // recorded individually: one coalesced tail hit covers it and every
        // later match of this rule in this leaf. Text before this match held
        // no qualifying candidate for the rule, and other rules keep scanning
        // the same leaf independently, so union coverage stays complete while
        // per-leaf work remains bounded.
        if state.hits.len() >= state.max_hits {
            let replacement_template = match rule.replacement_template {
                Some(template) => {
                    if let Some(budget) = state.output_budget.as_deref_mut() {
                        budget.charge(template.len())?;
                    }
                    Some(template.to_string())
                }
                None => None,
            };
            state.hit_limit_reached = true;
            state.hits.push(DetectionHit {
                rule_id: rule.rule_id.to_string(),
                category: rule.category,
                json_pointer: json_pointer.to_string(),
                start: matched.start(),
                end: text.len(),
                action: rule.action,
                priority,
                replacement_template,
            });
            return Ok(());
        }
        let replacement_template = match rule.replacement_template {
            Some(template) => {
                if let Some(budget) = state.output_budget.as_deref_mut() {
                    budget.charge(template.len())?;
                }
                Some(template.to_string())
            }
            None => None,
        };
        state.hits.push(DetectionHit {
            rule_id: rule.rule_id.to_string(),
            category: rule.category,
            json_pointer: json_pointer.to_string(),
            start: matched.start(),
            end: matched.end(),
            action: rule.action,
            priority,
            replacement_template,
        });
    }
    Ok(())
}
fn builtin_rule_context<'a>(
    rule: &'a BuiltinRule,
    profile: &PolicyProfile,
) -> RuleMatchContext<'a> {
    let action = rule.action_override.unwrap_or(profile.category_actions.action_for(rule.category));
    // Built-ins have no per-rule template, so category-level `replace`/`pkv`
    // selects the reversible token instead of the custom-rule `[REPLACED]`.
    let replacement_template = rule.replacement_template.or_else(|| {
        (action == PolicyAction::Replace).then_some(crate::rehydrate::REVERSIBLE_TEMPLATE)
    });
    RuleMatchContext {
        rule_id: rule.rule_id,
        category: rule.category,
        action,
        priority: rule.priority,
        replacement_template,
        matcher: &rule.matcher,
        validator: rule.validator,
        normalization: rule.normalization,
        deterministic_context: rule.deterministic_context.as_ref(),
        deterministic_allowlist: None,
        field_gate: rule.field_gate.as_ref(),
    }
}
fn builtin_action_override(rule_id: &str) -> Option<PolicyAction> {
    if rule_id == "builtin.pii.person_id_field" {
        Some(PolicyAction::Replace)
    } else {
        None
    }
}
fn builtin_replacement_template(rule_id: &str) -> Option<&'static str> {
    if rule_id == "builtin.pii.person_id_field" {
        Some("[ID_HASH]")
    } else {
        None
    }
}
fn custom_rule_context<'a>(rule: &'a CompiledCustomRule) -> RuleMatchContext<'a> {
    let (validator, normalization) = match rule.deterministic.as_ref().map(|meta| &meta.rule) {
        Some(DeterministicRuleKind::Pattern { validator, normalization, .. }) => {
            (*validator, *normalization)
        }
        _ => (DeterministicValidatorKind::None, DeterministicNormalizationMode::Preserve),
    };
    RuleMatchContext {
        rule_id: &rule.rule_id,
        category: rule.category,
        action: rule.action,
        priority: rule.priority,
        replacement_template: rule.replacement_template.as_deref(),
        matcher: &rule.matcher,
        validator,
        normalization,
        deterministic_context: rule.deterministic_context.as_ref(),
        deterministic_allowlist: rule.deterministic_allowlist.as_ref(),
        field_gate: None,
    }
}

fn needs_normalized_candidate(rule: RuleMatchContext<'_>) -> bool {
    rule.validator != DeterministicValidatorKind::None || rule.deterministic_allowlist.is_some()
}

fn validate_for_kind(kind: DeterministicValidatorKind, candidate: Option<&str>) -> bool {
    match kind {
        DeterministicValidatorKind::None => true,
        DeterministicValidatorKind::Luhn => {
            candidate.map(|value| validate_candidate(ValidatorKind::Luhn, value)).unwrap_or(false)
        }
    }
}

fn normalize_candidate(candidate: &str, mode: DeterministicNormalizationMode) -> String {
    match mode {
        DeterministicNormalizationMode::Preserve => candidate.to_string(),
        DeterministicNormalizationMode::Lowercase => candidate.to_lowercase(),
        DeterministicNormalizationMode::AlnumLowercase => candidate
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect(),
    }
}

fn compile_context_policy(
    metadata: Option<&DeterministicRuleMetadata>,
) -> Option<CompiledContextPolicy> {
    match metadata.map(|meta| &meta.rule) {
        Some(DeterministicRuleKind::Pattern { context: Some(context), .. }) => {
            Some(CompiledContextPolicy {
                policy: to_context_policy(context),
                window: context.window,
            })
        }
        _ => None,
    }
}

fn compile_deterministic_allowlist(
    profile: &PolicyProfile,
    rule_id: &str,
    metadata: Option<&DeterministicRuleMetadata>,
) -> Option<BTreeSet<String>> {
    let metadata = metadata?;
    if metadata.allowlist_exact.is_empty() {
        return None;
    }

    let mut dropped_entries = 0usize;
    let mut set = BTreeSet::new();
    match &metadata.rule {
        DeterministicRuleKind::Pattern { normalization, .. } => {
            for value in &metadata.allowlist_exact {
                let normalized = normalize_candidate(value, *normalization);
                if normalized.is_empty() {
                    dropped_entries += 1;
                } else {
                    set.insert(normalized);
                }
            }
        }
        DeterministicRuleKind::DenylistExact => {
            for value in &metadata.allowlist_exact {
                let normalized = normalize_exact_value(value);
                if normalized.is_empty() {
                    dropped_entries += 1;
                } else {
                    set.insert(normalized);
                }
            }
        }
    }

    if dropped_entries > 0 {
        tracing::warn!(
            profile_id = %profile.profile_id,
            rule_id = %rule_id,
            dropped_entries,
            "deterministic allowlist contains empty or normalization-empty entries"
        );
    }

    (!set.is_empty()).then_some(set)
}

fn to_context_policy(context: &crate::types::DeterministicContextPolicy) -> ContextPolicy {
    ContextPolicy {
        positive_terms: context.positive_terms.iter().map(|term| term.to_lowercase()).collect(),
        negative_terms: context.negative_terms.iter().map(|term| term.to_lowercase()).collect(),
        score_boost: context.score_boost,
        score_penalty: context.score_penalty,
        suppress_on_negative: context.suppress_on_negative,
        require_positive_match: false,
    }
}

fn compile_builtin_context_policy(spec: BuiltinContextSpec) -> CompiledContextPolicy {
    CompiledContextPolicy {
        policy: ContextPolicy {
            positive_terms: spec.positive_terms.iter().map(|term| term.to_lowercase()).collect(),
            negative_terms: spec.negative_terms.iter().map(|term| term.to_lowercase()).collect(),
            score_boost: spec.score_boost,
            score_penalty: spec.score_penalty,
            suppress_on_negative: spec.suppress_on_negative,
            require_positive_match: spec.require_positive_match,
        },
        window: spec.window,
    }
}

// Regex match offsets are UTF-8 boundary-safe, so slicing by start/end is valid here.
fn extract_context_window(text: &str, start: usize, end: usize, window: u8) -> String {
    let before = trim_to_chars_start(&text[..start], usize::from(window));
    let after = trim_to_chars_end(&text[end..], usize::from(window));
    [before, text[start..end].to_string(), after].concat()
}

fn trim_to_chars_start(text: &str, max_chars: usize) -> String {
    if text.chars().nth(max_chars).is_none() {
        return text.to_string();
    }
    let cut_at =
        text.char_indices().rev().nth(max_chars.saturating_sub(1)).map(|(idx, _)| idx).unwrap_or(0);
    text[cut_at..].to_string()
}

fn trim_to_chars_end(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    text.chars().take(max_chars).collect()
}

fn builtin_rules() -> &'static [BuiltinRule] {
    static BUILTIN: OnceLock<Vec<BuiltinRule>> = OnceLock::new();
    BUILTIN
        .get_or_init(|| {
            BUILTIN_RULES
                .iter()
                .map(|spec| BuiltinRule {
                    rule_id: spec.rule_id,
                    category: spec.category,
                    priority: spec.priority,
                    matcher: RegexBuilder::new(spec.pattern)
                        .size_limit(REGEX_SIZE_LIMIT_BYTES)
                        .build()
                        .expect("built-in regex patterns must compile"),
                    action_override: builtin_action_override(spec.rule_id),
                    replacement_template: builtin_replacement_template(spec.rule_id),
                    validator: spec.validator,
                    normalization: spec.normalization,
                    deterministic_context: spec
                        .deterministic_context
                        .map(compile_builtin_context_policy),
                    field_gate: spec.field_gate.map(compile_field_gate),
                })
                .collect()
        })
        .as_slice()
}
fn compile_field_gate(spec: BuiltinFieldGateSpec) -> CompiledFieldGate {
    CompiledFieldGate {
        json_pointer_suffixes: spec
            .json_pointer_suffixes
            .iter()
            .map(|suffix| suffix.to_string())
            .collect(),
    }
}
impl CompiledFieldGate {
    fn matches_json_pointer(&self, json_pointer: &str) -> bool {
        self.json_pointer_suffixes.iter().any(|suffix| json_pointer.ends_with(suffix))
    }
}

#[cfg(test)]
#[path = "runtime_rules_tests.rs"]
mod tests;
