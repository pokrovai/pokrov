use std::sync::Arc;

use pokrov_config::{
    model::{LlmConfig, RuntimeConfig, SecretRef},
};
use pokrov_core::SanitizationEngine;
use pokrov_metrics::registry::RuntimeMetricsRegistry;
use pokrov_proxy_llm::{handler::LLMProxyHandler, routing::ProviderRouteTable};
use serde::Serialize;
#[cfg(feature = "llm_payload_trace")]
use tracing::info;
use tracing::warn;

use super::{guard_approval, BootstrapError};

pub(super) fn is_llm_enabled(config: &RuntimeConfig) -> bool {
    config.llm.is_some()
}

pub(super) fn build_llm_handler(
    config: &RuntimeConfig,
    evaluator: Option<Arc<SanitizationEngine>>,
    metrics: Arc<RuntimeMetricsRegistry>,
) -> Result<Option<LLMProxyHandler>, BootstrapError> {
    let Some(llm_config) = config.llm.as_ref() else {
        return Ok(None);
    };

    let resolved_provider_keys =
        resolve_llm_provider_keys(llm_config, config.security.fail_on_unresolved_provider_keys)?;
    let resolved_provider_headers =
        resolve_llm_provider_headers(llm_config, config.security.fail_on_unresolved_provider_keys)?;
    let routes = ProviderRouteTable::from_config(
        llm_config,
        &resolved_provider_keys,
        &resolved_provider_headers,
    )
    .map_err(|error| BootstrapError::LlmProxy(error.to_string()))?;

    // Approve every distinct static literal and assembled block the compiled
    // routes can emit before the handler becomes dispatchable. This is local:
    // no provider call and no readiness dependency.
    guard_approval::approve_guard_material(llm_config, &routes, evaluator.as_deref())?;

    let metadata_mode = config.response_envelope.pokrov_metadata.mode;
    #[cfg(feature = "llm_payload_trace")]
    let payload_trace_sink = build_llm_payload_trace_sink(config)?;

    let handler = LLMProxyHandler::new(
        evaluator,
        metrics,
        routes,
        metadata_mode,
        #[cfg(feature = "llm_payload_trace")]
        payload_trace_sink,
    )
    .map_err(|error| BootstrapError::LlmProxy(error.to_string()))?;

    Ok(Some(handler))
}

#[cfg(not(feature = "llm_payload_trace"))]
pub(super) fn validate_llm_payload_trace_mode(
    config: &RuntimeConfig,
) -> Result<(), BootstrapError> {
    if !config.observability.llm_payload_trace.enabled {
        return Ok(());
    }

    Err(BootstrapError::Security(
        "observability.llm_payload_trace.enabled requires runtime feature 'llm_payload_trace'"
            .to_string(),
    ))
}

#[cfg(feature = "llm_payload_trace")]
pub(super) fn validate_llm_payload_trace_mode(
    config: &RuntimeConfig,
) -> Result<(), BootstrapError> {
    if !config.observability.llm_payload_trace.enabled {
        return Ok(());
    }

    if !cfg!(debug_assertions) {
        return Err(BootstrapError::Security(
            "observability.llm_payload_trace.enabled is forbidden in release builds".to_string(),
        ));
    }

    Ok(())
}

#[cfg(feature = "llm_payload_trace")]
fn build_llm_payload_trace_sink(
    config: &RuntimeConfig,
) -> Result<Option<pokrov_proxy_llm::trace::LlmPayloadTraceSink>, BootstrapError> {
    if !config.observability.llm_payload_trace.enabled {
        return Ok(None);
    }

    let sink = pokrov_proxy_llm::trace::LlmPayloadTraceSink::new(
        &config.observability.llm_payload_trace.output_path,
    )
    .map_err(|error| {
        BootstrapError::Security(format!(
            "failed to initialize llm payload trace sink at '{}': {error}",
            config.observability.llm_payload_trace.output_path
        ))
    })?;

    info!(
        component = "runtime",
        action = "llm_payload_trace_enabled",
        output_path = %config.observability.llm_payload_trace.output_path,
        "llm payload trace sink enabled for debug build"
    );

    Ok(Some(sink))
}

#[derive(Serialize)]
struct PrebuiltModelsPayload<'a> {
    object: &'static str,
    data: Vec<PrebuiltModelsEntry<'a>>,
}

#[derive(Serialize)]
struct PrebuiltModelsEntry<'a> {
    id: &'a str,
    object: &'static str,
    created: u64,
    owned_by: &'static str,
}

pub(super) fn build_model_catalog_payload(
    handler: &LLMProxyHandler,
) -> Result<Vec<u8>, BootstrapError> {
    let data = handler
        .model_catalog()
        .iter()
        .map(|entry| PrebuiltModelsEntry {
            id: entry.id.as_str(),
            object: "model",
            created: 0,
            owned_by: "pokrov",
        })
        .collect::<Vec<_>>();
    let payload = PrebuiltModelsPayload { object: "list", data };
    serde_json::to_vec(&payload).map_err(|error| BootstrapError::LlmProxy(error.to_string()))
}

pub(super) fn resolve_llm_provider_keys(
    config: &LlmConfig,
    fail_on_unresolved_provider_keys: bool,
) -> Result<std::collections::BTreeMap<String, String>, BootstrapError> {
    let mut keys = std::collections::BTreeMap::new();
    let mut unresolved_provider_keys = 0usize;

    for provider in &config.providers {
        // Config validation trims the reference before parsing; runtime
        // resolution must accept the same spelling.
        let Some(secret_ref) = SecretRef::parse(provider.auth.api_key.trim()) else {
            continue;
        };

        let Some(secret) = secret_ref.resolve() else {
            unresolved_provider_keys += 1;
            warn!(
                component = "runtime",
                action = "llm_provider_key_skipped",
                provider_id = %provider.id,
                "failed to resolve provider auth reference; provider skipped"
            );
            continue;
        };

        keys.insert(provider.id.clone(), secret);
    }

    if fail_on_unresolved_provider_keys && unresolved_provider_keys > 0 {
        return Err(BootstrapError::Security(format!(
            "failed to resolve {unresolved_provider_keys} llm provider key binding(s)"
        )));
    }

    Ok(keys)
}

pub(super) fn resolve_llm_provider_headers(
    config: &LlmConfig,
    fail_on_unresolved_provider_keys: bool,
) -> Result<
    std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
    BootstrapError,
> {
    let mut resolved_headers = std::collections::BTreeMap::new();
    let mut unresolved_header_bindings = 0usize;

    for provider in &config.providers {
        if provider.auth.headers.is_empty() {
            continue;
        }

        // Keep every resolved binding, even when some references failed.
        // Routing compares this map against the configured header names, marks
        // the provider unusable, and warns only about the actually missing
        // headers instead of reporting every configured name as unresolved.
        let mut provider_headers = std::collections::BTreeMap::new();
        let mut provider_unresolved = 0usize;

        for (name, raw_value) in &provider.auth.headers {
            match SecretRef::parse(raw_value).and_then(|secret_ref| secret_ref.resolve()) {
                Some(value) => {
                    provider_headers.insert(name.clone(), value);
                }
                None => {
                    unresolved_header_bindings += 1;
                    provider_unresolved += 1;
                }
            }
        }

        if provider_unresolved > 0 {
            warn!(
                component = "runtime",
                action = "llm_provider_headers_unresolved",
                provider_id = %provider.id,
                unresolved_headers = provider_unresolved,
                configured_headers = provider.auth.headers.len(),
                "failed to resolve provider auth header references; provider marked unavailable"
            );
        }

        resolved_headers.insert(provider.id.clone(), provider_headers);
    }

    if fail_on_unresolved_provider_keys && unresolved_header_bindings > 0 {
        return Err(BootstrapError::Security(format!(
            "failed to resolve {unresolved_header_bindings} llm provider header binding(s)"
        )));
    }

    Ok(resolved_headers)
}
