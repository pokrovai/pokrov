//! Shared scrub, policy and restoration pass for native SSE frame remainders.
//!
//! The assembled field of a text or tool event is processed by its owning
//! state. Every other member of the same frame is held out of that pass and
//! processed here before the assembled field is reinserted and released.

use serde_json::Value;

use super::super::{output::ApprovedNativeValue, NativeOutputPolicy};
use super::{
    output_failure_kind, staging_output_cap, NativeFrame, NativeStreamFailure,
    NativeStreamFailureKind, NativeStreamObservations,
};

/// One segment of a held JSON field path.
#[derive(Clone, Copy, Debug)]
pub(crate) enum FieldSegment {
    Key(&'static str),
    Index(usize),
}

/// Approved field text removed before a frame pass and reinserted after it.
pub(crate) struct HeldField {
    pub(crate) path: Vec<FieldSegment>,
    pub(crate) text: String,
}

/// Processes the non-assembled remainder of one frame and reinserts the
/// already approved held fields after the pass.
pub(crate) fn process_frame_remainder(
    frame: &mut NativeFrame,
    held: &[HeldField],
    policy: &NativeOutputPolicy,
    observations: &mut NativeStreamObservations,
) -> Result<(), NativeStreamFailure> {
    if held
        .iter()
        .any(|field| !field_is_string(frame.value(), &field.path))
    {
        return Err(NativeStreamFailure::new(
            NativeStreamFailureKind::InvalidFrame,
            *observations,
        ));
    }
    let Some(output_budget) = staging_output_cap(frame.source_bytes()) else {
        return Err(NativeStreamFailure::new(
            NativeStreamFailureKind::InputLimit,
            *observations,
        ));
    };
    let mut value = std::mem::replace(frame.value_mut(), Value::Null);
    take_held_fields(&mut value, held).map_err(|_| {
        NativeStreamFailure::new(NativeStreamFailureKind::InvalidFrame, *observations)
    })?;
    match policy.process_remainder_value(value, Some(output_budget)) {
        Ok(ApprovedNativeValue {
            value: mut remainder,
            final_action,
            rule_hits_total,
            restoration,
        }) => {
            put_held_fields(&mut remainder, held).map_err(|_| {
                NativeStreamFailure::new(NativeStreamFailureKind::InvalidFrame, *observations)
            })?;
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
            let kind = output_failure_kind(failure.cause);
            Err(NativeStreamFailure::new(kind, next))
        }
    }
}

/// Takes every held field out before the remainder pass so policy cannot
/// re-evaluate already released text; missing or non-string paths fail closed.
pub(crate) fn take_held_fields(value: &mut Value, held: &[HeldField]) -> Result<(), ()> {
    for field in held {
        take_field(value, &field.path)?;
    }
    Ok(())
}

/// Reinserts approved held text after the remainder pass so repeated
/// representations carry exactly the released concatenation.
pub(crate) fn put_held_fields(value: &mut Value, held: &[HeldField]) -> Result<(), ()> {
    for field in held {
        put_field(value, &field.path, Value::String(field.text.clone()))?;
    }
    Ok(())
}

fn field_is_string(value: &Value, path: &[FieldSegment]) -> bool {
    let Some((last, parents)) = path.split_last() else {
        return false;
    };
    let mut current = value;
    for segment in parents {
        let next = match segment {
            FieldSegment::Key(key) => current.as_object().and_then(|object| object.get(*key)),
            FieldSegment::Index(index) => current.as_array().and_then(|array| array.get(*index)),
        };
        let Some(next) = next else {
            return false;
        };
        current = next;
    }
    match last {
        FieldSegment::Key(key) => current
            .as_object()
            .and_then(|object| object.get(*key))
            .is_some_and(Value::is_string),
        FieldSegment::Index(index) => current
            .as_array()
            .and_then(|array| array.get(*index))
            .is_some_and(Value::is_string),
    }
}

fn take_field(value: &mut Value, path: &[FieldSegment]) -> Result<(), ()> {
    let (last, parents) = path.split_last().ok_or(())?;
    let mut current = value;
    for segment in parents {
        current = match segment {
            FieldSegment::Key(key) => {
                current.as_object_mut().ok_or(())?.get_mut(*key).ok_or(())?
            }
            FieldSegment::Index(index) => {
                current.as_array_mut().ok_or(())?.get_mut(*index).ok_or(())?
            }
        };
    }
    match last {
        FieldSegment::Key(key) => {
            let object = current.as_object_mut().ok_or(())?;
            if !object.get(*key).is_some_and(Value::is_string) {
                return Err(());
            }
            object.remove(*key);
        }
        FieldSegment::Index(index) => {
            let slot = current.as_array_mut().ok_or(())?.get_mut(*index).ok_or(())?;
            if !slot.is_string() {
                return Err(());
            }
            *slot = Value::Null;
        }
    }
    Ok(())
}

fn put_field(value: &mut Value, path: &[FieldSegment], replacement: Value) -> Result<(), ()> {
    let (last, parents) = path.split_last().ok_or(())?;
    let mut current = value;
    for segment in parents {
        current = match segment {
            FieldSegment::Key(key) => {
                current.as_object_mut().ok_or(())?.get_mut(*key).ok_or(())?
            }
            FieldSegment::Index(index) => {
                current.as_array_mut().ok_or(())?.get_mut(*index).ok_or(())?
            }
        };
    }
    match last {
        FieldSegment::Key(key) => {
            current
                .as_object_mut()
                .ok_or(())?
                .insert((*key).to_string(), replacement);
        }
        FieldSegment::Index(index) => {
            let slot = current.as_array_mut().ok_or(())?.get_mut(*index).ok_or(())?;
            *slot = replacement;
        }
    }
    Ok(())
}
