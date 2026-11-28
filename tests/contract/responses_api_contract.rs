use std::path::PathBuf;

fn contract_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("specs/007-codex-agent-compat/contracts/codex-responses-api.yaml")
}

#[test]
fn responses_contract_declares_sync_and_stream_success_shapes() {
    let raw = std::fs::read_to_string(contract_path()).expect("contract file should exist");
    let api: serde_yaml::Value = serde_yaml::from_str(&raw).expect("contract should parse");

    let operation = &api["paths"]["/v1/responses"]["post"];
    assert!(operation.is_mapping(), "responses endpoint must exist");
    assert!(operation["responses"]["200"]["content"]["application/json"].is_mapping());
    assert!(operation["responses"]["200"]["content"]["text/event-stream"].is_mapping());
}

#[test]
fn responses_contract_declares_auth_and_rate_limit_errors() {
    let raw = std::fs::read_to_string(contract_path()).expect("contract file should exist");
    let api: serde_yaml::Value = serde_yaml::from_str(&raw).expect("contract should parse");

    let responses = &api["paths"]["/v1/responses"]["post"]["responses"];
    assert!(responses["401"].is_mapping());
    assert!(responses["422"].is_mapping());
    assert!(responses["429"].is_mapping());
}

#[test]
fn responses_client_instructions_contract() {
    let raw = std::fs::read_to_string(contract_path()).expect("contract file should exist");
    let api: serde_yaml::Value = serde_yaml::from_str(&raw).expect("contract should parse");

    let request = &api["components"]["schemas"]["ResponsesRequest"];
    let required = request["required"]
        .as_sequence()
        .expect("responses request required fields should be present")
        .iter()
        .filter_map(serde_yaml::Value::as_str)
        .collect::<Vec<_>>();
    assert_eq!(required, vec!["model", "input"]);

    let instructions = &request["properties"]["instructions"];
    let instruction_types = instructions["type"]
        .as_sequence()
        .expect("instructions must declare string-or-null types")
        .iter()
        .filter_map(serde_yaml::Value::as_str)
        .collect::<Vec<_>>();
    assert_eq!(instruction_types, vec!["string", "null"]);

    let input_variants = request["properties"]["input"]["oneOf"]
        .as_sequence()
        .expect("input must declare its accepted shapes");
    assert!(
        input_variants.iter().any(|variant| variant["$ref"].as_str()
            == Some("#/components/schemas/ResponsesInputMessage")),
        "input must accept explicit client messages"
    );

    let role_schema =
        &api["components"]["schemas"]["ResponsesInputMessage"]["properties"]["role"];
    assert_eq!(role_schema["type"].as_str(), Some("string"));
    assert_eq!(
        role_schema["pattern"].as_str(),
        Some(r"^\s*(?:system|developer|user|assistant|tool)\s*$"),
        "the raw input schema must trim surrounding whitespace before validating roles"
    );

    let responses = &api["paths"]["/v1/responses"]["post"]["responses"];
    assert_eq!(
        responses["400"]["content"]["application/json"]["schema"]["$ref"].as_str(),
        Some("#/components/schemas/ErrorResponse")
    );
    assert_eq!(
        responses["403"]["content"]["application/json"]["schema"]["$ref"].as_str(),
        Some("#/components/schemas/ErrorResponse")
    );
    assert_eq!(
        responses["429"]["content"]["application/json"]["schema"]["$ref"].as_str(),
        Some("#/components/schemas/RateLimitError")
    );

    let codes = api["components"]["schemas"]["ErrorResponse"]["properties"]["error"]["properties"]
        ["code"]["enum"]
        .as_sequence()
        .expect("error code enum should exist")
        .iter()
        .filter_map(serde_yaml::Value::as_str)
        .collect::<Vec<_>>();
    assert!(codes.contains(&"invalid_request"));
    assert!(codes.contains(&"policy_blocked"));
    assert!(codes.contains(&"rate_limit_exceeded"));
}

#[test]
fn responses_contract_declares_error_codes_for_subset_and_auth_paths() {
    let raw = std::fs::read_to_string(contract_path()).expect("contract file should exist");
    let api: serde_yaml::Value = serde_yaml::from_str(&raw).expect("contract should parse");

    let codes = api["components"]["schemas"]["ErrorResponse"]["properties"]["error"]["properties"]
        ["code"]["enum"]
        .as_sequence()
        .expect("error code enum should exist")
        .iter()
        .filter_map(serde_yaml::Value::as_str)
        .collect::<Vec<_>>();

    assert!(codes.contains(&"invalid_request"));
    assert!(codes.contains(&"unsupported_request_subset"));
    assert!(codes.contains(&"gateway_unauthorized"));
    assert!(codes.contains(&"passthrough_requires_api_key_gateway_auth"));
    assert!(codes.contains(&"upstream_credential_missing"));
}
