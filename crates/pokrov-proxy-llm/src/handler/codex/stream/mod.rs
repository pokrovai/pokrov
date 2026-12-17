//! Native Codex SSE text and reasoning processing.
//!
//! Parsed application frames carry their native identity. Text and reasoning
//! families own independent per-field state so split credentials, split
//! reversible markers and interleaved items never share a carry. Source events
//! keep monotonically ordered pending slots; only contiguous approved slots are
//! released.

use pokrov_core::{
    rehydrate::RehydrateReport,
    types::PolicyAction,
};

use super::NativeOutputFailureCause;

mod arguments;
mod driver;
mod frame;
mod pending;
mod remainder;
mod terminal;
mod text;

pub(crate) use arguments::NativeArguments;
pub(crate) use driver::native_responses_stream;
pub(crate) use frame::NativeFrame;
pub(crate) use pending::{EventSlot, PendingEvents};
pub(crate) use text::{NativeTextState, TextKind};

/// Factor and slack of the existing live-policy frame staging convention.
const STAGING_FACTOR: usize = 8;
const STAGING_SLACK_BYTES: usize = 64 * 1024;

/// Finite rendered-output budget derived from admitted input bytes using the
/// existing live-policy staging convention, with checked arithmetic.
pub(crate) fn staging_output_cap(admitted_bytes: usize) -> Option<usize> {
    admitted_bytes
        .checked_mul(STAGING_FACTOR)?
        .checked_add(STAGING_SLACK_BYTES)
}

/// Safe aggregate policy and restoration observations for one native request.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NativeStreamObservations {
    pub(crate) final_action: PolicyAction,
    pub(crate) rule_hits_total: u32,
    pub(crate) restoration: RehydrateReport,
}

impl Default for NativeStreamObservations {
    fn default() -> Self {
        Self {
            final_action: PolicyAction::Allow,
            rule_hits_total: 0,
            restoration: RehydrateReport::default(),
        }
    }
}

impl NativeStreamObservations {
    pub(crate) fn record_policy(&mut self, action: PolicyAction, hits: u32) {
        if action.strictness_rank() > self.final_action.strictness_rank() {
            self.final_action = action;
        }
        self.rule_hits_total = self.rule_hits_total.saturating_add(hits);
    }

    pub(crate) fn record_restoration(&mut self, report: RehydrateReport) {
        self.restoration.restored =
            self.restoration.restored.saturating_add(report.restored);
        self.restoration.unrestored =
            self.restoration.unrestored.saturating_add(report.unrestored);
    }

}

/// Shared bounded failure class for native SSE processing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NativeStreamFailureKind {
    PolicyBlocked,
    ProviderFailed,
    InvalidFrame,
    InputLimit,
    EvaluationFailed,
    TransportFailed,
}

/// Maps a bounded native output failure cause to its stream failure class.
pub(crate) fn output_failure_kind(cause: NativeOutputFailureCause) -> NativeStreamFailureKind {
    match cause {
        NativeOutputFailureCause::PolicyBlocked
        | NativeOutputFailureCause::PolicyStructuralConflict => {
            NativeStreamFailureKind::PolicyBlocked
        }
        NativeOutputFailureCause::CredentialStructuralConflict => {
            NativeStreamFailureKind::ProviderFailed
        }
        NativeOutputFailureCause::RestorationBudgetExceeded => {
            NativeStreamFailureKind::InputLimit
        }
        NativeOutputFailureCause::OutputBudgetExceeded
        | NativeOutputFailureCause::EvaluationFailed => {
            NativeStreamFailureKind::EvaluationFailed
        }
        NativeOutputFailureCause::MalformedContent => NativeStreamFailureKind::InvalidFrame,
    }
}

/// Bounded native stream failure with safe aggregate observations.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NativeStreamFailure {
    kind: NativeStreamFailureKind,
    observations: NativeStreamObservations,
}

impl NativeStreamFailure {
    pub(crate) fn new(
        kind: NativeStreamFailureKind,
        observations: NativeStreamObservations,
    ) -> Self {
        Self { kind, observations }
    }

    pub(crate) fn invalid_frame() -> Self {
        Self::new(
            NativeStreamFailureKind::InvalidFrame,
            NativeStreamObservations::default(),
        )
    }

    pub(crate) fn input_limit(observations: NativeStreamObservations) -> Self {
        Self::new(NativeStreamFailureKind::InputLimit, observations)
    }

    pub(crate) fn transport_failed(observations: NativeStreamObservations) -> Self {
        Self::new(NativeStreamFailureKind::TransportFailed, observations)
    }

    pub(crate) fn kind(&self) -> NativeStreamFailureKind {
        self.kind
    }

    pub(crate) fn observations(&self) -> NativeStreamObservations {
        self.observations
    }
}

#[cfg(test)]
mod arguments_tests;
#[cfg(test)]
mod custom_tests;

#[cfg(test)]
mod diagnostics_tests;
#[cfg(test)]
mod driver_cancellation_tests;
#[cfg(test)]
mod driver_policy_tests;
#[cfg(test)]
mod driver_tests;
#[cfg(test)]
mod reconciliation_tests;
#[cfg(test)]
mod remainder_tests;

#[cfg(test)]
mod terminal_tests;
#[cfg(test)]
mod text_tests;
