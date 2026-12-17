//! Pending argument frame rewriting with remainder processing.

use super::super::super::NativeOutputPolicy;
use super::super::{
    remainder::{process_frame_remainder, FieldSegment, HeldField}, staging_output_cap, EventSlot,
    NativeStreamFailure, PendingEvents,
};
use super::{CallKey, NativeArguments};

impl NativeArguments {
    pub(super) fn approve_item_slot(
        &mut self,
        slot: EventSlot,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
        approved: Option<String>,
    ) -> Result<(), NativeStreamFailure> {
        let held = match approved {
            Some(text) => vec![HeldField {
                path: vec![
                    FieldSegment::Key("item"),
                    FieldSegment::Key("arguments"),
                ],
                text,
            }],
            None => Vec::new(),
        };
        let frame = pending.frame_mut(slot).map_err(|failure| self.pending_failure(failure))?;
        process_frame_remainder(frame, &held, policy, &mut self.observations)?;
        self.approve_slot(pending, slot)
    }

    pub(super) fn rewrite_item_slot(
        &mut self,
        slot: EventSlot,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
        arguments: &str,
    ) -> Result<(), NativeStreamFailure> {
        let held = [HeldField {
            path: vec![
                FieldSegment::Key("item"),
                FieldSegment::Key("arguments"),
            ],
            text: arguments.to_string(),
        }];
        let frame = pending.frame_mut(slot).map_err(|failure| self.pending_failure(failure))?;
        process_frame_remainder(frame, &held, policy, &mut self.observations)
    }

    pub(super) fn rewrite_arguments_slot(
        &mut self,
        slot: EventSlot,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
        arguments: &str,
    ) -> Result<(), NativeStreamFailure> {
        let held = [HeldField {
            path: vec![FieldSegment::Key("arguments")],
            text: arguments.to_string(),
        }];
        let frame = pending.frame_mut(slot).map_err(|failure| self.pending_failure(failure))?;
        process_frame_remainder(frame, &held, policy, &mut self.observations)
    }
}

pub(super) fn resolve_delta_slots(
    state: &mut NativeArguments,
    key: &CallKey,
    pending: &mut PendingEvents,
    policy: &NativeOutputPolicy,
) -> Result<(), NativeStreamFailure> {
    let Some(mut call) = state.take_call(key) else {
        return Err(state.invalid());
    };
    let Some(approved) = call.approved.clone() else {
        return Err(state.invalid());
    };
    let mut offset = 0usize;
    for slot in call.delta_slots.iter() {
        let frame = pending.frame_mut(*slot).map_err(|failure| state.pending_failure(failure))?;
        let source_bytes = frame.source_bytes();
        let original = frame
            .value()
            .get("delta")
            .and_then(|value| value.as_str())
            .ok_or_else(|| state.invalid())?;
        let escaped_len = serde_json::to_string(original)
            .map_err(|_| state.invalid())?
            .len();
        let cap = staging_output_cap(source_bytes).ok_or_else(|| state.input_limit())?;
        let overhead = source_bytes
            .checked_sub(escaped_len)
            .ok_or_else(|| state.input_limit())?;
        let budget = cap
            .checked_sub(overhead)
            .ok_or_else(|| state.input_limit())?;
        let text = if offset < approved.len() {
            let remaining = &approved[offset..];
            let length = longest_prefix_within_budget(remaining, budget)
                .map_err(|_| state.invalid())?;
            offset += length;
            remaining[..length].to_string()
        } else {
            String::new()
        };
        let held = [HeldField {
            path: vec![FieldSegment::Key("delta")],
            text,
        }];
        process_frame_remainder(frame, &held, policy, &mut state.observations)?;
        pending.approve(*slot).map_err(|failure| state.pending_failure(failure))?;
    }
    if !call.delta_slots.is_empty() && offset < approved.len() {
        return Err(state.input_limit());
    }
    call.delta_slots.clear();
    state.put_call(key, call)
}

fn longest_prefix_within_budget(text: &str, budget: usize) -> Result<usize, ()> {
    if serde_json::to_string("").map_err(|_| ())?.len() > budget {
        return Ok(0);
    }
    let mut low = 0usize;
    let mut high = text.len();
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        let boundary = ceil_char_boundary(text, mid);
        if serde_json::to_string(&text[..boundary]).map_err(|_| ())?.len() <= budget {
            low = boundary;
        } else {
            high = floor_char_boundary(text, boundary - 1);
        }
    }
    Ok(low)
}

fn ceil_char_boundary(text: &str, mut index: usize) -> usize {
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}
