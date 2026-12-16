# Codex Native Responses Passthrough Implementation Plan

**Goal:** Allow CLIProxyAPI (CPA) to retain ownership of ChatGPT OAuth account selection while Pokrov sanitizes native Codex Responses requests and responses and forwards them to corporate LiteLLM with the corresponding OAuth/account pair and a configuration-owned corporate key.

**Architecture:** Add two explicitly isolated native HTTP endpoints and an opt-in provider capability. Reuse the existing route table, gateway identity, rate limiter, sanitization engine, upstream HTTP client, request-scoped restoration map, bounded SSE reader and terminal audit machinery. Preserve native Responses envelopes and events rather than translating them through Chat Completions.

**Tech stack:** Rust stable 1.85+, edition 2021; existing Tokio, Axum, Tower, Reqwest with Rustls, Serde, `serde_json`, `bytes`, `futures-util`, tracing and workspace metrics/test utilities. Existing Rust unit tests and root-package integration, security, contract and performance targets. No dependency or feature changes.

**Spec:** `docs/superpowers/specs/2026-12-15-codex-native-passthrough-design.md`

## Global Constraints

### Binding contract

- The only new public HTTP routes are:
  - `POST /backend-api/codex/responses`
  - `POST /backend-api/codex/responses/compact`
- The CPA base URL is `https://<pokrov-host>/backend-api/codex`. The upstream URL is independently constructed from the resolved provider's `base_url` and `upstream_path`, with a fixed `/compact` suffix for compact requests.
- Use **top-level provider fields** `llm.providers[].codex_passthrough` and `llm.providers[].upstream_auth_mode`. The latter is optional and inherits `auth.upstream_auth_mode` when absent. Existing `provider.auth` remains the container for configuration-owned credentials and static headers.
- Native providers require HTTPS, effective passthrough auth, no configured static `auth.api_key`, and a case-insensitively identified `X-Litellm-Api-Key` backed by an `env:` or `file:` secret reference. A static `Chatgpt-Account-Id` is forbidden. Preserve all existing reserved-header, duplicate-header and secret-resolution rules.
- Native requests require independently authenticated `X-Pokrov-Api-Key`, exactly one valid OAuth Bearer credential and exactly one nonempty, valid `Chatgpt-Account-Id`. The gateway credential and inbound corporate-key header never become upstream headers.
- Carry account identity only in request-owned state. Never mutate a shared `RouteResolution`, `ProviderRecord`, `HeaderMap`, upstream client or configuration to install request credentials.
- Preserve the existing route-selection precedence: normalized exact model, alias, longest wildcard prefix, bare wildcard. Check endpoint compatibility **after selecting the winning route**. A mismatched or unavailable winning route must not fall through to a less-specific route.
- Preserve `/v1/chat/completions`, `/v1/responses`, `/v1/models`, MCP, BYOK, static-provider and legacy stream behavior when the new fields are absent. A newly configured Codex-only provider must not be advertised as a legacy Chat-capable model.
- Native input enforcement is mandatory, including when output sanitization is disabled. A missing evaluator fails closed. Preserve the existing profile resolution order and Block accounting. Do not silently restore original tool definitions over policy results.
- JSON and SSE output processing order is always **credential scrub → output policy when enabled → permitted restoration → emission**. No second minting pass, Chat conversion, synthetic successful completion or untrusted fallback.
- The effective stream cap is `llm.defaults.stream_sanitization_max_buffer_bytes`, default `1_048_576`, validated range `1_024..=16_777_216`. Preserve the existing `FrameReader` cumulative upstream-byte interpretation. Bound additional pending event, text, tool and rendered-output state as well.
- Use the existing provider retry budget only before a successful upstream response has been handed to the native body processor. Never restart a JSON read or SSE stream after that handoff. Preserve redirect rejection and TLS verification.
- Preserve upstream HTTP 401, 403 and 429 for native requests using safe structured error bodies so CPA can distinguish account failures and throttling. Do not change legacy error mapping.
- Emit exactly one metadata-only terminal LLM audit result for each native request, including validation failures, policy blocks, transport errors, normal completion, upstream failure and cancellation. Auth-stage and rate-limit events remain separate, nonterminal observations. Never include OAuth, account IDs, gateway/corporate keys, request/response values, tool arguments, provider-controlled diagnostic text or raw SSE in audit, logs or payload traces.
- Explicitly suppress both `llm_payload_trace` directions for the entire native exchange, even when the existing feature and sink are active.

### Implementation discipline

- Keep configuration in `pokrov-config`, HTTP/authentication in `pokrov-api`, routing/dispatch/native protocol handling in `pokrov-proxy-llm`, and detection/transform/restoration primitives in `pokrov-core`. Use `pokrov-metrics` only for existing metric hooks and bounded route labels.
- No new crates, Cargo dependencies, dependency features, configuration languages, provider registries, persistent state, detached stream producers, broad header forwarding, MITM, CONNECT interception, custom CA deployment or trust-store modification.
- CPA plugin registration, header injection, OAuth refresh, retries across accounts and account balancing belong to the separate CPA repository. Do not implement them here.
- Use English comments and documentation, `///` on public items, and separate `//` lines above relevant code. Preserve local formatting; do not run `cargo fmt`.
- Keep changed source and test modules within the repository's 350–550-line ceiling. Several existing parents already exceed it. The file moves below are mechanical responsibility splits required when touching those parents, not permission to redesign unrelated behavior. Declare moved modules from their parents, preserve visibility and move their existing tests with them.
- No new dependencies are needed for testing. The repository uses local Axum and raw TCP mock providers, not Wiremock. Use synthetic credentials in tests. Production HTTPS validation stays strict; use direct, test-owned `AppState`/`ProviderRouteTable` construction for loopback HTTP mock transport and separately exercise the real configuration loader's HTTPS restrictions. Do not add a production localhost exception or TLS-verification bypass.
- Carry owned JSON through the evaluator and use its returned sanitized payload. Retain only the structural baseline needed for invariant checks. Avoid complete payload copies, repeated serialization, per-token evaluator calls and unbounded per-request maps.
- Every task must leave its affected crates compiling, including existing feature-gated test fixtures. Tests in each task are red/green instructions for the implementer, not claims that verification has already run. Register new test modules before running their filters; zero matching tests is not a pass.
- Run focused checks from the workspace root. Existing CI remains responsible for `cargo build`, `cargo test` and `cargo build --locked -p pokrov-runtime`. Do not run full-workspace checks as intermediate task gates.
- Do not persist partial deployment configurations or enable the new mode in the shipped example by default.

### Release blockers and explicit decisions

| Priority | Condition | Impact and resolution |
|---|---|---|
| P0 | Corporate LiteLLM native compatibility is not established by this repository. | Before production rollout, exercise the actual `/responses`, `/responses/compact`, native SSE and OAuth/account/corporate-header contract in Task 12. Chat conversion is not a workaround. |
| P0 | The external CPA plugin must supply an independent gateway key and matching OAuth/account pair. | The user-owned CPA deployment must have the registration and injection fixes and two test accounts for Task 12. This blocks real-chain acceptance, not Pokrov implementation. |
| P0 | Current detector profiles may include unbounded expressions, arbitrary custom regexes and NER; there is no existing general safe-prefix proof API. | Do not assume a fixed character window is sufficient. Task 7 uses exact bounded holdback for known credentials and reversible markers, and complete logical-field enforcement whenever the active output policy cannot prove a safe prefix. This is the conservative option explicitly permitted by spec §9. |
| P1 | The ≤50 ms P95 overhead and production sizing are unverified. | Task 12 measures proxy overhead separately from generation and validates the configured cap and timeout with representative tools and long responses. A failing measurement is not a release pass. |

No additional deployment mode or user decision is required to begin the repository work.

## Review Focus

| Priority | Main failure to exclude | Owning proof |
|---|---|---|
| P0 | Global static mode drops OAuth or global passthrough rejects a valid static-provider request | Tasks 1–2: `codex_config`, `provider_auth_override`, mixed-mode integration |
| P0 | OAuth reaches an ordinary provider, gateway key reaches LiteLLM, or account pairs cross concurrent requests | Tasks 2, 3, 10–11: endpoint isolation, captured header cardinality and concurrent account tests |
| P0 | Invalid/unresolved corporate credentials fall back to another provider | Tasks 1–3, 11: secret validation, unavailable winning route, zero alternate requests |
| P0 | Native request conversion drops tools, reasoning or call history; policy-modified structural fields are silently repaired | Tasks 5–6: structural envelope, argument and guard tests |
| P0 | Output policy or credential scrub is bypassed in JSON, deltas, done events or terminal snapshots | Tasks 6–9, 11: split secrets, repeated hostile fields, enabled/disabled output policy |
| P0 | Interleaved text/reasoning or parallel tool calls share state; executable arguments escape before approval | Tasks 7–9: every split point, interleaved identities and complete-call consistency |
| P0 | Late block, malformed frame, cancellation or upstream disconnect becomes success or causes another request | Tasks 4, 9, 11: bounded terminal events, source polling/drop instrumentation, attempt counts |
| P0 | Request content or account credentials enter logs or the payload trace sink | Tasks 3–4, 10–11: sentinel capture, feature-enabled trace sink and exactly-one terminal result |
| P1 | Legacy API, routing, policy, audit and BYOK behavior regresses | Tasks 2, 4, 10–12: named existing compatibility tests |
| P1 | Default caps or sanitization overhead make native Codex unusable | Task 12: release-mode overhead fixture and real-chain acceptance |

### Task 1: Add provider-scoped authentication and native configuration validation

**Priority:** P0 — The credential and endpoint contract must be representable and validated before a native provider can be used.

**Depends on:** None

**Files:**
- Modify: `crates/pokrov-config/src/model/llm.rs`
- Modify: `crates/pokrov-config/src/loader.rs`
- Modify: `crates/pokrov-config/src/validate.rs`
- Create: `crates/pokrov-config/src/validate/llm.rs`
- Create: `crates/pokrov-config/src/validate/mcp.rs`
- Create: `crates/pokrov-config/src/validate/prompt_injection.rs`
- Test: `crates/pokrov-config/src/validate_tests.rs`
- Create/test: `crates/pokrov-config/src/validate/llm_tests.rs`
- Create/test: `crates/pokrov-config/src/validate/identity_tests.rs`
- Create/test: `crates/pokrov-config/src/validate/codex_tests.rs`
- Modify fixtures: `crates/pokrov-config/src/validate/guards_tests.rs`
- Modify fixtures: `crates/pokrov-proxy-llm/src/routing.rs`, `crates/pokrov-proxy-llm/src/routing/guards.rs`
- Modify fixtures: `crates/pokrov-proxy-llm/src/handler/input_policy_tests.rs`, `crates/pokrov-proxy-llm/src/handler/streaming/sanitized/tests.rs`
- Modify fixtures: `crates/pokrov-proxy-llm/src/handler/streaming/trace_tests.rs`, `crates/pokrov-proxy-llm/src/handler/streaming/prompt_guard_trace_tests.rs`
- Create/test: `crates/pokrov-proxy-llm/src/handler/streaming/trace_tests/credentials.rs`
- Create/test: `crates/pokrov-proxy-llm/src/handler/streaming/prompt_guard_trace_tests/provider.rs`
- Create/test: `crates/pokrov-proxy-llm/src/routing/tests.rs`
- Modify: `crates/pokrov-runtime/src/bootstrap.rs`
- Create: `crates/pokrov-runtime/src/bootstrap/tls.rs`, `crates/pokrov-runtime/src/bootstrap/llm.rs`, `crates/pokrov-runtime/src/bootstrap/mcp.rs`, `crates/pokrov-runtime/src/bootstrap/ner.rs`
- Create/test: `crates/pokrov-runtime/src/bootstrap/tests.rs`

**Interfaces:**
- Consumes: `pokrov_config::model::{LlmProviderConfig, LlmProviderAuthConfig, ProviderHeaders, RuntimeConfig, SecretRef}`, `pokrov_config::{UpstreamAuthMode, GatewayAuthMode}`, `load_runtime_config(path: impl AsRef<Path>) -> Result<RuntimeConfig, ConfigError>`, `validate_runtime_config(config: &RuntimeConfig, path: &Path) -> Result<(), ConfigError>`.
- Produces: `LlmProviderConfig::codex_passthrough: bool` and `LlmProviderConfig::upstream_auth_mode: Option<UpstreamAuthMode>`, both `#[serde(default)]`.
- Produces: `LlmProviderConfig::effective_upstream_auth_mode(&self, global: UpstreamAuthMode) -> UpstreamAuthMode` and `LlmProviderConfig::default_upstream_path(&self) -> &'static str`.
- Produces: `validate_llm(config: Option<&LlmConfig>, auth: &AuthConfig, issues: &mut Vec<ValidationIssue>)` and provider validation with access to the effective auth mode. The public loader and validator signatures remain unchanged.

- [ ] Step 1: Add `codex_config_defaults_and_provider_override` to the loader tests. Load a mixed provider configuration with global `static`, native provider `upstream_auth_mode: passthrough`, and an ordinary provider without either new key. Assert native `/responses`, legacy `/chat/completions`, explicit valid path preservation, and `None` for the inherited override.
- [ ] Step 2: Add `codex_config_rejects_unsafe_provider_settings` and `codex_config_preserves_header_and_gateway_rules` under `validate/codex_tests.rs`, using the existing `valid_config()` and `valid_llm_config()` fixtures. Cover HTTP, empty HTTPS authority, effective static mode, static API key, absent/plaintext corporate header, forbidden static account header, attempted static gateway-key header, case-insensitive duplicates, reserved headers, invalid normalized paths and an invalid mode value. Assert safe field-specific errors, never secret material.
- [ ] Step 3: Add positive cases for inherited global passthrough, explicit provider passthrough under global static, provider static under global passthrough, mixed header spelling, `env:` and `file:` references, and a legacy header-only provider.
- [ ] Step 4: Run `cargo test -p pokrov-config codex_config` → expected FAIL because the provider fields do not exist, the omitted native path resolves to Chat, and native-specific invalid configurations currently pass.
- [ ] Step 5: Add the two provider fields beside `upstream_path` in `model/llm.rs`, importing the existing `UpstreamAuthMode`. Implement the effective-mode and default-path methods; reuse them from `apply_llm_defaults` rather than maintaining independent native-default logic.
- [ ] Step 6: Move existing LLM, MCP and prompt-injection validation functions into their named child modules without changing their existing behavior. Keep the shared `is_valid_provider_base_url` helper accessible to both LLM and MCP validation. Pass `&config.auth` from `validate_runtime_config` to LLM validation.
- [ ] Step 7: Validate native providers using their effective auth mode, HTTPS URL with a nonempty authority and no embedded credentials, query or fragment, normalized path, absent static API key, exactly one configuration-owned corporate header and no static account/gateway header. Keep the existing 13 reserved-header names, 100–600,000 ms timeout range, retry budget `0..=3` and ordinary-provider behavior unchanged. Do not restrict explicit valid provider paths to a single literal.
- [ ] Step 8: Extend the existing gateway-safety checks to account for enabled provider passthrough overrides without removing global passthrough protections used by other endpoints. Require API-key gateway mode and configured gateway bindings for enabled native routes; they cannot authenticate through a bearer-only or mTLS-only gateway. Preserve the existing global `allow_single_bearer_passthrough` validation and never apply that opt-in to native requests.
- [ ] Step 9: Update every existing `LlmProviderConfig` literal in the listed fixtures with `codex_passthrough: false` and `upstream_auth_mode: None`. Move the existing routing tests, trace credential tests and raw trace-provider fixture to the listed test children. Split `validate_tests.rs` into LLM/identity test groups while preserving shared fixture access.
- [ ] Step 10: Move the existing runtime TLS helpers, LLM handler/provider-secret/trace construction, MCP construction, feature-gated NER initialization and bootstrap tests into the named `bootstrap/` children. Keep `spawn_runtime_for_tests`, the runtime lifecycle, public bootstrap types and all secret-resolution behavior unchanged. Update the two existing runtime provider literals in the moved tests. Preserve feature guards and existing `guard_approval` calls.
- [ ] Step 11: Run `cargo test -p pokrov-config codex_config` → expected PASS.
- [ ] Step 12: Run `cargo test -p pokrov-config passthrough` and `cargo test -p pokrov-config llm_provider` → expected PASS, including the existing reserved-header and gateway safety cases.
- [ ] Step 13: Run `cargo test -p pokrov-runtime provider_` and `cargo test -p pokrov-proxy-llm --features llm_payload_trace prompt_guard_trace` → expected PASS with the migrated literals and feature-gated modules.

**Acceptance:** Existing YAML retains its previous defaults. A mixed installation can represent an explicitly native passthrough provider without changing global static authentication. Unsafe native configurations fail at startup with value-free diagnostics. All affected existing fixture constructors compile. Do not deploy the opt-in configuration independently of Task 2's route isolation.

### Task 2: Isolate native routing and honor effective provider authentication

**Priority:** P0 — A gateway that chooses credentials using only the global mode could either drop the OAuth token or forward a client credential to the wrong upstream.

**Depends on:** Task 1

**Files:**
- Modify: `crates/pokrov-proxy-llm/src/routing.rs`
- Modify: `crates/pokrov-proxy-llm/src/routing/build.rs`
- Modify: `crates/pokrov-proxy-llm/src/types.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/mod.rs`
- Modify: `crates/pokrov-proxy-llm/src/upstream.rs`
- Create: `crates/pokrov-proxy-llm/src/upstream/json.rs`, `crates/pokrov-proxy-llm/src/upstream/live.rs`, `crates/pokrov-proxy-llm/src/upstream/diagnostics.rs`
- Create/test: `crates/pokrov-proxy-llm/src/upstream/tests.rs`
- Modify fixtures: `crates/pokrov-proxy-llm/src/handler/streaming/trace_tests.rs`
- Modify: `crates/pokrov-api/src/handlers/request_context.rs`
- Modify: `crates/pokrov-api/src/handlers/chat_completions.rs`
- Modify: `crates/pokrov-api/src/handlers/responses.rs`
- Test: `crates/pokrov-proxy-llm/src/routing/tests.rs`
- Create/test: `crates/pokrov-proxy-llm/src/routing/codex_tests.rs`
- Modify: `tests/integration.rs`
- Create/test: `tests/integration/provider_auth_override.rs`

**Interfaces:**
- Consumes: Task 1's provider methods and the existing `ProviderRouteTable::from_config`, `resolve`, `select_upstream_credential`, `resolve_request_context`.
- Produces: `ProviderRecord` and `RouteResolution` fields `codex_passthrough: bool` and `upstream_auth_mode: Option<UpstreamAuthMode>`.
- Produces: `RouteResolution::effective_auth_mode(&self, global: UpstreamAuthMode) -> UpstreamAuthMode`.
- Produces: `ProviderRouteTable::resolve_codex(&self, request_id: &str, model: &str) -> Result<RouteResolution, LLMProxyError>`. Existing `resolve` remains the ordinary endpoint entrypoint.
- Produces: `LLMProxyHandler::upstream_auth_mode_for_model(&self, model: &str, global: UpstreamAuthMode) -> UpstreamAuthMode`, backed by the same borrowed winning-route lookup as dispatch.
- Produces: `UpstreamCredentialRequirement::RequiredFor(UpstreamAuthMode)` in addition to the existing `Required` and `Optional` variants. Existing MCP and model-discovery callers retain their original semantics.

- [ ] Step 1: Add `codex_routing_isolates_exact_alias_and_wildcard`, `codex_routing_never_falls_through_a_mismatch`, `codex_routing_unresolved_headers_are_unavailable` and `provider_auth_override_selects_only_the_effective_credential`. Build mixed route tables using `LlmConfig` directly. Assert canonical alias resolution, case-preserving wildcard forwarding, native path fallback, endpoint mismatch rejection, no alternate route, and correct `Config` versus `Request` origin.
- [ ] Step 2: Add `provider_auth_override_mixed_modes_use_independent_credentials` to the root integration target. Use the existing local mock-provider helpers and real `spawn_runtime_for_tests` with ordinary HTTP providers: global static/provider passthrough and global passthrough/provider static, on both ordinary LLM endpoints. Verify captured bearer values, gateway authentication and missing-credential status.
- [ ] Step 3: Run `cargo test -p pokrov-proxy-llm codex_routing` and `cargo test -p pokrov --test integration provider_auth_override` → expected FAIL because routes are not capability-isolated and API credential extraction still follows the global setting.
- [ ] Step 4: Propagate both new fields in `build_provider_map` and `provider_resolution`. Use the shared default path when `upstream_path` is absent, including direct route-table construction. Retain existing static-header completeness and sensitivity checks, readiness rules and unusable-provider behavior.
- [ ] Step 5: Extract one private borrowed route-match helper in `routing.rs`, returning the existing exact/alias record or winning wildcard record without copying credentials. Use it for ordinary resolution, native resolution and the API's effective-mode lookup. Preserve exact/alias precedence and the existing longest-prefix ordering. Return `model_not_routed` for incompatible winners and unknown native models, and `route_unavailable` for unusable eligible winners. Never retry resolution on another provider. Use a fixed safe model label for unmatched native errors.
- [ ] Step 6: In `routing/build.rs`, exclude native-only canonical and alias entries from the legacy model catalog without removing their routing records or disabling readiness for usable native-only installations.
- [ ] Step 7: Make `select_upstream_credential(mode, route, request_credential)` use the effective route mode. In `handle_chat_completion_for_endpoint`, resolve the effective mode once after the route is selected and use it for the missing-credential check, auth metadata, terminal audit and JSON/stream dispatch. Static mode must ignore an inbound provider token; passthrough mode must never fall back to a configured API key.
- [ ] Step 8: Extend `resolve_request_context` to derive `mode_label` and upstream credential extraction from `RequiredFor(mode)` when supplied. In ordinary Chat and Responses handlers, derive the mode from the same route match using the raw string `model` before credential extraction. On no model, unavailable handler or no applicable match retain the global mode and existing error ordering. Keep the gateway validation, identity bindings, rate checks and actual dispatch-time routing authoritative. Avoid resolving/copying a full credential-bearing `RouteResolution` solely to inspect its mode.
- [ ] Step 9: Update all existing `RouteResolution` literals in `routing/tests.rs`, `upstream.rs` and `handler/streaming/trace_tests.rs`. Split the existing upstream JSON and stream execution methods, error-summary helpers and test module into the listed children without changing their public signatures, trace ordering, retry or redirect behavior.
- [ ] Step 10: Run `cargo test -p pokrov-proxy-llm codex_routing`, `cargo test -p pokrov-proxy-llm provider_auth_override` and `cargo test -p pokrov --test integration provider_auth_override` → expected PASS.
- [ ] Step 11: Run `cargo test -p pokrov-proxy-llm routing::`, `cargo test -p pokrov --test integration llm_proxy_byok_passthrough`, `cargo test -p pokrov --test integration responses_passthrough_single_bearer_path` and `cargo test -p pokrov --test integration llm_proxy_unavailable_provider_routing_path` → expected PASS.
- [ ] Step 12: Run `cargo test -p pokrov-proxy-llm --features llm_payload_trace trace_tests` → expected PASS with the updated route literals and unchanged legacy tracing expectations.

**Acceptance:** Credentials are selected from the winning provider's effective auth mode before dispatch. Ordinary endpoints never reach native-only providers, and native resolution never selects ordinary providers. Existing configurations, legacy routing and BYOK checks retain their behavior.

### Task 3: Implement native upstream submission without payload tracing

**Priority:** P0 — The native exchange requires a request-scoped account header, strict credential separation, independent upstream paths and sanitized error handling.

**Depends on:** Task 2

**Files:**
- Modify: `crates/pokrov-proxy-llm/src/types.rs`
- Modify: `crates/pokrov-proxy-llm/src/upstream.rs`
- Create: `crates/pokrov-proxy-llm/src/upstream/codex.rs`
- Modify: `crates/pokrov-proxy-llm/src/redaction.rs`
- Create/test: `crates/pokrov-proxy-llm/src/upstream/codex_tests.rs`
- Test: `crates/pokrov-proxy-llm/src/redaction/tests.rs`

**Interfaces:**
- Consumes: `UpstreamClient`, `RouteResolution`, `UpstreamStreamResponse`, `build_endpoint`, `apply_static_upstream_headers`, `reject_upstream_redirect`, `should_retry_status`, `compute_retry_delay`, `map_upstream_status_error`, `map_upstream_transport_error`.
- Produces: public `CodexEndpoint { Responses, Compact }` with `path(self) -> &'static str` and `upstream_path<'a>(self, configured: &'a str) -> Cow<'a, str>`.
- Produces: public non-`Debug`, non-`Serialize` `CodexCredentials { bearer: String, account_id: HeaderValue }`, constructed through `CodexCredentials::new(bearer: String, account_id: HeaderValue) -> Self`, with crate-visible borrowed accessors. The account value is marked sensitive at construction.
- Produces: `UpstreamClient::execute_codex(&self, request_id: &str, route: &RouteResolution, endpoint: CodexEndpoint, payload: &Value, credentials: &CodexCredentials) -> Result<UpstreamStreamResponse, LLMProxyError>` as a crate-visible async method. Both JSON and SSE consume the successful response body through their own native processors.
- Produces: `SecretScrubber::for_codex(route: &RouteResolution, credentials: &CodexCredentials) -> Self`.

- [ ] Step 1: Add `codex_dispatch_captures_native_path_and_exact_headers`, `codex_dispatch_compact_preserves_base_prefix`, `codex_dispatch_rejects_redirect_without_following`, `codex_dispatch_preserves_account_error_status` and `codex_dispatch_retries_only_before_body_handoff`. Use the existing raw TCP provider pattern from upstream tests with finite, scripted responses and synthetic credentials.
- [ ] Step 2: Assert captured requests contain exactly one OAuth Authorization, exactly one matching account ID, exactly one configured corporate header and the configured static extras. Assert no gateway credential, no target derived from client headers, no incoming corporate-key substitution and no shared-route mutation after two different requests.
- [ ] Step 3: Add a feature-gated `codex_dispatch_never_emits_request_payload_trace` with a real `LlmPayloadTraceSink` and a traceable ordinary-provider control. Add a redaction test for JSON-escaped OAuth, account and configuration-owned header values, including values overlapping other secrets.
- [ ] Step 4: Run `cargo test -p pokrov-proxy-llm codex_dispatch` and `cargo test -p pokrov-proxy-llm --features llm_payload_trace codex_dispatch` → expected FAIL because the native endpoint, credentials and execution method do not exist.
- [ ] Step 5: Implement `CodexEndpoint` with the two exact inbound paths and borrowed normal/owned compact upstream-path composition. Never derive an upstream URL from the client's URI or body. Build the target with the existing base/path helper.
- [ ] Step 6: Implement `execute_codex` using `self.client`, the resolved timeout, the validated request bearer, existing sensitive static headers and the single request-owned account header. Do not use the legacy `upstream_credential.or(route.api_key.as_deref())` fallback, bulk-copy client headers, invoke guard dispatch or invoke any trace sink.
- [ ] Step 7: Reuse the existing retry-status and bounded-delay rules for eligible pre-handoff status/connect/timeout failures. Reject every redirect without consuming its body or following `Location`. Preserve upstream status in `LLMProxyError`, discard provider error bodies and never log provider response headers, error-source chains or payload text. Return a successful response immediately without consuming its body.
- [ ] Step 8: Build one native scrubber from configuration-owned header values, OAuth and account ID. Preserve legacy scrubber behavior. Native handling must not inadvertently omit a nonempty sensitive credential merely because the legacy scrubber ignores short values; implement the native constructor with the appropriate exact-match minimum and test it separately.
- [ ] Step 9: Run `cargo test -p pokrov-proxy-llm codex_dispatch`, `cargo test -p pokrov-proxy-llm --features llm_payload_trace codex_dispatch` and `cargo test -p pokrov-proxy-llm codex_scrubber` → expected PASS.
- [ ] Step 10: Run `cargo test -p pokrov --test integration llm_proxy_redirect_hardening_path` and `cargo test -p pokrov --test integration llm_proxy_provider_headers_path` → expected PASS.

**Acceptance:** The native transport sends only the selected account's credentials and configuration-owned headers to the configured path. Redirects fail closed, status metadata survives safely, and no new request is made after handoff. Native request tracing is absent even with an active sink.

### Task 4: Establish single-owner terminal audit and cancellation accounting

**Priority:** P0 — Live body delivery outlives the HTTP handler. Emitting successful completion on HTTP 200 would lose late failures, while independent API and stream emitters would double-count.

**Depends on:** Task 3

**Files:**
- Modify: `crates/pokrov-proxy-llm/src/handler/mod.rs`
- Create: `crates/pokrov-proxy-llm/src/handler/codex.rs`
- Create: `crates/pokrov-proxy-llm/src/handler/codex/audit.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/streaming.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/streaming/passthrough.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/streaming/passthrough/audit.rs`
- Test: `crates/pokrov-proxy-llm/src/handler/streaming/passthrough/audit/tests.rs`
- Create/test: `crates/pokrov-proxy-llm/src/handler/codex/audit_tests.rs`

**Interfaces:**
- Consumes: existing `StreamAuditContext`, `StreamEnd`, `LLMAuditEvent::emit_with_terminal_outcome`, `RehydrateReport`, `SharedRuntimeMetricsHooks`, `CodexEndpoint`.
- Produces: public `handler::codex::CodexAudit`, an owned, non-cloneable native request guard around the existing terminal accounting implementation.
- Produces: `CodexAudit::new(request_id: String, endpoint: CodexEndpoint, metrics: SharedRuntimeMetricsHooks) -> Self`, `bind_request(&mut self, profile_id: &str, stream: bool, estimated_units: u32)`, `reject(&mut self, code: &'static str)` and crate-visible `bind_route(&mut self, route: &RouteResolution)`, `observe_input(&mut self, action: PolicyAction, hits: u32, spans: u32)`, `observe_policy(&mut self, action: PolicyAction, hits: u32)`, `observe_restoration(&mut self, report: RehydrateReport)`, `set_upstream_status(&mut self, status: u16)`, `finish(&mut self, outcome: StreamEnd)`.
- Produces: bounded native terminal distinctions for pre-dispatch rejection, input policy block, upstream HTTP failure, provider-native `failed`/`incomplete`, normal completion and the existing streaming failure/cancellation classes. No change to public serialized `LLMAuditEvent` fields.

- [ ] Step 1: Add `codex_audit_finishes_once_on_json_and_stream`, `codex_audit_drop_before_dispatch_or_first_poll`, `codex_audit_late_block_preserves_totals`, and `codex_audit_provider_failure_is_not_policy_block`. Use the existing test-only audit sender and `RuntimeMetricsRegistry::snapshot()` pattern.
- [ ] Step 2: Assert that repeated `finish`, subsequent drop and repeated restoration snapshots produce exactly one terminal event and one set of terminal counters. Verify JSON `stream: false`, stream `stream: true`, request-origin credentials, upstream-status accounting, blocked versus errored distinctions and stable bounded reasons.
- [ ] Step 3: Run `cargo test -p pokrov-proxy-llm codex_audit` → expected FAIL because native audit ownership and native terminal distinctions do not exist.
- [ ] Step 4: Make the existing stream audit context accessible to the handler's native child through narrow module visibility. Preserve existing constructor signatures and legacy defaults. Add a native construction path with mutable request metadata and the correct stream flag instead of hard-coding `stream: true` for native JSON.
- [ ] Step 5: Implement `CodexAudit` using that context. Begin with fixed safe unresolved labels, `passthrough` mode and request credential origin. Bind only the resolved configured model or configured wildcard pattern; do not store unmatched user model strings, tool identifiers, headers or payloads. Validate `reject`'s code through a fixed mapping rather than storing arbitrary messages.
- [ ] Step 6: Add distinct bounded outcomes for input block, rejected request, upstream rejection, native failed and incomplete results. Keep `blocked` and policy-action metrics reserved for actual policy blocks. Preserve existing `StreamEnd::PolicyBlocked` semantics for live output and the existing idempotent `Drop` fallback for cancellation.
- [ ] Step 7: Ensure the same owned guard is passed from API preflight to proxy dispatch, then either finished by the JSON handler or moved into the live stream state. Never transfer it into a detached blocking worker or create a second audit guard after successful upstream headers.
- [ ] Step 8: Run `cargo test -p pokrov-proxy-llm codex_audit` and `cargo test -p pokrov-proxy-llm passthrough::audit::tests` → expected PASS, including the existing public-layout, drop and restoration-counter tests.

**Acceptance:** A single request-owned audit guard covers the native request lifecycle and can outlive the handler without recording secrets or fabricating successful completion. Legacy serialized audit and metrics behavior remains unchanged.

### Task 5: Validate and sanitize native request envelopes and structured arguments

**Priority:** P0 — Converting native input to Chat or restoring the original tool definitions would either discard Codex capabilities or bypass enforcement.

**Depends on:** Task 4

**Files:**
- Modify: `crates/pokrov-proxy-llm/src/handler/codex.rs`
- Create: `crates/pokrov-proxy-llm/src/handler/codex/input.rs`
- Create: `crates/pokrov-proxy-llm/src/handler/codex/structure.rs`
- Create/test: `crates/pokrov-proxy-llm/src/handler/codex/input_tests.rs`
- Create/test: `crates/pokrov-proxy-llm/src/handler/codex/structure_tests.rs`

**Interfaces:**
- Consumes: `ProviderRouteTable::resolve_codex`, `resolve_profile_id`, `SanitizationEngine::evaluate_with_rehydration`, `EvaluateRequest`, `EvaluationMode::Enforce`, `PathClass::Llm`, `RehydrationMap`, `CodexAudit`.
- Produces: `NativeEnvelope { model: String, stream: bool, payload: Value }` with `NativeEnvelope::parse(request_id: &str, endpoint: CodexEndpoint, payload: Value) -> Result<Self, LLMProxyError>`.
- Produces: `PreparedCodexRequest { route: RouteResolution, profile_id: String, stream: bool, payload: Value, rehydration: RehydrationMap }`.
- Produces: `LLMProxyHandler::prepare_codex(&self, request_id: &str, endpoint: CodexEndpoint, payload: Value, gateway_profile: &str, global_mode: UpstreamAuthMode, audit: &mut CodexAudit) -> Result<PreparedCodexRequest, LLMProxyError>`.
- Produces: native-only `StructuralFields::capture(payload: &Value) -> Self`, `unchanged(&self, payload: &Value) -> bool`, and `ArgumentSlots::decode(payload: &mut Value) -> Result<Self, NativeShapeError>`, `encode(self, payload: &mut Value) -> Result<(), NativeShapeError>`. `NativeShapeError` contains only bounded cause variants, not JSON excerpts.

- [ ] Step 1: Add `codex_input_preserves_native_envelope` containing `instructions`, string and item-array input, tool definitions and schemas, `tool_choice`, reasoning, include, metadata, previous response references, normal messages, a prior function call and a function-call output. Assert no `messages` conversion, intact non-sensitive fields and canonical model forwarding.
- [ ] Step 2: Add `codex_input_enforces_nested_argument_strings` using escaped quotes, Unicode, arrays, nested objects, numbers and booleans inside a JSON-encoded function arguments string. Assert that the captured decoded result has sanitized string values, unchanged keys and non-string values, valid re-serialization and one request-scoped restoration map.
- [ ] Step 3: Add `codex_input_rejects_invalid_envelopes`, `codex_input_blocks_structural_mutation`, `codex_input_rejects_active_chat_guards` and `codex_input_requires_complete_enforcement`. Cover malformed JSON arguments, invalid model/input/stream/instructions shapes, compact streaming, missing evaluator, configured block, policy changes to model/call ID/tool name/type/role, inherited active guards, `guard_carrier: none` with an active plan, and a route-level `guards: []` override.
- [ ] Step 4: Run `cargo test -p pokrov-proxy-llm codex_input` → expected FAIL because native parsing and preparation are absent.
- [ ] Step 5: Implement envelope validation without constructing a Chat DTO. Require a JSON object and nonempty string model; support native string input and arrays of structured input items, validate provided `stream` as boolean and `instructions` as string/null. Preserve optional native fields rather than whitelisting and rebuilding the body. Treat compact as non-streaming and explicitly reject `stream: true`. Reject unsupported or ambiguous shapes before dispatch.
- [ ] Step 6: Resolve the native route and effective passthrough mode. Bind the audit route and the profile through the existing `resolve_profile_id` precedence, using only existing supported profile hints. Reject `route.guard_plan.is_some()` before evaluation/dispatch with a fixed unsupported-combination error; do not infer activation from the presence of guard definitions or carrier alone.
- [ ] Step 7: Decode recognized complete JSON-encoded `function_call.arguments` and nested supported function-tool argument locations into owned JSON at their original positions. Record the affected locations and the protocol-owned structural values before enforcement. Do not interpret arbitrary user strings, tool results, `input_text`, custom free-form tool input or schema examples as executable JSON arguments.
- [ ] Step 8: Evaluate the resulting native tree once using `evaluate_with_rehydration` with `EvaluationMode::Enforce`, `PathClass::Llm`, existing language/filter defaults and the bound profile. Consume `outcome.result.transform.sanitized_payload` and `outcome.rehydration`; record action, hits, transformations and tokenized spans. On `transform.blocked`, preserve existing 403 `policy_blocked` behavior and increment the evaluation-block metric exactly once. Fail closed on missing evaluator or missing required sanitized output.
- [ ] Step 9: Check the sanitized structural baseline before applying the legitimate canonical-model route substitution. Protect native protocol IDs, call IDs, event/item types, roles, tool names, tool selection and index identities; do not treat identically named free-form argument members as protocol fields. Reject policy conflicts instead of restoring unsafe original bytes. Preserve coalesced-hit coverage and existing Block semantics; do not reinterpret a fine-grained hit-cap notification as an independent policy decision.
- [ ] Step 10: Serialize only the decoded argument slots back to JSON strings using their sanitized contents. Do not call `normalize_responses_with_provenance`, `normalize_request`, `restore_tool_definitions`, `compose_chat_guards` or any Chat conversion function from this path.
- [ ] Step 11: Run `cargo test -p pokrov-proxy-llm codex_input` and `cargo test -p pokrov-proxy-llm codex_structure` → expected PASS.
- [ ] Step 12: Run `cargo test -p pokrov-proxy-llm input_policy_tests` and `cargo test -p pokrov --test integration responses_instruction_block_accounting` → expected PASS for the existing compatibility path.

**Acceptance:** Native requests retain their protocol structure and history, sensitive data is transformed structurally before forwarding, unsupported guard combinations fail explicitly, and blocked/invalid inputs generate no upstream request.

### Task 6: Process native JSON and compact responses end to end

**Priority:** P0 — Ordinary Responses and compact calls need a complete native path independent of streaming and Chat response mapping.

**Depends on:** Tasks 3, 4, 5

**Files:**
- Modify: `crates/pokrov-proxy-llm/src/handler/codex.rs`
- Create: `crates/pokrov-proxy-llm/src/handler/codex/output.rs`
- Create: `crates/pokrov-proxy-llm/src/handler/codex/json.rs`
- Create/test: `crates/pokrov-proxy-llm/src/handler/codex/json_tests.rs`
- Create/test: `crates/pokrov-proxy-llm/src/handler/codex/test_support.rs`

**Interfaces:**
- Consumes: `PreparedCodexRequest`, `CodexCredentials`, `CodexAudit`, `UpstreamClient::execute_codex`, Task 5's structural and argument helpers, `SecretScrubber::for_codex`, `SanitizationEngine::evaluate`, `rehydrate_text`, `RehydrateReport`.
- Produces: `NativeOutputPolicy { evaluator: Arc<SanitizationEngine>, request_id: String, profile_id: String, enabled: bool, scrubber: SecretScrubber, rehydration: RehydrationMap }`.
- Produces: `NativeOutputPolicy::process_value(&self, value: Value, output_budget: Option<usize>) -> Result<ApprovedNativeValue, NativeOutputFailure>`, with approved `value`, `final_action`, `rule_hits_total` and `RehydrateReport`, and bounded failure causes that retain completed policy totals.
- Produces: `LLMProxyHandler::handle_codex_json(&self, request_id: String, endpoint: CodexEndpoint, prepared: PreparedCodexRequest, credentials: CodexCredentials, audit: CodexAudit) -> Result<LLMProxyResponse, LLMProxyError>` as an async native child method.
- Produces: reusable test-only `native_handler(...)` and scripted upstream response helpers shared with Tasks 9 and 11; use synthetic route tables and the existing TCP fixture conventions.

- [ ] Step 1: Add `codex_json_preserves_native_and_compact_shapes`, `codex_json_scrubs_before_policy_and_restores_after`, `codex_json_disabled_output_still_scrubs_and_restores`, `codex_json_blocks_unsafe_repeated_fields` and `codex_json_preserves_upstream_account_failures`.
- [ ] Step 2: Assert a native response keeps `id`, `object`, `status`, `output`, usage, reasoning, function calls and compact-specific items. Assert absence of synthesized `choices`, Chat-to-Responses mapping or injected success metadata. Use a reversible input marker returned by the mock in ordinary text and escaped argument values; verify restoration is structurally valid and does not restore keys, identifiers or tool names.
- [ ] Step 3: Run `cargo test -p pokrov-proxy-llm codex_json` → expected FAIL because no native response processor exists.
- [ ] Step 4: Implement native output traversal with the same argument-slot decoding and structural checks as input. Scrub resolved static headers, OAuth and account identity on decoded JSON before policy. Reject credential/policy changes to protocol-owned structural fields instead of returning a corrupted identifier or tool contract.
- [ ] Step 5: If output sanitization is enabled, evaluate the complete output using the non-minting Enforce evaluator. For budgeted SSE callers use the existing `evaluate_with_output_budget` entrypoint and distinguish output-growth exhaustion from a policy block. If disabled, skip only output policy. Never restore an original value over policy-redacted content.
- [ ] Step 6: Restore permitted string leaves using the request map, excluding protocol identities and JSON keys. Restore decoded argument string values before serializing argument JSON. Aggregate restoration counters with saturation. Return only non-sensitive failure classifications for malformed, structurally conflicting or blocked upstream content.
- [ ] Step 7: Implement `handle_codex_json`: create the scrubber before relinquishing credentials, dispatch exactly once through `execute_codex`, record the upstream status, decode the successful JSON, validate the native response envelope for the selected operation, run `process_value` and finish the owned audit once. Preserve genuine native unsuccessful/incomplete metadata while withholding untrusted diagnostic content. Map transport/invalid JSON failures to bounded `LLMProxyError` values.
- [ ] Step 8: Return `LLMProxyResponse` with the successful upstream status and `LLMProxyBody::Json` containing the approved native envelope. Do not call `attach_pokrov_metadata`, `attach_request_id`, `map_chat_to_responses_envelope` or trace emission on successful native bodies; correlation is provided by the HTTP request-ID header.
- [ ] Step 9: Run `cargo test -p pokrov-proxy-llm codex_json` → expected PASS for normal, compact, output-on/off, malformed JSON, output block and provider-status cases.
- [ ] Step 10: Run `cargo test -p pokrov-proxy-llm --features llm_payload_trace codex_json` → expected PASS with an active trace sink producing no native payload records.

**Acceptance:** A direct proxy-handler request can reach the mock LiteLLM, retain native JSON or compact output, apply the correct policy order, restore permitted values, preserve safe error metadata and produce exactly one terminal audit.

### Task 7: Add bounded per-field native SSE text and reasoning processing

**Priority:** P0 — A per-event scanner or the existing single `CarryKey::ResponsesText` cannot protect split credentials, split reversible tokens or interleaved native content.

**Depends on:** Task 6

**Files:**
- Modify: `crates/pokrov-core/src/rehydrate/mod.rs`
- Create/test: `crates/pokrov-core/src/rehydrate/tests/native_prefix.rs`
- Modify: `crates/pokrov-core/src/rehydrate/tests.rs`
- Modify: `crates/pokrov-proxy-llm/src/redaction.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/codex.rs`
- Create: `crates/pokrov-proxy-llm/src/handler/codex/stream/mod.rs`
- Create: `crates/pokrov-proxy-llm/src/handler/codex/stream/frame.rs`
- Create: `crates/pokrov-proxy-llm/src/handler/codex/stream/text.rs`
- Create: `crates/pokrov-proxy-llm/src/handler/codex/stream/pending.rs`
- Create/test: `crates/pokrov-proxy-llm/src/handler/codex/stream/text_tests.rs`

**Interfaces:**
- Consumes: `FrameReader`, `SourceFrame`, `SourceFrameKind`, `NativeOutputPolicy`, existing core `holdback_index`, `rehydrate_text`, `RehydrateReport`.
- Produces: `RehydrationMap::safe_prefix_len(&self, pending: &str) -> usize`, a narrow public wrapper over the existing core holdback calculation. It returns a valid UTF-8 boundary and does not modify the map.
- Produces: `SecretScrubber::safe_prefix_len(&self, pending: &str) -> usize` for exact complete/partial secret matches, including overlapping secrets.
- Produces: `NativeFrame::parse(frame: SourceFrame) -> Result<Option<NativeFrame>, NativeStreamFailure>` and bounded `NativeFrame::encode(&self, max_bytes: usize) -> Result<Bytes, NativeStreamFailure>`.
- Produces: ordered `PendingEvents`, `TextKey { item_id: String, output_index: u64, content_index: u64, kind: TextKind }`, and request-owned `NativeTextState`. `TextKind` distinguishes output text, refusal, reasoning text and reasoning-summary text; use the corresponding summary index for summary events.
- Produces: `NativeTextState::accept(&mut self, frame: NativeFrame, pending: &mut PendingEvents, policy: &NativeOutputPolicy) -> Result<(), NativeStreamFailure>` and `finish_item(&mut self, item_id: &str, output_index: u64, pending: &mut PendingEvents, policy: &NativeOutputPolicy) -> Result<(), NativeStreamFailure>`.
- Produces: shared `NativeStreamFailure` with policy-block, invalid-frame, input-limit, evaluation-failure and transport-failure distinctions, carrying safe aggregate policy/restoration observations where needed.

- [ ] Step 1: Add `native_prefix_matches_existing_token_and_dictionary_holdback` in core. Split a known token, accepted abbreviation, substitution variant and multibyte surrounding text at every valid boundary. Assert that restored approved prefixes plus the final flush equal whole-field `rehydrate_text`, and an empty map introduces no holdback.
- [ ] Step 2: Add `codex_text_interleaves_items_and_reasoning`, `codex_text_scrubs_every_secret_split`, `codex_text_holds_unproven_policy_context`, `codex_text_rechecks_full_done_values` and `codex_text_preserves_order_and_bounds_pending_state`. Include independent items with equal content indices, distinct content indexes for one item, identical fragment prefixes, escaped Unicode, secret/marker overlap, an unbounded cross-delta block pattern and an unexpected terminal value.
- [ ] Step 3: Run `cargo test -p pokrov-core native_prefix` and `cargo test -p pokrov-proxy-llm codex_text` → expected FAIL because native per-field holdback and event processing are unavailable.
- [ ] Step 4: Expose the core safe-prefix wrapper without changing existing `CarryKey`, `EventRehydrator`, Chat stream rehydration or buffered compatibility behavior. Keep native field identity and carry ownership in the LLM proxy, so the existing single compatibility carry remains isolated.
- [ ] Step 5: Implement the scrubber safe-prefix calculation using the existing longest-first exact secret set. Withhold a suffix that can extend to a secret, including a complete shorter match that may extend to a longer match. Do not split UTF-8 or allow a full match spanning the emission boundary. Process credential holdback before computing restoration holdback on approved, scrubbed text.
- [ ] Step 6: Parse complete SSE frames with LF, CRLF and CR delimiters and initial BOM handling. Join valid SSE `data:` continuation lines consistently, parse a JSON event object, validate the optional event name against the object's type, and retain necessary ordering metadata. Do not forward raw comments, unknown control lines or unvalidated `data:` bytes. Ignore harmless control-only frames. Treat malformed application data and unterminated application tails as controlled failures.
- [ ] Step 7: Implement aggregate bounded pending-event state. Assign monotonically ordered internal slots to source events; release only contiguous approved slots. Preserve event type, identity and source order even when one logical field is pending. Charge retained frame/field bytes and cap rendered output using the existing live-policy staging convention (`admitted bytes × 8 + 64 KiB`, checked arithmetic), not an unlimited output `String`.
- [ ] Step 8: For output-policy-disabled text, emit safe text prefixes as soon as possible, retaining only unresolved credential and restoration suffixes per `TextKey`. For output-policy-enabled text, use a proven bounded window where the applicable operation provides one. The current general evaluator exposes no safe arbitrary-regex prefix guarantee, so accumulate the affected logical field up to its text/part/item completion and evaluate the complete joined value once. Never use a guessed window or silently downgrade to per-event detection.
- [ ] Step 9: Reassign approved text to the original ordered delta slots without changing the reconstructed text, event identities or order. Empty earlier delta contents are permitted when a rewrite spans multiple source deltas; the approved value must appear exactly once in the reconstructed delta stream. Flush a completed field independently of overall response completion. Separately approve full repeated text in `.done` and other enclosing representations before release.
- [ ] Step 10: Reject missing/ambiguous field identity, conflicting item/index relationships and overflow rather than joining unrelated fields, evicting unchecked carries or emitting an unsafe suffix. Preserve compatible reasoning and summary event families without converting them into output-text events.
- [ ] Step 11: Run `cargo test -p pokrov-core native_prefix` and `cargo test -p pokrov-proxy-llm codex_text` → expected PASS.
- [ ] Step 12: Run `cargo test -p pokrov-core rehydrate::sse::chat_text` and `cargo test -p pokrov-proxy-llm stream::frames` → expected PASS without changing compatibility carry behavior.

**Acceptance:** Native content and reasoning retain independent state across arbitrary transport/event splits, known credentials and tokens cannot leak through split boundaries, and enabled output policy never releases an unproven prefix. Approved independent events and complete fields can reach the client before upstream completion.

### Task 8: Buffer and consistently rewrite parallel native function calls

**Priority:** P0 — Function arguments are executable content; forwarding partially checked fragments or unsafe terminal copies defeats the entire native policy boundary.

**Depends on:** Task 7

**Files:**
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/stream/mod.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/stream/pending.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/structure.rs`
- Create: `crates/pokrov-proxy-llm/src/handler/codex/stream/arguments.rs`
- Create/test: `crates/pokrov-proxy-llm/src/handler/codex/stream/arguments_tests.rs`

**Interfaces:**
- Consumes: `NativeFrame`, `PendingEvents`, `NativeOutputPolicy::process_value`, `ArgumentSlots`, `StructuralFields`, `NativeStreamFailure`.
- Produces: `CallKey { item_id: String, output_index: u64 }`, `NativeArguments`, and an approved-call record containing the validated call identity, approved serialized arguments and bounded consistency state.
- Produces: `NativeArguments::accept(&mut self, frame: NativeFrame, pending: &mut PendingEvents, policy: &NativeOutputPolicy) -> Result<(), NativeStreamFailure>`.
- Produces: `NativeArguments::rewrite_item(&mut self, item: &mut Value, output_index: u64, policy: &NativeOutputPolicy) -> Result<(), NativeStreamFailure>` and `finish(&self) -> Result<(), NativeStreamFailure>`.

- [ ] Step 1: Add `codex_arguments_wait_for_complete_json`, `codex_arguments_parallel_calls_do_not_mix`, `codex_arguments_restore_only_string_values`, `codex_arguments_rewrite_every_representation` and `codex_arguments_reject_conflicts_and_overflow`.
- [ ] Step 2: Feed two interleaved function calls containing split JSON escapes, quoted reversible tokens, arrays, nested objects, numbers, booleans and literal token-like keys. Include `response.output_item.added`, argument deltas, `response.function_call_arguments.done`, `response.output_item.done` and a `response.completed.response.output` snapshot.
- [ ] Step 3: Assert no executable argument bytes are released before the corresponding complete JSON has passed the required checks. Assert concatenated approved delta strings, argument `.done`, item `.done` and final response arguments decode to the same permitted JSON for each call. Check malformed fragments, identity reuse, changed later arguments, blocked values, incomplete calls and aggregate overflow.
- [ ] Step 4: Run `cargo test -p pokrov-proxy-llm codex_arguments` → expected FAIL because there is no native call assembler or snapshot consistency enforcement.
- [ ] Step 5: Bind each function-call output item to its `item_id`, output index, `call_id` and tool name. Validate later events against that binding. Keep independently bounded raw argument fragments and ordered event slots per call; never use one global active-call buffer.
- [ ] Step 6: On complete arguments, parse the assembled JSON once as structured data. Check any supplied full `.done.arguments` representation for semantic consistency, including escaped forms. Scrub credentials, evaluate complete structured output when enabled and restore only permitted string values. Serialize the approved JSON once and retain the result for consistent replay.
- [ ] Step 7: Resolve the original delta slots using the approved serialized argument string without releasing any unchecked original fragment. Reuse the approved arguments in `.done` and item/terminal snapshots. Inspect repeated complete representations for unsafe discrepancies before replacement; a changed or malformed representation cannot be repaired by blindly copying a previously approved value.
- [ ] Step 8: Cover native calls whose first complete arguments arrive in an item or terminal snapshot, without preceding argument deltas. Validate complete arguments before emission. Reject a success terminal with unfinished executable calls. On provider failure or cancellation discard incomplete calls without exposing fragments.
- [ ] Step 9: Charge raw fragments, retained approved arguments and pending event representations against the bounded request state. Avoid copying completed JSON into separate caches for each event form. Preserve legitimate repeated-output accounting without treating a cache replay as another independent policy evaluation.
- [ ] Step 10: Run `cargo test -p pokrov-proxy-llm codex_arguments` and `cargo test -p pokrov-proxy-llm codex_text` → expected PASS.
- [ ] Step 11: Run `cargo test -p pokrov --test integration llm_sse_tool_argument_policy_path` → expected PASS for existing Chat tool-call policy behavior.

**Acceptance:** Every native tool call is checked as complete JSON under its own identity. Downstream executable arguments are consistent across all native representations, and malformed, blocked or incomplete calls never escape through a delta or terminal copy.

### Task 9: Drive live native SSE and terminal transitions

**Priority:** P0 — Native JSON alone does not satisfy Codex clients; buffering the entire response or manufacturing success after interruption is not acceptable.

**Depends on:** Tasks 4, 6, 7, 8

**Files:**
- Modify: `crates/pokrov-proxy-llm/src/handler/codex.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/stream/mod.rs`
- Create: `crates/pokrov-proxy-llm/src/handler/codex/stream/driver.rs`
- Create: `crates/pokrov-proxy-llm/src/handler/codex/stream/terminal.rs`
- Create/test: `crates/pokrov-proxy-llm/src/handler/codex/stream/driver_tests.rs`
- Create/test: `crates/pokrov-proxy-llm/src/handler/codex/stream/terminal_tests.rs`
- Modify/test: `crates/pokrov-proxy-llm/src/handler/codex/test_support.rs`

**Interfaces:**
- Consumes: `UpstreamClient::execute_codex`, `UpstreamStreamResponse`, `FrameReader::new(source: SseBodyStream, max_input_bytes: usize)`, `FrameReader::next_frame`, Tasks 7–8 native state, `NativeOutputPolicy` and `CodexAudit`.
- Produces: `native_responses_stream(reader: FrameReader, policy: NativeOutputPolicy, audit: CodexAudit, max_buffer_bytes: usize) -> SseBodyStream`.
- Produces: `LLMProxyHandler::handle_codex(&self, request_id: String, endpoint: CodexEndpoint, payload: Value, gateway_profile: &str, global_mode: UpstreamAuthMode, credentials: CodexCredentials, audit: CodexAudit) -> Result<LLMProxyResponse, LLMProxyError>` as the public async native entrypoint.
- Produces: `NativeTerminal` transitions for completed, incomplete, provider failed, policy blocked, invalid frame, input limit, evaluation error, transport error and client drop.

- [ ] Step 1: Add `codex_stream_delivers_first_approved_event_before_eof` using a controlled source that yields `response.created` and then remains pending until explicitly released. Verify downstream receives the first approved event while upstream remains open, regardless of whether the restoration map is empty.
- [ ] Step 2: Add `codex_stream_preserves_native_event_order`, `codex_stream_handles_transport_and_delta_splits`, `codex_stream_late_block_emits_failed_and_stops`, `codex_stream_rejects_malformed_or_truncated_input`, `codex_stream_limit_is_cumulative`, `codex_stream_cancellation_drops_source_once` and `codex_stream_rechecks_terminal_response`.
- [ ] Step 3: Use poll-counting and drop-signaling test streams following `handler/streaming/sanitized/tests.rs`. Verify no reads after a terminal block, cancellation before first poll and mid-stream, split delimiters/UTF-8/BOM, a valid event immediately before overflow, and a hostile completed snapshot after safe deltas. Test `response.incomplete` and `response.failed` independently of a successful terminal.
- [ ] Step 4: Run `cargo test -p pokrov-proxy-llm codex_stream` → expected FAIL because there is no native driver or public native handler.
- [ ] Step 5: Implement the public `handle_codex` entrypoint. Call `prepare_codex` once, propagate pre-dispatch failures through the owned audit, and branch to the existing Task 6 native JSON path or native stream dispatch. Only the ordinary Responses operation may request SSE. Do not create a new route resolution, policy map or account credential on either branch.
- [ ] Step 6: For SSE, dispatch via `execute_codex`, preserve pre-commit HTTP errors and validate a successful event-stream response before returning headers. Construct a `FrameReader` from `upstream.body.bytes_stream().boxed()` and the resolved stream cap. Do not select the legacy buffered trace fallback or `ResponsesChunkConverter`.
- [ ] Step 7: Implement a downstream-pulled `futures_util::stream::unfold` driver. Keep the source, ordered pending events, per-field state, per-call state and terminal audit in the owned stream state. Drain approved pending output before reading more source frames. Do not spawn a producer or read the entire response first.
- [ ] Step 8: Dispatch native events by type. Preserve actual lifecycle, item, content-part, output-text, refusal, reasoning/summary and tool events, including their order, type and identity. Inspect complete non-delta event payloads with the shared native output processor; do not forward unknown content-bearing events as uninspected raw bytes. Reject unsupported ambiguous delta families explicitly instead of assuming they are safe.
- [ ] Step 9: On item/part boundaries finalize only the corresponding logical fields and calls. On `response.completed`, approve all remaining complete representations, reconcile executable arguments and ensure no unchecked state remains. Handle genuine `response.incomplete` and `response.failed` as distinct provider terminals, with bounded diagnostic content. Never synthesize `response.completed` or `[DONE]`. A bare `[DONE]` or EOF without a valid native terminal is not success.
- [ ] Step 10: On late output-policy block, discard unapproved state and drop the reader immediately; emit exactly one native `response.failed` frame with fixed `policy_blocked` code/message, then EOF. For invalid frame, undecodable JSON, exceeded budget, evaluator failure or unexpected transport EOF, emit one safe `response.failed` with fixed `upstream_error` details, never provider content. Preserve a safe event identity/sequence only when already established.
- [ ] Step 11: Merge policy totals and restoration reports into the owned audit as content is approved. Finish at the actual terminal transition. A dropped body must release the upstream reader and record `client_dropped` without a second event or retry. Keep CPU work bounded; retain the existing blocking-pool approach for expensive policy work only where justified, with audit ownership outside the worker.
- [ ] Step 12: Run `cargo test -p pokrov-proxy-llm codex_stream`, `cargo test -p pokrov-proxy-llm codex_arguments` and `cargo test -p pokrov-proxy-llm codex_text` → expected PASS.
- [ ] Step 13: Run `cargo test -p pokrov-proxy-llm --features llm_payload_trace codex_stream` and `cargo test -p pokrov-proxy-llm handler::streaming::sanitized` → expected PASS, including native liveness with an active trace sink and unchanged Chat behavior.

**Acceptance:** Native SSE is live, ordered and bounded under downstream demand. It supports concurrent content and calls, applies policy before release, reports genuine provider terminals and failures correctly, terminates safely after a late block and releases the source on cancellation without a successful synthetic event or retry.

### Task 10: Expose authenticated native API routes and preserve account-facing HTTP errors

**Priority:** P0 — CPA must be able to issue the two exact backend requests with an independent gateway credential and receive actionable, non-leaking responses.

**Depends on:** Tasks 2, 4, 9

**Files:**
- Modify: `crates/pokrov-api/src/app.rs`
- Modify: `crates/pokrov-api/src/handlers/mod.rs`
- Create: `crates/pokrov-api/src/handlers/codex.rs`
- Create/test: `crates/pokrov-api/src/handlers/codex/tests.rs`
- Modify: `crates/pokrov-api/src/handlers/request_context.rs`
- Modify: `crates/pokrov-api/src/handlers/responses.rs`
- Modify: `crates/pokrov-api/src/error.rs`
- Modify: `crates/pokrov-api/src/middleware/mod.rs`
- Modify: `crates/pokrov-metrics/src/registry.rs`
- Create: `crates/pokrov-metrics/src/registry/labels.rs`, `crates/pokrov-metrics/src/registry/hooks.rs`
- Create/test: `crates/pokrov-metrics/src/registry/tests.rs`
- Modify: `tests/integration.rs`
- Create: `tests/common/codex_test_support.rs`
- Create/test: `tests/integration/codex_native_auth.rs`

**Interfaces:**
- Consumes: `AppState`, `GatewayAuthContext`, `GatewayAuthMechanism::ApiKey`, `resolve_request_context`, `UpstreamCredentialRequirement::RequiredFor`, `evaluate_and_record_rate_limit`, `estimate_responses_token_units`, `LLMProxyHandler::handle_codex`, `CodexCredentials`, `CodexEndpoint`, `CodexAudit`.
- Produces: `handle_codex_responses(State<AppState>, Extension<String>, Extension<GatewayAuthContext>, Request) -> Result<Response, ApiError>` and `handle_codex_compact(State<AppState>, Extension<String>, Extension<GatewayAuthContext>, Request) -> Result<Response, ApiError>` as async Axum handlers sharing a private `handle_codex(endpoint: CodexEndpoint, state: AppState, request_id: String, gateway_auth: GatewayAuthContext, request: Request) -> Result<Response, ApiError>`.
- Produces: `validate_codex_headers(headers: &HeaderMap, gateway_auth: &GatewayAuthContext, request_id: &str) -> Result<HeaderValue, ApiError>`; returns a validated sensitive account value. OAuth extraction still uses the shared request context.
- Produces: `ApiError::from_llm_proxy_for_codex(error: LLMProxyError) -> Self` and two bounded metrics route labels.
- Produces: test-only `codex_app(...) -> Router` and `start_codex_provider(...) -> CodexProviderHandle` in the root shared test module, with capture, attempt-count and gated-stream support.

- [ ] Step 1: Add `codex_headers_require_independent_gateway_and_bearer`, `codex_headers_reject_duplicate_and_invalid_values`, `codex_headers_ignore_inbound_corporate_key` and `codex_errors_preserve_provider_account_status` unit tests. Include duplicate header values, whitespace-only and non-text values, malformed Bearer syntax, comma-joined ambiguous account values, invalid gateway key, single-bearer opt-in, internal-mTLS-only and mesh-only mechanisms.
- [ ] Step 2: Register `codex_native_auth` and `codex_test_support` in `tests/integration.rs`. Construct the real router and real `LLMProxyHandler` using the existing `RuntimeLifecycle`, metrics registry, `SanitizationEngine`, `ResolvedApiKeyBinding`, `AuthState` and rate limiter pattern from `tests/integration/hardening_metrics_degradation_path.rs` and runtime bootstrap. Start an Axum loopback mock with endpoints `/v1/responses`, `/v1/responses/compact` and a redirect target. Capture request bodies, selected headers and request counts only inside the test fixture.
- [ ] Step 3: Add `codex_native_auth_exact_paths_and_zero_dispatch_failures` and `codex_native_auth_reuses_identity_and_rate_limit` integration cases. Assert native POST handling, 404 for the unapproved `/v1/codex/...` path, structured errors with request IDs, no upstream calls on rejection, identity-specific policy selection, rate-limit isolation and correct gateway/credential ordering.
- [ ] Step 4: Run `cargo test -p pokrov-api codex_` and `cargo test -p pokrov --test integration codex_native_auth` → expected FAIL because the public routes and strict credential validation are missing.
- [ ] Step 5: Register both approved POST routes in `build_router` before the existing shared body-limit and middleware layers. Preserve the 4 MiB limit, request-ID behavior, active-request lifecycle and all existing routes.
- [ ] Step 6: Start the owned `CodexAudit` inside the shared handler before awaiting request-body extraction. Validate the gateway mechanism and header cardinality using all values, not only `HeaderMap::get`. Require exactly one independently authenticated nonempty gateway key and one unambiguous Bearer credential; reject a gateway-authenticated Bearer or other mechanism even when the global compatibility option is enabled. Validate one nonempty account value without inventing a UUID-only account format.
- [ ] Step 7: Reuse the shared request context with effective passthrough credentials and the existing response auth-stage hooks. Extract the JSON body under the existing body limit; use the same fixed JSON-rejection messages as `responses.rs`. Make the existing Responses token estimator and suitable fixed-error/auth helpers visible to sibling handlers where reused, rather than duplicating their logic.
- [ ] Step 8: Apply `evaluate_and_record_rate_limit` using the existing resolved rate key/profile and native endpoint label. Preserve dry-run observations and structured 429 behavior. Bind the request audit, construct `CodexCredentials` from the extracted OAuth and sensitive account value, and transfer ownership exactly once to `handle_codex`. No inbound `X-Litellm-Api-Key` is read for dispatch.
- [ ] Step 9: Map errors as follows, using fixed messages and the existing response metadata setting:

  | Condition | HTTP status / error code |
  |---|---|
  | Invalid/missing independent gateway auth | `401 gateway_unauthorized` or existing `passthrough_requires_api_key_gateway_auth` |
  | Missing OAuth | `422 upstream_credential_missing` |
  | Malformed/duplicate OAuth | `422 upstream_credential_invalid` |
  | Missing/duplicate/invalid account ID, malformed envelope | `400 invalid_request` |
  | Unsupported active Chat guards or unsupported native subset | `400 unsupported_request_subset` |
  | Oversized request | `413 invalid_request` |
  | Input/output block before response commit | `403 policy_blocked` |
  | Unknown/incompatible model | `422 model_not_routed` |
  | Unusable configured route | `503 upstream_unavailable` |
  | Native upstream 401, 403 or 429 | Same upstream HTTP status, safe `upstream_error` body |
  | Other upstream/transport failures | Existing safe 502/503 mapping |

  The native mapping must not call a logging path that formats untrusted provider diagnostics or unmatched raw model text.

- [ ] Step 10: Return `LLMProxyBody::Json` unchanged through `Json`, and `LLMProxyBody::SseStream` through `Body::from_stream` with `text/event-stream` and no-cache semantics. Do not remap native responses using the compatibility envelope converter or turn pre-commit provider statuses into generic stream-terminated errors.
- [ ] Step 11: Add both exact paths to `normalize_route`, `classify_path` and `pokrov-metrics`' `constrain_route`. Use existing `on_upstream_error` with the native endpoint, not the legacy helper that hard-codes `/v1/responses`. Keep labels bounded. Move the registry hook implementation, label helpers and tests to the listed children; retain existing metric names and allowed labels.
- [ ] Step 12: Run `cargo test -p pokrov-api codex_`, `cargo test -p pokrov-metrics codex_` and `cargo test -p pokrov --test integration codex_native_auth` → expected PASS.
- [ ] Step 13: Run `cargo test -p pokrov --test integration responses_gateway_auth_failure`, `cargo test -p pokrov --test integration responses_auth_missing_upstream_credential` and `cargo test -p pokrov --test integration byok_identity_rate_limit_isolation_path` → expected PASS.

**Acceptance:** CPA can reach both exact native endpoints with the required credentials. Invalid requests learn no sensitive information and cause zero upstream submissions. Gateway identity, policy, rate limiting, body limits and request correlation are preserved. Native provider account failures remain distinguishable from local policy failures.

### Task 11: Prove native wire behavior, audit safety and compatibility across the full router

**Priority:** P0 — Unit-level correctness is insufficient evidence that the actual header pair, sanitized payload, streaming state and terminal audit remain correct across component boundaries.

**Depends on:** Task 10

**Files:**
- Modify: `tests/integration.rs`
- Modify: `tests/common/codex_test_support.rs`
- Create/test: `tests/integration/codex_native_json.rs`
- Create/test: `tests/integration/codex_native_stream.rs`
- Create/test: `tests/integration/codex_native_tools.rs`
- Create/test: `tests/integration/codex_native_routing.rs`
- Modify: `tests/security.rs`
- Create/test: `tests/security/codex_native_metadata_leakage.rs`
- Create/test: `crates/pokrov-proxy-llm/src/handler/codex/trace_tests.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/codex.rs`
- Reuse: `tests/common/llm_proxy_test_support.rs`, `tests/integration/llm_proxy_incremental_policy/audit.rs`

**Interfaces:**
- Consumes: Task 10's real-router fixture, `start_codex_provider`, test-only captured request and controlled-source APIs, existing `install_global_log_capture`, `captured_logs`, `LlmPayloadTraceSink::new`, `RuntimeMetricsRegistry::snapshot`.
- Produces: registered `codex_native_*` integration/security filters and feature-gated `codex_trace` tests. No production-only testing hooks or network exceptions.

- [ ] Step 1: Add `codex_native_json_two_accounts_preserve_pairing` that launches concurrent requests under the same gateway key and provider configuration with distinct OAuth/account pairs. Inspect the mock's captured requests by synthetic request marker, not arrival order. Verify exact credential/header cardinalities, the same configured corporate key, no gateway-key forwarding, no client corporate-key forwarding and sanitized request content.
- [ ] Step 2: Add `codex_native_json_round_trip_and_compact` exercising native instructions, tool schema descriptions, tool choice, reasoning, include, call history, string/array input, compact path, output sanitization on/off and reversible tokens. Assert native body shape, preserved identifiers, valid escaped arguments and absence of unsanitized provider-bound content.
- [ ] Step 3: Add `codex_native_routing_isolation_and_secret_failure` with canonical routes, aliases, overlapping wildcards, a legacy static provider and a configured-but-unresolved corporate header. Assert no ordinary/native crossover, no fallback after an incompatible winning match, correct 503 and zero alternate submissions. Exercise the real loader and runtime with unresolved secret references under both `fail_on_unresolved_provider_keys` settings.
- [ ] Step 4: Add `codex_native_stream_first_allowed_event_and_late_failure` using a gate rather than timing-only sleeps. Read the first approved lifecycle event before opening the completion gate, then deliver split text/reasoning, content-done and terminal events. Verify ordered native delivery, no synthetic success after a late policy block, no provider detail on malformed input and a single upstream attempt after body handoff.
- [ ] Step 5: Add `codex_native_stream_cancel_and_limit` for receiver drop, partial final frame, TCP abort, oversized source and staged-output growth. Observe the source drop and one terminal audit; distinguish cancellation from provider EOF and policy block.
- [ ] Step 6: Add `codex_native_tools_parallel_calls_and_terminal_snapshots` for multiple interleaved calls, escaped split arguments, safe repeated full values and a conflicting terminal copy. Assert the complete downstream argument trees are identical across the permitted event forms and no blocked argument becomes executable.
- [ ] Step 7: Add `codex_native_metadata_leakage_all_terminal_paths` under `tests/security/`. Generate unique synthetic sentinels for gateway key, OAuth, account ID, corporate key, input text, tool arguments, upstream output, unmatched model, response headers and error messages. Use request-ID-filtered captured audit records and scan all captured diagnostics for the sentinels. Check the expected endpoint, policy action, bounded outcome, credential origin, upstream status, counts and exactly one terminal record for each successful, rejected, blocked, failed and cancelled request.
- [ ] Step 8: Add feature-gated `codex_trace_suppresses_json_stream_compact_and_retry_payloads` using a real sink and an ordinary traceable control. Assert the control writes expected records and no native request ID appears in request or response trace records, including failed attempts. Do not make a missing or inactive sink count as evidence.
- [ ] Step 9: Run `cargo test -p pokrov --test integration codex_native`, `cargo test -p pokrov --test security codex_native` and `cargo test -p pokrov-proxy-llm --features llm_payload_trace codex_trace` → expected FAIL for any remaining wire, cancellation, terminal-accounting or trace gaps; all named scenarios must execute. If preceding tasks already satisfy an assertion, retain it as an end-to-end regression proof rather than manufacturing a failure.
- [ ] Step 10: Correct any observed integration defect in its owning production module from Tasks 1–10. Preserve the declared interfaces and safety guarantees. Do not resolve failures by relaxing assertions, substituting a Chat provider or adding a fake fallback.
- [ ] Step 11: Run `cargo test -p pokrov --test integration codex_native`, `cargo test -p pokrov --test security codex_native` and `cargo test -p pokrov-proxy-llm --features llm_payload_trace codex_trace` → expected PASS.
- [ ] Step 12: Run these existing focused regressions → expected PASS with their original assertions:

  ```sh
  cargo test -p pokrov --test integration responses_compat_happy_path
  cargo test -p pokrov --test integration responses_stream_happy_path
  cargo test -p pokrov --test integration responses_instruction_policy
  cargo test -p pokrov --test integration llm_proxy_chat_completions_regression
  cargo test -p pokrov --test integration byok_end_to_end_flow
  cargo test -p pokrov --test integration llm_proxy_byok_invalid_provider_credential_path
  cargo test -p pokrov --test integration llm_proxy_wildcard_routing_path
  cargo test -p pokrov --test integration llm_proxy_incremental_policy
  cargo test -p pokrov --test integration prompt_guard_routing
  cargo test -p pokrov --test security llm_proxy_byok_metadata_leakage
  ```

**Acceptance:** End-to-end mock evidence demonstrates correct account pairing, native JSON/compact and SSE behavior, structural protection, cancellation and credential isolation. No sensitive sentinel reaches ordinary diagnostics, audit or payload tracing, and the affected compatibility paths remain green.

### Task 12: Document the operational contract and verify release acceptance

**Priority:** P1 — Operators need a usable mixed-mode configuration and measured latency evidence; the real CPA/LiteLLM release gates remain P0.

**Depends on:** Task 11

**Files:**
- Modify: `docs/configuration.md`
- Modify: `config/pokrov.example.yaml`
- Modify: `specs/003-llm-proxy/contracts/llm-routing.schema.yaml`
- Modify/test: `tests/contract/runtime_config_contract.rs`
- Modify: `tests/performance.rs`
- Create/test: `tests/performance/codex_native_overhead.rs`
- Reuse: `tests/common/codex_test_support.rs`
- Reuse: `tests/performance/responses_proxy_overhead_budget.rs`

**Interfaces:**
- Consumes: Task 1's YAML fields and loader, Tasks 2–10's native and legacy endpoint contracts, Task 11's controlled upstream fixture.
- Produces: documented mixed-mode YAML, configuration schema entries, executable configuration contract assertions and focused release-mode `codex_native_overhead` measurements.
- Produces: real-chain acceptance evidence containing only route names, synthetic case identifiers, status classes, counts, timing distributions and pass/fail results.

- [ ] Step 1: Add `codex_config_contract_records_mode_and_default_paths` and `codex_config_contract_mixed_example_loads` to the existing root contract target. Check the provider schema's new properties, valid mixed configuration through the real loader and unchanged example defaults. Retain `example_config_is_valid_and_guard_free`.
- [ ] Step 2: Add `codex_native_overhead_json_compact_and_first_event` and `codex_native_overhead_representative_tools` in the release-mode performance target. Use a warmed local provider with controlled response timing, representative tool definitions, reversible input markers, enabled enforcement and bounded native streams. Capture end-to-end duration and matched provider processing intervals; compute per-request overhead before taking the P95. Measure first approved SSE delivery separately from completion.
- [ ] Step 3: Run `cargo test -p pokrov --test contract codex_config_contract` → expected FAIL because the strict routing schema does not yet admit the new fields. Run `cargo test -p pokrov --release --test performance codex_native_overhead` to establish the implementation's measured result; expected FAIL if any measured proxy-overhead P95 exceeds 50 ms.
- [ ] Step 4: Update the existing routing schema's `Provider` properties for `codex_passthrough`, `upstream_auth_mode` and `upstream_path`, documenting conditional path defaults and native restrictions under its existing validation-rule convention. Preserve the existing secret-reference and unrelated provider contracts.
- [ ] Step 5: Update the global auth and LLM provider sections of `docs/configuration.md`. Explain inheritance, effective credential selection, gateway requirements, endpoint isolation, default paths, secret resolution, redirect protection, fixed compact suffix, guard rejection, native status mapping and how this differs from legacy `/v1/responses`.
- [ ] Step 6: Add the following mixed-mode example in the documentation and a corresponding commented opt-in provider/route example beside the existing provider and route lists in `config/pokrov.example.yaml`. Keep the shipped active configuration unchanged.

  ```yaml
  security:
    api_keys:
      - key: env:POKROV_CPA_API_KEY
        profile: strict

  auth:
    gateway_auth_mode: api_key
    upstream_auth_mode: static
    allow_single_bearer_passthrough: false

  llm:
    providers:
      - id: ordinary-openai
        enabled: true
        base_url: https://api.openai.com/v1
        auth:
          api_key: env:OPENAI_API_KEY

      - id: corporate-litellm
        enabled: true
        codex_passthrough: true
        upstream_auth_mode: passthrough
        base_url: https://litellm.corp.example/v1
        upstream_path: /responses
        auth:
          headers:
            X-Litellm-Api-Key: env:LITELLM_API_KEY
        timeout_ms: 120000
        retry_budget: 0

    routes:
      - model: gpt-4o-mini
        provider_id: ordinary-openai
        output_sanitization: true
      - model: gpt-5.4
        provider_id: corporate-litellm
        output_sanitization: true

    defaults:
      profile_id: strict
      output_sanitization: true
      stream_sanitization_max_buffer_bytes: 1048576
  ```

  State that an enabled sanitization engine with the selected profile is required, that `file:` references are supported, and that CPA's gateway key must be provisioned independently of the corporate header.

- [ ] Step 7: Document the precise SSE guarantee: lifecycle events are live; credentials and reversible markers have bounded per-field holdback; policy contexts that cannot prove a safe prefix wait for a logical field boundary; tool calls wait for complete, valid argument JSON; repeated representations are protected; the cumulative stream limit remains enforced; late failure is `response.failed` followed by EOF. Do not advertise arbitrary cross-event regex detection with unconditional token-by-token release.
- [ ] Step 8: Document diagnostics and operational boundaries: native payload traces are disabled, account values are request-scoped, upstream statuses are safely preserved, unsupported guards must be removed from the effective native activation list, and no CPA plugin, custom CA or OAuth refresh implementation is supplied by Pokrov.
- [ ] Step 9: Run `cargo test -p pokrov --test contract codex_config_contract` and `cargo test -p pokrov --test contract example_config_is_valid_and_guard_free` → expected PASS.
- [ ] Step 10: Run `cargo test -p pokrov --release --test performance codex_native_overhead` → expected PASS with P95 ≤50 ms for the measured proxy overhead, excluding controlled provider generation. If it fails, attribute the measured expense to the responsible preparation, evaluation, serialization or stream stage and fix that stage without weakening policy or bounds.
- [ ] Step 11: Execute the following real-chain checks in an authorized staging environment with corporate LiteLLM and the separately maintained CPA plugin. These checks are not satisfied by the loopback mock:

  | Scenario | Required observation |
  |---|---|
  | Two CPA OAuth accounts, concurrent normal requests | Corporate LiteLLM receives the corresponding OAuth/account pairs, one configured corporate credential and sanitized input; only boolean pair-match evidence is retained. |
  | Native Responses and compact | Correct independent upstream paths and native JSON/compact output without Chat conversion. |
  | Live text, reasoning and parallel functions | First permitted event precedes upstream completion; independent calls are valid and consistent across repeated representations. |
  | Reversible policy | Synthetic sensitive input is absent upstream; permitted original values return only after output processing. |
  | Natural upstream 401, 403 and 429 | CPA observes the original status class and follows its existing account-selection or throttling behavior; no provider diagnostics leak. |
  | Interrupted stream, late block and cancellation | No synthetic success or repeated submission after handoff; one appropriate terminal result. |
  | Large tool definitions and long generations | Configured timeouts and cumulative memory limits are adequate, and measured proxy P95 remains ≤50 ms excluding provider generation. |
  | Coexisting static provider | An ordinary request on the same instance uses only its configured static credential and retains its previous response contract. |

- [ ] Step 12: Record unresolved staging prerequisites explicitly if the external environment, plugin, OAuth accounts or LiteLLM native capabilities are unavailable. Do not claim real-chain compatibility or the production P95 objective from unit/mock tests alone. Leave deployment blocked until the missing observations are obtained.

**Acceptance:** Operators have a validated opt-in configuration with an unchanged default example. The contract, documentation and implementation agree. Focused release measurements meet the budget, and real-chain acceptance is either demonstrated with metadata-only evidence or explicitly identified as an outstanding deployment blocker.

## Dependency / Execution Order

```text
Task 1   Provider configuration and fixture migration
  ↓
Task 2   Route isolation and provider-aware credential selection
  ↓
Task 3   Native upstream transport
  ↓
Task 4   Single-owner terminal audit
  ↓
Task 5   Native input and structured argument enforcement
  ↓
Task 6   Native JSON and compact response processing
  ↓
Task 7   Per-field SSE parsing, holdback and bounded ordering
  ↓
Task 8   Parallel function-call assembly and snapshot consistency
  ↓
Task 9   Live SSE driver and terminal transitions
  ↓
Task 10  Public native endpoints, authentication and metrics
  ↓
Task 11  Router-level integration, security and regression evidence
  ↓
Task 12  Configuration documentation, performance and staging acceptance
```

- Execute the numbered tasks serially. They share configuration fixtures, routing, upstream parents, `handler/mod.rs`, the native handler/stream modules, API context or root test registration files. A separate implementer session may take each task after its prerequisites land.
- The user-owned CPA plugin preparation and corporate LiteLLM capability check may proceed independently of repository implementation. Their results are required for Task 12's real-chain release gate, not for writing Pokrov code.
- Do not enable the native provider in a deployed installation before Tasks 1–11 and the applicable Task 12 acceptance gates are complete. Rollback consists of returning CPA to its previous base URL and removing the native provider/route override; no stored account or payload state requires migration.
- This is a planning-only artifact. No files have been modified and no build, test or latency results are claimed. Repository source and existing tests were inspected directly; external Context7 documentation verification was unavailable because its monthly quota was exhausted.