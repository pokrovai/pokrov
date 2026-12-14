# Action-Based Replacement Configuration Implementation Plan

**Goal:** Replace every replacement spelling in the configuration with one flat model in which a rule's `action` names the kind of replacement, the single data field it owns and whether the value is restored; reject every old spelling; migrate the shipped examples, the documentation, every test fixture and the live config; build and restart the service.

**Architecture:** `pokrov-config` gains a `RuleAction` / `CategoryAction` vocabulary and validates the data field per action. `to_policy_profile` maps each action onto the engine's unchanged internals (`PolicyAction::Replace` plus a template: `[PKV_TOKEN]`, the constant text, or `[ID_HASH]`). A `dictionary` rule becomes one core `DictionaryRule`; the engine compiles it into one internal rule per word that now carries the operator's id, category, priority and enabled flag. Transform, restore and overlap code do not change.

**Tech stack:** Rust 2021, `serde`, `serde_yaml`, the existing `SanitizationEngine`, `cargo test`, the root `tests/` fixtures, `scripts/pokrov-service.sh` and launchd for deployment. No new crates or dependencies.

**Spec:** The approved `DESIGN_FOR_REVIEW` of 2026-12-14 (action model), restated in **Global constraints**, **Shared contract** and the appendices. It builds on the `reversible_substitutions` feature. `docs/superpowers/plans/2026-12-14-reversible-substitutions.md` and `specs/` stay untouched as historical records.

## Global Constraints

- **Model (user decision):** the configuration stays a flat list of rules. `action` is one of `allow | mask | redact | block | token | hash | constant | dictionary`. Each action owns exactly one data field of exactly one type, named after the action: `constant: "<string>"`, `dictionary: { word: stand-in }`. `token` and `hash` have no data field. `pattern` is required for every action except `dictionary`, where it is forbidden. A dictionary rule holds several pairs that share `id`, `category`, `priority`, `enabled`.
- **No compatibility (user decision):** `action: replace`, the field `replacement`, `[PKV_TOKEN]` / `[ID_HASH]` / `pkv` as values, `categories.<category>: replace`, and the profile-level `reversible_substitutions` map are rejected. Unknown fields stop startup in `CustomRuleConfig`, `DeterministicRecognizerConfig`, `CategoryActionsConfig` and `SanitizationProfile` only; every other config section keeps its forward-compatible handling, which `tests/contract/runtime_config_contract.rs::prompt_guard_config_rejects_guard_rejection` pins for provider and route keys.
- **Identical behaviour after migration:** same matches, same priorities, same text upstream, same restoration. `mask`, `redact`, `block`, `allow` rules do not change at all.
- **Repository rules:** no new crates, dependencies or Cargo features; English comments on separate lines above code; `///` on public items; do not run `cargo fmt`; keep files within 350–550 lines where they are within it today (`lib.rs`, `validate.rs` and `model/sanitization.rs` are already larger: add the minimum there and put new code in new files).
- **Metadata only:** dictionary words and stand-ins never reach logs, audit, explain, TransformPlan, error messages or `Debug` output.
- **Off limits until Task 7:** `env/pokrov.local.yaml`. Never print its values into a report.
- **Concurrency:** the dependency graph marks tasks with disjoint files, as requested. `AGENTS.md` §7 forbids several editing agents at once; the main session decides the schedule.
- **Status of commands:** every command below is a planned focused check, not a result.

## Shared contract

### C1 — Action vocabulary (`crates/pokrov-config/src/model/rule_action.rs`, new)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction { Allow, Mask, Redact, Block, Token, Hash, Constant, Dictionary }

impl RuleAction {
    /// Engine policy action; `token`, `hash` and `constant` are the engine's `replace`.
    pub fn policy_action(self) -> pokrov_core::types::PolicyAction;
    /// Engine template of a regex-matched rule: `token` → `pokrov_core::rehydrate::REVERSIBLE_TEMPLATE`,
    /// `hash` → `"[ID_HASH]"`, `constant` → the configured text, every other action → `None`.
    pub fn replacement_template(self, constant: Option<&str>) -> Option<String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CategoryAction { Allow, Mask, Token, Redact, Block }

impl CategoryAction {
    /// Engine policy action; `token` is the engine's `replace`.
    pub fn policy_action(self) -> pokrov_core::types::PolicyAction;
}
```

Variant order is binding: serde names the accepted variants in it in its errors.

### C2 — Config structs (`crates/pokrov-config/src/model/sanitization.rs`)

```rust
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CustomRuleConfig {
    pub id: String,
    pub category: pokrov_core::types::DetectionCategory,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    pub action: RuleAction,
    #[serde(default = "default_rule_priority")]
    pub priority: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dictionary: Option<BTreeMap<String, String>>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}
```

- `CustomRuleConfig` gets a manual `fmt::Debug` that prints every field except `dictionary`, printed as its entry count (`RuntimeConfig` derives `Debug` and would otherwise print words and stand-ins).
- `DeterministicRecognizerConfig`: `action: RuleAction`; `replacement` is replaced by `#[serde(default, skip_serializing_if = "Option::is_none")] pub constant: Option<String>`; `#[serde(deny_unknown_fields)]`.
- `CategoryActionsConfig`: `secrets`, `pii`, `corporate_markers: CategoryAction`, `#[serde(default)] pub custom: Option<CategoryAction>`; `#[serde(deny_unknown_fields)]`.
- `SanitizationProfile`: the `reversible_substitutions` field is removed; `#[serde(deny_unknown_fields)]` is added; the manual `Debug` keeps printing the other fields and no longer names the map.
- `model/mod.rs` re-exports `CategoryAction` and `RuleAction`.

### C3 — Mapping to the engine (final form, delivered by Task 2)

- `to_policy_profile`: for each custom rule, `RuleAction::Dictionary` produces a core `DictionaryRule` (C4) with the rule's `id`, `category`, `priority`, `enabled` and `dictionary` map; every other action produces a core `CustomRule` with `action: rule.action.policy_action()` and `replacement_template: rule.action.replacement_template(rule.constant.as_deref())`.
- `CategoryActions`: each `CategoryAction::policy_action()`; `custom` still defaults to `corporate_markers`.
- `deterministic_rules`: generated rules use `recognizer.action.policy_action()` and `recognizer.action.replacement_template(recognizer.constant.as_deref())` for pattern rules and for denylist rules.

### C4 — Core dictionary rule (`crates/pokrov-core/src/types.rs`, Task 2)

```rust
/// One `action: dictionary` rule of a profile: several literal words that
/// share the rule identity carried by the engine's generated rules.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictionaryRule {
    pub rule_id: String,
    pub category: DetectionCategory,
    pub priority: u16,
    pub enabled: bool,
    pub words: BTreeMap<String, String>,
}
```

- Manual `fmt::Debug` prints `words` as its entry count.
- `PolicyProfile.reversible_substitutions` is replaced by `#[serde(default, skip_serializing_if = "Vec::is_empty")] pub dictionary_rules: Vec<DictionaryRule>`; the manual `Debug` of `PolicyProfile` prints its rule count.

### C5 — Engine compile (`crates/pokrov-core/src/rehydrate/substitution.rs`, Task 2)

```rust
pub struct CompiledSubstitution { /* private: index, rule_id, category, priority, key, value, matcher */ }
pub fn compile_substitutions(profile: &PolicyProfile) -> Result<Vec<CompiledSubstitution>, EvaluateError>;
pub(crate) fn compile_dictionary_rule(rule: &DictionaryRule, profile_id: &str, first_index: usize)
    -> Result<Vec<CompiledSubstitution>, EvaluateError>;
```

- Removed: `compile_entries` and `CompiledSubstitution::priority` (the `1 + word length` formula).
- `compile_substitutions` walks `profile.dictionary_rules` in order and skips rules with `enabled == false`; `index` increases across rules.
- `CompiledSubstitution::substitution_rule()` builds `rule_id: self.rule_id`, `category: self.category`, `action: PolicyAction::Replace`, `priority: self.priority`, template `[PKV_SUBST:<index>]`, the word's matcher.
- Errors name the entry without echoing it: `profile '<id>' dictionary rule '<rule_id>' entry [<n>] <key|value> must not be empty`, `… entry [<n>] value case-mapped form exceeds 64 bytes`, `… entry [<n>] pattern could not be compiled`.
- `SanitizationEngine::new` keeps one fail-closed check: no `TokenDeriver` while `category_actions.pii == Replace`, or any custom rule template equals `REVERSIBLE_TEMPLATE`, or `dictionary_rules` is non-empty → `EvaluateError::InvalidProfile("profile '<id>' uses action token or dictionary but sanitization.rehydration_key is unset or could not be resolved (env:/file: secret ref required)")`.
- Unchanged internals: `PolicyAction`, `REVERSIBLE_TEMPLATE`, `[ID_HASH]`, `[PKV_SUBST:<i>]`, `[REPLACED]` (no longer reachable from configuration), `transform/`, `rehydrate/mod.rs`, `holdback.rs`, `matching.rs`, `policy/mod.rs`.

### C6 — Validation (Task 1), messages verbatim

Paths: `…` = `sanitization.profiles.<id>`.

| Condition | Path | Message |
|---|---|---|
| `action` outside the vocabulary, or `replace` / `pkv` | — | serde load error `unknown variant` |
| Unknown field, including `replacement` or a profile-level `reversible_substitutions` | — | serde load error `unknown field` |
| `pattern` missing for an action other than `dictionary` | `….custom_rules[idx].pattern` | `is required unless action is dictionary` |
| `pattern` present on a `dictionary` rule | same | `must not be set when action is dictionary` |
| `constant` missing on `action: constant` | `….custom_rules[idx].constant` | `is required when action is constant` |
| `constant` present on any other action | same | `is allowed only when action is constant` |
| `constant` is empty | same | `must not be empty` |
| `constant` equals `[PKV_TOKEN]`, equals `[ID_HASH]`, or starts with `[PKV_` | same | `must not use reserved [PKV_ marker syntax` |
| `dictionary` missing on `action: dictionary` | `….custom_rules[idx].dictionary` | `is required when action is dictionary` |
| `dictionary` present on any other action | same | `is allowed only when action is dictionary` |
| `dictionary` is an empty map | same | `must contain at least one word` |
| Word or stand-in checks | `….custom_rules[idx].dictionary[n].key` / `.value` | every message of today's `validate/substitutions.rs`, unchanged |
| `action: dictionary` on a recognizer | `….deterministic_recognizers[idx].action` | `action dictionary is not supported for deterministic_recognizers` |
| `constant` missing or misplaced on a recognizer | `….deterministic_recognizers[idx].constant` | the two `constant` messages above |
| `token` on a category other than `pii` | `….categories.<cat>` | `token action is allowed only for the pii category` |
| A profile uses `token` (rule, recognizer or `categories.pii`) or has a `dictionary` rule, and `rehydration_key` is unset | `sanitization.rehydration_key` | `must be set when any profile uses action token or dictionary` |

Enabled or disabled does not matter for the key requirement, exactly as for a disabled `[PKV_TOKEN]` rule today. All other existing checks (id non-empty and unique, regex validity, empty-match rule, key format, resolution and length) and their messages stay.

### C7 — Precedence on overlap (unchanged code, pinned by Task 3)

| New hit ↓ / current span → | `allow` | `dictionary` | `mask` | `token`, `constant`, `hash` | `redact` | `block` |
|---|---|---|---|---|---|---|
| `allow` | priority | loses | loses | loses | loses | loses |
| `dictionary` | wins | priority | loses | priority | loses | loses |
| `mask` | wins | wins | priority | loses | loses | loses |
| `token`, `constant`, `hash` | wins | priority | wins | priority | loses | loses |
| `redact` | wins | wins | wins | wins | priority | loses |
| `block` | wins | wins | wins | wins | wins | priority |

"priority" means the higher `priority`, then the smaller rule id. Pairs of one dictionary rule that start at the same position: the longer word wins. `compare_winner` in `crates/pokrov-core/src/policy/mod.rs` already implements this table and is not modified.

## Review focus

| Requirement to prevent or pin | Owning evidence |
|---|---|
| Each action accepted with exactly its own fields; every other field rejected | Task 1 `accepts_each_action_with_exactly_its_fields`, `rejects_missing_pattern_unless_dictionary`, `rejects_pattern_on_dictionary_rule`, `rejects_constant_field_misuse`, `rejects_dictionary_field_misuse` |
| Every message and path of C6 | Task 1 `rule_action_tests.rs`, one assertion per message |
| Old spellings and unknown fields stop startup | Task 1 `rejects_unknown_fields_and_old_spellings_at_load`; Task 6 grep gates |
| Category actions | Task 1 `token_category_action_is_limited_to_pii`, `category_actions_map_to_engine_actions` |
| Recognizers | Task 1 `rejects_dictionary_action_for_recognizers`, `requires_constant_for_constant_recognizers` |
| Words and stand-ins never printed | Task 1 `debug_never_prints_dictionary_words_or_stand_ins`; Task 2 `debug_and_errors_name_entries_by_index_only` |
| Generated rules carry the operator's attributes | Task 2 `generated_rules_carry_operator_attributes`, `dictionary_rule_priority_decides_against_token_rules`, `disabled_dictionary_rule_compiles_to_nothing` |
| Every cell of the precedence table, both hit orders | Task 3 |
| Every fixture with an old spelling | Task 4 and Appendix B; Task 6 grep gates |
| Documentation and shipped YAML | Task 5; `runtime_config_contract` |
| Live config migrated exactly | Task 7 counts; Task 8 pre-check |
| Service runs the new binary with the new config | Task 8 post-restart checks |

### Task 1: Action vocabulary, config structs and validation

**Depends on:** None.

**Files:**
- Create: `crates/pokrov-config/src/model/rule_action.rs`
- Create: `crates/pokrov-config/src/validate/rule_action.rs`, `crates/pokrov-config/src/validate/rule_action_tests.rs`
- Rename and modify: `crates/pokrov-config/src/validate/substitutions.rs` → `validate/dictionary.rs`; `validate/substitutions_tests.rs` → `validate/dictionary_tests.rs`
- Modify: `crates/pokrov-config/src/model/sanitization.rs`, `crates/pokrov-config/src/model/mod.rs`, `crates/pokrov-config/src/validate.rs`, `crates/pokrov-config/src/validate_tests.rs`

**Interfaces:**
- Consumes: the core types as they exist today (`PolicyProfile.reversible_substitutions`, `pokrov_core::rehydrate::REVERSIBLE_TEMPLATE`).
- Produces: C1, C2, C6, and inside `pokrov-config`:
  - `validate/rule_action.rs`: `pub(super) fn validate_custom_rule(profile_id: &str, idx: usize, allow_empty_matches: bool, rule: &CustomRuleConfig, issues: &mut Vec<ValidationIssue>)`, `pub(super) fn validate_recognizer_action(base_path: &str, recognizer: &DeterministicRecognizerConfig, issues: &mut Vec<ValidationIssue>)`, `pub(crate) fn profile_uses_rehydration_key(profile: &SanitizationProfile) -> bool`, `pub(super) fn validate_constant(path: &str, value: Option<&str>, issues: &mut Vec<ValidationIssue>)`.
  - `validate/dictionary.rs`: `pub(super) fn validate_dictionary(base_path: &str, words: &BTreeMap<String, String>, issues: &mut Vec<ValidationIssue>)` with the existing per-entry and cross-entry checks; the reserved-syntax function, the two reserved constants and `profile_uses_reversible_substitutions` are deleted.

- [ ] Step 1: Create `validate/rule_action_tests.rs` with a local fixture helper that builds a `RuntimeConfig` from YAML (the `HEADER` and `write_key_file` pattern of `dictionary_tests.rs`) and injects a `custom_rules:` block. Write: `accepts_each_action_with_exactly_its_fields` (one minimal valid rule per action, key file present, no issues); `rejects_missing_pattern_unless_dictionary`; `rejects_pattern_on_dictionary_rule`; `rejects_constant_field_misuse` (missing on `constant`, present on each other action); `rejects_empty_constant`; `rejects_reserved_constant_syntax` (`[PKV_TOKEN]`, `[ID_HASH]`, `[PKV_SUBST:x]`); `rejects_dictionary_field_misuse`; `rejects_empty_dictionary`; `rejects_dictionary_action_for_recognizers`; `requires_constant_for_constant_recognizers`; `rejects_constant_on_other_recognizer_actions`; `token_category_action_is_limited_to_pii` (`token` accepted for `pii`, rejected for `secrets`, `corporate_markers`, `custom`); `requires_rehydration_key_for_token_or_dictionary` (rule `token`, recognizer `token`, `categories.pii: token`, rule `dictionary` — each yields the path `sanitization.rehydration_key` and the C6 message); `accepts_missing_key_without_token_or_dictionary`; `rejects_unknown_fields_and_old_spellings_at_load` (serde errors containing `unknown variant` for `action: replace`, `categories.pii: replace`, `categories.pii: pkv`; `unknown field` for a rule-level `replacement:`, a profile-level `reversible_substitutions:` and a stray rule key); `debug_never_prints_dictionary_words_or_stand_ins` (`format!("{:?}", rule)` and `format!("{:?}", config)` contain neither the word nor the stand-in). Every message assertion uses the text of C6.
- [ ] Step 2: Run `cargo test -p pokrov-config rule_action` -> expected FAIL (unresolved module).
- [ ] Step 3: Implement C1 in `model/rule_action.rs` with inline tests `actions_map_to_engine_templates` and `category_actions_map_to_engine_actions`.
- [ ] Step 4: Implement C2 in `model/sanitization.rs`. In the inline tests change `pii: pkv` to `pii: token` (the `PolicyAction::Replace` assertion stays), change the two recognizer literals `replacement: None` to `constant: None`, and delete `reversible_substitutions_default_to_empty_parse_and_copy_to_policy_profile` (its subject is replaced in Task 2).
- [ ] Step 5: Implement C6: move `validate_custom_rule` out of `validate.rs` into `validate/rule_action.rs` with the per-action logic; add `validate_constant` and `validate_recognizer_action`; replace the `replace`/`replacement` check inside `validate_deterministic_recognizers` with a call to the latter; switch `validate_categories` to `CategoryAction` and its message; replace `profile_uses_reversible_marker` by `rule_action::profile_uses_rehydration_key` and the key message; delete the call to `validate_reserved_rule_syntax` and the call to `validate_reversible_substitutions`.
- [ ] Step 6: Rename the dictionary validator and its tests; change the fixture to a custom rule `action: dictionary`, `BASE_PATH` to `sanitization.profiles.custom.custom_rules[0].dictionary`, the key-message assertions to C6; delete the reserved-syntax tests.
- [ ] Step 7: Interim mapping until Task 2 lands: in `to_policy_profile` a `dictionary` rule produces no `CustomRule`; the words of all dictionary rules are merged into the still-existing `PolicyProfile.reversible_substitutions` (one `flat_map` statement, with a comment saying Task 2 replaces it). Every other action maps through C1.
- [ ] Step 8: Update `validate_tests.rs`: `valid_config()` (`CategoryAction` literals; rule `pattern: Some(..)`, `constant: None`, `dictionary: None`), rename `rejects_replace_custom_rule_without_replacement_template` to `rejects_constant_rule_without_constant_field` with the message `is required when action is constant`, change the five key tests at lines ~253, 308, 328, 342, 370 to `action = RuleAction::Token`, recognizer literals to `RuleAction::Block` + `constant: None`; delete assertions that only pinned the `replace` wording.
- [ ] Step 9: Run `cargo test -p pokrov-config` -> PASS; `cargo clippy -p pokrov-config --all-targets --all-features` -> no new warning; `cargo test -p pokrov-core --lib` -> PASS (core is untouched).

**Acceptance:** A configuration written in the action model validates with exactly the messages of C6; every old spelling fails at load; unknown fields in the four sanitization structs fail at load. The core is unchanged and its tests pass.

### Task 2: Core dictionary rules with operator attributes

**Depends on:** Task 1.

**Files:**
- Modify: `crates/pokrov-core/src/types.rs`, `crates/pokrov-core/src/rehydrate/substitution.rs`, `crates/pokrov-core/src/rehydrate/substitution/tests.rs`, `crates/pokrov-core/src/lib.rs`, `crates/pokrov-core/src/lib/substitution_tests.rs`
- Modify: `crates/pokrov-config/src/model/sanitization.rs` (`to_policy_profile`, `deterministic_rules`, inline tests)
- Modify: every `PolicyProfile { … }` literal of Appendix A

**Interfaces:**
- Consumes: C1, C2.
- Produces: C3, C4, C5.

- [ ] Step 1: In `rehydrate/substitution/tests.rs` add `rule_carries_operator_attributes` (a rule with id `custom.words`, category `Custom`, priority 900 compiles to a `CompiledCustomRule` with exactly these values and template `[PKV_SUBST:0]`), `generated_rule_ids_are_the_operators` (the `custom.substitution.` id no longer appears), and `debug_and_errors_name_entries_by_index_only` (each `compile_dictionary_rule` error names the rule id and entry index, never the word or stand-in; `Debug` prints `***`).
- [ ] Step 2: In `lib/substitution_tests.rs` add `generated_rules_carry_operator_attributes` (hits of a dictionary rule report `winning_rule_id == "custom.words"` and the configured category), `dictionary_rule_priority_decides_against_token_rules` (dictionary priority 900 beats a `token` rule at priority 100 and vice versa), `disabled_dictionary_rule_compiles_to_nothing` (no substitution, `spans_total() == 0`, and no key required), and change the expected text of `engine_fails_closed_without_rehydration_key` to C5.
- [ ] Step 3: Run `cargo test -p pokrov-core --lib rehydrate::substitution::tests` and `cargo test -p pokrov-core --lib substitution_tests` -> expected FAIL (unresolved names).
- [ ] Step 4: Implement C4 in `types.rs` and C5 in `rehydrate/substitution.rs`; update the two `fail-closed` checks in `lib.rs` into the single check of C5.
- [ ] Step 5: Implement C3 in `model/sanitization.rs`, removing the interim statement of Task 1 Step 7; add the inline test `dictionary_rule_reaches_the_policy_profile_with_operator_attributes` (parsed rule → `PolicyProfile.dictionary_rules` with one `DictionaryRule`, and no `CustomRule` for it).
- [ ] Step 6: Update every literal of Appendix A: `reversible_substitutions: BTreeMap::new()` → `dictionary_rules: Vec::new()`; the two non-empty sites build a `DictionaryRule`.
- [ ] Step 7: Run `cargo test -p pokrov-core --lib`, `cargo test -p pokrov-config`, `cargo test -p pokrov-proxy-llm`, `cargo test -p pokrov-proxy-mcp` -> PASS; `cargo test -p pokrov --test integration --no-run` and `cargo test -p pokrov --test performance --no-run` -> compile; `cargo clippy -p pokrov-core -p pokrov-config --all-targets --all-features` -> no new warning.

**Acceptance:** A dictionary rule reaches the engine with its own id, category, priority and enabled flag; generated rules report them in hits and audit; the word-length priority formula and the `custom.substitution.<i>` namespace are gone; all crates compile and their unit tests pass.

### Task 3: Pin the precedence table

**Depends on:** Task 2 (the workspace must compile to run it). Files are disjoint from Tasks 4 and 5.

**Files:**
- Create: `crates/pokrov-core/src/policy/action_precedence_tests.rs`
- Modify: `crates/pokrov-core/src/policy/mod.rs` (one declaration: `#[cfg(test)] #[path = "action_precedence_tests.rs"] mod action_precedence_tests;`)

**Interfaces:**
- Consumes: `resolve_overlaps`, `DetectionHit`, `PolicyAction`, `CompiledSubstitution::template`.
- Produces: None.

- [ ] Step 1: Represent each action by the hit it produces today: `token` = `Replace` + `Some(REVERSIBLE_TEMPLATE)`, `constant` = `Replace` + `Some("CONST")`, `hash` = `Replace` + `Some("[ID_HASH]")`, `dictionary` = `Replace` + `Some(CompiledSubstitution::template(0))`, plus `Allow`, `Mask`, `Redact`, `Block` without template.
- [ ] Step 2: Write `every_pair_of_the_precedence_table_both_orders`: for every ordered pair of distinct actions, two overlapping hits at equal priority are resolved in both input orders and the winner matches the C7 table. Add `mask_beats_dictionary_regardless_of_priority` (dictionary 900, mask 1), `token_beats_mask_regardless_of_priority` (mask 900, token 1), `same_rank_actions_fall_back_to_priority_then_rule_id` (`token` vs `constant` vs `hash` vs `dictionary`), and `longer_word_of_one_dictionary_rule_wins_at_the_same_start`.
- [ ] Step 3: Run `cargo test -p pokrov-core --lib policy::action_precedence_tests` -> PASS without changing `compare_winner`; a failure is a defect to report, not a test to adjust.
- [ ] Step 4: Run `cargo test -p pokrov-core --lib policy::` -> PASS.

**Acceptance:** Every cell of the precedence table is pinned by a test in both hit orders.

### Task 4: Migrate the root test fixtures

**Depends on:** Tasks 1 and 2 (schema, and a compiling workspace to run them). Files are disjoint from Tasks 3 and 5.

**Files:**
- Modify: the files of Appendix B, except `tests/common/sanitization_foundation_test_support.rs` and `tests/performance/reversible_substitution_overhead.rs`, which Task 2 owns.

**Interfaces:**
- Consumes: C1, C2.
- Produces: None.

- [ ] Step 1: Apply every edit of Appendix B. `action: replace` + `replacement: "[PKV_TOKEN]"` becomes `action: token` without a data field; `action: replace` + a literal becomes `action: constant` + `constant: <same text>`; the two `reversible_substitutions:` blocks become the dictionary rule shown in Appendix B; `sanitization_deterministic_test_support.rs` uses `RuleAction::Block` and `constant: None`.
- [ ] Step 2: Run `cargo test -p pokrov --test integration` -> every test passes except the six known base failures named in Task 6.
- [ ] Step 3: Run `cargo test -p pokrov --test contract` -> PASS.

**Acceptance:** No fixture under `tests/` uses an old spelling and the integration and contract targets behave as before.

### Task 5: Documentation and shipped YAML

**Depends on:** Tasks 1 and 2. Files are disjoint from Tasks 3 and 4.

**Files:**
- Modify: `docs/configuration.md`
- Modify: `config/pokrov.example.yaml`, `config/pokrov.test.yaml`

**Interfaces:**
- Consumes: C1, C2, C6, C7.
- Produces: None.

- [ ] Step 1: `docs/configuration.md`, `## sanitization`: in the example change `pii: replace` to `pii: token`; in the field table rewrite the `rehydration_key` row (required when a profile uses `action: token` or `action: dictionary`) and the `categories.pii` row (`allow | mask | token | redact | block`; `token` only for `pii`), delete the `reversible_substitutions` row, and add a "Breaking change" list: each old spelling and its new form.
- [ ] Step 2: `### custom_rules`: drop `replacement: null` from the example; field table with `pattern` (required unless `action: dictionary`), `action` (eight values), `constant`, `dictionary`; add the action table of the design (action → `pattern` → `constant` → `dictionary` → text upstream → restored), the overlap table of C7, and the validation list of C6.
- [ ] Step 3: Rewrite `### Reversible tokenization ([PKV_TOKEN])` as `### Reversible tokens (action: token)` with the example on `action: token`; keep every operational note; state that dry-run still renders the internal placeholders `[PKV_TOKEN]` and `[PKV_SUBST]`.
- [ ] Step 4: Rewrite `### Reversible substitutions (reversible_substitutions)` as `### Dictionaries (action: dictionary)` with the rule example, the matching and case-carry bullets, the word and stand-in checks with their new paths, the limitations, and the rule-level `priority` semantics; delete the reserved-syntax bullet. Add short `### Constants (action: constant)` and `### Hashes (action: hash)` sections (text upstream, never restored, reserved `[PKV_` syntax rejected; `[ID_HASH:<16 hex>]`, stable, never restored).
- [ ] Step 5: `### deterministic_recognizers`: replace the `replacement` row by `constant` ("data of `action: constant`; `dictionary` is not supported") and list the seven accepted actions. `## Policy Actions`: replace the `replace` row by the four actions and note that audit, explain and the evaluate API report all four as `final_action: replace`.
- [ ] Step 6: Shipped YAML: update the `rehydration_key` comments (lines 60–61 of both files), the commented examples in `pokrov.example.yaml` (129–130 and 140–141 → `action: token`; the block near 146 → a commented dictionary rule) and the commented block in `pokrov.test.yaml` (near 135). Keep everything commented.
- [ ] Step 7: Run `cargo test -p pokrov --test contract runtime_config_contract` -> PASS; `grep -n 'action: replace\|\[PKV_TOKEN\]\|reversible_substitutions\|replacement' docs/configuration.md config/pokrov.example.yaml config/pokrov.test.yaml` -> only lines that document the breaking change or the internal dry-run placeholders remain.

**Acceptance:** An operator can write every replacement from the documentation alone; both shipped files load; no old spelling is presented as valid.

### Task 6: Integrated verification gate

**Depends on:** Tasks 2, 3, 4 and 5. Nothing below may start before this task passes.

**Files:** None.

- [ ] Step 1: `cargo test -p pokrov-config`, `cargo test -p pokrov-core --lib`, `cargo test -p pokrov-proxy-llm`, `cargo test -p pokrov-proxy-mcp` -> PASS.
- [ ] Step 2: `cargo test -p pokrov --test contract` -> PASS. `cargo test -p pokrov --test integration` -> the only failures are the six that already fail independent of this work: `responses_instruction_policy::{responses_without_instructions_preserve_legacy_hit_budget, responses_instructions_hit_budget_blocks_before_dispatch, explicit_developer_requires_complete_input_policy}` and `responses_instruction_block_accounting::{responses_instruction_truncation_reason_wins_over_retained_block, prompt_guard_empty_plan_blocks_keep_zero_accounting, prompt_guard_blocks_skip_composition_and_dispatch}`. Any other failure is a regression.
- [ ] Step 3: `cargo test --release -p pokrov --test performance reversible_substitution_overhead -- --nocapture` -> PASS; record the four measurements.
- [ ] Step 4: `cargo clippy -p pokrov-core -p pokrov-config -p pokrov-proxy-llm -p pokrov-proxy-mcp --all-targets --all-features` and `cargo clippy --release -p pokrov --tests` -> no warning in a file of this change.
- [ ] Step 5: Grep gates, each expected to print nothing outside historical records: `grep -rn 'action: replace' tests config crates`; `grep -rn '\[PKV_TOKEN\]' tests config`; `grep -rn 'reversible_substitutions' crates tests config docs/configuration.md`; `grep -rn 'replacement' config/pokrov.example.yaml config/pokrov.test.yaml`.

**Acceptance:** The repository is consistent and green apart from the six known base failures.

### Task 7: Migrate the live configuration

**Depends on:** Task 6. `env/pokrov.local.yaml` becomes editable in this task only.

**Files:**
- Modify: `env/pokrov.local.yaml` (edits in Appendix C)
- Create: `env/pokrov.local.yaml.bak-2026-12-14` (backup copy next to it)

**Interfaces:**
- Consumes: C1.
- Produces: None.

- [ ] Step 1: Confirm the backup will stay out of git: `git check-ignore -q env/pokrov.local.yaml.bak-2026-12-14` -> exit 0 (`/env/*` is ignored).
- [ ] Step 2: `cp -p env/pokrov.local.yaml env/pokrov.local.yaml.bak-2026-12-14`. Never `cat`, `diff` or quote either file in a report.
- [ ] Step 3: Record the before counts without printing content: `grep -c 'action: replace'` → 6, `grep -c 'replacement: '` → 6, `wc -l` → 368. A different number means the file changed since planning: stop and report.
- [ ] Step 4: Apply the edits of Appendix C bottom-up. Before each edit verify the named lines with `sed -n 'Np' … | grep -q '<pattern>'`, which prints nothing; on a mismatch stop and restore the backup.
- [ ] Step 5: After counts: `action: replace` → 0, `replacement: ` → 0, `[PKV_TOKEN]` → 0, `reversible_substitutions` → 0, `action: token` → 5, `action: constant` → 1, lines → 362.
- [ ] Step 6: Start Task 8 immediately: the running old binary keeps its loaded configuration, but a launchd restart before Task 8 would load the migrated file with the old binary and fail.

**Acceptance:** The live configuration uses only the action model and differs from its backup by exactly the edits of Appendix C.

### Task 8: Build, install, restart and verify the service

**Depends on:** Task 7.

**Files:** None in the repository. Outside it: the installed binary and the plist.

**How the service runs (verified in the repository and in the installed agent):**
- launchd agent `ai.pokrov.runtime`; plist `$HOME/Library/LaunchAgents/ai.pokrov.runtime.plist`; `ProgramArguments` = `$HOME/Library/Application Support/Pokrov/pokrov-runtime --config <repo>/env/pokrov.local.yaml`; working directory is the repository root; no `--env-file` wrapper; logs `$HOME/Library/Logs/Pokrov/pokrov-runtime.out.log` and `.err.log`; `KeepAlive` restarts it after a failure.
- The binary is produced by `cargo build --release -p pokrov-runtime --features ner` (the default of `scripts/pokrov-service.sh install`, overridable through `POKROV_SERVICE_FEATURES`) into `target/release/pokrov-runtime`, and installed by `scripts/pokrov-service.sh install --binary <absolute path> env/pokrov.local.yaml`: it unloads the agent, stops a foreground runtime, copies the binary with mode 755, rewrites the identical plist and bootstraps the agent, which starts at once. `scripts/pokrov-service.sh restart` is `launchctl kickstart -k` and does not replace the binary. `scripts/run-pokrov-local.sh` is the foreground debug runner and is not the service.

- [ ] Step 1: From the repository root run `cargo build --release -p pokrov-runtime --features ner` -> `target/release/pokrov-runtime` exists.
- [ ] Step 2: Pre-check the migrated configuration with the new binary without touching the service. `PORT=$(grep -m1 '^  port:' env/pokrov.local.yaml | awk '{print $2}')`; `sed "s/^  port: $PORT$/  port: $((PORT + 1))/" env/pokrov.local.yaml > env/pokrov.local.precheck.yaml` (`env/` is git-ignored); start `./target/release/pokrov-runtime --config env/pokrov.local.precheck.yaml > tmp/precheck.log 2>&1 &` with `echo $! > tmp/precheck.pid`; poll `curl -fsS http://127.0.0.1:$((PORT + 1))/ready` for up to 30 s -> success; `kill "$(cat tmp/precheck.pid)"`; `grep -Ei 'unknown (variant|field)|validation|ConfigError' tmp/precheck.log` -> nothing; delete `env/pokrov.local.precheck.yaml`, `tmp/precheck.log` and `tmp/precheck.pid`. A failure here means the migration or the binary is wrong: restore the backup from Task 7 Step 2 and stop.
- [ ] Step 3: Back up what the rollout replaces: `cp -p "$HOME/Library/Application Support/Pokrov/pokrov-runtime" "$HOME/Library/Application Support/Pokrov/pokrov-runtime.bak-2026-12-14"` and `cp -p "$HOME/Library/LaunchAgents/ai.pokrov.runtime.plist" "$HOME/Library/LaunchAgents/ai.pokrov.runtime.plist.bak-2026-12-14"`.
- [ ] Step 4: `scripts/pokrov-service.sh install --binary "$PWD/target/release/pokrov-runtime" env/pokrov.local.yaml` -> prints `installed binary:`, `wrote LaunchAgent:` and `LaunchAgent loaded:`.
- [ ] Step 5: Post-restart checks. `scripts/pokrov-service.sh status` -> `status: loaded` and a pid; `launchctl print "gui/$(id -u)/ai.pokrov.runtime" | grep -E '^\s*(state|pid) = '` -> `state = running`; wait up to 30 s for `curl -fsS http://127.0.0.1:$PORT/ready` -> success, then `curl -fsS http://127.0.0.1:$PORT/health` -> success; `scripts/pokrov-service.sh logs -n 200` -> the last `lifecycle_transition` line carries `"state":"ready"` and no line contains `unknown variant`, `unknown field`, `validation` or `ConfigError`.
- [ ] Step 6: Live check, only if `[[ -n "${POKROV_API_KEY:-}" ]]`. Pick, without echoing it, a text that matches one `token` rule of the migrated configuration (`TOKEN_TEXT`), and a word of a `dictionary` rule if the configuration has one (`DICT_WORD`; the migrated file has none, so this part is skipped unless the user added one). `curl -fsS -X POST "http://127.0.0.1:$PORT/v1/sanitize/evaluate" -H "authorization: Bearer $POKROV_API_KEY" -H 'content-type: application/json' -d "{\"profile_id\":\"custom\",\"mode\":\"dry_run\",\"payload\":{\"text\":\"$TOKEN_TEXT $DICT_WORD\"}}"` -> the response `sanitized_payload.text` contains `[PKV_TOKEN]` (and `[PKV_SUBST]` when a word was sent) and neither input text. If the variable is not set, state in the report that the live check needs the user and quote this command with a placeholder for the key.
- [ ] Step 7: Rollback, if any check fails: `scripts/pokrov-service.sh stop`; `cp -p env/pokrov.local.yaml.bak-2026-12-14 env/pokrov.local.yaml`; `scripts/pokrov-service.sh install --binary "$HOME/Library/Application Support/Pokrov/pokrov-runtime.bak-2026-12-14" env/pokrov.local.yaml`; when the plist must be byte-identical to the original, first `cp -p` its backup over it and use `scripts/pokrov-service.sh start` instead of the install. Configuration and binary always roll back together: each binary rejects the other's spelling.
- [ ] Step 8: Repeat the commands of Task 6 Steps 1, 2 and 4 on the final tree -> same result.

**Acceptance:** The agent runs the new binary on the migrated configuration, readiness answers, the log shows a clean start, and the live dry-run shows the placeholders when a key is available.

## Dependency / Execution Order

Task 1 -> Task 2. After Task 2: Task 3, Task 4 and Task 5 have disjoint files. Task 6 needs Tasks 2–5. Task 7 needs Task 6. Task 8 needs Task 7 and follows it without delay.

## Appendix A — `PolicyProfile { … }` literals (Task 2)

Line numbers are indicative; search for `reversible_substitutions`.

- `crates/pokrov-core/src`: `detection/mod.rs:48`, `detection/runtime_rules_tests.rs:37`, `ner_filter_tests.rs:40`, `startup_approval_tests.rs:40` and `:244`, `lib/output_budget_tests.rs:34`, `lib/tests.rs:48, 66, 84, 179, 304, 418, 468` → `dictionary_rules: Vec::new()`; `lib/substitution_tests.rs:40` → one `DictionaryRule`.
- `crates/pokrov-proxy-llm/src`: `handler/input_policy_tests.rs:68`, `handler/streaming/prompt_guard_trace_tests.rs:169`, `handler/streaming/trace_tests.rs:285`, `handler/streaming/sanitized/tests.rs:60`, `stream/tests.rs:34`, `stream/chat/tests.rs:39, 318, 371`, `stream/chat/live_policy/hardening_tests.rs:37`, `stream/chat/live_policy/tests.rs:41`.
- `crates/pokrov-proxy-mcp/src/handler.rs:640` and `:781`.
- `tests/common/sanitization_foundation_test_support.rs:51`; `tests/performance/reversible_substitution_overhead.rs:125` → `substitution_map()` becomes `dictionary_rule()` and `profile(..)` takes `Vec<DictionaryRule>`.

The shared shape:

```rust
dictionary_rules: vec![DictionaryRule {
    rule_id: "custom.words".to_string(),
    category: DetectionCategory::Custom,
    priority: 100,
    enabled: true,
    words: BTreeMap::from([("secret".to_string(), "с3кр3т".to_string())]),
}],
```

## Appendix B — Fixture edits (Task 4)

| File and lines (indicative) | Edit |
|---|---|
| `tests/common/prompt_guard_restoration_test_support.rs:77-78` | `action: token`, delete the `replacement` line |
| `tests/common/sse_tool_argument_test_support.rs:90-91` | same |
| `tests/common/sanitization_deterministic_test_support.rs:8-27` | `action: RuleAction::Block`, `constant: None` |
| `tests/integration/llm_proxy_provider_headers_path.rs:52-53`, `llm_proxy_wildcard_model_veto_path.rs:52-53`, `prompt_guard_composition.rs:358-359` and `365-366`, `reversible_tokenization_path.rs:74-75, 581-582, 679-680, 811-812, 997-998` | `action: token`, delete the `replacement` line |
| `tests/performance/llm_sse_tool_argument_overhead.rs:68-69` | same |
| `tests/integration/llm_sse_tool_argument_policy_support.rs:63-64, 86-87, 109-110` | same |
| `tests/integration/llm_sse_tool_argument_policy_support.rs:70-71` (`POLICY-RAN`) and `93-94` (`[POLICY]`) | `action: constant` + `constant: "<same text>"` |
| `tests/integration/prompt_guard_routing.rs:416-417` and `489-490` | `action: constant` + `constant: "{replacement}"` |
| `tests/integration/llm_proxy_incremental_policy/support.rs:226-227, 233-234, 240-241` | `action: token`, delete the `replacement` line |
| `tests/integration/llm_proxy_incremental_policy/support.rs:259-260` (`REPLACED`) | `action: constant` + `constant: "REPLACED"` |
| `tests/integration/sanitization_transform_flow.rs:147-148` (`[CODE]`) | `action: constant` + `constant: "[CODE]"` |
| `tests/integration/reversible_substitution_path.rs:67` and `142` | replace the two-line `reversible_substitutions:` block by the rule below |

```yaml
      custom_rules:
        - id: custom.words
          category: custom
          action: dictionary
          dictionary:
            secret: "с3кр3т"
```

`tests/integration/llm_proxy_incremental_policy/support.rs:459-483` builds core `CustomRule` values with `[PKV_TOKEN]` and is unchanged: the template is an engine-internal contract.

## Appendix C — Live configuration edits (Task 7)

Line numbers refer to the file as it is before Task 7 (368 lines). Apply bottom-up so earlier numbers stay valid. Every verification prints nothing.

| Order | Rule | Verify | Edit |
|---|---|---|---|
| 1 | `custom.fedorov_login` | line 192 holds the id; 195 `action: replace`; 196 `replacement: "[PKV_TOKEN]"` | `sed -i '' -e '195s/action: replace/action: token/' -e '196d'` |
| 2 | `custom.email` | 183 id; 186; 187 | `sed -i '' -e '186s/action: replace/action: token/' -e '187d'` |
| 3 | `custom.ipv4` | 176 id; 179; 180 | `sed -i '' -e '179s/action: replace/action: token/' -e '180d'` |
| 4 | rule whose id ends with `_tech_email` (line 167) | 170 `action: replace`; 171 starts with `replacement: ` | `sed -i '' -e '170s/action: replace/action: constant/' -e '171s/^\(          \)replacement: /\1constant: /'` — the value on line 171 is not touched |
| 5 | `custom.sbt_domain` | 156 id; 159; 160 | `sed -i '' -e '159s/action: replace/action: token/' -e '160d'` |
| 6 | rule whose id ends with `_marker` (line 147) | 150 `action: replace`; 151 `replacement: "[PKV_TOKEN]"` | `sed -i '' -e '150s/action: replace/action: token/' -e '151d'` |
| 7 | comment above it | line 145 contains `[PKV_TOKEN]` | replace lines 145–146 by one line: `        # token: the match travels upstream as a reversible __PKV_ token.` |

Verify an id line with a suffix pattern that does not echo it, for example `sed -n '147p' env/pokrov.local.yaml | grep -q -- '- id: custom\..*_marker$'`. Unchanged: the `categories` block (lines 125–128), `custom.project_andromeda`, `custom.zai_personal_key`, and `rehydration_key` (line 63), which the five `token` rules still require.
