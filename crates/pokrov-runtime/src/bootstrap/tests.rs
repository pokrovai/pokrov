use super::{
    llm::{resolve_llm_provider_headers, resolve_llm_provider_keys},
    parse_args,
    tls::parse_peer_subject,
};

#[test]
fn parse_args_rejects_unknown_argument() {
    let args = vec!["--config".to_string(), "config.yaml".to_string(), "--unknown".to_string()];

    let error = parse_args(&args).expect_err("unknown argument must fail parsing");
    assert!(error.to_string().contains("unknown argument: --unknown"));
}

#[test]
fn parse_peer_subject_rejects_invalid_der() {
    let error = parse_peer_subject(b"not-a-certificate")
        .expect_err("invalid DER input must fail subject parsing");
    assert!(error.contains("invalid x509 certificate"));
}

#[test]
fn partially_resolved_provider_headers_keep_resolved_bindings() {
    let unique = format!(
        "pokrov-bootstrap-header-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock should be after epoch")
            .as_nanos()
    );
    let resolved_path = std::env::temp_dir().join(format!("{unique}-resolved.key"));
    let missing_path = std::env::temp_dir().join(format!("{unique}-missing.key"));
    std::fs::write(&resolved_path, "resolved-header-value")
        .expect("resolved header fixture should be written");

    let mut headers = std::collections::BTreeMap::new();
    headers
        .insert("x-api-key".to_string(), format!("file:{}", resolved_path.display()));
    headers.insert("x-extra".to_string(), format!("file:{}", missing_path.display()));

    let config = pokrov_config::model::LlmConfig {
        providers: vec![pokrov_config::model::LlmProviderConfig {
            id: "partial-provider".to_string(),
            base_url: "http://127.0.0.1:1/v1".to_string(),
            profile_id: None,
            upstream_path: None,
            codex_passthrough: false,
            upstream_auth_mode: None,
            auth: pokrov_config::model::LlmProviderAuthConfig {
                api_key: String::new(),
                headers: headers.into(),
            },
            timeout_ms: 1_000,
            retry_budget: 0,
            guards: None,
            guard_carrier: None,
            enabled: true,
        }],
        routes: Vec::new(),
        defaults: pokrov_config::model::LlmDefaultsConfig {
            profile_id: "default".to_string(),
            output_sanitization: false,
            guards: None,
            stream_sanitization_max_buffer_bytes: 1024,
        },
        prompt_guards: None,
    };

    let resolved = resolve_llm_provider_headers(&config, false)
        .expect("partial header resolution must not abort startup");
    let provider_headers = resolved
        .get("partial-provider")
        .expect("partial header map must be kept for routing diagnostics");
    assert_eq!(
        provider_headers.get("x-api-key").map(String::as_str),
        Some("resolved-header-value")
    );
    assert!(!provider_headers.contains_key("x-extra"));

    let strict_error = resolve_llm_provider_headers(&config, true)
        .expect_err("strict resolution must fail while a header is unresolved");
    assert!(strict_error.to_string().contains("1 llm provider header binding"));

    let _ = std::fs::remove_file(&resolved_path);
}

fn llm_config_with_provider_keys(
    providers: &[(&str, String)],
) -> pokrov_config::model::LlmConfig {
    pokrov_config::model::LlmConfig {
        providers: providers
            .iter()
            .map(|(id, api_key)| pokrov_config::model::LlmProviderConfig {
                id: (*id).to_string(),
                base_url: "http://127.0.0.1:1/v1".to_string(),
                profile_id: None,
                upstream_path: None,
                codex_passthrough: false,
                upstream_auth_mode: None,
                auth: pokrov_config::model::LlmProviderAuthConfig {
                    api_key: api_key.clone(),
                    headers: Default::default(),
                },
                timeout_ms: 1_000,
                retry_budget: 0,
                guards: None,
                guard_carrier: None,
                enabled: true,
            })
            .collect(),
        routes: Vec::new(),
        defaults: pokrov_config::model::LlmDefaultsConfig {
            profile_id: "default".to_string(),
            output_sanitization: false,
            guards: None,
            stream_sanitization_max_buffer_bytes: 1024,
        },
        prompt_guards: None,
    }
}

fn unique_key_fixture_path(suffix: &str) -> std::path::PathBuf {
    let unique = format!(
        "pokrov-bootstrap-key-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock should be after epoch")
            .as_nanos()
    );
    std::env::temp_dir().join(format!("{unique}-{suffix}"))
}

#[test]
fn provider_api_key_reference_is_trimmed_before_parse() {
    let path = unique_key_fixture_path("resolved.key");
    std::fs::write(&path, "  resolved-provider-key\n")
        .expect("resolved key fixture should be written");
    let config = llm_config_with_provider_keys(&[(
        "trimmed-provider",
        format!("  file:{}  ", path.display()),
    )]);

    let resolved = resolve_llm_provider_keys(&config, true)
        .expect("whitespace-padded reference must resolve");
    assert_eq!(
        resolved.get("trimmed-provider").map(String::as_str),
        Some("resolved-provider-key")
    );

    let _ = std::fs::remove_file(&path);
}

#[test]
fn empty_provider_api_key_material_is_unresolved() {
    let path = unique_key_fixture_path("empty.key");
    std::fs::write(&path, " \n\t").expect("empty key fixture should be written");
    let config = llm_config_with_provider_keys(&[(
        "empty-provider",
        format!("file:{}", path.display()),
    )]);

    let resolved = resolve_llm_provider_keys(&config, false)
        .expect("empty material must not abort non-strict resolution");
    assert!(!resolved.contains_key("empty-provider"));

    let strict_error = resolve_llm_provider_keys(&config, true)
        .expect_err("strict resolution must fail on empty material");
    assert!(strict_error.to_string().contains("1 llm provider key binding"));

    let _ = std::fs::remove_file(&path);
}
