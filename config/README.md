# Pokrov Runtime Config

`pokrov.example.yaml` describes the v1 runtime bootstrap configuration, including
sanitization profiles for `POST /v1/sanitize/evaluate` and LLM routing for
`POST /v1/chat/completions`, plus MCP mediation for `POST /v1/mcp/tool-call`.

## Required Sections

- `server.host`, `server.port`
- `logging.level`, `logging.format=json`
- `observability.llm_payload_trace` (optional, debug-only)
- `shutdown.drain_timeout_ms`, `shutdown.grace_period_ms`
- `security.api_keys[*].key` and `security.api_keys[*].profile`
- `auth.upstream_auth_mode`
- `identity.resolution_order`
- `rate_limit.enabled`, `rate_limit.default_profile`, `rate_limit.profiles`
- `sanitization.enabled`, `sanitization.default_profile`, `sanitization.profiles`
- `llm.providers`, `llm.routes`, `llm.defaults` (required when LLM proxy path is enabled)
- `mcp.defaults`, `mcp.servers` (required when MCP mediation path is enabled)

Secrets must be provided only as references (`env:NAME` or `file:/path`).
`security.fail_on_unresolved_api_keys` is optional (default `false`) and enables
fail-fast startup when at least one configured key reference cannot be resolved.
`security.fail_on_unresolved_provider_keys` is optional (default `false`) and enables
fail-fast startup when at least one LLM provider auth reference cannot be resolved.
`auth.upstream_auth_mode` supports `static` and `passthrough`:
- `static`: provider credentials are loaded from runtime config references.
- `passthrough`: provider credentials are read from request `Authorization` header,
  while gateway access is validated independently via `X-Pokrov-Api-Key` or bearer token.

`observability.llm_payload_trace` is an opt-in debug mechanism for tracing sanitized
payloads sent to upstream LLM providers:
- `enabled=false` by default.
- Requires runtime build feature `llm_payload_trace`.
- Refuses startup in release builds when enabled.
- Writes newline-delimited JSON records to `output_path`.

WARNING:
- This feature records exact outbound payload bodies.
- Use only in local/dev debugging with synthetic data.
- Keep it disabled for production and shared staging environments.
- Do not build production binaries with `--features llm_payload_trace`.

`identity.resolution_order` defines deterministic identity extraction priority with:
- `gateway_auth_subject`
- `x_pokrov_client_id`
- `ingress_identity`

## Policy Profiles

- `minimal`: low-friction profile with `mask` defaults for secrets.
- `strict`: enforcement-first profile with `block`/`redact` defaults.
- `custom`: user-tunable profile with optional custom regex rules.

## Rate-Limit Profiles

- `rate_limit.enabled=true` enables deterministic dual-bucket checks before upstream forwarding.
- `requests_per_minute` limits request admission per API key/profile.
- `token_units_per_minute` limits token-like budget from sanitized payload estimation.
- `burst_multiplier` scales both limits in range `1.0..=5.0`.
- `enforcement_mode` supports:
  - `enforce`: over-budget requests return `429 rate_limit_exceeded`.
  - `dry_run`: over-budget events are recorded in telemetry but request is still allowed.

### Custom Rule Constraints

- `id` must be non-empty and unique inside a profile.
- `pattern` must compile as a regular expression.
- `action=replace` requires a `replacement` template.
- Empty matches are rejected unless `allow_empty_matches=true`.

### Deterministic Recognizer Constraints

- `deterministic_recognizers[*].id` must be non-empty and unique inside a profile.
- `deterministic_recognizers[*].patterns[*].id` must be unique inside a recognizer.
- `deterministic_recognizers[*].patterns[*].expression` must compile as a regular expression.
- `allowlist_exact` and `denylist_exact` entries must be non-empty exact-match values.
- `context.window` must be greater than zero when context is configured.

### NER Throughput Guard

- `ner.skip_llm_tools_and_system=true` (default) excludes LLM `tools` payloads and
  `system` message content from NER candidate collection to avoid inference timeouts
  on large schemas/prompts.

## Local Run

For the local zai-gate setup, create `env/pokrov.local.yaml` (gitignored) from
`config/pokrov.example.yaml`, then run `./scripts/run-pokrov-local.sh`. Pass an
alternate config path as the first argument; a relative path is resolved
against your current working directory, while the default config is looked up
in the repository root.

```bash
export POKROV_API_KEY='dev-bootstrap-key'
cargo run -p pokrov-runtime -- --config ./config/pokrov.example.yaml
```

Probe check:

```bash
curl -sS http://127.0.0.1:8080/health
curl -sS -i http://127.0.0.1:8080/ready
```

Evaluate check:

```bash
curl -sS -X POST http://127.0.0.1:8080/v1/sanitize/evaluate \
  -H "Authorization: Bearer $POKROV_API_KEY" \
  -H 'Content-Type: application/json' \
  -d '{
    "profile_id": "strict",
    "mode": "enforce",
    "payload": {
      "messages": [
        {"role": "user", "content": "token sk-test-12345678"}
      ]
    }
  }'
```

LLM proxy check:

```bash
curl -sS -X POST http://127.0.0.1:8080/v1/chat/completions \
  -H "Authorization: Bearer $POKROV_API_KEY" \
  -H 'Content-Type: application/json' \
  -d '{
    "model": "gpt-4o-mini",
    "stream": false,
    "messages": [{"role": "user", "content": "hello"}]
  }' | jq
```

### macOS LaunchAgent service (no root)

On macOS, `scripts/pokrov-service.sh` installs Pokrov as a per-user LaunchAgent
that starts at login and restarts after a crash. No `sudo` is required.

```bash
./scripts/pokrov-service.sh install              # default env/pokrov.local.yaml
./scripts/pokrov-service.sh install ./my.yaml    # relative to the current directory
./scripts/pokrov-service.sh status
./scripts/pokrov-service.sh start
./scripts/pokrov-service.sh restart
./scripts/pokrov-service.sh logs -f
./scripts/pokrov-service.sh stop
./scripts/pokrov-service.sh uninstall
```

`install` builds `pokrov-runtime` in release mode with the `ner` feature
(override with `POKROV_SERVICE_FEATURES`; set it to an empty value to omit
`--features`), stops a foreground runtime started by `run-pokrov-local.sh` for
the same config, and copies the binary to
`~/Library/Application Support/Pokrov/pokrov-runtime`. The LaunchAgent is
`~/Library/LaunchAgents/ai.pokrov.runtime.plist`; logs go to
`~/Library/Logs/Pokrov/pokrov-runtime.out.log` and
`~/Library/Logs/Pokrov/pokrov-runtime.err.log`.

Prebuilt runtime installs need no cargo or Rust toolchain. Install the
`pokrov-runtime` binary from a GitHub Release instead:

```bash
tag=vX.Y.Z
arch=$(uname -m)
gh release download "$tag" --repo pokrovai/pokrov --pattern "pokrov-${tag}-macos-${arch}.tar.gz*"
shasum -a 256 -c "pokrov-${tag}-macos-${arch}.tar.gz.sha256"
./scripts/pokrov-service.sh install --archive "pokrov-${tag}-macos-${arch}.tar.gz" env/pokrov.local.yaml
```

Install directly from a release URL, with SHA-256 verification:

```bash
tag=vX.Y.Z
arch=$(uname -m)
asset="pokrov-${tag}-macos-${arch}.tar.gz"
gh release download "$tag" --repo pokrovai/pokrov --pattern "${asset}.sha256"
sha=$(awk '{print $1}' "${asset}.sha256")
./scripts/pokrov-service.sh install \
  --url "https://github.com/pokrovai/pokrov/releases/download/${tag}/${asset}" \
  --sha256 "$sha"
```

Install an existing executable:

```bash
./scripts/pokrov-service.sh install --binary ./pokrov-runtime
```

`--binary`, `--archive`, and `--url` are mutually exclusive. `--archive` accepts
a `.tar.gz` or `.zip`; `--url` must point to one of those over HTTPS. `--sha256`
is valid only with `--archive` or `--url`, and a mismatch aborts the install.
The config remains local and required: a prebuilt install resolves the supplied
or default config path and never copies or replaces it. A `pokrov.example.yaml`
inside the release archive is ignored. The installer strips
`com.apple.quarantine` from the installed binary copy. Without install options,
`install` still builds `pokrov-runtime` from source.

The agent runs with the repository root as its working directory, so relative
`file:` references and NER model paths in the config resolve from there. The
config file is referenced in place and is never copied or modified.

launchd starts the runtime directly, not through your shell, so variables
exported in the terminal do not reach the service, and `env:` references that
depend on them fail to resolve at startup. Keep using `file:` references for
secrets, or install with `--env-file`, which installs a small wrapper
(`~/Library/Application Support/Pokrov/pokrov-runtime-wrapper`, mode 700) that
sources a local shell file with `set -a` and then execs the runtime. Only the
env file path is written to the plist; values never are. `--env-file` works
with source and prebuilt installs.

Put the env file under the gitignored `env/` directory and restrict it to your
user; `config/pokrov.service.env.example` shows the shape with non-secret
placeholders:

```bash
cat > env/pokrov.service.env <<'EOF'
HTTPS_PROXY=http://user:pass@proxy.example:3128
NO_PROXY=.corp.internal,api.example.com,10.0.0.0/8,192.168.1.2
EOF
chmod 600 env/pokrov.service.env
./scripts/pokrov-service.sh install --env-file env/pokrov.service.env env/pokrov.local.yaml
```

The file is trusted local shell input, so `export KEY=VALUE` lines are
allowed. It is referenced in place, like the config, and is never copied. A
relative `--env-file` path is resolved from the current directory at install
time and stored as an absolute path. `install` warns (but continues) when the
file is readable or writable by group or others. Restart the service after
changing the file:

```bash
./scripts/pokrov-service.sh restart
```

`start`, `stop`, and `restart` control the agent, `status` reports the launchd
state, and `logs [-f] [-n N]` tails both logs (50 lines by default).
`uninstall` removes the LaunchAgent, the installed binary, and the env-file
wrapper; the config, env file, and logs stay. Run `help` for the full command
list.

### macOS menu bar icon (optional)

`scripts/pokrov-tray.sh` installs an optional menu bar icon that polls the
service health endpoint and offers start, stop, and restart controls. It needs
no `sudo` and no extra Rust dependencies. By default it compiles a small
Objective-C AppKit helper with `/usr/bin/clang` from
`macos/PokrovMenuBar/PokrovMenuBar.m`; prebuilt app bundles from GitHub Releases
need no compiler.

Source-build install:

```bash
./scripts/pokrov-tray.sh install
./scripts/pokrov-tray.sh install http://127.0.0.1:18080/health
./scripts/pokrov-tray.sh status
./scripts/pokrov-tray.sh logs -f
./scripts/pokrov-tray.sh uninstall
```

GitHub Release install (no clang or Xcode on the target Mac):

```bash
tag=vX.Y.Z
arch=$(uname -m)
gh release download "$tag" --repo pokrovai/pokrov --pattern "pokrov-menu-bar-${tag}-macos-${arch}.zip*"
shasum -a 256 -c "pokrov-menu-bar-${tag}-macos-${arch}.zip.sha256"
./scripts/pokrov-tray.sh install --archive "pokrov-menu-bar-${tag}-macos-${arch}.zip"
```

Install directly from a release URL, with SHA-256 verification:

```bash
tag=vX.Y.Z
arch=$(uname -m)
asset="pokrov-menu-bar-${tag}-macos-${arch}.zip"
gh release download "$tag" --repo pokrovai/pokrov --pattern "${asset}.sha256"
sha=$(awk '{print $1}' "${asset}.sha256")
./scripts/pokrov-tray.sh install \
  --url "https://github.com/pokrovai/pokrov/releases/download/${tag}/${asset}" \
  --sha256 "$sha"
```

Install an existing app bundle or executable:

```bash
./scripts/pokrov-tray.sh install --app /Applications/PokrovMenuBar.app
./scripts/pokrov-tray.sh install --binary ./PokrovMenuBar
```

`--app`, `--binary`, `--archive`, and `--url` are mutually exclusive. `--app`
keeps the bundle's own `Info.plist`; `--binary` wraps the executable in a fresh
bundle using `macos/PokrovMenuBar/Info.plist`. `--sha256` is valid only with
`--archive` or `--url`, and a mismatch aborts the install. Prebuilt installs
need no clang/Xcode; `install` strips `com.apple.quarantine` from the staged app
so launchd can start it. Release bundles are ad-hoc signed, not notarized.

The icon is green when `GET <health-url>` returns HTTP 200, orange for any other
HTTP status, and red when the service is unreachable. The menu opens the health
URL, starts/stops/restarts the `ai.pokrov.runtime` service, opens
`~/Library/Logs/Pokrov`, and quits the helper without relaunching it.

The default health URL is derived from the installed service plist and its
config (`server.port`, fallback `18080`); override it with the `install`
argument or `POKROV_TRAY_URL`. The app is installed at
`~/Library/Application Support/Pokrov/PokrovMenuBar.app` and the LaunchAgent at
`~/Library/LaunchAgents/ai.pokrov.menubar.plist`. Logs go to
`~/Library/Logs/Pokrov/menubar.out.log` and `menubar.err.log`. `uninstall`
removes the app and LaunchAgent and keeps the logs.

## LLM Routing Section

- `llm.providers[*].id` must be unique and referenced by `llm.routes[*].provider_id`.
- `llm.providers[*].profile_id` (optional) sets provider-level profile fallback.
- Provider secrets must use `env:` or `file:` references in `llm.providers[*].auth.api_key`.
- Native Codex routes (`codex_passthrough: true`) accept one enabled static claim
  and one enabled passthrough claim per client-facing model key or wildcard
  pattern; same-mode duplicates and ordinary/native collisions fail validation.
  A request carrying any `Chatgpt-Account-Id` header value selects the
  passthrough claim and any other request selects the static claim, with no
  fallback between modes, slots or providers. A gateway key plus an OAuth
  `Authorization: Bearer` without an account header selects the static claim
  and ignores the Bearer. See "Codex native Responses passthrough" in
  `docs/configuration.md`.
- `llm.providers[*].auth.headers` adds static headers to every upstream request;
  values must be `env:` or `file:` references, and reserved/hop-by-hop header
  names (including `authorization`, `proxy-authorization`, and
  `proxy-authenticate`) are rejected. Duplicate exact keys fail YAML parsing;
  case-insensitive duplicates fail validation.
- Only enabled providers and enabled routes are loaded into the runtime route
  table. Routes from providers whose configured credential/header references
  cannot be resolved (or whose resolved headers are invalid) remain selectable
  but return `503 upstream_unavailable`; they never fall back to a broader
  wildcard or another provider. No configured credential keeps a provider
  eligible under the normal auth-mode rules.
- `llm.routes[*].model` accepts an opt-in trailing-`*` prefix wildcard (`zai/*`, `gpt-*`,
  or bare `*`). Exact routes accept only exact `aliases`; wildcard routes accept only
  single-trailing-`*` prefix aliases (for example `model: "gpt-*"` with
  `aliases: ["pool/gpt-*"]`), which share the wildcard prefix namespace with `model`
  patterns. A prefix alias forwards the route's configured model prefix plus the client
  suffix after the alias prefix (`pool/gpt-6.2-sol` becomes `gpt-6.2-sol`). Exact routes
  win, the longest matching prefix wins across model wildcards and prefix aliases, and
  `/v1/models` lists only usable exact/alias routes; wildcard routes and prefix aliases
  are not listed. Risk R5: `aliases: ["pool/*"]` on a bare `*` route exposes every
  upstream model under `pool/`, the same exposure as bare `*`.
- Wildcard matches forward the trimmed, case-preserved requested model only when
  input policy leaves the `/model` field unchanged. A policy transform of
  `/model` fails the request with `403 policy_blocked` before any upstream call;
  wildcard logs/audit use the configured pattern rather than the client model.
- Upstream redirects are disabled: `base_url` + `upstream_path` must be the final
  endpoint, and any 3xx (with or without `Location`) returns `502 upstream_error`
  without following, retrying, or relaying redirect content.
- Readiness requires at least one enabled exact/alias/wildcard route with a
  usable provider.
- `llm.defaults.profile_id` controls fallback profile selection when payload metadata
  does not specify a valid profile.
- Effective LLM profile precedence is: request `metadata.profile` -> provider `profile_id` ->
  gateway/API key profile binding -> `llm.defaults.profile_id`. Native Codex routes
  (`/backend-api/codex/responses[/compact]`) are server-side only: `metadata.profile` is
  ignored and left in the payload, and the profile resolves from provider `profile_id` ->
  gateway/API key profile binding -> `llm.defaults.profile_id`.
- `llm.routes[*].output_sanitization` overrides `llm.defaults.output_sanitization`
  per model route.
- `llm.defaults.stream_sanitization_max_buffer_bytes` limits buffered SSE body size
  when stream output sanitization is enabled (default `1048576` bytes).
- Known v1 limitation: sanitized stream responses are buffered up to this limit before
  forwarding to the client; oversized streams fail with upstream error.

## MCP Mediation Section

- `mcp.servers[*].id` must be unique and only enabled servers are routable.
- `mcp.servers[*].endpoint` must be a valid `http/https` URL and unique across enabled servers.
- `mcp.servers[*].blocked_tools` takes precedence over `allowed_tools`.
- `mcp.servers[*].tools` contains per-tool policy:
  - `enabled=false` blocks the tool before upstream execution.
  - `argument_schema` (optional) enables deterministic schema-stage checks.
  - `argument_constraints` applies required/forbidden keys, depth, string length, and path prefixes.
  - `output_sanitization` overrides the global MCP default per tool.
- `mcp.defaults.profile_id` controls profile fallback when request metadata omits `profile`.
- `mcp.defaults.upstream_timeout_ms` applies per mediated tool call.
