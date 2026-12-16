# Design addendum — (A) credential-shape selection, (B) wildcard-prefix aliases

## 0. Verified context: corrections and gaps
- Cited lines verified: `routing.rs:164` `resolve_codex`, `:181` `upstream_auth_mode_for_model`, `:202` `codex_auth_mode_for_model` (context said 164–220); `llm.rs:165` `LlmRouteConfig`, `:169` `aliases`; `input.rs:295`; `configuration.md:1206` (`model`) and `:1208` (`aliases`).
- **Wrong (in-flight plan, Step 8 text):** "static authentication accepts and ignores the account and OAuth headers" contradicts the approved spec and the landed validator (`codex_static_headers_reject_account_presence`): any inbound account header → `400`. Spec/validator win; A keeps that rule.
- **State:** Steps 1–7 of the static plan are in the working tree; Step 8 is not (`docs/configuration-llm.md` absent; `configuration.md`, `config/pokrov.example.yaml` and the schema still say passthrough-only). A and B land after Step 8; the `configuration.md` refs then move.
- **Unverifiable:** the live `model: zai/glm-5.3`, `aliases: [glm-5.3]` config is not in the repo.
- **Pre-existing, out of scope:** schema `Route` is `additionalProperties: false` with no `aliases` property (fixed under B). The former "exactly one `X-Litellm-Api-Key`" requirement for native providers was removed by the approved static-auth follow-up; `auth.headers` is optional and free-form there.
- **Binding invariants** (`codex_routing_never_falls_through_a_mismatch`): one winner per model across ordinary+native routes, exact > longest wildcard, never fall through a family mismatch. A and B preserve them.
- rust-analyzer is not installed; call sites were collected by text search.

## A. Credential-shape selection (generic, strict, fail-closed)

### A1. Decision: winner first, then shape
Routing is unchanged — the same key wins (exact, else longest wildcard). The shape only chooses between the native records claiming **that same key or pattern**. A single-claimant model keeps today's strict contract for both shapes; there is no fallback anywhere.

### A2. Contract delta
- **Shape** = `UpstreamAuthMode::Passthrough` iff the request carries any `Chatgpt-Account-Id` header value (valid, blank or repeated); otherwise `Static`. Detection is `HeaderMap::contains_key` (no parse, no allocation); validity is enforced by the selected mode's existing validator, so a malformed account header can never reach a static provider.
- **Order** (`handle_codex`): gateway authenticated (`401`) → dedicated-key cardinality (`401`) → body parse → `model` → **shape** → `codex_auth_mode_for_model(model, global, shape)` → `audit.bind_auth_mode` → mode-specific header validation → `resolve_request_context` → `audit.bind_request` → rate limit → dispatch. Shape is known before mode validation and before the limiter, so shape rejections stay uncounted like today's header rejections.
- **Selection:** winning entry → the native record whose effective mode equals the shape; one native record → that one (mode binding, today's behaviour); ordinary-only winner → `422 model_not_routed` (today).
- **Never:** fallback from an unusable slot to the other mode, from a passthrough-only winner to a static wildcard, or from a rejected gateway Bearer to static.

| Inbound (dual-claimed model unless stated) | Slot | Result |
|---|---|---|
| `X-Pokrov-Api-Key` + OAuth Bearer + exactly one valid account | passthrough | `200`; upstream gets OAuth + account + the passthrough provider's configured headers |
| `X-Pokrov-Api-Key` only (pool profile) | static | `200`; upstream gets the configured key + the static provider's headers, no account |
| `X-Pokrov-Api-Key` + OAuth Bearer, no account | static | `200`; OAuth ignored, never forwarded or scrubber-registered (in-flight contract; R1) |
| `X-Pokrov-Api-Key` + account, OAuth missing or invalid | passthrough | `422 upstream_credential_missing` / `upstream_credential_invalid`; zero dispatch |
| gateway Bearer mechanism + account | passthrough | `401 passthrough_requires_api_key_gateway_auth`; no static fallback |
| gateway Bearer mechanism, no account | static | `200` (static accepts one unambiguous gateway Bearer) |
| duplicate, blank, whitespace/comma account header | passthrough | `400 invalid_request` "Chatgpt-Account-Id header must be present exactly once with a non-empty value" |
| OAuth Bearer equals a gateway key | passthrough | `422 upstream_credential_invalid` |
| account present, static-only model | static (single) | `400 invalid_request` "Chatgpt-Account-Id header must not be sent when upstream_auth_mode is static" — today |
| no account, passthrough-only model | passthrough (single) | `400 invalid_request` (account message) — today |
| selected slot's provider unusable (unresolved secret) | that slot | `503 upstream_unavailable`; other slot untouched |
| static `sol/*` + passthrough `sol/*` | shape | same as exact dual |
| static `sol/*` + passthrough `sol/gpt-6*`, `sol/gpt-6.2` without account | `sol/gpt-6*` | longest prefix wins; passthrough contract → `400` account message. Shape never overrides a longer prefix; declare identical patterns to enable selection (R2) |
| inbound `X-Litellm-Api-Key` | — | ignored in both modes, never forwarded |

### A3. Configuration validation (load time, `crates/pokrov-config/src/validate/llm.rs`)
- Per normalized exact key (`model`, each alias) and per normalized wildcard prefix, claims are slotted **legacy** (ordinary provider), **native-static**, **native-passthrough** (effective mode = provider override, else `auth.upstream_auth_mode`).
- At most one claim per slot. A second claim in a native slot → `llm.routes[i].model|aliases[j]` "must map to at most one enabled route per effective upstream_auth_mode". Legacy + native on one key → existing conflict (unchanged). Wildcard prefixes follow the same per-slot rule; same-slot duplicates keep the existing "at most one enabled wildcard route" message.
- A route to a disabled/unknown provider claims the legacy slot (its own issue is already reported). No provider-level rule changes.

### A4. Routing and proxy API (`crates/pokrov-proxy-llm`)
```rust
// routing.rs — `from_config` signature unchanged (≈30 call sites untouched)
pub fn resolve_codex(&self, request_id: &str, model: &str, shape: UpstreamAuthMode) -> Result<RouteResolution, LLMProxyError>
pub(crate) fn codex_auth_mode_for_model(&self, model: &str, global: UpstreamAuthMode, shape: UpstreamAuthMode) -> Option<UpstreamAuthMode>
// types.rs — neither Debug nor Serialize
pub enum CodexRequestAuth { Static, Passthrough(CodexCredentials) }
// handler/codex.rs
pub fn codex_auth_mode_for_model(&self, model: &str, global: UpstreamAuthMode, shape: UpstreamAuthMode) -> Option<UpstreamAuthMode>
pub async fn handle_codex(&self, request_id: String, endpoint: CodexEndpoint, payload: Value, gateway_profile: &str, global_mode: UpstreamAuthMode, request_auth: Option<CodexRequestAuth>, audit: CodexAudit) -> Result<LLMProxyResponse, LLMProxyError>
```
- Internals: `routes: BTreeMap<String, RouteEntry>` and `wildcard_routes: Vec<WildcardEntry>` (merged by normalized prefix, sorted as today); each entry holds `legacy: Option<R>` and `native: [Option<R>; 2]`. `match_native(model, shape)` = exact entry → slot, else first matching wildcard entry → slot. `insert_route_key` gains the slot: a second native record with an equal *configured* `upstream_auth_mode` (including both inherited) → `alias_conflict`; config validation is the complete rule (R3).
- Proxy: `None` → shape `Static` for routing; a resolved route with `None`, or an effective mode differing from the request auth, fails closed with `400 invalid_request` and a fixed message (today `None` can dispatch static). `Some(Static)` → `route.api_key.take()` → `from_static_key` as today; `Some(Passthrough(c))` → `c`. `prepare_codex` / `evaluate_codex_input` / `prepare_codex_inner` thread `shape` into `resolve_codex`.

### A5. API (`crates/pokrov-api/src/handlers/codex.rs`)
```rust
fn codex_credential_shape(headers: &HeaderMap) -> UpstreamAuthMode
```
- Computed right after the model lookup and passed to `codex_auth_mode_for_model`. `Some(Static)` → `validate_static_codex_headers`, `RequiredFor(Static)`, `Some(CodexRequestAuth::Static)`; `Some(Passthrough)` → unchanged passthrough branch, `Some(Passthrough(CodexCredentials::new(bearer, account_id)))`; `None` → `Optional` context, `None`.

### A6. Audit, metrics, catalog, readiness, scrubber, retries
- Audit: `auth_mode`, `credential_origin`, `provider_id` describe the selected slot; `block_reason` uses the existing bounded codes; **no new fields**, no header values. Metrics: existing `on_auth_decision(mode_label, ..)`, `on_model_resolution*`, `on_upstream_error(path, provider_id, ..)`; no new counters or labels.
- `/v1/models`: native routes stay unlisted (unchanged). Readiness: `routes_loaded` is true when any slot's provider is usable (unchanged); a dual model with one unusable slot is ready and fails per request with `503`.
- Scrubber: `SecretScrubber::for_codex(&selected_route, &credentials)` unchanged — static: configured key + the static provider's header values; passthrough: OAuth + account + the passthrough provider's header values. Never the other slot's secrets, never ignored client headers.
- Retries: the selected slot's `retry_budget`/`timeout_ms`; a retry never changes slot, mode or provider; redirect rejection unchanged.
- Legacy `/v1/*`, BYOK, `resolve`, `upstream_auth_mode_for_model`: unchanged.

### A7. Risks
- **R1** "OAuth Bearer without account" is *not* rejected on a static-capable model: it is the static shape and the Bearer is ignored (in-flight contract, `codex_native_static_gateway_ignores_client_upstream_headers`). Rejecting it would change that contract; a separate tightening if wanted.
- **R2** Different-prefix dual wildcards are mode-bound by longest prefix (table) — documented, not auto-corrected.
- **R3** An explicit-vs-inherited same-mode duplicate passes the builder when validation is bypassed (direct test construction only); the second record is unreachable.
- **R4** Dual mode lets an account-bearing client reach the passthrough provider and an account-less client the static one under one name — the agreed decision; both share gateway identity, profile and rate limit.

### A8. Tasks (P1 — delivers agreed decision A)
1. `validate/llm.rs`: slot-aware claims. Tests `validate/codex_tests.rs`: `codex_config_accepts_dual_mode_claims_per_key`, `codex_config_rejects_same_mode_duplicates_and_legacy_native_collisions`.
2. `routing.rs`, `routing/build.rs`: entries, `match_native`, signatures (`routing.rs` is at 480 lines; move the native lookup to `routing/native.rs` if the 550 ceiling is hit). Tests `routing/codex_static_tests.rs`: `codex_routing_dual_mode_shape_selects_slot`, `codex_routing_dual_mode_single_claimant_keeps_its_contract`, `codex_routing_dual_mode_never_falls_through`, `codex_routing_dual_mode_same_mode_duplicate_is_alias_conflict`, `codex_routing_dual_mode_unusable_slot_does_not_fallback`.
3. `types.rs`, `handler/codex.rs`, `handler/codex/input.rs`; migrate callers in `handler/codex/input_tests.rs`, `test_support.rs`, `input_cancellation_tests.rs`. Test `handler/codex/input_tests.rs`: `codex_input_fails_closed_without_request_auth`.
4. `handlers/codex.rs`. Tests `handlers/codex/tests.rs`: `codex_credential_shape_follows_account_header_presence`; new `tests/integration/codex_native_dual_auth.rs` (registered in `tests/integration.rs`): `codex_native_dual_account_selects_passthrough`, `codex_native_dual_gateway_key_only_selects_static`, `codex_native_dual_rejects_half_shapes_before_dispatch`, `codex_native_dual_gateway_bearer_with_account_is_rejected`, `codex_native_dual_longest_prefix_wins`, `codex_native_dual_unusable_slot_does_not_fallback`; `tests/security/codex_native_static_auth.rs`: `codex_native_dual_single_terminal_audit_and_no_secret_leak`.
5. Docs/contract (after Step 8): `docs/configuration-llm.md`, `config/README.md`, `config/pokrov.example.yaml` (replace "alternatives, not simultaneous declarations" with the dual example), `specs/003-llm-proxy/contracts/llm-routing.schema.yaml` `x-validation-rules`. Test `tests/contract/codex_static_config_contract.rs`: `codex_config_contract_dual_mode_worked_example_loads`.

### A9. Non-goals
No legacy+native shared key; no shape-based prefix selection; no fallback between modes or providers; no per-mode rate limit, profile or guards; no new headers, endpoints, metric labels or audit fields; no change to `/v1/*`, BYOK, single-provider models or provider-level rules; no hot reload.

## B. Wildcard-prefix aliases (generic)

### B1. Config shape: reuse `aliases` with a trailing `*`
- `LlmRouteConfig` unchanged (no new field, type or default). An alias with a single trailing `*` (`"cpa/*"`, `"cpa/gpt-*"`, bare `"*"`) is a prefix alias with the same shape rules as a wildcard `model` (`wildcard_model_prefix`).
- Allowed only on wildcard routes (`model` is a wildcard, including bare `*`): `llm.routes[i].aliases[j]` "prefix aliases ending in '*' require a wildcard route model". Wildcard routes accept only prefix aliases (replaces "must be empty for wildcard routes"); exact routes keep exact aliases only.
- Uniqueness: alias prefixes share the wildcard namespace with `model` patterns — at most one enabled claim per normalized prefix (per slot after A), existing message.
- Default behaviour unchanged: no `*` in any alias → identical table, validation, catalog and forwarding.

### B2. Semantics
- Match: the trimmed client model starts with the alias prefix (normalized compare). Forwarded model = the route's configured `model` prefix + the client suffix after the alias prefix (byte slice, original case; safe because normalization is ASCII-only). `model: "gpt-*"`, `aliases: ["cpa/gpt-*"]` → `cpa/gpt-6.2-sol` → `gpt-6.2-sol`; `model: "*"`, `aliases: ["cpa/*"]` → `cpa/gpt-6.2-sol` → `gpt-6.2-sol`.
- `match_kind = Wildcard`, `matched_pattern` = the alias pattern (audit/log label, never client text), so the existing "policy modified `/model` → `403 policy_blocked`" rule applies unchanged. Precedence unchanged: exact > longest prefix across `model` wildcards and alias prefixes; no fall-through.
- Catalog: not listed (wildcards are not enumerable) — unchanged. Readiness: counts like any wildcard route.
- Works on legacy and native endpoints; the native input path needs no change (it already rewrites `/model` to `route.canonical_model`). Combined with A, an alias prefix is a client-facing key: the same pattern may be claimed once per mode and the shape selects the slot; each slot substitutes its own route's prefix.

### B3. API
```rust
// routing/build.rs — internal record; no public signature changes
struct WildcardRouteRecord { prefix: String, pattern: String, model_prefix: String, .. }
```
- `build_route_map` emits a wildcard entry for `model` and for each prefix alias (prefix aliases never reach `insert_route_key` or the catalog); the wildcard branch of `provider_resolution` builds `canonical_model = model_prefix + suffix` (one allocation, as today).

### B4. Risks
- **R5** `aliases: ["cpa/*"]` on a bare `*` route exposes every upstream model under `cpa/` — same exposure as bare `*` today; visible in config.
- **R6** The schema has no `Route.aliases`; without adding it the published contract cannot describe prefix aliases.

### B5. Tasks (P1 — agreed deliverable B)
1. `validate/llm.rs`. Tests `validate/llm_tests.rs`: `llm_route_prefix_aliases_require_wildcard_model`, `llm_route_prefix_aliases_reject_bad_shapes`, `llm_route_prefix_aliases_share_wildcard_uniqueness`.
2. `routing/build.rs`, `routing.rs`. Tests `routing/tests.rs`: `resolves_prefix_alias_to_model_prefix`, `prefix_alias_exact_and_longest_prefix_win`, `prefix_alias_is_wildcard_kind_with_alias_pattern`.
3. Integration: `tests/integration/codex_native_routing.rs` → `codex_native_prefix_alias_forwards_substituted_model`; legacy LLM routing integration → `llm_proxy_prefix_alias_forwards_substituted_model`.
4. Docs/contract: `docs/configuration-llm.md` route fields, `config/README.md`, commented example in `config/pokrov.example.yaml`, schema `Route.aliases`. Test `tests/contract/runtime_config_contract.rs`: `routing_schema_declares_route_aliases`.

### B6. Non-goals
No new config field; no prefix handling on exact routes; no regex, suffix or interior globs; no catalog listing; no per-alias provider, guards or sanitization; no change to exact-alias behaviour.