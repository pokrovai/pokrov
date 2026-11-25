use tracing::Metadata;
use tracing_subscriber::{
    fmt,
    fmt::MakeWriter,
    layer::{Context, Layer, SubscriberExt},
    registry, EnvFilter,
};

/// Returns whether a tracing target belongs to the `h2` crate.
///
/// HTTP/2 implementation diagnostics can carry provider-controlled frame and
/// GOAWAY data, so they must never reach the log sink regardless of `RUST_LOG`.
fn is_h2_target(target: &str) -> bool {
    target == "h2" || target.starts_with("h2::")
}

/// Rejects every `h2` target outside the configurable [`EnvFilter`].
///
/// `EnvFilter` resolves directives by target specificity rather than insertion
/// order, so a directive such as `h2::proto::streams=debug` would re-enable h2
/// diagnostics after any `h2=off` directive. This layer is combined with the
/// subscriber separately from the filter and denies h2 events and spans
/// unconditionally.
struct H2DenyLayer;

impl<S: tracing::Subscriber> Layer<S> for H2DenyLayer {
    fn enabled(&self, metadata: &Metadata<'_>, _ctx: Context<'_, S>) -> bool {
        !is_h2_target(metadata.target())
    }
}

fn json_subscriber<W>(
    env_filter: EnvFilter,
    writer: W,
) -> impl tracing::Subscriber + Send + Sync + 'static
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    registry()
        .with(env_filter)
        .with(H2DenyLayer)
        .with(
            fmt::layer()
                .json()
                .with_current_span(false)
                .with_target(false)
                .with_writer(writer),
        )
}

/// Installs the process-wide JSON subscriber.
pub fn init_json_observability(default_level: &str) {
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));

    let _ = tracing::subscriber::set_global_default(json_subscriber(env_filter, std::io::stdout));
}

/// Builds a JSON subscriber that writes formatted records to `writer`.
///
/// `default_level` accepts full [`EnvFilter`] directive syntax, for example
/// `"info"` or `"debug,h2::proto::streams=debug"`. HTTP/2 diagnostics from the
/// `h2` crate are denied independently of those directives.
pub fn json_subscriber_with_writer<W>(
    default_level: &str,
    writer: W,
) -> impl tracing::Subscriber + Send + Sync + 'static
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    json_subscriber(EnvFilter::new(default_level), writer)
}

pub fn log_lifecycle_event(component: &str, action: &str, request_id: Option<&str>, state: &str) {
    tracing::info!(
        component = component,
        action = action,
        request_id = request_id.unwrap_or("system"),
        state = state
    );
}

pub fn log_evaluate_event(
    request_id: &str,
    profile_id: &str,
    final_action: pokrov_core::types::PolicyAction,
    rule_hits_total: u32,
) {
    tracing::info!(
        component = "sanitization",
        action = "evaluate",
        request_id = request_id,
        profile_id = profile_id,
        final_action = ?final_action,
        rule_hits_total
    );
}

pub fn log_auth_stage_event(request_id: &str, auth_mode: &str, stage: &str, decision: &str) {
    tracing::info!(
        component = "runtime",
        action = "auth_stage",
        request_id = request_id,
        auth_mode = auth_mode,
        stage = stage,
        decision = decision
    );
}
