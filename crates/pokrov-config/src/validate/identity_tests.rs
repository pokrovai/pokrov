use std::path::Path;

use super::valid_config;
use crate::{model::UpstreamAuthMode, validate::validate_runtime_config};

#[test]
fn rejects_empty_identity_resolution_order() {
    let mut config = valid_config();
    config.identity.resolution_order.clear();

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("empty identity resolution order must fail");
    assert!(error.to_string().contains("identity.resolution_order"));
}

#[test]
fn rejects_unknown_identity_profile_binding() {
    let mut config = valid_config();
    config.identity.profile_bindings.insert("tenant-a".to_string(), "unknown".to_string());

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("unknown identity profile must fail");
    assert!(error.to_string().contains("identity.profile_bindings.tenant-a"));
}

#[test]
fn rejects_passthrough_mode_without_gateway_api_keys() {
    let mut config = valid_config();
    config.auth.upstream_auth_mode = UpstreamAuthMode::Passthrough;
    config.security.api_keys.clear();

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("passthrough mode without gateway api key bindings must fail");
    assert!(error.to_string().contains("auth.upstream_auth_mode"));
    assert!(error.to_string().contains("passthrough_requires_api_key_gateway_auth"));
}

#[test]
fn accepts_passthrough_without_gateway_api_keys_for_mesh_mtls_mode() {
    let mut config = valid_config();
    config.auth.upstream_auth_mode = UpstreamAuthMode::Passthrough;
    config.auth.gateway_auth_mode = crate::model::GatewayAuthMode::MeshMtls;
    config.security.api_keys.clear();

    validate_runtime_config(&config, Path::new("config.yaml"))
        .expect("mesh mTLS passthrough should not require security.api_keys");
}

#[test]
fn rejects_passthrough_mode_without_required_mesh_identity_header() {
    let mut config = valid_config();
    config.auth.upstream_auth_mode = UpstreamAuthMode::Passthrough;
    config.auth.gateway_auth_mode = crate::model::GatewayAuthMode::MeshMtls;
    config.auth.mesh.require_header = false;
    config.security.api_keys.clear();

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("passthrough mesh mTLS must require identity header");
    assert!(error.to_string().contains("auth.mesh.require_header"));
    assert!(error.to_string().contains("passthrough_requires_mesh_identity_header"));
}

#[test]
fn rejects_single_bearer_opt_in_outside_passthrough_mode() {
    let mut config = valid_config();
    config.auth.upstream_auth_mode = UpstreamAuthMode::Static;
    config.auth.allow_single_bearer_passthrough = true;

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("single-bearer opt-in must not apply in static mode");
    assert!(error.to_string().contains("auth.allow_single_bearer_passthrough"));
}

#[test]
fn rejects_internal_mtls_mode_without_tls_requirements() {
    let mut config = valid_config();
    config.auth.gateway_auth_mode = crate::model::GatewayAuthMode::InternalMtls;

    let error = validate_runtime_config(&config, Path::new("config.yaml"))
        .expect_err("internal mTLS mode must require TLS server settings");
    assert!(error.to_string().contains("server.tls.enabled"));
    assert!(error.to_string().contains("server.tls.require_client_cert"));
}
