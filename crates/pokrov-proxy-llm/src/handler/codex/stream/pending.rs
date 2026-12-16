//! Ordered bounded pending source events.
//!
//! Every accepted source event owns a monotonic internal slot. Approved slots
//! are released only in contiguous source order, so a logical field pending in
//! one slot never lets a later event overtake it.

use std::collections::BTreeMap;

use super::{
    NativeFrame, NativeStreamFailure, NativeStreamObservations,
};

/// Monotonic source-event slot identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct EventSlot {
    id: u64,
}

impl EventSlot {
    #[cfg(test)]
    pub(crate) fn id(self) -> u64 {
        self.id
    }
}

struct PendingSlot {
    frame: NativeFrame,
    ready: bool,
    charged: usize,
}

/// Aggregate bounded pending event state.
pub(crate) struct PendingEvents {
    slots: BTreeMap<u64, PendingSlot>,
    next_slot: u64,
    next_release: u64,
    retained_bytes: usize,
    max_retained_bytes: usize,
}

impl PendingEvents {
    pub(crate) fn new(max_retained_bytes: usize) -> Self {
        Self {
            slots: BTreeMap::new(),
            next_slot: 0,
            next_release: 0,
            retained_bytes: 0,
            max_retained_bytes,
        }
    }

    /// Reserves the next ordered slot for a source event.
    pub(crate) fn push(&mut self, frame: NativeFrame) -> Result<EventSlot, NativeStreamFailure> {
        let id = self.next_slot;
        self.next_slot = self
            .next_slot
            .checked_add(1)
            .ok_or_else(|| NativeStreamFailure::input_limit(NativeStreamObservations::default()))?;
        let charged = frame.retained_bytes();
        let next_total = self.retained_bytes.checked_add(charged).ok_or_else(|| {
            NativeStreamFailure::input_limit(NativeStreamObservations::default())
        })?;
        if next_total > self.max_retained_bytes {
            return Err(NativeStreamFailure::input_limit(NativeStreamObservations::default()));
        }
        self.retained_bytes = next_total;
        self.slots.insert(id, PendingSlot { frame, ready: false, charged });
        Ok(EventSlot { id })
    }

    /// Borrows a still-pending slot frame for approved rewriting.
    pub(crate) fn frame_mut(
        &mut self,
        slot: EventSlot,
    ) -> Result<&mut NativeFrame, NativeStreamFailure> {
        let entry = self.slots.get_mut(&slot.id).ok_or_else(NativeStreamFailure::invalid_frame)?;
        if entry.ready {
            return Err(NativeStreamFailure::invalid_frame());
        }
        Ok(&mut entry.frame)
    }

    /// Marks one slot approved, charging its rewritten frame against the cap.
    pub(crate) fn approve(&mut self, slot: EventSlot) -> Result<(), NativeStreamFailure> {
        let next_total = {
            let entry =
                self.slots.get_mut(&slot.id).ok_or_else(NativeStreamFailure::invalid_frame)?;
            if entry.ready {
                return Ok(());
            }
            let charged = entry.frame.retained_bytes();
            let next_total = self
                .retained_bytes
                .checked_sub(entry.charged)
                .and_then(|total| total.checked_add(charged))
                .ok_or_else(|| {
                    NativeStreamFailure::input_limit(NativeStreamObservations::default())
                })?;
            if next_total > self.max_retained_bytes {
                return Err(NativeStreamFailure::input_limit(NativeStreamObservations::default()));
            }
            entry.charged = charged;
            entry.ready = true;
            next_total
        };
        self.retained_bytes = next_total;
        Ok(())
    }

    /// Drops one pending slot without releasing its frame.
    pub(crate) fn discard(&mut self, slot: EventSlot) {
        if let Some(entry) = self.slots.remove(&slot.id) {
            self.retained_bytes = self.retained_bytes.saturating_sub(entry.charged);
        }
    }

    /// Releases every contiguously approved slot in source order.
    pub(crate) fn drain_ready(&mut self) -> Vec<NativeFrame> {
        let mut released = Vec::new();
        loop {
            while self.next_release < self.next_slot
                && !self.slots.contains_key(&self.next_release)
            {
                self.next_release = self.next_release.saturating_add(1);
            }
            let Some(entry) = self.slots.get(&self.next_release) else {
                break;
            };
            if !entry.ready {
                break;
            }
            let id = self.next_release;
            let entry = self.slots.remove(&id).expect("ready slot exists");
            self.retained_bytes = self.retained_bytes.saturating_sub(entry.charged);
            self.next_release = self.next_release.saturating_add(1);
            released.push(entry.frame);
        }
        released
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn ready_count(&self) -> usize {
        self.slots.values().filter(|slot| slot.ready).count()
    }

    #[cfg(test)]
    pub(crate) fn slot_count(&self) -> usize {
        self.slots.len()
    }

    #[cfg(test)]
    pub(crate) fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }
}

impl std::fmt::Debug for PendingEvents {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PendingEvents")
            .field("slots", &self.slots.len())
            .field("retained_bytes", &self.retained_bytes)
            .field("max_retained_bytes", &self.max_retained_bytes)
            .finish()
    }
}
