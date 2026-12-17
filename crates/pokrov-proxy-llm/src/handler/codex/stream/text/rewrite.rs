//! Bounded pending-slot rewriting with remainder processing.

use super::super::super::NativeOutputPolicy;
use super::super::{
    remainder::{process_frame_remainder, FieldSegment, HeldField}, EventSlot,
    NativeStreamFailure, NativeTextState, PendingEvents, TextKind,
};

impl NativeTextState {
    pub(super) fn rewrite_delta(
        &mut self,
        slot: EventSlot,
        text: String,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        let held = [HeldField {
            path: vec![FieldSegment::Key("delta")],
            text,
        }];
        let frame = pending.frame_mut(slot).map_err(|f| self.pending_failure(f))?;
        process_frame_remainder(frame, &held, policy, &mut self.observations)?;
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
        let held = [HeldField {
            path: vec![FieldSegment::Key(kind.done_field())],
            text,
        }];
        let frame = pending.frame_mut(slot).map_err(|f| self.pending_failure(f))?;
        process_frame_remainder(frame, &held, policy, &mut self.observations)?;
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
        let held = [HeldField {
            path: vec![
                FieldSegment::Key("part"),
                FieldSegment::Key(kind.done_field()),
            ],
            text,
        }];
        let frame = pending.frame_mut(slot).map_err(|f| self.pending_failure(f))?;
        process_frame_remainder(frame, &held, policy, &mut self.observations)?;
        pending.approve(slot).map_err(|f| self.pending_failure(f))
    }
}
