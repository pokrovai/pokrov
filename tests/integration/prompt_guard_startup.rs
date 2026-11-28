use std::time::Duration;

use pokrov_runtime::bootstrap::BootstrapError;
use reqwest::StatusCode;
use tokio::net::TcpStream;

use crate::{
    llm_proxy_test_support::{
        captured_logs, ensure_global_log_capture_installed, install_global_log_capture,
        start_mock_provider, write_runtime_config, MockProviderMode,
    },
    prompt_guard_startup_test_support::{
        assert_startup_rejected, definition_yaml, enable_strict_ner, failure_cases, rule_yaml,
        runtime_config, start_provider, test_client, StartupCase,
    },
};

#[tokio::test]
async fn prompt_guard_startup_checks_all_profiles_and_static_material() {
    let provider = start_provider().await;
    for case in failure_cases() {
        assert_startup_rejected(&case, &provider).await;
    }
    provider.shutdown().await;
}

#[tokio::test]
async fn prompt_guard_startup_checks_all_profiles_and_static_material_clean_positive() {
    let provider = start_provider().await;
    let case = StartupCase {
        name: "clean material",
        strict_custom_rules: String::new(),
        custom_custom_rules: String::new(),
        definitions: Some(
            definition_yaml("guard-a", "operator-first", "Follow the approved operator guidance.")
                + &definition_yaml("guard-b", "client-first", "Keep client wording unchanged."),
        ),
        route_guards: "[guard-a, preserve-pkv, guard-b]",
        carrier: "system",
        sentinels: Vec::new(),
        max_hits_per_request: 4096,
        sanitization_enabled: true,
    };
    let config_path = write_runtime_config(&runtime_config(&case, &provider.base_url));
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = test_client();

    let ready = client
        .get(format!("{}/ready", handle.base_url()))
        .send()
        .await
        .expect("ready probe should complete");
    assert_eq!(ready.status(), StatusCode::OK);
    assert_eq!(provider.request_count(), 0);

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn prompt_guard_startup_checks_all_profiles_and_static_material_no_preflight_control() {
    let provider = start_provider().await;
    let case = StartupCase {
        name: "guard-free control",
        strict_custom_rules: rule_yaml("custom.unused_probe", "GUARD-FREE-SENTINEL", "block"),
        custom_custom_rules: String::new(),
        definitions: None,
        route_guards: "[]",
        carrier: "none",
        sentinels: vec!["GUARD-FREE-SENTINEL"],
        max_hits_per_request: 4096,
        sanitization_enabled: true,
    };
    let config_path = write_runtime_config(&runtime_config(&case, &provider.base_url));
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("guard-free configuration should start");

    let client = test_client();
    let ready = client
        .get(format!("{}/ready", handle.base_url()))
        .send()
        .await
        .expect("ready probe should complete");
    assert_eq!(ready.status(), StatusCode::OK);
    assert_eq!(provider.request_count(), 0);

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn prompt_guard_startup_checks_all_profiles_and_static_material_role_only_policy_is_not_material() {
    let provider = start_provider().await;
    let case = StartupCase {
        name: "role-only policy hit",
        strict_custom_rules: rule_yaml("custom.role_probe", "^system$", "block"),
        custom_custom_rules: String::new(),
        definitions: Some(definition_yaml(
            "guard-a",
            "operator-first",
            "clean operator material",
        )),
        route_guards: "[guard-a]",
        carrier: "system",
        sentinels: Vec::new(),
        max_hits_per_request: 4096,
        sanitization_enabled: true,
    };
    let config_path = write_runtime_config(&runtime_config(&case, &provider.base_url));
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("role-only policy hits must not reject operator material");

    let client = test_client();
    let ready = client
        .get(format!("{}/ready", handle.base_url()))
        .send()
        .await
        .expect("ready probe should complete");
    assert_eq!(ready.status(), StatusCode::OK);
    assert_eq!(provider.request_count(), 0);

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn prompt_guard_startup_checks_all_profiles_and_static_material_ner_skip() {
    let provider = start_provider().await;
    let case = StartupCase {
        name: "configured ner skip",
        strict_custom_rules: String::new(),
        custom_custom_rules: String::new(),
        definitions: Some(definition_yaml(
            "guard-a",
            "operator-first",
            "Contact Alice Johnson about the release.",
        )),
        route_guards: "[guard-a]",
        carrier: "system",
        sentinels: Vec::new(),
        max_hits_per_request: 4096,
        sanitization_enabled: true,
    };
    let config = enable_strict_ner(runtime_config(&case, &provider.base_url), 80);
    let config_path = write_runtime_config(&config);
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("system-role NER skip must keep approved material admissible");

    let client = test_client();
    let ready = client
        .get(format!("{}/ready", handle.base_url()))
        .send()
        .await
        .expect("ready probe should complete");
    assert_eq!(ready.status(), StatusCode::OK);
    assert_eq!(provider.request_count(), 0);

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

#[tokio::test]
async fn prompt_guard_startup_checks_all_profiles_and_static_material_degraded_evaluation() {
    let logs = install_global_log_capture();
    let provider = start_mock_provider(MockProviderMode::Json {
        status: 200,
        body: serde_json::json!({"choices": [{"message": {"role": "assistant", "content": "ok"}}]}),
    })
    .await;
    let case = StartupCase {
        name: "degraded evaluation",
        strict_custom_rules: String::new(),
        custom_custom_rules: String::new(),
        definitions: Some(definition_yaml(
            "guard-a",
            "operator-first",
            "Contact Alice Johnson about the release.",
        )),
        route_guards: "[guard-a]",
        carrier: "developer",
        sentinels: Vec::new(),
        max_hits_per_request: 4096,
        sanitization_enabled: true,
    };
    let config = enable_strict_ner(runtime_config(&case, &provider.base_url), 0);
    let config_path = write_runtime_config(&config);
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("spawn helper should return after startup resolution");
    let captured = captured_logs(&logs);
    let ner_active = captured.contains("NerEngine initialized");
    assert!(
        !captured.contains("NER batch inference failed"),
        "startup approval must not log NER failure details"
    );

    let startup = handle.shutdown().await;
    if ner_active {
        let error = startup.expect_err("degraded NER material must fail startup");
        assert!(matches!(error, BootstrapError::LlmProxy(_)));
        let rendered = format!("{error}");
        assert!(rendered.contains("operator instruction failed policy validation"));
        assert!(!rendered.contains("NER"), "startup error must not expose detector details");
    } else {
        // Without the runtime NER feature the engine is absent, so this case
        // has no degraded execution to exercise.
        startup.expect("guard material should be admissible without NER");
    }
    assert_eq!(provider.request_count(), 0);

    provider.shutdown().await;
}

fn reserve_loopback_port() -> u16 {
    let listener =
        std::net::TcpListener::bind("127.0.0.1:0").expect("reserved listener should bind");
    let port = listener.local_addr().expect("reserved address").port();
    drop(listener);
    port
}

async fn assert_not_listening(port: u16) {
    let attempt =
        tokio::time::timeout(Duration::from_millis(500), TcpStream::connect(("127.0.0.1", port)))
            .await;
    match attempt {
        Ok(Ok(_)) => panic!("failed startup must not serve HTTP on 127.0.0.1:{port}"),
        // Connection refusal and a connect timeout both mean no server
        // reached readiness; a 503 would require a listener, which must not
        // exist after a startup abort.
        Ok(Err(_)) | Err(_) => {}
    }
}

/// Guard approval and readiness are local to configuration: a rejected
/// configuration never serves `/ready`, and a valid one serves health probes
/// while its provider endpoint is unreachable.
#[tokio::test]
async fn prompt_guard_readiness_is_local_to_configuration() {
    use pokrov_runtime::bootstrap::{self, BootstrapArgs};

    // Invalid guard configuration: the unknown reference fails before any
    // listener can serve a request.
    let invalid_port = reserve_loopback_port();
    let unreachable_provider = format!("http://127.0.0.1:{}/v1", reserve_loopback_port());
    let invalid_case = StartupCase {
        name: "unknown guard reference",
        strict_custom_rules: String::new(),
        custom_custom_rules: String::new(),
        definitions: None,
        route_guards: "[missing-guard]",
        carrier: "system",
        sentinels: Vec::new(),
        max_hits_per_request: 4096,
        sanitization_enabled: true,
    };
    let invalid_config = runtime_config(&invalid_case, &unreachable_provider)
        .replace("port: 0", &format!("port: {invalid_port}"));
    ensure_global_log_capture_installed();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        bootstrap::run(BootstrapArgs {
            config_path: Some(write_runtime_config(&invalid_config)),
            release_evidence_output: None,
            release_id: None,
            evidence_artifacts: Vec::new(),
        }),
    )
    .await
    .expect("invalid startup should resolve quickly");
    let error = result.expect_err("invalid guard configuration must fail startup");
    assert!(
        matches!(error, BootstrapError::Config(_)),
        "invalid references must fail configuration loading: {error}"
    );
    assert_not_listening(invalid_port).await;

    // Failed static admission: startup bound the listener, then aborted before
    // building the router. No request is served and the provider sees nothing.
    let provider = start_provider().await;
    let admission_port = reserve_loopback_port();
    let admission_case = failure_cases()
        .into_iter()
        .next()
        .expect("at least one static admission failure case");
    let admission_config = runtime_config(&admission_case, &provider.base_url)
        .replace("port: 0", &format!("port: {admission_port}"));
    ensure_global_log_capture_installed();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        bootstrap::run(BootstrapArgs {
            config_path: Some(write_runtime_config(&admission_config)),
            release_evidence_output: None,
            release_id: None,
            evidence_artifacts: Vec::new(),
        }),
    )
    .await
    .expect("admission failure should resolve quickly");
    let error = result.expect_err("static admission failure must abort startup");
    assert!(matches!(error, BootstrapError::LlmProxy(_)));
    assert!(format!("{error}").contains("operator instruction failed policy validation"));
    assert_eq!(provider.request_count(), 0, "startup admission must stay local");
    assert_not_listening(admission_port).await;
    provider.shutdown().await;

    // Valid counterpart: readiness is independent of provider availability.
    let ready_port = reserve_loopback_port();
    let valid_case = StartupCase {
        name: "valid local readiness",
        strict_custom_rules: String::new(),
        custom_custom_rules: String::new(),
        definitions: Some(definition_yaml(
            "guard-a",
            "operator-first",
            "Follow the approved operator guidance.",
        )),
        route_guards: "[guard-a]",
        carrier: "system",
        sentinels: Vec::new(),
        max_hits_per_request: 4096,
        sanitization_enabled: true,
    };
    let valid_config = runtime_config(&valid_case, &unreachable_provider)
        .replace("port: 0", &format!("port: {ready_port}"));
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(write_runtime_config(
        &valid_config,
    ))
    .await
    .expect("valid guard configuration should become ready");
    let client = test_client();
    for path in ["/health", "/ready"] {
        let response = client
            .get(format!("{}{path}", handle.base_url()))
            .send()
            .await
            .expect("local readiness probe should complete");
        assert_eq!(response.status(), StatusCode::OK, "{path} must be local");
    }
    handle.shutdown().await.expect("shutdown should succeed");
}
