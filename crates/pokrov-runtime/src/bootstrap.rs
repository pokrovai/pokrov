use std::{
    error::Error, fmt, future::IntoFuture, net::SocketAddr, path::PathBuf, sync::Arc,
    time::Duration,
};

use pokrov_api::app::{
    build_router, AppState, AuthState, LlmProxyState, McpProxyState, RateLimitState,
    ResolvedApiKeyBinding, SanitizationState,
};
use pokrov_api::middleware::rate_limit::RateLimiter;
use pokrov_config::{
    error::ConfigError,
    loader::load_runtime_config,
    model::{RuntimeConfig, SecretRef},
};
use pokrov_core::{types::EvaluateError, SanitizationEngine};
use pokrov_metrics::{
    hooks::{LifecycleEvent, RuntimeMetricsHooks},
    registry::RuntimeMetricsRegistry,
};
use pokrov_proxy_llm::handler::LLMProxyHandler;
use pokrov_proxy_mcp::handler::McpProxyHandler;
use tokio::{
    net::TcpListener,
    sync::{oneshot, watch},
    task::JoinHandle,
};
use tracing::{error, info, warn};

use crate::{
    lifecycle::{RuntimeLifecycle, SharedRuntimeLifecycle},
    observability::{init_json_observability, log_lifecycle_event},
};

mod guard_approval;
// Runtime TLS listener, client-certificate and peer-subject helpers.
mod tls;
// LLM handler, provider credential resolution, model catalog and trace setup.
mod llm;
// MCP handler and prompt-injection detector construction.
mod mcp;
// Feature-gated NER engine initialization.
#[cfg(feature = "ner")]
mod ner;
// Manual release evidence generation.
mod release;

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootstrapArgs {
    pub config_path: Option<PathBuf>,
    pub release_evidence_output: Option<PathBuf>,
    pub release_id: Option<String>,
    pub evidence_artifacts: Vec<PathBuf>,
}

#[derive(Debug)]
pub enum BootstrapError {
    InvalidArguments(String),
    Config(ConfigError),
    Sanitization(EvaluateError),
    LlmProxy(String),
    McpProxy(String),
    Security(String),
    EvidenceIo(std::io::Error),
    Bind(std::io::Error),
    Serve(std::io::Error),
    Join(tokio::task::JoinError),
}

impl fmt::Display for BootstrapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArguments(message) => write!(f, "invalid arguments: {message}"),
            Self::Config(error) => write!(f, "{error}"),
            Self::Sanitization(error) => {
                write!(f, "failed to initialize sanitization engine: {error}")
            }
            Self::LlmProxy(message) => write!(f, "failed to initialize llm proxy: {message}"),
            Self::McpProxy(message) => write!(f, "failed to initialize mcp proxy: {message}"),
            Self::Security(message) => write!(f, "security bootstrap failed: {message}"),
            Self::EvidenceIo(error) => write!(f, "failed to write release evidence: {error}"),
            Self::Bind(error) => write!(f, "failed to bind listener: {error}"),
            Self::Serve(error) => write!(f, "runtime server failed: {error}"),
            Self::Join(error) => write!(f, "runtime task failed: {error}"),
        }
    }
}

impl Error for BootstrapError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Config(error) => Some(error),
            Self::Sanitization(error) => Some(error),
            Self::EvidenceIo(error) => Some(error),
            Self::Bind(error) => Some(error),
            Self::Serve(error) => Some(error),
            Self::Join(error) => Some(error),
            Self::InvalidArguments(_)
            | Self::LlmProxy(_)
            | Self::McpProxy(_)
            | Self::Security(_) => None,
        }
    }
}

pub fn parse_args(args: &[String]) -> Result<BootstrapArgs, BootstrapError> {
    let mut iter = args.iter();
    let mut config_path = None;
    let mut release_evidence_output = None;
    let mut release_id = None;
    let mut evidence_artifacts = Vec::new();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--config" => {
                let path = iter.next().ok_or_else(|| {
                    BootstrapError::InvalidArguments("expected --config <path>".to_string())
                })?;
                if config_path.is_some() {
                    return Err(BootstrapError::InvalidArguments(
                        "--config must be provided only once".to_string(),
                    ));
                }
                config_path = Some(PathBuf::from(path));
            }
            "--release-evidence-output" => {
                let path = iter.next().ok_or_else(|| {
                    BootstrapError::InvalidArguments(
                        "expected --release-evidence-output <path>".to_string(),
                    )
                })?;
                release_evidence_output = Some(PathBuf::from(path));
            }
            "--release-id" => {
                let value = iter.next().ok_or_else(|| {
                    BootstrapError::InvalidArguments("expected --release-id <value>".to_string())
                })?;
                release_id = Some(value.to_string());
            }
            "--artifact" => {
                let path = iter.next().ok_or_else(|| {
                    BootstrapError::InvalidArguments("expected --artifact <path>".to_string())
                })?;
                evidence_artifacts.push(PathBuf::from(path));
            }
            _ => {
                return Err(BootstrapError::InvalidArguments(format!("unknown argument: {arg}")));
            }
        }
    }

    if config_path.is_none() && release_evidence_output.is_none() {
        return Err(BootstrapError::InvalidArguments(
            "expected --config <path> or --release-evidence-output <path>".to_string(),
        ));
    }

    Ok(BootstrapArgs { config_path, release_evidence_output, release_id, evidence_artifacts })
}

pub async fn run(args: BootstrapArgs) -> Result<(), BootstrapError> {
    if args.release_evidence_output.is_some() {
        return release::generate_release_evidence(args);
    }

    let config_path = args
        .config_path
        .as_ref()
        .ok_or_else(|| BootstrapError::InvalidArguments("expected --config <path>".to_string()))?;
    let config = load_runtime_config(config_path).map_err(BootstrapError::Config)?;
    llm::validate_llm_payload_trace_mode(&config)?;
    init_json_observability(config.logging.level.as_str());

    let listener = bind_listener(&config).await?;
    let addr = listener.local_addr().map_err(BootstrapError::Bind)?;
    info!(action = "startup", addr = %addr, "runtime listener bound");

    let lifecycle = Arc::new(RuntimeLifecycle::new());
    let metrics = Arc::new(RuntimeMetricsRegistry::default());

    run_with_listener(config, listener, lifecycle, metrics, async {
        wait_for_shutdown_signal().await
    })
    .await
}

pub struct RuntimeHandle {
    addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: JoinHandle<Result<(), BootstrapError>>,
}

impl RuntimeHandle {
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub async fn shutdown(mut self) -> Result<(), BootstrapError> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }

        self.task.await.map_err(BootstrapError::Join)?
    }
}

pub async fn spawn_runtime_for_tests(
    config_path: PathBuf,
) -> Result<RuntimeHandle, BootstrapError> {
    let config = load_runtime_config(&config_path).map_err(BootstrapError::Config)?;
    let listener = bind_listener(&config).await?;
    let addr = listener.local_addr().map_err(BootstrapError::Bind)?;

    let lifecycle = Arc::new(RuntimeLifecycle::new());
    let readiness_lifecycle = lifecycle.clone();
    let metrics = Arc::new(RuntimeMetricsRegistry::default());
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    let task = tokio::spawn(async move {
        run_with_listener(config, listener, lifecycle, metrics, async {
            let _ = shutdown_rx.await;
        })
        .await
    });

    wait_until_runtime_started(readiness_lifecycle).await;

    Ok(RuntimeHandle { addr, shutdown_tx: Some(shutdown_tx), task })
}

async fn bind_listener(config: &RuntimeConfig) -> Result<TcpListener, BootstrapError> {
    let addr = format!("{}:{}", config.server.host, config.server.port);
    TcpListener::bind(addr).await.map_err(BootstrapError::Bind)
}

async fn run_with_listener<S>(
    config: RuntimeConfig,
    listener: TcpListener,
    lifecycle: SharedRuntimeLifecycle,
    metrics: Arc<RuntimeMetricsRegistry>,
    shutdown_signal: S,
) -> Result<(), BootstrapError>
where
    S: std::future::Future<Output = ()> + Send + 'static,
{
    metrics.on_lifecycle_event(LifecycleEvent::Starting);
    log_lifecycle_event("runtime", "lifecycle_transition", None, "starting");

    let evaluator = if config.sanitization.enabled {
        let engine = SanitizationEngine::new(config.evaluator_config())
            .map_err(BootstrapError::Sanitization)?
            .with_token_hex_len(config.sanitization.rehydration_token_hex_len as usize)
            .map_err(BootstrapError::Sanitization)?;

        #[cfg(feature = "ner")]
        let engine = ner::init_ner_engine(engine, &config)?;

        Some(Arc::new(engine))
    } else {
        None
    };

    let resolved_keys = resolve_api_key_bindings(&config)?;
    let policy_loaded = !config.sanitization.enabled || evaluator.is_some();
    let auth_loaded = !config.identity.resolution_order.is_empty();
    lifecycle.set_config_loaded(policy_loaded && auth_loaded).await;
    lifecycle.set_llm_routes_loaded(!llm::is_llm_enabled(&config)).await;
    lifecycle.set_mcp_routes_loaded(!mcp::is_mcp_enabled(&config)).await;

    let llm_handler = llm::build_llm_handler(&config, evaluator.clone(), metrics.clone())?;
    let llm_enabled = llm::is_llm_enabled(&config);
    let llm_routes_loaded =
        llm_handler.as_ref().map(LLMProxyHandler::routes_loaded).unwrap_or(false);
    lifecycle.set_llm_routes_loaded(!llm_enabled || llm_routes_loaded).await;
    let mcp_handler = mcp::build_mcp_handler(&config, evaluator.clone(), metrics.clone())?;
    let mcp_enabled = mcp::is_mcp_enabled(&config);
    let mcp_routes_loaded =
        mcp_handler.as_ref().map(McpProxyHandler::routes_loaded).unwrap_or(false);
    lifecycle.set_mcp_routes_loaded(!mcp_enabled || mcp_routes_loaded).await;
    let model_catalog_payload =
        llm_handler.as_ref().map(llm::build_model_catalog_payload).transpose()?.map(Arc::new);

    let app_state = AppState {
        lifecycle: lifecycle.clone(),
        metrics: metrics.clone(),
        metrics_registry: metrics.clone(),
        sanitization: SanitizationState {
            enabled: config.sanitization.enabled,
            evaluator,
            api_key_bindings: Arc::new(resolved_keys),
        },
        rate_limit: RateLimitState {
            enabled: config.rate_limit.enabled,
            limiter: if config.rate_limit.enabled {
                Some(Arc::new(RateLimiter::new(
                    config.rate_limit.default_profile.clone(),
                    config.rate_limit.profiles.clone(),
                )))
            } else {
                None
            },
        },
        llm: LlmProxyState {
            enabled: llm_enabled,
            handler: llm_handler.map(Arc::new),
            model_catalog_payload,
            response_metadata_mode: config.response_envelope.pokrov_metadata.mode,
        },
        mcp: McpProxyState {
            enabled: mcp_enabled,
            handler: mcp_handler.map(Arc::new),
            response_metadata_mode: config.response_envelope.pokrov_metadata.mode,
        },
        auth: AuthState {
            upstream_auth_mode: config.auth.upstream_auth_mode,
            allow_single_bearer_passthrough: config.auth.allow_single_bearer_passthrough,
            gateway_auth_mode: config.auth.gateway_auth_mode,
            internal_mtls_identity_header: config.auth.internal_mtls.identity_header.clone(),
            internal_mtls_require_header: config.auth.internal_mtls.require_header,
            mesh_identity_header: config.auth.mesh.identity_header.clone(),
            mesh_required_spiffe_trust_domain: config
                .auth
                .mesh
                .required_spiffe_trust_domain
                .clone(),
            mesh_require_header: config.auth.mesh.require_header,
            identity_resolution_order: Arc::new(config.identity.resolution_order.clone()),
            identity_profile_bindings: Arc::new(config.identity.profile_bindings.clone()),
            identity_rate_limit_bindings: Arc::new(config.identity.rate_limit_bindings.clone()),
            fallback_policy_profile: config.identity.fallback_policy_profile.clone(),
            required_for_policy: config.identity.required_for_policy,
            required_for_rate_limit: config.identity.required_for_rate_limit,
        },
    };

    let app = build_router(app_state);
    lifecycle.mark_ready().await;
    metrics.on_lifecycle_event(LifecycleEvent::Ready);
    log_lifecycle_event("runtime", "lifecycle_transition", None, "ready");

    let drain_timeout = Duration::from_millis(config.shutdown.drain_timeout_ms);
    let grace_period = Duration::from_millis(config.shutdown.grace_period_ms);
    let (shutdown_started_tx, mut shutdown_started_rx) = watch::channel(false);
    let graceful = {
        let lifecycle = lifecycle.clone();
        let metrics = metrics.clone();
        async move {
            shutdown_signal.await;
            let _ = shutdown_started_tx.send(true);
            lifecycle.mark_draining().await;
            metrics.on_lifecycle_event(LifecycleEvent::Draining);
            log_lifecycle_event("runtime", "lifecycle_transition", None, "draining");
        }
    };

    let serve_result = if config.server.tls.enabled {
        tls::serve_tls_with_graceful_shutdown(
            listener,
            app,
            &config,
            &mut shutdown_started_rx,
            graceful,
            grace_period,
        )
        .await
    } else {
        let serve = axum::serve(listener, app).with_graceful_shutdown(graceful).into_future();
        let mut serve = std::pin::pin!(serve);
        tokio::select! {
            result = &mut serve => map_serve_result(result),
            changed = shutdown_started_rx.changed() => {
                if changed.is_ok() && *shutdown_started_rx.borrow() {
                    match tokio::time::timeout(grace_period, &mut serve).await {
                        Ok(result) => map_serve_result(result),
                        Err(_) => {
                            lifecycle.wait_for_drain(drain_timeout).await;
                            mark_runtime_stopped(&lifecycle, &metrics).await;
                            let timeout_error = std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                format!(
                                    "graceful shutdown exceeded grace_period_ms={}",
                                    config.shutdown.grace_period_ms
                                ),
                            );
                            error!(
                                action = "shutdown",
                                grace_period_ms = config.shutdown.grace_period_ms,
                                "runtime graceful shutdown exceeded configured grace period"
                            );
                            Err(BootstrapError::Serve(timeout_error))
                        }
                    }
                } else {
                    map_serve_result(serve.await)
                }
            }
        }
    };

    if serve_result.is_ok() && *shutdown_started_rx.borrow() {
        lifecycle.wait_for_drain(drain_timeout).await;
        mark_runtime_stopped(&lifecycle, &metrics).await;
    }

    serve_result
}

fn resolve_api_key_bindings(
    config: &RuntimeConfig,
) -> Result<Vec<ResolvedApiKeyBinding>, BootstrapError> {
    let mut bindings = Vec::new();
    let mut unresolved_bindings = 0usize;

    for binding in &config.security.api_keys {
        let Some(secret_ref) = SecretRef::parse(&binding.key) else {
            continue;
        };

        let secret = match secret_ref {
            SecretRef::Env(ref name) => std::env::var(name).ok(),
            SecretRef::File(ref path) => {
                std::fs::read_to_string(path).ok().map(|content| content.trim().to_string())
            }
        };

        let Some(secret) = secret else {
            unresolved_bindings += 1;
            warn!(
                component = "runtime",
                action = "api_key_binding_skipped",
                profile = %binding.profile,
                "failed to resolve API key reference; binding skipped"
            );
            continue;
        };

        bindings.push(ResolvedApiKeyBinding { key: secret, profile: binding.profile.clone() });
    }

    if config.security.fail_on_unresolved_api_keys && unresolved_bindings > 0 {
        return Err(BootstrapError::Security(format!(
            "failed to resolve {unresolved_bindings} API key binding(s)"
        )));
    }

    Ok(bindings)
}

fn map_serve_result(result: Result<(), std::io::Error>) -> Result<(), BootstrapError> {
    result.map_err(|error| {
        error!(action = "shutdown", error = %error, "runtime serve failed");
        BootstrapError::Serve(error)
    })
}

async fn mark_runtime_stopped(
    lifecycle: &SharedRuntimeLifecycle,
    metrics: &Arc<RuntimeMetricsRegistry>,
) {
    lifecycle.mark_stopped().await;
    metrics.on_lifecycle_event(LifecycleEvent::Stopped);
    log_lifecycle_event("runtime", "lifecycle_transition", None, "stopped");
    info!(action = "shutdown", "runtime lifecycle moved to stopped");
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};

        match signal(SignalKind::terminate()) {
            Ok(mut terminate_signal) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate_signal.recv() => {}
                }
            }
            Err(sigterm_error) => {
                error!(
                    action = "shutdown",
                    error = %sigterm_error,
                    "failed to install SIGTERM handler; using SIGINT-only shutdown signal"
                );
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn wait_until_runtime_started(lifecycle: SharedRuntimeLifecycle) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while lifecycle.state().await == crate::lifecycle::RuntimeState::Starting {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

