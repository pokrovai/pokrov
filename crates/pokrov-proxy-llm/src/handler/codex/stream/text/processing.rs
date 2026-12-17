//! Bounded scrub, policy and restoration passes for one text field.

use pokrov_core::rehydrate::{rehydrate_text_bounded, RehydrateReport};
use serde_json::Value;

use super::super::super::NativeOutputPolicy;
use super::super::{
    output_failure_kind, staging_output_cap, NativeStreamFailure, NativeStreamFailureKind,
    PendingEvents,
};
use super::{NativeTextState, TextField};

impl NativeTextState {
    pub(super) fn stream_piece(
        &mut self,
        field: &mut TextField,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        self.scrub_stream(field, policy)?;
        loop {
            let source_bytes = {
                let Some(front) = field.frames.front() else {
                    break;
                };
                if front.raw_held != 0 {
                    break;
                }
                front.source_bytes
            };
            let frame_budget = staging_output_cap(source_bytes)
                .ok_or_else(|| self.failure(NativeStreamFailureKind::InputLimit))?;
            if !field.frames.front().expect("front frame exists").policy_done {
                let scrubbed = {
                    let frame = field.frames.front_mut().expect("front frame exists");
                    std::mem::take(&mut frame.scrubbed)
                };
                let evaluated = self.evaluate_piece(scrubbed, policy, frame_budget)?;
                self.append_bounded(&mut field.restore_carry, &evaluated)?;
                field
                    .frames
                    .front_mut()
                    .expect("front frame exists")
                    .policy_done = true;
            }
            let restore_cut = policy.rehydration.safe_prefix_len(&field.restore_carry);
            if restore_cut > 0 {
                let tail = field.restore_carry.split_off(restore_cut);
                let prefix = std::mem::replace(&mut field.restore_carry, tail);
                let restored = self.restore_piece(prefix, policy, frame_budget)?;
                let frame = field.frames.front_mut().expect("front frame exists");
                self.append_bounded(&mut frame.piece, &restored)?;
            }
            let flush_now = field.frames.len() > 1
                || (field.raw_carry.is_empty() && field.restore_carry.is_empty());
            if !flush_now {
                break;
            }
            let frame = field.frames.pop_front().expect("front frame exists");
            field.approved.push_str(&frame.piece);
            self.rewrite_delta(frame.slot, frame.piece, pending, policy)?;
        }
        Ok(())
    }

    fn evaluate_piece(
        &mut self,
        piece: String,
        policy: &NativeOutputPolicy,
        budget: usize,
    ) -> Result<String, NativeStreamFailure> {
        if !policy.enabled {
            return Ok(piece);
        }
        match policy.evaluate_text_piece(&piece, Some(budget)) {
            Ok(approved) => {
                self.observations
                    .record_policy(approved.final_action, approved.rule_hits_total);
                Ok(approved.text)
            }
            Err(failure) => {
                let kind = output_failure_kind(failure.cause);
                let mut observations = self.observations;
                observations.record_policy(failure.final_action, failure.rule_hits_total);
                observations.record_restoration(failure.restoration);
                Err(NativeStreamFailure::new(kind, observations))
            }
        }
    }

    fn restore_piece(
        &mut self,
        piece: String,
        policy: &NativeOutputPolicy,
        budget: usize,
    ) -> Result<String, NativeStreamFailure> {
        if policy.rehydration.is_empty() {
            return Ok(piece);
        }
        let (restored, report) = rehydrate_text_bounded(&piece, &policy.rehydration, budget)
            .map_err(|_| self.failure(NativeStreamFailureKind::InputLimit))?;
        self.observations.record_restoration(report);
        Ok(restored)
    }

    fn append_bounded(
        &self,
        target: &mut String,
        text: &str,
    ) -> Result<(), NativeStreamFailure> {
        if target.len().checked_add(text.len()).is_none_or(|len| len > self.max_retained_bytes) {
            return Err(self.failure(NativeStreamFailureKind::InputLimit));
        }
        target.push_str(text);
        Ok(())
    }

    fn scrub_stream(
        &mut self,
        field: &mut TextField,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        let cut = policy.scrubber.safe_prefix_len(&field.raw_carry);
        if cut == 0 {
            return Ok(());
        }
        let tail = field.raw_carry.split_off(cut);
        let prefix = std::mem::replace(&mut field.raw_carry, tail);
        self.scrub_prefix(field, cut, prefix, policy)
    }

    fn scrub_prefix(
        &mut self,
        field: &mut TextField,
        cut: usize,
        prefix: String,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        let (redacted, replaced) = match policy.scrubber.redact_str(&prefix) {
            std::borrow::Cow::Borrowed(_) => (prefix, false),
            std::borrow::Cow::Owned(value) => (value, true),
        };
        let mut remaining = cut;
        if !replaced {
            let mut offset = 0usize;
            for frame in field.frames.iter_mut() {
                if remaining == 0 {
                    break;
                }
                if frame.raw_held == 0 {
                    continue;
                }
                let take = frame.raw_held.min(remaining);
                let end = offset + take;
                self.append_bounded(&mut frame.scrubbed, &redacted[offset..end])?;
                frame.raw_held -= take;
                offset = end;
                remaining -= take;
            }
        } else {
            // A credential replaced inside the drained prefix can span source
            // frames; attribute the merged redaction to the first frame still
            // holding source bytes and only consume the later frames' held bytes.
            let mut assigned = false;
            for frame in field.frames.iter_mut() {
                if remaining == 0 {
                    break;
                }
                if frame.raw_held == 0 {
                    continue;
                }
                let take = frame.raw_held.min(remaining);
                frame.raw_held -= take;
                remaining -= take;
                if !assigned {
                    self.append_bounded(&mut frame.scrubbed, &redacted)?;
                    assigned = true;
                }
            }
            if !assigned {
                return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
            }
        }
        if remaining != 0 {
            return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
        }
        Ok(())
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
                let kind = output_failure_kind(failure.cause);
                let mut observations = self.observations;
                observations.record_policy(failure.final_action, failure.rule_hits_total);
                observations.record_restoration(failure.restoration);
                Err(NativeStreamFailure::new(kind, observations))
            }
        }
    }

    pub(super) fn flush_field(
        &mut self,
        field: TextField,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<String, NativeStreamFailure> {
        let budget_source = field.raw.len();
        self.flush_field_inner(field, budget_source, pending, policy)
    }

    pub(super) fn flush_field_owned(
        &mut self,
        mut field: TextField,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<(String, String), NativeStreamFailure> {
        let budget_source = field.raw.len();
        let raw = std::mem::take(&mut field.raw);
        let approved = self.flush_field_inner(field, budget_source, pending, policy)?;
        Ok((raw, approved))
    }

    fn flush_field_inner(
        &mut self,
        mut field: TextField,
        budget_source: usize,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<String, NativeStreamFailure> {
        if !field.raw_carry.is_empty() {
            let raw = std::mem::take(&mut field.raw_carry);
            let cut = raw.len();
            self.scrub_prefix(&mut field, cut, raw, policy)?;
        }
        if field.frames.iter().any(|frame| frame.raw_held != 0) {
            return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
        }
        let budget = staging_output_cap(budget_source)
            .ok_or_else(|| self.failure(NativeStreamFailureKind::InputLimit))?;
        if field.frames.is_empty() {
            if !field.restore_carry.is_empty() {
                return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
            }
            return Ok(field.approved);
        }
        while !field.frames.is_empty() {
            let last = field.frames.len() == 1;
            if !field.frames.front().expect("front frame exists").policy_done {
                let scrubbed = {
                    let frame = field.frames.front_mut().expect("front frame exists");
                    std::mem::take(&mut frame.scrubbed)
                };
                let evaluated = self.evaluate_piece(scrubbed, policy, budget)?;
                self.append_bounded(&mut field.restore_carry, &evaluated)?;
                field
                    .frames
                    .front_mut()
                    .expect("front frame exists")
                    .policy_done = true;
            }
            let restore_cut = policy.rehydration.safe_prefix_len(&field.restore_carry);
            if restore_cut > 0 {
                let tail = field.restore_carry.split_off(restore_cut);
                let prefix = std::mem::replace(&mut field.restore_carry, tail);
                let restored = self.restore_piece(prefix, policy, budget)?;
                let frame = field.frames.front_mut().expect("front frame exists");
                self.append_bounded(&mut frame.piece, &restored)?;
            }
            if last && !field.restore_carry.is_empty() {
                let remaining = std::mem::take(&mut field.restore_carry);
                let restored = self.restore_piece(remaining, policy, budget)?;
                let frame = field.frames.front_mut().expect("front frame exists");
                self.append_bounded(&mut frame.piece, &restored)?;
            }
            let frame = field.frames.pop_front().expect("front frame exists");
            field.approved.push_str(&frame.piece);
            self.rewrite_delta(frame.slot, frame.piece, pending, policy)?;
        }
        if !field.restore_carry.is_empty() {
            return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
        }
        Ok(field.approved)
    }
}
