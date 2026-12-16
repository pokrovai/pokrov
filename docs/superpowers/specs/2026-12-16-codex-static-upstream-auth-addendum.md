# Spec addendum: static upstream auth for native Codex passthrough

**Parent spec:** `docs/superpowers/specs/2026-12-15-codex-native-passthrough-design.md`  
**Status:** Approved contract delta. Supersedes the parent’s passthrough-only authentication requirement, not its native protocol, sanitization or isolation guarantees.

## Goal

Make Pokrov the client-facing gateway for native Codex Responses while CPA (CLIProxyAPI v8.0.77) retains responsibility for ChatGPT OAuth accounts.

```text
Client → Pokrov → CPA → CPA plugin → corporate LiteLLM → ChatGPT
```

The client authenticates to Pokrov. Pokrov authenticates to CPA with its configured access key and supplies the corporate LiteLLM key. The CPA plugin carries that key onward using the request-derived `header:X-Litellm-Api-Key` auth attribute.

## Configuration contract

`llm.providers[].codex_passthrough: true` selects the native Responses protocol, **not** the credential source. The provider-level `upstream_auth_mode` overrides `auth.upstream_auth_mode`; omission inherits the global mode.

| Requirement | Effective `static` | Effective `passthrough` |
|---|---|---|
| `auth.api_key` | Required upstream access key, `env:` or `file:` reference | Absent or empty |
| Additional `auth.headers` | Optional and free-form under the generic provider header rules; no specific header is required (follow-up H, 2026-12-16: the former "exactly one `X-Litellm-Api-Key`" requirement is removed) | Same |
| Configured `Chatgpt-Account-Id`, `X-Pokrov-Api-Key`, `Authorization` | Forbidden | Forbidden |
| Other configured headers | Existing secret-reference, reserved-name and duplicate-name rules | Same |

Both modes retain the existing HTTP/HTTPS URL restrictions, `/responses` default path, fixed `/compact` suffix, API-key gateway requirements and native prompt-guard restrictions. Plain HTTP is appropriate only on a protected connection.

## Request and upstream contract

Both `POST /backend-api/codex/responses` and `POST /backend-api/codex/responses/compact` authenticate the gateway before selecting the winning native provider’s effective mode.

| Boundary | Effective `static` | Effective `passthrough` |
|---|---|---|
| Client → Pokrov | Valid `X-Pokrov-Api-Key` or gateway Bearer; an additional OAuth Bearer beside a dedicated gateway key is not selected as a provider credential and is never forwarded; any inbound `Chatgpt-Account-Id` value (valid-looking, blank or repeated) is rejected with `400 invalid_request` before dispatch | Independent `X-Pokrov-Api-Key`, exactly one valid RFC 6750 OAuth Bearer distinct from every gateway key, exactly one valid account ID |
| Pokrov → upstream | `Authorization: Bearer <configured CPA key>`; no account header | Request OAuth Bearer and corresponding sensitive `Chatgpt-Account-Id` |
| Both upstream modes | All configured static headers, including the configured corporate key; never forward the gateway key or accept an inbound corporate-key override | Same |
| Terminal audit | `auth_mode=static`, `credential_origin=Config` | `auth_mode=passthrough`, `credential_origin=Request` |
| Native scrubber | CPA key and every configured header value | OAuth token, account ID and every configured header value |

In effective `static` mode only ambiguity of the gateway credential itself is rejected. Missing or invalid gateway credentials remain `401`; existing passthrough credential errors remain unchanged.

## Invariants and non-goals

- Missing configured secrets fail closed under the existing startup policy or return `503 upstream_unavailable`; never fall back to a client credential, another provider or an unauthenticated request.
- Preserve native envelope handling, server-selected profiles, rate limits, input enforcement, JSON/compact/SSE processing, bounded streaming, permitted restoration, redirect rejection and retry boundaries.
- Scrub credentials even with output policy disabled. Never disclose them through responses, forwarded error/quota metadata, logs, traces or audit. Preserve safe allow-listed upstream metadata.
- Keep exactly one metadata-only terminal audit per request, including rejection, failure and cancellation. Preserve existing unresolved-request defaults before a native provider is known.
- Leave `/v1/*`, ordinary static providers, BYOK, existing OAuth passthrough, GLM routing through zai-gate and direct aihub access unchanged.
- No new protocol, provider type, authentication mode, OAuth manager, retry engine, scheduler, cache, hot reload, dependency, CPA/plugin implementation or deployment change.

