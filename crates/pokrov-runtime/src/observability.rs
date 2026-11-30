use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use tracing::Metadata;
use tracing_subscriber::{
    fmt,
    fmt::{time::FormatTime, MakeWriter},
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

// Operator-facing logs are read in the host's local timezone, while every
// record must still carry a timestamp: fall back to UTC when the local offset
// cannot be determined instead of dropping the timestamp.
struct LocalTimer;

impl FormatTime for LocalTimer {
    fn format_time(&self, writer: &mut fmt::format::Writer<'_>) -> std::fmt::Result {
        let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
        let formatted = now.format(&Rfc3339).map_err(|_| std::fmt::Error)?;
        write!(writer, "{formatted}")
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
                .with_timer(LocalTimer)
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

/// Writes one fatal startup diagnostic as a structured JSON record on stderr.
///
/// Fatal startup failures occur before the global subscriber exists, or before
/// startup reaches the subscriber's stdout sink, so plain stderr output would
/// arrive untimestamped. This emits a single timestamped JSON record on stderr.
/// It shares the local-time formatter and standard JSON envelope with service
/// logs, but unlike audit/lifecycle records it has only `timestamp`, `level`
/// and `fields.message`: `component`, `action` and `target` are not available
/// before startup completes.
pub fn log_fatal_error(error: &dyn std::fmt::Display) {
    let subscriber = json_subscriber(EnvFilter::new("error"), std::io::stderr);
    tracing::subscriber::with_default(subscriber, || {
        tracing::error!(target: "pokrov_runtime::bootstrap", "{error}");
    });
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
