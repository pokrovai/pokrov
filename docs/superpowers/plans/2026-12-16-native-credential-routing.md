# Native Credential Routing Implementation Plan

**Goal:** Let one native Codex model be served by both a static-upstream and an OAuth-passthrough provider, selected by the shape of the client's credentials, and add wildcard-prefix model aliases — both generic, with no deployment-specific names in code.
**Architecture:** Routing keeps its winner rule (exact, else longest wildcard). The winning native entry carries up to two records — one static, one passthrough — and the presence of a `Chatgpt-Account-Id` header selects the passthrough record. Prefix aliases reuse `aliases` with a trailing `*` on wildcard routes and substitute the route's model prefix upstream.
**Tech stack:** Rust workspace (`pokrov-config`, `pokrov-proxy-llm`, `pokrov-api`), existing test harnesses only.
**Spec:** `docs/superpowers/specs/2026-12-16-native-credential-routing-addendum.md` (contract, decision tables, risks, non-goals — binding). Prerequisite: `docs/superpowers/plans/2026-12-16-codex-static-upstream-auth.md` fully landed with the strict contract.

## Global Constraints
- Follow AGENTS.md: minimal surface, no new dependencies, no contract change outside the delta in the spec, metadata-only audit, files ≤ 550 lines under normal rustfmt layout, English comments above code, do not run `cargo fmt`.
- Generic only: no provider id, vendor or deployment name may appear in code, tests' logic, error messages or docs prose as a special case.
- Legacy `/v1/*`, BYOK, `resolve`, `upstream_auth_mode_for_model` and single-provider native models must behave exactly as today.
- Fail closed: no fallback between modes, providers or slots; every rejection happens before upstream dispatch.
- Do not touch `Cargo.toml`/`Cargo.lock`. Do not commit. Do not spawn other agents.
- Docs are updated in place in `docs/configuration.md` (no documentation split), plus `config/README.md`, `config/pokrov.example.yaml` and `specs/003-llm-proxy/contracts/llm-routing.schema.yaml`.
- A test filter that matches zero tests is not a pass. Run workspace gates only after the integrated change is complete.

## Review Focus
| Priority | Risk | Covered by |
|---|---|---|
| P0 | A half credential shape (account without valid OAuth, or gateway Bearer with account) dispatches upstream | `codex_native_dual_rejects_half_shapes_before_dispatch`, `codex_native_dual_gateway_bearer_with_account_is_rejected` |
| P0 | The request falls through to the other mode, provider or slot after a rejection or an unusable slot | `codex_routing_dual_mode_never_falls_through`, `codex_routing_dual_mode_unusable_slot_does_not_fallback`, `codex_native_dual_unusable_slot_does_not_fallback` |
| P1 | The scrubber learns the unselected slot's secrets or ignored client headers | `codex_native_dual_single_terminal_audit_and_no_secret_leak` |
| P1 | Same-mode duplicate claims or a legacy+native key collision load silently | `codex_config_rejects_same_mode_duplicates_and_legacy_native_collisions`, `codex_routing_dual_mode_same_mode_duplicate_is_alias_conflict` |
| P1 | A prefix alias changes behaviour of configs without `*` aliases | `resolves_prefix_alias_to_model_prefix`, `llm_proxy_prefix_alias_forwards_substituted_model`, existing routing tests unchanged |

### Task 1: Slot-aware configuration validation

**Depends on:** static-auth plan complete
**Files:**
- Modify: `crates/pokrov-config/src/validate/llm.rs`, `crates/pokrov-config/src/validate/codex_tests.rs`

**Interfaces:**
- Consumes: `LlmRouteConfig`, `LlmProviderConfig.codex_passthrough`, `LlmProviderConfig.upstream_auth_mode`, `UpstreamAuthMode`
- Produces: validation rule — per client-facing key or wildcard pattern, at most one enabled native static claim and one enabled native passthrough claim; a key claimed by both a legacy and a native provider is rejected; same-mode duplicates are rejected

- [ ] Step 1: Add `codex_config_accepts_dual_mode_claims_per_key` and `codex_config_rejects_same_mode_duplicates_and_legacy_native_collisions` to `validate/codex_tests.rs`.
- [ ] Step 2: Run `cargo test -p pokrov-config codex_config_` -> expected FAIL (dual claims are rejected today).
- [ ] Step 3: Implement the slot-aware claim rule in `validate/llm.rs`; effective mode is `upstream_auth_mode.unwrap_or(global)`.
- [ ] Step 4: Run `cargo test -p pokrov-config` -> expected PASS.

**Acceptance:** A config with one static and one passthrough native provider claiming the same model (or the same wildcard) loads; same-mode duplicates and legacy/native collisions fail with the existing validation error kind.

### Task 2: Slot-aware route table

**Depends on:** Task 1
**Files:**
- Modify: `crates/pokrov-proxy-llm/src/routing.rs`, `crates/pokrov-proxy-llm/src/routing/build.rs`
- Create if the 550-line ceiling is hit: `crates/pokrov-proxy-llm/src/routing/native.rs`
- Test: `crates/pokrov-proxy-llm/src/routing/codex_static_tests.rs`

**Interfaces:**
- Consumes: Task 1 rule
- Produces: `pub fn resolve_codex(&self, request_id: &str, model: &str, shape: UpstreamAuthMode) -> Result<RouteResolution, LLMProxyError>`; `pub(crate) fn codex_auth_mode_for_model(&self, model: &str, global: UpstreamAuthMode, shape: UpstreamAuthMode) -> Option<UpstreamAuthMode>`; `from_config` signature unchanged; internal entries hold `legacy: Option<R>` and `native: [Option<R>; 2]`; `match_native(model, shape)`; a second native record with an equal configured mode is an `alias_conflict` in `insert_route_key`

- [ ] Step 1: Add `codex_routing_dual_mode_shape_selects_slot`, `codex_routing_dual_mode_single_claimant_keeps_its_contract`, `codex_routing_dual_mode_never_falls_through`, `codex_routing_dual_mode_same_mode_duplicate_is_alias_conflict`, `codex_routing_dual_mode_unusable_slot_does_not_fallback`.
- [ ] Step 2: Run `cargo test -p pokrov-proxy-llm --lib codex_routing_dual_mode` -> expected FAIL to compile (shape parameter absent).
- [ ] Step 3: Implement the entries, `match_native`, both signatures and the conflict rule; keep `resolve`, `match_route` and legacy dispatch untouched.
- [ ] Step 4: Run `cargo test -p pokrov-proxy-llm --lib routing` -> expected PASS (new and existing routing tests).

**Acceptance:** Shape selects the record of the winning entry; a single-claimant model resolves as before; a family mismatch or unusable slot returns the existing errors without falling through.

### Task 3: Proxy request-auth contract

**Depends on:** Task 2
**Files:**
- Modify: `crates/pokrov-proxy-llm/src/types.rs`, `crates/pokrov-proxy-llm/src/handler/codex.rs`, `crates/pokrov-proxy-llm/src/handler/codex/input.rs`, `crates/pokrov-proxy-llm/src/handler/codex/test_support.rs`
- Test: `crates/pokrov-proxy-llm/src/handler/codex/input_tests.rs`, `crates/pokrov-proxy-llm/src/handler/codex/input_cancellation_tests.rs`

**Interfaces:**
- Consumes: Task 2 signatures
- Produces: `pub enum CodexRequestAuth { Static, Passthrough(CodexCredentials) }` (neither `Debug` nor `Serialize`); `pub async fn handle_codex(&self, request_id: String, endpoint: CodexEndpoint, payload: Value, gateway_profile: &str, global_mode: UpstreamAuthMode, request_auth: Option<CodexRequestAuth>, audit: CodexAudit) -> Result<LLMProxyResponse, LLMProxyError>`; proxy-level `codex_auth_mode_for_model(model, global, shape)`; `None` resolves with shape `Static`, and a resolved route with `None` or a mode differing from the request auth fails with `400 invalid_request`

- [ ] Step 1: Add `codex_input_fails_closed_without_request_auth`; migrate callers in the test files.
- [ ] Step 2: Run `cargo test -p pokrov-proxy-llm --lib codex_input_` -> expected FAIL to compile.
- [ ] Step 3: Thread `shape` through `prepare_codex`, `evaluate_codex_input`, `prepare_codex_inner`; build credentials per the spec (`Some(Static)` → configured key, `Some(Passthrough(c))` → `c`). Keep the blank-configured-key invariant in exactly one place: the static credential-selection site in `handler/codex.rs` no longer repeats the `prepare_codex_inner` check (code-review follow-up).
- [ ] Step 4: Run `cargo test -p pokrov-proxy-llm --lib codex_` -> expected PASS.

**Acceptance:** The proxy never dispatches without a request auth that matches the resolved mode; static uses only the selected provider's configured secrets.

### Task 4: HTTP credential shape and integration coverage

**Depends on:** Task 3
**Files:**
- Modify: `crates/pokrov-api/src/handlers/codex.rs`, `crates/pokrov-api/src/handlers/codex/tests.rs`, `tests/integration.rs`, `tests/security/codex_native_static_auth.rs`
- Test: `tests/integration/codex_native_dual_auth.rs` (new)

**Interfaces:**
- Consumes: Task 3 `handle_codex`, `CodexRequestAuth`
- Produces: `fn codex_credential_shape(headers: &HeaderMap) -> UpstreamAuthMode` (`Passthrough` iff any `Chatgpt-Account-Id` value is present, via `contains_key`); ordering in `handle_codex` per spec section A2

- [ ] Step 1: Add `codex_credential_shape_follows_account_header_presence` to `handlers/codex/tests.rs` and the six integration tests named in the spec (A8 task 4) plus `codex_native_dual_single_terminal_audit_and_no_secret_leak`.
- [ ] Step 2: Run `cargo test -p pokrov --test integration codex_native_dual` -> expected FAIL (file missing).
- [ ] Step 3: Implement `codex_credential_shape` and the `handle_codex` flow; wire each mode to its existing validator and `CodexRequestAuth` variant. In the gateway Bearer mechanism, reject with `401 gateway_unauthorized` when any `X-Pokrov-Api-Key` header value is present, blank included, so the two gateway mechanisms are never mixed (security-review follow-up); cover it with `codex_static_gateway_bearer_with_api_key_header_is_rejected` in `handlers/codex/tests.rs`.
- [ ] Step 4: Run `cargo test -p pokrov-api codex_`, `cargo test -p pokrov --test integration codex_native`, `cargo test -p pokrov --test security codex_native` -> expected PASS.

**Acceptance:** Every row of the decision table in spec section A2 holds in an integration test; no upstream dispatch occurs on any rejection.

### Task 5: Contract and documentation for dual mode

**Depends on:** Task 4
**Files:**
- Modify: `docs/configuration.md`, `config/README.md`, `config/pokrov.example.yaml`, `specs/003-llm-proxy/contracts/llm-routing.schema.yaml`
- Test: `tests/contract/codex_static_config_contract.rs`

- [ ] Step 1: Add `codex_config_contract_dual_mode_worked_example_loads` with a dual-claim worked example using placeholder hosts and `env:`/`file:` secret references.
- [ ] Step 2: Run `cargo test -p pokrov --test contract codex_config_contract` -> expected FAIL.
- [ ] Step 3: Replace the "alternatives, not simultaneous declarations" wording with the dual example; document the shape rule, the rejection rows and risk R1.
- [ ] Step 4: Run `cargo test -p pokrov --test contract` -> expected PASS.

**Acceptance:** The published schema and docs describe dual mode; the worked example loads.

### Task 6: Prefix-alias validation

**Depends on:** Task 1 (shares `validate/llm.rs`)
**Files:**
- Modify: `crates/pokrov-config/src/validate/llm.rs`
- Test: `crates/pokrov-config/src/validate/llm_tests.rs`

- [ ] Step 1: Add `llm_route_prefix_aliases_require_wildcard_model`, `llm_route_prefix_aliases_reject_bad_shapes`, `llm_route_prefix_aliases_share_wildcard_uniqueness`.
- [ ] Step 2: Run `cargo test -p pokrov-config llm_route_prefix` -> expected FAIL.
- [ ] Step 3: Implement spec B1: prefix aliases only on wildcard routes, same shape rules as a wildcard model, one enabled claim per normalized prefix, exact routes keep exact aliases only.
- [ ] Step 4: Run `cargo test -p pokrov-config` -> expected PASS.

**Acceptance:** Invalid prefix aliases are rejected; configs without `*` aliases validate exactly as before.

### Task 7: Prefix-alias routing

**Depends on:** Task 6
**Files:**
- Modify: `crates/pokrov-proxy-llm/src/routing/build.rs`, `crates/pokrov-proxy-llm/src/routing.rs`, `tests/integration/codex_native_routing.rs`, the legacy LLM routing integration test file
- Test: `crates/pokrov-proxy-llm/src/routing/tests.rs`

- [ ] Step 1: Add `resolves_prefix_alias_to_model_prefix`, `prefix_alias_exact_and_longest_prefix_win`, `prefix_alias_is_wildcard_kind_with_alias_pattern`, `codex_native_prefix_alias_forwards_substituted_model`, `llm_proxy_prefix_alias_forwards_substituted_model`.
- [ ] Step 2: Run `cargo test -p pokrov-proxy-llm --lib prefix_alias` -> expected FAIL.
- [ ] Step 3: Implement spec B2/B3: a wildcard entry per prefix alias with `model_prefix`; `canonical_model = model_prefix + suffix`; `matched_pattern` = the alias pattern.
- [ ] Step 4: Run `cargo test -p pokrov-proxy-llm --lib routing`, `cargo test -p pokrov --test integration prefix_alias` -> expected PASS.

**Acceptance:** `cpa/gpt-6.2-sol` is forwarded as `gpt-6.2-sol` for a route `model: "gpt-*"`, `aliases: ["cpa/gpt-*"]` on both endpoint families; precedence and no-fall-through are preserved.

### Task 8: Prefix-alias contract and documentation

**Depends on:** Task 7
**Files:**
- Modify: `docs/configuration.md`, `config/README.md`, `config/pokrov.example.yaml`, `specs/003-llm-proxy/contracts/llm-routing.schema.yaml`
- Test: `tests/contract/runtime_config_contract.rs`

- [ ] Step 1: Add `routing_schema_declares_route_aliases`.
- [ ] Step 2: Run `cargo test -p pokrov --test contract routing_schema` -> expected FAIL (schema has no `Route.aliases`).
- [ ] Step 3: Add `Route.aliases` to the schema; document the prefix form, the wildcard-route requirement and risk R5; add a commented example.
- [ ] Step 4: Run `cargo test -p pokrov --test contract` -> expected PASS.

**Acceptance:** The schema declares `aliases`; docs and example describe prefix aliases.

## Dependency / Execution Order
Static-auth plan -> Task 1 -> Task 2 -> Task 3 -> Task 4 -> Task 5; Task 6 -> Task 7 -> Task 8. Tasks 1–5 and 6–8 share `validate/llm.rs`, `routing.rs`, `routing/build.rs` and the documentation files, so the two chains are executed serially by different implementers, never concurrently.
