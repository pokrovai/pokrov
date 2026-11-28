# Prompt Guard Dispatch Contract

**Feature**: `016-prompt-guards`  
**Status**: Approved for implementation (2026-11-27)  
**Scope**: Operator-facing accounting for opt-in route guards. This contract defines metadata only; it does not define guard text, framing, or client-visible fields.

## Purpose

Every actual upstream attempt on a guarded route records which effective guards were included in the attempted payload and which were omitted. Operators use these records to diagnose delivery and placement without reading request or response payloads. Dispatch accounting is advisory: `sent` means the guard was present in the attempted body, not that the provider accepted it or that the model followed it.

## Event identity

- Audit events use `component="llm_proxy"` and `action="guard_dispatch"`.
- One event is emitted per effective deduplicated guard per actual zero-based attempt index.
- Guard-free routes, empty plans and local failures that never dispatch produce zero events.
- Dispatch events are separate from the terminal request audit event; neither replaces nor implies the other.

## Attempt index

- `attempt` is the actual zero-based index of an upstream dispatch performed by the existing transport loop, starting at `0` for the first submitted attempt.
- Ordinary retries increment the index. A retry captures the same prepared payload and placement.
- A terminal provider rejection, a partially delivered stream or a local error after a dispatch preserves the status already recorded for that attempt; it does not rewrite `sent` as `omitted` and does not create a later attempt.
- Local failures that happen before a submission (policy block, route or credential failure, guard composition failure) have no attempt index because no attempt exists.

## Configured route identity

- `route` is the configured canonical model for exact and alias matches.
- `route` is the configured wildcard pattern for wildcard matches, never the client-requested model text.
- Aliases share the canonical route's plan and therefore its configured route identity.
- A configured wildcard uses one plan for every requested model it matches.

## Field allowlist

Only the following fields may appear on a `guard_dispatch` event:

| Field | Type | Meaning |
|---|---|---|
| `component` | string | Always `llm_proxy`. |
| `action` | string | Always `guard_dispatch`. |
| `request_id` | string | Correlates with the terminal audit and other request events. |
| `route` | string | Configured canonical model or wildcard pattern. |
| `provider_id` | string | Configured provider that received the attempt. |
| `attempt` | integer | Actual zero-based upstream attempt index. |
| `guard_id` | string | Configured ID of one effective deduplicated guard. |
| `status` | string | `sent` or `omitted`. |
| `reason` | string | Present only for `omitted`; one of the bounded reasons below. |

Operators must not add guard text, client instructions, tokens, credentials, provider error excerpts, model output, request bodies, response bodies or arbitrary provider-controlled metadata to this event. Guard metrics must not use guard ID, route, model, request ID, provider or payload values as labels.

## Outcome and reason pairs

Exactly three `(status, reason)` pairs are valid:

| Status | Reason | Meaning |
|---|---|---|
| `sent` | `none` | The guard's approved text was included in the attempted payload. |
| `omitted` | `unsupported_carrier` | The route has a nonempty guard selection but its effective carrier is `none`, so the sanitized baseline is sent unchanged. |
| `omitted` | `incompatible_client_shape` | A single-slot carrier found an instruction, role or leading shape it cannot merge into safely, so the sanitized baseline is sent unchanged. |

No other pair is emitted. In particular, provider rejection, upstream status or model behavior never changes `sent` into `omitted`, and a guard is never reported with an inferred reason. Each event carries the first applicable reason after composition; the fixed set above bounds diagnostics.

A transport failure before any HTTP response is still an attempted dispatch and remains `sent`. `sent` means the prepared body was included in an attempted HTTP request, not that the provider received, accepted or executed it.

## Zero-event cases

- The resolved route has no guards: either the effective list is empty, the route has no configured selection, or guards were explicitly disabled with `[]`.
- Startup fails guard validation or static-material approval: the runtime never becomes ready and dispatches nothing.
- A request is denied locally before dispatch: authentication, rate limiting, request validation, route resolution, credential resolution, input policy or guard composition failures all produce zero dispatch events.
- A request has a plan but a composition omission occurs before any dispatch: omission is recorded only at each actual attempt, so zero attempts means zero events.
- An output-policy failure after a successful response also adds no dispatch events; the attempt is already accounted for.

## Separation from the terminal request audit

- The terminal `LLMAuditEvent` remains one event per request. It reports the request's final action, retained rule hits, block status, upstream status (when an attempt exists), counters and duration.
- `guard_dispatch` events are per attempt and per guard. They carry no final action, hit count, token counts or response status.
- A guard-dispatch record never stands in for the terminal audit, and the terminal audit never lists individual guards.
- Both records use `request_id` for correlation. Aggregate counters are compared as deltas; individual events are inspected by request ID.

## Metrics

- `pokrov_prompt_guard_dispatches_total{outcome, reason}` increments once per dispatch event.
- The only label pairs are `sent/none`, `omitted/unsupported_carrier` and `omitted/incompatible_client_shape`.
- The collector uses fixed label values and no identifying labels. Operators correlate counts with events by `request_id`; the counter itself is aggregate only.

## Operator examples and deployment contract

The following `llm` block is runnable. It shows a compatible explicit route, an inherited provider list, an explicit `guards: []` route, and defaults that stay guard-free because `llm.defaults.guards` is omitted.

```yaml
llm:
  prompt_guards:
    definitions:
      - id: repo-conventions
        precedence: client-first
        text: "Follow the repository conventions when they apply."
  providers:
    - id: openai
      base_url: https://api.openai.com/v1
      auth:
        api_key: env:OPENAI_API_KEY
      guard_carrier: single-system
      guards: [preserve-pkv]
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: openai
      enabled: true
    - model: gpt-4o-mini-explicit
      provider_id: openai
      guard_carrier: system
      guards: [preserve-pkv, repo-conventions]
      enabled: true
    - model: gpt-4o-mini-free
      provider_id: openai
      guards: []
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: true
```

- Lists resolve route, then provider, then `llm.defaults.guards`; missing inherits, a present list replaces, and `[]` explicitly disables composition. `gpt-4o-mini` inherits the provider's `[preserve-pkv]` and `single-system`; `gpt-4o-mini-free` inherits the carrier but sends no guard bytes.
- Carriers are `none`, `system`, `developer`, `single-system` or `single-developer`. The effective carrier also selects the synthesized `/v1/responses` instruction baseline (`developer` for the two developer carriers, `system` otherwise). An empty list does not change that baseline.
- Built-in precedence is fixed: `preserve-pkv` is always `client-first`. Custom definitions choose `operator-first` or `client-first`; `builtin_precedence` is not configurable and fails startup.
- Startup admission applies to operator content, not to the fixed synthetic role. Any content hit, including `allow`, changed content, evaluator failure or degradation, or unverifiable content scan rejects admission. A role-only finding does not. Startup approval is not a dispatch: it produces no request audit, guard dispatch event, guard counter increment or provider probe. Transformed guard text is never substituted.
- Valid guards add no external readiness dependency: `/health` and `/ready` stay local. Guard text adds no client rate-limit units, but providers may bill for the extra prompt tokens; stable prefixes may help provider prompt caching without a guarantee.
- Guards are advisory, not a security control. The provider and model can retain, log or echo all sent text. Restrict configuration authorship and keep secrets and customer data out of definitions and IDs.
- A route with a nonempty plan suppresses request, JSON-response and buffered-SSE payload tracing for every attempt, including omitted placements. Guard-free routes keep the existing debug tracing.
- Events are per attempt and per guard; counters are aggregate. Reproduce a single request from its `request_id` events, then compare counter deltas for fleet totals. A retry keeps the same body and placement while advancing `attempt`.
- Canary one compatible route with `guards: [preserve-pkv]` and `guard_carrier: system` before widening a selection. There is no hot reload; restart through the config-load path. To disable one route, set `guards: []` and restart. Clearing defaults does not override a provider or route list. To roll back, restore binary and YAML together; no operation retracts material already sent, and no guard setting makes the always-on Responses instruction correction optional.

## Non-disclosure

- Dispatch events and metrics never contain operator guard bodies, client instructions, request or response text, tokens, credentials or provider error text.
- Guard IDs are configured identifiers, not user or model input.
- Client envelopes, response headers, SSE streams, `/v1/models` and public evaluation output never expose proxy-added guard IDs, statuses or omission reasons.
- When a guarded route is active, whole-exchange payload tracing is suppressed, including omitted placements and retries.
