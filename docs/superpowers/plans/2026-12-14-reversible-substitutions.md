# Reversible Substitutions Implementation Plan

**Goal:** Let operators map literal keys to case-preserving stand-in values (`secret` → `с3кр3т`) that replace every occurrence on the way to the LLM or MCP upstream and are restored byte-exactly in client responses.

**Architecture:** Each `reversible_substitutions` entry compiles to one ordinary `replace` custom rule carrying an index-only template (`[PKV_SUBST:<i>]`). The transform stage replaces the matched occurrences, transfers case, and records `variant → original occurrence` in the existing request-scoped `RehydrationMap`. The restore engine learns a second candidate kind beside `__PKV_` tokens, so every path that restores tokens today (LLM JSON, buffered/passthrough/live Chat SSE, Responses text, tool-call arguments, MCP output) restores variants with no change in the proxy crates.

**Tech stack:** Rust 2021, `regex`, `serde`, `serde_yaml`, the existing `SanitizationEngine`, `RehydrationMap` and `SseStreamRehydrator`, `cargo test`, and the root `tests/` mock-provider and mock-MCP fixtures. No new crates or Cargo features.

**Spec:** The approved `DESIGN_FOR_REVIEW` of 2026-12-14 is binding and is restated in **Global constraints** and **Shared contract** below, because the implementer cannot read the planning conversation. Repository baseline: `specs/015-reversible-tokenization/spec.md`; its request-scoped restoration and metadata-only audit are inherited unchanged.

## Global Constraints

- **Behavior for everyone else:** a profile with an empty `reversible_substitutions` map behaves exactly as today. The only permitted change for such profiles is the mechanical struct-literal update of Task 1.
- **Matching (user decision):** a key is a literal matched as a case-insensitive substring. Case is carried onto the value; restoration is byte-exact.
- **Request-scoped restoration:** only variants minted in the current request are restored. An alias the model or a tool produces without a key in the request stays literal.
- **Precedence:** generated rules have priority `1 + key chars` (max 99), so any explicit rule with priority ≥ 100, and any `mask`/`redact`/`block` hit, wins over a substitution. The existing `…_marker` rule of the local config is left untouched: tokens keep winning over substitutions for those words.
- **Canonical neighbour forms are in scope (user decision):** lower, UPPER and Capitalized forms of a used entry are restorable even if the request contained only one case form.
- **Key material:** a profile with substitutions requires `sanitization.rehydration_key`; startup and engine construction fail closed without it.
- **Secrets:** keys never appear in rule ids, templates, `Debug` output, validation or error messages, logs, audit, explain or TransformPlan. Values appear only upstream, never in metadata.
- **Repository rules:** no new crates, dependencies or features; new code goes into new files and touched modules stay within 350–550 lines where they are within it today (`lib.rs`, `validate.rs` and `model/sanitization.rs` are already oversized: add the minimum and nothing else); English comments on separate lines above code; doc-comments on public items; do not run `cargo fmt`; do not edit `env/pokrov.local.yaml`; do not fix the out-of-scope observations (`{match}` documented but unimplemented; oversized files).
- **Concurrency:** the dependency graph below identifies independent work with disjoint files, as requested. `AGENTS.md` §7 also says "MUST NOT spawn multiple agents for EDITING"; the main session decides how to schedule.
- **Status of commands:** every command below is a planned focused check, not a result.
- **Controller amendment (execution order, recorded by the main session):** Task 2 additionally implements `SubstitutionTable::{is_active, find}` and the variant branch of `rehydrate_bytes` described in Task 4 Step 6, because the Task 2 acceptance tests restore variants through `rehydrate_text` and `rehydrate_value`. Task 4 Step 6 is therefore already satisfied when Task 4 starts, and Task 4 Step 5 implements only `is_prefix`. No interface, test or behaviour of this plan changes.
- **Controller amendment 2 (after the review of Task 2, recorded by the main session):** (a) Precedence is implemented as stated above: in `resolve_overlaps` a `Replace` span carrying a substitution template loses to an overlapping `Mask`, `Redact` or `Block` hit regardless of priority; nothing else changes. (b) A span won by a substitution renders every substitution entry merged into it: the winning entry first, then each `custom.substitution.<j>` named in `suppressed_rule_ids` in descending priority, so a cap-exhausted tail substitutes every entry, not only the winner. (c) `compile_entries` rejects an empty value like an empty key. (d) `CompiledCustomRule` and `PolicyProfile` print neither a matcher nor the substitution map in `Debug`. (e) Configuration validation additionally rejects a value that contains any key, ignoring case. (f) Task 7 measures one extra case: a 100 KiB leaf holding 500 minted-token echoes and one variant, restored through `rehydrate_text`.

## Shared contract

Every task references these names. Producers must not rename them; consumers must not re-define them.

### C1 — `pokrov_core::types::PolicyProfile` (Task 1)

```rust
/// Literal key → stand-in value. Empty disables the feature for the profile.
#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
pub reversible_substitutions: BTreeMap<String, String>,
```

### C2 — `pokrov_config::model::SanitizationProfile` (Task 1)

Same field, same attributes. `to_policy_profile` copies it with `profile.reversible_substitutions.clone()`. YAML shape:

```yaml
sanitization:
  profiles:
    custom:
      reversible_substitutions:
        secret: "с3кр3т"
```

### C3 — `pokrov_core::rehydrate` new items (Tasks 2 and 4, file `rehydrate/substitution.rs`)

```rust
pub const SUBSTITUTION_PLACEHOLDER: &str = "[PKV_SUBST]";
pub const MAX_SUBSTITUTION_BYTES: usize = 64;

#[derive(Clone)]
pub struct CompiledSubstitution { /* private: index, key, value, matcher: Regex */ }

impl CompiledSubstitution {
    pub fn template(index: usize) -> String;                 // "[PKV_SUBST:<index>]"
    pub fn template_index(template: &str) -> Option<usize>;  // parses only that exact shape
    pub fn key(&self) -> &str;
    pub fn value(&self) -> &str;
    pub(crate) fn substitution_rule(&self) -> crate::detection::CompiledCustomRule;
    pub(crate) fn substitute(&self, fragment: &str, map: &mut RehydrationMap) -> String;
}

pub fn compile_substitutions(profile: &PolicyProfile) -> Result<Vec<CompiledSubstitution>, EvaluateError>;
pub(crate) fn compile_entries(entries: &BTreeMap<String, String>, profile_id: &str)
    -> Result<Vec<CompiledSubstitution>, EvaluateError>;
```

- **`Debug`:** manual implementation printing `CompiledSubstitution(***)`; the engine derives `Debug` and must not print keys or values.
- **`compile_entries`:** entries in `BTreeMap` key order; `index` is that position. Pattern `(?i)` + `regex::escape(key)`, compiled with `crate::detection::deterministic::pattern::compile_pattern`. An empty key is `EvaluateError::InvalidProfile`; every message names the entry as `profile '<id>' reversible_substitutions[<index>]` and never echoes key or value.
- **`substitution_rule`:** `rule_id = "custom.substitution.<index>"`, category `DetectionCategory::Custom`, action `PolicyAction::Replace`, priority `99.min(1 + key.chars().count())`, template `Self::template(index)`, `matcher` cloned, all three `deterministic*` fields `None`.
- **`substitute`:** for every `self.matcher.find_iter(fragment)` match, in order:
  1. `variant = self.variant_for(original)`; `None` leaves the occurrence verbatim.
  2. On first use of this entry in the request, activate its three canonical neighbours as *synthetic* entries: `(value.to_lowercase(), key.to_lowercase())`, `(value.to_uppercase(), key.to_uppercase())`, `(capitalize(value.to_lowercase()), capitalize(key.to_lowercase()))`, each inserted only if the variant is absent. `capitalize(s)` uppercases the first char of the already-lowercased `s`.
  3. Claim `variant → original`: insert when free; accept when the stored original equals `original`; overwrite when the stored entry is synthetic; otherwise (another actual original owns it) leave the occurrence verbatim.
  4. Each substituted occurrence increments `RehydrationMap::spans_total`.
  Returns `fragment.to_string()` when nothing was substituted.
- **`variant_for(original)`:**
  - Equal char count of key and value: per-character carry. For each pair `(o, v)` of `original.chars().zip(value.chars())` push `v.to_uppercase()` when `o.is_uppercase()`, else `v.to_lowercase()`. This covers mixed case.
  - Otherwise three whole-string classes: *Lower* (no char `is_uppercase()`) → `value.to_lowercase()`; *Upper* (no char `is_lowercase()` and at least one `is_uppercase()`) → `value.to_uppercase()`; *Capitalized* (first char `is_uppercase()`, no later char `is_uppercase()`) → `capitalize(value.to_lowercase())`; anything else → `None`.

### C4 — `pokrov_core::rehydrate::RehydrationMap` (Tasks 2 and 4)

```rust
// new private field, type defined in rehydrate/substitution.rs
substitutions: SubstitutionTable
pub(crate) fn has_substitutions(&self) -> bool;
```

- `is_empty()` is true only when both the token map and the substitution table are empty. `spans_total()` counts tokenized spans plus substituted occurrences. `Debug` prints only counts.
- `SubstitutionTable` (crate-private, `Clone + Default`) stores `variant (String) → { original: String, synthetic: bool }` plus a two-byte prefilter: a 256-entry table of lead bytes, and for each lead byte a 256-bit set of admissible second bytes (a one-byte variant sets all bits).
- **Task 4 adds** the scan API, byte-based, no UTF-8 validation of the input:

```rust
impl SubstitutionTable {
    pub(crate) fn is_active(&self) -> bool;
    pub(crate) fn find(&self, data: &[u8]) -> Option<(usize, &str, &str)>; // (offset, variant, original), earliest complete variant
    pub(crate) fn is_prefix(&self, tail: &[u8]) -> bool;                    // tail is a proper byte prefix of ≥ 1 stored variant
}
```

### C5 — `pokrov_core::rehydrate::RehydrationContext` (Task 2)

```rust
pub struct RehydrationContext<'a> {
    pub deriver: &'a TokenDeriver,
    pub map: &'a mut RehydrationMap,
    pub substitutions: &'a [CompiledSubstitution],
}
```

### C6 — Engine wiring (Task 2)

- `CompiledProfile` (private, `crates/pokrov-core/src/lib.rs`) gains `substitutions: Vec<CompiledSubstitution>`.
- `SanitizationEngine::new`: for each profile, compile substitutions, then `custom_rules = compile_custom_rules(&profile)?` extended with `entry.substitution_rule()` for every entry, so substitutions are scanned after all explicit rules. The existing fail-closed check for a missing `rehydration_key` also fires when `!profile.reversible_substitutions.is_empty()`, with its own message mentioning "reversible substitutions".
- `evaluate_internal`: `RehydrationContext { deriver, map: &mut rehydration_map, substitutions: &compiled_profile.substitutions }`.

### C7 — Transform branch (Task 2, `crates/pokrov-core/src/transform/mod.rs`)

In `transform_fragment`, before the generic `Some(template) => template.to_string()` arm:

```rust
Some(template) if let Some(index) = CompiledSubstitution::template_index(template) => match rehydration {
    Some(context) => match context.substitutions.get(index) {
        Some(entry) => entry.substitute(fragment, context.map),
        None => template.to_string(),
    },
    None if verbatim_unminted_replace => fragment.to_string(),
    None => SUBSTITUTION_PLACEHOLDER.to_string(),
},
```

`replacement_upper_bound`: a substitution template with `mints_tokens` bounds as `fragment_bytes.saturating_mul(4 * MAX_SUBSTITUTION_BYTES)`; without it, as `SUBSTITUTION_PLACEHOLDER.len()`.

### C8 — Configuration validation (Task 3, `crates/pokrov-config/src/validate/substitutions.rs`)

```rust
pub(super) fn validate_reversible_substitutions(profile_id: &str, profile: &SanitizationProfile, issues: &mut Vec<ValidationIssue>);
pub(crate) fn profile_uses_reversible_substitutions(profile: &SanitizationProfile) -> bool;
```

Issue paths are `sanitization.profiles.<id>.reversible_substitutions[<index>]` with suffix `.key` or `.value`; `<index>` is the position in key order. Messages never contain key or value text.

## Review focus

| Case to prevent or pin | Owning evidence |
|---|---|
| Lower, UPPER, Capitalized carry for an equal-length value | Task 2 `equal_length_value_carries_lower_upper_and_capitalized_case` |
| Mixed case on an equal-length value (`sECReT` → `с3КР3Т` → `sECReT`) | Task 2 `equal_length_value_carries_mixed_case_per_character`; Task 4 split test |
| Unequal-length value: three classes; mixed-case occurrence stays verbatim | Task 2 `unequal_length_value_uses_three_case_classes` |
| Variant collision never corrupts a second original | Task 2 `variant_collision_leaves_second_occurrence_verbatim`, `value_without_cased_characters_cannot_carry_case` |
| `max_hits_per_request` tail still substitutes every occurrence | Task 2 `hit_limit_tail_substitutes_every_occurrence_in_tail` |
| Substitution winning a union with an `allow` span keeps the rest verbatim | Task 2 `substitution_wins_over_allow_span_and_substitutes_inside_union` |
| Stricter or higher-priority rules hide the key instead | Task 2 `stricter_and_higher_priority_rules_win_over_substitutions` |
| Output path never rewrites a key the model wrote itself; dry-run shows `[PKV_SUBST]` | Task 2 `evaluate_renders_placeholder_in_dry_run_and_verbatim_in_enforce`; Task 6 dry-run test |
| Keys and values never reach metadata | Task 2 `metadata_never_contains_key_or_value`; Task 3 `issues_never_echo_key_or_value_text`; Task 6 dry-run test |
| Alias split across deltas, ending at a boundary, or tail equal to a proper prefix | Task 4 chat-text tests; Task 6 split-delta tests |
| Alias split inside `function.arguments`, multi-byte split, inner-JSON keys untouched | Task 4 tool-argument tests |
| Unindexed choice, non-carry fields, oversize frames: split alias stays literal and is not counted | Task 4 `unindexed_choice_split_variant_stays_literal`, `field_without_carry_keeps_split_variant_literal`, `oversize_event_alias_is_not_restored` |
| Model-rewritten alias is neither restored nor counted | Task 4 `rehydrate_text_ignores_mutated_aliases` |
| Model-changed case restores through neighbours | Task 2 `activation_registers_canonical_neighbours_once`; Task 4 `capitalized_neighbour_restores_from_single_case_request` |
| Request-scoped: alias absent from the request stays literal | Task 4 `alias_absent_from_request_is_left_alone`; Task 6 `mcp_output_alias_absent_from_arguments_is_not_restored` |
| `tools` definitions stay byte-identical upstream | Task 6 `upstream_never_sees_key_and_tools_definitions_stay_verbatim` |
| Startup rejects every invalid map and a missing key | Task 3 validation tests; Task 2 `engine_fails_closed_without_rehydration_key`; Task 6 `missing_rehydration_key_fails_config_validation_for_substitutions` |
| Latency stays inside the budget | Task 7 |
| Accepted, no test: a variant that begins inside an unknown `__PKV_` marker run may restore only when it arrives unsplit. It requires a hex-shaped value inside an already-anomalous marker. | — |

### Task 1: Add `reversible_substitutions` to the profile models

**Depends on:** None.

**Files:**
- Modify: `crates/pokrov-core/src/types.rs` (`PolicyProfile`, around line 184)
- Modify: `crates/pokrov-config/src/model/sanitization.rs` (`SanitizationProfile` around line 64, `to_policy_profile` around line 226, the three `default_*_profile()` literals, the test literal around line 601)
- Modify: `crates/pokrov-config/src/validate_tests.rs` (the three `SanitizationProfile` literals of `valid_config()`)
- Modify: every `PolicyProfile { … }` literal listed in Appendix A
- Test: inline `tests` module of `crates/pokrov-config/src/model/sanitization.rs`

**Interfaces:**
- Consumes: None.
- Produces: C1, C2.

- [ ] Step 1: Add the test `reversible_substitutions_default_to_empty_parse_and_copy_to_policy_profile` next to `rehydration_token_hex_len_defaults_to_16_and_parses_explicit_values`, using the same minimal YAML document. Assertions: the parsed config has an empty map for every profile; adding `reversible_substitutions: {secret: "с3кр3т"}` under `profiles.custom` yields `config.sanitization.profiles.custom.reversible_substitutions["secret"] == "с3кр3т"`; `config.evaluator_config().profiles["custom"].reversible_substitutions["secret"] == "с3кр3т"`; `serde_yaml::to_string(&config_without_field)?` does not contain `reversible_substitutions`.
- [ ] Step 2: Run `cargo test -p pokrov-config reversible_substitutions` -> expected FAIL (no such field).
- [ ] Step 3: Add the field to both structs exactly as in C1 and C2; set it in `to_policy_profile`; add `reversible_substitutions: BTreeMap::new()` to every struct literal in the listed files and in Appendix A. Change nothing else in those files.
- [ ] Step 4: Run `cargo test -p pokrov-config` -> expected PASS. Run `cargo test -p pokrov-core --lib` -> expected PASS.
- [ ] Step 5: Run `cargo test -p pokrov-proxy-llm --no-run`, `cargo test -p pokrov-proxy-mcp --no-run`, `cargo test -p pokrov --test integration --no-run` and `cargo test -p pokrov --test performance --no-run` -> all compile.

**Acceptance:** Both profile structs carry an empty-by-default map that round-trips through YAML and reaches `PolicyProfile`. Every crate and root test target compiles; no test outcome changes.

### Task 2: Compile substitutions and apply them on the request path

**Depends on:** Task 1.

**Files:**
- Create: `crates/pokrov-core/src/rehydrate/substitution.rs`
- Create: `crates/pokrov-core/src/rehydrate/substitution/tests.rs` (declared with `#[cfg(test)] mod tests;`)
- Create: `crates/pokrov-core/src/lib/substitution_tests.rs` (declared in `lib.rs` as `#[cfg(test)] #[path = "lib/substitution_tests.rs"] mod substitution_tests;`)
- Modify: `crates/pokrov-core/src/rehydrate/mod.rs`
- Modify: `crates/pokrov-core/src/transform/mod.rs` (including its two `RehydrationContext { deriver: &deriver, map: &mut map }` literals, around lines 325 and 398, which gain `substitutions: &[]`)
- Modify: `crates/pokrov-core/src/lib.rs`

**Interfaces:**
- Consumes: C1; existing `compile_custom_rules`, `CompiledCustomRule`, `compile_pattern`, `EvaluateError::InvalidProfile`, `apply_transforms`, `transform_fragment`, `replacement_upper_bound`.
- Produces: C3 (without the Task 4 scan API), C4 (field, `has_substitutions`, widened `is_empty`/`spans_total`), C5, C6, C7.

- [ ] Step 1: Write the unit tests of `rehydrate/substitution/tests.rs`. Each builds entries with `compile_entries(&BTreeMap::from([(key, value)]), "p")` and calls `entry.substitute(fragment, &mut map)` on a fresh `RehydrationMap`; restoration is checked with `rehydrate_text`.
  - `equal_length_value_carries_lower_upper_and_capitalized_case`: `secret` → `с3кр3т`, `Secret` → `С3кр3т`, `SECRET` → `С3КР3Т`; each restores to its original; `spans_total() == 3`.
  - `equal_length_value_carries_mixed_case_per_character`: `sECReT` → `с3КР3Т`, restores to `sECReT`.
  - `unequal_length_value_uses_three_case_classes`: key `secret`, value `проходка`: `secret` → `проходка`, `Secret` → `Проходка`, `SECRET` → `ПРОХОДКА`, `SeCrEt` unchanged and `spans_total() == 3`.
  - `activation_registers_canonical_neighbours_once`: after one `secret`, `rehydrate_text("С3кр3т и С3КР3Т")` is `Secret и SECRET` and `spans_total() == 1`.
  - `actual_occurrence_overrides_synthetic_neighbour`: fragment `Secret secret` restores `С3кр3т` → `Secret` and `с3кр3т` → `secret`.
  - `variant_collision_leaves_second_occurrence_verbatim`: key `secret`, value `1`: `Secret secret` → `1 secret`; `1` restores to `Secret`; `spans_total() == 1`.
  - `value_without_cased_characters_cannot_carry_case`: key `secret`, value `123456`: `SECRET secret` → `123456 secret`.
  - `template_round_trip`: `template(7) == "[PKV_SUBST:7]"`; `template_index` returns `Some(7)` for it and `None` for `[PKV_TOKEN]`, `literal`, `[PKV_SUBST:x]` and `[PKV_SUBST:]`.
  - `rule_shape`: id `custom.substitution.0`, category `Custom`, action `Replace`, priority `7`, template `[PKV_SUBST:0]`; `matcher.is_match` is true for `Secret` and `my_secret_key`, false for `secrt`.
  - `debug_output_contains_no_key_or_value`: `format!("{:?}", entry)` and `format!("{:?}", map)` contain neither `secret` nor `с3кр3т`.
  - `compile_rejects_empty_key_without_echoing_it`: `InvalidProfile` whose text contains `reversible_substitutions[0]` and not the other key.
- [ ] Step 2: Write the engine tests of `lib/substitution_tests.rs` through the public API only. Build the engine like `engine_with_single_profile` in `lib/tests.rs` but with `rehydration_key: Some("substitution-test-key".to_string())`, a profile with `category_actions.custom = Replace` and the given map, and call `evaluate_with_rehydration` with `EvaluationMode::Enforce` and `PathClass::Llm`.
  - `request_substitutes_keys_and_restores_byte_exactly`: content `rotate SECRET_KEY for secret-service` becomes `rotate С3КР3Т_KEY for с3кр3т-service`; its lowercase form does not contain `secret`; `rehydrate_value` on the sanitized payload returns the original payload; `outcome.rehydration.spans_total() == 2`; `decision.final_action == Replace`; `decision.hits_by_category["custom"] == 2`; `transform_metadata` contains `reversible_tokenization`.
  - `evaluate_renders_placeholder_in_dry_run_and_verbatim_in_enforce`: `evaluate` in `DryRun` returns `[PKV_SUBST]` in place of the key; `evaluate` in `Enforce` returns the payload unchanged with `transformed_fields_count == 0`.
  - `stricter_and_higher_priority_rules_win_over_substitutions`: with an added `[PKV_TOKEN]` rule for the same text at priority 900 the sanitized leaf contains `__PKV_` and `map.has_substitutions()` is false; with an added `redact` rule the leaf contains `[REDACTED]`.
  - `substitution_wins_over_allow_span_and_substitutes_inside_union`: categories with `pii: Allow` and no disabled built-ins; content `visit secret.example.com docs` becomes `visit с3кр3т.example.com docs` and restores exactly.
  - `hit_limit_tail_substitutes_every_occurrence_in_tail`: `max_hits_per_request: 1`; content `secret one secret two secret` becomes `с3кр3т one с3кр3т two с3кр3т`, restores exactly, `hit_limit_reached == true`.
  - `longer_key_wins_among_overlapping_substitutions`: entries `secret` and `top secret`; `top secret` restores as `top secret`.
  - `engine_fails_closed_without_rehydration_key`: `rehydration_key: None` with a non-empty map yields `Err(EvaluateError::InvalidProfile(_))` containing `reversible substitutions`.
  - `metadata_never_contains_key_or_value`: the JSON of `result.explain`, `result.audit` and `result.decision`, and every string of `engine.trace_foundation_flow(request)?.transform_plan.per_hit_operator_mapping`, contains neither `secret` (case-insensitively) nor `с3кр3т`; the mapping contains `[PKV_SUBST:0]`.
- [ ] Step 3: Run `cargo test -p pokrov-core --lib rehydrate::substitution::tests` and `cargo test -p pokrov-core --lib substitution_tests` -> expected FAIL (unresolved names).
- [ ] Step 4: Implement `rehydrate/substitution.rs` (C3: constants, `CompiledSubstitution`, `compile_entries`, `compile_substitutions`, `SubstitutionTable` with activation and claim), and update `rehydrate/mod.rs`: `mod substitution;`, `pub use` of the four public items, the new map field in `RehydrationMap` and its `Default`, the widened `is_empty`, the `Debug` counts, `has_substitutions`, and C5. Update the doc-comments of `RehydrationMap`, `RehydrateReport` and `RehydrationContext` to state that they cover substituted occurrences.
- [ ] Step 5: Implement C7 in `transform/mod.rs` and C6 in `lib.rs`.
- [ ] Step 6: Run `cargo test -p pokrov-core --lib rehydrate::substitution::tests`, `cargo test -p pokrov-core --lib substitution_tests`, `cargo test -p pokrov-core --lib transform::` and `cargo test -p pokrov-core --lib rehydrate::tests` -> expected PASS.
- [ ] Step 7: Run `cargo test -p pokrov-core --lib` and `cargo clippy -p pokrov-core --all-targets --all-features` -> PASS, no new warning.

**Acceptance:** With a configured map, every key occurrence in a request leaf is replaced upstream by the case-matched value, the request map can restore it exactly, and metadata carries only counts and index templates. With an empty map every existing test passes unchanged.

### Task 3: Validate the substitution map at startup

**Depends on:** Task 1. Parallel-safe with Tasks 4 and 5.

**Files:**
- Create: `crates/pokrov-config/src/validate/substitutions.rs`
- Create: `crates/pokrov-config/src/validate/substitutions_tests.rs` (declared with `#[cfg(test)] #[path = "substitutions_tests.rs"] mod tests;`)
- Modify: `crates/pokrov-config/src/validate.rs` (`mod substitutions;` beside `mod guards;`, one call at the end of `validate_profile`, the key-requirement predicate and message in `validate_rehydration_key`)

**Interfaces:**
- Consumes: C2, `ValidationIssue::new`, `validate_runtime_config`.
- Produces: C8.

- [ ] Step 1: Write `substitutions_tests.rs` with a local YAML fixture that deserializes into `RuntimeConfig` and a `file:` rehydration key written to a temporary file, as `accepts_pkv_token_rule_with_resolvable_rehydration_key` in `validate_tests.rs` does. Tests: `accepts_valid_map_with_resolvable_key`; `rejects_map_without_rehydration_key` (path `sanitization.rehydration_key`); `rejects_empty_key_and_empty_value`; `rejects_control_characters`; `rejects_value_over_64_bytes_and_accepts_exactly_64`; `rejects_values_containing_marker_syntax` (`__PKV_`, `[PKV_`); `rejects_value_equal_to_any_key` (exact and case-insensitive); `rejects_case_insensitive_duplicate_values`; `rejects_prefix_related_values` (`с3кр3т` with `с3кр3тs`); `empty_map_needs_no_rehydration_key`; `issues_never_echo_key_or_value_text`.
- [ ] Step 2: Run `cargo test -p pokrov-config substitutions` -> expected FAIL (unresolved module).
- [ ] Step 3: Implement C8. Order entries by key; check in this order and report every issue: empty key; control character (U+0000–U+001F, U+007F) in key or value; empty value; value longer than `MAX_SUBSTITUTION_BYTES` (compare against `pokrov_core::rehydrate::MAX_SUBSTITUTION_BYTES`); marker syntax in value; value equal to any key after `to_lowercase()`; duplicate lowercased values; one lowercased value a proper prefix of another.
- [ ] Step 4: In `validate.rs`, make `profile_uses_reversible_marker` also true for a profile with a non-empty map and extend its message to `must be set when any profile uses [PKV_TOKEN] replacement or reversible_substitutions`; update any assertion in `validate_tests.rs` that pins the old text.
- [ ] Step 5: Run `cargo test -p pokrov-config` and `cargo clippy -p pokrov-config --all-targets --all-features` -> PASS, no new warning.

**Acceptance:** An invalid map or a missing key stops startup with an issue path that names the entry by index only; a valid map with a resolvable key passes.

### Task 4: Restore variants on every response path

**Depends on:** Task 2. Parallel-safe with Tasks 3 and 5.

**Files:**
- Modify: `crates/pokrov-core/src/rehydrate/mod.rs` (`rehydrate_bytes`, `holdback_index`)
- Modify: `crates/pokrov-core/src/rehydrate/substitution.rs` (scan API of C4)
- Modify: `crates/pokrov-core/src/rehydrate/sse/tool_arguments/inner_json/matching.rs` (`scan`)
- Modify (one `mod substitution;` line each): `crates/pokrov-core/src/rehydrate/tests.rs`, `crates/pokrov-core/src/rehydrate/sse/chat_text/tests.rs`, `crates/pokrov-core/src/rehydrate/sse/tool_arguments/tests/mod.rs`
- Create: `crates/pokrov-core/src/rehydrate/tests/substitution.rs`, `crates/pokrov-core/src/rehydrate/sse/chat_text/tests/substitution.rs`, `crates/pokrov-core/src/rehydrate/sse/tool_arguments/tests/substitution.rs`

**Interfaces:**
- Consumes: C3, C4, `TOKEN_PREFIX`, `find_subslice`, `abbreviation::{hold_at, restore_at, run_end}`, the existing test helpers `field_event`, `collected_text`, `MODES`, `FIELDS` (`chat_text/tests.rs`), `event`, `arg_for`, `assembled`, `Harness`, `parse_events` (`tool_arguments/tests/mod.rs`).
- Produces: `SubstitutionTable::{is_active, find, is_prefix}`.

Each new test file defines one helper that returns `(RehydrationMap, Vec<CompiledSubstitution>)` from `compile_entries` and one `substitute` call per given occurrence.

- [ ] Step 1: Write `rehydrate/tests/substitution.rs`:
  - `rehydrate_text_restores_variants_byte_exactly`: `use С3КР3Т_KEY and с3кр3т` → `use SECRET_KEY and secret`; `restored == 2`, `unrestored == 0`.
  - `rehydrate_text_ignores_mutated_aliases`: `cekpet`, `c3kp3t`, `с3кр3`, `с3кр3т ` padded are returned unchanged with a zero report.
  - `restores_tokens_and_variants_in_position_order`: a text holding a token, a variant and a second token restores each once; `restored == 3`.
  - `rehydrate_value_restores_variants_in_string_leaves_only`: JSON keys are untouched.
  - `alias_absent_from_request_is_left_alone`: a fresh map leaves an alias unchanged.
  - `passthrough_driver_is_partition_invariant`: `SseStreamRehydrator::new(map)` fed a plain-text SSE line containing `с3кр3т`, once whole and once split at every byte offset (including inside multi-byte characters), emits identical bytes.
- [ ] Step 2: Write `chat_text/tests/substitution.rs`, iterating `MODES` and `FIELDS` where a carry applies:
  - `restores_variant_split_at_every_character_boundary`: `с3кр3т` and `С3КР3Т`, every char-boundary cut, collected text equals the original, `restored == 1`, `unrestored == 0`.
  - `complete_variant_at_delta_boundary_is_not_delayed`: the first event already carries the restored text and `finish()` is empty.
  - `trailing_proper_prefix_is_held_then_completed`: `xс3к` | `р3т` emits `x` then `secret`.
  - `trailing_prefix_flushes_literally_at_stream_end`: `xс3к` then `finish()` yields `xс3к` with `unrestored == 0`.
  - `trailing_first_char_is_delayed_by_one_event`: `это с` | `лово` yields `это ` then `с лово`.
  - `capitalized_neighbour_restores_from_single_case_request`: map minted from `secret` only; `С3кр3т — это` → `Secret — это`.
  - `unindexed_choice_split_variant_stays_literal`: an event without `index`, split `с3к` | `р3т`, output contains the literal alias, `restored == 0`.
  - `field_without_carry_keeps_split_variant_literal`: the `reasoning` field, split across events, stays literal.
  - `responses_text_carry_restores_split_variant`: `responses_delta_event` with a split variant restores.
  - `oversize_event_alias_is_not_restored`: an event larger than `MAX_EVENT_BUFFER_BYTES` is forwarded raw and both counters stay 0.
- [ ] Step 3: Write `tool_arguments/tests/substitution.rs`:
  - `arguments_restore_variant_split_at_every_byte_boundary`: `{"path":"src/с3кр3т.rs"}` split at every byte offset across two events assembles to `{"path":"src/secret.rs"}`; `restored == 1`.
  - `variant_in_inner_json_key_is_not_restored`: `{"с3кр3т":"x"}` stays.
  - `inner_escaped_alias_stays_literal_and_valid`: `{"p":"\u04413\u043a"}` stays unchanged.
  - `max_length_value_prefix_is_held`: a 64-byte value, split after 63 bytes, completes.
  - `mixed_token_and_variant_arguments_restore_together`: one token and one variant in the same argument string.
- [ ] Step 4: Run `cargo test -p pokrov-core --lib rehydrate::tests::substitution`, `... rehydrate::sse::chat_text::tests::substitution` and `... rehydrate::sse::tool_arguments::tests::substitution` -> expected FAIL.
- [ ] Step 5: Implement the scan API of C4 with the two-byte prefilter.
- [ ] Step 6: In `rehydrate_bytes`, when `map.has_substitutions()`, take the earlier of the next `__PKV_` marker and `map.substitutions.find(rest)`; a variant appends its original, counts `restored`, and advances by the variant length. The token-only branch stays byte-for-byte the existing code.
- [ ] Step 7: In `holdback_index`, when `map.has_substitutions()`: in the main loop a complete variant located before the next marker advances `resolved_end` past it; after the existing short-tail loop, scan `pending[start..]` with `start = max(len - (MAX_SUBSTITUTION_BYTES - 1), resolved_end)` and return the first index where `is_prefix` holds.
- [ ] Step 8: In `matching.rs::scan`, consider `map.substitutions.find(buf)` for `matched` and `map.substitutions.is_prefix(&buf[idx..])` at every index for `prefix`. The abbreviation logic in `lexer.rs::settle` needs no change: `abbreviation::hold_at` already returns false for a tail that does not start with `__PKV_`.
- [ ] Step 9: Run the three filters from Step 4, then `cargo test -p pokrov-core --lib` and `cargo clippy -p pokrov-core --all-targets --all-features` -> PASS, no new warning.

**Acceptance:** A variant is restored exactly once on the generic text pass, the buffered and passthrough SSE drivers, the Chat text carries, Responses text and streamed tool arguments, independently of how transport chunks and deltas split it. Without substitutions the restore engine behaves and costs exactly as before.

### Task 5: Document the feature

**Depends on:** Task 1. Parallel-safe with Tasks 3 and 4.

**Files:**
- Modify: `docs/configuration.md`
- Modify: `config/pokrov.example.yaml`, `config/pokrov.test.yaml`

**Interfaces:**
- Consumes: C1, C2, C8.
- Produces: None.

- [ ] Step 1: In the profile-fields table of `docs/configuration.md`, add the row `reversible_substitutions | map<string,string> | {} | Literal key → stand-in value; see "Reversible substitutions"`. Extend the `rehydration_key` row to say it is also required for substitutions.
- [ ] Step 2: Add a section `### Reversible substitutions (\`reversible_substitutions\`)` directly before `### deterministic_recognizers` with: the YAML example; matching (case-insensitive substring, code identifiers included); case carry (per character for equal-length values, three classes otherwise, mixed case on unequal-length values left as is); generated rule shape and precedence; the three-way rendering (minted with a request map, verbatim on output paths, `[PKV_SUBST]` in dry-run); restoration scope (request-scoped, exact bytes, canonical neighbours, after output policy, on every path listed for tokens); limits (value ≤ 64 bytes, no control characters, no marker syntax, no value equal to a key, unique and non-prefix-related values, `rehydration_key` required); limitations (model-rewritten aliases are neither restored nor counted, `tools` definitions are not substituted, split aliases stay literal where split tokens do).
- [ ] Step 3: Add a commented example block under `profiles.custom` in both YAML files, with a two-line English comment stating the purpose and the key requirement. Keep it commented: `config/pokrov.example.yaml` is loaded by `tests/contract/runtime_config_contract.rs`.
- [ ] Step 4: Run `cargo test -p pokrov --test contract runtime_config_contract` -> PASS.

**Acceptance:** An operator can configure the feature from the documentation alone, and both shipped YAML files still load.

### Task 6: Service-level round-trip tests

**Depends on:** Tasks 3 and 4. Parallel-safe with Task 7.

**Files:**
- Create: `tests/integration/reversible_substitution_path.rs`
- Modify: `tests/integration.rs` (add `#[path = "integration/reversible_substitution_path.rs"] mod reversible_substitution_path;` in alphabetical position, after `reversible_tokenization_path`)

**Interfaces:**
- Consumes: `llm_proxy_test_support::{start_mock_provider, write_key_file, write_runtime_config, MockProviderMode}`, `mcp_test_support::{start_mock_mcp_server, MockMcpMode}`, `pokrov_runtime::bootstrap::spawn_runtime_for_tests`.

Model the file on `tests/integration/reversible_tokenization_path.rs`: one `llm_config(...)` and one `mcp_config(...)` builder whose `custom` profile carries `reversible_substitutions: {secret: "с3кр3т"}` and a `file:` rehydration key, and requests that select the profile with `"metadata": {"profile": "custom"}`.

- [ ] Step 1: Write the tests.
  - `llm_json_round_trip_substitutes_upstream_and_restores_client_response`: `MockProviderMode::Json` answering `rotate С3КР3Т_KEY`; the captured upstream body contains `С3КР3Т_KEY` and not `SECRET_KEY` (case-insensitively `secret`); the client body contains `SECRET_KEY` and neither `с3кр3т` nor `__PKV_`.
  - `llm_sse_passthrough_restores_variant_split_across_delta_events`: `MockProviderMode::SseChunked` emitting `с3к` and `р3т` as separate deltas; the stream body contains `secret`.
  - `llm_sse_live_path_restores_variant_after_output_policy`: the `output_sanitization: true` route, as `llm_sse_live_path_restores_tokens_after_output_policy` does.
  - `upstream_never_sees_key_and_tools_definitions_stay_verbatim`: a request whose `tools[0].function.description` and user content both contain `secret`; the captured `tools` equals the sent `tools`, the captured content does not.
  - `dry_run_evaluate_renders_placeholder_without_key_in_metadata`: `POST /v1/sanitize/evaluate` with `mode: dry_run`; `transform.sanitized_payload` contains `[PKV_SUBST]`; the serialized `explain` and `audit` contain neither the key nor the value.
  - `mcp_sanitize_arguments_substitutes_upstream_and_restores_output`: `sanitize_arguments: true`, arguments `{"path":"secret/src/lib.rs"}`, tool output text `read с3кр3т/src/lib.rs`; the mock MCP server receives `с3кр3т`, the client receives `secret`.
  - `mcp_output_alias_absent_from_arguments_is_not_restored`: arguments without the key, tool output containing `с3кр3т`; the client receives `с3кр3т`.
  - `missing_rehydration_key_fails_config_validation_for_substitutions`: no `rehydration_key`; `spawn_runtime_for_tests` returns an error.
- [ ] Step 2: Run `cargo test -p pokrov --test integration reversible_substitution_path` -> expected FAIL before Tasks 3 and 4 land, PASS afterwards.
- [ ] Step 3: Run `cargo test -p pokrov --test integration reversible_tokenization_path` -> PASS (token behavior unchanged).

**Acceptance:** Through a real runtime, a key in a request reaches the mock upstream only as the alias and the client response carries the original, on the JSON, passthrough SSE, live SSE and MCP paths.

### Task 7: Latency micro-measurement

**Depends on:** Task 4. Parallel-safe with Task 6.

**Files:**
- Create: `tests/performance/reversible_substitution_overhead.rs`
- Modify: `tests/performance.rs` (wire it like `prompt_guard_baseline`: `#[cfg(not(debug_assertions))] #[path = "performance/reversible_substitution_overhead.rs"] mod reversible_substitution_overhead;`)

**Interfaces:**
- Consumes: `pokrov_core::{SanitizationEngine, rehydrate::{rehydrate_value, EventRehydrator}}`, `pokrov_core::types::{EvaluatorConfig, EvaluateRequest, PolicyProfile, …}`.
- Produces: None.

- [ ] Step 1: Write `substitution_overhead_stays_within_budget` as a direct engine measurement, with the fixture generated before timing.
  - Profile `custom` with 50 entries `secretNN` → `с3кр3тNN` for `NN` in `00..=49`, `max_hits_per_request: 4096`, all categories `allow`.
  - Request payload: one string leaf of about 200 KB of mixed Russian and English prose with about 1,000 key occurrences in lower, UPPER and Capitalized form.
  - Baseline: the same profile with an empty map, same payload.
- [ ] Step 2: After 5 warm-ups, record 30 samples each and print median and p95 with `--nocapture` for: `evaluate_with_rehydration` with the map; the baseline; `rehydrate_value` on the sanitized payload; and 200 Cyrillic-heavy 4 KB `content` deltas without any variant through `EventRehydrator::new_chat_completions(..).rehydrate_event(..)`.
- [ ] Step 3: Assert, in release mode: request p95 with the map ≤ 50 ms and ≤ baseline p95 + 25 ms; response p95 ≤ 10 ms; the 200 holdback-heavy deltas together ≤ 40 ms.
- [ ] Step 4: Run `cargo test --release -p pokrov --test performance reversible_substitution_overhead -- --nocapture` -> PASS, and record the four printed numbers in the task report.
- [ ] Step 5: If the request budget fails, stop and report the numbers; the fallback is one alternation regex for all keys, which is a design change and needs approval.

**Acceptance:** The request- and response-side cost of 50 keys on a 200 KB payload is measured and inside the stated budgets.

### Task 8: Integrated verification

**Depends on:** Tasks 5, 6 and 7.

**Files:** None.

- [ ] Step 1: Run `cargo test -p pokrov-config`, `cargo test -p pokrov-core --lib`, `cargo test -p pokrov-proxy-llm` and `cargo test -p pokrov-proxy-mcp` -> PASS.
- [ ] Step 2: Run `cargo test -p pokrov --test integration reversible_substitution_path`, `cargo test -p pokrov --test integration reversible_tokenization_path`, `cargo test -p pokrov --test contract runtime_config_contract` and `cargo test --release -p pokrov --test performance reversible_substitution_overhead -- --nocapture` -> PASS.
- [ ] Step 3: Run `cargo clippy -p pokrov-core -p pokrov-config -p pokrov-proxy-llm -p pokrov-proxy-mcp --all-targets --all-features` and `cargo clippy --release -p pokrov --tests` -> no new warning.
- [ ] Step 4: Service-level round trip. The automated form is `llm_json_round_trip_substitutes_upstream_and_restores_client_response`: a request containing the key, the captured upstream body carrying the alias, the client response carrying the original. Optional live form against the real upstream: copy `env/pokrov.local.yaml` to a scratch file outside the repository, add `reversible_substitutions` under `profiles.custom`, start the proxy on that file, send one chat request containing the key, and confirm on the LiteLLM side that only the alias arrived and the client received the original.
- [ ] Step 5: Confirm `git diff --stat` touches only the files named in Tasks 1–7, and that `env/pokrov.local.yaml` is unchanged.

**Acceptance:** All touched crates, the integration, contract and performance targets pass; the round trip is demonstrated end to end.

## Dependency / Execution Order

Task 1 -> Task 2. After Task 2: Task 3, Task 4 and Task 5 are mutually parallel-safe (disjoint files). After Task 4: Task 6 (also needs Task 3) and Task 7 are parallel-safe. Task 8 closes.

## Appendix A — `PolicyProfile { … }` literals updated in Task 1

Each gains `reversible_substitutions: BTreeMap::new()`; add `use std::collections::BTreeMap;` only where it is missing.

- `crates/pokrov-core/src/detection/mod.rs` (test module `strict_profile`)
- `crates/pokrov-core/src/detection/runtime_rules_tests.rs` (`probe_profile`)
- `crates/pokrov-core/src/ner_filter_tests.rs`
- `crates/pokrov-core/src/startup_approval_tests.rs` (two literals)
- `crates/pokrov-core/src/lib/output_budget_tests.rs` (`profile`)
- `crates/pokrov-core/src/lib/tests.rs` (seven literals, including `allow_all_profile`)
- `crates/pokrov-proxy-llm/src/handler/input_policy_tests.rs`
- `crates/pokrov-proxy-llm/src/handler/streaming/prompt_guard_trace_tests.rs`
- `crates/pokrov-proxy-llm/src/handler/streaming/trace_tests.rs`
- `crates/pokrov-proxy-llm/src/handler/streaming/sanitized/tests.rs`
- `crates/pokrov-proxy-llm/src/stream/tests.rs`
- `crates/pokrov-proxy-llm/src/stream/chat/tests.rs` (three literals)
- `crates/pokrov-proxy-llm/src/stream/chat/live_policy/hardening_tests.rs` (`profile`)
- `crates/pokrov-proxy-llm/src/stream/chat/live_policy/tests.rs` (`profile`)
- `crates/pokrov-proxy-mcp/src/handler.rs` (two test literals, around lines 616 and 756)
- `tests/common/sanitization_foundation_test_support.rs`
- `tests/integration/llm_proxy_incremental_policy/support.rs` (`parity_profile`)
