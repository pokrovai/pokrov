
# Codex Static Upstream Auth Implementation Plan

**Goal:** Allow gateway-authenticated clients to use native Codex Responses through a static-key CPA provider, with the configured corporate LiteLLM header, correct credential redaction and metadata-only audit, without changing existing passthrough or legacy behavior.

**Architecture:** Reuse `codex_passthrough` for protocol selection and `UpstreamAuthMode` for credential selection. Add a credential-free native mode lookup for HTTP preflight using the existing route matcher. Keep authoritative route resolution, secret availability and credential selection inside `pokrov-proxy-llm`. Move the resolved CPA key into the existing request-owned credential type, make its account header optional, and reuse the native JSON/SSE dispatch and scrubber paths. Bind the actual mode to the existing terminal audit guard.

**Tech stack:** Rust stable 1.85+, edition 2021; existing Tokio, Axum, Tower, Reqwest, HTTP types, Serde/`serde_json`/`serde_yaml`, tracing, workspace metrics and test-owned loopback providers.

**Spec:** `docs/superpowers/specs/2026-12-16-codex-static-upstream-auth-addendum.md` — the approved addendum above, together with `docs/superpowers/specs/2026-12-15-codex-native-passthrough-design.md`, including its upstream error/quota metadata amendment.

## Global Constraints

- Follow `AGENTS.md`. One implementer owns the entire change. Preserve the current uncommitted native feature and unrelated user changes. No commits unless explicitly requested.
- Minimal diff. Preserve crate responsibilities, existing names where their meaning remains valid, configuration defaults and public HTTP contracts except for the approved native authentication and audit delta.
- No new crates, dependencies, dependency features, Cargo manifest changes or lockfile changes. No `cargo fmt`.
- English documentation and comments only. Use `///` on public items and separate `//` lines above non-obvious implementation decisions. No new `todo!()`, `unimplemented!()`, `allow(dead_code)` or placeholder branches.
- Every touched file must remain at most 550 lines under normal rustfmt layout. Use the named responsibility splits below; do not compress unrelated code to evade the ceiling.
- Preserve hot-path neutrality: no additional payload copies, traversal passes, per-delta allocations, secret-list construction inside scrub loops, blocking secret resolution in HTTP handlers, new locks or expanded lock scopes. Borrow already-resolved values or move ownership.
- Keep the native audit guard in the async owner during blocking policy evaluation. Preserve exactly one terminal event, existing counters and bounded labels. Do not introduce credential-bearing `Debug`/`Serialize` implementations, payload traces or sensitive diagnostic fields.
- Keep native route isolation, server-side profile precedence, exact/alias/longest-wildcard selection, no-fallback behavior, rate limiting, request-size checks, guard rejection, retries and redirects unchanged.
- Native configured keys must resolve through the existing runtime secret machinery. Preserve `security.fail_on_unresolved_provider_keys`; do not introduce another resolver or read `env:`/`file:` references per request.
- Retain the existing 8192-byte error-body cap, bounded read timeout, 32-header quota allow-list, allowed status classes and response metadata suppression semantics.
- Use synthetic credentials and loopback providers only. CPA plugin code, OAuth/account management, actual credentials, deployment and live-chain verification are outside this repository task.
- Run commands from the workspace root. Red/green expectations below are instructions, not observed results. A test filter matching zero tests is not a pass. Run workspace-wide gates only after the integrated change is complete.

## Review Focus

| Priority | Risk and required outcome | Owning tests |
|---|---|---|
| P0 | The current validator rejects effective static native providers; accepting one without a configured key would permit an unusable or unauthenticated route. | `codex_config_static_*`, `codex_config_contract_static_*` |
| P0 | The existing legacy preflight intentionally ignores native providers; using it would choose the wrong credentials in mixed configurations. | `codex_routing_static_*`, `codex_native_static_provider_override_*` |
| P0 | A client OAuth token, gateway key or account ID must never become CPA authentication. Missing static secrets must not cause fallback. | `codex_native_static_gateway_*`, `codex_native_static_rejects_*`, `codex_dispatch_static_*` |
| P0 | A provider can echo either configured key in JSON, split SSE deltas or syntactically valid error/quota metadata. Registration must precede dispatch and secret-bearing metadata must not reach logs or clients. | `codex_scrubber_static_*`, `codex_native_static_scrubs_*`, `codex_native_static_metadata_*` |
| P0 | The hard-coded native audit currently identifies every request as passthrough. Binding only after successful dispatch misses failures and cancellation. | `codex_audit_static_*`, `codex_native_static_metadata_*` |
| P1 | Existing OAuth passthrough and ordinary endpoints must remain isolated and usable, including provider overrides, BYOK and single-Bearer compatibility. | Existing `codex_native_auth`, `codex_native_routing`, `provider_auth_override`, BYOK and legacy Responses tests; new `codex_native_static_legacy_isolation` |
| P1 | Operators need a loadable, unambiguous CPA example and schema contract, without activating native routing in the shipped default. | `codex_config_contract_static_*`, `example_config_is_valid_and_guard_free` |

### Task 1: Pokrov static upstream auth

**Depends on:** None. The existing native passthrough implementation and upstream metadata amendment are the baseline.

**Owner:** One implementer, serially completing all steps. Configuration, HTTP preflight, dispatch, redaction and audit are one independently shippable authentication change; do not release the validator separately.

**Files:**

- Modify: `crates/pokrov-config/src/model/llm.rs`
- Modify: `crates/pokrov-config/src/validate/llm.rs`
- Modify: `crates/pokrov-api/src/handlers/codex.rs`
- Modify: `crates/pokrov-proxy-llm/src/routing.rs`
- Modify: `crates/pokrov-proxy-llm/src/types.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/codex.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/input.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/json.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/audit.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/streaming/passthrough/audit.rs`
- Modify: `crates/pokrov-proxy-llm/src/upstream/codex.rs`
- Modify: `crates/pokrov-proxy-llm/src/redaction.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/upstream_meta.rs`
- Test: `crates/pokrov-config/src/validate/codex_tests.rs`
- Test: `crates/pokrov-api/src/handlers/codex/tests.rs`
- Create test: `crates/pokrov-proxy-llm/src/routing/codex_static_tests.rs`
- Test: `crates/pokrov-proxy-llm/src/handler/codex/audit_tests.rs`
- Test: `crates/pokrov-proxy-llm/src/handler/codex/input_cancellation_tests.rs`
- Test: `crates/pokrov-proxy-llm/src/handler/codex/test_support.rs`
- Create test support: `crates/pokrov-proxy-llm/src/handler/codex/test_support/provider.rs`
- Test: `crates/pokrov-proxy-llm/src/upstream/codex_tests.rs`
- Create test: `crates/pokrov-proxy-llm/src/upstream/codex_tests/static_auth.rs`
- Test: `crates/pokrov-proxy-llm/src/redaction/tests.rs`
- Create test: `crates/pokrov-proxy-llm/src/redaction/tests/codex.rs`
- Test: `crates/pokrov-proxy-llm/src/handler/codex/upstream_meta_tests.rs`
- Modify test fixture: `tests/common/codex_test_support.rs`
- Register tests: `tests/integration.rs`, `tests/security.rs`, `tests/contract.rs`
- Create test: `tests/integration/codex_native_static_auth.rs`
- Create test: `tests/security/codex_native_static_auth.rs`
- Create test: `tests/contract/codex_static_config_contract.rs`
- Modify: `docs/configuration.md`
- Create documentation sections: `docs/configuration-sanitization.md`, `docs/configuration-operators.md`, `docs/configuration-analyzers.md`, `docs/configuration-llm.md`
- Modify: `tests/common/prompt_guard_evidence_test_support.rs` to retain coverage of the moved configuration reference.
- Modify: `config/pokrov.example.yaml`
- Modify: `specs/003-llm-proxy/contracts/llm-routing.schema.yaml`

**Existing interfaces to consume without modification:**

- `LlmProviderConfig::effective_upstream_auth_mode(&self, global: UpstreamAuthMode) -> UpstreamAuthMode` and `LlmProviderConfig::default_upstream_path(&self) -> &'static str`.
- `SecretRef::parse(raw: &str) -> Option<Self>` and `SecretRef::resolve(&self) -> Option<String>` in `crates/pokrov-config/src/model/runtime.rs`.
- `resolve_llm_provider_keys` and `resolve_llm_provider_headers` in `crates/pokrov-runtime/src/bootstrap/llm.rs`. These already resolve configured references and implement strict/non-strict startup behavior.
- `ProviderRouteTable::from_config`, `ProviderRouteTable::match_route`, `ProviderRouteTable::resolve_codex(&self, request_id: &str, model: &str) -> Result<RouteResolution, LLMProxyError>`, `RouteResolution::effective_auth_mode(&self, global: UpstreamAuthMode) -> UpstreamAuthMode`, `RouteResolution.api_key: Option<String>` and `RouteResolution.upstream_headers`.
- `GatewayAuthContext`, `GatewayAuthMechanism::{ApiKey, Bearer}`, `resolve_request_context`, `UpstreamCredentialRequirement::{RequiredFor, ValidatedBearer, Optional}` and `parse_strict_bearer` in `crates/pokrov-api/src/handlers/request_context.rs`.
- `CodexAudit::new`, `bind_request`, `reject`, `finish`; `UpstreamCredentialOrigin::{Config, Request}`; `LLMAuditEvent`.
- `SecretScrubber::from_secrets`, `contains_secret`, `MIN_CODEX_SECRET_LEN`, `NativeOutputPolicy`, `apply_static_upstream_headers`.
- `codex_app_with_config`, `start_codex_provider`, `CapturedCodexRequest::values`, `CodexProviderHandle::request_count`, `audit_records`, `wait_terminal_audit`, `install_global_log_capture`.

**Interfaces to produce:**

- Native preflight lookup, without returning credentials:

  ```rust
  // ProviderRouteTable, routing.rs
  pub(crate) fn codex_auth_mode_for_model(
      &self,
      model: &str,
      global: UpstreamAuthMode,
  ) -> Option<UpstreamAuthMode>

  // LLMProxyHandler, handler/codex.rs
  pub fn codex_auth_mode_for_model(
      &self,
      model: &str,
      global: UpstreamAuthMode,
  ) -> Option<UpstreamAuthMode>
  ```

  `Some(mode)` identifies the winning native provider, including a configured but unavailable winner. `None` means no native winner; it does not authorize fallback or dispatch.

- Selected native credentials, retaining the existing OAuth constructor and the non-`Debug`, non-`Serialize` type:

  ```rust
  pub struct CodexCredentials {
      bearer: String,
      account_id: Option<HeaderValue>,
  }

  impl CodexCredentials {
      pub fn new(bearer: String, account_id: HeaderValue) -> Self
      pub(crate) fn from_static_key(bearer: String) -> Self
      pub(crate) fn bearer(&self) -> &str
      pub(crate) fn account_id(&self) -> Option<&HeaderValue>
  }
  ```

  `new` marks the account sensitive and stores `Some(account_id)`; `from_static_key` stores `None`. Only the proxy constructs configured credentials.

- Proxy entry point accepting optional **request** credentials, not optional upstream authentication:

  ```rust
  pub async fn handle_codex(
      &self,
      request_id: String,
      endpoint: CodexEndpoint,
      payload: Value,
      gateway_profile: &str,
      global_mode: UpstreamAuthMode,
      request_credentials: Option<CodexCredentials>,
      audit: CodexAudit,
  ) -> Result<LLMProxyResponse, LLMProxyError>
  ```

  The proxy resolves a mandatory selected `CodexCredentials` before entering the existing JSON or SSE dispatch functions.

- Mode-aware terminal audit binding:

  ```rust
  // CodexAudit
  pub fn bind_auth_mode(&mut self, mode: UpstreamAuthMode)

  // StreamAuditContext
  pub(crate) fn bind_native_auth_mode(&mut self, mode: UpstreamAuthMode)
  ```

- Native static HTTP-header validation:

  ```rust
  fn validate_static_codex_headers(
      headers: &HeaderMap,
      gateway_auth: &GatewayAuthContext,
      request_id: &str,
  ) -> Result<(), ApiError>
  ```

  Keep the existing `validate_codex_headers`, `validate_gateway_header` and `validate_account_header` signatures and passthrough semantics.

- Native metadata filtering:

  ```rust
  pub(crate) fn sanitize_response_headers(
      headers: &HeaderMap,
      scrubber: &SecretScrubber,
  ) -> HeaderMap

  pub(crate) fn strip_secret_error_fields(
      fields: &mut Vec<(&'static str, MetaValue)>,
      scrubber: &SecretScrubber,
  )
  ```

  Filter before deriving `error_type_token`, recording diagnostics or transferring metadata to the API. Keep `extract_error_fields` and `error_type_token` signatures unchanged.

#### Step 1 — Establish the configuration contract (P0)

- [ ] Add `codex_config_static_accepts_explicit_and_inherited_modes` to `crates/pokrov-config/src/validate/codex_tests.rs` using `native_llm_config`, `config_with` and `assert_valid`.

  Cover explicit `Static` with global `Passthrough`, inherited global `Static`, both `env:` and `file:` CPA keys, a mixed-case corporate header, additional permitted static headers and `http://127.0.0.1:8317/backend-api/codex`.

- [ ] Add `codex_config_static_rejects_missing_key_and_passthrough_leftovers`.

  Assert rejection of omitted, empty, whitespace-only, literal and malformed CPA key references; missing, duplicate-case and literal corporate headers; configured `Chatgpt-Account-Id`, `Authorization`, `Proxy-Authorization` and `X-Pokrov-Api-Key`, including mixed-case spellings. Check validation paths and absence of secret sentinels in diagnostics.

  Exercise the existing invalid global combination `auth.upstream_auth_mode: static` with `allow_single_bearer_passthrough: true`. Do not forbid that global flag merely because one provider overrides a valid global passthrough mode with static.

- [ ] Update `codex_config_rejects_unsafe_provider_settings`: the two native static-without-key cases must now fail at `llm.providers[0].auth.api_key`, not because static mode itself is forbidden. Keep the passthrough-with-static-key rejection and all existing URL, header and path assertions.
- [ ] Retain `codex_config_preserves_header_and_gateway_rules` and `codex_config_accepts_native_modes_and_secret_references`; add native static cases for missing gateway bindings and non-API-key gateway modes.

- [ ] Run:

  ```sh
  cargo test -p pokrov-config codex_config
  ```

  Expected **FAIL**: valid native static configurations are rejected by the current passthrough-only validator, and missing keys produce the obsolete mode diagnostic.

- [ ] In `crates/pokrov-config/src/validate/llm.rs`, modify `validate_codex_passthrough_provider` without changing its signature. Replace the unconditional passthrough requirement and unconditional empty-key requirement with a match on `provider.effective_upstream_auth_mode(global_upstream_auth_mode)`:

  - `Static`: reject `provider.auth.api_key.trim().is_empty()` at `.auth.api_key`.
  - `Passthrough`: reject a nonempty trimmed `.auth.api_key`.
  - Keep `validate_llm_provider` responsible for validating nonempty secret-reference syntax; do not duplicate `SecretRef::parse`.
  - Keep shared corporate-header cardinality, static account/gateway prohibitions, URL checks, reserved names and duplicate checks outside the mode match.

- [ ] In `crates/pokrov-config/src/model/llm.rs`, clarify the documentation on `LlmProviderConfig.codex_passthrough`, `upstream_auth_mode` and `LlmProviderAuthConfig.api_key`: native protocol selection and credential selection are independent. No schema fields, deserialization defaults or new enum variants.
- [ ] Run:

  ```sh
  cargo test -p pokrov-config codex_config
  cargo test -p pokrov-config codex_
  ```

  Expected **PASS**: both modes validate independently, with all pre-existing native gateway and provider restrictions intact.

#### Step 2 — Establish native route selection and fail-closed key availability (P0)

- [ ] Register `#[cfg(test)] mod codex_static_tests;` in `crates/pokrov-proxy-llm/src/routing.rs`. Put new tests in `routing/codex_static_tests.rs`, not the existing 502-line `routing/codex_tests.rs`.

- [ ] Add `codex_routing_static_resolves_configured_key_and_headers` using a real `LlmConfig` and `ProviderRouteTable::from_config` with explicit resolved maps. Assert:

  - `resolve_codex` returns the CPA key, the sensitive corporate header and `/responses`.
  - Effective mode is `Static` even when the global mode is `Passthrough`.
  - An inherited static provider behaves identically.
  - Exact, case-normalized alias and longest-wildcard matches select the same provider and mode.
  - An ordinary winner and an unknown model return `None` from native preflight.
  - Legacy `resolve` rejects the native winner; the native model is absent from `model_catalog`.

- [ ] Add `codex_routing_static_missing_secret_fails_closed`. Omit the resolved CPA key, then the corporate header, with a healthy broader wildcard available. Assert the selected route returns `LLMProxyError::RouteUnavailable`, `503 upstream_unavailable`, the winning provider ID and no fallback. Check that preflight still identifies the unavailable native winner’s static mode.
- [ ] Add `codex_routing_static_preflight_does_not_change_legacy_mode`: native static over global passthrough must not change `upstream_auth_mode_for_model` for ordinary endpoints. Include the inverse native passthrough over global static case.

- [ ] Run:

  ```sh
  cargo test -p pokrov-proxy-llm codex_routing_static
  ```

  Expected **FAIL**: the native credential-free mode lookup does not yet exist.

- [ ] Implement `ProviderRouteTable::codex_auth_mode_for_model` in `routing.rs` using `self.match_route(model)`, `matched.provider_id()` and `self.providers.get(...)`. Return the provider override or global mode only when `provider.codex_passthrough` is true. Do not filter out unavailable native winners, copy provider keys, scan lower-priority routes or increment resolution metrics.
- [ ] Implement the public `LLMProxyHandler::codex_auth_mode_for_model` delegate in `handler/codex.rs`, alongside the other native methods. Leave the legacy method in `handler/mod.rs` untouched.
- [ ] Reuse `build_provider_map` and `provider_resolution`: they already consume the resolved key map, mark configured but unresolved providers unusable and carry `api_key` into `RouteResolution`. Do not introduce a second static-key resolver or call the legacy credential-selection helper.
- [ ] Run:

  ```sh
  cargo test -p pokrov-proxy-llm codex_routing_static
  cargo test -p pokrov-proxy-llm routing::
  ```

  Expected **PASS**, including existing exact/alias/wildcard isolation and ordinary provider override tests.

#### Step 3 — Write the end-to-end authentication tests first (P0)

- [ ] In `tests/common/codex_test_support.rs`, extend `CodexAppOptions` with:

  ```rust
  pub provider_auth_mode: Option<UpstreamAuthMode>,
  pub provider_api_key: Option<String>,
  ```

  `CodexAppOptions::new` defaults these to `Some(UpstreamAuthMode::Passthrough)` and `None`. Keep `upstream_auth_mode` as the independent global setting.

- [ ] Update `native_config(base_url: &str, options: &CodexAppOptions) -> LlmConfig` to apply the provider override, including omission for inheritance, and configure `auth.api_key` as a synthetic secret reference whenever the effective mode is static. Keep the configured reference even when the resolved test key is absent.
- [ ] Update `codex_app(options: CodexAppOptions) -> Router` to populate `resolved_provider_keys["corporate"]` only when `provider_api_key` is present. Continue passing the existing `resolved_headers` map to `codex_app_with_config`. Do not put resolved values in YAML or JSON configuration.
- [ ] Register `tests/integration/codex_native_static_auth.rs` from `tests/integration.rs` using the existing `#[path = "..."] mod ...;` convention.

- [ ] Add `codex_native_static_gateway_key_only_json_and_compact`. Send valid native JSON with only `X-Pokrov-Api-Key`, then compact with only `Authorization: Bearer <gateway-key>`. Use the existing mock `Json` response variant with valid `response` and `response.compaction` objects. Assert success, preserved native shapes and exact captured upstream values:

  ```text
  authorization         = ["Bearer <synthetic CPA key>"]
  x-litellm-api-key     = ["<configured corporate key>"]
  chatgpt-account-id    = []
  x-pokrov-api-key      = []
  ```

  Assert one provider attempt per request and `/responses` versus `/responses/compact` relative to the fixture’s base URL.

- [ ] Add `codex_native_static_gateway_ignores_client_upstream_headers`. Send a valid dedicated gateway key with a distinct OAuth Bearer and hostile inbound corporate header. Assert success, exactly one configured authorization and corporate header, no account header and no forwarded client credentials.
- [ ] Add `codex_native_static_rejects_account_and_invalid_gateway`. Cover account header present, empty and duplicated; missing gateway, wrong gateway, duplicate dedicated gateway header and ambiguous gateway Bearer. Account failures return `400 invalid_request`; invalid gateway cases return `401`. Assert zero provider attempts, including for malformed JSON without valid gateway authentication.
- [ ] Add `codex_native_static_provider_override_and_inheritance`. Use `codex_app_with_config` for one mixed native route table with a static provider and a passthrough provider. Exercise aliases and wildcard matches, both global defaults and the existing passthrough OAuth/account requirements. Confirm the presence of an OAuth header cannot select the mode.
- [ ] Add `codex_native_static_rejects_unresolved_key_without_fallback`. Keep the configured CPA reference but omit its resolved map entry. Exercise gateway-only JSON and streaming requests. Both must return `503 upstream_unavailable`, with no OAuth challenge, no provider attempt and no post-dispatch error remapping.
- [ ] Add `codex_native_static_legacy_isolation`: with a static native provider and global static mode, send valid legacy bodies to `/v1/chat/completions` and `/v1/responses`. Assert `422 model_not_routed`, no provider request and no native entry in the ordinary catalog.
- [ ] Add `codex_native_static_gateway_preserves_input_enforcement` using `BLOCKED_MARKER` and the existing rate-limit fixture. Assert an input policy block or exhausted rate budget cannot dispatch to CPA.

  **Mock variant requirement: none.** `tests/common/codex_test_support_provider.rs` already supplies `Json`, `JsonWithHeaders`, `SseChunks`, `SseChunksWithHeaders`, `GatedSse` and capture of all four relevant credential headers. Do not extend the mock for these cases.

- [ ] Run:

  ```sh
  cargo test -p pokrov --test integration codex_native_static
  ```

  Expected **FAIL**: gateway-only requests currently encounter passthrough credential validation; the proxy also rejects static native input.

#### Step 4 — Implement credential selection, native dispatch and scrubbing (P0)

- [ ] Add `codex_dispatch_static_sends_only_configured_credentials` in `crates/pokrov-proxy-llm/src/upstream/codex_tests/static_auth.rs`, declared from `upstream/codex_tests.rs`. Use the existing `support::{codex_route, codex_headers, spawn_scripted_provider, upstream_client, ResponseScript}` fixtures.

  Assert exact authorization, corporate and additional configured sensitive headers; absent account and gateway headers; correct base prefix and compact suffix; request body remains native. Include a pre-handoff retry and verify both attempts use the same configured credentials. Retain `codex_dispatch_captures_native_path_and_exact_headers`, which deliberately places a static key on a passthrough route to prove that the OAuth credential wins.

- [ ] Move the native-only `codex_route` helper and existing `codex_scrubber_*` tests from `redaction/tests.rs` into `redaction/tests/codex.rs`; declare `mod codex;` in the parent and move the associated imports. This keeps the existing near-limit test module below 550 lines.
- [ ] Add `codex_scrubber_static_registers_cpa_and_all_header_values` there. Construct configured credentials and a route containing corporate and extra header secrets. Assert exact replacement in decoded JSON keys and values, escaped and overlapping occurrences, and `contains_secret` for both configured credentials. Include short nonempty synthetic secrets to prove the native one-byte floor remains active.

- [ ] Run:

  ```sh
  cargo test -p pokrov-proxy-llm codex_dispatch_static
  cargo test -p pokrov-proxy-llm codex_scrubber_static
  ```

  Expected **FAIL**: configured native credentials cannot currently be constructed without an account ID.

- [ ] In `types.rs`, change `CodexCredentials.account_id` to `Option<HeaderValue>`, implement `from_static_key`, preserve the sensitive `new` constructor and adjust `account_id()` as specified. No empty header or sentinel account value. Update the two existing account sensitivity assertions to unwrap `Some` explicitly in the passthrough tests.
- [ ] In `handler/codex/input.rs`, replace the passthrough-only rejection in `LLMProxyHandler::prepare_codex_inner` with an effective-mode check:

  - `Passthrough`: retain the existing native enforcement path.
  - `Static`: require `route.api_key.as_deref()` to contain a nonblank value. Otherwise return `LLMProxyError::route_unavailable(request_id, Some(route.provider_id.clone()), "provider is unavailable")` before evaluation or dispatch.
  - Do not change native shape validation, active-guard rejection, policy evaluation, profile selection, argument handling or structural checks.

- [ ] In `handler/codex.rs`, change `LLMProxyHandler::handle_codex` to the specified `Option<CodexCredentials>` request-credential signature. After successful preparation, select the actual upstream credential exactly once using `prepared.route.effective_auth_mode(global_mode)`:

  - `Static`: move the configured key using `prepared.route.api_key.take()` into `CodexCredentials::from_static_key`. Never use request credentials or an anonymous fallback. Map absence to the same route-unavailable error and close the audit guard.
  - `Passthrough`: require request credentials with a present sensitive account header. Fail closed with a bounded `LLMProxyError::invalid_request` for inconsistent internal input; the HTTP handler remains responsible for the established public 422/400 errors.
  - Pass mandatory selected credentials to `handle_codex_json` and `handle_codex_stream`. Preserve their signatures and both existing `SecretScrubber::for_codex(&route, &credentials)` calls **before** `execute_codex`.

- [ ] Migrate the direct `handle_codex` callers in `handler/codex/input_cancellation_tests.rs` and `handler/codex/test_support.rs::handle_native_stream` to `Some(credentials(...))`. In `handler/codex/test_support.rs` (already 550 lines), mechanically extract the raw TCP provider fixture into `handler/codex/test_support/provider.rs`: `CapturedRequest`, `ResponseScript`, `ScriptedProvider`, `spawn_scripted_provider` and its request-reading implementation. Declare the child and preserve the fixture’s existing caller-visible names. Keep policy, routing and audit helpers in the parent.
- [ ] In `upstream/codex.rs::UpstreamClient::execute_codex`, retain its current signature and `request.bearer_auth(credentials.bearer())`. Add `ACCOUNT_ID_HEADER` only when `credentials.account_id()` returns `Some`. Continue applying all configured sensitive headers through `apply_static_upstream_headers`. Do not copy any inbound header map.
- [ ] In `redaction.rs::SecretScrubber::for_codex`, retain the existing signature and construct the secret iterator from:

  1. Every `route.upstream_headers` value as raw bytes.
  2. The selected `credentials.bearer()` as bytes.
  3. `credentials.account_id()` as an optional byte slice.

  Use the existing iterator chain and `from_secrets(..., MIN_CODEX_SECRET_LEN)`. The selected bearer is the CPA key in static mode, including after `route.api_key.take()`. Do not build a second scrubber or temporary vector, switch to the legacy four-byte floor, or alter the JSON/SSE traversal algorithms.

- [ ] Update the API call in `crates/pokrov-api/src/handlers/codex.rs` to the new signature as part of the same integrated patch; the mode-aware construction is specified in Step 6.

- [ ] Run:

  ```sh
  cargo test -p pokrov-proxy-llm codex_dispatch
  cargo test -p pokrov-proxy-llm codex_scrubber
  cargo test -p pokrov-proxy-llm codex_input
  cargo test -p pokrov-proxy-llm codex_json
  cargo test -p pokrov-proxy-llm codex_stream
  ```

  Expected **PASS** for both credential representations, the existing native protocol tests and cancellation during input evaluation.

#### Step 5 — Bind effective authentication to the single terminal audit (P0)

- [ ] Add `codex_audit_static_binds_config_origin_before_terminal_transition` in `handler/codex/audit_tests.rs`. Reuse its event sender, metrics and single-event assertions. Exercise static completion, pre-dispatch rejection, upstream rejection and dropped guard. Assert `event.auth_mode == "static"` and `event.credential_origin == UpstreamCredentialOrigin::Config` exactly once per request.
- [ ] Retain the existing passthrough `Request` assertions and unresolved gateway-rejection defaults. Add an explicit passthrough binding case to verify the two mappings are paired correctly.

- [ ] Run:

  ```sh
  cargo test -p pokrov-proxy-llm codex_audit
  ```

  Expected **FAIL**: the native context currently hard-codes passthrough/request and exposes no mode-binding method.

- [ ] In `handler/streaming/passthrough/audit.rs`, implement `StreamAuditContext::bind_native_auth_mode(&mut self, mode: UpstreamAuthMode)`. Assign the existing fields together:

  | Mode | `auth_mode` | `credential_origin` |
  |---|---|---|
  | `Static` | `"static"` | `UpstreamCredentialOrigin::Config` |
  | `Passthrough` | `"passthrough"` | `UpstreamCredentialOrigin::Request` |

  Keep `StreamAuditContext::new` and legacy stream construction unchanged. Retain `native`’s existing unresolved defaults; update its documentation to explain subsequent binding.

- [ ] In `handler/codex/audit.rs`, implement public `CodexAudit::bind_auth_mode` as a delegate. Update `CodexAudit::new` documentation. Do not add fields to `LLMAuditEvent` or store a bearer, key reference or account value in either audit structure.
- [ ] In `handler/codex/input.rs`, extend `InputAudit.bind_route` to `Option<(String, String, UpstreamAuthMode)>`. Capture `route.effective_auth_mode(global_mode)` alongside the provider ID and safe model label. In `InputAudit::apply`, bind the mode before `observe_input` or `finish`. This covers direct proxy preparation and input-policy failures without moving the owned guard into the blocking task.
- [ ] Bind the preflight mode in the HTTP handler as soon as the winning native provider is identified, before header rejection, rate limiting or async preparation. The authoritative input report repeats the same assignment without emitting another event. Leave unresolved route labels and drop ownership unchanged.

- [ ] Run:

  ```sh
  cargo test -p pokrov-proxy-llm codex_audit
  cargo test -p pokrov-proxy-llm codex_input_cancellation
  cargo test -p pokrov-proxy-llm passthrough::audit::tests
  ```

  Expected **PASS**: metadata changes only for resolved static native requests; terminal idempotence and legacy stream audit remain intact.

#### Step 6 — Select HTTP authentication after gateway authentication and model lookup (P0)

- [ ] In `crates/pokrov-api/src/handlers/codex/tests.rs`, add:

  - `codex_static_headers_accept_gateway_key_or_gateway_bearer`: authenticated `ApiKey` and `Bearer` contexts are accepted independently, also with an account header and an additional OAuth Bearer present; the OAuth Bearer is not selected as a provider credential.
  - `codex_static_headers_ignore_account_and_oauth_headers`: valid, blank, repeated and non-text account values plus an extra OAuth Bearer all return `Ok(())` carrying no request credential.
  - `codex_static_headers_reject_missing_or_ambiguous_gateway`: reject unauthenticated contexts, unsupported mechanisms, duplicate dedicated gateway keys and multiple Authorization values when Bearer is the gateway mechanism; an account header beside a duplicate gateway key or multiple `Authorization` values still gives `401`.

  Keep the existing independent gateway/OAuth, RFC 6750, account normalization and duplicate-header tests unchanged.

- [ ] Run:

  ```sh
  cargo test -p pokrov-api codex_static_headers
  ```

  Expected **FAIL**: `validate_static_codex_headers` is not implemented.

- [ ] Implement `validate_static_codex_headers` in `handlers/codex.rs`.

  - Require `gateway_auth.authenticated`.
  - For `GatewayAuthMechanism::ApiKey`, reuse the existing dedicated-key cardinality and validity checks in `validate_gateway_header`.
  - For `GatewayAuthMechanism::Bearer`, require an unambiguous gateway Authorization header already authenticated by middleware; do not reinterpret it as OAuth or require `allow_single_bearer_passthrough`.
  - Reject other mechanisms. Never read `chatgpt-account-id` on the static branch: after an unambiguous gateway credential every inbound account value and additional `Authorization` value is ignored and dropped before dispatch, without validation, scrubber registration or extra allocation (`validate_account_header` stays passthrough-only).
  - Do not call `parse_strict_bearer` on an additional client OAuth header when the dedicated key authenticated a static request. Ignore inbound `X-Litellm-Api-Key` in both modes.

- [ ] Reorder the private `async fn handle_codex(endpoint: CodexEndpoint, state: AppState, request_id: String, gateway_auth: GatewayAuthContext, request: Request) -> Result<Response, ApiError>` flow in `handlers/codex.rs`:

  1. Create the existing single `CodexAudit`. Reject unauthenticated gateway context before reading the body. Preserve dedicated gateway-key ambiguity rejection and response metadata mode.
  2. Retain access to the original inbound headers through JSON extraction without cloning the credential-bearing map. Move the header map out of the request parts, retain the content-type header needed by the JSON extractor, and preserve the original request extensions/body-limit configuration. Continue using `Json::<Value>::from_request` and `responses::map_json_rejection`.
  3. Obtain the existing handler; preserve `runtime_not_ready` rejection. Read `payload.get("model").and_then(Value::as_str)` without cloning the body. Use `handler.codex_auth_mode_for_model(model, state.auth.upstream_auth_mode)` for a nonblank model.
  4. When the lookup identifies a native provider, immediately call `audit.bind_auth_mode(mode)`.
  5. For `Some(Static)`, call `validate_static_codex_headers` and `resolve_request_context` with `UpstreamCredentialRequirement::RequiredFor(UpstreamAuthMode::Static)`. Pass `None` as request credentials. Never require `context.upstream_credential` on this branch.
  6. For `Some(Passthrough)`, retain `validate_codex_headers`, the `state.sanitization.profile_for_token(bearer).is_some()` gateway-key reuse rejection, `ValidatedBearer(bearer)` and the sensitive account header. Construct `Some(CodexCredentials::new(bearer, account_id))` only after the shared context succeeds.
  7. For `None`, use `UpstreamCredentialRequirement::Optional` for gateway identity/profile and rate-limit accounting, with no selected request credentials. Let the existing native envelope parser and `resolve_codex` return the appropriate malformed-model or `model_not_routed` error. Do not fall back to the global mode, an ordinary provider or an alternate route.
  8. Preserve `audit.bind_request`, the existing full-JSON token estimate, identity-bound rate limiting, rate-limit audit, handler error-to-metric mapping, JSON/SSE response assembly and sanitized response headers. Keep `audit.reject(error.code)` on every local failure.
  9. Pass the unchanged global mode and the optional request credentials to the revised proxy entry point. The proxy remains authoritative for the selected upstream credential.

  Only the model lookup moves ahead of OAuth validation. Gateway authentication remains first; request policy enforcement and provider dispatch remain after the shared context and rate limiter.

- [ ] Update the module documentation to describe mode-aware native authentication. Do not change `request_context.rs`, shared gateway parsing or middleware behavior.

- [ ] Run:

  ```sh
  cargo test -p pokrov-api codex_
  cargo test -p pokrov --test integration codex_native_static
  cargo test -p pokrov --test integration codex_native_auth
  cargo test -p pokrov --test integration codex_native_routing
  cargo test -p pokrov --test integration codex_native_review_fixes
  ```

  Expected **PASS**: gateway-only native static traffic reaches the configured provider; ignored account/OAuth headers are absent from the dispatched request; missing-secret cases have zero dispatch; passthrough still requires independent credentials; malformed and oversized bodies retain existing safe errors.

#### Step 7 — Prove JSON, SSE, error and audit secrecy (P0)

- [ ] Register `tests/security/codex_native_static_auth.rs` in `tests/security.rs`. Reuse the shared router fixture, process-wide log capture with per-request filtering, `wait_terminal_audit`, `audit_records`, `sse_event_frame`, `sse_events` and `read_data_stream`.

- [ ] Add `codex_native_static_scrubs_json_and_compact`. Script valid native response and compaction envelopes containing both configured secrets in text and nested values. Exercise `output_sanitization` enabled and disabled. Assert `[REDACTED]` in the expected locations, preserved safe neighboring text, valid native shapes and absence of either secret from the serialized response.

- [ ] Add `codex_native_static_scrubs_split_sse_credentials`. Use `SseChunksWithHeaders` to split both configured values across transport chunks and successive `response.output_text.delta` events for the same logical field. Include complete repeated text in `response.output_text.done`, item completion and terminal response. Assert safe reconstructed text, no secret in any frame or concatenated deltas, correct completion and one terminal audit.

- [ ] Add `codex_native_static_metadata_errors_do_not_disclose_keys`. Use **lowercase alphabetic synthetic CPA and corporate keys**, so the values pass the existing token and message syntax filters without the scrubber. Exercise 401, 403 and 429 for JSON and pre-commit streaming requests using `JsonWithHeaders`:

  - Place each secret in an otherwise valid message, `type`, `code`, `plan_type` and an allowed quota header value.
  - Include unrelated safe quota headers, a valid `retry-after` and safe reset fields.
  - Assert the original status survives; secret-bearing fields and headers do not; nonsecret allowed metadata still survives; a removed upstream `type` does not appear in audit or warning logs.
  - Exercise `ResponseMetadataMode::Suppressed` without weakening forwarding of safe provider metadata.
  - Include a success JSON or SSE response carrying a secret in an allowed quota header.

- [ ] Add `codex_native_static_metadata_single_terminal_audit`. Cover success, ignored account header, unresolved configured key, input block, upstream rejection and client-dropped live SSE. Use `GatedSse` for cancellation. Assert exactly one terminal audit per request, `auth_mode == "static"` and `credential_origin == "Config"` whenever a static winner is known. Exercise a passthrough request in the same test fixture and assert `"passthrough"` / `"Request"`. Search captured records for the synthetic CPA, corporate, gateway, ignored OAuth and payload sentinels; none may be present.

  **Mock variant requirement: none.** The existing `JsonWithHeaders`, `SseChunksWithHeaders` and `GatedSse` variants support the complete matrix. Keep `tests/common/codex_test_support_provider.rs` unchanged.

- [ ] Run:

  ```sh
  cargo test -p pokrov --test security codex_native_static
  ```

  Expected **FAIL** for secret-bearing allow-listed tokens or quota headers: the current upstream implementation checks only the error `message` against the scrubber. JSON and SSE redaction cases should already pass after Step 4.

- [ ] Add `codex_static_metadata_filters_secret_values_before_emission` in `handler/codex/upstream_meta_tests.rs`. Test allowed secret-shaped tokens, messages, quota headers and bounded numeric metadata against a real native scrubber. Retain ordinary safe values and existing cardinality and syntax tests. Migrate existing `sanitize_response_headers` unit calls to supply `&SecretScrubber::default()`.

- [ ] In `handler/codex/upstream_meta.rs`, implement the specified `sanitize_response_headers` signature and `strip_secret_error_fields`.

  - Apply the existing syntax and cardinality checks first. Exclude allowed header names or values containing known secret bytes before copying them to the output header map.
  - For existing `MetaValue::Token` entries, remove the entire field when the scrubber detects a secret. Do not emit a replacement token as a provider error type or code.
  - For `MetaValue::Number`, compare its bounded decimal representation against the same known secrets using a fixed-size stack buffer rather than allocating in traversal. Preserve safe integers.
  - Retain the existing allow-list, field order, bounded reads, rejection of malformed values and duplicate-header handling. Do not scan arbitrary provider error text or introduce another policy pass.

- [ ] In `upstream/codex.rs::execute_codex`, replace the message-only secret check with `strip_secret_error_fields(&mut fields, scrubber)` immediately after extraction and **before** `error_type_token(&fields)`, tracing and `UpstreamErrorMetadata` creation. Pass the same scrubber into error response header sanitization.
- [ ] In `handler/codex/json.rs::handle_codex_json` and `handler/codex.rs::handle_codex_stream`, pass the already-constructed scrubber to `sanitize_response_headers(body.headers(), &scrubber)` before it is moved into `NativeOutputPolicy`. Keep the same scrubber instance for upstream errors, success headers and native output processing.

- [ ] Run:

  ```sh
  cargo test -p pokrov-proxy-llm upstream_meta
  cargo test -p pokrov-proxy-llm codex_error
  cargo test -p pokrov --test security codex_native
  cargo test -p pokrov --test integration codex_native_upstream_meta
  cargo test -p pokrov-proxy-llm --features llm_payload_trace --lib codex_trace
  ```

  Expected **PASS**: no known credential survives any tested native output path; safe quota metadata, existing passthrough credential protection and trace suppression remain functional.

#### Step 8 — Publish the configuration schema and worked example (P1)

- [ ] Register `tests/contract/codex_static_config_contract.rs` in `tests/contract.rs`. Keep the existing 549-line `tests/contract/runtime_config_contract.rs` unchanged; use a separate module for the new contract.

- [ ] Add `codex_config_contract_static_schema_and_inheritance`. Parse `specs/003-llm-proxy/contracts/llm-routing.schema.yaml` using the existing YAML contract-test convention. Assert:

  - `codex_passthrough` remains optional, boolean and default false.
  - `upstream_auth_mode` remains optional with exactly `static` and `passthrough`.
  - `auth.api_key` and every configured header value retain the `#/$defs/SecretRef` contract.
  - The schema’s native validation rules distinguish required static CPA credentials from prohibited passthrough static credentials, while retaining the corporate and forbidden-header constraints.
  - The schema no longer states that every native provider must resolve to passthrough.

- [ ] Add `codex_config_contract_static_worked_example_loads`. Use the real `pokrov_config::loader::load_runtime_config` with a temporary runtime configuration containing the worked example below, a valid API-key gateway binding and existing required runtime blocks. Assert effective mode, reference strings, case-insensitive corporate header, default `/responses` path, route provider ID, HTTP base URL and effective profile. Exercise an inherited-static variant and an explicit passthrough provider in the same configuration. Verify removing the CPA key rejects the static configuration.
- [ ] Run:

  ```sh
  cargo test -p pokrov --test contract codex_config_contract_static
  ```

  Expected **FAIL** for the obsolete passthrough-only schema rule.

- [ ] In `specs/003-llm-proxy/contracts/llm-routing.schema.yaml`, revise `$defs.Provider.properties.codex_passthrough.description`, `upstream_auth_mode.description`, `auth.properties.api_key` documentation and `x-validation-rules`.

  Document the effective-mode conditional requirements, corporate-header cardinality and independent credential sources. Keep mode inheritance in runtime validation rather than claiming the provider-only schema can determine an omitted global setting. Preserve the enum, defaults, `$ref` values, HTTP support and ordinary provider behavior.

- [ ] Update the configuration reference. `docs/configuration.md` currently contains 1802 lines; implement the following mechanical section split to satisfy the explicit 550-line ceiling without deleting existing material:

  | File | Existing sections to retain or move |
  |---|---|
  | `docs/configuration.md` | Title, contents, enabled/required defaults through `rate_limit`, then `mcp` through detection categories; approximately original lines 1–342 and 1649–1802 |
  | `docs/configuration-sanitization.md` | `sanitization` through custom rules and overlap/precedence; original lines 343–567 |
  | `docs/configuration-operators.md` | Reversible tokens, dictionaries, constants, hashes and deterministic recognizers; original lines 568–942 |
  | `docs/configuration-analyzers.md` | `ner` and `prompt_injection`; original lines 943–1157 |
  | `docs/configuration-llm.md` | `llm` through profile resolution; original lines 1158–1648, plus the native static delta |

  Move by heading boundaries, not by truncating sections. Keep the configuration root as the entry point, update its contents and moved-section links, and retain navigable anchors for `#codex-native-responses-passthrough`, `#prompt-guards` and `#streaming-output-sanitization` with links to their new sections. Repair cross-file references to reversible tokens, dictionaries, custom rules and the overlap table. Preserve unrelated wording and examples.

- [ ] In `tests/common/prompt_guard_evidence_test_support.rs::assert_requirement_evidence_matrix`, include the moved configuration documents in the existing published-artifact scan. Do not remove any existing prompt-guard evidence assertions or weaken the scan.
- [ ] Correct the global `allow_single_bearer_passthrough` description in `docs/configuration.md`: a gateway Bearer is allowed for **static native authentication**, but is never reused as an upstream OAuth credential.
- [ ] In `docs/configuration.md`, update provider fields, native requirements, status mapping, diagnostics, credential redaction and topology. Preserve the existing passthrough example as an alternative. Explain that a gateway token, CPA key and corporate key are distinct credentials; static authentication rejects any inbound account header with `400 invalid_request` and never selects or forwards an additional OAuth Bearer when the dedicated gateway key authenticated the request. Document protected-network HTTP exposure and safe upstream error metadata filtering.
- [ ] Include the following worked configuration in the reference. It is a fragment to merge into an existing installation with enabled sanitization and a `strict` profile:

  ```yaml
  security:
    api_keys:
      - key: env:POKROV_API_KEY
        profile: strict

  auth:
    gateway_auth_mode: api_key
    upstream_auth_mode: static
    allow_single_bearer_passthrough: false

  llm:
    providers:
      - id: cpa-codex
        enabled: true
        codex_passthrough: true
        upstream_auth_mode: static
        base_url: http://127.0.0.1:8317/backend-api/codex
        upstream_path: /responses
        auth:
          api_key: file:/run/secrets/cpa-api-key
          headers:
            X-Litellm-Api-Key: file:/run/secrets/litellm-api-key
        timeout_ms: 120000
        retry_budget: 0

    routes:
      - model: gpt-5.4
        provider_id: cpa-codex
        output_sanitization: true

    defaults:
      profile_id: strict
      output_sanitization: true
      stream_sanitization_max_buffer_bytes: 1048576
  ```

  Explain the resulting upstream targets:

  ```text
  http://127.0.0.1:8317/backend-api/codex/responses
  http://127.0.0.1:8317/backend-api/codex/responses/compact
  ```

  The client uses Pokrov’s native base URL, not CPA’s listener. The separately maintained CPA plugin must carry the inbound corporate header through its configured `header:X-Litellm-Api-Key: $X-Litellm-Api-Key` attribute; arbitrary inbound-header forwarding is not assumed.

- [ ] In `config/pokrov.example.yaml`, add the commented `cpa-codex` provider and matching commented route under the existing `llm.providers` and `llm.routes` lists. Preserve the existing commented OAuth alternative. State that the two example routes for the same model are alternatives, not simultaneous declarations. Keep all native providers and routes disabled by default.

- [ ] Run:

  ```sh
  cargo test -p pokrov --test contract codex_config_contract
  cargo test -p pokrov --test contract example_config_is_valid_and_guard_free
  cargo test -p pokrov --test contract prompt_guard_requirement_evidence_matrix
  ```

  Expected **PASS**: documented static and passthrough configurations load; the shipped example remains ordinary and guard-free; the moved reference retains its existing contract coverage.

#### Step 9 — Verify the integrated change and compatibility gates (P1)

- [ ] Run the focused native and legacy regression targets:

  ```sh
  cargo test -p pokrov-config codex_
  cargo test -p pokrov-api codex_
  cargo test -p pokrov-proxy-llm codex_
  cargo test -p pokrov --test integration codex_native
  cargo test -p pokrov --test security codex_native
  cargo test -p pokrov --test integration provider_auth_override
  cargo test -p pokrov --test integration llm_proxy_byok_passthrough
  cargo test -p pokrov --test integration responses_passthrough_single_bearer_path
  cargo test -p pokrov --test integration llm_proxy_unavailable_provider_routing_path
  cargo test -p pokrov --test integration llm_proxy_provider_headers_path
  cargo test -p pokrov --test integration llm_proxy_redirect_hardening_path
  ```

  Expected **PASS**: both native authentication modes work, legacy endpoints remain isolated, ordinary BYOK and static provider selection are unchanged, and no missing-secret or redirect fallback is introduced.

- [ ] Check the touched-file line counts against the 550-line ceiling, including newly extracted test and documentation modules. Confirm no Cargo manifests, dependency features or unrelated configuration defaults changed. Inspect the native credential handoff for redundant copies, sensitive formatting and changes to the existing scrub/traversal loops.
- [ ] Run the existing release-mode native overhead checks against the integrated implementation:

  ```sh
  cargo test --release -p pokrov --test performance codex_native_overhead
  ```

  Expected **PASS** against the existing P95 ≤50 ms overhead budget. Do not claim a new production latency measurement from loopback tests.

- [ ] Run the final workspace gates once:

  ```sh
  cargo test --workspace --no-fail-fast
  cargo check --workspace --all-targets
  ```

  Required result: zero failed tests and zero compiler warnings. Preserve existing intentional ignores. Report actual results; do not pin the previous test count because this task adds coverage.

**Acceptance:**

- A valid static native provider loads with its configured CPA key and exactly one corporate-key secret reference; missing or invalid required credentials fail closed.
- Gateway-key-only and gateway-Bearer-only clients successfully complete native JSON, compact and live SSE through the loopback CPA-shaped provider.
- Captured static requests contain exactly the configured CPA Bearer and configured static headers, with no client OAuth substitution, account identity or gateway-key forwarding.
- Existing native OAuth passthrough retains its independent gateway authentication, strict Bearer grammar, account-header validation and upstream credential pair.
- Both configured static secrets are scrubbed from JSON, compact, split SSE, terminal snapshots and forwarded provider error/quota metadata. Safe metadata remains available.
- Static native requests emit exactly one metadata-only terminal audit with `static` / `Config`; passthrough emits `passthrough` / `Request`. No known credentials or payloads enter diagnostics.
- Legacy `/v1/*`, BYOK, routing isolation, profiles, rate limits, retry boundaries, redirects and existing native enforcement remain covered and passing.
- The example, configuration reference and routing schema agree. All touched files satisfy the size ceiling, manifests remain unchanged and both workspace gates pass without warnings.
- Repository acceptance establishes the Pokrov → CPA HTTP contract using captured loopback requests. It does not claim that external CPA plugin deployment or corporate LiteLLM compact support has been verified.

## Dependency / Execution Order

```text
Task 1 — Pokrov static upstream auth (single implementer)
  1. Configuration contract
  2. Native mode lookup and secret availability
  3. Router-level authentication tests
  4. Credential selection, dispatch and scrubber
  5. Effective-mode terminal audit
  6. Gateway-first HTTP preflight
  7. JSON/SSE/error secrecy and audit evidence
  8. Schema, reference and worked example
  9. Focused regressions and final workspace gates
```

Execute serially as one integrated change. No independent second Pokrov deliverable is required. The CPA plugin and deployment remain external to this implementation plan.