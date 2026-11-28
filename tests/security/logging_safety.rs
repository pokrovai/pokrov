use std::{
    io,
    sync::{Arc, Mutex},
};

use tracing_subscriber::fmt::MakeWriter;

use crate::llm_proxy_test_support::ensure_global_log_capture_installed;

#[test]
fn structured_logging_remains_metadata_only() {
    // A process-wide test subscriber must exist before per-test scoped
    // subscribers are installed; concurrent global-subscriber initialization
    // can otherwise drop the first callsite interest and lose these events.
    ensure_global_log_capture_installed();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let writer = SharedWriter { buf: captured.clone() };
    let secret = "plain-api-key-should-never-appear";
    let payload = r#"{"secret":"raw-payload"}"#;

    let subscriber = pokrov_runtime::observability::json_subscriber_with_writer("info", writer);

    tracing::subscriber::with_default(subscriber, || {
        let _ = (secret, payload);

        pokrov_runtime::observability::log_lifecycle_event(
            "runtime",
            "startup",
            Some("req-test-1"),
            "ready",
        );

        tracing::info!(
            component = "runtime",
            action = "request_completed",
            request_id = "req-test-1",
            method = "GET",
            path = "/health",
            status_code = 200u16
        );

        pokrov_proxy_mcp::audit::McpAuditEvent {
            request_id: "req-test-1".to_string(),
            server_id: "repo-tools".to_string(),
            tool_id: "read_file".to_string(),
            profile_id: "strict".to_string(),
            final_action: "allow",
            rule_hits_total: 1,
            tokenized_spans_total: 0,
            rehydrated_tokens_total: 0,
            unrestored_tokens_total: 0,
            blocked: false,
            upstream_status: Some(200),
            duration_ms: 3,
            auth_mode: "static",
            credential_origin: "config",
        }
        .emit();
    });

    let logs = String::from_utf8(captured.lock().expect("writer lock").clone())
        .expect("captured logs should be utf-8");

    assert!(logs.contains("\"request_id\":\"req-test-1\""));
    assert!(logs.contains("\"action\":\"startup\""));
    assert!(logs.contains("\"action\":\"tool_call_completed\""));
    assert!(!logs.contains(secret));
    assert!(!logs.contains(payload));
}

#[test]
fn http2_diagnostics_are_suppressed_when_a_submodule_filter_is_enabled() {
    // Install the process-wide test subscriber first so this scoped subscriber
    // cannot race a concurrent global initialization and lose callsite interest.
    ensure_global_log_capture_installed();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let writer = SharedWriter { buf: captured.clone() };

    // `default_level` uses full `EnvFilter` syntax: DEBUG globally plus an
    // explicit directive that enables an `h2` submodule. `EnvFilter` resolves
    // directives by target specificity, so the independent deny layer must
    // still suppress these events.
    let subscriber = pokrov_runtime::observability::json_subscriber_with_writer(
        "debug,h2::proto::streams=debug",
        writer,
    );

    tracing::subscriber::with_default(subscriber, || {
        tracing::debug!(target: "h2", "h2-root-provider-payload-sentinel");
        tracing::debug!(
            target: "h2::proto::streams",
            "h2-goaway-provider-payload-sentinel"
        );
        tracing::debug!(
            target: "h2::codec::framed_read",
            "h2-frame-provider-payload-sentinel"
        );
        tracing::debug!(target: "pokrov::logging_test", "normal-debug-sentinel");
        pokrov_runtime::observability::log_lifecycle_event(
            "runtime",
            "startup",
            Some("req-h2-filter"),
            "ready",
        );
    });

    let logs = String::from_utf8(captured.lock().expect("writer lock").clone())
        .expect("captured logs should be utf-8");

    assert!(logs.contains("\"action\":\"startup\""));
    assert!(logs.contains("normal-debug-sentinel"));
    assert!(!logs.contains("h2-root-provider-payload-sentinel"));
    assert!(!logs.contains("h2-goaway-provider-payload-sentinel"));
    assert!(!logs.contains("h2-frame-provider-payload-sentinel"));
}

#[derive(Clone)]
struct SharedWriter {
    buf: Arc<Mutex<Vec<u8>>>,
}

impl<'a> MakeWriter<'a> for SharedWriter {
    type Writer = BufferGuard;

    fn make_writer(&'a self) -> Self::Writer {
        BufferGuard { buf: self.buf.clone() }
    }
}

struct BufferGuard {
    buf: Arc<Mutex<Vec<u8>>>,
}

impl io::Write for BufferGuard {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.buf.lock().expect("writer lock").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
