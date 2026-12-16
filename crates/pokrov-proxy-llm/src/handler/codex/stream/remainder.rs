//! Shared scrub, policy and restoration pass for native SSE frame remainders.
//!
//! The assembled field of a text or tool event is processed by its owning
//! state. Every other member of the same frame is held out of that pass and
//! processed here before the assembled field is reinserted and released.

use serde_json::Value;

use super::super::{
    output::ApprovedNativeValue, NativeOutputFailureCause, NativeOutputPolicy,
};
use super::{
    staging_output_cap, NativeFrame, NativeStreamFailure, NativeStreamFailureKind,
    NativeStreamObservations,
};

/// Processes the non-assembled remainder of one frame and reinserts the
/// already approved assembled field when present.
pub(crate) fn process_frame_remainder(
    frame: &mut NativeFrame,
    held: Option<(&[&str], String)>,
    policy: &NativeOutputPolicy,
    observations: &mut NativeStreamObservations,
) -> Result<(), NativeStreamFailure> {
    if let Some((path, _)) = &held {
        if !field_is_string(frame.value(), path) {
            return Err(NativeStreamFailure::new(
                NativeStreamFailureKind::InvalidFrame,
                *observations,
            ));
        }
    }
    let Some(output_budget) = staging_output_cap(frame.source_bytes()) else {
        return Err(NativeStreamFailure::new(
            NativeStreamFailureKind::InputLimit,
            *observations,
        ));
    };
    let mut value = std::mem::replace(frame.value_mut(), Value::Null);
    if let Some((path, _)) = &held {
        take_field(&mut value, path);
    }
    match policy.process_remainder_value(value, Some(output_budget)) {
        Ok(ApprovedNativeValue {
            value: mut remainder,
            final_action,
            rule_hits_total,
            restoration,
        }) => {
            if let Some((path, approved)) = held {
                put_field(&mut remainder, path, Value::String(approved)).map_err(|_| {
                    NativeStreamFailure::new(NativeStreamFailureKind::InvalidFrame, *observations)
                })?;
            }
            frame.set_value(remainder).map_err(|_| {
                NativeStreamFailure::new(NativeStreamFailureKind::InvalidFrame, *observations)
            })?;
            observations.record_policy(final_action, rule_hits_total);
            observations.record_restoration(restoration);
            Ok(())
        }
        Err(failure) => {
            let mut next = *observations;
            next.record_policy(failure.final_action, failure.rule_hits_total);
            next.record_restoration(failure.restoration);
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
            Err(NativeStreamFailure::new(kind, next))
        }
    }
}

fn field_is_string(value: &Value, path: &[&str]) -> bool {
    let Some((last, parents)) = path.split_last() else {
        return false;
    };
    let mut current = value;
    for key in parents {
        let Some(next) = current.as_object().and_then(|object| object.get(*key)) else {
            return false;
        };
        current = next;
    }
    current
        .as_object()
        .and_then(|object| object.get(*last))
        .is_some_and(Value::is_string)
}

fn take_field(value: &mut Value, path: &[&str]) -> Option<Value> {
    let (last, parents) = path.split_last()?;
    let mut current = value;
    for key in parents {
        current = current.as_object_mut()?.get_mut(*key)?;
    }
    current.as_object_mut()?.remove(*last)
}

fn put_field(value: &mut Value, path: &[&str], replacement: Value) -> Result<(), ()> {
    let (last, parents) = path.split_last().ok_or(())?;
    let mut current = value;
    for key in parents {
        current = current.as_object_mut().ok_or(())?.get_mut(*key).ok_or(())?;
    }
    current
        .as_object_mut()
        .ok_or(())?
        .insert((*last).to_string(), replacement);
    Ok(())
}
