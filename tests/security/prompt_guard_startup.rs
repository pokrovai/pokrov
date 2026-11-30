use std::{
    error::Error as StdError,
    io,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
};

use pokrov_config::{error::ConfigError, loader::load_runtime_config};
use tempfile::NamedTempFile;
use tracing_subscriber::fmt::MakeWriter;

const BASE_CONFIG: &str = r#"server:
  host: 127.0.0.1
  port: 0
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
sanitization:
  enabled: false
llm:
  providers:
    - id: openai
      base_url: https://api.openai.com/v1
      auth:
        api_key: env:OPENAI_API_KEY
      enabled: true
  routes:
    - model: gpt-4o-mini
      provider_id: openai
      enabled: true
  defaults:
    profile_id: strict
    output_sanitization: false
  prompt_guards:
    definitions:
      - id: guard-a
        precedence: client-first
        text: "{definition_text}"
"#;

fn guarded_config(definition_text: &str) -> String {
    BASE_CONFIG.replace("{definition_text}", definition_text)
}

fn write_config(content: &str) -> PathBuf {
    let mut file = NamedTempFile::new().expect("config file should be created");
    std::io::Write::write_all(&mut file, content.as_bytes())
        .expect("config file should be written");
    file.into_temp_path().keep().expect("config path should persist")
}

fn assert_no_sentinels_in_error(error: &ConfigError, sentinels: &[&str]) {
    let mut rendered = vec![format!("{error}"), format!("{error:?}")];
    let mut source = StdError::source(error);
    while let Some(current) = source {
        rendered.push(format!("{current}"));
        rendered.push(format!("{current:?}"));
        source = StdError::source(current);
    }

    for text in rendered {
        for sentinel in sentinels {
            assert!(
                !text.contains(sentinel),
                "sentinel {sentinel:?} leaked through {text:?}"
            );
        }
    }
}

fn capture_startup_logs(path: &Path) -> String {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let writer = SharedWriter { buf: captured.clone() };
    let subscriber = pokrov_runtime::observability::json_subscriber_with_writer("info", writer);

    let result = tracing::subscriber::with_default(subscriber, || load_runtime_config(path));
    assert!(result.is_err(), "invalid configuration must fail startup loading");

    let bytes = captured.lock().expect("log lock").clone();
    String::from_utf8(bytes).expect("captured logs should be utf-8")
}

fn run_startup_process(path: &Path) -> std::process::Output {
    // Re-execute this test binary as a fresh process. The probe test exercises
    // the real bootstrap loading path and prints the startup error exactly as
    // the runtime binary does, avoiding nested Cargo invocations.
    let executable = std::env::current_exe().expect("current test executable");
    Command::new(executable)
        .args([
            "--exact",
            "prompt_guard_startup::prompt_guard_startup_process_probe",
            "--ignored",
            "--nocapture",
        ])
        .env("POKROV_STARTUP_PROBE_CONFIG", path)
        .output()
        .expect("startup probe process should start")
}

#[tokio::test]
#[ignore = "subprocess helper for prompt_guard_full_startup_error_never_echoes_yaml"]
async fn prompt_guard_startup_process_probe() {
    let path = std::env::var_os("POKROV_STARTUP_PROBE_CONFIG")
        .expect("probe config path must be provided");
    let args = pokrov_runtime::bootstrap::BootstrapArgs {
        config_path: Some(PathBuf::from(path)),
        release_evidence_output: None,
        release_id: None,
        evidence_artifacts: Vec::new(),
    };

    let error = pokrov_runtime::bootstrap::run(args)
        .await
        .expect_err("probe configuration must fail startup");
    pokrov_runtime::observability::log_fatal_error(&error);
    std::process::exit(1);
}

#[test]
fn prompt_guard_full_startup_error_never_echoes_yaml() {
    let mut cases = Vec::new();

    let syntax_inside = guarded_config("SYNTAX-INSIDE-SENTINEL")
        .replace("\"SYNTAX-INSIDE-SENTINEL\"", "\"SYNTAX-INSIDE-SENTINEL");
    cases.push(("syntax inside guard value", syntax_inside, vec!["SYNTAX-INSIDE-SENTINEL"]));

    let syntax_outside =
        format!("{}outside_guard_syntax: [\n", guarded_config("OUTSIDE-SYNTAX-BODY-SENTINEL"));
    cases.push((
        "syntax outside guard visitors",
        syntax_outside,
        vec!["OUTSIDE-SYNTAX-BODY-SENTINEL"],
    ));

    let unknown_key = guarded_config("UNKNOWN-BODY-SENTINEL").replace(
        "  prompt_guards:\n",
        "  prompt_guards:\n    builtin_precedence: UNKNOWN-KEY-SENTINEL\n",
    );
    cases.push((
        "unknown guard key",
        unknown_key,
        vec!["UNKNOWN-BODY-SENTINEL", "UNKNOWN-KEY-SENTINEL"],
    ));

    let wrong_type = guarded_config("WRONG-TYPE-BODY-SENTINEL").replace(
        "    output_sanitization: false\n",
        "    output_sanitization: false\n    guards: WRONG-TYPE-SENTINEL\n",
    );
    cases.push((
        "wrong guard type",
        wrong_type,
        vec!["WRONG-TYPE-BODY-SENTINEL", "WRONG-TYPE-SENTINEL"],
    ));

    let wrong_enum = guarded_config("WRONG-ENUM-BODY-SENTINEL").replace(
        "precedence: client-first",
        "precedence: WRONG-ENUM-SENTINEL",
    );
    cases.push((
        "wrong guard enum",
        wrong_enum,
        vec!["WRONG-ENUM-BODY-SENTINEL", "WRONG-ENUM-SENTINEL"],
    ));

    let unknown_reference = guarded_config("SEMANTIC-REF-BODY-SENTINEL").replace(
        "    output_sanitization: false\n",
        "    output_sanitization: false\n    guards: [semantic-ref-sentinel]\n",
    );
    cases.push((
        "unknown guard reference",
        unknown_reference,
        vec!["SEMANTIC-REF-BODY-SENTINEL", "semantic-ref-sentinel"],
    ));

    let reserved_prefix =
        guarded_config("SEMANTIC-PREFIX-SENTINEL [[PKV-GUARD:CLIENT]]");
    cases.push((
        "reserved framing prefix",
        reserved_prefix,
        vec!["SEMANTIC-PREFIX-SENTINEL", "[[PKV-GUARD:"],
    ));

    for (case_name, content, sentinels) in cases {
        let path = write_config(&content);

        let error = load_runtime_config(&path)
            .expect_err("invalid YAML or guard configuration must fail loading");
        assert_no_sentinels_in_error(&error, &sentinels);
        assert!(
            StdError::source(&error).is_none(),
            "{case_name} must not expose a chained parser source"
        );

        let logs = capture_startup_logs(&path);
        for sentinel in &sentinels {
            assert!(
                !logs.contains(sentinel),
                "{case_name} leaked {sentinel:?} through startup logs: {logs:?}"
            );
        }

        let output = run_startup_process(&path);
        assert!(
            !output.status.success(),
            "{case_name} must fail the runtime process"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("invalid YAML configuration")
                || stderr.contains("config validation failed"),
            "{case_name} must report a fixed startup diagnostic: {stderr}"
        );
        assert!(
            stderr.contains("\"timestamp\":"),
            "{case_name} fatal startup diagnostics must stay timestamped: {stderr}"
        );
        for sentinel in &sentinels {
            assert!(
                !stdout.contains(sentinel),
                "{case_name} leaked {sentinel:?} through process stdout: {stdout:?}"
            );
            assert!(
                !stderr.contains(sentinel),
                "{case_name} leaked {sentinel:?} through process stderr: {stderr:?}"
            );
        }
    }

    // Diagnostic configuration output keeps the body redacted.
    let path = write_config(&guarded_config("DIAGNOSTIC-BODY-SENTINEL"));
    let config = load_runtime_config(&path).expect("valid guard configuration must load");
    let rendered = format!("{config:?}");
    assert!(!rendered.contains("DIAGNOSTIC-BODY-SENTINEL"));
    assert!(rendered.contains("<redacted>"));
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
