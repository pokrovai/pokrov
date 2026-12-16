//! Bounded scrub, policy and restoration passes for one text field.

use pokrov_core::rehydrate::{rehydrate_text_bounded, RehydrateReport};
use serde_json::Value;

use super::super::super::{NativeOutputFailureCause, NativeOutputPolicy};
use super::super::{
    staging_output_cap, NativeStreamFailure, NativeStreamFailureKind, NativeStreamObservations,
};
use super::{NativeTextState, TextField};

impl NativeTextState {
    pub(super) fn stream_disabled(
        &mut self,
        field: &mut TextField,
        policy: &NativeOutputPolicy,
    ) -> Result<String, NativeStreamFailure> {
        let scrub_cut = policy.scrubber.safe_prefix_len(&field.raw_carry);
        if scrub_cut > 0 {
            let tail = field.raw_carry.split_off(scrub_cut);
            let prefix = std::mem::replace(&mut field.raw_carry, tail);
            let redacted = match policy.scrubber.redact_str(&prefix) {
                std::borrow::Cow::Borrowed(_) => prefix,
                std::borrow::Cow::Owned(value) => value,
            };
            if field.scrubbed_carry.len().checked_add(redacted.len()).is_none_or(|len| {
                len > self.max_retained_bytes
            }) {
                return Err(self.failure(NativeStreamFailureKind::InputLimit));
            }
            field.scrubbed_carry.push_str(&redacted);
        }
        let restore_cut = policy.rehydration.safe_prefix_len(&field.scrubbed_carry);
        if restore_cut == 0 {
            return Ok(String::new());
        }
        let tail = field.scrubbed_carry.split_off(restore_cut);
        let prefix = std::mem::replace(&mut field.scrubbed_carry, tail);
        if policy.rehydration.is_empty() {
            return Ok(prefix);
        }
        let budget = staging_output_cap(field.raw.len())
            .ok_or_else(|| self.failure(NativeStreamFailureKind::InputLimit))?;
        let (restored, report) = rehydrate_text_bounded(&prefix, &policy.rehydration, budget)
            .map_err(|_| self.failure(NativeStreamFailureKind::InputLimit))?;
        self.observations.record_restoration(report);
        Ok(restored)
    }

    pub(super) fn process_complete(
        &mut self,
        text: &str,
        policy: &NativeOutputPolicy,
    ) -> Result<String, NativeStreamFailure> {
        if !policy.enabled {
            let scrubbed = policy.scrubber.redact_str(text);
            let (approved, report) = if policy.rehydration.is_empty() {
                (scrubbed.into_owned(), RehydrateReport::default())
            } else {
                let budget = staging_output_cap(text.len())
                    .ok_or_else(|| self.failure(NativeStreamFailureKind::InputLimit))?;
                rehydrate_text_bounded(&scrubbed, &policy.rehydration, budget)
                    .map_err(|_| self.failure(NativeStreamFailureKind::InputLimit))?
            };
            self.observations.record_restoration(report);
            return Ok(approved);
        }
        let budget = staging_output_cap(text.len())
            .ok_or_else(|| self.failure(NativeStreamFailureKind::EvaluationFailed))?;
        match policy.process_value(Value::String(text.to_string()), Some(budget)) {
            Ok(approved) => {
                self.observations.record_policy(approved.final_action, approved.rule_hits_total);
                self.observations.record_restoration(approved.restoration);
                approved
                    .value
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| self.failure(NativeStreamFailureKind::InvalidFrame))
            }
            Err(failure) => {
                let kind = match failure.cause {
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
                    NativeOutputFailureCause::MalformedContent => {
                        NativeStreamFailureKind::InvalidFrame
                    }
                };
                let mut observations = self.observations;
                observations.record_policy(failure.final_action, failure.rule_hits_total);
                observations.record_restoration(failure.restoration);
                Err(NativeStreamFailure::new(kind, observations))
            }
        }
    }

    pub(super) fn flush_disabled(
        field: &mut TextField,
        policy: &NativeOutputPolicy,
        observations: &mut NativeStreamObservations,
    ) -> Result<String, NativeStreamFailure> {
        if !field.raw_carry.is_empty() {
            let raw = std::mem::take(&mut field.raw_carry);
            let redacted = policy.scrubber.redact_str(&raw);
            field.scrubbed_carry.push_str(&redacted);
        }
        if field.scrubbed_carry.is_empty() {
            return Ok(String::new());
        }
        let scrubbed = std::mem::take(&mut field.scrubbed_carry);
        if policy.rehydration.is_empty() {
            return Ok(scrubbed);
        }
        let budget = staging_output_cap(field.raw.len())
            .ok_or_else(|| {
                NativeStreamFailure::new(NativeStreamFailureKind::InputLimit, *observations)
            })?;
        let (restored, report) =
            rehydrate_text_bounded(&scrubbed, &policy.rehydration, budget).map_err(|_| {
                NativeStreamFailure::new(NativeStreamFailureKind::InputLimit, *observations)
            })?;
        observations.record_restoration(report);
        Ok(restored)
    }
}
