//! Bounded pending-slot rewriting with remainder processing.

use super::super::super::NativeOutputPolicy;
use super::super::{
    remainder::process_frame_remainder, EventSlot, NativeStreamFailure,
    NativeStreamFailureKind, NativeTextState, PendingEvents, TextKind,
};

impl NativeTextState {
    pub(super) fn approve_buffered(
        &mut self,
        slots: &[EventSlot],
        approved: &str,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        if slots.is_empty() {
            return if approved.is_empty() {
                Ok(())
            } else {
                Err(self.failure(NativeStreamFailureKind::InvalidFrame))
            };
        }
        for (index, slot) in slots.iter().enumerate() {
            let text = if index == 0 { approved.to_string() } else { String::new() };
            self.rewrite_delta(*slot, text, pending, policy)?;
        }
        Ok(())
    }

    pub(super) fn rewrite_delta(
        &mut self,
        slot: EventSlot,
        text: String,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        let path = ["delta"];
        let frame = pending.frame_mut(slot).map_err(|f| self.pending_failure(f))?;
        process_frame_remainder(
            frame,
            Some((&path, text)),
            policy,
            &mut self.observations,
        )?;
        pending.approve(slot).map_err(|f| self.pending_failure(f))
    }

    pub(super) fn rewrite_done(
        &mut self,
        slot: EventSlot,
        kind: TextKind,
        text: String,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        let path = [kind.done_field()];
        let frame = pending.frame_mut(slot).map_err(|f| self.pending_failure(f))?;
        process_frame_remainder(
            frame,
            Some((&path, text)),
            policy,
            &mut self.observations,
        )?;
        pending.approve(slot).map_err(|f| self.pending_failure(f))
    }

    pub(super) fn rewrite_part(
        &mut self,
        slot: EventSlot,
        kind: TextKind,
        text: String,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        let path = ["part", kind.done_field()];
        let frame = pending.frame_mut(slot).map_err(|f| self.pending_failure(f))?;
        process_frame_remainder(
            frame,
            Some((&path, text)),
            policy,
            &mut self.observations,
        )?;
        pending.approve(slot).map_err(|f| self.pending_failure(f))
    }
}
