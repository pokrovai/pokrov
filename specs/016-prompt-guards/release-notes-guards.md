# Release Note: Opt-in Prompt Guards

**Feature**: `016-prompt-guards` (US2, US3)
**Status**: Opt-in; disabled unless a route resolves a nonempty guard list

## What changed

Pokrov can now deliver operator-authored advisory prompt guards on a resolved LLM route. The feature ships with the always-on Responses correction described in [release-notes-responses.md](./release-notes-responses.md); neither release is a substitute for the other.

- `llm.prompt_guards.definitions` declares up to 64 static definitions. Each definition has exactly `id`, `precedence` and literal `text`. IDs are configured identifiers, never request data.
- `llm.defaults.guards`, `llm.providers[].guards` and `llm.routes[].guards` are present-to-replace activation lists. Missing inherits the enclosing scope; `[]` explicitly disables composition. Route lists override provider lists, which override defaults. Defaults resolve to no guards.
- `llm.providers[].guard_carrier` and `llm.routes[].guard_carrier` accept `none`, `system`, `developer`, `single-system` or `single-developer`. The route carrier overrides the provider carrier; neither declared means `none`.
- A nonempty selection is compiled once per configured route, approved at startup, and composed once into the sanitized payload after input policy and routing checks but before the JSON/SSE split.
- The fixed built-in `preserve-pkv` is always available without a definition. It is always `client-first`; it tells the model to copy a complete `__PKV_` placeholder exactly when the task calls for copying it. Custom definitions may choose `operator-first` or `client-first`. `builtin_precedence` is not configurable and its presence fails configuration loading.
- Each actual upstream attempt emits one metadata-only `guard_dispatch` event and one `pokrov_prompt_guard_dispatches_total` increment per effective deduplicated guard. The only valid pairs are `sent/none`, `omitted/unsupported_carrier` and `omitted/incompatible_client_shape`. `sent` means the guard was in the attempted body, not that the provider accepted it or the model followed it.
- Routes with a nonempty guard plan suppress request, JSON-response and buffered-SSE payload tracing for the whole exchange, including retries and omitted placements.

## Carrier baseline is independent of activation

The effective carrier selects the baseline role of the internally synthesized `/v1/responses` instruction before input policy:

| Effective carrier | Baseline role |
|---|---|
| `developer`, `single-developer` | `developer` |
| `system`, `single-system`, `none` | `system` |

- `guards: []` disables composition only. It does not restore an older baseline role, drop client instructions or relax input policy. The same is true when a list is omitted: the carrier still resolves from route, then provider, then `none`.
- `none` with a nonempty list is a bounded omission (`unsupported_carrier`); the sanitized baseline is sent unchanged and the omission is still accounted at each actual attempt.
- A disabled route is not selectable at all. Disabling it does not create a fallback with a different carrier or role, and it is not a way to opt a model out of the Responses correction.
- `single-*` carriers merge only into a clearly aligned, byte-exact leading instruction. An uncertain shape omits as `incompatible_client_shape` without mutating the baseline.

## Startup admission, readiness and cost

- Approval requires a complete, nondegraded check with zero hits on the operator text and no change to its bytes. The synthetic instruction role supplies context: a rule matching only that role does not prevent startup or change how real client roles are sanitized. A missing evaluator, evaluation error, degradation, content hit, changed bytes or unverifiable content scan rejects; transformed guard text is never substituted.
- Invalid guard configuration or unapproved static material fails startup locally with `operator instruction failed policy validation` (or the safe configuration diagnostic). The runtime never becomes ready and dispatches nothing.
- Valid guard configuration adds no external readiness dependency. `/health` and `/ready` stay local; no provider is probed.
- Guard text is operator context, not client input. It adds no client rate-limit units, but providers may bill for the extra prompt tokens and the total cost is outside the client-input quota.
- Stable operator text can improve provider prompt caching, but no cache behavior is guaranteed. Static text precedes client content so prefixes stay stable when the client portion changes.
- Guards are advisory, not a security control. A model can ignore them, and the upstream provider or model may retain, log or echo sent instructions. Approval does not prove that arbitrary operator prose contains no secret; restrict configuration authorship and keep secrets and customer data out of guard text and IDs.

## Client instruction coverage and limits

- With `ner.skip_llm_tools_and_system: true` (the default), NER excludes `system` and `developer` instruction content, including synthesized Responses `instructions`. Deterministic and custom rules still evaluate it. Operators that need NER coverage of client instruction content must set the flag to `false`. Before this feature, top-level `instructions` were dropped and explicit `developer` was rejected, so this is a new client-controlled egress path under that default.
- Truncation at `max_hits_per_request` fails closed only for requests carrying nonempty Responses `instructions` or an explicit `developer` message. For legacy content the cap remains a detection limit, not an egress-completeness guarantee; this is pre-existing behavior intentionally preserved by FR-002, not a guard feature.

## Diagnostics

- Correlate per-attempt `guard_dispatch` events with the terminal request audit using `request_id`. Events carry only the configured route identity (canonical model or wildcard pattern), provider ID, zero-based attempt, guard ID, status and a bounded omission reason.
- Compare aggregate `pokrov_prompt_guard_dispatches_total{outcome,reason}` deltas; the counter has no guard, route, model, request or payload labels.
- Guard-dispatch records contain no guard text, client instructions, tokens, credentials or provider error excerpts. Public envelopes, headers, SSE, `/v1/models` and evaluation output gain no proxy-added guard metadata.
- `sent` means the prepared body was included in an attempted HTTP request, not that the provider received, accepted or executed it; a transport failure before any HTTP response remains an attempted dispatch.
- Restoration and its counters are unchanged. An exact request-scoped token can restore; mutated, truncated or encoded markers are not guessed. Unmatched `__PKV_` markers count only when they reach restoration with a nonempty request map.

## Canary, restart and rollback

1. Canary one explicitly compatible route with `guards: [preserve-pkv]` and `guard_carrier: system`, no custom text. Confirm startup approval succeeds, the captured request contains the fixed wording, dispatch events and counter deltas agree, and host latency remains within the release budget.
2. Configuration is read at startup; there is no hot reload and no client- or provider-selected guard list. Restart through the existing config-load path to apply a change.
3. To disable one route, set `guards: []` on that route and restart. Clearing `llm.defaults.guards` alone does not override a provider or route list; remove or empty every narrower scope that supplies one.
4. To roll back, restore both the previous binary and the previous YAML. Older binaries may ignore or reject newer keys, so a binary-only rollback is not a reliable behavior change. Disabling guards, clearing a list, or rolling back does not retract material already sent to a provider.
5. No guard setting can make the Responses correction optional. Rolling back to a binary that predates the correction re-drops top-level `instructions` and rejects explicit client `developer` messages; that is a compatibility regression, not a supported guard mode.
