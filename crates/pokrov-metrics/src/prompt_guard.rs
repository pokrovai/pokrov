//! Bounded prompt-guard dispatch metrics.
//!
//! The collector aggregates by the closed `(outcome, reason)` pair only. Guard
//! IDs, routes, models, requests and provider values are deliberately absent
//! so the series count stays fixed and no identifying data is exported.

use prometheus::{IntCounterVec, Opts};

use crate::hooks::{GuardDispatchOutcome, GuardDispatchReason};

/// Metric name shared by construction, registration and tests.
pub(crate) const PROMPT_GUARD_DISPATCHES_TOTAL: &str = "pokrov_prompt_guard_dispatches_total";

/// The three valid label pairs, in stable order.
const BOUNDED_PAIRS: [(GuardDispatchOutcome, GuardDispatchReason); 3] = [
    (GuardDispatchOutcome::Sent, GuardDispatchReason::None),
    (GuardDispatchOutcome::Omitted, GuardDispatchReason::UnsupportedCarrier),
    (GuardDispatchOutcome::Omitted, GuardDispatchReason::IncompatibleClientShape),
];

/// Builds the labeled counter vector.
pub(crate) fn counter() -> Result<IntCounterVec, prometheus::Error> {
    IntCounterVec::new(
        Opts::new(
            PROMPT_GUARD_DISPATCHES_TOTAL,
            "Total effective prompt-guard dispatches by outcome/reason",
        ),
        &["outcome", "reason"],
    )
}

/// Pre-seeds the complete valid pair set so zero-dispatch runs render explicit
/// zero series instead of an empty (vacuously passing) set.
pub(crate) fn preseed(counter: &IntCounterVec) {
    for (outcome, reason) in BOUNDED_PAIRS {
        counter.with_label_values(&[outcome.as_str(), reason.as_str()]);
    }
}

/// Records one effective guard for one actual upstream attempt.
pub(crate) fn record(
    counter: &IntCounterVec,
    outcome: GuardDispatchOutcome,
    reason: GuardDispatchReason,
) {
    counter.with_label_values(&[outcome.as_str(), reason.as_str()]).inc();
}

#[cfg(test)]
mod tests {
    use crate::hooks::{GuardDispatchOutcome, GuardDispatchReason, RuntimeMetricsHooks};
    use crate::registry::RuntimeMetricsRegistry;

    #[test]
    fn exposes_only_bounded_prompt_guard_dispatch_pairs() {
        let registry = RuntimeMetricsRegistry::default();
        registry.on_prompt_guard_dispatch(GuardDispatchOutcome::Sent, GuardDispatchReason::None);

        let rendered = registry.render_prometheus().expect("metrics should render");
        let lines: Vec<&str> = rendered
            .lines()
            .filter(|line| line.starts_with(super::PROMPT_GUARD_DISPATCHES_TOTAL))
            .collect();
        assert_eq!(lines.len(), 3, "exactly the three bounded pairs must exist: {lines:?}");
        for (outcome, reason) in [
            ("sent", "none"),
            ("omitted", "unsupported_carrier"),
            ("omitted", "incompatible_client_shape"),
        ] {
            let expected = format!(
                "{}{{outcome=\"{outcome}\",reason=\"{reason}\"}}",
                super::PROMPT_GUARD_DISPATCHES_TOTAL
            );
            assert!(
                lines.iter().any(|line| line.starts_with(&expected)),
                "missing bounded pair {outcome}/{reason}: {lines:?}"
            );
        }
        assert!(
            lines.iter().any(|line| {
                line.contains("outcome=\"sent\",reason=\"none\"") && line.ends_with(" 1")
            }),
            "sent/none must increment once: {lines:?}"
        );
        for line in lines {
            for forbidden in ["request_id=", "route=", "guard_id=", "model=", "provider="] {
                assert!(
                    !line.contains(forbidden),
                    "guard dispatch metrics must not label {forbidden}: {line}"
                );
            }
        }
    }
}
