use std::path::PathBuf;
use std::{fs, io::Write};

use tempfile::NamedTempFile;

fn routing_schema_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("specs/003-llm-proxy/contracts/llm-routing.schema.yaml")
}

fn write_temp_config(content: &str) -> PathBuf {
    let mut file = NamedTempFile::new().expect("temp config should be created");
    file.write_all(content.as_bytes()).expect("temp config should be written");
    let path = file.into_temp_path().keep().expect("temp config path should persist");
    fs::canonicalize(path).expect("temp config canonicalization should succeed")
}

fn config_with_routes(routes: &str) -> String {
    format!(
        r#"
server:
  host: 127.0.0.1
  port: 8080
logging:
  level: info
  format: json
shutdown:
  drain_timeout_ms: 500
  grace_period_ms: 1000
security:
  api_keys:
    - key: env:POKROV_API_KEY
      profile: strict
llm:
  providers:
    - id: upstream
      base_url: https://upstream.example/v1
      auth:
        api_key: env:UPSTREAM_API_KEY
      enabled: true
  routes:
{routes}  defaults:
    profile_id: strict
    output_sanitization: true
"#
    )
}

/// Mirrors the published Route schema subset needed to accept or reject the
/// declared `aliases` field shape.
fn route_matches_schema(schema: &serde_yaml::Value, route: &serde_yaml::Value) -> bool {
    let route_schema = &schema["$defs"]["Route"];
    let Some(object) = route.as_mapping() else {
        return false;
    };
    let properties = &route_schema["properties"];
    if route_schema["additionalProperties"].as_bool() == Some(false)
        && object.keys().any(|key| {
            !key.as_str().is_some_and(|name| properties[name].is_mapping())
        })
    {
        return false;
    }
    if let Some(required) = route_schema["required"].as_sequence() {
        for field in required.iter().filter_map(serde_yaml::Value::as_str) {
            if !object.contains_key(field) {
                return false;
            }
        }
    }
    let aliases = &route["aliases"];
    if aliases.is_null() {
        return true;
    }
    let Some(aliases) = aliases.as_sequence() else {
        return false;
    };
    let items = &properties["aliases"]["items"];
    let min_length = items["minLength"].as_u64().unwrap_or(0);
    let max_length = items["maxLength"].as_u64().unwrap_or(u64::MAX);
    aliases.iter().all(|alias| {
        alias.as_str().is_some_and(|alias| {
            let length = alias.chars().count() as u64;
            (min_length..=max_length).contains(&length)
        })
    })
}

#[test]
fn routing_schema_declares_route_aliases() {
    let raw = fs::read_to_string(routing_schema_path()).expect("llm routing schema should exist");
    let schema: serde_yaml::Value =
        serde_yaml::from_str(&raw).expect("llm routing schema should parse");
    let route_schema = &schema["$defs"]["Route"];
    assert_eq!(route_schema["additionalProperties"].as_bool(), Some(false));
    let required: Vec<&str> = route_schema["required"]
        .as_sequence()
        .expect("Route.required must be a sequence")
        .iter()
        .filter_map(serde_yaml::Value::as_str)
        .collect();
    assert!(!required.contains(&"aliases"), "aliases must stay optional");

    let aliases = &route_schema["properties"]["aliases"];
    assert_eq!(aliases["type"].as_str(), Some("array"));
    let items = &aliases["items"];
    assert_eq!(items["type"].as_str(), Some("string"));
    assert_eq!(items["minLength"].as_u64(), Some(1));
    assert_eq!(items["maxLength"].as_u64(), Some(128));

    // The schema shape accepts exact aliases, prefix aliases and both forms
    // together on a declared Route object.
    let exact_route: serde_yaml::Value = serde_yaml::from_str(
        "model: model-a\nprovider_id: upstream\naliases: [team/model-a]\n",
    )
    .expect("exact alias route must parse");
    let prefix_route: serde_yaml::Value = serde_yaml::from_str(
        "model: \"shared-*\"\nprovider_id: upstream\naliases: [\"public/shared-*\"]\n",
    )
    .expect("prefix alias route must parse");
    let combined_route: serde_yaml::Value = serde_yaml::from_str(
        "model: \"shared-*\"\nprovider_id: upstream\naliases: [team/default, \"public/shared-*\"]\n",
    )
    .expect("combined alias route must parse");
    assert!(route_matches_schema(&schema, &exact_route));
    assert!(route_matches_schema(&schema, &prefix_route));
    assert!(route_matches_schema(&schema, &combined_route));

    let scalar_aliases: serde_yaml::Value = serde_yaml::from_str(
        "model: \"shared-*\"\nprovider_id: upstream\naliases: \"public/shared-*\"\n",
    )
    .expect("scalar alias route must parse");
    let non_string_alias: serde_yaml::Value = serde_yaml::from_str(
        "model: \"shared-*\"\nprovider_id: upstream\naliases: [123]\n",
    )
    .expect("non-string alias route must parse");
    let empty_alias: serde_yaml::Value = serde_yaml::from_str(
        "model: \"shared-*\"\nprovider_id: upstream\naliases: [\"\"]\n",
    )
    .expect("empty alias route must parse");
    let long_alias: serde_yaml::Value = serde_yaml::from_str(&format!(
        "model: \"shared-*\"\nprovider_id: upstream\naliases: [\"{}\"]\n",
        "a".repeat(129)
    ))
    .expect("overlong alias route must parse");
    let unknown_field: serde_yaml::Value = serde_yaml::from_str(
        "model: \"shared-*\"\nprovider_id: upstream\naliases: [\"public/shared-*\"]\nextra: true\n",
    )
    .expect("unknown-field route must parse");
    for (label, route) in [
        ("scalar aliases", &scalar_aliases),
        ("non-string alias", &non_string_alias),
        ("empty alias", &empty_alias),
        ("overlong alias", &long_alias),
        ("unknown route field", &unknown_field),
    ] {
        assert!(
            !route_matches_schema(&schema, route),
            "{label} must be rejected by the Route schema shape"
        );
    }

    // The real loader accepts exact aliases on exact routes and prefix aliases
    // on wildcard routes, and rejects the mismatched pairing.
    let valid = config_with_routes(
        "    - model: model-a\n      provider_id: upstream\n      aliases: [team/model-a]\n    - model: \"shared-*\"\n      provider_id: upstream\n      aliases: [\"public/shared-*\"]\n",
    );
    pokrov_config::loader::load_runtime_config(&write_temp_config(&valid))
        .expect("exact and prefix alias routes must load");

    let exact_with_prefix_alias = config_with_routes(
        "    - model: model-a\n      provider_id: upstream\n      aliases: [\"public/*\"]\n",
    );
    let error = pokrov_config::loader::load_runtime_config(&write_temp_config(
        &exact_with_prefix_alias,
    ))
    .expect_err("prefix alias on an exact route must fail validation");
    let rendered = error.to_string();
    assert!(rendered.contains("llm.routes[0].aliases[0]"), "{rendered}");
    assert!(
        rendered.contains("prefix aliases ending in '*' require a wildcard route model"),
        "{rendered}"
    );

    let wildcard_with_exact_alias = config_with_routes(
        "    - model: \"shared-*\"\n      provider_id: upstream\n      aliases: [model-a]\n",
    );
    let error = pokrov_config::loader::load_runtime_config(&write_temp_config(
        &wildcard_with_exact_alias,
    ))
    .expect_err("exact alias on a wildcard route must fail validation");
    let rendered = error.to_string();
    assert!(rendered.contains("llm.routes[0].aliases[0]"), "{rendered}");
    assert!(
        rendered.contains("wildcard routes accept only prefix aliases ending in '*'"),
        "{rendered}"
    );
}
