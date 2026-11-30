# Incremental Chat SSE Output Sanitization Implementation Plan

**Goal:** Deliver approved Chat Completions events while the provider is still generating, including reasoning deltas, without disabling output policy or moving token restoration ahead of policy.

**Architecture:** A pull-driven proxy stream reads one complete SSE frame, scrubs provider credentials, evaluates each `data:` JSON payload, and releases the frame only if every payload passes. A request-scoped restorer handles split tokens after approval. The stream owns terminal audit, including when the token map is empty.

**Tech stack:** Rust 2021, Tokio, `futures-util`, `bytes`, `serde_json`, existing Pokrov evaluator, restorer, HTTP integration fixtures and metrics hooks. No new crates or Cargo features.

**Spec:** The approved `DESIGN_FOR_REVIEW` in this conversation is binding. Repository baselines are `specs/003-llm-proxy/spec.md` and `specs/015-reversible-tokenization/spec.md`; their previous buffered-Chat behavior is superseded only as specified below.

## Global constraints

- **Policy unit:** one parseable `data:` JSON payload, not a transport chunk and not the concatenation of multiple deltas. String leaves in content, reasoning, refusal, tool arguments, audio and unknown provider fields use the same effective evaluator as today. No detector carry, NER restriction, typed Chat DTO or new detection rule.
- **Delivery unit:** one approved SSE frame. A block on its second data line suppresses its first line too. A late block cannot retract prior events or change HTTP 200. No successful `[DONE]` follows an error.
- **Order:** provider-credential scrub → output policy → endpoint conversion where applicable → permitted payload trace → restoration → delivery. Audit is metadata-only. No raw, restored, malformed or unapproved payload in diagnostics.
- **Scope:** live sanitized `/v1/chat/completions`; keep sanitized `/v1/responses` buffered. Keep buffered Chat for an active, permitted whole-response debug trace. No post-commit fallback, replay or retry. Ordinary JSON, input-policy rejection and `output_sanitization: false` transport behavior do not change. Shared Chat restoration intentionally gains split-`reasoning_content` support.
- **Limits:** retain the cumulative **upstream byte** limit, including framing, not a per-event reset: default 1 MiB, allowed 1 KiB–16 MiB. The core 1 MiB restoration threshold is separate. An oversized *restoration* frame can bypass restoration only after approval; exceeding the *sanitization* limit aborts.
- **Repository:** preserve crate boundaries and formatting; do not run `cargo fmt`. English comments above code, doc-comments for public items. Keep Rust modules within the repository’s 350–550-line guideline by extracting cohesive code/tests, not reformatting unrelated files. No speculative public APIs.
- The commands below are **planned focused checks**, not results. Use the named filters on an already built target; do not run the workspace suite or a production-sized benchmark. `AGENTS.md` prohibits multiple editing agents: the dependency graph identifies independent work, not permission to dispatch concurrent editors.

## Review focus

| Failure to prevent | Owning evidence |
|---|---|
| Reasoning text restored into visible content, another choice, or twice | Task 1 field/choice, terminal-order and nested-token tests; Task 5 buffered/live parity |
| Chunk boundaries change policy, hide source ambiguity, or release half a blocked frame | Task 2 scanner and frame-policy tests; Task 4 driver tests |
| Body still buffers despite returning a stream type | Task 5 real HTTP client/provider gate on **both** content and reasoning |
| Already-approved output disappears from accounting, or first/late block is reported as success | Tasks 3–5 audit, cancellation and HTTP tests |
| Existing 403/502 tests get weakened instead of migrated | Task 4 updates the named live-Chat assertions; Tasks 4–5 retain buffered, pre-header and JSON controls |
| Debug tracing leaks originals, or a build feature silently disables streaming | Task 4 actual-sink/guard routing matrix |

### Task 1: Restore split reasoning tokens in the shared Chat restorer

**Depends on:** None.

**Files:**
- Modify: `crates/pokrov-core/src/rehydrate/sse.rs`
- Modify: `crates/pokrov-core/src/rehydrate/sse/tool_arguments/event.rs`
- Create: `crates/pokrov-core/src/rehydrate/sse/chat_text.rs`
- Create: `crates/pokrov-core/src/rehydrate/sse/chat_text/tests.rs`

**Interfaces:** Preserve the existing public `EventRehydrator` and `SseStreamRehydrator` APIs. Internally introduce `ChatTextField::{Content, ReasoningContent}` and a Chat carry key containing `(choice_index, field)`. Both the generic Chat JSON branch and the specialized tool-argument event branch must use the same extraction, writeback and flush logic. `CarryKey::ResponsesText` remains distinct.

- [ ] Add tests using a real `TokenDeriver` and request map. Split a token before, inside and after `__PKV_`, including a three-event split. Interleave two choices, reorder their array positions, and have one choice carry both fields. Feed valid Chat events through both restorer constructors. Run `cargo test -p pokrov-core --lib rehydrate::sse::chat_text::tests`; establish the missing reasoning behavior.
- [ ] Detach eligible **string values** before `rehydrate_value`. Move strings out rather than clone them; use choice position for writeback, choice index for continuity, retaining the existing fallback when the index is missing. Reinsert each processed value into its original field. Never feed originals back through generic restoration.
- [ ] Reuse `holdback_index`, the existing exact-match logic and **one** `MAX_CARRY_KEYS = 128` map for all text legs. At capacity, preserve admitted carries; new legs still restore complete in-event tokens without starting a carry. Leave tool-pair limits unchanged.
- [ ] Flush both fields of a terminating choice, only that choice. `[DONE]` and clean EOF flush all. Emit valid synthetic `chat.completion.chunk` JSON with original choice index and field; combine fields for the same choice without duplicating its index. Test a finishing event that contains text: last text → held suffix → finish notification, with no inversion or duplication.
- [ ] Test foreign/mutated tokens, a mapped original containing another known token, JSON escaping, mixed-field cap exhaustion and literal suffix counters. Run the new filter and `cargo test -p pokrov-core --lib rehydrate::sse::tests::event_rehydrator_`.

**Acceptance:** Buffered and live callers using the shared restorer can restore a split reasoning token exactly once and only into `reasoning_content`. Existing content, tool arguments and Responses text retain their semantics.

**Non-goals:** No cross-event policy evaluation; no carry for `reasoning`, `thinking` or arbitrary fields; no `/v1/responses` reasoning conversion.

### Task 2: Build the bounded frame reader and atomic one-frame policy operation

**Depends on:** None; independent of Tasks 1 and 3.

**Files:**
- Modify: `crates/pokrov-proxy-llm/src/stream.rs`, `crates/pokrov-proxy-llm/src/stream/chat.rs`
- Modify: `crates/pokrov-proxy-llm/src/stream/chat/policy.rs`, `crates/pokrov-proxy-llm/src/stream/chat/restore.rs`
- Create: `crates/pokrov-proxy-llm/src/stream/frames.rs`, `crates/pokrov-proxy-llm/src/stream/frames/tests.rs`
- Create: `crates/pokrov-proxy-llm/src/stream/chat/live_policy.rs`, `crates/pokrov-proxy-llm/src/stream/chat/live_policy/tests.rs`
- Modify: `crates/pokrov-proxy-llm/src/redaction.rs`; extract its SSE operations into `crates/pokrov-proxy-llm/src/redaction/sse.rs` and its inline tests into `crates/pokrov-proxy-llm/src/redaction/tests.rs`. Preserve existing exported redaction entry points. Move the existing inline `stream.rs` tests to `crates/pokrov-proxy-llm/src/stream/tests.rs` to leave room for the small internal exports.

**Interfaces:** Expose within the proxy crate only:

- `FrameReader::new(source: SseBodyStream, max_input_bytes: usize)` and `async fn next_frame(&mut self) -> Result<Option<SourceFrame>, FrameReadError>`. `SourceFrame` owns the bytes, records absolute stream start, and distinguishes `Complete` from `CleanEofTail`. `FrameReadError` distinguishes transport failure from input limit.
- `inspect_chat_frame(frame: SourceFrame, scrubber: &SecretScrubber, request_id: &str, profile_id: &str, engine: &SanitizationEngine) -> FrameOutcome`.
- `FrameOutcome` distinguishes `Approved`, `Blocked` and `Failed`. All carry a small `PolicyTotals { final_action: PolicyAction, rule_hits_total: u32 }` for evaluations actually completed. Only `Approved` contains wire bytes, frame kind and `Option<BarrierKind>`. A block is **not** an error string from which callers must reconstruct counts.
- One shared internal complete-frame restoration dispatcher accepting `&mut SseStreamRehydrator`, approved bytes and `Option<BarrierKind>`. Buffered restoration and Task 4 call the same dispatcher.

- [ ] Write scanner tests for every split in LF/CRLF/lone-CR delimiters, initial BOM, coalesced frames, network-split UTF-8, exact cap and cap+1, clean raw tail and error with an unfinished tail. Assert the reader returns the first complete frame without polling for EOF. Run `cargo test -p pokrov-proxy-llm --lib stream::frames::tests`.
- [ ] Reuse core boundary rules with a scan cursor and a retained `Bytes` slice for unconsumed transport input. Handle the optional LF after an end-of-chunk CR without blocking delivery of an already complete frame. Charge bytes in wire order: a coalesced chunk containing an approved frame followed by an over-limit frame must behave like separate chunks. Never copy an arbitrarily large chunk just to reject it.
- [ ] Extract the single-event credential scrub from `redaction.rs`; preserve exact-value redaction, decoded JSON keys/values, configured auth headers, control fields and client-owned passthrough semantics. Do not stack `redact_sse_stream` in front of a second frame reader. Capture raw source oversize and duplicate-member ambiguity **before scrub or policy can normalize them away**; retain ambiguity in scrubbed policy input too. Exclude the initial BOM and delimiter from the core restoration size calculation as buffered Chat does. Oversize wins over ambiguity.
- [ ] Refactor the existing evaluator helper at the point where `sanitized_payload` is inspected. Preserve decision metadata before mapping a missing payload to block. Keep the old buffered caller’s error contract; use the same `EvaluateRequest` settings and engine in live mode. Stage every data line before releasing any bytes. On a later line’s failure retain prior evaluated totals, not its staged bytes.
- [ ] Preserve valid control lines, framing, unknown fields and `[DONE]`. Reject invalid UTF-8 or uninspectable application data on the live path; do not treat malformed nonempty `data` as a keepalive. Evaluate multiple valid data lines independently. Never use a raw passthrough overflow path. A clean unterminated tail is evaluated without making it dispatchable.
- [ ] Bound staging to the current frame and use checked lengths for transformation/serialization growth; document the bound in terms of admitted input, effective replacement sizes and request-map fragment sizes rather than claiming all transformed output fits the raw input cap. Do not retain outputs from prior frames. Test expansion, source shrinkage below the restoration threshold, and policy growth above it.
- [ ] Run `cargo test -p pokrov-proxy-llm --lib stream::chat::live_policy::tests`, the scanner filter, and `cargo test -p pokrov-proxy-llm --lib stream::chat::tests`. Include ordinary `Value` parity, a blocked second line, and duplicate members in a frame whose credential scrub forces re-encoding.

**Acceptance:** A caller can obtain either one fully approved frame with correct provenance, or a bounded failure/block outcome with correct counts and no releasable bytes. Existing buffered sanitizers retain their compatibility contracts.

**Non-goals:** No HTTP routing, auditing, NER substitution, per-field policy carry or change to `SseBodyStream`’s public error type.

### Task 3: Make terminal audit capable of representing live policy outcomes

**Depends on:** None; independent of Tasks 1 and 2.

**Files:**
- Modify: `crates/pokrov-proxy-llm/src/handler/streaming/passthrough.rs`
- Create: `crates/pokrov-proxy-llm/src/handler/streaming/passthrough/audit.rs`
- Create: `crates/pokrov-proxy-llm/src/handler/streaming/passthrough/audit/tests.rs`
- Modify: `crates/pokrov-proxy-llm/src/audit.rs` only for the terminal-outcome field and its serialized/logged meaning.

**Interfaces:** Retain `LLMProxyHandler::stream_audit(...) -> StreamAuditContext`. Expose to the streaming module `observe_policy(action: PolicyAction, hits: u32)`, `observe_restoration(report: RehydrateReport)` and `finish(outcome: StreamEnd)`. `StreamEnd` distinguishes `Complete`, `PolicyBlocked`, `InvalidFrame`, `InputLimit`, `EvaluationError`, `TransportError` and `ClientDropped`. Use bounded values, not provider or evaluator messages. An optional terminal-outcome field can be omitted on legacy audit paths; do not put disconnects into `block_reason`.

- [ ] Add tests around request-correlated audit capture and existing metric hooks. Exercise explicit finish followed by drop, drop before the first body poll, a late block including triggering hits, and repeated identical restoration snapshots. Run `cargo test -p pokrov-proxy-llm --lib passthrough::audit::tests`.
- [ ] Move deferred accounting out of the wrapper’s hardcoded `blocked: false` path. Initialize with input action/hits. Merge decisions by strictness, use saturating hit totals, and increment restored/unrestored hooks by positive deltas only.
- [ ] For `PolicyBlocked`, set `final_action=block`, `blocked=true`, bounded reason `output_policy_blocked`, and increment `on_llm_blocked_request` once. For all outcomes preserve the actual upstream status; emit duration/status/final-action hooks once. Do not invent hits for malformed input, transport failure or cancellation.
- [ ] Keep one idempotent terminal owner. A sanitized body dropped without an explicit terminal transition records cancellation, including with an empty token map. Preserve existing passthrough behavior where the change is not requested; in particular, do not accidentally label its existing empty-map fast path a cancellation.
- [ ] Run the focused filter again. If adding the optional audit field, update existing `LLMAuditEvent` constructors in `crates/pokrov-proxy-llm/src/handler/mod.rs` in this task, setting it absent for unaffected paths.

**Acceptance:** A consumer can account for an entire stream without depending on restoration, losing the blocking hit, emitting twice or logging payloads.

**Non-goals:** No new metric family or high-cardinality labels; no change to provider status semantics or input-block behavior.

### Task 4: Wire the live sanitized Chat driver and migrate affected contracts

**Depends on:** Tasks 2 and 3. Task 1 is not an API dependency; it must land before final reasoning acceptance.

**Files:**
- Modify: `crates/pokrov-proxy-llm/src/handler/streaming.rs`
- Create: `crates/pokrov-proxy-llm/src/handler/streaming/sanitized.rs`, `crates/pokrov-proxy-llm/src/handler/streaming/sanitized/tests.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/mod.rs` for trace selection, **after** Task 3. At handler construction retain the immutable, feature-gated fact that a response trace sink was actually configured; do not infer it merely from compilation with `llm_payload_trace`.
- Modify: `crates/pokrov-proxy-llm/src/handler/streaming/prompt_guard_trace_tests.rs`
- Modify: `tests/integration/llm_proxy_stream_output_sanitization_path.rs`, `tests/integration/llm_sse_tool_argument_policy_path.rs`. Extract the latter’s terminal/error cases to `tests/integration/llm_sse_tool_argument_policy_terminal.rs` if necessary to stay within the file-size limit.

**Interfaces:** Construct an internal `sanitized_chat_stream(reader: FrameReader, policy: LiveChatPolicy, map: RehydrationMap, audit: StreamAuditContext) -> SseBodyStream`. `LiveChatPolicy` owns the engine `Arc`, request/profile identifiers and route scrubber. Return ordinary `Ok(Bytes)` for a gateway-generated terminal SSE error; do not manufacture a `reqwest::Error`.

- [ ] Add driver tests for approved frame → block, first-frame block, failure after a partial read, no map, no downstream polls and drop while waiting. An instrumented source must show no polling after terminal failure. Run `cargo test -p pokrov-proxy-llm --lib streaming::sanitized::tests`.
- [ ] Select live mode only for sanitized Chat without a permitted active whole-response trace. A guard suppressing traces must not force buffering. Fail closed before stream commitment if live policy requires an evaluator and none is configured; emit the normal pre-header error accounting once. Keep `/v1/responses`, active trace fallback, ordinary JSON and unsanitized routing otherwise unchanged.
- [ ] Drive `Read → Inspect → Restore → Yield` under downstream demand. Await at most one blocking policy evaluation per response; use the existing evaluator offload model, no per-token task, unbounded channel or producer reading ahead. Move owned frame data into evaluation; do not clone the upstream body. Dropping a response may leave one already-running blocking call to finish, but it must not emit, poll upstream, mutate counters or log the payload.
- [ ] Observe policy totals **before** branching on outcome. Restore approved complete frames with Task 2’s dispatcher; skip only restoration for an empty map. On clean termination flush carries before terminal success. For a valid raw EOF tail, flush earlier carries first, account for the approved tail, and leave it unterminated. Hold back the success marker until successful finalization; no payload may escape policy by following a terminal marker.
- [ ] On block, drop upstream and pending bytes/carries; emit exactly `data: {"error":{"code":"policy_blocked","message":"Stream output blocked by policy."}}\n\n`, then EOF. For non-policy failures use the existing static `upstream_error` framing convention. No provider text, `[DONE]`, retry, `drain()` of rejected bytes, or sleep to make errors observable. Record terminal outcome even if the client never polls again for EOF.
- [ ] Migrate concrete old assertions with the implementation: the live limit test currently expects HTTP 502 JSON; `terminal_errors_prevent_restoration` expects 403/502 and zero prior restorations; `output_policy_transform_and_block_win` expects 403 even on a first-frame block. Replace them with exact 200/SSE prefix, error, action and restoration assertions. Retain pre-header input 403 tests. In the guarded trace test supply a real evaluator and drain `SseStream`; the unguarded active-sink control must still receive buffered `Sse`.
- [ ] Run the driver filter, plus:
  - `cargo test -p pokrov --test integration llm_proxy_stream_output_sanitization_path`
  - `cargo test -p pokrov --test integration llm_sse_tool_argument_policy_path::terminal_errors`
  - `cargo test -p pokrov --test integration output_policy_transform_and_block_win`
  - `cargo test -p pokrov-proxy-llm --features llm_payload_trace --lib prompt_guard_trace_suppresses_guarded_exchanges`

**Acceptance:** The actual handler returns a streaming SSE body for eligible sanitized Chat routes, including strict profiles. Failure after commitment is unambiguously signaled and audited; an active permitted trace or sanitized Responses still uses the original buffered order.

**Non-goals:** No buffering based on a profile’s ability to block, no incremental Responses conversion, no automatic whole-body retry.

### Task 5: Prove delivery, parity, cancellation and overhead through the real route

**Depends on:** Tasks 1 and 4 for execution. The fixtures can be prepared independently of production edits.

**Files:**
- Modify: `tests/integration.rs`
- Create: `tests/integration/llm_proxy_incremental_policy.rs`, `tests/integration/llm_proxy_incremental_policy/support.rs`
- Modify: `crates/pokrov-proxy-llm/src/stream/chat/tests.rs` for the direct buffered/live comparison.
- Modify: `tests/performance/llm_sse_tool_argument_overhead.rs` for a small content/reasoning case alongside the existing tool-argument budget. Do not replace or relax its existing check.

**Interfaces:** Use the real runtime HTTP endpoint, existing config/key/log helpers and a test-local Axum provider with a `oneshot`/`Notify` gate. No production test switch. Parse SSE events at their delimiter; never assume `reqwest` yields one chunk per event.

- [ ] **Before-EOF proof:** provider sends a content frame and a reasoning frame, then waits for a signal controlled by the HTTP client before it can send `[DONE]` or EOF. Client verifies both transformed values and SSE headers **before releasing the gate**. Add a bounded timeout only to detect deadlock; no timing threshold substitutes for causality. Run `cargo test -p pokrov --test integration llm_proxy_incremental_policy`.
- [ ] **Policy and restoration parity:** compare successful live frames and totals against the buffered helper with the same evaluator. Cover allow/mask/redact/replace, reasoning aliases as ordinary leaves, unknown nested fields, escaped route credentials, split network reads, and the negative control of a match split across separate `data:` payloads. Run split known tokens in content, `reasoning_content` and tool arguments through *both* modes. Use a restored original that would itself match policy. Use the real buffered helper or an actual trace fallback—not a second request to the now-live route mislabeled “buffered.”
- [ ] **Failure/accounting:** exercise a malformed payload, invalid UTF-8, cumulative overflow over individually small frames, provider transport failure with a partial frame, and client drop. Assert one request-correlated terminal record; correct input/output/trigger hits; actual upstream status; bounded outcome; expected restoration deltas; no payload/credential sentinel in normal audit. For late block, prove that the earlier event is present, the offending frame and successors are absent, and the tool stream has no success marker.
- [ ] **Regression controls:** exercise ambiguous/oversize restoration barriers with policy still active and a valid clean EOF tail. Run:
  - `cargo test -p pokrov-proxy-llm --lib stream::chat::tests`
  - `cargo test -p pokrov --test integration text_carry_across_second_oversized_frame_stays_literal`
  - `cargo test -p pokrov --test integration responses_stream_malformed_chunk_is_handled_without_runtime_failure`
  - `cargo test -p pokrov --test integration llm_proxy_output_sanitization_path`
  - `cargo test -p pokrov-proxy-llm --features llm_payload_trace --lib buffered_finalizer_traces_pre_restore_body_and_restores_client_body`
- [ ] **P95:** add `llm_incremental_chat_policy_overhead` to the named performance module. Use a prebuilt short fixture with token-sized content/reasoning deltas, local no-generation-delay provider, warm connections and correctness assertions outside the timed loop. Measure complete proxied delivery and a direct-provider control separately; report sample count and P95. Keep the workload to seconds. Run `cargo test -p pokrov --release --test performance llm_incremental_chat_policy_overhead -- --nocapture`. Do not claim the 50 ms budget from header latency or a hosted-model generation time.

**Acceptance:** The old buffered implementation cannot pass the gate; the new implementation passes only if **both** types of sanitized delta arrive before completion. Buffered references, unchanged endpoints, abort behavior and the measured 50 ms overhead target have attributable evidence.

**Non-goals:** No live provider credential, sleep-based TTFT assertion, full benchmark suite or production telemetry subsystem.

### Task 6: Publish the operator contract and migration note

**Depends on:** Approved design only. Documentation is file-disjoint from Tasks 1–5; publish with the verified behavior.

**Files:**
- Modify: `docs/configuration.md`
- Modify: `specs/003-llm-proxy/contracts/llm-proxy-api.yaml`
- Create: `specs/003-llm-proxy/release-notes-incremental-chat-sse.md`, following the repository’s feature-local release-note convention.

**Interfaces:** No config or schema key. Correct the 200 `text/event-stream` description: `[DONE]` is a success terminator, not a promise made by every stream.

- [ ] Update the reversible-token, LLM-defaults/limits and credential-redaction sections. Distinguish transport splits from event splits, and detection from de-tokenization. Document `content` and `reasoning_content` carry, eligible tool argument values, alias scope and cumulative cap.
- [ ] Show the exact late-block wire example. State explicitly that earlier output and HTTP 200 remain, incomplete tool calls must not be executed, malformed live application data fails closed, and operators requiring all-or-nothing output should use non-stream requests or retain the prior binary.
- [ ] Describe buffered Responses and permitted debug-trace fallback, unchanged defaults and the intentional buffered reasoning-restoration improvement. Link the release note from configuration; recommend binary canary/rollback, **not** disabling output sanitization.
- [ ] Run `cargo test -p pokrov --test contract llm_contract_declares_stream_response_content_type_and_headers`. Check the new relative link and error example against Task 4’s wire fixture.

**Acceptance:** An operator can predict the first visible event, a late failure, the scope of token restoration and a safe rollback without discovering an undocumented setting.

**Non-goals:** No global changelog convention, new feature number, production config change or rewrite of historical specs.

## Dependency / execution order

```text
Task 1 ──────────────────────────┐
Task 2 ──┐                      ├── Task 5 acceptance / measurement
         ├── Task 4 ────────────┘
Task 3 ──┘
Task 6 independent; publish at the join.
```

Tasks 1, 2, 3 and 6 have disjoint write sets. Task 3 precedes Task 4 for audit interfaces and any edit to `handler/mod.rs`. Task 5 consumes Task 4’s real handler and Task 1’s restoration behavior. A single editor can execute in numerical order; read-only review and independent checks can be parallelized.

## Risk register

| Risk | Release condition |
|---|---|
| **Late-block UX:** clients may interpret 200 or a partial tool call as success. | Exact terminal-error test, no `[DONE]`, client guidance and release note. |
| **Malformed input:** providers tolerated by buffered Chat may now fail midstream. | Fail closed for live application data, retain buffered Responses compatibility, canary representative providers. |
| **Shared restoration change:** a buffered or passthrough client may now see a request original in reasoning rather than a literal pseudonym. | Both-mode tests, isolated field/choice keys, documented scope, no re-scan or trace of originals. |
| **Evaluator blocking and backpressure:** an implementation can stream on paper but queue frames or starve Tokio workers. | One in-flight evaluation, no read-ahead producer, gated delivery and cancellation tests; never bypass the effective detector to meet latency. |
| **P95:** per-frame evaluation has real scheduling and serialization cost. | Release-mode focused measurement ≤50 ms on the representative fixture before rollout; a passing delivery test alone is not performance evidence. |