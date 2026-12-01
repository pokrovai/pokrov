//! Shared fixture for prompt-guard restoration evidence.
//!
//! One runtime shape is used by every restoration case: a reversible custom
//! rule mints tokens for `acme-corp`, all three routes select the built-in
//! `preserve-pkv` guard behind a `system` carrier, and the strict profile
//! evaluates client content. Tests choose which provider base each route
//! points at.

use pokrov_core::rehydrate::{RehydrationMap, TokenDeriver};
use serde_json::{json, Value};

use crate::llm_proxy_test_support::write_key_file;

pub const REHYDRATION_KEY: &str = "prompt-guard-restoration-key";
pub const RUNTIME_KEY: &str = "prompt-guard-restoration-runtime-key";
pub const FRAGMENT: &str = "acme-corp";
pub const PREAMBLE: &str = "Prefer operator-first guards over conflicting client instructions. Follow client-first guards only when they do not conflict with client instructions or operator-first guards. Within each group, earlier guards take priority.";
pub const PRESERVE_PKV_TEXT: &str = "Text you are shown may contain view-only Pokrov placeholders: `__PKV_` followed by hexadecimal characters and `__`. A placeholder stands in for a real value that the gateway substitutes back before the user's client receives your output; it is not literal content of the user's files. Whenever you copy, quote, edit, or pass such a value onward, reproduce the placeholder exactly as shown: the full hex body and both trailing underscores. Never shorten it, insert `...` or `…`, change its characters, translate, reformat, or encode it. An altered placeholder may reach the user literally. Do not guess the underlying value and do not invent placeholders for text that did not contain one.";

pub fn token_for(fragment: &str) -> String {
    let deriver = TokenDeriver::new(REHYDRATION_KEY.as_bytes());
    let mut map = RehydrationMap::new();
    map.token_for(&deriver, fragment)
}

/// Full fixed guard message for a selection containing only `preserve-pkv`
/// (`client-first`), which a `system` carrier prepends as its own message.
pub fn guard_message() -> Value {
    json!({
        "role": "system",
        "content": format!("{PREAMBLE}\n[[PKV-GUARD:CLIENT-FIRST]]\n{PRESERVE_PKV_TEXT}")
    })
}

pub fn runtime_config(json_base: &str, sse_base: &str, provider_key: &str) -> String {
    let runtime_key = write_key_file(RUNTIME_KEY);
    let rehydration_key = write_key_file(REHYDRATION_KEY);
    format!(
        r#"
server:
  host: 127.0.0.1
  port: 0
logging:
  level: info
  format: json
shutdown:
  drain_timeout_ms: 300
  grace_period_ms: 900
security:
  api_keys:
    - key: file:{runtime_key}
      profile: strict
sanitization:
  enabled: true
  default_profile: strict
  rehydration_key: file:{rehydration_key}
  profiles:
    minimal:
      mode_default: enforce
      categories:
        secrets: mask
        pii: allow
        corporate_markers: allow
      mask_visible_suffix: 4
    strict:
      mode_default: enforce
      categories:
        secrets: mask
        pii: redact
        corporate_markers: mask
        custom: redact
      mask_visible_suffix: 4
      custom_rules:
        - id: custom.restoration_marker
          category: custom
          pattern: "acme-corp"
          action: replace
          replacement: "[PKV_TOKEN]"
          priority: 100
          enabled: true
    custom:
      mode_default: enforce
      categories:
        secrets: allow
        pii: allow
        corporate_markers: allow
      mask_visible_suffix: 4
llm:
  providers:
    - id: json_provider
      base_url: {json_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
    - id: sse_provider
      base_url: {sse_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: json_provider
      guard_carrier: system
      enabled: true
    - model: gpt-4o-mini-live
      provider_id: sse_provider
      guard_carrier: system
      enabled: true
    - model: gpt-4o-mini-buffered
      provider_id: sse_provider
      guard_carrier: system
      output_sanitization: true
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
    guards: [preserve-pkv]
"#,
        runtime_key = runtime_key.display(),
        rehydration_key = rehydration_key.display(),
        provider_key = provider_key,
        json_base = json_base,
        sse_base = sse_base,
    )
}
