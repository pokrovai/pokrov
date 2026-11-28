use std::path::{Path, PathBuf};

use serde_yaml::Value;

use crate::{
    error::{ConfigError, ParseLocation, ValidationIssue},
    model::RuntimeConfig,
    validate::validate_runtime_config,
};

const DEFAULT_LLM_UPSTREAM_PATH: &str = "/chat/completions";

pub fn load_runtime_config(path: impl AsRef<Path>) -> Result<RuntimeConfig, ConfigError> {
    let path = path.as_ref();
    let path_buf = PathBuf::from(path);
    let content = std::fs::read_to_string(path)
        .map_err(|source| ConfigError::Io { path: path_buf.clone(), source })?;

    // The untyped pass detects removed provider and route keys before Serde
    // silently ignores them; field visitors cannot see unknown keys.
    let raw: Value = serde_yaml::from_str(&content)
        .map_err(|source| yaml_parse_error(&path_buf, &source))?;
    reject_guard_rejection(&raw, path)?;

    let config: RuntimeConfig = serde_yaml::from_str(&content)
        .map_err(|source| yaml_parse_error(&path_buf, &source))?;

    let mut config = config;
    apply_llm_defaults(&mut config);
    resolve_relative_observability_paths(&mut config, path);
    validate_runtime_config(&config, path)?;
    Ok(config)
}

/// Converts a YAML parser or deserializer error into a fixed diagnostic.
///
/// The original error is intentionally discarded: its `Display` and `Debug`
/// output can include document excerpts and configured values.
fn yaml_parse_error(path: &Path, source: &serde_yaml::Error) -> ConfigError {
    ConfigError::Parse {
        path: path.to_path_buf(),
        location: source.location().map(|location| ParseLocation {
            line: location.line(),
            column: location.column(),
        }),
    }
}

/// Rejects the removed `guard_rejection` key at provider and route scopes.
///
/// The key is detected by presence, so values such as `none`, arbitrary text
/// and explicit null all fail. Unrelated unknown provider and route keys keep
/// their historical forward-compatible behavior.
fn reject_guard_rejection(config: &Value, path: &Path) -> Result<(), ConfigError> {
    let Some(llm) = config.get("llm").and_then(Value::as_mapping) else {
        return Ok(());
    };

    let mut issues = Vec::new();
    for (entries_key, path_prefix) in [("providers", "llm.providers"), ("routes", "llm.routes")] {
        let Some(entries) = llm.get(entries_key).and_then(Value::as_sequence) else {
            continue;
        };
        for (idx, entry) in entries.iter().enumerate() {
            if entry
                .as_mapping()
                .is_some_and(|mapping| mapping.contains_key("guard_rejection"))
            {
                issues.push(ValidationIssue::new(
                    format!("{path_prefix}[{idx}].guard_rejection"),
                    "is not configurable",
                ));
            }
        }
    }

    if issues.is_empty() {
        Ok(())
    } else {
        Err(ConfigError::Validation { path: path.to_path_buf(), issues })
    }
}

fn apply_llm_defaults(config: &mut RuntimeConfig) {
    let Some(llm) = config.llm.as_mut() else {
        return;
    };

    for provider in &mut llm.providers {
        if provider.upstream_path.is_none() {
            provider.upstream_path = Some(DEFAULT_LLM_UPSTREAM_PATH.to_string());
        }
    }
}

fn resolve_relative_observability_paths(config: &mut RuntimeConfig, config_path: &Path) {
    let output_path = Path::new(&config.observability.llm_payload_trace.output_path);
    if output_path.is_absolute() {
        return;
    }

    let base_dir = config_path.parent().unwrap_or_else(|| Path::new("."));
    let resolved = base_dir.join(output_path);
    config.observability.llm_payload_trace.output_path = resolved.to_string_lossy().to_string();
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::load_runtime_config;

    #[test]
    fn rejects_duplicate_provider_auth_header_keys_at_yaml_load() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be monotonic for test id")
            .as_nanos();
        let config_path = std::env::temp_dir().join(format!(
            "pokrov-config-loader-duplicate-headers-{unique}.yaml"
        ));
        let config = r#"
server:
  host: 127.0.0.1
  port: 8080
logging:
  level: info
  format: json
shutdown:
  drain_timeout_ms: 5000
  grace_period_ms: 10000
security:
  api_keys: []
sanitization:
  enabled: false
llm:
  providers:
    - id: openai
      base_url: https://api.openai.com/v1
      auth:
        headers:
          x-api-key: env:OPENAI_API_KEY
          x-api-key: env:OPENAI_API_KEY
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: openai
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
"#;
        fs::write(&config_path, config).expect("temp config file must be written");

        let error = load_runtime_config(&config_path)
            .expect_err("duplicate provider auth header keys must fail YAML loading");
        assert!(
            error.to_string().contains("invalid YAML configuration"),
            "unexpected error: {error}"
        );
        assert!(
            !error.to_string().contains("duplicate provider auth header key"),
            "parser detail must not be exposed: {error}"
        );

        let _ = fs::remove_file(config_path);
    }

    #[test]
    fn resolves_relative_llm_payload_trace_output_path_against_config_directory() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be monotonic for test id")
            .as_nanos();
        let temp_root = std::env::temp_dir().join(format!("pokrov-config-loader-{unique}"));
        let config_dir = temp_root.join("nested");
        fs::create_dir_all(&config_dir).expect("temp config directory must be created");
        let config_path = config_dir.join("runtime.yaml");

        let config = r#"
server:
  host: 127.0.0.1
  port: 8080
logging:
  level: info
  format: json
shutdown:
  drain_timeout_ms: 5000
  grace_period_ms: 10000
observability:
  llm_payload_trace:
    enabled: false
    output_path: ./tmp/pokrov-llm-payload-trace.ndjson
security:
  api_keys:
    - key: env:POKROV_API_KEY
      profile: strict
sanitization:
  enabled: false
rate_limit:
  enabled: false
"#;
        fs::write(&config_path, config).expect("temp config file must be written");

        let loaded = load_runtime_config(&config_path).expect("config should load");
        let expected = config_dir.join("./tmp/pokrov-llm-payload-trace.ndjson");
        assert_eq!(
            loaded.observability.llm_payload_trace.output_path,
            expected.to_string_lossy().to_string()
        );

        let _ = fs::remove_dir_all(temp_root);
    }
}
