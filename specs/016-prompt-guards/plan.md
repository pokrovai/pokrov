# Pokrov Prompt Guards Implementation Plan

**Goal:** Preserve client `/v1/responses` instructions on every route, and let operators independently enable advisory LLM prompt guards without weakening sanitization or exposing guard policy through the client API.  
**Architecture:** Normalize and sanitize client content first. Compile operator guard lists into immutable route plans at startup. Compose once at the shared outbound chat boundary. Let the transport audit each dispatch and make the narrowly permitted compatibility fallback.  
**Tech stack:** Rust 2021, Serde YAML/JSON, Tokio, reqwest, Axum, and the existing Cargo unit, contract, and integration test targets.  
**Spec:** `specs/016-prompt-guards/spec.md`

## Repository and reference check

| Spec reference or assumption | Finding and consequence |
|---|---|
| `crates/pokrov-proxy-llm/src/normalize.rs` and `types.rs` | Both exist. `normalize_responses_payload` reconstructs a chat payload without `instructions`. `ALLOWED_ROLES` excludes `developer`; `normalize_message` also hard-codes the role list in its error message. Change both, not just the constant. |
| `crates/pokrov-proxy-llm/src/handler/mod.rs` | Correct shared boundary. `handle_responses` translates before calling `handle_chat_completion_for_endpoint`. That common handler evaluates input policy, applies the wildcard model veto, selects credentials, then branches to JSON or streaming. No second sanitizer or endpoint-specific composer is needed. |
| `crates/pokrov-proxy-llm/src/trace.rs` | The sink exists, but changing it alone is insufficient. Request tracing happens per attempt in `upstream.rs`; JSON response tracing occurs in `handler/mod.rs`; `handler/streaming.rs::finalize_buffered_sse` constructs a trace copy before calling the sink. Guarded exchanges must bypass all three. |
| “Within the original deadline” | `upstream.rs` currently sets `route.timeout_ms` **per attempt** in separate JSON and stream loops. It also retries certain statuses and transport failures. An outer “retry without guards” call would reset both the timeout and retry budget. Task 6 puts downgrade handling inside dispatch. |
| Responses input accounting | `pokrov-api/src/handlers/responses.rs::estimate_responses_token_units` currently counts `input`, not top-level `instructions`. Once forwarded, instructions are client input; count them without charging the caller for proxy-added guard text. |
| Provider capabilities | `model/llm.rs` has `upstream_path`, not a wire-protocol adapter or role-capability declaration. The `008-proxy-ux-solution` contracts describe roadmap features, including native passthrough and provider transforms; they are not evidence those transports exist. Do not infer capabilities from an endpoint path, host, or provider ID. |
| Links, line references, release notes | The spec has **no numerical line references** to refresh. Its four source links name valid repository-root paths, but as Markdown links from `specs/016-prompt-guards/spec.md` they need a `../../` prefix. The release workflow uses GitHub-generated notes; provide release text in the feature directory and PR rather than assuming a root changelog exists. |

The checks above were read-only source inspection. No code, tests, builds, or file changes were performed.

## Global Constraints

- Ship **Task 1 independently** of the guard feature. With no guard configuration, chat requests retain their existing wire behavior, and Responses requests retain their newly supported client instructions.
- Guards are off by default. Only operator configuration selects them. No selection by API key, tenant, profile, header, or request body; no MCP changes, prompt-injection detection, mandatory delivery, or native Responses transport.
- Guard text is trusted, literal, and potentially visible to the model and upstream provider. Never expand it, sanitize it, put credentials into it, or promise to prevent the model from repeating it. Metadata-only audit is not a confidentiality mechanism against the upstream.
- Keep the two source classes distinct: **sanitize client instructions even when they look like a guard; never rescan operator text or minted placeholders during outbound composition.** Preserve existing output policy and exact request-scoped JSON/SSE restoration.
- No guard metadata in client responses, headers, SSE, `/v1/models`, or public explain data. Do not change an existing public envelope to implement internal audit.
- Commands below are focused verification commands **for implementation**, not reported test results. New test names are specified deliberately so Cargo filters select the intended tests.

## Review Focus

| Risk | Owning proof |
|---|---|
| Enabling guards accidentally enables client instructions, or bypasses policy on them | Task 1: captured guard-disabled Responses request and block-before-dispatch test; Task 7 repeats with guards enabled. |
| A profile switch, alias, or wildcard changes the effective guard list | Tasks 2–3: replacement/inheritance and shared compiled-plan identity; Task 7: real request with a changed profile hint. |
| A guard changes client roles, tool pairing, structured messages, or token spelling | Tasks 4 and 7: compare complete sanitized wire payloads, not just matching substrings. |
| A timeout, unrelated `400`, or partially delivered stream triggers a second unguarded execution | Task 6: upstream captures, attempt counts, and an explicit pre-execution rejection classifier. |
| Payload trace or ordinary error logging discloses guard text | Tasks 5–7: feature-enabled positive/negative trace controls, provider error echoes, and request-ID-correlated audit. |

### Task 1: Preserve and sanitize client instructions independently of guards

**Depends on:** None. Independently releasable.  
**Files:**
- Modify: `crates/pokrov-proxy-llm/src/{normalize.rs,types.rs}`, `crates/pokrov-api/src/handlers/responses.rs`.
- Modify: `specs/007-codex-agent-compat/contracts/codex-responses-api.yaml`, `specs/003-llm-proxy/contracts/llm-proxy-api.yaml`, `README.md`.
- Test: unit tests in the changed modules; `tests/integration/{responses_compat_happy_path.rs,responses_policy_block_path.rs}`; `tests/contract/responses_api_contract.rs`.

**Interfaces:** Keep `normalize_responses_payload(&str, Value) -> Result<Value, LLMProxyError>`. Its output is the ordinary **client-originated** chat payload passed to `normalize_request`. Do not introduce a separate trusted instruction field.

- [ ] Add `responses_instructions_*` tests for absent, `null`, `""`, a nonempty string with significant whitespace, and invalid scalar/object/array types. Validate `input` independently: instructions alone do not make an otherwise invalid request valid.
- [ ] Run `cargo test -p pokrov-proxy-llm --lib responses_instructions` → expect failure because instructions are dropped and invalid types are ignored.
- [ ] Translate a nonempty string into one leading `{"role":"system","content":…}` message. Preserve its text exactly; do not send a second copy as top-level `instructions`. Leave the existing Responses input subset intact. Accept `developer` as ordinary client chat input using existing content validation and policy evaluation; update the error text and chat role contract.
- [ ] Add the new client text to the Responses API rate-limit estimate with saturating addition. Keep the estimate unchanged when instructions are absent. Update the Responses request contract and the README compatibility note.
- [ ] Capture actual upstream messages using `MockProviderHandle::captured_requests()`: instructions undergo the same configured transformation as user text; a blocking match only in instructions results in `403` and **zero** upstream requests. Verify the client’s remaining messages are unchanged and ordered.
- [ ] Run the unit command above, `cargo test -p pokrov-api --lib responses_instructions`, `cargo test -p pokrov --test integration responses_instructions`, and `cargo test -p pokrov --test contract responses_api_contract` → expect the new and existing selected cases to pass.

**Acceptance:** A stock configuration honors and sanitizes Responses instructions, invalid instructions are rejected rather than lost, and no part of this change requires a guard configuration or transport change.

### Task 2: Define the bounded configuration and validate it at load

**Depends on:** None.  
**Files:**
- Create: `crates/pokrov-config/src/model/prompt_guards.rs`.
- Modify: `crates/pokrov-config/src/{model/mod.rs,model/llm.rs,validate.rs,validate_tests.rs,loader.rs}`, `specs/003-llm-proxy/contracts/llm-routing.schema.yaml`.
- Migrate affected config literals in `crates/pokrov-proxy-llm/src/{routing.rs,handler/streaming/trace_tests.rs}` and `crates/pokrov-runtime/src/bootstrap.rs`.
- Test: loader and validator modules; `tests/contract/runtime_config_contract.rs`.

**Interfaces:** Add `GuardPrecedence`, `GuardCarrier`, and `PromptGuardDefinition` to the config model. Use the following operator-facing shape consistently in YAML, schema, tests, and docs:

| Field | Meaning |
|---|---|
| `llm.prompt_guards.definitions[]` | Custom `{id, precedence, text}` entries. `text` is a literal string. |
| `llm.prompt_guards.builtin_precedence` | Optional precedence overrides for known built-ins; no built-in text overrides. `preserve-pkv` defaults to `client-first`. |
| `llm.defaults.guards`, `llm.providers[].guards`, `llm.routes[].guards` | Ordered ID lists. Missing inherits; `[]` explicitly disables; a present list replaces rather than appends. |
| `llm.providers[].guard_carrier`, `llm.routes[].guard_carrier` | Declared chat capability: `none`, `system`, `developer`, `single-system`, or `single-developer`. Route overrides provider. Without a declaration, treat the carrier as unsupported. `system` is the ordinary choice for a compatible chat provider. |

- [ ] Write `prompt_guard_config_*` loader and validation tests first. Run `cargo test -p pokrov-config --lib prompt_guard_config` → expect the new assertions to fail before implementation.
- [ ] Use optional lists rather than default-empty vectors at inheritable scopes. Reject malformed lists, including explicit `null`, so a typo cannot silently inherit. Reject unknown references even on overridden or disabled scopes, duplicate definition IDs, built-in shadowing, invalid precedence/carrier values, blank custom text, and unsupported fields inside the new guard definitions. Repeated **activation** IDs are allowed and deduplicated in Task 3.
- [ ] Adopt explicit implementation bounds: 64 custom definitions; IDs of 1–64 ASCII lowercase letters, digits, `_`, or `-`, starting with a letter or digit; 4 KiB UTF-8 per text; 16 entries per activation list before deduplication. Reflect byte limits in runtime validation and document them in the schema where JSON Schema character limits differ. Test exact boundaries and multibyte overflow.
- [ ] Do not pass guard strings through `resolve_secret_ref` or any template facility. Test literal `env:…`, `file:…`, and `${…}` within valid text. Avoid derived `Debug` exposing guard bodies through enclosing config structs. Guard validation and deserialization diagnostics must report the config location or a validated ID, never an offending text body; include a sentinel leakage test.
- [ ] Update the existing routing schema and all affected struct literals in the same change. Do not enable guards in the default example or broaden existing schemas as unrelated cleanup.
- [ ] Run the config test command and `cargo test -p pokrov --test contract runtime_config_contract` → expect pass, including existing guard-free configs.

**Acceptance:** Configuration is deterministic and validated before serving traffic. Built-in precedence is configurable without permitting built-in replacement. Neither a secret reference nor request data can supply guard text.

### Task 3: Compile one immutable guard plan per configured route

**Depends on:** Task 2.  
**Files:**
- Create: `crates/pokrov-proxy-llm/src/guards.rs`.
- Modify: `crates/pokrov-proxy-llm/src/{lib.rs,routing.rs,types.rs}` and affected `RouteResolution` fixtures in `upstream.rs` and `handler/streaming/trace_tests.rs`.
- Test: `routing.rs` and `guards.rs`.

**Interfaces:** `CompiledGuardPlan` owns the effective carrier, stable deduplicated IDs, and preframed instruction text. Add `guard_plan: Option<Arc<CompiledGuardPlan>>` to the route records and `RouteResolution`. `None` means **no enabled guards**; a nonempty plan with carrier `none` is different and must be auditable as omitted.

- [ ] Add `prompt_guard_plan_*` tests, then run `cargo test -p pokrov-proxy-llm --lib prompt_guard_plan` → expect failure until route plans exist.
- [ ] Compile in `ProviderRouteTable::from_config` / `build_route_map`, not `resolve`. Select the most specific present list, deduplicate at first occurrence, then stable-partition by precedence. Within each group preserve configured order. Compile the shipped PKV text once from the spec, without real placeholder examples or restoration data.
- [ ] Frame the text explicitly: operator-first guidance takes priority over conflicting client instructions; client-first guidance yields; within each group earlier instructions take priority. Use stable separators, no timestamps or request values, and no guard IDs in model-facing framing.
- [ ] Share one plan between a canonical route and its aliases; attach one plan to each wildcard route record, never a cache entry keyed by requested model. Guard-free resolutions carry `None`. Do not expose the plan through `ModelCatalogEntry`.
- [ ] Run the unit command → expect pass. Assert ordering using interleaved precedence groups and repeated IDs, explicit `[]`, carrier overrides, shared alias plan identity, and distinct model names resolving to the same wildcard plan.

**Acceptance:** Route resolution only obtains an already compiled plan. It does not look up definitions, inspect identities, render text, or allocate a list. Changing `metadata.profile` cannot affect activation.

### Task 4: Implement lossless chat composition and establish fallback provenance

**Depends on:** Task 3.  
**Files:**
- Create: `crates/pokrov-proxy-llm/src/guards/compose.rs`.
- Modify: `crates/pokrov-proxy-llm/src/guards.rs`.
- Test: unit tests beside the composer.

**Interfaces:** `compose_chat_guards(payload: &mut Value, plan: &CompiledGuardPlan) -> GuardPlacement`. `GuardPlacement` distinguishes `InsertedLeading { role }`, `MergedLeading`, and `Omitted(reason)`. It records **what Pokrov changed**, not an inference from an ID, text match, or marker in the payload.

- [ ] Add table-driven `prompt_guard_compose_*` tests. Run `cargo test -p pokrov-proxy-llm --lib prompt_guard_compose` → expect failure for missing composition.
- [ ] For declared multi-instruction `system` or `developer` carriers, prepend one preframed message and preserve every original message, role, content block, and tool-call association. Do not parse the prefix out of client text or allocate a second full payload.
- [ ] For a single-instruction carrier: insert when there is no existing instruction; merge only into a compatible leading message of the same role with plain string content and unambiguous client semantics. Preserve the original text verbatim in a distinct client section. If multiple, structured, named/incompatible, or mid-conversation instructions would need rewriting, return `Omitted(incompatible_client_shape)` without mutation. A `none` carrier returns `Omitted(unsupported_carrier)`.
- [ ] Supply a narrow undo operation for **a separately inserted leading message only**, available to the transport after a proven rejection. Do not undo a merge by searching or replacing text. No user-role fallback, arbitrary JSON paths, empty `instructions` field, or native Responses renderer.
- [ ] Run the unit command → expect pass. For insertion, removing the identified insertion must yield equality with the original sanitized JSON. For omission, assert equality without an undo. Include client text identical to guard text and an assistant tool-call turn followed by its tool result.

**Acceptance:** Each carrier either preserves client content and structure or omits the guard. The transport can distinguish a removable proxy-only field from a client-owned or mixed field without retaining an unsanitized request.

### Task 5: Wire composition, attempt audit, and trace suppression into the live path

**Depends on:** Tasks 1 and 4.  
**Files:**
- Modify: `crates/pokrov-proxy-llm/src/{handler/mod.rs,handler/streaming.rs,upstream.rs,audit.rs,guards.rs}`.
- Test: `crates/pokrov-proxy-llm/src/handler/streaming/trace_tests.rs`, `tests/integration.rs`, new `tests/integration/prompt_guard_dispatch.rs`.

**Interfaces:** Prepare one owned outbound payload and its `GuardPlacement` in the common handler. Pass that state to both upstream execution paths. Add `GuardDispatchAudit<'a>` in `audit.rs` with `request_id`, configured route identity, provider ID, attempt number, guard ID, `sent|omitted`, and an optional bounded omission reason. This event is distinct from the terminal `LLMAuditEvent` and from response metadata.

- [ ] Add `prompt_guard_dispatch_*` and `prompt_guard_trace_*` cases; run the two commands below → expect failure because there is no guard on the wire, no attempt audit, and tracing currently captures the exchange.
- [ ] Compose after input policy, tool-definition restoration, wildcard veto, model selection, and credential checks; before the JSON/SSE branch. Use the sanitized payload, not `envelope.original_payload`. Skip composition entirely for `None`. Keep client-unit accounting upstream of this step.
- [ ] Emit an event per effective guard at **each actual dispatch attempt**, including ordinary transport retries. Use configured canonical route or configured wildcard pattern, never a client-supplied wildcard model value. No dispatch means no guard event. `sent` means included in the dispatched request, not received, accepted, obeyed, or enforced.
- [ ] Make the entire exchange trace-ineligible when its route has a nonempty guard plan, including initially omitted guards and later fallback attempts. Gate before creating scrubbers or buffered trace copies used only for tracing. Keep normal response secret scrubbing and restoration intact. Extend existing redacted-diagnostics handling so guard-enabled routes never log upstream-controlled error text, response headers, or nested error details that could echo instructions.
- [ ] Run `cargo test -p pokrov --test integration prompt_guard_dispatch` and `cargo test -p pokrov-proxy-llm --lib --features llm_payload_trace prompt_guard_trace` → expect pass. Include guard-free trace controls so an empty trace file alone cannot pass the test.

**Acceptance:** JSON and SSE send the same prepared instructions. A blocked request has zero dispatches/events; unsupported routes send normal sanitized input and record omission. Neither attempt auditing nor debug tracing adds anything to the public response.

### Task 6: Implement one safe compatibility fallback without resetting dispatch state

**Depends on:** Task 5.  
**Files:**
- Create: `crates/pokrov-proxy-llm/src/upstream/guard_rejection.rs`.
- Modify: `crates/pokrov-proxy-llm/src/{upstream.rs,guards.rs}` and the Task 2 capability config/schema if a rejection dialect is declared separately from the carrier.
- Test: classifier tests in the new module; `tests/common/llm_proxy_test_support.rs`; new `tests/integration/prompt_guard_rejection.rs`, registered in `tests/integration.rs`.

**Interfaces:** A shared transport decision takes the selected adapter’s rejection contract, HTTP status, bounded structured error data, actual `GuardPlacement`, and dispatch state. Its only downgrade decision is `RetryWithoutInsertedGuard`. Generic chat compatibility alone is **not** a rejection contract.

- [ ] Add a scripted upstream case that records all requests, returns a structured validation rejection on the first, and succeeds on the next. Add negative cases. Run `cargo test -p pokrov --test integration prompt_guard_rejection` → expect failure until guarded dispatch can recognize a safe downgrade.
- [ ] Explicitly identify the supported rejection dialect in config/schema and docs; default to **no replay** for generic providers. For an opted-in OpenAI-style pre-execution validation contract, require the documented validation status/type, unsupported-value code, and exact indexed parameter for the **proxy-inserted** `messages[0].role`. Require the configured adapter contract to designate that tuple as pre-execution. A generic `400`, a human-readable “developer unsupported” message, or an error about a client field is insufficient. Parse only bounded error bytes, never log them; oversized, malformed, or unrecognized responses take the ordinary error path.
- [ ] Share the dispatch decision between JSON and SSE before any success body or stream is exposed. For a qualifying rejection, remove only the recorded inserted message and dispatch the same sanitized payload once. Do not recompose, resanitize, reroute, or switch credentials. For merged instructions, decline fallback. Audit the first attempt `sent` and the second `omitted` with a bounded `carrier_rejected` reason.
- [ ] Track a monotonic dispatch number, ordinary retry budget, a single-use downgrade flag, and the original guarded upstream deadline. Include rejection-body reads, waits, and the fallback in the remaining time. Do not start an unguarded attempt after an ambiguous execution or allow another unguarded dispatch through an inner retry loop. Never initiate downgrade for a timeout, redirect, rate limit, server error, accepted response, or mid-stream failure. Preserve legacy transport behavior on guard-disabled routes.
- [ ] Run the integration command and `cargo test -p pokrov-proxy-llm --lib guard_rejection` → expect pass. Assert complete payload equality between the fallback body and the expected sanitized unguarded request, exact attempt counts, unchanged client instructions, and no replay when the deadline is exhausted.

**Acceptance:** The one positive case has evidence of both **pre-execution rejection** and **Pokrov ownership of the rejected field**. Every ambiguous case fails normally or follows existing same-payload retry policy; it never silently drops guards to retry.

### Task 7: Prove the boundary end to end and publish the operating contract

**Depends on:** Tasks 1–6.  
**Files:**
- Create: `tests/integration/prompt_guard_policy_path.rs`, `tests/security/prompt_guard_visibility.rs`, `specs/016-prompt-guards/contracts/dispatch-audit.md`, `specs/016-prompt-guards/release-notes.md`.
- Modify: `tests/{integration.rs,security.rs}`, `docs/configuration.md`, `config/pokrov.example.yaml`, `README.md`, and the four relative links in `specs/016-prompt-guards/spec.md`.
- Reuse: `tests/common/llm_proxy_test_support.rs` and LLM fixtures/patterns from `tests/integration/reversible_tokenization_path.rs`.

**Interfaces:** Test through public HTTP endpoints, captured upstream JSON, existing request-ID correlation, and operator log/trace sinks. Do not add a public inspection endpoint or a model-dependent test.

- [ ] Add `prompt_guard_policy_path` and `prompt_guard_visibility` tests and run their commands below. Where earlier tasks already satisfy an assertion, retain it as a cross-boundary regression test rather than changing working behavior to force a red result.
- [ ] Configure custom rules that match a client marker, a string also used in static guard text, and token-shaped input. On the captured upstream request, prove the client marker was substituted, the minted PKV token is intact, the guard literal is unchanged, and a caller-supplied lookalike received ordinary policy handling. An exact echo restores; a changed token does not. Exercise JSON and SSE and verify Responses instructions are present exactly once with guards both on and off.
- [ ] Verify changing `metadata.profile` cannot change the guard list. Check success and error responses, headers, SSE framing, and metadata-enabled/suppressed modes for **proxy-added** policy disclosure. Use a non-echo success response for this assertion: a model echoing text is an upstream exposure, not a proxy metadata field. Correlate audit by request ID; assert IDs/status are present only there, and no text, tokens, credentials, or client instructions appear in diagnostics.
- [ ] Document exact config examples: opt in one compatible route; inherit on another; explicitly disable with `[]`; configure conflicting precedence groups; diagnose an omission by request ID. Explain byte bounds, static trust boundary, upstream logging/model echoes, prompt-cache invalidation, token cost, trace suppression, and lack of enforcement. Keep example guards disabled by default.
- [ ] Publish separate release notes for **always honored client instructions** and **opt-in prompt guards**. Record the dispatch audit field/meaning table and rejection allowlist. Do not document `008` roadmap items as implemented.
- [ ] Run `cargo test -p pokrov --test integration prompt_guard_policy_path`, `cargo test -p pokrov --test security prompt_guard_visibility`, and `cargo test -p pokrov --test integration reversible_tokenization_path::llm_json_round_trip_tokenizes_upstream_and_restores_client_response` → expect pass. Include the focused trace-enabled command from Task 5 in release verification.

**Acceptance:** A reviewer can determine what was sent, why a guard was omitted, and whether client data was sanitized from captured requests and safe audit records—without model cooperation, exposing guard text, or changing MCP behavior.

## Dependency / Execution Order

```text
Task 1 ───────────────────────┐
                              ├─ Task 5 → Task 6 → Task 7
Task 2 → Task 3 → Task 4 ─────┘
```

Task 1 can be released on its own. Tasks 1 and 2 may be developed in parallel; Task 3 also touches `types.rs`, so integrate Task 1’s role change before merging that file. Tasks 2–6 form the guard feature: do not publish activation docs or enable a deployment until dispatch, audit, trace suppression, and fallback safety are present together.

## Rollout and rollback

1. **Roll out the compatibility correction separately.** Previously ignored client instructions may now affect output, trigger a policy block, or consume client quota. Announce this even for installations that will never enable guards. Disabling guards does **not** revert it.
2. **Canary one explicitly compatible route.** Start with `preserve-pkv`, `client-first`, no rejection replay, and no custom text. Inspect metadata-only dispatch events, upstream validation failures, latency, and existing restored/unrestored counters. Those counters describe literal matching, not model compliance.
3. **Disable at the correct scope.** Set an affected route’s `guards: []` and redeploy/restart through the existing config-load path. Clearing only the global list does not override a provider or route that explicitly enables guards. No hot reload or emergency client header is part of this feature.
4. **For binary rollback**, restore the previous compatible config as well as the binary; do not rely on an older loader to reject unknown guard keys. A full binary rollback past Task 1 also restores the old behavior of dropping Responses instructions. Neither rollback can retract text already seen or retained by an upstream provider.