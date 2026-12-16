# Native Protocol Header Forwarding Implementation Plan

**Goal:** Forward the Codex Responses protocol headers a client sends on the native endpoints to the upstream, in both upstream modes, without forwarding credentials or arbitrary client headers.
**Architecture:** The API layer extracts an allow-listed set of protocol headers from the inbound request, validates them (single value, non-empty, bounded size), and passes them to the proxy; the native upstream dispatcher applies them before the configured static headers, so operator configuration wins on a name clash.
**Tech stack:** Rust workspace (`pokrov-api`, `pokrov-proxy-llm`), existing test harnesses only.
**Spec:** this plan (contract delta below), together with `docs/superpowers/specs/2026-12-15-codex-native-passthrough-design.md`.

## Global Constraints
- Follow AGENTS.md: minimal surface, no new dependencies, metadata-only audit (no header values in logs or audit), files ≤ 550 lines under normal rustfmt layout, English comments above code, do not run `cargo fmt`.
- Generic only: no provider, vendor or deployment name may be special-cased.
- Legacy `/v1/*`, BYOK and MCP endpoints are untouched.
- No new allocations in the sanitization hot path: one small header map per request, built once before dispatch; nothing inside JSON or SSE processing.
- Do not touch `Cargo.toml`/`Cargo.lock`. Do not commit. Do not spawn other agents.
- Docs are updated in place in `docs/configuration.md`, plus `config/README.md` when the example changes.
- A test filter that matches zero tests is not a pass. Run workspace gates only after the integrated change is complete.

## Contract delta
| Inbound header | Forwarded upstream |
|---|---|
| `OpenAI-Beta`, `Originator`, `User-Agent`, `Version`, `session_id`, `conversation_id`, `X-Codex-Turn-State`, `X-Codex-Turn-Metadata`, `X-Codex-Window-Id`, `X-Codex-Beta-Features`, `X-Codex-Routing-Hint`, `X-Client-Request-Id` | yes, when present and valid, in both modes |
| `Authorization`, `Chatgpt-Account-Id` | only through the existing mode-specific credential rules |
| `X-Pokrov-Api-Key`, `X-Litellm-Api-Key`, `x-api-key`, `Cookie`, `Host`, `Content-Type`, `Content-Length`, `Connection`, `Transfer-Encoding`, `Accept`, `Accept-Encoding`, hop-by-hop headers, every header not listed above | never |

Rules: each forwarded name carries at most one value; a value must be non-empty after trimming and at most 8192 bytes; the total forwarded size must not exceed 16384 bytes. A violation returns `400 invalid_request` with a fixed message that names the header but never its value, before routing and before any upstream dispatch. A configured static header with the same name replaces the forwarded value. Audit gains no new fields and never records header values.

## Review Focus
| Priority | Risk | Covered by |
|---|---|---|
| P0 | A credential or gateway/corporate header reaches the upstream through the forwarding path | `codex_native_protocol_headers_never_forward_credentials` |
| P0 | An oversized, repeated or malformed value is dispatched or logged | `codex_native_protocol_headers_reject_invalid_values` |
| P1 | A static header no longer overrides a forwarded one | `codex_native_protocol_headers_static_overrides_forwarded` |
| P1 | Legacy endpoints or streaming JSON/SSE processing change | existing `llm_proxy_*` and `codex_native_*` suites unchanged |

### Task 1: Forward allow-listed protocol headers

**Depends on:** the static-auth plan and its follow-up H are complete
**Files:**
- Modify: `crates/pokrov-api/src/handlers/codex.rs`, `crates/pokrov-api/src/handlers/codex/tests.rs`, `crates/pokrov-proxy-llm/src/types.rs`, `crates/pokrov-proxy-llm/src/upstream/codex.rs`, `crates/pokrov-proxy-llm/src/upstream/codex_tests.rs`, `crates/pokrov-proxy-llm/src/upstream/codex_tests/support.rs`, `crates/pokrov-proxy-llm/src/upstream/codex_tests/static_auth.rs`, `crates/pokrov-proxy-llm/src/handler/codex/test_support.rs`, `tests/common/codex_test_support.rs`, `tests/security/codex_native_metadata_leakage.rs`, `docs/configuration.md`
- Test: `tests/integration/codex_native_protocol_headers.rs` (new), registered in `tests/integration.rs`

**Interfaces:**
- Consumes: the inbound `HeaderMap` in `handle_codex`; the native request type built for `execute_codex`; `apply_static_upstream_headers`
- Produces: in `pokrov-api`: `fn codex_protocol_headers(headers: &HeaderMap) -> Result<HeaderMap, ApiError>` (allow-list, validation and the fixed error message); the proxy request type carries `protocol_headers: HeaderMap` (empty by default); the native dispatcher applies them after credentials and before the configured static headers

- [ ] Step 1: Add `codex_native_protocol_headers_forwarded`, `codex_native_protocol_headers_never_forward_credentials`, `codex_native_protocol_headers_reject_invalid_values`, `codex_native_protocol_headers_static_overrides_forwarded`, covering JSON, SSE and compact, in both modes.
- [ ] Step 2: Run `cargo test -p pokrov --test integration codex_native_protocol_headers` -> expected FAIL (file missing).
- [ ] Step 3: Implement `codex_protocol_headers`, thread the map through the proxy request type, apply it in the native dispatcher; add a leakage assertion with a sentinel value.
- [ ] Step 4: Run `cargo test -p pokrov-api codex_`, `cargo test -p pokrov-proxy-llm --lib codex_`, `cargo test -p pokrov --test integration codex_native`, `cargo test -p pokrov --test security codex_native` -> expected PASS.
- [ ] Step 5: Document the forwarded set, the rules and the precedence in `docs/configuration.md`.

**Acceptance:** Every row and rule of the contract delta holds in an integration test; no header value appears in logs or audit; existing suites pass unchanged.

## Dependency / Execution Order
Static-auth plan + follow-up H -> Task 1. Task 1 shares `handlers/codex.rs`, `upstream/codex.rs` and the documentation with the credential-routing plan and must run serially with it.
