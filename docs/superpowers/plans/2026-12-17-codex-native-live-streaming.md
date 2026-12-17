# Native Codex SSE Per-Frame Streaming Implementation Plan

**Goal:** Release native Codex text/reasoning/custom-input and function-call-argument deltas per source frame with Chat-live-path semantics (per-frame policy evaluation, exact credential/marker holdback kept), while every repeated full representation carries exactly the concatenation of already-released pieces.

**Architecture:** Unify the enabled-policy text path with the existing `stream_disabled` per-piece machinery (scrub safe prefix → per-piece policy evaluation → restore safe prefix → rewrite own delta slot), replace whole-field re-evaluation at done/part/item/terminal boundaries with a per-field released-concat accumulator plus a completed `raw→approved` map, hold repeated full texts out of whole-frame policy passes via a generalized array-path frame hold-out, and stream argument deltas through the core inner-JSON lexer (`ArgumentDeltaState`, newly exported) with per-call credential holdback and completion-time JSON validation.

**Tech stack:** Rust stable 1.85+, edition 2021; existing Tokio/`futures-util`/`bytes`/`serde_json`/`pokrov-core` rehydrate primitives. No new crates, dependencies, or features.

**Spec:** User decision of 2026-12-17 (this conversation, binding); baselines `docs/superpowers/specs/2026-12-15-codex-native-passthrough-design.md` (§6, amended by Task 6) and `docs/configuration.md` "Native SSE guarantee".

## Amendment (2026-12-17)

Task 4 (function-call argument streaming) was implemented, reviewed and reverted by user decision; function-call arguments stay on the buffered decode-based path and the Task 4 streaming interface below is not part of the delivered change. Task 5 Step 4 (integration fixture change) is not needed. `cargo fmt --check` is not an acceptance gate because the repository baseline is not rustfmt-clean; new code follows the surrounding style.

## Design summary and rejected alternatives

**Chosen approach — native per-piece pipeline reusing the existing holdback machinery.** The `stream_disabled` path (`text/processing.rs`) already solves streaming scrub/restore with holdback (`raw_carry`/`scrubbed_carry`/`open_slot`). The enabled path becomes the same pipeline with one inserted step: policy evaluation of each safe-prefix piece, using the same non-tokenizing evaluation shape as `LiveChatPolicy` (`EvaluateRequest` + `evaluate_with_output_budget` on a bare `Value::String`). Order per piece is scrub → policy → restore, identical to the chat live path's frame order.

Rejected alternatives:

1. **Reuse `LiveChatPolicy`/`EventRehydrator` as-is.** `LiveChatPolicy` operates on raw SSE frame bytes and whole `data:` payloads; the native path owns parsed `NativeFrame`s, ordered pending slots, per-field identity, and protocol-structural guards (`StructuralFields`, logprobs stripping, provider-diagnostics withdrawal) that the chat pipeline does not have. `EventRehydrator`/`SseStreamRehydrator` carry Chat envelope/synthetic-event machinery (`CarryKey::ChatText`, `ChatEnvelope`, synthetic `chat.completion.chunk` events) that is the wrong shape for native frames and would force synthetic native events. Rejected: would couple two protocol paths and add a second convention.
2. **Full core extraction of a shared "live policy" abstraction.** Only two pieces are genuinely shared: the evaluation shape (already a small function, `evaluate_policy_frame_payload_with_output_budget`, reused by reference here) and the inner-JSON argument lexer. Extracting a generic streaming-policy framework is speculative surface area. Rejected: extract only `ArgumentDeltaState` (visibility change, no new abstraction).
3. **Native-only holdback via `RehydrationMap::safe_prefix_len` for arguments.** Rejected for arguments specifically: restoring a marker inside argument JSON with `rehydrate_text` emits the original unescaped, which breaks inner-JSON validity when the original contains `"`, `\`, or control bytes — exactly what `ArgumentDeltaState`'s emitter solves (escaped fragment emission, bounded prefix hold, marker counting). For plain text fields, `safe_prefix_len` remains the correct primitive (already in use).

**Accepted semantic change (user decision):** a policy regex match straddling a delta boundary is no longer detected on the native path (identical to the chat live path). Known-credential and reversible-marker holdback is *not* weakened: `SecretScrubber::safe_prefix_len`/`RehydrationMap::safe_prefix_len` keep exact cross-delta protection for text and custom input, and argument fragments gain per-call credential holdback (strictly stronger than the chat path, which has none for argument fragments).

## State model

Per text/custom field (`TextField`, keyed by `TextKey { item_id, output_index, content_index, kind }`):

| Field | Purpose | Accounting |
|---|---|---|
| `raw` | Assembled source text; consistency check against done/part/item/terminal repeats | charged to `max_retained_bytes` |
| `approved` | Concatenation of released pieces; the value repeated full representations must carry | charged |
| `raw_carry` / `scrubbed_carry` | Credential / restoration holdback tails | charged |
| `open_slot: Option<{slot, piece}>` | Last delta slot held unapproved so the final flush piece merges into it (keeps done text == delta concat) | charged |

Completed fields: `completed: BTreeMap<TextKey, CompletedText { raw, approved }>` (replaces today's `BTreeSet`; mirrors the existing `custom_completed` map), capped by the existing `MAX_COMPLETED_TEXT_FIELDS = 128`, charged to `max_retained_bytes`, fail-closed `InputLimit` on overflow. Retaining `raw` is required: a hostile repeat must fail closed (`InvalidFrame`), not be silently rewritten. Worst-case retention ≈ 2× logical output size, inside the configured 5 MiB cap; overflow fails closed.

Per function call (`CallState`, keyed by `CallKey`): binding, `raw` (assembled source fragments, for decoded consistency checks), `raw_carry`/`scrubbed_carry` (credential holdback), `lexer: ArgumentDeltaState` (marker holdback + escaped restoration, ≤81-byte internal prefix), `open_slot: Option<{slot, piece}>`, `released: String` (concat of released pieces), `approved: Option<String>` (set at completion). The old `delta_slots: Vec<EventSlot>` disappears — every delta slot is rewritten with its own piece.

Budgets unchanged: cumulative upstream cap `stream_sanitization_max_buffer_bytes` (FrameReader); per-frame staging `staging_output_cap(source_bytes) = source_bytes×8 + 64 KiB` now always applies to a frame keeping its own delta (no field merging into the first slot — the incident's ~67 KB ceiling is structurally gone); retained state charged against `max_retained_bytes` with fail-closed `InputLimit`.

## Event-by-event behavior

| Event | Old (enabled policy) | New (both modes; `policy.enabled` only inserts the piece evaluation) |
|---|---|---|
| `response.output_text.delta`, `refusal.delta`, `reasoning_text.delta`, `reasoning_summary_text.delta`, `custom_tool_call_input.delta` | buffered whole field | Flush previous open slot → append to `raw`/`raw_carry` → scrub safe prefix → cut restore-safe prefix → **policy-evaluate piece (frame staging budget)** → restore piece → rewrite own slot → approve (immediate when carries empty; else `open_slot`) |
| `response.*.done` / `content_part.done` / `reasoning_summary_part.done` | whole-field evaluation; first delta slot got whole text | Verify `raw == text` (mismatch → `InvalidFrame`) → flush carries (final piece, policy-evaluated, merged into open slot) → done text = `approved` concat → record completed map. No-delta field: single piece evaluation of the whole text (`process_complete`), recorded. Already-completed key: verify raw, reuse recorded approved |
| `response.output_item.done` (message/reasoning) | whole-frame pass re-evaluated item text | `finish_item` flushes open fields → collect `item.content[i].text` / `item.summary[i].text` (array paths) → resolve each against open/completed state (verify raw, rewrite to concat; unseen text = one whole-piece evaluation, recorded) → **hold all texts out** of the frame pass → remainder (scrub+policy+restore) processes the rest |
| `response.completed/incomplete/failed` output items | whole-frame pass re-evaluated all texts | Same per-item snapshot resolution with `response.output[i]` base paths; held texts reinserted after the frame pass alongside approved arguments/custom inputs |
| `response.function_call_arguments.delta` | buffered until complete JSON | Flush previous open slot → append to `raw`/`raw_carry` → scrub safe prefix → **policy-evaluate piece** → feed piece to `ArgumentDeltaState::push` → released text → rewrite own slot → approve (immediate when scrub carry empty and `!lexer.has_pending()`; else `open_slot`). Lexical fault (`ArgumentOutcome::Opaque`) → fail closed `InvalidFrame` |
| `response.function_call_arguments.done` / item/terminal argument repeats | decode → policy → re-serialize whole | Source consistency: `decode(supplied) == decode(raw)` (mismatch → `InvalidFrame`) → flush carries + `lexer.take_pending` (merged into open slot) → **validate `decode(released)`; failure → `InvalidFrame` fail closed** → every representation carries `released` exactly. No re-evaluation |
| Call first seen with complete arguments (added/item/terminal, no deltas) | decode → policy → re-serialize | Unchanged (`process_arguments`): one complete-field evaluation, recorded as `released` |
| `response.created`, `output_item.added`, `content_part.added`, `error`, unknown non-delta | whole-frame pass | Unchanged, frame-atomic |
| Unknown `*.delta` family | `InvalidFrame` | Unchanged |

**Failure classes (names unchanged):** within-frame policy block → `PolicyBlocked` (`policy_blocked` terminal, one failure frame, EOF); piece/remainder output-budget exhaustion → `EvaluationFailed`; restoration budget → `InputLimit`; credential structural conflict → `ProviderFailed`; representation/consistency mismatch, released-arguments JSON invalid at completion, argument lexical fault, unknown delta → `InvalidFrame`; retained/pending overflow → `InputLimit`. Audit fields, terminal outcome names, and one-terminal-per-stream are unchanged; per-piece policy hits/restoration accumulate through the existing `NativeStreamObservations`/`ObservationTracker` deltas.

## Global Constraints

- Repo rules (AGENTS.md): English comments above code, no decorative comments, preserve formatting, never `cargo fmt`; files ≤ 350–550 lines — `text.rs` (428) and `output.rs` (430) are at the ceiling, so new logic goes into new submodules (`text/completed.rs`, `text/snapshot.rs`); hot path: no extra allocations beyond streaming needs (borrow `Cow` piece text when unchanged), no logging in the loop; audit metadata-only; never synthesize `response.completed`; fail closed.
- Crate boundaries: only visibility/re-export changes in `pokrov-core` (`ArgumentDeltaState`); all protocol logic in `pokrov-proxy-llm`.
- No changes to: request-side sanitization, routing, auth, audit field names, chat live path, cumulative caps, error message texts, `LiveChatPolicy`, `EventRehydrator` internals.
- No new dependencies. Tests are red/green instructions; register new test modules before running filters.
- Each task's focused commands run from the workspace root; full-suite checks only in Task 6.

## Review Focus

| Risk | Owning proof |
|---|---|
| Cross-delta regex loss regresses into silent whole-field re-evaluation | Task 2/4 tests: done text == concat of released deltas; no second evaluation |
| Split credential/marker leaks through the new enabled streaming | Task 2: every-split-point test with enabled policy (mirror of `codex_text_scrubs_every_secret_split`) |
| Item/terminal frames re-evaluate or bypass released text | Task 3: snapshot hold-out tests, hostile terminal repeat → `invalid_frame` |
| Streamed arguments become invalid/unexecutable JSON | Task 4: assembled-JSON-validity at all splits, escaped-original restoration, completion validation fail-closed |
| First-delta liveness and the 67 KB incident class regress | Task 5: first delta before EOF with enabled policy; ≥1 MiB through 80-byte deltas completes |
| Per-frame evaluation cost breaks P95 ≤ 50 ms | Task 5: existing `codex_native_overhead` release-mode gate unchanged and passing |

### Task 1: Publish the core inner-JSON argument lexer for native streaming

**Depends on:** None
**Files:**
- Modify: `crates/pokrov-core/src/rehydrate/sse/tool_arguments/inner_json.rs`
- Modify: `crates/pokrov-core/src/rehydrate/sse/tool_arguments.rs`
- Modify: `crates/pokrov-core/src/rehydrate/sse.rs`
- Modify: `crates/pokrov-core/src/rehydrate/mod.rs`

**Interfaces:**
- Consumes: existing `ArgumentDeltaState` (`push`, `take_pending`, `has_pending`), `ArgumentDelta { text, report, outcome }`, `ArgumentOutcome`.
- Produces: `pub struct ArgumentDeltaState` with `pub fn push<'a>(&mut self, input: &'a str, map: &RehydrationMap) -> ArgumentDelta<'a>`, `pub fn take_pending(&mut self, map: &RehydrationMap) -> Option<(String, RehydrateReport)>`, `pub fn has_pending(&self) -> bool`, and new `pub fn retained_len(&self) -> usize` (internal prefix bytes + counter size, for caller retention accounting). `ArgumentDelta`/`ArgumentOutcome` become `pub` with `pub` fields. Re-exported as `pokrov_core::rehydrate::{ArgumentDelta, ArgumentDeltaState, ArgumentOutcome}`.

- [ ] Step 1: Change `pub(crate)` to `pub` on the three types and the three methods in `inner_json.rs`/`tool_arguments.rs`; add `retained_len` (sum of `prefix_len` and `size_of::<MarkerCounter>()`, saturating).
- [ ] Step 2: Re-export from `sse.rs` and `rehydrate/mod.rs` alongside the existing `pub use sse::{...}` line. No behavior change; internal Chat callers keep working through the same paths.
- [ ] Step 3: Run `cargo test -p pokrov-core --lib rehydrate::sse::tool_arguments` → expected PASS (all existing lexer/emitter/escaping/limits tests unchanged).

**Acceptance:** `pokrov_proxy_llm` can name `pokrov_core::rehydrate::ArgumentDeltaState`; no core behavior changed.

### Task 2: Unified per-piece text/custom streaming with per-frame policy evaluation

**Depends on:** None (independent of Task 1)
**Files:**
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/output.rs` (add `evaluate_text_piece`, ~50 lines; file stays ≤ 550)
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/stream/mod.rs` (add `output_failure_kind`, see below)
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/stream/text.rs`
- Create: `crates/pokrov-proxy-llm/src/handler/codex/stream/text/completed.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/stream/text/processing.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/stream/text/rewrite.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/stream/text/custom.rs`
- Modify (declare `mod completed;`): `text.rs`
- Test: `crates/pokrov-proxy-llm/src/handler/codex/stream/text_tests.rs`
- Test: `crates/pokrov-proxy-llm/src/handler/codex/stream/custom_tests.rs`

**Interfaces:**
- Produces (output.rs):
  ```rust
  pub(crate) struct ApprovedTextPiece {
      pub(crate) text: String,
      pub(crate) final_action: PolicyAction,
      pub(crate) rule_hits_total: u32,
  }
  impl NativeOutputPolicy {
      /// Evaluates one already-scrubbed text piece with the live per-frame
      /// policy shape. No structural capture, argument decoding or restoration:
      /// scrub and restoration are owned by the streaming caller.
      pub(crate) fn evaluate_text_piece(
          &self, text: &str, output_budget: Option<usize>,
      ) -> Result<ApprovedTextPiece, NativeOutputFailure>
  }
  ```
  Implementation: `EvaluateRequest` with `Value::String(text.to_string())`, `PathClass::Llm`, `EvaluationMode::Enforce`, `evaluate_with_output_budget`; `blocked || final_action == Block` → `PolicyBlocked`; missing `sanitized_payload` → `EvaluationFailed`; non-string sanitized → `EvaluationFailed`.
- Produces (stream/mod.rs): `pub(crate) fn output_failure_kind(cause: NativeOutputFailureCause) -> NativeStreamFailureKind` — the mapping currently duplicated in `text/processing.rs`, `remainder.rs`, and `arguments.rs`. Migrate all three call sites in this task (coordinated cleanup; `arguments.rs` migrates in Task 4 together with its rework, leave its duplicate until then).
- Produces (text/completed.rs): `pub(super) struct CompletedText { pub(super) raw: String, pub(super) approved: String }` and `NativeTextState::{put_completed, completed_approved, remove fields on drop}` with retained accounting mirroring `put_custom_completed` (cap `MAX_COMPLETED_TEXT_FIELDS`, fail-closed `InputLimit`).
- Produces (text.rs): `TextField` loses `delta_slots: Vec<EventSlot>`; `accept_delta` becomes mode-uniform:
  1. flush `open_slot` (append piece to `approved`, `rewrite_delta`, approve);
  2. append to `raw` and `raw_carry` (bounds checks as today);
  3. `stream_piece(&mut field, policy, frame_budget) -> Result<String>`: scrub safe prefix into `scrubbed_carry` → cut restore-safe prefix → if `policy.enabled`, `evaluate_text_piece(prefix, Some(frame_budget))` (record observations; map failure via `output_failure_kind`) → `rehydrate_text_bounded` on the approved piece (record restoration) → return piece;
  4. carries empty → `approved.push_str(piece)`, `rewrite_delta(slot, piece)`, approve; else `open_slot = Some({slot, piece})`.
  `frame_budget = staging_output_cap(frame.source_bytes())` — pass `source_bytes` into `accept` (extend `NativeTextState::accept` signature with `frame_source_bytes: usize`; update the two driver call sites).
- `accept_done` / `accept_part_done` / `finish_item`: replace the `policy.enabled` whole-field branch with the shared flush (`flush_field`: redact remaining `raw_carry`, feed through `stream_piece` semantics on the remainder, merge into `open_slot` if present else require empty remainder → `InvalidFrame`), then done/part text = `approved` concat, `put_completed(raw, approved)`. Done for an already-completed key: verify `raw` equality, reuse `completed_approved`. `approve_buffered` is deleted; `rewrite.rs` keeps `rewrite_delta/rewrite_done/rewrite_part` unchanged.
- `custom.rs`: `complete_custom_field` drops its `policy.enabled` branch — always uses the unified flush; `approve_supplied_custom` keeps `process_complete` for complete-supplied first representations (single whole-piece evaluation) and reuses `custom_completed` as today.

- [ ] Step 1: Rewrite tests in `text_tests.rs`:
  - REWRITE `codex_text_holds_unproven_policy_context` → `codex_text_streams_pieces_under_enabled_policy`: deltas `"safe HID"`, `"DEN-42 danger"` with a `HIDDEN-[0-9]+` Block rule assert both delta slots release before done (per-frame evaluation finds no match), done text equals the concat `"safe HIDDEN-42 danger"`, stream completes — documenting the accepted cross-delta loss. Add a within-frame case: a single delta containing `HIDDEN-42` → `PolicyBlocked` with `final_action == Block` and `rule_hits_total >= 1`, nothing released.
  - ADD `codex_text_enabled_scrubs_every_secret_split`: mirror `codex_text_scrubs_every_secret_split` (every char-boundary cut, multibyte text, overlapping secrets, marker overlap) with `enabled = true` and an allow-rules engine; assert concat equality with the expected scrubbed/restored text and no leak at any cut.
  - ADD `codex_text_enabled_restores_split_token`: token split across three deltas under enabled policy; assert per-delta release of safe prefixes, concat equals whole-field restore, no `__PKV_` leak.
  - ADD `codex_text_done_repeats_released_concat`: deltas then done; assert done `text` == concatenation of released delta strings exactly (byte-for-byte), and a second full representation (part done) reuses the recorded approved without re-evaluation (conflicting raw → `InvalidFrame`).
  - KEEP unchanged: `codex_text_parses_and_bounds_native_frames`, `codex_text_interleaves_items_and_reasoning`, `codex_text_rechecks_full_done_values`, `codex_text_preserves_order_and_bounds_pending_state`, `codex_text_scrubs_every_secret_split` (all exercise the disabled path, whose observable behavior is unchanged).
  - In `custom_tests.rs`: REWRITE `codex_custom_blocks_cross_delta_content_once` → `codex_custom_blocks_within_frame_content_once`: cross-delta `"safe BL"` + `"OCK_ME"` now completes with concat (assert `complete` outcome, concat text); a single delta containing `BLOCK_ME` blocks once with exactly one `response.failed` and nothing released. KEEP all other custom tests (their assertions are concat-equality based and hold).
- [ ] Step 2: Run `cargo test -p pokrov-proxy-llm --lib codex_text` and `cargo test -p pokrov-proxy-llm --lib codex_custom` → expected FAIL (new assertions).
- [ ] Step 3: Implement `evaluate_text_piece`, `output_failure_kind`, `text/completed.rs`, the mode-uniform `accept_delta`/`stream_piece`/`flush_field`, the done/part/finish rewrite, and the custom unification per the interfaces above. Delete `delta_slots`, `approve_buffered`, and the duplicated cause mappings in `processing.rs`/`remainder.rs`.
- [ ] Step 4: Run `cargo test -p pokrov-proxy-llm --lib codex_text` and `cargo test -p pokrov-proxy-llm --lib codex_custom` → expected PASS.
- [ ] Step 5: Run `cargo test -p pokrov-proxy-llm --lib codex_remainder` → expected PASS (`codex_remainder_blocks_side_field_on_text_delta` now fails at the delta frame itself with `PolicyBlocked`; if it still asserts hold-until-done, update it in this step to assert the immediate per-frame block — it is a remainder-behavior test, not a holdback test).

**Acceptance:** Both policy modes stream text, refusal, reasoning, summary and custom-input deltas per source frame with holdback; done/part representations carry the released concat; within-frame blocks fail closed; split credentials and markers never leak in either mode.

**Note (intermediate state):** until Task 3 lands, `output_item.done` and terminal frames still whole-frame-evaluate their text members; with transforming rules this can differ from the released concat. Tests asserting item/terminal text consistency under transforming rules belong to Task 3; the suite stays green because no existing enabled-mode test combines transforming text rules with item/terminal text repeats (verified: `codex_stream_interleaves_content_and_calls` transforms only arguments).

### Task 3: Hold repeated full texts out of item and terminal frame passes

**Depends on:** Task 2
**Files:**
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/stream/remainder.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/stream/text.rs` (declare `mod snapshot;`)
- Create: `crates/pokrov-proxy-llm/src/handler/codex/stream/text/snapshot.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/stream/rewrite.rs` (migrate `process_frame_remainder` call sites to the new held type)
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/stream/text/custom.rs` (same migration)
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/stream/driver.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/stream/driver/terminal.rs`
- Test: `crates/pokrov-proxy-llm/src/handler/codex/stream/driver_policy_tests.rs`
- Test: `crates/pokrov-proxy-llm/src/handler/codex/stream/reconciliation_tests.rs`

**Interfaces:**
- Produces (remainder.rs) — clean cutover, migrate every caller:
  ```rust
  pub(crate) enum FieldSegment { Key(&'static str), Index(usize) }
  pub(crate) struct HeldField { pub(crate) path: Vec<FieldSegment>, pub(crate) text: String }
  pub(crate) fn process_frame_remainder(
      frame: &mut NativeFrame, held: &[HeldField],
      policy: &NativeOutputPolicy, observations: &mut NativeStreamObservations,
  ) -> Result<(), NativeStreamFailure>
  pub(crate) fn take_held_fields(value: &mut Value, held: &[HeldField]) -> Result<(), ()>
  pub(crate) fn put_held_fields(value: &mut Value, held: &[HeldField]) -> Result<(), ()>
  ```
  `field_is_string`/`take_field`/`put_field` generalize to walk `FieldSegment` (object keys and array indices; an index past the array end or a non-object parent is an error → `InvalidFrame`). Existing single-field callers construct `HeldField { path: vec![FieldSegment::Key("delta")], text }` etc.
- Produces (text/snapshot.rs):
  ```rust
  pub(super) struct ItemTextField {
      pub(super) key: TextKey,
      pub(super) path: Vec<FieldSegment>,
      pub(super) raw: String,
  }
  /// Collects output_text/refusal/reasoning_text parts of `item.content` and
  /// summary_text parts of `item.summary` with their array paths.
  pub(super) fn collect_item_texts(
      item: &Value, base: Vec<FieldSegment>,
      item_id: &str, output_index: u64,
  ) -> Result<Vec<ItemTextField>, NativeStreamFailure>
  impl NativeTextState {
      /// Resolves collected texts against open fields (flush + verify raw),
      /// the completed map (verify raw, reuse approved) and unseen texts
      /// (one whole-piece evaluation via process_complete, recorded).
      pub(super) fn resolve_item_texts(
          &mut self, fields: Vec<ItemTextField>,
          pending: &mut PendingEvents, policy: &NativeOutputPolicy,
      ) -> Result<Vec<HeldField>, NativeStreamFailure>
  }
  ```
- Produces (driver): `TerminalApprovals` gains `texts: Vec<HeldField>`. `EvalState::approve_complete` signature becomes `approve_complete(&mut self, frame: NativeFrame, budget: usize, held: Vec<HeldField>)` — take held out, `process_value`, put held back, `set_value`, push, approve. `accept_item` (done, non-call/custom) calls `finish_item`, then `collect_item_texts(item, [Key("item")], …)` + `resolve_item_texts`, then `accept_complete` with the held list. `prepare_terminal` (driver/terminal.rs) calls the same pair per message/reasoning output item with base `[Key("response"), Key("output"), Index(i)]` and returns the texts in `TerminalApprovals`; `accept_terminal` passes them through `take_held_fields`/`put_held_fields` around `process_value`, before the existing `reinsert_approved_arguments`/`reinsert_approved_custom_inputs`.

- [ ] Step 1: REWRITE `codex_stream_rechecks_terminal_response` (driver_policy_tests.rs): hostile completed snapshot whose `msg_1` text differs from the released deltas (`"safe"` released, terminal says `"block-me"`) → fail closed `invalid_frame` (consistency mismatch now precedes any evaluation). Add a companion case `codex_stream_terminal_fresh_field_blocks`: a never-streamed output item in the terminal whose text contains the blocked marker → `policy_blocked`, one failure frame. Keep the existing within-frame delta-block coverage from Task 2.
- [ ] Step 2: REWRITE `codex_stream_part_done_finalizes_buffered_text` (reconciliation_tests.rs) → `codex_stream_part_done_matches_released_deltas`: with enabled policy, assert each delta is delivered as soon as its frame arrives (collect with per-poll timeouts while the source gate is closed), and the part-done `part.text` equals the byte concatenation of the delivered deltas.
- [ ] Step 3: REWRITE `codex_stream_completed_snapshot_approves_buffered_arguments` stays (arguments land in Task 4; if it fails on argument expectations at this stage, scope this task's run to the text/driver filters and execute it fully in Task 4).
- [ ] Step 4: Run `cargo test -p pokrov-proxy-llm --lib codex_stream` → expected FAIL on the new tests.
- [ ] Step 5: Implement the `FieldSegment`/`HeldField` generalization, `text/snapshot.rs`, and the driver/terminal wiring per the interfaces. Migrate all `process_frame_remainder` callers in `rewrite.rs` and `custom.rs`.
- [ ] Step 6: Run `cargo test -p pokrov-proxy-llm --lib codex_stream`, `cargo test -p pokrov-proxy-llm --lib codex_remainder`, `cargo test -p pokrov-proxy-llm --lib codex_text`, `cargo test -p pokrov-proxy-llm --lib codex_custom` → expected PASS.

**Acceptance:** `output_item.done` and terminal frames carry exactly the released concatenations for streamed fields, evaluate unseen texts exactly once, and never re-evaluate released text; hostile repeats fail closed.

### Task 4: Stream function-call argument deltas through the core lexer

**Depends on:** Tasks 1 and 3 (Task 3 for the `HeldField` call-site shape in `arguments/rewrite.rs`)
**Files:**
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/stream/arguments.rs`
- Modify: `crates/pokrov-proxy-llm/src/handler/codex/stream/arguments/rewrite.rs`
- Test: `crates/pokrov-proxy-llm/src/handler/codex/stream/arguments_tests.rs`
- Test: `crates/pokrov-proxy-llm/src/handler/codex/stream/reconciliation_tests.rs`

**Interfaces:**
- Consumes: `pokrov_core::rehydrate::ArgumentDeltaState` (Task 1), `NativeOutputPolicy::evaluate_text_piece` (Task 2), `HeldField` (Task 3), `output_failure_kind` (Task 2).
- Produces (arguments.rs): `CallState` reworked to `{ binding, raw: String, raw_carry: String, scrubbed_carry: String, lexer: ArgumentDeltaState, open_slot: Option<OpenArgSlot>, released: String, approved: Option<String> }` with `OpenArgSlot { slot: EventSlot, piece: String }`; `retained_len` charges all strings + `lexer.retained_len()`. New private methods:
  - `stream_fragment(&mut self, key, frame, pending, policy)`: flush previous open slot → append `delta` to `raw`/`raw_carry` (bounds) → scrub safe prefix into `scrubbed_carry` → `evaluate_text_piece(scrubbed_piece, Some(staging_output_cap(frame.source_bytes())))` → `lexer.push(approved_piece, &policy.rehydration)` (record report; `ArgumentOutcome::Opaque` → `InvalidFrame` fail closed) → released text → if `scrubbed_carry` empty and `!lexer.has_pending()`: `released.push_str`, `rewrite_item… rewrite_delta slot`, approve; else `open_slot = Some({slot, text})`.
  - `complete_call(&mut self, key, supplied, pending, policy) -> Result<String>`: source consistency `decode(supplied) == decode(raw)` (existing `ensure_consistent`) → flush scrub carry + policy piece + `lexer.take_pending`, merge into `open_slot` (else empty-remainder invariant → `InvalidFrame`) → **`ArgumentSlots::decode_text(&released)` must succeed, else `InvalidFrame`** → `approved = Some(released.clone())`.
  - `accept_delta` delegates to `stream_fragment`; `accept_done`/`accept_item_done`/`rewrite_item`/`resolve_unsuccessful_item` use `complete_call` and rewrite every representation with `released`. Complete-supplied first representations (added/item/terminal with full arguments, no deltas) keep today's `process_arguments` decode→policy→encode path and record its result as `released`. `discard_unfinished` additionally drops open slots and the lexer. `delta_slots` and `resolve_delta_slots` (arguments/rewrite.rs) are deleted; `rewrite_item_slot`/`rewrite_arguments_slot`/`approve_item_slot` migrate to `HeldField` paths (`[Key("item"), Key("arguments")]`, `[Key("arguments")]`, `[Key("delta")]`).
- Produces: `NativeArguments::accept` signature gains the frame source-bytes budget (mirrors Task 2's driver change; single dispatch site).

- [ ] Step 1: Rewrite `arguments_tests.rs`:
  - REWRITE `codex_arguments_wait_for_complete_json` → `codex_arguments_stream_fragments_and_validate_at_completion`: each delta slot releases its piece per frame; assembled released deltas parse as the same JSON as the done arguments; done `arguments` equals the byte concat of released deltas.
  - REWRITE `codex_arguments_parallel_calls_do_not_mix`: assert per-frame release for both interleaved calls and per-call JSON validity at completion (drop the mid-stream "nothing releases" assertions).
  - REWRITE `codex_arguments_restore_only_string_values`: single-fragment call; released concat restores the token inside the string value (escaped correctly by the lexer), object keys stay literal, non-string leaves untouched.
  - REWRITE `codex_arguments_rewrite_every_representation`: all four representations (delta concat, done, item done, terminal) equal the released concat; keep the escaped-JSON and token-key cases.
  - REWRITE the block section of `codex_arguments_reject_conflicts_and_overflow`: a delta containing the full blocked marker → immediate `PolicyBlocked`; a marker split across two deltas → completes (accepted loss, assert concat); keep unchanged: malformed done, identity reuse, changed later arguments, delta-after-approval, per-call and aggregate overflow, pending overflow, call-count cap.
  - ADD `codex_arguments_lexer_restores_split_token_valid_json`: token split at every boundary inside a JSON string value across three deltas (including an original containing `"`/`\`/newline, mirroring core `escapes_original_and_preserves_split_inner_escapes`); assert assembled released JSON parses and equals the expected value, and the done representation matches.
  - ADD `codex_arguments_lexical_fault_fails_closed`: a delta sequence that cannot form valid JSON (e.g., `{"a":` then `oops}`) → `InvalidFrame` at the faulting fragment, nothing further released.
  - ADD `codex_arguments_released_json_invalid_fails_closed`: a Replace rule whose replacement injects an unescaped quote into a fragment; completion validation → `InvalidFrame`.
- [ ] Step 2: Run `cargo test -p pokrov-proxy-llm --lib codex_arguments` → expected FAIL.
- [ ] Step 3: Implement the `CallState` rework per the interfaces. Delete `resolve_delta_slots` and `delta_slots`.
- [ ] Step 4: Run `cargo test -p pokrov-proxy-llm --lib codex_arguments` → expected PASS. Run `cargo test -p pokrov-proxy-llm --lib codex_stream` → expected PASS (including `codex_stream_completed_snapshot_approves_buffered_arguments` and `codex_stream_unsuccessful_terminal_preserves_completed_arguments`, whose assertions are concat-based and hold; `codex_stream_unsuccessful_terminals_discard_unfinished_calls` unchanged).

**Acceptance:** Argument deltas stream per frame with credential holdback, marker restoration keeps the assembled inner JSON valid at every split, completion validates the released JSON fail-closed, and every repeated representation carries the released concat.

### Task 5: Prove liveness, scale, and integration parity through the real route

**Depends on:** Tasks 2, 3, 4
**Files:**
- Test: `crates/pokrov-proxy-llm/src/handler/codex/stream/driver_tests.rs`
- Modify: `tests/integration/codex_native_tools.rs`
- Modify (only if assertions pin the old contract): `tests/integration/codex_native_review_fixes.rs`
- Reuse (no edits expected): `tests/integration/codex_native_stream.rs`, `tests/integration/codex_native_custom_tools.rs`, `tests/security/codex_native_static_auth.rs`, `tests/performance/codex_native_overhead.rs`

- [ ] Step 1: ADD `codex_stream_streams_first_delta_under_enabled_policy`: controlled source yields `response.created` + one `output_text.delta` and then holds the gate closed; with an enabled allow-engine policy, assert the delta frame reaches downstream before EOF and the source is still open.
- [ ] Step 2: ADD `codex_stream_completes_megabyte_answer_through_tiny_deltas`: ≥1 MiB answer delivered as ~80-byte `output_text.delta` frames (plus matching done/item/terminal) under an enabled allow-engine policy with a 5 MiB buffer limit; assert `complete` outcome, done text equals the delta concat, and no `input_limit`. This is the regression proof for the incident class (the old path failed ≥ ~67 KB).
- [ ] Step 3: Run `cargo test -p pokrov-proxy-llm --lib codex_stream` → expected PASS.
- [ ] Step 4: Adjust `tests/integration/codex_native_tools.rs`: the `custom.tools_mask` fixture splits the word `split` across argument-delta boundaries; under per-frame evaluation neither fragment matches, so the masked word would survive. Move the split points so the masked word lies within one fragment (keeping the escaped-JSON splits for other fragments), preserving the assertion that the assembled arguments contain `[MASKED]`; add a comment stating that a match straddling fragment boundaries is accepted loss (chat parity). Keep the blocked and conflicting-terminal cases unchanged (blocked marker is within one delta; conflict fails closed `invalid_frame`).
- [ ] Step 5: Run the integration/security/performance gates unchanged:
  - `cargo test -p pokrov --test integration codex_native` → expected PASS (`codex_native_stream` late-block case blocks within a single delta; ordered/concat assertions hold)
  - `cargo test -p pokrov --test security codex_native` → expected PASS (split-credential SSE scrubbing holds in both modes)
  - `cargo test -p pokrov --release --test performance codex_native_overhead` → expected PASS with P95 ≤ 50 ms; if the tools fixture's added per-fragment evaluations move P95, re-measure and report — do not relax the budget.

**Acceptance:** First deltas are live under enabled policy, megabyte answers complete through tiny deltas, and the real-route integration, security, and performance gates pass without weakened assertions.

### Task 6: Publish the contract delta and run the full verification

**Depends on:** Task 5
**Files:**
- Modify: `docs/configuration.md` (lines ~1506–1514, "Native SSE guarantee")
- Modify: `docs/superpowers/specs/2026-12-15-codex-native-passthrough-design.md` (append an amendment, following the existing "Amendment" convention at the top of the file)

- [ ] Step 1: Replace the two superseded bullets in `docs/configuration.md` "Native SSE guarantee":
  - Bullet 3 ("With `output_sanitization: true`, policy contexts that cannot prove a safe prefix wait for a complete logical field boundary…") becomes: *With `output_sanitization: true`, output policy is evaluated per source frame on the safe prefix of each text, reasoning, refusal and custom-tool-input delta, using the same evaluation shape as the live Chat path. A policy match straddling a delta boundary is therefore not detected — identical to the Chat live path. Exact holdback for known credentials and reversible `__PKV_` markers is kept per field identity, so a credential or marker split across deltas is still held back, scrubbed and restored. Repeated full representations (`response.output_text.done`, `response.content_part.done`, `response.output_item.done`, terminal output items) carry exactly the concatenation of the pieces already released for that field; a conflicting repeat fails closed.*
  - Bullet 4 (function-call arguments) becomes: *Function-call argument deltas are assembled independently per call `(item_id, output_index)` and released per source frame with the same per-frame policy evaluation, credential holdback and reversible-marker restoration that keeps the assembled inner JSON valid; a lexical fault or an assembled-released JSON that does not decode fails closed. At completion the released concatenation is validated as executable JSON; `response.function_call_arguments.done`, `response.output_item.done` and terminal items carry exactly that concatenation, and malformed or conflicting repeats fail closed. A call whose complete arguments first appear in an added/item/terminal representation is evaluated once as complete JSON. On unsuccessful terminals, completed calls keep their already-released arguments after consistency checking, while unfinished calls and partial fragments are discarded. Custom (freeform) tool calls follow the same per-call streaming, release and consistency rules for `input`, without a JSON validity gate.*
  - Update bullet 2's trailing sentence ("With `output_sanitization: false`, safe prefixes release as soon as possible…") to state that both modes release per frame and only the policy step differs.
- [ ] Step 2: Append the design-spec amendment: §6's "Аргументы инструментов" bullet and the accumulate-then-evaluate text contract are superseded by the 2026-12-17 decision (per-frame release, chat-parity cross-delta detection loss, released-concat repeats, completion-time JSON validation). Keep the original text; add the amendment paragraph above it, matching the file's existing amendment style.
- [ ] Step 3: Run the full verification:
  ```sh
  cargo test -p pokrov-core --lib rehydrate
  cargo test -p pokrov-proxy-llm
  cargo test -p pokrov --test integration codex_native
  cargo test -p pokrov --test security codex_native
  cargo test -p pokrov --release --test performance codex_native_overhead
  cargo clippy --all-targets --all-features
  cargo fmt --check
  ```
  Expected PASS on all; `cargo fmt --check` must show no diff (formatting preserved, never reformatted).

**Acceptance:** The documented native contract matches the shipped behavior; the full crate suite, integration, security, release-mode performance gates, clippy, and fmt checks pass.

## Dependency / Execution Order

```text
Task 1 (core export) ─────────────┐
Task 2 (text/custom streaming) ───┼── Task 4 (arguments) ──┐
        └── Task 3 (hold-out) ────┘                        ├── Task 5 (gates) ── Task 6 (docs + full check)
```

Tasks 1 and 2 are independent of each other and can run in parallel. Task 3 depends on Task 2 (completed map, `evaluate_text_piece`). Task 4 depends on Tasks 1 and 3. Tasks 5 and 6 are sequential joins.

## Risks

- **Hot-path/P95 (P1):** per-delta evaluator invocation replaces one whole-field call per field; the chat live path already pays this per frame, and the driver's existing `spawn_blocking` offload is unchanged. The release-mode `codex_native_overhead` gate is the proof; a regression there is a release blocker, not a reason to relax the budget.
- **Memory (P1):** completed fields retain `raw + approved` (≈2× logical output) until the terminal, charged against `max_retained_bytes` (5 MiB in the runtime config) and fail-closed `InputLimit`; a long multi-field answer that exceeds the cap fails closed rather than silently dropping verification.
- **Cross-delta detection loss (accepted, P0-by-decision):** a policy regex match straddling a delta boundary is no longer detected on the native path — identical to the chat live path and explicitly accepted by the user; the doc delta states it. Known-credential and marker holdback is unaffected.
- **Policy replacement breaking inner argument JSON (P2):** accepted chat-parity risk; the completion-time decode validation fails the stream closed (`InvalidFrame`) instead of emitting unexecutable arguments.
- **Repeat-consistency regressions (P0):** every full representation is rewritten from the released concat and verified against the assembled raw; hostile repeats fail closed. This is pinned by Tasks 2–4 tests rather than trusted.