# Release Note: Responses `instructions` and Explicit `developer` Roles

**Feature**: `016-prompt-guards` (US1)
**Status**: Always on; independent of prompt-guard configuration

## What changed

Pokrov now preserves client instructions on the `/v1/responses` compatibility endpoint and accepts explicit client `developer` messages on both LLM endpoints. Nothing needs to be enabled in configuration. This is a correction to earlier proxy behavior, not a new guard feature.

- `instructions` is dropped by the adapter in earlier releases. A nonempty root-level string now becomes exactly one leading client instruction in the default `system` baseline role, after the same input policy that evaluates every other client message. All bytes, including leading or trailing whitespace, are retained. Absent, `null` and `""` add no message.
- No top-level `instructions` field is forwarded upstream. The wire protocol remains Chat Completions.
- `/v1/chat/completions` and `/v1/responses` input messages may use the explicit `developer` role. It is validated and evaluated exactly like `system` and is never remapped.
- Rate-limit accounting adds `max(1, scalar_count / 4)` units for a nonempty root instruction string, saturating into the existing estimate. Nested and non-string instruction values add nothing.
- A number, boolean, array or object supplied as `instructions` returns `400 invalid_request` after authentication and rate limiting. It does not return `unsupported_request_subset`; unsupported `input` shapes keep that existing marker.
- Requests that carry a nonempty instruction or an explicit `developer` message require a complete input policy evaluation. An absent input evaluator or a deterministic/custom scan truncated at `max_hits_per_request` returns the existing generic `403 policy_blocked` envelope before composition, tracing or dispatch. The metadata-only terminal audit reports `block_reason` `input_policy_unavailable` or `detection_hit_limit`, the actual retained hit count and no upstream status.
- A completed scan retaining exactly the cap is not truncation. Requests without a nonempty instruction or explicit `developer` message keep their previous hit-cap behavior.

## Operational notes

- No configuration key enables or disables this correction. Guard configuration only governs operator guard delivery; an empty guard list does not restore the old behavior.
- Because evaluation now sees the synthesized instruction, a profile that blocks or truncates instruction content can reject requests that were previously forwarded with the text silently missing. Review `sanitization.profiles.<id>.categories` and `max_hits_per_request` before upgrading.
- Correlate the terminal audit by request ID. `rule_hits_total` is the number of retained hits; do not infer truncation from it. Only the bounded `block_reason` distinguishes the new fail-closed branches.
- The proxy does not promise model compliance with client instructions, and upstream providers may retain or echo them.

## Compatibility

- Successful chat requests without an explicit `developer` message remain wire-identical, including model mapping, roles, structured content and tool-call/result associations.
- Public success and error envelopes are unchanged. Transport, retry, timeout and upstream-error handling are unchanged.
- The extra client units apply only when `instructions` is a nonempty root string, so existing Responses traffic without that field keeps its quota estimate.

## Interaction with prompt guards

- The correction is always on and is not part of `llm.prompt_guards`. No guard key, empty list or omitted list disables it.
- When an operator later configures guards, the resolved carrier selects the baseline role for the synthesized instruction even if that route selects no guards (`guards: []`) or omits the list. See [release-notes-guards.md](./release-notes-guards.md).
- Disabling a route removes it from resolution; it does not restore the old instruction-dropping behavior for that model. Clearing a default guard list does not override a narrower provider or route list.
- Rolling back to a binary that predates this correction re-drops top-level instructions and rejects explicit client `developer` messages. Guard YAML changes and guard rollback do not.
- No operation retracts instructions, `developer` messages or operator guard text already sent to a provider. Restrict configuration authorship accordingly.

