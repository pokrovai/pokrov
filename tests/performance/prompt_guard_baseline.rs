//! Release-baseline workload and startup evidence for prompt guards.
//!
//! Both tests are compiled only for release builds (see `tests/performance.rs`),
//! so debug CI never executes the 6,000-request workload or spawns the release
//! runtime. Each endpoint and placement is measured and reported separately;
//! values are never pooled.

use std::{
    net::TcpListener,
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use reqwest::{StatusCode, Url};
use serde_json::Value;
use tempfile::NamedTempFile;

use super::{
    llm_proxy_test_support::{
        start_mock_provider, write_runtime_config, MockProviderMode,
    },
    prompt_guard_baseline_test_support::{
        assert_captured_placement, cases, request, runtime_config, RUNTIME_KEY,
    },
};

const WARM_REQUESTS: usize = 50;
const MEASURED_REQUESTS: usize = 1_000;
const CONCURRENCY: usize = 16;
const P95_BUDGET: Duration = Duration::from_millis(50);
const P99_BUDGET: Duration = Duration::from_millis(100);
const MIN_SUCCESSFUL_RPS: f64 = 500.0;
const STARTUP_BUDGET: Duration = Duration::from_secs(5);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(5);

async fn send_once(
    client: &reqwest::Client,
    url: &Url,
    body: &Value,
) -> Result<Duration, String> {
    let started = Instant::now();
    let response = client
        .post(url.clone())
        .header("authorization", format!("Bearer {RUNTIME_KEY}"))
        .json(body)
        .send()
        .await
        .map_err(|error| format!("transport error: {error}"))?;
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .map_err(|error| format!("response body error: {error}"))?;
    if status != StatusCode::OK {
        let preview: String = String::from_utf8_lossy(&bytes).chars().take(160).collect();
        return Err(format!("status {status}: {preview}"));
    }
    Ok(started.elapsed())
}

struct Measurement {
    durations: Vec<Duration>,
    failures: Vec<String>,
    elapsed: Duration,
}

async fn measure_workload(client: &reqwest::Client, url: &Url, body: &Value) -> Measurement {
    let started = Instant::now();
    let next = Arc::new(AtomicUsize::new(0));
    let mut workers = Vec::with_capacity(CONCURRENCY);
    for _ in 0..CONCURRENCY {
        let client = client.clone();
        let url = url.clone();
        let body = body.clone();
        let next = Arc::clone(&next);
        workers.push(tokio::spawn(async move {
            let mut durations = Vec::new();
            let mut failures = Vec::new();
            loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= MEASURED_REQUESTS {
                    break;
                }
                match send_once(&client, &url, &body).await {
                    Ok(duration) => durations.push(duration),
                    Err(error) => failures.push(error),
                }
            }
            (durations, failures)
        }));
    }

    let mut durations = Vec::with_capacity(MEASURED_REQUESTS);
    let mut failures = Vec::new();
    for worker in workers {
        let (worker_durations, worker_failures) =
            worker.await.expect("measurement worker must not panic");
        durations.extend(worker_durations);
        failures.extend(worker_failures);
    }
    let elapsed = started.elapsed();
    durations.sort_unstable();
    Measurement { durations, failures, elapsed }
}

/// Nearest-rank percentile over sorted samples.
fn percentile(sorted: &[Duration], percent: usize) -> Duration {
    assert!(!sorted.is_empty(), "percentiles require at least one sample");
    let rank = (sorted.len() * percent).div_ceil(100);
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prompt_guard_baseline_workload_meets_v1_nfr() {
    let provider = start_mock_provider(MockProviderMode::fixed_success()).await;
    let config_path = write_runtime_config(&runtime_config(&provider.base_url, 0));
    let handle = pokrov_runtime::bootstrap::spawn_runtime_for_tests(config_path)
        .await
        .expect("runtime should start");
    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(CONCURRENCY)
        .timeout(Duration::from_secs(10))
        .build()
        .expect("workload client should build");

    for case in cases() {
        let url = Url::parse(&format!("{}{}", handle.base_url(), case.endpoint.path()))
            .expect("endpoint URL should parse");
        let body = request(case);
        let captures_before = provider.request_count();

        send_once(&client, &url, &body).await.unwrap_or_else(|error| {
            panic!("{}: placement warm request failed: {error}", case.label())
        });
        assert_eq!(
            provider.request_count(),
            captures_before + 1,
            "{}: placement warm request must reach the provider once",
            case.label()
        );
        let captures = provider.captured_requests().await;
        let capture = captures.last().expect("placement warm request must be captured");
        assert_captured_placement(capture, case);

        for warm_index in 1..WARM_REQUESTS {
            send_once(&client, &url, &body).await.unwrap_or_else(|error| {
                panic!("{}: warm request {warm_index} failed: {error}", case.label())
            });
        }

        let measurement = measure_workload(&client, &url, &body).await;
        let successes = measurement.durations.len();
        let failures = measurement.failures.len();
        let p95 = percentile(&measurement.durations, 95);
        let p99 = percentile(&measurement.durations, 99);
        let rps = successes as f64 / measurement.elapsed.as_secs_f64();

        println!(
            "prompt_guard_baseline_workload case={} endpoint={} placement={} warm={} measured={} concurrency={} failures={} elapsed_ms={:.3} p95_ms={:.3} p99_ms={:.3} rps={:.1} percentile=nearest-rank build=release",
            case.label(),
            case.endpoint.path(),
            case.placement.label(),
            WARM_REQUESTS,
            MEASURED_REQUESTS,
            CONCURRENCY,
            failures,
            millis(measurement.elapsed),
            millis(p95),
            millis(p99),
            rps,
        );

        assert_eq!(
            failures, 0,
            "{}: every measured request must succeed; first failure: {:?}",
            case.label(),
            measurement.failures.first()
        );
        assert_eq!(
            successes, MEASURED_REQUESTS,
            "{}: every measured request must complete through body consumption",
            case.label()
        );
        assert!(
            p95 <= P95_BUDGET,
            "{}: p95 must be <= {}ms, got {:.3}ms",
            case.label(),
            P95_BUDGET.as_millis(),
            millis(p95)
        );
        assert!(
            p99 <= P99_BUDGET,
            "{}: p99 must be <= {}ms, got {:.3}ms",
            case.label(),
            P99_BUDGET.as_millis(),
            millis(p99)
        );
        assert!(
            rps >= MIN_SUCCESSFUL_RPS,
            "{}: successful RPS must be >= {MIN_SUCCESSFUL_RPS}, got {rps:.1}",
            case.label()
        );
    }

    handle.shutdown().await.expect("shutdown should succeed");
    provider.shutdown().await;
}

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("ephemeral listener should bind");
    listener.local_addr().expect("ephemeral listener should expose an address").port()
}

fn spawn_release_runtime(binary: &Path, config_path: &Path, log: &NamedTempFile) -> Child {
    let stdout = log.reopen().expect("runtime stdout log should reopen");
    let stderr = stdout.try_clone().expect("runtime stderr log should clone");
    Command::new(binary)
        .arg("--config")
        .arg(config_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .unwrap_or_else(|error| panic!("failed to spawn {}: {error}", binary.display()))
}

async fn wait_until_ready(
    child: &mut Child,
    client: &reqwest::Client,
    ready_url: &str,
    started: Instant,
) -> Result<Duration, String> {
    loop {
        if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
            return Err(format!("runtime exited before readiness with {status}"));
        }
        if let Ok(response) = client.get(ready_url).send().await {
            if response.status().is_success() {
                return Ok(started.elapsed());
            }
        }
        if started.elapsed() > STARTUP_BUDGET {
            return Err(format!(
                "runtime was not ready within {}ms",
                STARTUP_BUDGET.as_millis()
            ));
        }
        tokio::time::sleep(READY_POLL_INTERVAL).await;
    }
}

fn process_output(log: &NamedTempFile) -> String {
    std::fs::read_to_string(log.path()).unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_guard_startup_to_ready_meets_v1_nfr() {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"));
    let binary = workspace.join("target").join("release").join("pokrov-runtime");
    assert!(
        binary.is_file(),
        "release runtime binary is missing at {}; run `cargo build --release -p pokrov-runtime` before this evidence run",
        binary.display()
    );

    let provider = start_mock_provider(MockProviderMode::fixed_success()).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(500))
        .build()
        .expect("readiness client should build");

    for case in cases() {
        let port = free_loopback_port();
        let config_path = write_runtime_config(&runtime_config(&provider.base_url, port));
        let log = NamedTempFile::new().expect("runtime log file should be created");
        let ready_url = format!("http://127.0.0.1:{port}/ready");
        let started = Instant::now();
        let mut child = spawn_release_runtime(&binary, &config_path, &log);

        let ready = wait_until_ready(&mut child, &client, &ready_url, started).await;
        let _ = child.kill();
        let _ = child.wait();

        let elapsed = match ready {
            Ok(elapsed) => elapsed,
            Err(error) => panic!(
                "{}: startup-to-ready failed: {error}\nprocess output:\n{}",
                case.label(),
                process_output(&log)
            ),
        };
        assert_eq!(
            provider.request_count(),
            0,
            "{}: readiness must stay local to configuration without provider contact",
            case.label()
        );

        println!(
            "prompt_guard_startup_to_ready case={} endpoint={} placement={} spawn_to_first_ready_ms={:.3} limit_ms={} provider_requests={} binary=target/release/pokrov-runtime",
            case.label(),
            case.endpoint.path(),
            case.placement.label(),
            millis(elapsed),
            STARTUP_BUDGET.as_millis(),
            provider.request_count(),
        );
        assert!(
            elapsed <= STARTUP_BUDGET,
            "{}: process start to first successful /ready must be <= {}ms, got {:.3}ms",
            case.label(),
            STARTUP_BUDGET.as_millis(),
            millis(elapsed)
        );
    }

    provider.shutdown().await;
}
