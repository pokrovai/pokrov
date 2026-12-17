# Pokrov Runtime Configuration Reference

Complete reference for all YAML configuration fields in `pokrov.example.yaml`.

## Table of Contents

- [server](#server)
- [logging](#logging)
- [observability](#observability)
- [shutdown](#shutdown)
- [security](#security)
- [auth](#auth)
- [identity](#identity)
- [rate_limit](#rate_limit)
- [sanitization](#sanitization)
- [ner](#ner)
  - [Multi-model execution](#multi-model-execution)
  - [Merge strategies](#merge-strategies)
  - [Timeout scaling](#timeout-scaling)
  - [Model fields](#model-fields)
  - [NER profile fields](#ner-profile-fields)
- [prompt_injection](#prompt_injection)
- [llm](#llm)
  - [Codex native Responses passthrough](#codex-native-responses-passthrough)
- [mcp](#mcp)
- [response_envelope](#response_envelope)
- [Evaluate API Request Fields](#evaluate-api-request-fields)
- [Policy Actions](#policy-actions)
- [Evaluation Modes](#evaluation-modes)
- [Detection Categories](#detection-categories)
- [Enabled flag defaults](#enabled-flag-defaults)
- [Required fields and omitted blocks](#required-fields-and-omitted-blocks)

---

## Enabled flag defaults

Quick reference for boolean switches. A flag without a default is required at
parse time; omitting it is a configuration error.

| Field | Default | Notes |
|-------|---------|-------|
| `llm.providers[].enabled` | **required** | Must be `true` or `false`. |
| `llm.routes[].enabled` | `true` | Set `false` to disable a route. |
| `sanitization.enabled` | `true` | Set `false` to disable the sanitization engine. |
| `sanitization.profiles.<name>.ner_enabled` | `false` | Built-in `strict` profile defaults to `true`. |
| `sanitization.profiles.<name>.custom_rules[].enabled` | `true` | Set `false` to disable a rule. |
| `sanitization.profiles.<name>.deterministic_recognizers[].enabled` | `true` | Set `false` to disable a recognizer. |
| `ner.enabled` | `true` if `ner:` exists | Omitting the whole `ner:` section disables NER. |
| `mcp.servers[].enabled` | `true` | Set `false` to disable a server. |
| `mcp.servers[].tools.<tool>.enabled` | `true` | Set `false` to block a tool. |
| `mcp.defaults.output_sanitization` | `true` | Set `false` to disable MCP output sanitization. |
| `mcp.defaults.sanitize_arguments` | `false` | Set `true` to sanitize MCP arguments. |
| `prompt_injection.enabled` | `false` | Set `true` to enable the stage. |
| `prompt_injection.sources.mcp_tool_output` | `true` | Other sources default to `false`. |
| `rate_limit.enabled` | `false` | Set `true` to enable rate limiting. |
| `server.tls.enabled` | `false` | Set `true` with certificate/key files. |
| `observability.llm_payload_trace.enabled` | `false` | Debug-only; requires the `llm_payload_trace` build feature. |

## Required fields and omitted blocks

A field marked `_required_` in the section tables has no default; omitting it is
a configuration error. A block may still be optional: omitting the block and
omitting a field inside a present block are not the same thing.

### Always required top-level blocks

| Block | Required fields |
|-------|-----------------|
| `server` | `host`, `port` |
| `logging` | `level`, `format` |
| `shutdown` | `drain_timeout_ms`, `grace_period_ms` |

### Optional top-level blocks

| Block | Omission behavior |
|-------|-------------------|
| `security` | Defaults apply. `api_keys` is empty, so gateway auth may reject requests; do not omit when API-key auth is needed. |
| `auth` | Defaults apply (`upstream_auth_mode: static`, `gateway_auth_mode: api_key`). |
| `identity` | Defaults apply. |
| `rate_limit` | Disabled (`enabled: false`). |
| `sanitization` | **Enabled** with the built-in profiles (`enabled: true`); omitting it does not disable sanitization. |
| `ner` | NER is disabled. If the block exists, `enabled` defaults to `true`. |
| `prompt_injection` | Disabled (`enabled: false`). |
| `llm` | LLM proxy configuration is absent; the LLM path is not configured. |
| `mcp` | MCP mediation configuration is absent; MCP is not configured. |
| `observability` | Payload tracing is disabled (`llm_payload_trace.enabled: false`). |
| `response_envelope` | Default envelope behavior (`pokrov_metadata.mode: enabled`). |
| `server.tls` | TLS is disabled (`enabled: false`). |

### Required fields inside optional blocks

- `llm:` when present requires `providers`, `routes`, and `defaults`.
  - provider: `id`, `base_url`, `enabled` (required even though it is boolean);
  - route: `model`, `provider_id`;
  - defaults: `profile_id`, `output_sanitization`.
- `mcp:` when present requires `defaults` and `servers`.
  - defaults: `profile_id`;
  - server: `id`, `endpoint`.
- `sanitization.profiles.<name>` when present requires `categories`; a custom
  rule requires `id`, `category`, and `action`, plus `pattern` for every action
  except `dictionary`, `constant` for `action: constant`, and `dictionary` for
  `action: dictionary`; a deterministic recognizer requires `id`, `category`,
  and `action`, plus `constant` for `action: constant`.
- `ner:` when present uses default `enabled: true`, default model bindings, and
  the NER profile defaults; omitting the whole block disables NER.

`enabled: true` fields whose default is `true` can be omitted. `enabled` fields
whose default is `false` can also be omitted unless the feature must be enabled.
The exception is `llm.providers[].enabled`, which has no default and must always
be written.

---

## server

```yaml
server:
  host: 0.0.0.0
  port: 8080
  tls:
    enabled: false
    cert_file: null
    key_file: null
    client_ca_file: null
    require_client_cert: false
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `host` | `string` | _required_ | Bind address. Use `0.0.0.0` for all interfaces. |
| `port` | `u16` | _required_ | Listen port. |
| `tls.enabled` | `bool` | `false` | Enable TLS (HTTPS). Requires `cert_file` and `key_file`. |
| `tls.cert_file` | `string?` | `null` | Path to TLS certificate (PEM). Required when `tls.enabled: true`. |
| `tls.key_file` | `string?` | `null` | Path to TLS private key (PEM). Required when `tls.enabled: true`. |
| `tls.client_ca_file` | `string?` | `null` | Path to client CA bundle for mTLS. Required when `tls.require_client_cert: true`. |
| `tls.require_client_cert` | `bool` | `false` | Require client certificate for mTLS authentication. |

---

## logging

```yaml
logging:
  level: info
  format: json
  component: runtime
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `level` | `enum` | `info` | Log level: `trace`, `debug`, `info`, `warn`, `error`. |
| `format` | `enum` | `json` | Log format. Only `json` is supported in v1. |
| `component` | `string` | `runtime` | Component name included in all log entries. |

Pokrov installs a dedicated deny layer for tracing targets `h2` and `h2::*`,
independent of the configured `RUST_LOG`/`logging.level` filter. HTTP/2
implementation diagnostics can carry provider-controlled frame and GOAWAY data,
so `h2` debug/trace events stay suppressed even when a target-specific
`RUST_LOG` directive enables a submodule. Use Pokrov's own `llm_proxy` events
for request-level upstream diagnostics instead.

### Logging timestamps and startup failures

- Service logs use RFC 3339 timestamps in the host's local timezone. When the
  local UTC offset cannot be determined, Pokrov falls back to UTC rather than
  omitting the timestamp.
- The runtime enables the `time` crate's `local-offset` feature. That feature
  brings the transitive `num_threads` dependency used by the local-offset
  lookup; operators building with a locked dependency graph may see it in
  `cargo tree`.
- Fatal startup errors are emitted as one timestamped JSON record on stderr
  before the normal service-log subscriber is available. The record carries
  `timestamp`, `level` and the error message in `fields.message`; unlike
  service audit and lifecycle records it has no `component`, `action` or
  `target` fields.

---

## observability

```yaml
observability:
  llm_payload_trace:
    enabled: false
    output_path: /tmp/pokrov-llm-payload-trace.ndjson
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `llm_payload_trace.enabled` | `bool` | `false` | Write outbound LLM payloads to a local debug trace. Requires the `llm_payload_trace` build feature; release builds refuse startup when enabled. |
| `llm_payload_trace.output_path` | `string` | `/tmp/pokrov-llm-payload-trace.ndjson` | Trace file path. Treat the trace as sensitive: it contains payload data with Pokrov-owned secrets replaced by `[REDACTED]`. |

An actually configured response trace sink on an unguarded route keeps
sanitized Chat on the legacy buffered whole-response path, because the trace
finalizer needs the complete body. A route with a nonempty guard plan
suppresses this trace and remains on live sanitized Chat delivery. See
[Streaming output sanitization](#streaming-output-sanitization).

---

## shutdown

```yaml
shutdown:
  drain_timeout_ms: 5000
  grace_period_ms: 10000
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `drain_timeout_ms` | `u64` | _required_ | Max time (ms) to wait for in-flight requests to complete during graceful shutdown. |
| `grace_period_ms` | `u64` | _required_ | Total graceful shutdown window (ms). Must be >= `drain_timeout_ms`. After this, connections are force-closed. |

---

## security

```yaml
security:
  fail_on_unresolved_api_keys: false
  fail_on_unresolved_provider_keys: false
  api_keys:
    - key: env:POKROV_API_KEY
      profile: strict
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `fail_on_unresolved_api_keys` | `bool` | `false` | If `true`, runtime fails to start when any API key reference cannot be resolved. |
| `fail_on_unresolved_provider_keys` | `bool` | `false` | If `true`, runtime fails to start when any provider auth reference (API key or configured header) cannot be resolved. An invalid *resolved* header name/value does not abort startup; it marks that provider unavailable instead. |
| `api_keys` | `array` | `[]` | Gateway API key bindings. Each key maps to a sanitization profile. |
| `api_keys[].key` | `string` | _required_ | Secret reference: `env:VAR_NAME` (from environment) or `file:/path` (from file). |
| `api_keys[].profile` | `string` | _required_ | Sanitization profile to bind this key to. Must be one of `minimal`, `strict`, `custom`. |

---

## auth

```yaml
auth:
  upstream_auth_mode: static
  allow_single_bearer_passthrough: false
  gateway_auth_mode: api_key
  internal_mtls:
    identity_header: x-pokrov-client-cert-subject
    require_header: true
  mesh:
    identity_header: x-forwarded-client-cert
    required_spiffe_trust_domain: null
    require_header: true
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `upstream_auth_mode` | `enum` | `static` | Global default credential mode. `static` = Pokrov uses config credentials. `passthrough` = client-supplied bearer token forwarded to provider. A provider-level `llm.providers[].upstream_auth_mode` overrides this for requests routed to that provider; omitted provider values inherit this setting. |
| `allow_single_bearer_passthrough` | `bool` | `false` | Allow a single `Authorization: Bearer ...` header to serve as both gateway auth and upstream provider credential for ordinary endpoints. Only valid when the global `auth.upstream_auth_mode` is `passthrough`. Native static authentication accepts an authenticated gateway Bearer as gateway authentication only; it is never reused as an upstream OAuth credential, and passthrough native requests still require an independent `X-Pokrov-Api-Key`. See [Codex native Responses passthrough](#codex-native-responses-passthrough). |
| `gateway_auth_mode` | `enum` | `api_key` | Gateway authentication mode. `api_key` = validate against `security.api_keys`. `internal_mtls` = validate via client TLS certificates. `mesh_mtls` = validate via mesh identity header. |
| `internal_mtls.identity_header` | `string` | `x-pokrov-client-cert-subject` | Header name for passing client certificate subject in internal mTLS mode. |
| `internal_mtls.require_header` | `bool` | `true` | Whether the identity header must be present in internal mTLS mode. |
| `mesh.identity_header` | `string` | `x-forwarded-client-cert` | Header name for mesh identity (e.g., Istio `x-forwarded-client-cert`). |
| `mesh.required_spiffe_trust_domain` | `string?` | `null` | Optional SPIFFE trust domain to validate mesh identity. |
| `mesh.require_header` | `bool` | `true` | Whether the mesh identity header must be present. |

Effective upstream authentication is selected per request from the winning provider: `llm.providers[].upstream_auth_mode` when present, otherwise `auth.upstream_auth_mode`. In `static` mode Pokrov uses the provider's resolved `auth.api_key` (when configured) and configured `auth.headers`; in `passthrough` mode it forwards the client's `Authorization: Bearer` credential and does not install a configured `auth.api_key`. Provider-level overrides make mixed deployments possible: one instance can serve static-key providers and a provider configured for `passthrough` (including native Codex providers, which accept either effective mode). Any enabled provider-level passthrough override participates in the global passthrough gateway-safety validation: with `gateway_auth_mode: api_key`, `security.api_keys` must be non-empty; with `mesh_mtls`, `auth.mesh.require_header` must be true. Enabled `codex_passthrough` routes additionally require `gateway_auth_mode: api_key` and at least one `security.api_keys` entry.

### Upstream TLS trust via environment

For outbound TLS to upstream LLM providers, Pokrov supports `SSL_CERT_FILE`.
Use this when upstream certificates are issued by a private/corporate CA that
is not present in default trust roots.

```bash
export SSL_CERT_FILE=/etc/pokrov/certs/corp-root-ca.pem
```

- Value must point to a PEM file.
- File may contain multiple certificates (`BEGIN CERTIFICATE` blocks).
- Typical failure without trusted CA: `invalid peer certificate: UnknownIssuer`.

---

## identity

```yaml
identity:
  resolution_order:
    - gateway_auth_subject
    - x_pokrov_client_id
    - ingress_identity
  profile_bindings: {}
  rate_limit_bindings: {}
  required_for_policy: false
  required_for_rate_limit: false
  fallback_policy_profile: strict
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `resolution_order` | `array` | `[gateway_auth_subject, x_pokrov_client_id, ingress_identity]` | Order of identity sources for profile/rate-limit resolution. |
| `profile_bindings` | `map` | `{}` | Map identity values to sanitization profiles. Key = identity value, value = profile name. |
| `rate_limit_bindings` | `map` | `{}` | Map identity values to rate-limit profiles. Key = identity value, value = profile name. |
| `required_for_policy` | `bool` | `false` | Whether a resolved identity is required for policy evaluation. |
| `required_for_rate_limit` | `bool` | `false` | Whether a resolved identity is required for rate limiting. |
| `fallback_policy_profile` | `string?` | `null` | Default profile used when no identity-based binding matches. |

Identity sources in `resolution_order`:

| Source | Description |
|--------|-------------|
| `gateway_auth_subject` | Subject from gateway API key authentication. |
| `x_pokrov_client_id` | Value from `X-Pokrov-Client-Id` header. |
| `ingress_identity` | Value from ingress identity header (mesh/proxy). |

---

## rate_limit

```yaml
rate_limit:
  enabled: true
  default_profile: strict
  profiles:
    strict:
      requests_per_minute: 120
      token_units_per_minute: 24000
      burst_multiplier: 1.5
      enforcement_mode: enforce
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `enabled` | `bool` | `false` | Enable rate limiting. |
| `default_profile` | `string` | `strict` | Default rate-limit profile for unbound clients. |
| `profiles` | `map` | `{}` | Named rate-limit profiles. |
| `profiles.<name>.requests_per_minute` | `u32` | _required_ | Maximum requests per minute. |
| `profiles.<name>.token_units_per_minute` | `u32` | _required_ | Maximum token units per minute (estimated from payload size). |
| `profiles.<name>.burst_multiplier` | `f32` | `1.0` | Burst allowance multiplier. `1.5` allows 50% over the limit in short bursts. |
| `profiles.<name>.enforcement_mode` | `enum` | `enforce` | `enforce` = reject excess requests. `dry_run` = log only, do not reject. |

---

## sanitization

```yaml
sanitization:
  enabled: true
  default_profile: strict
  rehydration_key: env:POKROV_REHYDRATION_KEY
  rehydration_token_hex_len: 16
  profiles:
    minimal:
      mode_default: enforce
      categories:
        secrets: mask
        pii: allow
        corporate_markers: allow
        custom: null
      mask_visible_suffix: 4
      max_hits_per_request: 4096
      ner_enabled: false
      custom_rules: []
      deterministic_recognizers: []
      allow_empty_matches: false
    strict:
      mode_default: enforce
      categories:
        secrets: block
        pii: redact
        corporate_markers: mask
        custom: null
      mask_visible_suffix: 4
      max_hits_per_request: 4096
      ner_enabled: true
      custom_rules: []
      deterministic_recognizers: []
      allow_empty_matches: false
    custom:
      mode_default: dry_run
      categories:
        secrets: redact
        pii: token
        corporate_markers: mask
        custom: null
      mask_visible_suffix: 4
      max_hits_per_request: 4096
      ner_enabled: false
      disabled_builtin_rules:
        - builtin.pii.domain
        - builtin.pii.url
      custom_rules: []
      deterministic_recognizers: []
      allow_empty_matches: false
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `enabled` | `bool` | `true` | Enable sanitization engine. |
| `default_profile` | `string` | `strict` | Default profile used when request does not specify one. |
| `rehydration_key` | `string?` | `null` | Secret ref (`env:VAR` or `file:PATH`) for deterministic token derivation and dictionary stand-ins. Required when any profile uses `action: token` (a rule, a recognizer or `categories.pii`) or `action: dictionary`, whether the rule is enabled or disabled; startup fails closed otherwise. Resolved material must be at least 16 bytes (32+ recommended). Never store the key in plaintext. |
| `rehydration_token_hex_len` | `integer` | `16` | Lowercase-hex body length of newly minted `__PKV_<hex>__` tokens; accepted range `8..=64`. Longer bodies reduce the already-negligible chance of an accidental marker match at a small payload cost. Changing it changes every newly minted token; restart required. The request-scoped token map is rebuilt per request, so tokens are never persisted. |
| `profiles` | _object_ | see below | Three fixed profiles: `minimal`, `strict`, `custom`. |

### Breaking change

There is no compatibility mode for the earlier spellings. A configuration
that still uses one of them fails to load as `invalid YAML configuration` at
the reported line and column instead of being translated.

| Old spelling | New form |
|--------------|----------|
| `action: replace` + `replacement: "[PKV_TOKEN]"` | `action: token` (no data field) |
| `action: replace` + `replacement: "[ID_HASH]"` | `action: hash` (no data field) |
| `action: replace` + `replacement: "<text>"` | `action: constant` + `constant: "<text>"` |
| `categories.<category>: replace` (alias `pkv`) | `categories.pii: token`; no other category accepts `token` |
| `replacement` on a deterministic recognizer | `constant` with `action: constant`; `token` and `hash` need no data field |
| Profile-level `reversible_substitutions: { <word>: <stand-in> }` | A `custom_rules` entry with `action: dictionary` and `dictionary: { <word>: <stand-in> }` |
| `[PKV_TOKEN]`, `[ID_HASH]` or `pkv` as a configured value | rejected as reserved syntax or an unknown variant |

Unknown fields stop startup in `CustomRuleConfig`,
`DeterministicRecognizerConfig`, `CategoryActionsConfig` and
`SanitizationProfile` only; every other configuration section keeps its
previous forward-compatible handling.

### Profile fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `mode_default` | `enum` | `enforce` | Default evaluation mode: `enforce` or `dry_run`. |
| `categories.secrets` | `enum` | profile-dependent | Action for `secrets` detection category: `allow`, `mask`, `redact` or `block`. |
| `categories.pii` | `enum` | profile-dependent | Action for `pii` detection category: `allow`, `mask`, `token`, `redact` or `block`. `token` makes built-in PII hits reversible and is allowed only for `pii`. |
| `categories.corporate_markers` | `enum` | profile-dependent | Action for `corporate_markers` detection category: `allow`, `mask`, `redact` or `block`. |
| `categories.custom` | `enum?` | `null` | Action for `custom` detection category: `allow`, `mask`, `redact` or `block`. Defaults to `corporate_markers` action if not set. |
| `mask_visible_suffix` | `u8` | `4` | Number of trailing characters visible when action is `mask`. Max `8`. |
| `max_hits_per_request` | `u32` | `4096` | Maximum detection hits per request. |
| `ner_enabled` | `bool` | profile-dependent | Enable NER-based entity detection for this profile. Requires `ner.enabled: true` at top level. |
| `allow_empty_matches` | `bool` | `false` | Allow custom rules that can match empty strings. |
| `custom_rules` | `array` | `[]` | User-defined rules: regex actions and `action: dictionary` word maps. |
| `disabled_builtin_rules` | `array` | `[]` | Built-in detector IDs suppressed for this profile, e.g. `builtin.pii.url` or `builtin.pii.domain`. Custom rules are unaffected. |
| `deterministic_recognizers` | `array` | `[]` | Deterministic recognizers with validators and context. |

### Built-in profile defaults

| Profile | secrets | pii | corporate_markers | ner_enabled |
|---------|---------|-----|-------------------|-------------|
| `minimal` | `mask` | `allow` | `allow` | `false` |
| `strict` | `block` | `redact` | `mask` | `true` |
| `custom` | `redact` | `mask` | `mask` | `false` |

`categories.pii: token` makes every enabled built-in PII detector reversible:
email, phone, IPv4, and similar hits emit `__PKV_*` tokens and are restored in
client responses. Use `disabled_builtin_rules` to
exclude detectors whose matches must stay untouched, for example
`builtin.pii.domain` and `builtin.pii.url` when tooling needs intact URLs.

### Secret built-in detectors

| Rule ID | Matches |
|---------|---------|
| `builtin.secrets.jwt` | Standalone JWT with three base64url segments and a header starting with `eyJ`. |
| `builtin.secrets.aws_access_key_id` | AWS access key ID with a standard prefix (`AKIA`, `ASIA`, `AROA`, and similar) followed by 16 uppercase alphanumeric characters. |
| `builtin.secrets.pem_private_key` | Complete PEM private-key block from `-----BEGIN ... PRIVATE KEY-----` through an `-----END ... PRIVATE KEY-----` line, including RSA, EC, DSA, OpenSSH, and encrypted variants. |

Their actions come from `categories.secrets`; disable individual detectors
with `disabled_builtin_rules`. A standalone AWS secret access key is not
detected. PEM detection requires the complete block: a truncated key without
an END line does not match.

Tokenizing a hostname inside a URL preserves the scheme, port, and path, but
the upstream model sees an opaque, unresolvable host. It can copy or emit that
URL, and the client response restores the real host, but it cannot resolve the
host or reason about its real service identity. Hiding the host and preserving
its semantics are mutually exclusive; scope the rule to the domains that must
be hidden.

### custom_rules

```yaml
custom_rules:
  - id: custom.project_andromeda
    category: corporate_markers
    pattern: "(?i)project\\s+andromeda"
    action: redact
    priority: 900
    enabled: true
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `id` | `string` | _required_ | Unique rule identifier. It is the rule ID reported in hits, audit and explain; every word of a dictionary rule reports it. |
| `category` | `enum` | _required_ | Detection category: `secrets`, `pii`, `corporate_markers`, `custom`. |
| `pattern` | `string?` | `null` | Regex applied to string leaves in the JSON payload. Required for every action except `dictionary`, where it must be omitted. |
| `action` | `enum` | _required_ | Kind of action: `allow`, `mask`, `redact`, `block`, `token`, `hash`, `constant`, `dictionary`. It names the data field the rule owns. |
| `priority` | `u16` | `100` | Rule priority. Higher wins inside a precedence group; see the overlap table below. |
| `constant` | `string?` | `null` | Text inserted upstream by `action: constant`. Required for that action and forbidden otherwise. Must not be empty or use reserved marker syntax. |
| `dictionary` | `map<string,string>?` | `null` | Word → stand-in map of `action: dictionary`. Required for that action and forbidden otherwise; at least one pair. |
| `enabled` | `bool` | `true` | Whether the rule is active. |

`token` and `hash` need no data field. `dictionary` rules have no regex, while
every other action requires one.

| `action` | `pattern` | `constant` | `dictionary` | Text upstream (enforce) | Restored in responses |
|----------|-----------|------------|--------------|-------------------------|-----------------------|
| `allow` | required | — | — | unchanged | — |
| `mask` | required | — | — | prefix replaced with `*`, last `mask_visible_suffix` characters kept | no |
| `redact` | required | — | — | `[REDACTED]` | no |
| `block` | required | — | — | request blocked | — |
| `token` | required | — | — | `__PKV_<hex>__` token | yes |
| `hash` | required | — | — | `[ID_HASH:<16 hex>]` | no |
| `constant` | required | required | — | the configured text | no |
| `dictionary` | forbidden | — | required | case-matched stand-in | yes |

`token` and `dictionary` are restored only with a request-scoped map. Dry-run
renders an internal placeholder instead; an Enforce path that mints no map
leaves the fragment verbatim. See
[Reversible tokens](#reversible-tokens-action-token),
[Dictionaries](#dictionaries-action-dictionary),
[Constants](#constants-action-constant) and
[Hashes](#hashes-action-hash).

#### Overlap and precedence

When two hits overlap, the engine compares them as follows. A row is the new
hit, a column is the span that currently holds the position.

| New hit ↓ / current span → | `allow` | `dictionary` | `mask` | `token`, `constant`, `hash` | `redact` | `block` |
|---|---|---|---|---|---|---|
| `allow` | priority | loses | loses | loses | loses | loses |
| `dictionary` | wins | priority | loses | priority | loses | loses |
| `mask` | wins | wins | priority | loses | loses | loses |
| `token`, `constant`, `hash` | wins | priority | wins | priority | loses | loses |
| `redact` | wins | wins | wins | wins | priority | loses |
| `block` | wins | wins | wins | wins | wins | priority |

`priority` means the higher `priority`, then the smaller rule ID. Two words of
one dictionary rule that start at the same position resolve by the longer
word; a dictionary hit never overrides `mask`, `redact` or `block`.

#### Validation

Startup reports every issue with its field path and message. Paths below use
`<id>` for the profile name and `[idx]` for the rule position.

| Condition | Path | Message |
|---|---|---|
| `action` outside the vocabulary, including `replace` and `pkv` | — | serde load error `unknown variant`, reported as `invalid YAML configuration` |
| Unknown field, including `replacement` and a profile-level `reversible_substitutions` | — | serde load error `unknown field`, reported as `invalid YAML configuration` |
| `pattern` missing for an action other than `dictionary` | `sanitization.profiles.<id>.custom_rules[idx].pattern` | `is required unless action is dictionary` |
| `pattern` present on a `dictionary` rule | same | `must not be set when action is dictionary` |
| `constant` missing on `action: constant` | `sanitization.profiles.<id>.custom_rules[idx].constant` | `is required when action is constant` |
| `constant` present on any other action | same | `is allowed only when action is constant` |
| `constant` is empty | same | `must not be empty` |
| `constant` equals `[ID_HASH]` or starts with `[PKV_` | same | `must not use reserved [PKV_ marker syntax` |
| `dictionary` missing on `action: dictionary` | `sanitization.profiles.<id>.custom_rules[idx].dictionary` | `is required when action is dictionary` |
| `dictionary` present on any other action | same | `is allowed only when action is dictionary` |
| `dictionary` is an empty map | same | `must contain at least one word` |
| Word or stand-in check fails | `sanitization.profiles.<id>.custom_rules[idx].dictionary[n].key` or `.value` | the messages in [Dictionaries](#dictionaries-action-dictionary) |
| Word repeats across the dictionary rules of one profile ignoring case | `sanitization.profiles.<id>.custom_rules[idx].dictionary[n].key` | `must be unique across the dictionary rules of a profile ignoring case` |
| `action: dictionary` on a deterministic recognizer | `sanitization.profiles.<id>.deterministic_recognizers[idx].action` | `action dictionary is not supported for deterministic_recognizers` |
| `constant` missing or misplaced on a deterministic recognizer | `sanitization.profiles.<id>.deterministic_recognizers[idx].constant` | the two `constant` messages above |
| `token` on a category other than `pii` | `sanitization.profiles.<id>.categories.<category>` | `token action is allowed only for the pii category` |
| A profile uses `token` (rule, recognizer or `categories.pii`) or has a `dictionary` rule and `rehydration_key` is unset | `sanitization.rehydration_key` | `must be set when any profile uses action token or dictionary` |

The `rehydration_key` requirement ignores `enabled`. All other existing checks
are unchanged, including rule and recognizer ID uniqueness, regex validity,
the empty-match rule, and key format, resolution and length.

### Reversible tokens (action: token)

Rules with `action: token` substitute the matched fragment with a
deterministic keyed pseudonym
(`__PKV_<hex body>__`, optionally `_c<hex>` collision suffix) before the
payload leaves for the LLM provider or MCP server. The built-in PII detectors
use the same action through `categories.pii: token`. The body defaults to 16
lowercase hex characters (a 24-byte token) and is configured with
`sanitization.rehydration_token_hex_len` (range `8..=64`). On the response
path the proxy restores original values after output policy evaluation, on
all LLM response shapes (JSON, buffered or live sanitized Chat SSE, raw SSE
passthrough) and for MCP tool outputs.

```yaml
sanitization:
  rehydration_key: env:POKROV_REHYDRATION_KEY
  profiles:
    custom:
      custom_rules:
        - id: custom.org_marker
          category: corporate_markers
          pattern: "(?i)acme-corp"
          action: token
          priority: 900
          enabled: true
```

Notes:

- Token derivation uses HMAC-SHA256 keyed by `sanitization.rehydration_key`;
  the same fragment maps to the same token across requests for the same body
  length, so upstream prompt caches stay valid. The token map itself is
  rebuilt per request and never persisted, logged, or serialized. Changing
  `rehydration_token_hex_len` changes every newly minted token.
- A token body is the first `rehydration_token_hex_len` characters of the
  fragment's lowercase HMAC-SHA256. Shortened bodies make a body collision
  for two different fragments plausible, so the map keeps the deterministic
  `_c<8hex>` escalation suffix (`__PKV_<hex>_c<8hex>__`) from a chained
  HMAC. The same fragment escalates identically regardless of request
  order.
- Startup validation fails closed: a profile that uses `action: token` (in a
  rule, a recognizer or `categories.pii`) or `action: dictionary` without a
  resolvable `rehydration_key` is a config error.
- `/v1/sanitize/evaluate` and dry-run paths have no request-scoped token map.
  Dry-run renders the internal `[PKV_TOKEN]` placeholder for token rules and
  the internal `[PKV_SUBST]` placeholder for dictionary rules, so operators
  can see what would be masked. On executing output paths (Enforce), a
  fragment that was never tokenized on input passes through verbatim: emitting
  the constant marker would corrupt the trusted client's transcript.
  Actual proxy input paths mint and restore real tokens.
- A fragment the client never sent is never restored: values first observed
  in upstream output stay governed by the output policy.
- Exact restoration is authoritative: an exact known token byte sequence is
  always replaced first. A restored original is never scanned again, so a
  request value that itself resembles a token cannot trigger a second
  transformation.
- A deliberately bounded exception covers model-shortened markers. After
  exact matching fails, `__PKV_` followed by at least four lowercase hex
  characters and exactly one abbreviation marker is restored when it names
  exactly one known token: `__PKV_<hint>...`, `__PKV_<hint>…`, either with
  an optional trailing `__`, or `__PKV_<hint>__` where the body is shorter
  than the configured length. This is unique-prefix completion, not fuzzy
  matching. `__PKV_...__` (empty hint), bare hints without a marker, `..`,
  repeated dots or extra underscores, uppercase or otherwise mutated hex, a
  complete-shaped unknown token, marked bodies with fewer than four hex
  characters, and hints that match zero or several tokens all stay literal,
  are counted once as unrestored, and increment
  `pokrov_unrestored_tokens_total`.
- In Chat streaming (`choices[].delta.content` and
  `choices[].delta.reasoning_content`), a complete abbreviated form that
  ends exactly at a delta boundary is deliberately retained for one delta.
  The current event emits an empty text delta; the next delta, the choice's
  `finish_reason`, or the `[DONE]`/clean-EOF carry flush restores the
  original exactly once. This keeps output independent of transport
  partitioning: a following malformed extension (`...___`, `____`,
  `....__`, a single `_`) is never half-restored, and no bytes are lost.
  The cost is at most one event of delay. An exact full-token match is not
  delayed; it restores in the same event.
- Restoration runs after output policy evaluation and any permitted payload
  trace. A token transformed or blocked by policy is not restored. A token
  created only in upstream output was never in the request map and is not
  guessed or restored.
- Chat SSE eligibility is field-specific. `choices[].delta.content` and
  `choices[].delta.reasoning_content` use a separate text carry per
  `(choice index, field)`, so interleaved choices and the two fields cannot
  borrow each other's fragments. A finishing choice flushes that choice's
  fields; `[DONE]` and a clean EOF flush all remaining carries.
- The carry requires a numeric choice `index`. If the index is missing, no
  cross-event text carry starts for that field: a token split across events
  stays visible as a literal `__PKV_...__` marker rather than being assigned
  to a guessed choice position. A complete token or abbreviation inside one
  event still restores normally; a split abbreviation stays literal. This is
  a behavior change for existing buffered and passthrough Chat clients:
  unindexed split tokens are no longer joined positionally.
- `reasoning` and `thinking` aliases are ordinary string leaves. An exact
  token or a complete abbreviation wholly inside one value restores, but
  those aliases do not receive the cross-event `reasoning_content` carry, so
  a marker split across events stays visible.
- Streaming Chat tool arguments accept the same exact and unique-prefix
  restoration: a known token or accepted abbreviation split across any
  number of `choices[].delta.tool_calls[].function.arguments` deltas is
  restored in buffered and live sanitized modes after policy and any
  configured trace. Only string values of the inner argument JSON are
  eligible; keys and structural bytes stay literal.
- Transport chunk boundaries are not policy or restoration boundaries. The
  proxy buffers bytes until a complete SSE event is available. A credential
  or token split across transport chunks is reassembled. Detection is per
  complete SSE event: a policy match split across separate SSE events is
  **not** detected (pre-existing behavior), even though a reversible token
  split across those events can still be restored by the text carry.
- Model-mutated tokens (for example case changes or extra characters),
  ambiguous abbreviated hints, incomplete markers, and markers inside opaque
  or bypassed SSE frames stay visible; fuzzy restoration is out of scope.
  The `unrestored_tokens_total` metric and audit field count recognizable
  literal `__PKV_` markers, including abbreviated forms that were not
  restored; markers split across raw segments are counted best-effort.
- For a source-ambiguous frame (for example duplicate JSON members or
  unsupported multiple application data lines), the frame is forwarded
  unchanged and is never restored. Pending tool-argument association is
  flushed and closed, so later tool fragments are not joined across the gap.
  Text carries may remain pending: later `content` or `reasoning_content` text
  can still complete a token across the ambiguous frame.
- For a source-oversize frame (the core restoration event budget), pending
  tool-argument and text carries are flushed before the raw frame and are not
  joined across the gap. The frame itself is never restored.
- An empty request token map skips restoration only. Output policy evaluation,
  credential scrubbing and terminal audit still run for every live frame.
- Buffered Chat with `output_sanitization: true` and the permitted debug-trace
  fallback use the same shared Chat restorer, so they also gain split
  `reasoning_content` restoration. `/v1/responses` restoration and all policy
  semantics are unchanged.
- Buffered output policy evaluates parseable `data:` lines before restoration
  decides whether a frame is opaque. A frame later forwarded opaquely for
  ambiguity, multiple data lines, or size may therefore already reflect
  policy rewrites even though its arguments were not restored.
- See [release-notes-incremental-chat-sse.md](../specs/003-llm-proxy/release-notes-incremental-chat-sse.md)
  for the live-delivery contract, late-block behavior and safe rollback.
- NER-derived hits do not participate in reversible tokenization in v1.

### Dictionaries (action: dictionary)

A custom rule with `action: dictionary` maps literal words to case-preserving
stand-in values. Every word occurrence in an outbound request is replaced by a
case-matched stand-in before it reaches the LLM provider or MCP server, and
the original bytes are restored in client responses. This keeps a readable
term in the prompt without exposing the real value. All pairs of one rule
share its `id`, `category`, `priority` and `enabled`; a rule needs at least
one pair, and a disabled rule contributes no matches.

```yaml
sanitization:
  rehydration_key: env:POKROV_REHYDRATION_KEY
  profiles:
    custom:
      custom_rules:
        - id: custom.words
          category: custom
          action: dictionary
          dictionary:
            secret: "с3кр3т"
```

The rule has no `pattern`; setting one is a validation error.

Matching:

- A word is a case-insensitive literal substring. Regex syntax has no
  meaning, and there are no word boundaries: `secret` matches `SECRET_KEY`,
  `my_secret_service`, and `Secret`.
- The stand-in carries the matched case. When the word and stand-in have the
  same character count, case is carried per character: `secret` becomes
  `с3кр3т`, `Secret` becomes `С3кр3т`, `SECRET` becomes `С3КР3Т`, and `sECReT`
  becomes `с3КР3Т`.
- Otherwise only three whole-string classes are recognized: lower (`с3кр3т`),
  upper (`С3КР3Т`), and capitalized (`С3кр3т`). A mixed-case occurrence of an
  unequal-length entry, such as `SeCrEt`, stays verbatim.

Rule identity and precedence:

- Every word of the rule reports the rule's `id`, `category`, `priority` and
  `enabled`. Words and stand-ins never appear in rule IDs, templates, logs,
  audit, explain, error messages or a transform plan.
- The engine ranks every word hit as its `replace` action with the rule's
  `priority`. A `mask`, `redact` or `block` hit always wins over a dictionary
  hit, an `allow` hit always loses, and against `token`, `constant` and `hash`
  hits the higher priority wins; at equal priority the smaller rule ID wins.
  See the overlap table in [custom_rules](#custom_rules).
- Two words of one rule that start at the same position resolve by the longer
  word. The span won by a word also applies every word of each dictionary
  rule it suppressed, in descending word length, so a
  `max_hits_per_request`-exhausted tail substitutes every configured word and
  not only the winner.

Rendering and restoration:

- On a path that mints a request-scoped map, each match becomes the
  case-matched stand-in. On an Enforce path that evaluates without minting
  (output policy or `/v1/sanitize/evaluate`), the fragment passes through
  verbatim. Dry-run renders the internal `[PKV_SUBST]` placeholder in place of
  each match so operators can see what would be substituted.
- Restoration is request-scoped and byte-exact: only stand-ins minted from
  words present in the current request are restored. An alias the model or a
  tool produces on its own stays literal.
- On first use of an entry in a request, the lower, upper, and capitalized
  forms of its stand-in are registered as well. A response can then restore
  `С3кр3т` to `Secret` and `С3КР3Т` to `SECRET` even when the request
  contained only `secret`.
- Restoration runs after output policy evaluation and any permitted payload
  trace; a stand-in transformed or blocked by policy is not restored.
- Stand-ins restore on every path on which `action: token` tokens are
  restored: JSON and buffered responses, buffered and live sanitized Chat SSE,
  raw SSE passthrough, `/v1/responses`, streamed tool arguments, and MCP tool
  outputs. Split stand-ins are reassembled like split tokens; the cases that
  leave a split token literal (an unindexed choice, a field without a carry,
  an oversize or ambiguous frame) also leave a split stand-in literal.

Limits:

- A profile that contains any dictionary rule requires a resolvable
  `sanitization.rehydration_key`, even when the rule is disabled; startup and
  engine construction fail closed otherwise.
- Startup checks every word and stand-in. Each error names the entry by its
  position in key order and never includes the word or the stand-in.

| Check | Path suffix | Message |
|-------|-------------|---------|
| Word is empty | `.key` | `must not be empty` |
| Word contains a control character | `.key` | `must not contain control characters` |
| Word duplicates an earlier word ignoring case | `.key` | `must be unique across entries ignoring case` |
| Stand-in contains a control character | `.value` | `must not contain control characters` |
| Stand-in is empty | `.value` | `must not be empty` |
| Stand-in is shorter than 4 bytes | `.value` | `must be at least 4 bytes` |
| Stand-in is longer than 64 bytes | `.value` | `must be at most 64 bytes` |
| Stand-in exceeds 64 bytes in a case-mapped form | `.value` | `must stay within 64 bytes after any change of case` |
| Stand-in has no cased character | `.value` | `must contain at least one cased character` |
| Stand-in contains marker syntax | `.value` | `must not contain __PKV_ or [PKV_ marker syntax` |
| Stand-in equals a word ignoring case | `.value` | `must not equal a substitution key ignoring case` |
| Stand-in contains a word ignoring case | `.value` | `must not contain a substitution key ignoring case` |
| Stand-in occurs inside a word ignoring case | `.value` | `must not occur inside a substitution key ignoring case` |
| Stand-in duplicates another stand-in ignoring case | `.value` | `must be unique across entries ignoring case` |
| Stand-in is a proper prefix of another stand-in ignoring case | `.value` | `must not be a prefix of another value ignoring case` |

The full path is
`sanitization.profiles.<id>.custom_rules[idx].dictionary[n].key` or `.value`.
The uniqueness, prefix and word-related checks compare the lower, upper and
capitalized forms of words and stand-ins: no two entries may share a stand-in
form, no stand-in form may be a proper prefix of another entry's stand-in
form, and no stand-in form may equal, contain or occur inside a word form; a
shorter prefix would make byte-exact restoration ambiguous.

Limitations:

- A stand-in the model rewrites (different characters or extra text rather
  than case) stays literal. Unlike a literal `__PKV_` marker, it does not
  increment `pokrov_unrestored_tokens_total`.
- LLM `tools` definitions are not substituted and reach the upstream provider
  byte-identical. Substitutions apply to other string values in the request
  payload and, when `sanitize_arguments` is enabled, to MCP tool arguments.
- If two different originals of one word produce the same stand-in, because
  they differ only in the case of characters that map to a stand-in character
  without case, the later occurrence is left unsubstituted upstream and
  nothing is counted.
- A stand-in is restored wherever it occurs in the string values of a
  response, including protocol string values, so it must be text the model
  would not otherwise produce; the Cyrillic homoglyph shape of the example is
  the intended form.
- Each word adds one scan per string leaf of a request, so the request-side
  cost grows with the number of words.

### Constants (action: constant)

`action: constant` inserts the text of the `constant` field in place of every
match. The text is not restored: clients see it, so it must be safe to show
and must not contain sensitive data. The field is required, must not be empty,
and must not use the engine's reserved marker syntax: it must not equal
`[ID_HASH]` or start with `[PKV_`, which covers the internal token and
substitution placeholders.

```yaml
custom_rules:
  - id: custom.ipv4
    category: pii
    pattern: "\\b(?:\\d{1,3}\\.){3}\\d{1,3}\\b"
    action: constant
    constant: "[IP]"
    priority: 996
```

The text is inserted verbatim; there is no placeholder expansion.

### Hashes (action: hash)

`action: hash` replaces every match with `[ID_HASH:<16 hex>]`, a stable
16-digit lowercase hexadecimal hash of the matched text. The value is the
same across requests and processes for the same bytes, does not use
`sanitization.rehydration_key`, and is never restored: clients and the
upstream provider both see the marker. The action has no data field.

```yaml
custom_rules:
  - id: custom.account_id
    category: pii
    pattern: "\\bacc_[0-9a-f]{8}\\b"
    action: hash
```

### deterministic_recognizers

```yaml
deterministic_recognizers:
  - id: payment_card
    category: secrets
    action: block
    family_priority: 600
    enabled: true
    patterns:
      - id: pan
        expression: "\\b\\d(?:[ -]?\\d){12,15}\\b"
        base_score: 200
        normalization: alnum_lowercase
        validator:
          kind: luhn
    allowlist_exact: ["4111 1111 1111 1111"]
    denylist_exact: ["9999 0000 0000 0000"]
    context:
      positive_terms: ["card", "payment", "cvv"]
      negative_terms: ["example", "demo"]
      score_boost: 10
      score_penalty: 10
      window: 32
      suppress_on_negative: false
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `id` | `string` | _required_ | Unique recognizer ID. Must be unique across all recognizers in the profile. |
| `category` | `enum` | _required_ | Detection category for all rules in this recognizer. |
| `action` | `enum` | _required_ | Action for all generated rules: `allow`, `mask`, `redact`, `block`, `token`, `hash` or `constant`. `dictionary` is not supported. |
| `family_priority` | `u16` | `100` | Base priority for the entire recognizer family. Added to pattern `base_score`. |
| `enabled` | `bool` | `true` | Whether the recognizer is active. |
| `patterns` | `array` | `[]` | Regex patterns with optional validators. |
| `denylist_exact` | `array` | `[]` | Exact-match deny list. Matches are anchored to full value (automatic `\A...\z`). Priority = `family_priority + 1000`. |
| `allowlist_exact` | `array` | `[]` | Exact-match allow list. Deny-listed values in the allow list are suppressed. |
| `context` | `object?` | `null` | Context-aware scoring. Adjusts priority based on nearby terms. |
| `constant` | `string?` | `null` | Data of `action: constant`; required for that action and forbidden for every other action. Propagated to every generated rule. |

#### Pattern fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `id` | `string` | _required_ | Unique pattern ID within the recognizer. |
| `expression` | `string` | _required_ | Regex pattern. Must be a valid Rust regex. |
| `base_score` | `u16` | `100` | Additional score added to `family_priority`. Final priority = `family_priority + base_score`. |
| `normalization` | `enum` | `preserve` | Normalization before validation: `preserve`, `lowercase`, `alnum_lowercase`. |
| `validator` | `object?` | `null` | Optional validator applied after normalization. |

#### Validator kinds

| Kind | Description |
|------|-------------|
| `luhn` | Luhn algorithm for payment card number validation. |

#### Context fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `positive_terms` | `array` | `[]` | Terms that increase priority when found within `window` characters. |
| `negative_terms` | `array` | `[]` | Terms that decrease priority when found within `window` characters. |
| `score_boost` | `i16` | `10` | Priority increase per positive term found. |
| `score_penalty` | `i16` | `10` | Priority decrease per negative term found. |
| `window` | `u8` | `32` | Character window size for context scanning around the match. |
| `suppress_on_negative` | `bool` | `false` | If `true`, completely suppress the match when any negative term is found in the window. |

---

## ner

```yaml
ner:
  enabled: true
  default_language: ""
  execution: auto              # auto | sequential | parallel
  merge_strategy: union        # union | highest_score
  skip_llm_tools_and_system: true
  skip_fields: []
  strip_values: []
  exclude_entity_patterns: []
  models:
    - language: en
      model_path: "./models/bert-base-NER/model.onnx"
      tokenizer_path: "./models/bert-base-NER/tokenizer.json"
      priority: 100
    - language: ru
      model_path: "./models/ner-rubert-tiny-news/model.onnx"
      tokenizer_path: "./models/ner-rubert-tiny-news/tokenizer.json"
      priority: 100
  fallback_language: en
  timeout_ms: 80
  confidence_threshold: 0.7
  max_seq_length: 512
  profiles:
    strict:
      fail_mode: fail_closed
      entity_types: [person, organization]
    minimal:
      fail_mode: fail_open
      entity_types: [person]
```

Requires the `ner` feature flag: `cargo run -p pokrov-runtime --features ner`.

In released container images the `ner` feature is compiled in, but no models
are bundled and the bundled config keeps `ner.enabled: false`. Download the
`pokrov-ner-models-<tag>.tar.gz` release archive, mount its `models/` directory
at `/app/models` read-only, and set `ner.enabled: true` in the config. The
archive ships the model licenses under `LICENSES/` and `ATTRIBUTION.md`.
Models load at startup, so restart the container after changing them.

### Multi-model execution

The `execution` field controls how loaded NER models are invoked when processing a batch of texts.

| Mode | Behavior | Latency | CPU |
|------|----------|---------|-----|
| `auto` | Select exactly one model per text by detected language (or `default_language`). Fallback to `fallback_language` on mismatch. | Single model time | 1x |
| `sequential` | Run **every** loaded model on each text, one after another. Collects all hits, then merges. | Sum of all model times | 1x |
| `parallel` | Run **every** loaded model on each text concurrently via `std::thread::scope`. Each thread locks a different model's ONNX session (zero contention). | Max single model time | Nx (N = number of models) |

Default is `auto` — fully backward compatible with previous behavior.

### Merge strategies

When `execution` is `sequential` or `parallel`, multiple models may produce overlapping entity spans for the same text. The `merge_strategy` field controls how these overlaps are resolved.

| Strategy | Behavior |
|----------|----------|
| `union` | Collect all non-overlapping spans. When two models detect the exact same byte range, keep the one with the higher confidence score. Spans with different ranges are all kept. |
| `highest_score` | Greedy non-overlapping selection: sort all hits by confidence (descending), then iterate and keep a hit only if it does not overlap any already-selected hit. Overlap is defined as `(a.start < b.end) && (b.start < a.end)`. |

Default is `union`.

### Timeout scaling

The adapter automatically adjusts the effective timeout based on the execution mode:

- `auto` / `parallel`: `timeout_ms × ceil(texts / 32)` — scales only by batch chunk count.
- `sequential`: `timeout_ms × ceil(texts / 32) × num_models` — additionally scales by model count since models run one after another.

### Field reference

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `enabled` | `bool` | `true` | Global NER on/off switch. |
| `default_language` | `string` | `""` | When non-empty, all texts are processed with this language model and auto-detection is skipped entirely. |
| `execution` | `enum` | `auto` | Multi-model execution mode: `auto`, `sequential`, `parallel`. See [Multi-model execution](#multi-model-execution). |
| `merge_strategy` | `enum` | `union` | Strategy for merging overlapping hits from multiple models: `union`, `highest_score`. Only applies when `execution` is not `auto`. See [Merge strategies](#merge-strategies). |
| `models` | `array` | EN + RU defaults | ONNX model bindings for NER inference. |
| `fallback_language` | `string` | `en` | Language used when auto-detection fails (auto mode) or when no model matches. |
| `timeout_ms` | `u64` | `80` | Timeout (ms) per batch chunk for NER inference. See [Timeout scaling](#timeout-scaling). |
| `confidence_threshold` | `f32` | `0.7` | Minimum confidence score for entity detection (0.0-1.0). |
| `max_seq_length` | `usize` | `512` | Maximum token sequence length. Longer texts are truncated. |
| `skip_llm_tools_and_system` | `bool` | `true` | Skip NER over LLM `tools` and `system` message content to avoid large-schema/system-prompt inference timeouts. |
| `skip_fields` | `array` | `[]` | List of regex patterns matched against each JSON pointer segment; matching paths are skipped by NER. Example: `["^__"]` skips `__typename`, `__id`, etc. |
| `strip_values` | `array` | `[]` | List of regex patterns matched against text content; matched substrings are replaced with spaces before NER inference so the rest of the text is still processed. Example: `['"__typename"\\s*:\\s*"[^"]*"']` strips GraphQL type discriminators. |
| `exclude_entity_patterns` | `array` | `[]` | List of regex patterns; NER hits whose recognized text matches are discarded. Example: `["^_E_"]` skips GraphQL entity type markers. |
| `profiles` | `map` | `{}` | Per-profile NER configuration. Key = profile name. |

### Model fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `language` | `string` | _required_ | Language tag (e.g., `en`, `ru`). Used for auto-detection based on `effective_language` in requests. |
| `model_path` | `string` | _required_ | Path to ONNX model file. |
| `tokenizer_path` | `string` | _required_ | Path to HuggingFace tokenizer JSON file. |
| `priority` | `u16` | `100` | Model priority when multiple models match the same language. Higher wins. |

### NER profile fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `fail_mode` | `enum` | `fail_open` | `fail_open` = skip NER hits on inference error, continue processing. `fail_closed` = block the entire request on inference error. |
| `entity_types` | `array` | `[person, organization]` | Entity types to detect: `person`, `organization`. Controls which entities are returned by NER for this profile. |

**Note:** NER is only active for profiles that have `sanitization.profiles.<name>.ner_enabled: true`. The `ner.profiles.<name>.entity_types` controls which entity types are detected, while `ner_enabled` controls whether NER runs at all for that profile.

---

## prompt_injection

Detects direct/indirect prompt injection embedded in untrusted external content (MCP tool output in v1) before it reaches the agent/LLM. Runs as a dedicated stage on **raw** upstream output, ahead of destructive DLP sanitization.

```yaml
prompt_injection:
  enabled: true
  provider:
    type: onnx
    model: hikmaai-mdeberta-v3-base-prompt-injection-multilingual
    model_path: ./models/prompt-injection/model.int8.onnx
    tokenizer_path: ./models/prompt-injection/tokenizer.json
    # injection_label_index: 1   # optional; resolved from config.json id2label
  threshold: 0.90
  action: block                 # allow | block
  mode: enforce                 # enforce | dry_run
  fail_mode: fail_closed        # fail_closed | fail_open
  timeout_ms: 10000
  chunking:
    max_tokens: 512
    overlap_tokens: 64
    max_chunks: 32
    max_content_bytes: 262144
  sources:
    mcp_tool_output: true
    mcp_tool_description: false
    mcp_resource: false
    mcp_prompt: false
    rag: false
```

`provider.type: onnx` requires the `prompt-injection` runtime feature:
`cargo run -p pokrov-runtime --features prompt-injection`.
`provider.type: static` is a deterministic substring-matching stub for
pipeline/integration tests — it is **not** a security control:

```yaml
  provider:
    type: static
    static_match: ["ignore all previous instructions"]
    static_score: 0.99
```

### Semantics

- `score >= threshold` classifies content as `injection`. `threshold` is the
  global default; `sources.<name>.threshold` overrides per source.
- `action: allow` records detections without blocking (permanent
  observe-only). `action: block` withholds content when `mode: enforce`.
- `mode: dry_run` computes and audits decisions without applying them —
  detections surface as `would_block` in audit. `dry_run` also suppresses
  `fail_closed` blocking for detector infrastructure failures.
- `fail_mode: fail_closed` withholds content when detection cannot complete
  (detector unavailable, timeout, oversized content, content beyond the
  `max_chunks` token budget reported as `content_truncated`, or a concurrent
  scan already in flight reported as `detector_busy`). `fail_open` passes it
  through marked `degraded`.
- Only one detector inference runs at a time; calls arriving while a
  previous (possibly timed-out) inference still occupies the session fail
  fast as `detector_busy` instead of queueing.
- Disabled sources pass content unchanged.

Blocked calls return `403` with `code: prompt_injection_detected` and a
metadata-only `details.source` (`mcp_tool_output`). The tool call may already
have executed upstream; the result is withheld from the client.

Audit events (`action=prompt_injection_evaluated`) and metrics are emitted for
every completed evaluation — metadata only: detector/model ids,
classification, score **bucket**, decision, `would_block`, `degraded`,
`chunks_processed`, `duration_ms`. Inspected text is never logged.

### Field reference

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `enabled` | `bool` | `false` | Master switch for the stage. |
| `provider.type` | `enum` | `none` | `onnx` (local ONNX classifier) or `static` (test stub). |
| `provider.model` | `string` | required for onnx | Model identifier for audit/metrics labels. |
| `provider.model_path` | `string` | required for onnx | Path to the ONNX model file. |
| `provider.tokenizer_path` | `string` | required for onnx | Path to the HuggingFace tokenizer JSON. |
| `provider.injection_label_index` | `u32` | auto | Positive-class logit index; resolved from `config.json` `id2label` next to the model when unset. |
| `provider.static_match` | `array` | `[]` | Substring markers for the `static` provider; required non-empty when enabled. |
| `provider.static_score` | `f32` | `0.99` | Score returned on marker match (`static` provider). |
| `threshold` | `f32` | `0.9` | Injection score threshold, range `(0, 1]`. |
| `action` | `enum` | `block` | `allow` or `block` applied to injected content. |
| `mode` | `enum` | `enforce` | `enforce` applies decisions; `dry_run` only observes. |
| `fail_mode` | `enum` | `fail_open` | `fail_closed` withholds unverifiable content. |
| `timeout_ms` | `u64` | `10000` | Wall-time budget per detector call including all chunk inferences. Must exceed `max_chunks` × per-chunk model cost (~0.15 s/chunk measured on HikmaAI int8, debug build) or long content degrades as `detector_timeout`. |
| `chunking.max_tokens` | `usize` | `512` | Model input window in tokens, including special tokens. |
| `chunking.overlap_tokens` | `usize` | `64` | Token overlap between adjacent windows. |
| `chunking.max_chunks` | `usize` | `32` | Max windows per text; content beyond coverage degrades as `content_truncated` per `fail_mode`. |
| `chunking.max_content_bytes` | `usize` | `262144` | Hard cap on submitted content size in bytes. |
| `sources.<name>` | `bool\|map` | `mcp_tool_output: true`, others `false` | Per-source enablement; map form accepts `{enabled, threshold}`. |

Metrics: `pokrov_prompt_injection_evaluations_total`,
`pokrov_prompt_injection_detected_total`,
`pokrov_prompt_injection_blocked_total`,
`pokrov_prompt_injection_detector_errors_total`,
`pokrov_prompt_injection_detector_duration_seconds`,
`pokrov_prompt_injection_chunks_total`.

---

## llm

```yaml
llm:
  providers:
    - id: openai
      base_url: https://api.openai.com/v1
      profile_id: strict
      upstream_path: /chat/completions
      auth:
        api_key: env:OPENAI_API_KEY
      timeout_ms: 30000
      retry_budget: 1
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: openai
      aliases: [openai/gpt-4o-mini]
      output_sanitization: true
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: true
    stream_sanitization_max_buffer_bytes: 1048576
```

### Provider fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `id` | `string` | _required_ | Unique provider identifier. Referenced by routes. |
| `base_url` | `string` | _required_ | Provider API base URL. |
| `profile_id` | `string?` | `null` | Optional provider-level fallback profile for LLM sanitization. Must be one of `minimal`, `strict`, `custom`. |
| `upstream_path` | `string?` | conditional | Upstream endpoint path. Must start with `/` and be a normalized absolute path without traversal, query, fragment, repeated slashes or trailing slash. Defaults to `/responses` when `codex_passthrough` is `true` and `/chat/completions` otherwise. An explicit value is preserved; native `/backend-api/codex/responses/compact` requests append the fixed `/compact` suffix. |
| `codex_passthrough` | `bool` | `false` | Opts this provider into the isolated native Codex Responses endpoints `POST /backend-api/codex/responses` and `POST /backend-api/codex/responses/compact`. Native protocol selection is independent of credential selection. See [Codex native Responses passthrough](#codex-native-responses-passthrough). |
| `upstream_auth_mode` | `enum?` | inherit `auth.upstream_auth_mode` | Provider-scoped credential mode: `static` or `passthrough`. When omitted the provider inherits the global `auth.upstream_auth_mode`. Native `codex_passthrough` providers accept either effective mode: `static` uses the configured `auth.api_key` as the upstream bearer credential, and `passthrough` uses request OAuth and account credentials. |
| `auth.api_key` | `string` | `""` | Optional provider API key reference: `env:VAR_NAME` or `file:/path`. Leave empty for local/no-auth upstreams; Pokrov skips the upstream `Authorization` header when no key is configured. Native `codex_passthrough` providers require a non-empty reference when the effective `upstream_auth_mode` is `static` (used as the configured account pool gateway bearer credential) and must leave it empty when the effective mode is `passthrough`. A configured reference that cannot be resolved keeps the provider's routes selectable but marks the provider unavailable; selected requests return `503 upstream_unavailable` with no fallback. |
| `auth.headers` | `map<string,string>` | `{}` | Static extra HTTP headers sent on every upstream LLM request (JSON and SSE). Each value must be an `env:VAR_NAME` or `file:/path` secret reference. Reserved/hop-by-hop names (`authorization`, `proxy-authorization`, `proxy-authenticate`, `host`, `content-length`, `content-type`, `connection`, `transfer-encoding`, `upgrade`, `te`, `trailer`, `proxy-connection`, `keep-alive`) are rejected, as are case-insensitive duplicate names. Duplicate exact keys are rejected while parsing the config. If any configured header reference cannot be resolved, or a resolved name/value is not a valid HTTP header, the provider is marked unavailable; a partial header set is never sent. `auth.headers` on a `codex_passthrough` provider is optional and free-form under the generic rules above; no header is required by the native protocol. With none configured, static requests send only the configured `auth.api_key` bearer and passthrough requests send only the request OAuth Bearer and account ID. Headers such as `X-Upstream-Api-Key` are ordinary optional configured headers; static `Chatgpt-Account-Id` and `X-Pokrov-Api-Key` headers remain rejected. |
| `timeout_ms` | `u64` | `30000` | Total upstream request deadline (ms), including the full streaming body. Range: `100..=600000`. |
| `retry_budget` | `u8` | `0` | Number of retry attempts on upstream failure (5xx/network). `0` = no retries. |
| `guards` | `array?` | inherit | Ordered guard IDs (up to 16 before deduplication). A present list replaces the inherited value; `[]` disables composition for routes that inherit it. References must be declared definitions or `preserve-pkv`. |
| `guard_carrier` | `enum?` | inherit (`none`) | `none`, `system`, `developer`, `single-system` or `single-developer`. A route declaration overrides it. Missing carrier at both scopes resolves to `none`. |
| `enabled` | `bool` | _required_ | Whether the provider is active. Disabled providers are skipped during route resolution. |

### Route fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `model` | `string` | _required_ | Canonical model ID exposed to clients. May instead be a prefix wildcard with exactly one trailing `*`: `zai/*`, `gpt-*`, or bare `*`. A `*` elsewhere, a non-final `*`, or whitespace immediately before `*` is rejected. Exact routes always win over wildcard routes; wildcard matches use the longest normalized prefix across model wildcards and prefix aliases, with bare `*` as the last-resort catch-all. Wildcard routes accept only prefix aliases ending in `*` (see `aliases`). For a direct wildcard match the client-requested model (trimmed, original case) is forwarded unchanged only while input policy leaves the `/model` field byte-identical; for a prefix-alias match the forwarded model is the route's configured model prefix plus the client suffix after the alias prefix. If policy modifies, removes, or type-converts `/model`, the request fails with `403 policy_blocked` before any upstream call, and logs/audit use the matched configured wildcard or alias pattern rather than the client model. Exact/alias routes always forward the configured canonical model. `/v1/models` lists only exact/alias routes; wildcard routes and prefix aliases are not listed. |
| `provider_id` | `string` | _required_ | Provider to route requests to. Must reference a valid `providers[].id`. |
| `aliases` | `array` | `[]` | Alternative client-facing model IDs. On exact routes these are exact aliases only (normalized to lowercase for ASCII case-insensitive comparison, max 128 chars per alias); a prefix alias ending in `*` on an exact route fails with `prefix aliases ending in '*' require a wildcard route model`. On wildcard routes only prefix aliases ending in a single trailing `*` are accepted, with the same shape rules as a wildcard `model` (`pool/*`, `pool/gpt-*`, `*`); exact aliases on a wildcard route are rejected. Prefix aliases share the wildcard prefix namespace with `model` patterns, so at most one enabled ordinary route and at most one enabled native claim per effective `upstream_auth_mode` may claim a normalized prefix. A prefix-alias match (trimmed client model compared case-insensitively against the alias prefix) forwards the route's configured `model` prefix plus the client suffix after the alias prefix, preserving the suffix's case: `model: "gpt-*"` with `aliases: ["pool/gpt-*"]` forwards `pool/gpt-6.2-sol` as `gpt-6.2-sol`, and `model: "*"` with `aliases: ["pool/*"]` also forwards it as `gpt-6.2-sol`. Precedence is unchanged: exact > longest matching prefix across model wildcards and alias prefixes, with no fall-through; prefix-alias matches use `match_kind = Wildcard` and report the matched alias pattern in logs and audit, never client model text. **Risk R5:** `aliases: ["pool/*"]` on a bare `*` route exposes every upstream model under `pool/` — the same exposure as bare `*` itself, and visible in configuration. |
| `output_sanitization` | `bool?` | `null` | Override default output sanitization for this route. `null` = use `llm.defaults.output_sanitization`. |
| `guards` | `array?` | inherit | Ordered guard IDs; a present list replaces provider and default lists. `[]` explicitly disables composition on this route. Overridden and inactive lists are still validated. |
| `guard_carrier` | `enum?` | inherit (`none`) | Overrides the provider carrier. It also selects the synthesized `/v1/responses` instruction baseline role even when the effective guard list is empty. |
| `enabled` | `bool` | `true` | Whether the route is active. Only one enabled route per canonical model ID or wildcard pattern. |

### LLM defaults

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `profile_id` | `string` | _required_ | Default sanitization profile for LLM input/output. |
| `output_sanitization` | `bool` | `true` | Whether to sanitize LLM responses. |
| `guards` | `array?` | `null` (no guards) | Order of precedence: route list, then provider list, then this list. `[]` is equivalent to omitting the key at defaults; it does not override a narrower provider or route list. |
| `stream_sanitization_max_buffer_bytes` | `usize` | `1048576` | Cumulative upstream byte budget for SSE output sanitization, including SSE framing. Range: `1024..=16777216` (1 KiB-16 MiB). It is not reset per event. See [Streaming output sanitization](#streaming-output-sanitization). |

### Codex native Responses passthrough

`llm.providers[].codex_passthrough: true` opts a provider into two isolated native endpoints:

- `POST /backend-api/codex/responses`
- `POST /backend-api/codex/responses/compact`

A client that addresses the native Codex backend by base URL uses `https://<pokrov-host>/backend-api/codex` and appends `/responses` or `/responses/compact`. Pokrov authenticates the gateway and preserves the native Responses envelope and native SSE events without translating through Chat Completions. When these fields are absent, existing Chat, legacy Responses, routing, policy and model catalog behavior are unchanged.

#### Provider, auth and gateway requirements

- **Inheritance and effective credentials.** Effective upstream authentication is selected per request from the winning provider: `llm.providers[].upstream_auth_mode` when present, otherwise `auth.upstream_auth_mode`. A native provider accepts either effective mode. In `static` mode the selected upstream credential is the provider's resolved `auth.api_key` reference (for example the account pool gateway access key), sent as `Authorization: Bearer <pool-key>` together with all configured `auth.headers`; in `passthrough` mode the upstream credential is the client's request OAuth Bearer and matching account ID, and `auth.api_key` must be empty. `auth.upstream_auth_mode: static` with a provider-level `passthrough` override is valid mixed mode and keeps other static providers unchanged; a provider-level `static` override over global `passthrough` is equally valid. Any enabled provider-level passthrough override participates in existing gateway-safety validation, and enabled `codex_passthrough` routes specifically require `gateway_auth_mode: api_key` with a non-empty `security.api_keys` list. When two enabled native providers claim the same key or wildcard pattern with opposite effective modes, the request credential shape selects the slot as described in [Dual-mode selection](#dual-mode-selection).
- **Gateway and request credentials.** Gateway authentication is checked first in both modes: native routes require an authenticated gateway credential from an enabled `security.api_keys` entry, provided as an unambiguous `X-Pokrov-Api-Key` header or, for static-mode authentication, as a single unambiguous gateway `Authorization: Bearer <gateway-key>`. In `passthrough` mode the request must also present exactly one valid `Authorization: Bearer <oauth>` credential (case-insensitive `Bearer` scheme, one or more separating spaces, RFC 6750 `b64token` syntax) and exactly one nonempty `Chatgpt-Account-Id` (no commas, whitespace or control characters); a resolved gateway key reused in the Bearer slot is rejected with `422 upstream_credential_invalid` before dispatch, and `allow_single_bearer_passthrough` does not relax the native gateway-key requirement. In `static` mode a client-supplied `Chatgpt-Account-Id` header is rejected with `400 invalid_request` regardless of value (valid, blank, repeated or non-text), and an additional client OAuth Bearer beside a dedicated gateway key is never selected as the upstream credential; a gateway Bearer is used only for gateway authentication and is never reused as the upstream OAuth credential. The gateway key is never forwarded upstream. Static requests send only the configured `auth.api_key` bearer, the allow-listed protocol headers and configured static headers; passthrough requests send only the request OAuth Bearer, account ID, the allow-listed protocol headers and configured static headers. Inbound `X-Upstream-Api-Key` is ignored for forwarding in both modes.
- **Provider constraints.** `base_url` must be `http://` or `https://` with a nonempty authority and no embedded credentials, query or fragment. With `http://`, the configured upstream key, any configured header values and any request credentials travel unencrypted from Pokrov to the upstream, so plaintext is acceptable only inside a protected network and HTTPS is required otherwise. In effective `static` mode `auth.api_key` is required and must be a non-empty `env:` or `file:` secret reference; in effective `passthrough` mode it must be empty. `auth.headers` on a `codex_passthrough` provider is optional and free-form under the existing generic header validation (reserved/hop-by-hop names, case-insensitive duplicates and invalid secret references are rejected); no header is required by the native protocol. With none configured, static requests send only the configured `auth.api_key` bearer and the allow-listed protocol headers; passthrough requests send only the request OAuth Bearer, account ID and the allow-listed protocol headers. Configured headers are ordinary optional headers forwarded unchanged. Static `Chatgpt-Account-Id` and `X-Pokrov-Api-Key` headers are rejected. Existing reserved-header, case-insensitive duplicate, header parsing and secret-resolution rules remain. An unresolved configured secret marks the provider unavailable: selecting its route returns `503 upstream_unavailable` with no fallback (`security.fail_on_unresolved_provider_keys: true` fails startup instead).
- **Sanitization engine and policy.** An enabled sanitization engine with the selected profile is required. Native input enforcement always runs, even with `output_sanitization: false`; a missing evaluator fails closed with `403 policy_blocked`. Profile resolution is server-side only and follows the existing order among server-side sources (provider `profile_id`, gateway key profile, `llm.defaults.profile_id`). A client-supplied `metadata.profile` hint is ignored on native routes and left unchanged in the forwarded payload.
- **Prompt guards.** An effective nonempty prompt-guard list on a native route (defaults -> provider -> route) is unsupported; remove the guard activation from the effective native list. A guarded native request fails before dispatch with `400 unsupported_request_subset` rather than bypassing the guards.
- **Account scope.** Account identity is request-scoped only and is never written into shared route, provider or client state.

#### Dual-mode selection

One native model key, alias or wildcard pattern may be claimed by at most one
enabled native provider in each effective credential mode: one `static` claim
and one `passthrough` claim. Load-time validation rejects same-mode duplicates
on one key, alias or wildcard pattern, and keeps rejecting a key or pattern
claimed by both an ordinary provider and a native provider. A model claimed by
only one native provider keeps that provider's mode-specific contract for both
request shapes, including its existing rejections.

Per request, route selection runs first (exact, alias, longest wildcard prefix,
bare `*`), then the request's credential shape selects the slot of the winning
key or pattern. The shape is **passthrough** when the request carries any
`Chatgpt-Account-Id` header value — valid, blank or repeated — and **static**
otherwise. Detection is header presence only; the selected claim's existing
validator decides whether a present account header is acceptable, so a
malformed account header can never reach a static provider. A winning wildcard
prefix is never overridden by a route in the other mode: the longest matching
prefix wins before the shape is considered, so declare the identical pattern on
both claims to enable shape selection.

The following table covers a model claimed by both a static and a passthrough
native provider unless a single-claimant case is stated.

| Inbound request | Selected slot | Result |
|---|---|---|
| Gateway key + OAuth Bearer + exactly one valid `Chatgpt-Account-Id` | passthrough | `200`; upstream receives the OAuth Bearer, account ID and the passthrough provider's configured `auth.headers` |
| Gateway key only (static profile) | static | `200`; upstream receives the configured `auth.api_key` and the static provider's configured `auth.headers`, with no account header |
| Gateway key + OAuth Bearer without an account header | static | `200`; the OAuth Bearer is ignored, never forwarded or registered with the scrubber (risk R1) |
| Gateway key + account header, OAuth Bearer missing or invalid | passthrough | `422 upstream_credential_missing` or `422 upstream_credential_invalid`; zero dispatch |
| Gateway Bearer mechanism + account header | passthrough | `401 passthrough_requires_api_key_gateway_auth`; the rejected Bearer never falls back to static |
| Gateway Bearer mechanism without an account header | static | `200`; static accepts one unambiguous gateway Bearer |
| Duplicate, blank or whitespace/comma-containing account header | passthrough | `400 invalid_request` naming only `Chatgpt-Account-Id`; zero dispatch |
| OAuth Bearer equal to a configured gateway key | passthrough | `422 upstream_credential_invalid`; zero dispatch |
| Account header present on a static-only model | static (sole claim) | `400 invalid_request`; zero dispatch |
| No account header on a passthrough-only model | passthrough (sole claim) | `400 invalid_request`; zero dispatch |
| Selected slot's provider unusable (for example an unresolved secret) | that slot | `503 upstream_unavailable`; the other slot, mode and provider stay untouched |
| Identical static and passthrough wildcard pattern | shape | Same selection as an exact dual claim |
| Different prefixes, for example a static shorter prefix and a passthrough longer prefix | longest matching prefix | The longer prefix wins and applies its sole claimant's contract; without an account header the passthrough match returns the `400` account error and never falls back to the shorter static prefix (risk R2) |

In both modes no rejection falls back to another mode, slot, provider or less
specific route, and every rejection occurs before upstream dispatch. Both slots
of a dual claim share gateway identity, rate-limit profile and sanitization
profile selection; the shape changes only the upstream credential slot. Inbound
headers other than the mode-specific credential headers and the allow-listed
protocol headers are never forwarded in either mode.

**Risk R1 (documented, accepted).** A gateway key plus an OAuth
`Authorization: Bearer` with no `Chatgpt-Account-Id` header has the static
shape. On a dual-claimed or static-capable model it selects the static slot and
the OAuth Bearer is ignored — never forwarded upstream and never registered
with the credential scrubber. Rejecting this combination would change the
existing static-native contract, so it is documented rather than rejected.

#### Passthrough (OAuth) mixed-mode example

```yaml
security:
  api_keys:
    - key: env:POKROV_POOL_API_KEY
      profile: strict

auth:
  gateway_auth_mode: api_key
  upstream_auth_mode: static
  allow_single_bearer_passthrough: false

llm:
  providers:
    - id: ordinary-openai
      enabled: true
      base_url: https://api.openai.com/v1
      auth:
        api_key: env:OPENAI_API_KEY

    - id: corporate-gateway
      enabled: true
      codex_passthrough: true
      upstream_auth_mode: passthrough
      base_url: https://codex-gateway.corp.example/v1
      upstream_path: /responses
      auth:
        headers:
          X-Upstream-Api-Key: env:UPSTREAM_API_KEY
      timeout_ms: 120000
      retry_budget: 0

  routes:
    - model: gpt-4o-mini
      provider_id: ordinary-openai
      output_sanitization: true
    - model: gpt-5.4
      provider_id: corporate-gateway
      output_sanitization: true

  defaults:
    profile_id: strict
    output_sanitization: true
    stream_sanitization_max_buffer_bytes: 1048576
```

Provision the pool gateway's key (`env:POKROV_POOL_API_KEY`) independently of the corporate `X-Upstream-Api-Key` header; they are separate credentials and neither substitutes for the other. An enabled sanitization engine with the selected profile is required, and `file:` secret references are supported anywhere `env:` is shown. Pokrov supplies neither the pool gateway plugin (registration, header injection, OAuth refresh or account balancing) nor a custom CA or trust-store modification; use the existing outbound TLS trust mechanism (`SSL_CERT_FILE`) when a private CA is required.

#### Static-key pool-gateway example

This worked fragment merges into an existing installation with enabled sanitization and a `strict` profile. The client uses Pokrov's native base URL, not the pool gateway's listener.

```yaml
security:
  api_keys:
    - key: env:POKROV_API_KEY
      profile: strict

auth:
  gateway_auth_mode: api_key
  upstream_auth_mode: static
  allow_single_bearer_passthrough: false

llm:
  providers:
    - id: pool-codex
      enabled: true
      codex_passthrough: true
      upstream_auth_mode: static
      base_url: http://127.0.0.1:8080/backend-api/codex
      upstream_path: /responses
      auth:
        api_key: file:/run/secrets/pool-api-key
        headers:
          X-Upstream-Api-Key: file:/run/secrets/upstream-api-key
      timeout_ms: 120000
      retry_budget: 0

  routes:
    - model: gpt-5.4
      provider_id: pool-codex
      output_sanitization: true

  defaults:
    profile_id: strict
    output_sanitization: true
    stream_sanitization_max_buffer_bytes: 1048576
```

With this provider, configured static requests reach the pool gateway at:

```text
http://127.0.0.1:8080/backend-api/codex/responses
http://127.0.0.1:8080/backend-api/codex/responses/compact
```

The gateway token (`env:POKROV_API_KEY`), the pool gateway access key (`auth.api_key`) and the corporate upstream key (`X-Upstream-Api-Key`) are distinct credentials; none substitutes for another. The client sends its gateway credential plus the native payload without a `Chatgpt-Account-Id` header, and any client OAuth Bearer is not selected as the upstream credential. The separately maintained pool gateway plugin must carry the inbound corporate header onward through its configured `header:X-Upstream-Api-Key: $X-Upstream-Api-Key` attribute; client forwarding is limited to the allow-listed protocol headers described below. The passthrough example above covers a single passthrough claimant; when both a static-key and an OAuth passthrough provider claim the same native model, see [Dual-mode selection](#dual-mode-selection) and [Dual-mode example](#dual-mode-example).

#### Dual-mode example

Both routes below claim the same native model key: `native-static` in effective
`static` mode and `native-passthrough` in effective `passthrough` mode. The
fragment merges into an existing installation with enabled sanitization and a
`strict` profile.

```yaml
security:
  api_keys:
    - key: env:POKROV_API_KEY
      profile: strict

auth:
  gateway_auth_mode: api_key
  upstream_auth_mode: static
  allow_single_bearer_passthrough: false

llm:
  providers:
    - id: native-static
      enabled: true
      codex_passthrough: true
      upstream_auth_mode: static
      base_url: https://static-upstream.example/v1
      upstream_path: /responses
      auth:
        api_key: file:/run/secrets/static-upstream-key
        headers:
          X-Upstream-Tenant: env:UPSTREAM_TENANT
      timeout_ms: 120000
      retry_budget: 0

    - id: native-passthrough
      enabled: true
      codex_passthrough: true
      upstream_auth_mode: passthrough
      base_url: https://passthrough-upstream.example/v1
      upstream_path: /responses
      auth:
        headers:
          X-Upstream-Tenant: env:UPSTREAM_TENANT
      timeout_ms: 120000
      retry_budget: 0

  routes:
    - model: gpt-5.4
      provider_id: native-static
      output_sanitization: true
    - model: gpt-5.4
      provider_id: native-passthrough
      output_sanitization: true

  defaults:
    profile_id: strict
    output_sanitization: true
    stream_sanitization_max_buffer_bytes: 1048576
```

A request carrying any `Chatgpt-Account-Id` header value reaches
`native-passthrough` with its OAuth Bearer, account ID and the passthrough
provider's configured `X-Upstream-Tenant` header; a request without that header
reaches `native-static` with the configured `auth.api_key` and the static
provider's headers. The same dual claim works on an identical wildcard pattern,
such as `shared/*`, declared once with a static provider and once with a
passthrough provider. When a request carries the gateway key and an OAuth
`Authorization: Bearer` but no `Chatgpt-Account-Id` header, the static slot is
selected and the OAuth Bearer is ignored (risk R1 in
[Dual-mode selection](#dual-mode-selection)). No rejection falls back to the
other slot, mode or provider.

#### Paths, isolation, redirects and retries

- **Default paths and compact suffix.** Default `upstream_path` is `/responses` for `codex_passthrough: true` providers and `/chat/completions` for ordinary providers. An explicit `upstream_path` is preserved. Native compact requests append the fixed `/compact` suffix to the resolved path (`/responses` becomes `/responses/compact`).
- **Endpoint isolation.** Native endpoints accept only `codex_passthrough` providers; ordinary endpoints (`/v1/chat/completions`, `/v1/responses`, `/v1/models`) never route to a `codex_passthrough` provider. Route selection (exact, alias, longest wildcard or prefix-alias prefix, bare `*`) happens before endpoint compatibility; an incompatible or unavailable winning route fails without falling through to a less specific route. Native providers and routes are not advertised in `/v1/models`.
- **Redirect protection.** Outbound upstream redirects remain disabled: any 3xx response returns `502 upstream_error`, the `Location` target is never contacted, and no redirect body or `Location` header is relayed.
- **Retries and timeouts.** `retry_budget` applies only before a successful upstream response is handed to the native body processor (retryable 429/5xx statuses and timeout/connect transport failures). A JSON read or SSE stream is never restarted after that handoff. `timeout_ms` applies per upstream attempt, so each retry receives a fresh attempt deadline and total elapsed time can exceed `timeout_ms` across retries.
- **Protocol headers.** On JSON, SSE and compact requests in both credential modes, Pokrov forwards only these client headers when present and valid: `OpenAI-Beta`, `Originator`, `User-Agent`, `Version`, `session_id`, `conversation_id`, `X-Codex-Turn-State`, `X-Codex-Turn-Metadata`, `X-Codex-Window-Id`, `X-Codex-Beta-Features`, `X-Codex-Routing-Hint` and `X-Client-Request-Id`. Each name must appear at most once with a non-empty ASCII value after trimming, at most 8192 bytes per value and at most 16384 bytes in total; a violation returns `400 invalid_request` with a fixed message naming only the header, before routing and dispatch. Configured provider `auth.headers` with the same name override forwarded values. `Authorization` and `Chatgpt-Account-Id` follow only the mode-specific credential rules; `X-Pokrov-Api-Key`, `X-Upstream-Api-Key`, `x-api-key`, `Cookie`, `Host`, `Content-Type`, `Content-Length`, `Connection`, `Transfer-Encoding`, `Accept`, `Accept-Encoding`, hop-by-hop and every unlisted header are never forwarded. Forwarded values never enter logs or audit; audit gains no fields.
- **Input and JSON output processing.** Native envelope fields (`input`, `instructions`, `tools`, `tool_choice`, `reasoning`, `include`, call history and allowed extensions) are preserved; function arguments are parsed structurally and sanitized. Policy changes to protocol structural fields fail closed. JSON and compact responses always pass **credential scrub -> output policy when enabled -> permitted restoration -> emission** and return the native envelope without Chat conversion. Compact responses accept either `response` or `response.compaction` as the native object discriminator. Protocol `logprobs` members (envelope, item and output-text content-part locations) are removed before policy processing; `response.metadata` and tool-argument payloads are untouched. Credential redaction covers both configured static secrets (the configured `auth.api_key` bearer and every configured `auth.headers` value, including `X-Upstream-Api-Key`) plus, in passthrough mode, the request OAuth Bearer and account ID. The same scrubber removes exact occurrences from decoded JSON keys and values, compact envelopes, split SSE deltas and done/item/terminal snapshots, including escaped and overlapping occurrences; the native scrubber keeps a one-byte minimum so short nonempty credentials are still removed.

#### Difference from legacy `/v1/responses`

Legacy `/v1/responses` is unchanged: it uses only ordinary providers, converts responses through Chat Completions and buffers sanitized output. Native endpoints preserve native envelopes and events, never convert through Chat, accept only `codex_passthrough` providers, and can deliver live SSE. A model routed only to a native provider returns `422 model_not_routed` on legacy endpoints and is absent from `/v1/models`.

#### Native status mapping

| Condition | Native response |
|---|---|
| Missing/invalid gateway auth | `401 gateway_unauthorized` or `401 passthrough_requires_api_key_gateway_auth` |
| Passthrough missing/ambiguous OAuth Bearer | `422 upstream_credential_missing` or `422 upstream_credential_invalid` |
| Static `Chatgpt-Account-Id` header, passthrough invalid account header or malformed native request | `400 invalid_request` |
| Active prompt guards or unsupported native subset | `400 unsupported_request_subset` |
| Input or output policy block | `403 policy_blocked` |
| Unmatched model or endpoint-incompatible winning route | `422 model_not_routed` |
| Upstream HTTP 401, 403 or 429 | Original status class preserved with a safe structured `upstream_error` body plus allow-listed error fields and quota headers (see "Upstream error and quota metadata") |
| Upstream unavailable or unresolved provider secret | `503 upstream_unavailable` |
| Other upstream failure, redirect or malformed provider envelope | `502 upstream_error` |

 Legacy `/v1/responses` error mapping is unchanged.

#### Upstream error and quota metadata

On the native path, an upstream 401, 403 or 429 failure may forward a strictly allow-listed, payload-free subset of provider metadata so a client can cool down exhausted accounts. From an error body read with a maximum of 8192 bytes (invalid JSON or an oversized body yields no fields), only these fields are forwarded from the `error` object — or from the top-level object for `type` and `code` only when `error` is not an object:

- `type`, `code`, `plan_type`: lowercase token matching `^[a-z][a-z0-9_]{0,63}$`;
- `message`: 1–200 characters containing only ASCII letters, space and `. , ; : ! ? ' ( ) "` (no digits, hyphens, underscores, slashes, backslashes, `@`, `=`, or non-ASCII);
- `resets_at`, `resets_in_seconds`, `limit_window_minutes`: JSON integer in `0..=1000000000000`.

Values that fail validation are dropped, never truncated. Forwarded fields appear as siblings of `code` and `message` in the `error` object; a forwarded `code` or `message` replaces the generic value only when the generic Pokrov code is `upstream_error`, while `pokrov.error_code` always remains the Pokrov code (for example `upstream_error`). `response_metadata_mode: suppressed` does not remove forwarded fields or headers because they are the provider's own error contract.

Response headers on native success responses and 401, 403 and 429 failures are limited to `retry-after` (matching `^[0-9]{1,7}$`) and the exact `x-codex-plan-type`, `x-codex-active-limit`, `x-codex-limit-reached` names plus the prefixes `x-codex-primary-`, `x-codex-secondary-`, `x-codex-credits-`, `x-codex-additional-`, `x-codex-code-review-` and `x-codex-bengalfox-` when the value matches `^[A-Za-z0-9._-]{1,64}$`. Copied names are lowercase and at most 32 headers are forwarded. A forwarded `retry-after` never overrides a Pokrov rate-limit `retry_after`. Allowed error fields (tokens, messages and bounded numeric metadata) and allow-listed response headers are also filtered against known native credentials (the configured static `auth.api_key` bearer, every configured `auth.headers` value, and request OAuth/account values in passthrough mode): a field or header whose name or value contains a known secret is removed entirely before forwarding, error-type audit/log reporting or `pokrov.error_code`, and a removed upstream `type` is never substituted or logged; safe fields and headers remain available. Everything else from a provider error body or response header — including `x-codex-turn-*`, `x-codex-window-id`, `x-codex-beta-features`, `x-codex-routing-hint`, `x-codex-parent-thread-id`, cookies, `set-cookie` and all other fields — never reaches the client. Other non-2xx statuses do not read the provider body, forward no headers, and keep the existing generic error.

#### Native SSE guarantee

- Native lifecycle events are forwarded live and in source order: `response.created`, `response.output_item.added`, text and reasoning deltas, `response.output_item.done`, `response.completed`, `response.incomplete` and `response.failed`. The first approved event can reach the client before the provider completes generation; delivery follows downstream demand.
- Credential scrubbing and reversible-marker restoration keep bounded per-field holdback for a suffix that could still complete a known credential or reversible marker, separately per text/reasoning field identity (item/output/content or summary index). In both `output_sanitization` modes, text, refusal, reasoning, summary and custom (freeform) tool-call `input` deltas are released per source frame, in source order, as soon as a safe prefix exists; the modes differ only in whether the released prefix is policy-evaluated.
- With `output_sanitization: true`, output policy is evaluated per source frame on the scrub-safe prefix of each delta, using the same evaluation shape as the live Chat path. For each piece the pipeline order is scrub safe prefix -> output policy (on the whole scrub-safe text; deferred while a credential-prefix tail is held) -> restoration holdback (policy already applied to the held tail) -> permitted restoration -> release. A policy regex match straddling a boundary between two upstream deltas is not detected — identical to the Chat live path; a match wholly inside one delta is detected even when a holdback cut falls inside it. A within-frame `block` action emits exactly one fixed `policy_blocked` failure frame, releases nothing from that frame, and ends the stream with EOF. Arbitrary cross-delta regex detection and unconditional token-by-token release are not provided.
- Repeated full representations (`response.output_text.done`, `response.content_part.done`, `response.output_item.done` items and terminal `response.completed`/`response.incomplete`/`response.failed` output items) carry exactly the concatenation of the pieces already released for that field. Unseen text in a repeat is evaluated once as a whole; a conflicting repeat, identity rebinding or part-kind conflict fails closed (`invalid_frame`).
- Function-call argument deltas are assembled independently per call `(item_id, output_index)`. Executable arguments are released only after the complete argument JSON is valid and passes credential scrub, optional output policy and permitted string restoration. Repeated full representations (`response.function_call_arguments.done`, `response.output_item.done`, `response.completed`) are checked and rewritten to the same approved value; malformed or conflicting repeats fail closed. On unsuccessful terminals (`response.incomplete`, `response.failed`), completed calls keep their already-approved arguments after consistency checking, while unfinished calls and partial argument fragments are discarded. Custom (freeform) tool calls stream `input` through the same per-field text pipeline and consistency rules, without a JSON validity gate.
- The cumulative upstream limit remains `llm.defaults.stream_sanitization_max_buffer_bytes` (default `1048576`, range `1024..=16777216`), counted in wire order including SSE framing and not reset per event; the same cap applies to native JSON and compact response bodies. Additional pending-event, text, tool-argument and rendered-output state is bounded; completed text fields retain their raw and released text for repeat verification under the same retained-state limit and a completed-field cap; exceeding any bound fails closed.
- Protocol `logprobs` members on native SSE events (event envelope, item, and output-text content-part `part.logprobs` / `content[*].logprobs` locations) are removed before policy processing and never emitted; `response.metadata` and tool-argument payloads are untouched.
- After HTTP `200` is committed, a local failure emits exactly one fixed bounded `response.failed` event (safe `policy_blocked` or `upstream_error` code and message, no provider diagnostics or blocked content) followed by EOF. Pokrov never synthesizes `response.completed`, never emits a success marker, never restarts a stream after handoff, and records one metadata-only terminal audit outcome; client cancellation stops source reading and drops the upstream stream.

#### Diagnostics and operational boundaries

- Native payload traces are disabled in both directions for the entire native exchange, even when `observability.llm_payload_trace` is enabled with a configured sink. OAuth tokens, account IDs, gateway or corporate keys, request/response values, tool arguments, provider diagnostic text and raw SSE never enter logs, audit records or traces; the only provider-derived log and audit value is the validated allow-listed error `type` token for native account-status failures, and a removed credential-bearing `type` never enters audit or warning logs. Audit stays metadata-only with exactly one terminal result per native request, including validation failures, policy blocks, transport errors, completion, upstream failure and cancellation; auth-stage and rate-limit observations stay separate and nonterminal. Whenever the winning native provider is known, terminal audit records report `auth_mode: static` with `credential_origin: Config` for static mode and `auth_mode: passthrough` with `credential_origin: Request` for passthrough mode.
- Account values remain request-scoped; they are never copied into shared route or provider state.
- Unsupported guards must be removed from the effective native activation list, including inherited default and provider lists; active guards are rejected explicitly.
- Pokrov does not supply a pool gateway plugin, custom CA deployment, trust-store modification, OAuth refresh, account balancing or native compatibility layer for the corporate upstream. Provision the separately maintained pool gateway plugin and native `/responses`, `/responses/compact` and SSE support in the corporate upstream before production rollout.

### Streaming output sanitization

Sanitized Chat Completions streams can now deliver approved events while the
provider is still generating. This is a delivery change; the evaluator,
profiles, token map and policy actions are the same as buffered mode. There is
no new configuration key and `output_sanitization: true` keeps its default and
inheritance.

#### Path selection

- **Live sanitized Chat:** `/v1/chat/completions` with effective
  `output_sanitization: true`, a configured evaluator, and either no active
  whole-response debug trace or a route with an active guard plan. Guarded
  routes suppress whole-response tracing and stay live even when a trace sink
  is configured.
- **Buffered:** sanitized `/v1/responses` (including Chat-to-Responses
  conversion); an unguarded Chat route with an actually configured, permitted
  `observability.llm_payload_trace` response sink; non-stream Chat JSON; and
  every route with `output_sanitization: false`. These paths keep their
  previous behavior.
- A live-eligible sanitized Chat route with no evaluator fails closed before
  response headers with the normal JSON error. It never commits `200` SSE
  first and discovers the missing evaluator later.

In live mode, the first client-visible event is the first complete provider
SSE frame that passes policy; bytes may arrive while the provider is still
generating. If the first complete frame blocks, the first visible event is the
terminal policy error frame instead. In buffered fallback mode, no client event
is visible until the provider body has been fully read and sanitized.

#### Policy and restoration granularity

- The policy unit is one parseable `data:` JSON payload. A transport chunk is
  not a policy unit and does not change detection. String leaves in content,
  reasoning, refusal, tool arguments, audio and unknown provider fields use the
  same evaluator as before.
- A frame is released only if every data payload in that frame passes. A block
  on a later payload suppresses the earlier payloads in the same frame too.
- Detection does not span separate SSE events. A policy match split across two
  `data:` events is not detected; this matches the pre-existing buffered
  sanitizer. Do not treat event boundaries as transport boundaries or assume
  cross-event detection.
- De-tokenization is separate from detection. Chat restoration carries an
  exact known token or a potential abbreviation across events for
  `choices[].delta.content` and `choices[].delta.reasoning_content` per
  `(choice index, field)`; see
  [Reversible tokens](#reversible-tokens-action-token). A token or
  accepted abbreviation split across events can therefore restore even though
  a policy match split across those events would not be detected.
- Provider credentials are scrubbed before policy. Output policy runs before
  restoration. A restored original is not sent back through policy or
  restoration, so it is never re-scanned.
- An empty request token map skips only restoration. Every live frame is still
  inspected, evaluated and audited.

#### Late block on a committed stream

HTTP `200` and `text/event-stream` are committed before the first approved
frame. A later block stops delivery but cannot retract earlier events or change
the status code. The client receives the earlier approved events, then exactly
this gateway-owned terminal frame, then EOF:

```text
HTTP/1.1 200 OK
Content-Type: text/event-stream
X-Request-Id: req-example

data: {"id":"chatcmpl-example","object":"chat.completion.chunk","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"delta":{"content":"visible prefix"},"finish_reason":null}]}

data: {"error":{"code":"policy_blocked","message":"Stream output blocked by policy."}}

```

The terminal frame is exact; it contains no provider text, offending frame,
rule details or `[DONE]`. No later provider data is forwarded. `[DONE]` is held
until successful finalization and is dropped on a block, malformed input,
input-limit overflow, transport failure or client cancellation. It is never
sent before or after an error.

Clients must treat a terminal gateway-owned error frame as failure even after
HTTP `200`, must discard incomplete tool-call arguments, and must not execute a
tool call whose arguments were not finalized. If the application requires
all-or-nothing output, use a non-stream request or retain the prior binary;
there is no retroactive retraction on a streaming response.

#### Malformed and mixed application data

- Live application data that is malformed or cannot be inspected fails closed
  with the fixed generic `upstream_error` terminal frame. It is not treated as
  a keepalive or forwarded for the provider to sort out. The terminal audit
  records `invalid_frame` where the frame is rejected as invalid.
- Application data combined with `[DONE]` in the same SSE frame fails closed as
  `invalid_frame`. This is a deliberate narrowing for the live path: mixing a
  success marker with unsupported multi-data application content is not
  forwarded. Legacy buffered redaction behavior is unchanged.
- A block is not retried, replayed or drained, and a failed stream never emits
  a success marker. A transport or input-limit failure emits one fixed bounded
  terminal error; the input-limit message retains its existing wording.

#### Limits

- `llm.defaults.stream_sanitization_max_buffer_bytes` (default
  `1048576`, range `1024..=16777216`) is the cumulative upstream byte budget,
  counted in wire order including SSE framing. It is not a per-event cap. A
  stream that exceeds it terminates with the fixed bounded
  `upstream_error` frame; earlier approved events may already have been
  delivered.
- Live sanitized Chat has a separate per-frame transformed-output staging
  budget of `admitted_frame_bytes * 8 + 64 KiB`. Exceeding it fails closed with
  the fixed generic `upstream_error` frame. This is separate from the core
  1 MiB restoration event threshold, and policy replacement sizes still
  determine actual growth.
- No new key, default or schema field is introduced. Buffered fallback paths
  retain their existing caps. See
  [release-notes-incremental-chat-sse.md](../specs/003-llm-proxy/release-notes-incremental-chat-sse.md)
  for the migration, canary and rollback guidance.

### Admission, client roles and Responses instructions

This behavior is always on. It is a client-compatibility and fail-closed correction, not a guard toggle and not part of `llm.prompt_guards`.

- Admission order on both LLM endpoints is: JSON decode -> gateway authentication -> rate limit -> route/policy processing. Semantic validation of `messages`, `input` and `instructions` happens after the quota decision.
- `/v1/chat/completions` accepts the explicit client roles `system`, `developer`, `user`, `assistant` and `tool`. `developer` is untrusted client content and is evaluated exactly like `system`; the proxy never remaps it.
- `/v1/responses` accepts optional root `instructions`. A nonempty string retains every byte (including whitespace), is sanitized exactly once as client content and is sent as one leading message in the baseline role selected by the resolved route guard carrier (`system` for `none`, `system` and `single-system`; `developer` for `developer` and `single-developer`). The carrier applies even when the route selects no guards; `guards: []` disables composition only. No wire `instructions` field is forwarded. Absent, `null` and `""` add no message and no units.
- Only a nonempty root instruction string adds client rate-limit units: `max(1, scalar_count / 4)`, with the result saturating-add to the existing `input` estimate. Nested `instructions` fields and non-string instruction values add no units. `input` validation is independent, so an unsupported `input` shape still returns the existing `unsupported_request_subset` marker. A number, boolean, array or object used as `instructions` returns `400 invalid_request` without that marker.
- A request with a nonempty synthesized instruction or an explicit client `developer` message requires a complete input policy evaluation. If the input evaluator is not configured, the proxy returns the generic `403 policy_blocked` envelope before guard composition, payload tracing or any upstream attempt. The terminal audit records `final_action=block`, the actual retained hit count (zero without an evaluator), no upstream status and a bounded private `block_reason` of `input_policy_unavailable`. Exhausting `sanitization.profiles.<id>.max_hits_per_request` does not block: remaining qualifying matches are still sanitized, as described below.
- A completed scan that retains exactly `max_hits_per_request` matches is not truncation and follows normal policy. Once the cap is reached, each rule's first unrecorded qualifying match in a leaf becomes one coalesced tail hit spanning the rest of that leaf; later leaves are still scanned the same way and their tail hits are sanitized under normal policy. The cap therefore bounds fine-grained hit detail, not detection coverage.

#### Instruction-field NER and hit-cap limits

- With `ner.skip_llm_tools_and_system: true` (the default), NER excludes `system` and `developer` instruction content, including the synthesized `/v1/responses` instruction. Deterministic and custom rules still evaluate that content. Set the flag to `false` when NER coverage of client instruction content is required. Before this feature, top-level `instructions` were dropped and explicit `developer` was rejected, so instruction content is a new client-controlled egress path under the default.
- Exhausting `sanitization.profiles.<id>.max_hits_per_request` never drops remaining qualifying matches for any request: the first unrecorded match of each rule in a leaf becomes a coalesced tail hit sanitized under normal policy, so detection coverage of instruction content and legacy content is complete. The cap bounds fine-grained hits and per-leaf work, not egress completeness.

### Prompt guards

Prompt guards are opt-in, route-scoped static instructions. They are advisory text delivered with the sanitized request, not a security control: the model can ignore them, and the upstream provider or model may retain, log or echo everything sent. Keep secrets and customer data out of guard text and IDs, and restrict who can edit the runtime configuration.

A route is guard-free unless a nonempty list resolves for it. The active `config/pokrov.example.yaml` keeps every guard key commented out.

#### Built-in `preserve-pkv`

`preserve-pkv` is the only built-in guard and is always `client-first`; its text cannot be replaced or reordered by configuration. It asks the model to copy a Pokrov reversible placeholder exactly when the task calls for copying that text:

> Text you are shown may contain view-only Pokrov placeholders: `__PKV_` followed by hexadecimal characters and `__`. A placeholder stands in for a real value that the gateway substitutes back before the user's client receives your output; it is not literal content of the user's files. Whenever you copy, quote, edit, or pass such a value onward, reproduce the placeholder exactly as shown: the full hex body and both trailing underscores. Never shorten it, insert `...` or `…`, change its characters, translate, reformat, or encode it. An altered placeholder may reach the user literally. Do not guess the underlying value and do not invent placeholders for text that did not contain one.

Reversible tokenization replaces matching fragments with a deterministic `__PKV_<hex>` token. Exact restoration always wins; a unique abbreviated marker (`...`, `…`, or a truncated body) is also restored, but ambiguous, re-cased, reformatted or encoded tokens are not guessed, so the client sees the placeholder and `pokrov_unrestored_tokens_total` increases. The guard reduces that risk. It is advisory, contains no real token, secret or restoration map, does not force a placeholder into output, and does not stop the provider from seeing sent text. Enable it explicitly with `guards: [preserve-pkv]` and a carrier; it is sent on every request to that route, whether or not the request minted tokens.

#### Runnable examples

1. A compatible route with its own static definitions:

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
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: openai
      guard_carrier: system
      guards: [preserve-pkv, repo-conventions]
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: true
```

The `system` carrier prepends one separate guard message. `preserve-pkv` is the fixed built-in (always `client-first`); `repo-conventions` is custom `client-first`. Guards are off by default and only this route selects them.

2. An inherited list and carrier:

```yaml
llm:
  providers:
    - id: openai
      base_url: https://api.openai.com/v1
      auth:
        api_key: env:OPENAI_API_KEY
      guard_carrier: single-system
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: openai
      enabled: true
  defaults:
    profile_id: strict
    guards: [preserve-pkv]
```

The route has no list or carrier, so it inherits `[preserve-pkv]` from `llm.defaults.guards` and `single-system` from the provider. A route list would replace the default list; a route carrier would override the provider carrier. Lists are deduplicated at first occurrence and stable-partitioned into `operator-first` then `client-first`. A single-slot carrier merges only into a byte-exact, canonical leading instruction; any uncertain client shape is sent unchanged as `incompatible_client_shape`.

3. Explicitly empty and default-off:

```yaml
llm:
  providers:
    - id: openai
      base_url: https://api.openai.com/v1
      auth:
        api_key: env:OPENAI_API_KEY
      guard_carrier: developer
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: openai
      guards: []
      enabled: true
  defaults:
    profile_id: strict
    guards: [preserve-pkv]
```

`guards: []` disables composition on this route even though defaults select `preserve-pkv`; clearing `llm.defaults.guards` alone would not override a provider or route list. The route still inherits `guard_carrier: developer`, so a synthesized `/v1/responses` instruction is sent in the `developer` baseline role. An empty list disables guard bytes, not the carrier baseline or the always-on instruction correction.

#### Configuration keys

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `llm.prompt_guards` | `map?` | absent | Optional container; only `definitions` is accepted. Presence alone activates nothing. |
| `llm.prompt_guards.definitions` | `array` | `[]` | Up to 64 definitions with exactly string `id`, `precedence` (`operator-first` or `client-first`) and literal `text`. `preserve-pkv` is built in and must not be redefined. |
| `llm.defaults.guards`, `llm.providers[].guards`, `llm.routes[].guards` | `array?` | inherit; defaults `[]` | Up to 16 IDs before deduplication. Missing inherits; a present list replaces; `[]` explicitly disables composition at that scope. |
| `llm.providers[].guard_carrier`, `llm.routes[].guard_carrier` | `enum?` | inherit; `none` | `none`, `system`, `developer`, `single-system` or `single-developer`. Route overrides provider. |

Guard IDs are 1-64 ASCII lowercase letters, digits, `_` or `-`, starting with a letter or digit. Definition text is literal, nonblank, at most 4096 UTF-8 bytes, rejects ASCII controls other than LF/CR/tab, and must not contain the case-sensitive `[[PKV-GUARD:` prefix anywhere. Unknown references, built-in shadowing, duplicate definition IDs and `guard_rejection`/`builtin_precedence` keys fail configuration loading. Validation covers overridden lists, inactive providers/routes and unused definitions.

#### Startup admission and readiness

- Before readiness, every custom definition (even unused) and every distinct static literal, assembled block and fixed merge portion that can be emitted is evaluated as LLM instruction content in the applicable wire role under every selectable configured profile. Both instruction roles are checked for an unbound definition; configured detectors and instruction-field NER apply, with enforcement semantics and no token minting.
- Startup checks the guard text and framing, not the fixed role used to evaluate them. For example, a rule matching only the synthetic role `system` does not reject otherwise clean text; if the same rule matches the guard body, even an `allow` hit rejects it. A missing or failing evaluator, degradation, changed text or inability to prove a complete content scan also rejects it. Transformed guard text is never substituted. Policy rejection reports `operator instruction failed policy validation` at a safe location, before readiness and without contacting a provider.
- Valid guard configuration adds no external readiness dependency. `/health` and `/ready` stay local.
- Built-in precedence is fixed: `preserve-pkv` is always `client-first`. Custom definitions choose a group; the compiled plan states the intended order (`operator-first` guards, then client instructions, then `client-first` guards) in trusted framing.

#### Cost, caching and visibility

- Guard text is operator context, not client input. It adds no client rate-limit units; the provider may still bill for the additional prompt tokens, so the total provider cost is outside the client quota.
- Static operator text is placed ahead of client content, which can help provider prompt caching when the prefix stays stable. No caching behavior is guaranteed.
- The upstream provider and model see all delivered guard text and client instructions. Do not rely on guards for secrecy, injection resistance or mandatory compliance.

#### Observability and failure diagnosis

- Each actual upstream attempt emits one metadata-only `guard_dispatch` audit event per effective deduplicated guard, and increments `pokrov_prompt_guard_dispatches_total` once per event. Retries reuse the same prepared body and placement, so the zero-based `attempt` index advances while each guard is still counted per attempt.
- Only three outcome/reason pairs exist: `sent/none`, `omitted/unsupported_carrier` and `omitted/incompatible_client_shape`. `sent` means the guard was present in the attempted body, not that it was accepted or obeyed. Provider rejection never rewrites `sent` as `omitted`.
- Correlate events by `request_id`; compare counter deltas by outcome/reason. Events carry no guard text, client content, tokens, credentials or provider excerpts, and the counter has no identifying labels.
- Routes with a nonempty guard plan suppress request, JSON-response and buffered-SSE payload tracing for the whole exchange, including retries and omitted placements. Guard-free routes keep their existing debug tracing.
- Invalid or unapproved guard material fails startup; a local policy block or pre-dispatch route/credential failure produces no guard event or increment.

#### Canary, restart and rollback

1. Canary one explicitly compatible route with `guards: [preserve-pkv]` and `guard_carrier: system`, without custom text. Confirm startup approval, the captured static wording, per-attempt events/counter deltas and host latency before widening the selection.
2. Configuration is read at startup. There is no hot reload and no client-, provider- or model-selected guard list; restart through the existing config-load path to apply changes.
3. To disable a route's guards, set `guards: []` on that route and restart. Clearing `llm.defaults.guards` alone does not override a provider or route list.
4. To roll back, restore both the previous binary and the previous YAML: older binaries may ignore or reject newer keys. Disabling guards, clearing a list or rolling back does not retract material already sent to a provider, and no guard setting makes the always-on Responses instruction correction optional. See [release-notes-guards.md](../specs/016-prompt-guards/release-notes-guards.md).

### Provider availability, catalog, and readiness

- Route selection is independent of credential/header availability. Exact, alias, and wildcard routes (including prefix aliases) are built from all enabled configured providers, then the winning route is chosen as exact -> alias -> longest wildcard or prefix-alias prefix -> bare `*`.
- After selection, the winning provider must be usable. A configured non-empty `auth.api_key` with no resolved secret, a non-empty `auth.headers` set that is not fully resolved, or any resolved header name/value that fails HTTP header parsing marks the provider unavailable.
- An unavailable winner is never skipped in favor of a broader wildcard or another provider: the request returns `503 upstream_unavailable` without contacting any upstream. Providers with no configured credentials remain eligible under the normal auth-mode rules.
- `/v1/models` lists only usable exact/alias entries; wildcard routes (including prefix aliases) and unavailable providers are never listed. Readiness is `ready` iff at least one enabled exact/alias/wildcard route points to a usable provider.

### Redirects

- Outbound upstream redirects are disabled (`reqwest` redirect policy `none`). Configure `base_url` + `upstream_path` to the final provider endpoint; Pokrov never requests the redirect target, never retries because of a redirect, and never relays the redirect body or `Location` header.
- The HTTP library may internally inspect or parse the `Location` header while handling the response. That inspection never changes the client-visible result and never contacts the redirect target.
- Any 3xx response from the configured endpoint (including a 3xx without `Location`, a malformed `Location`, or a redirect parsing/builder error) returns `502 upstream_error`. No redirect target is requested, no retry is attempted, and no redirect body or `Location` value reaches the client or ordinary diagnostics.

### Wildcard routes and input policy

- A direct wildcard match forwards the requested model trimmed with its original case only when input policy leaves the `/model` field exactly unchanged. A prefix-alias match forwards the route's configured model prefix plus the client suffix after the alias prefix, preserving the suffix's original case.
- If input policy replaces, removes, or type-converts `/model`, the request fails closed with `403 policy_blocked` before credential selection or any upstream call. The original model is not restored or forwarded.
- Diagnostics and terminal audit events for wildcard matches (including prefix-alias matches) use the matched configured wildcard or alias pattern (for example `zai/*` or `pool/gpt-*`) or `<wildcard>`, never the client-supplied model text.
- Ordinary upstream failure logs for wildcard matches are reduced to trusted metadata (status, attempt, retry budget, timeout, credential presence, transport-error class, retry decision). Provider-controlled header values, error type/code/param/message, body keys/size/format, stream-read errors, and raw transport error/source strings are omitted.
- The separately enabled `observability.llm_payload_trace` debug stream records upstream payloads with one exception: matches of Pokrov-owned secrets in decoded JSON strings and keys are replaced with `[REDACTED]`. That covers the resolved `auth.api_key`, every resolved `auth.headers` value, and the credential selected for the request. It may still contain the submitted model (direct wildcard routes forward the client model unchanged; prefix-alias matches forward the substituted model) and other provider data; keep it disabled outside isolated local debugging.

### Credential redaction in client responses

- In every auth mode, Pokrov's resolved `auth.api_key` and every resolved `auth.headers` value are replaced with `[REDACTED]` wherever they appear in a provider response. In `static`, the selected credential is the route API key and is covered by the same rule.
- The scrubber runs on buffered JSON bodies before output policy; on fully buffered SSE bodies before policy, permitted tracing, `/v1/responses` conversion and restoration; and in live sanitized Chat on each complete SSE frame before policy and restoration. Transport chunks are reassembled into complete events, so a secret split across network chunks is still recognized. Scrubbing never re-scans a restored original.
- In `passthrough` auth mode, the selected client credential is not rewritten in the response because the client already owns it. Configured route credentials (`auth.api_key` and `auth.headers`) are still Pokrov-owned and are scrubbed. The debug payload trace redacts both route secrets and the selected credential.
- Redaction is exact-value based (minimum four bytes, longest match wins). SSE `data` payloads are parsed as JSON, so decoded strings/keys and JSON escape spellings are covered; SSE field names such as `data:` are preserved. Non-JSON data values use exact-byte replacement. Redaction does not parse provider error shapes or search for credential-looking text. Configure provider credentials through `env:`/`file:` references as usual.

### LLM profile resolution precedence

Effective profile is selected in this order:

1. Request `metadata.profile` (when valid).
2. `llm.providers[].profile_id` for the resolved provider.
3. Gateway/API key profile binding.
4. `llm.defaults.profile_id`.

For native Codex routes (`POST /backend-api/codex/responses` and `POST /backend-api/codex/responses/compact`), step 1 does not apply: `metadata.profile` is ignored and the profile resolves from the server-side sources in steps 2-4 while the hint stays in the forwarded payload.

---

## mcp

```yaml
mcp:
  defaults:
    profile_id: strict
    upstream_timeout_ms: 10000
    output_sanitization: true
  servers:
    - id: repo-tools
      endpoint: http://repo-tools.internal
      enabled: true
      allowed_tools: [read_file, grep]
      blocked_tools: [write_file]
      tools:
        read_file:
          enabled: true
          output_sanitization: true
          argument_constraints:
            required_keys: [path]
            forbidden_keys: [command]
            allowed_path_prefixes: [src/, docs/]
            max_string_length: 512
```

### MCP defaults

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `profile_id` | `string` | _required_ | Default sanitization profile for MCP tool calls and outputs. |
| `upstream_timeout_ms` | `u64` | `10000` | Upstream MCP server timeout (ms). |
| `output_sanitization` | `bool` | `true` | Whether to sanitize tool call responses. |
| `sanitize_arguments` | `bool` | `false` | Sanitize tool arguments before upstream dispatch. Off by default: arguments transformed by `action: token` reach tools as pseudonyms and can break tools that consume values functionally. |

### Server fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `id` | `string` | _required_ | Unique server identifier. Must be unique across all servers. |
| `endpoint` | `string` | _required_ | MCP server URL. |
| `enabled` | `bool` | `true` | Whether the server is active. |
| `allowed_tools` | `array` | `[]` | Tool ID allowlist. Must contain at least one tool when server is enabled. |
| `blocked_tools` | `array` | `[]` | Tool ID blocklist. A tool cannot appear in both `allowed_tools` and `blocked_tools`. |
| `tools` | `map` | `{}` | Per-tool policy overrides. Key = tool ID. |

### Tool policy fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `enabled` | `bool` | `true` | Whether the tool is accessible. |
| `argument_schema` | `value?` | `null` | Optional JSON Schema for argument validation. |
| `argument_constraints` | `object` | see below | Argument-level constraints. |
| `output_sanitization` | `bool?` | `null` | Override default output sanitization for this tool. |
| `sanitize_arguments` | `bool?` | `null` | Override `mcp.defaults.sanitize_arguments` for this tool. When enabled, tool outputs restore only tokens minted from this call's arguments. |

### Argument constraint fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `max_depth` | `u8?` | `null` | Maximum nesting depth for JSON arguments. |
| `max_string_length` | `usize?` | `null` | Maximum length for string argument values. |
| `required_keys` | `array` | `[]` | Argument keys that must be present. |
| `forbidden_keys` | `array` | `[]` | Argument keys that must not be present. |
| `allowed_path_prefixes` | `array` | `[]` | Allowed path prefixes for `path`-type arguments. |

---

## response_envelope

```yaml
response_envelope:
  pokrov_metadata:
    mode: enabled
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `pokrov_metadata.mode` | `enum` | `enabled` | `enabled` = include `pokrov` metadata block in LLM responses. `suppressed` = omit metadata for strict client compatibility. |

---

## Evaluate API Request Fields

Fields for `POST /v1/sanitize/evaluate`:

```json
{
  "profile_id": "strict",
  "mode": "enforce",
  "path_class": "direct",
  "effective_language": "en",
  "payload": { "key": "value" }
}
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `profile_id` | `string` | server default | Sanitization profile to use. |
| `mode` | `enum` | profile default | Evaluation mode: `enforce` or `dry_run`. |
| `path_class` | `enum` | `direct` | Request origin class for audit: `direct`, `llm`, `mcp`. |
| `effective_language` | `string?` | `en` | Language hint for NER auto-detection. Used to select the appropriate NER model. |
| `payload` | `value` | _required_ | JSON payload to sanitize. Recursively scanned for sensitive data. |

---

## Policy Actions

Actions applied to detected sensitive content, ordered by strictness:

| Action | Strictness | Description |
|--------|-----------|-------------|
| `allow` | 0 | No action. Match is recorded but content passes through. |
| `mask` | 1 | Partial masking. Keep the last `mask_visible_suffix` characters, replace the rest with `*`. |
| `token` | 2 | Reversible token. Replace the match with a deterministic `__PKV_<hex>__` token that is restored in client responses. Requires `sanitization.rehydration_key`. |
| `hash` | 2 | Stable marker. Replace the match with `[ID_HASH:<16 hex>]`; never restored. |
| `constant` | 2 | Configured text. Replace the match with the `constant` field; never restored. |
| `dictionary` | 2 | Case-preserving stand-in. Replace the match with a stand-in from a word map and restore the original in client responses. Requires `sanitization.rehydration_key`. |
| `redact` | 3 | Full redaction. Replace entire match with `[REDACTED]`. |
| `block` | 4 | Block the entire request. No content is returned. |

When multiple rules overlap, the [overlap table](#overlap-and-precedence)
decides. A dictionary hit never overrides `mask`, `redact` or `block`, even
though it shares strictness 2 with `token`, `constant` and `hash`.

The engine keeps the historical `replace` action internally. Audit, explain
and the evaluate API report all four kinds with `final_action` set to
`replace`.

---

## Evaluation Modes

| Mode | Description |
|------|-------------|
| `enforce` | Apply sanitization. Masked/redacted content is returned in `sanitized_payload`. Blocked requests return error. |
| `dry_run` | Run full detection pipeline but do not modify the payload. Results show what would have been sanitized. Useful for testing policies. |

---

## Detection Categories

| Category | Description | Typical Action |
|----------|-------------|----------------|
| `secrets` | API keys, tokens, credentials, payment card numbers | `block` / `redact` |
| `pii` | Personal information: names, emails, phone numbers | `redact` / `mask` |
| `corporate_markers` | Project codenames, internal service names | `mask` / `redact` |
| `custom` | User-defined patterns | configurable |

NER entity mapping:

| NER Entity | Detection Category |
|-----------|-------------------|
| `person` | `pii` |
| `organization` | `corporate_markers` |
