//! Pending argument frame rewriting with remainder processing.

use super::super::super::NativeOutputPolicy;
use super::super::{
    remainder::process_frame_remainder, EventSlot, NativeStreamFailure, PendingEvents,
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
        let path = ["item", "arguments"];
        let frame = pending.frame_mut(slot).map_err(|failure| self.pending_failure(failure))?;
        let held = approved.map(|text| (&path[..], text));
        process_frame_remainder(frame, held, policy, &mut self.observations)?;
        self.approve_slot(pending, slot)
    }

    pub(super) fn rewrite_item_slot(
        &mut self,
        slot: EventSlot,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
        arguments: &str,
    ) -> Result<(), NativeStreamFailure> {
        let path = ["item", "arguments"];
        let frame = pending.frame_mut(slot).map_err(|failure| self.pending_failure(failure))?;
        process_frame_remainder(
            frame,
            Some((&path, arguments.to_string())),
            policy,
            &mut self.observations,
        )
    }

    pub(super) fn rewrite_arguments_slot(
        &mut self,
        slot: EventSlot,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
        arguments: &str,
    ) -> Result<(), NativeStreamFailure> {
        let path = ["arguments"];
        let frame = pending.frame_mut(slot).map_err(|failure| self.pending_failure(failure))?;
        process_frame_remainder(
            frame,
            Some((&path, arguments.to_string())),
            policy,
            &mut self.observations,
        )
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
    let path = ["delta"];
    for (index, slot) in call.delta_slots.iter().enumerate() {
        let text = if index == 0 { approved.clone() } else { String::new() };
        let frame = pending.frame_mut(*slot).map_err(|failure| state.pending_failure(failure))?;
        process_frame_remainder(
            frame,
            Some((&path, text)),
            policy,
            &mut state.observations,
        )?;
        pending.approve(*slot).map_err(|failure| state.pending_failure(failure))?;
    }
    call.delta_slots.clear();
    state.put_call(key, call)
}
