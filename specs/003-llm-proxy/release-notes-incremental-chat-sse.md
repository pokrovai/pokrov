# Release Note: Incremental Chat SSE Output Sanitization

**Feature**: `003-llm-proxy` incremental Chat SSE output sanitization
**Status**: Behavior change; no new configuration key

## Summary

Sanitized `/v1/chat/completions` streaming responses can now deliver approved
SSE events while the upstream provider is still generating. Output policy is
still evaluated before delivery, and reversible tokens are still restored after
policy. The change is a delivery and terminal-error contract change, not a new
feature toggle.

Operators should canary representative providers and clients, and must not
disable `output_sanitization` as a rollback strategy.

## Affected endpoints and routes

- Affected: `/v1/chat/completions` with effective
  `output_sanitization: true`, a configured evaluator, and live-eligible
  routing. Live eligibility requires either no active permitted whole-response
  debug trace or a route with an active guard plan.
- Unchanged: `/v1/responses`, which remains buffered (including Chat-to-
  Responses conversion); non-stream Chat JSON; and routes with
  `output_sanitization: false`.
- Fallback: an unguarded route with an actually configured, permitted
  `observability.llm_payload_trace` response sink keeps the legacy buffered
  Chat path for that exchange. A guarded route suppresses that trace and stays
  live.
- A live-eligible sanitized Chat route without an evaluator fails closed before
  headers with the normal JSON error.

## What changed

### Streaming delivery

- The first visible event can be the first complete provider SSE frame that
  passes policy, rather than a response produced only after the provider body
  is complete. Buffered fallback paths still yield no client event until the
  whole body has been read and sanitized.
- The policy unit is one parseable `data:` JSON payload, not a transport chunk.
  Transport chunk boundaries do not affect detection or restoration. A block on
  a later payload suppresses the earlier payloads in that same frame.
- Detection is per SSE event. A match split across separate events is not
  detected; this is pre-existing behavior. De-tokenization is separate: exact
  known tokens can be restored across events for `content` and
  `reasoning_content`, per `(choice index, field)`.

### Late block and terminal errors

HTTP `200` and `text/event-stream` may already be committed when a later frame
blocks. Earlier approved events remain visible; the status cannot change. The
client then receives exactly one gateway-owned terminal error frame and EOF:

```text
data: {"error":{"code":"policy_blocked","message":"Stream output blocked by policy."}}

```

No offending frame, later provider data, provider text, rule detail or `[DONE]`
follows. `[DONE]` is held until successful finalization and is dropped on a
block, malformed input, input-limit overflow, transport failure or client
cancellation. It is never forwarded before an error.

Clients must parse the terminal error frame, treat the stream as failed even
after HTTP `200`, discard incomplete tool-call arguments, and never execute an
unfinished tool call.

### Fail-closed malformed and mixed data

- Malformed or uninspectable live application data fails closed with the fixed
  generic `upstream_error` frame. It is not treated as a keepalive.
- Application data combined with `[DONE]` in one SSE frame fails closed as
  `invalid_frame`. This deliberate narrowing applies to live sanitized Chat;
  legacy buffered redaction behavior is unchanged.
- No failure is retried, replayed or drained, and no success marker follows an
  error. The input-limit terminal frame keeps its existing bounded wording.

### Restoration scope

- Chat restoration uses a separate carry per `(choice index, field)` for
  `choices[].delta.content` and `choices[].delta.reasoning_content`. Interleaved
  choices and the two fields do not share carry state.
- The choice must have a numeric `index`. Without one, a split token stays
  literal as a visible `__PKV_...__` marker rather than being assigned to a
  guessed position. A complete token within one event still restores. This is
  a behavior change for existing buffered and passthrough Chat clients: an
  unindexed split token is no longer joined positionally.
- `reasoning` and `thinking` aliases are ordinary leaves: exact in-value tokens
  restore, but they have no cross-event carry.
- Tool-argument restoration, association and caps are unchanged.
- Buffered Chat and the permitted debug-trace fallback share the Chat restorer,
  so they also gain split `reasoning_content` restoration. Policy semantics and
  `/v1/responses` restoration are unchanged.
- An empty request token map skips only restoration; evaluation, credential
  scrubbing and terminal audit still run.
- Restored originals are never re-scanned. A request value that itself resembles
  a token cannot trigger a second replacement.

### Limits

- `stream_sanitization_max_buffer_bytes` remains the cumulative upstream byte
  budget, default 1 MiB and range 1 KiB-16 MiB, counted in wire order including
  SSE framing. It is not a per-event reset. Earlier approved events may already
  be visible when a later overflow terminates the stream.
- Live sanitized Chat has a separate per-frame staging budget of
  `admitted_frame_bytes * 8 + 64 KiB`. Exceeding it fails closed with the fixed
  generic `upstream_error` frame. This is separate from the core 1 MiB
  restoration event threshold.
- No new key, default or schema field is introduced. Existing defaults and
  inheritance are unchanged.

## API and contract delta

- The core `SanitizationEngine::evaluate_with_output_budget` entry point is
  additive. It accepts a caller output bound and returns
  `Result<EvaluateResult, EvaluateWithBudgetError>`, where
  `EvaluateWithBudgetError` distinguishes an evaluation error from
  `OutputBudgetExceeded`. Existing unbounded evaluation APIs are unchanged.
- `LLMAuditEvent` keeps its public struct and serialized layout. Stream terminal
  outcomes are emitted as a bounded, log-only `terminal_outcome` tracing field
  (`none` for legacy emission); the public event does not carry it. This is a
  log-schema addition, not a public struct or serialized-event addition.
- The API contract now states that `data: [DONE]` is a success terminator when
  the provider completes, but is not promised by every stream. After HTTP 200,
  a terminal gateway-owned `data:` error frame may end the stream, and no
  provider data or `[DONE]` follows it.

## Operational guidance

1. Canary the binary on representative providers and routes before widening.
   Exercise content, reasoning, tool calls, late blocks, malformed provider
   data, transport aborts and client disconnects.
2. Update streaming clients to accept a terminal gateway-owned error frame after
   HTTP `200`, never require `[DONE]` to detect success, and never execute a
   tool call whose arguments were not finalized.
3. If an application requires all-or-nothing output, use a non-stream request
   or retain the prior binary. A streaming response cannot retract events that
   were already delivered.
4. Keep `output_sanitization: true`. The feature has no optional setting that
   restores the old buffering behavior, and disabling output sanitization is
   not a safe rollback.

## Rollback

- Roll back by restoring the previous Pokrov binary version and its matching
  configuration; configuration is read at startup and there is no hot reload.
- Do not roll back by setting `output_sanitization: false` or by removing
  tokens, profiles or guard settings. Those changes remove output control and
  are not equivalent to the previous delivery behavior.
- A binary rollback does not retract data already delivered to a client or sent
  to a provider.
- See [configuration.md](../../docs/configuration.md#streaming-output-sanitization)
  for the full operator contract, path selection and wire example.
