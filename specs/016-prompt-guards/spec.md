# Feature Specification: Prompt Guards

**Feature**: `016-prompt-guards`  
**Status**: Approved (2026-11-27)

## Scope and Non-Goals

- Preserve and sanitize top-level `/v1/responses` client `instructions` on every route. This compatibility correction is independent of guard activation. Validate and sanitize explicit client `developer` messages like `system` messages.
- Let operators opt resolved LLM routes into static, advisory prompt guards. The current upstream wire protocol is Chat Completions for both public endpoints. An `upstream_path` override does not declare provider capabilities.
- Guards are not security controls. No mandatory delivery, prompt-injection detector, native Responses transport, arbitrary field injection, MCP changes, tenant or API-key bindings, or token repair. The proxy does not promise model compliance or secrecy from the model or upstream provider.

## User Scenarios and Testing

### US1 — Honor client instructions independently of guards (P1)

**Independent test:** Run the Responses client against a captured-wire provider with an empty effective guard list. Assert that sanitized instructions reach upstream exactly once and that local blocks never reach it.

1. **Given** an admitted request with nonempty `instructions`, **when** it reaches a compatible route, **then** one leading, policy-evaluated client instruction is sent in the resolved baseline role, without a top-level wire `instructions` field or reordered client turns.
2. **Given** an authenticated request with a number, boolean, array or object as its `instructions` value, **when** quota denies or admits it, **then** the result is respectively `429 rate_limit_exceeded` or `400 invalid_request`, and neither dispatches.
3. **Given** a nonempty top-level Responses instruction or an explicit client `developer` message on either endpoint, **when** the shared hit cap discards a qualifying match or the input evaluator is absent, **then** JSON and SSE requests both receive `403 policy_blocked` before any upstream attempt, whether guards are enabled or not. A completed scan at exactly the cap still follows normal policy.

### US2 — Deliver advisory guards deterministically (P2)

**Independent test:** Set up inherited guard lists and explicit route overrides against a captured-wire provider. Compare complete sanitized and composed payloads without asking the model to obey the guards.

1. **Given** global, provider and route lists, **when** a model resolves directly, by alias or by wildcard, **then** the most specific present list wins, first occurrences are retained, `[]` disables, and a profile hint cannot change the list.
2. **Given** a compatible carrier and both precedence groups, **when** the proxy composes the request, **then** the trusted framing states the intended priority and preserves client roles, order, text and tool associations as specified below.
3. **Given** an unsupported carrier or an incompatible single slot, **when** the client payload has passed policy, **then** the proxy sends the same sanitized baseline it would send with guards disabled on that route and records the bounded omission reason.

### US3 — Operate and verify guards without exposing payloads (P3)

**Independent test:** Start a real runtime with valid and invalid configurations and a scripted provider. Check readiness, request-ID-correlated audits, counters, traces and client outputs in both transport modes.

1. **Given** operator material that any applicable profile detects or cannot fully evaluate, **when** the runtime starts, **then** startup fails locally and diagnostic sinks do not reveal the material or detector error text.
2. **Given** ordinary transport retries or a terminal provider rejection, **when** the request is dispatched, **then** every attempted body is the same prepared body and every deduplicated guard is counted exactly once at the actual attempt index. A terminal rejection does not change an event from `sent` to `omitted`.
3. **Given** a guarded exchange, **when** clients inspect JSON, SSE, headers, models or public explain output, **then** they see no proxy-added guard metadata; operators can still diagnose delivery or omission without payload text in guard diagnostics or debug traces.

## Edge Cases

- An absent, `null` or `""` Responses instruction adds no message or units; whitespace-only strings are nonempty and retain their bytes before policy. Instructions alone do not validate missing or unsupported `input`. Invalid types add no instruction units.
- A policy block must not reach guard composition, payload tracing or dispatch. In a request with a nonempty top-level Responses instruction or an explicit client `developer` message on either endpoint, a qualifying match discarded at the cap or a missing evaluator is also a policy block. A final hit count alone does not establish truncation.
- A later instruction, padded or policy-changed role, structured content, extra leading fields, or reserved-prefix collision makes the applicable single-slot placement unsafe. Omission does not mutate the sanitized baseline.
- A structured provider `400` is a terminal upstream error, not proof that execution did not begin. A failed partly delivered stream does not start another attempt.
- Unmatched `__PKV_` markers count only in output that reaches existing restoration with a nonempty request map. Buffered Responses SSE projects `delta.content` before restoration, so dropped `delta.reasoning_content` is neither exposed nor counted. Live Responses SSE and JSON do not share that projection-before-restoration ordering.

## Requirements

### Functional Requirements

**FR-001 — Responses normalization and admission (US1).** After JSON decoding and authentication, apply rate limiting before semantic validation of `instructions`. Only a nonempty, root-level instruction string contributes additional client units: add one unit per four Unicode scalar values, rounded down with a minimum of one and saturating addition to the existing estimate. Preserve estimates for absent, null, empty, non-string and nested instruction fields. Denied requests return `429 rate_limit_exceeded`; an admitted request with a number, boolean, array or object as its `instructions` value returns `400 invalid_request`, not `unsupported_request_subset`. For valid input, translate a nonempty string into one leading client instruction, retaining whitespace without trimming, and preserve the existing adapter subset, message order, structured content and tool associations. Do not duplicate the instruction in a top-level wire field. Previously accepted guard-disabled chat requests retain their existing outbound JSON; explicit `developer` is newly accepted and is client-originated.

**FR-002 — Complete input policy (US1).** Evaluate client content, including instructions, once under existing deterministic/custom rules, transformations, reversible substitution and instruction-field NER settings. `system` and `developer` are symmetric under `ner.skip_llm_tools_and_system`; neither is trusted input. Use one `max_hits_per_request` budget for the entire normalized client payload. A request with nonempty top-level Responses instructions or an explicit client `developer` message on either endpoint MUST return the existing generic `403 policy_blocked` envelope if the cap discards a qualifying deterministic/custom match or the input evaluator is absent. Exactly the budget with no discarded match is not truncation; do not infer truncation from the retained hit count, which may include NER. Emit one terminal LLM audit with `final_action=Block`, `blocked=true`, actual retained hit count, no upstream status, and the bounded internal reason `detection_hit_limit` for truncation or `input_policy_unavailable` for a missing evaluator; increment the existing blocked-evaluation counter once. There is no guard composition, payload trace, guard event, guard counter increment, or dispatch on these blocks. Preserve legacy behavior for previously accepted requests outside these newly supported input paths, and for MCP and output evaluation.

**FR-003 — Configuration and presence (US2).** Only the following keys configure guards:

| Key | Missing | Present |
|---|---|---|
| `llm.prompt_guards` | No custom definitions | Map; reject unknown or duplicate fields. |
| `llm.prompt_guards.definitions` | No custom definitions | Sequence of up to 64 custom definitions, each with exactly string `id`, `precedence` and `text`. An empty sequence is valid. |
| `llm.defaults.guards`, `llm.providers[].guards`, `llm.routes[].guards` | Inherit; defaults resolve to `[]` | Ordered sequence of up to 16 string IDs before deduplication. A sequence replaces; `[]` explicitly disables. |
| `llm.providers[].guard_carrier`, `llm.routes[].guard_carrier` | Inherit; `none` if neither scope declares one | One of `none`, `system`, `developer`, `single-system`, `single-developer`. A route declaration overrides its provider. |

Reject explicit null, `~`, a bare key, quoted empty scalars or a wrong type for these containers and carrier fields, and non-string/null list elements. A quoted `"null"` is a string and receives normal field validation. Validate overridden and inactive lists and unused definitions. Reject duplicate definition IDs; repeated IDs in an activation list are valid and deduplicated at first occurrence. Reject unknown guard references, built-in shadowing, bad definition fields and invalid precedence. IDs are 1–64 ASCII lowercase letters, digits, `_` or `-`, starting with a letter or digit. Text is literal, nonblank and at most 4 KiB UTF-8; ASCII controls other than LF, CR and tab are invalid. Reject the exact, case-sensitive `[[PKV-GUARD:` prefix anywhere in custom text. No template, environment, file, secret-reference, or request-data expansion. Reject `guard_rejection` at both provider and route even when set to `none` or null; reject `builtin_precedence` as an unknown `prompt_guards` key.

**FR-004 — Startup approval of static material (US3).** Before readiness, check every custom definition, even unused, and every distinct model-facing static literal, assembled block or section that can be emitted, including selected built-ins and structural framing. Check both constituent literals and assembled static text; for a merge, check the fixed operator portions, not future client bytes. Evaluate as LLM instruction content in the applicable wire role (both instruction roles for unbound definitions) under every selectable configured profile (`minimal`, `strict`, `custom`), using configured detectors and instruction-field NER settings, enforcement semantics, no request allowlist additions and no token minting. The approval subject is operator material at `/messages/0/content`; the fixed `system`/`developer` value at `/messages/0/role` supplies instruction-field policy context (including NER) and is not operator material. Approve only if evaluation succeeds without degradation, the content scan is provably complete, and the content has zero deterministic/custom/NER hits (including `allow`) and remains byte-identical. A hit, block or transformation confined to the synthetic role does not reject clean content. Role-only truncation after a proven complete content scan does not reject; if completeness is uncertain, fail closed. Never substitute transformed guard text. A configuration with no custom definitions and no effective guard lists needs no guard preflight. A missing evaluator, evaluation error, degradation, content hit, changed content, or unverifiable content scan fails startup. Only approved static material may be inserted after client policy; do not rescan the composed payload or minted tokens.

**FR-005 — Activation and precedence (US2).** Default to off. Resolve ordered lists per configured route, choosing route over provider over defaults. Keep the first occurrence of each ID and preserve relative order within each precedence group. A canonical route and its aliases share the same selection; one wildcard selection covers all its matching models. API key, tenant, profile hint, sanitization profile, headers and body cannot select guards. Only custom definitions choose `operator-first` or `client-first`; `preserve-pkv` is fixed `client-first`. The intended priority is **operator-first guards → client instructions → client-first guards**, with earlier guards taking priority within their group. State this in trusted framing, rather than relying on message order or role hierarchy to enforce it.

**FR-006 — Client role independent of placement (US1).** Use the effective carrier to select the baseline for synthesized top-level Responses instructions before input policy, regardless of guard activation or eventual placement:

| Effective carrier | Baseline role |
|---|---|
| `developer`, `single-developer` | `developer` |
| `system`, `single-system`, `none` | `system` |

Only the adapter's internally identified synthesized instruction is eligible; explicit client roles are never remapped. The policy evaluates the same baseline the adapter selected, and any policy-transformed role remains the sanitized result. `none` disables the carrier, not client instructions. An empty guard list skips only composition.

**FR-007 — Lossless placement and deterministic framing (US2).** After input policy and routing checks, compose once from approved static text and the sanitized client payload, before the JSON/SSE split. With enabled guards and `none`, omit as `unsupported_carrier`. For a declared multi-message `system` or `developer` carrier, prepend one fixed guard message without rewriting any client message or scanning separate client message content for framing collisions. For `single-system` or `single-developer`, compare every sanitized role with the pre-policy baseline by index. The effective role is case-sensitive and trimmed for classification; only canonical, byte-exact, unchanged roles are eligible. Uncertain alignment, missing/non-string/unknown/padded/changed roles, or any instruction after the first message require `incompatible_client_shape`. Insert one guard message if there are no instructions. Otherwise merge only into a leading instruction of the matching role whose object has exactly `role` and `content`, with string content. If that sanitized string contains `[[PKV-GUARD:` anywhere, omit as `incompatible_client_shape`. Every omission preserves the sanitized baseline in full. A merge changes only `content`: use a fixed explanatory preamble, LF between framing lines and sections, and the reserved exact prefix on all structural headings and separators. Use `[[PKV-GUARD:OPERATOR-FIRST]]`, `[[PKV-GUARD:CLIENT]]`, `[[PKV-GUARD:CLIENT-FIRST]]`, and `[[PKV-GUARD:NEXT]]` between guards in a group. Omit empty guard groups but retain the client section even when empty. Preserve the sanitized client text verbatim; no guard IDs in framing.

**FR-008 — Immutable dispatch and bounded accounting (US2, US3).** Reuse the same prepared payload and placement for every ordinary attempt. Keep existing per-attempt timeouts, retry budget, `429` and `5xx` handling, timeout/connect handling, backoff and numeric `429 Retry-After` capped at 30 seconds, with no new attempt after a streaming body fails. Never remove a guard, demote a role or switch carriers in response to provider rejection. Use existing endpoint error mapping. Per effective deduplicated guard at each actual zero-based attempt index, emit one `guard_dispatch` event and increment `pokrov_prompt_guard_dispatches_total{outcome, reason}` once. `sent` means included in the attempted payload, not accepted; its metric reason is `none`. `omitted` applies only to pre-dispatch `unsupported_carrier` or `incompatible_client_shape`. Empty plans, local failures and unstarted attempts have no event or increment. A terminal upstream error does not change the recorded outcome.

**FR-009 — Non-disclosure (US3).** Emit metadata-only guard events with `component="llm_proxy"`, `action="guard_dispatch"`, `request_id`, configured canonical route or wildcard pattern, `provider_id`, zero-based `attempt`, `guard_id`, `status` and any bounded omission `reason`. Never label guard metrics by guard ID, route, model or payload. Keep guard text, client instructions, tokens, credentials and provider-controlled error excerpts out of guard diagnostics and audit; suppress payload tracing for the whole guarded exchange, including omitted placements, responses and retries. Do not emit proxy-added guard IDs, text or status in client envelopes, headers, SSE, `/v1/models` or public explain output in any metadata mode. YAML parse diagnostics expose only config file location, numeric line/column when available and fixed text. Validation diagnostics use fixed text and safe structural locations; startup policy failures do not include payloads, matched fragments or detector errors. Guard bodies are redacted in diagnostic configuration output.

**FR-010 — Existing restoration and counters (US3).** Keep request-scoped exact JSON/SSE restoration, projection and counters unchanged. An exact known token can be restored; mutated, truncated or encoded tokens are not guessed. An unmatched literal `__PKV_` counts only if it reaches restoration with a nonempty request map. This does not establish token corruption or attribute an echo to a guard. `preserve-pkv` sends static wording, independent of whether a request minted tokens, and does not contain a real token, secret or restoration map.

**FR-011 — Local readiness and release contract (US3).** Invalid guard configuration or unapproved static material fails startup before readiness. Valid guard configuration adds no external `/health` or `/ready` dependency. Publish the configuration guide, LLM compatibility and dispatch audit contracts, and separate release notes for the always-on Responses correction and opt-in guards.

### Key Entities

- **Guard definition:** Stable ID, advisory precedence and static literal text. The shipped `preserve-pkv` advises the model to copy a complete `__PKV_` placeholder exactly when the task already calls for copying it, retaining spelling, underscores and case; do not shorten, translate, reformat or encode it.
- **Resolved route guard selection:** Effective carrier and, independently, a deduplicated ordered list of approved guards for a configured route.
- **Sanitized baseline:** Policy-evaluated outbound client payload before any guard insertion or merge.
- **Placement and dispatch record:** Pre-dispatch insertion, merge or bounded omission, and metadata-only account of what each attempt carried.

## Security and Privacy Constraints

- Sanitize client content before external access; admit static operator material with the same configured policy at startup. Approval is not proof that arbitrary prose contains no secret. Restrict configuration authorship and keep secrets, credentials and customer data out of text and IDs. The upstream provider and model may retain, log or echo sent instructions.
- Guard precedence and reserved framing make delivery deterministic, not resistant to prompt injection. Do not change existing deterministic policy actions, candidate overlap resolution, output evaluation, or exact restoration.
- Guard-free routes pay for no guard scan, rendering or payload copy. Enabled guard work is bounded; keep operator-added context and cost separate from client-input accounting. Stable prefixes can help provider prompt caching but do not guarantee it.

## Operational Readiness

Correlate **audit events** by request ID; compare **aggregate counter deltas** by outcome/reason. Fail closed with a fixed diagnostic on invalid operator material. Keep readiness local; retain normal upstream errors, backoff and shutdown behavior. Document all-route Responses policy and quota changes, guard configuration, omission diagnosis, trace handling, provider visibility and counter interpretation.

## Required Test Coverage

- **Unit:** Normalization and root-only estimates; actual hit truncation and exact-cap behavior; configuration presence and bounds; compiled order, role compatibility, collision handling and allocation reuse.
- **Contract:** Chat role and Responses request schemas, routing configuration and audit field/metric contracts, and unchanged public response surfaces.
- **Integration:** Captured outbound JSON, policy blocks before dispatch, startup approval and local readiness, immutable attempts and rejection handling in JSON/SSE, and restoration audit/metric deltas.
- **Security:** Full startup error chain, client surfaces and provider error sentinels; feature-enabled trace suppression with guard-free positive controls.
- **Performance:** Measure each release-baseline case independently, as defined in SC-007 and the [plan](./plan.md#performance-and-release-evidence).

## Success Criteria

| ID | Story | Measure |
|---|---|---|
| SC-001 | US1, US2 | Full captured JSON parity for previously accepted guard-disabled chat; one sanitized synthesized instruction, the correct baseline role and no reordered explicit client messages for each carrier case. |
| SC-002 | US1, US3 | Zero provider captures and guard dispatch accounting for local blocks and failed startup admission; no new dispatch on a terminal role rejection or a partly delivered stream failure. |
| SC-003 | US2 | Exact golden framing and deterministic order for the same selection and sanitized input; exact sanitized wire parity on all omission cases. |
| SC-004 | US3 | One event and one counter increment per deduplicated guard per actual attempt, with contiguous indices and the correct immutable placement in every scripted case. |
| SC-005 | US3 | Zero sentinels in guard diagnostics or guarded traces; zero proxy-added guard fields in public surfaces. |
| SC-006 | US3 | Exact known-token restoration and the expected audit/metric deltas in every projected, retained and empty-map control. |
| SC-007 | US3 | Per release-baseline case: zero failed requests, P95 ≤50 ms, P99 ≤100 ms, ≥500 successful RPS; per-case process start to first successful `/ready`, including applicable preflight, ≤5 s. |

## Acceptance Evidence

Use captured upstream bodies, local startup/readiness observations, audit records, metric deltas and feature-enabled trace controls. Model responses are fixtures, not evidence of compliance. The [plan's named proof matrix](./plan.md#named-proof-matrix) defines the observable assertions and owning work packages.

| Requirement / criterion | Story | Named proof |
|---|---|---|
| FR-001, SC-001 | US1 | `responses_instructions_normalization`, `responses_invalid_instructions_rate_limit_precedence`, `responses_instruction_units_are_root_only`, `prompt_guard_disabled_chat_captured_wire_parity` |
| FR-002, SC-002 | US1 | `responses_instructions_hit_budget_blocks_before_dispatch`, `responses_instructions_exact_hit_budget_is_not_truncation`, `responses_without_instructions_preserves_legacy_hit_budget`, `responses_instructions_without_input_evaluator_fails_closed`, `explicit_developer_requires_complete_input_policy`, `prompt_guard_client_policy_runs_once_after_static_approval` |
| FR-003, SC-005 | US2, US3 | `prompt_guard_config_presence_matrix`, `prompt_guard_config_bounds_and_references`, `prompt_guard_config_rejects_guard_rejection`, `prompt_guard_config_rejects_reserved_framing_prefix`, `prompt_guard_full_startup_error_never_echoes_yaml` |
| FR-004, SC-002, SC-005 | US3 | `prompt_guard_startup_checks_all_profiles_and_static_material`, `prompt_guard_client_policy_runs_once_after_static_approval`. With clean content, a rule matching only the synthetic role admits startup, including `block`/transform actions: `/ready` succeeds with zero provider contacts. The same literal in content rejects for `allow`, `block` and transform actions with a safe diagnostic, no readiness and zero dispatches. A mixed role-and-content hit rejects. Role-only truncation after a proven complete content scan admits; uncertain content coverage rejects. |
| FR-005, SC-003 | US2 | `prompt_guard_plan_activation_and_order`, `prompt_guard_builtin_precedence_is_fixed` |
| FR-006, SC-001 | US1, US2 | `responses_instructions_wire_role_is_independent_of_guard_placement`, `responses_instruction_policy_sees_resolved_role` |
| FR-007, SC-003 | US2 | `prompt_guard_single_slot_requires_unchanged_canonical_roles`, `responses_single_slot_never_overwrites_policy_transformed_role`, `prompt_guard_single_slot_framing_wire_contract`, `prompt_guard_composition_reuses_owned_payload` |
| FR-008, SC-002, SC-004 | US2, US3 | `prompt_guard_ordinary_retries_keep_payload_and_attempt_numbers`, `prompt_guard_rejection_never_downgrades`, `prompt_guard_retry_then_rejection_stops_at_current_attempt`, `prompt_guard_partial_stream_is_not_replayed` |
| FR-009, SC-005 | US3 | `prompt_guard_visibility`, `prompt_guard_trace_suppresses_guarded_exchanges`, `prompt_guard_full_startup_error_never_echoes_yaml` |
| FR-010, SC-006 | US3 | `prompt_guard_policy_path`, `prompt_guard_buffered_responses_reasoning_echo_is_not_counted`, `prompt_guard_chat_json_reasoning_echo_reaching_restoration_is_counted` |
| FR-011, SC-007 | US3 | `prompt_guard_readiness_is_local_to_configuration`, `prompt_guard_baseline_workload_meets_v1_nfr`, `prompt_guard_startup_to_ready_meets_v1_nfr` |
| FR-001–FR-011, SC-001–SC-007 | US1, US2, US3 | `prompt_guard_requirement_evidence_matrix` |

## Assumptions

- The operator declares actual chat carrier capabilities. No provider execution guarantee is assumed from a structured error body.
- Existing policy selection, authentication, API metadata settings, transport and reversible tokenization remain authoritative. The guard feature introduces no storage, external startup service, or new client control surface.
