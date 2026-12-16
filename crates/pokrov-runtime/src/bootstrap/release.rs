use time::OffsetDateTime;

use crate::release_evidence::{
    collect_artifact_checksums, write_release_evidence, ArtifactChecksum, GateStatus,
    OperationalEvidence, PerformanceEvidence, ReleaseEvidence, SecurityEvidence,
};

use super::{BootstrapArgs, BootstrapError};

pub(super) fn generate_release_evidence(args: BootstrapArgs) -> Result<(), BootstrapError> {
    let output_path = args.release_evidence_output.as_ref().ok_or_else(|| {
        BootstrapError::InvalidArguments("expected --release-evidence-output <path>".to_string())
    })?;
    let release_id = args
        .release_id
        .unwrap_or_else(|| format!("release-{}", OffsetDateTime::now_utc().unix_timestamp()));
    let git_commit = resolve_git_commit();
    let mut artifacts =
        collect_artifact_checksums(&args.evidence_artifacts).map_err(BootstrapError::EvidenceIo)?;
    if artifacts.is_empty() {
        artifacts
            .push(ArtifactChecksum { path: "placeholder".to_string(), sha256: "0".repeat(64) });
    }

    let evidence = ReleaseEvidence::build(
        release_id,
        git_commit,
        "manual".to_string(),
        PerformanceEvidence {
            runs: 3,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            throughput_rps: 0.0,
            startup_seconds: 0.0,
            pass: false,
        },
        SecurityEvidence {
            invalid_auth: GateStatus::Fail,
            rate_limit_abuse: GateStatus::Fail,
            log_safety: GateStatus::Fail,
            secret_handling: GateStatus::Fail,
            pass: false,
        },
        OperationalEvidence {
            metrics_coverage_percent: 0,
            readiness_behavior: GateStatus::Fail,
            graceful_shutdown_behavior: GateStatus::Fail,
            observability_behavior: GateStatus::Fail,
            pass: false,
        },
        artifacts,
        vec![
            "Evidence file was generated before verification steps were provided".to_string(),
            "Populate performance/security/operational sections from validated test outputs"
                .to_string(),
        ],
    );

    write_release_evidence(output_path, &evidence).map_err(BootstrapError::EvidenceIo)
}

fn resolve_git_commit() -> String {
    std::process::Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "0000000".to_string())
}
