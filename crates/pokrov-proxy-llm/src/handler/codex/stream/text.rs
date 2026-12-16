//! Independent per-field native text and reasoning processing.
//!
//! Each field identity owns its own credential and restoration carry. With
//! output policy disabled, safe prefixes are released as soon as possible.
//! With output policy enabled, the complete logical field is accumulated and
//! evaluated once at text, part or item completion.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::super::NativeOutputPolicy;
use super::{
    EventSlot, NativeFrame, NativeStreamFailure, NativeStreamFailureKind,
    NativeStreamObservations, PendingEvents,
};

mod custom;
mod kind;
mod processing;
mod rewrite;

use self::custom::{CustomBinding, CustomCompleted};
pub(crate) use kind::TextKind;

const MAX_TEXT_FIELDS: usize = 128;
const MAX_COMPLETED_TEXT_FIELDS: usize = 128;
const MAX_IDENTITY_BINDINGS: usize = 256;

/// Logical text field identity for one native content part.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TextKey {
    pub(crate) item_id: String,
    pub(crate) output_index: u64,
    pub(crate) content_index: u64,
    pub(crate) kind: TextKind,
}

struct OpenSlot {
    slot: EventSlot,
    approved: String,
}

#[derive(Default)]
struct TextField {
    raw: String,
    approved: String,
    raw_carry: String,
    scrubbed_carry: String,
    open_slot: Option<OpenSlot>,
    delta_slots: Vec<EventSlot>,
}

impl TextField {
    fn retained_len(&self) -> usize {
        self.raw.len().saturating_add(self.approved.len())
            .saturating_add(self.raw_carry.len())
            .saturating_add(self.scrubbed_carry.len())
            .saturating_add(self.open_slot.as_ref().map_or(0, |open| open.approved.len()))
            .saturating_add(self.delta_slots.len() * std::mem::size_of::<EventSlot>())
    }
}

/// Request-owned native text and reasoning state.
pub(crate) struct NativeTextState {
    max_retained_bytes: usize,
    retained_bytes: usize,
    fields: BTreeMap<TextKey, TextField>,
    completed: BTreeSet<TextKey>,
    custom_completed: BTreeMap<TextKey, CustomCompleted>,
    custom_bindings: BTreeMap<TextKey, CustomBinding>,
    item_outputs: BTreeMap<String, u64>,
    output_items: BTreeMap<u64, String>,
    observations: NativeStreamObservations,
}

impl NativeTextState {
    pub(crate) fn new(max_retained_bytes: usize) -> Self {
        Self {
            max_retained_bytes,
            retained_bytes: 0,
            fields: BTreeMap::new(),
            completed: BTreeSet::new(),
            custom_completed: BTreeMap::new(),
            custom_bindings: BTreeMap::new(),
            item_outputs: BTreeMap::new(),
            output_items: BTreeMap::new(),
            observations: NativeStreamObservations::default(),
        }
    }

    /// Processes one native text or reasoning delta or done event.
    pub(crate) fn accept(
        &mut self,
        frame: NativeFrame,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        let Some((kind, done)) = TextKind::classify(frame.event_type()) else {
            return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
        };
        let key = self.extract_key(&frame, kind)?;
        let field_name = if done { kind.done_field() } else { "delta" };
        let text = frame
            .value()
            .get(field_name)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| self.failure(NativeStreamFailureKind::InvalidFrame))?;
        if !done
            && (self.completed.contains(&key) || self.custom_completed.contains_key(&key))
        {
            return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
        }
        let slot = pending
            .push(frame)
            .map_err(|failure| self.pending_failure(failure))?;
        if done {
            self.accept_done(key, kind, text, slot, pending, policy)
        } else {
            self.accept_delta(key, text, slot, pending, policy)
        }
    }

    /// Finalizes every text field belonging to one output item.
    pub(crate) fn finish_item(
        &mut self,
        item_id: &str,
        output_index: u64,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        let keys: Vec<TextKey> = self
            .fields
            .keys()
            .filter(|key| {
                key.item_id == item_id
                    && key.output_index == output_index
                    && key.kind != TextKind::CustomToolInput
            })
            .cloned()
            .collect();
        for key in keys {
            let field = self.remove_field(&key);
            if policy.enabled {
                let approved = self.process_complete(&field.raw, policy)?;
                self.approve_buffered(&field.delta_slots, &approved, pending, policy)?;
            } else {
                self.finish_disabled(field, pending, policy)?;
            }
            self.mark_completed(key)?;
        }
        Ok(())
    }

    /// Finalizes the matching field when a content or summary part completes.
    pub(crate) fn accept_part_done(
        &mut self,
        frame: NativeFrame,
        kind: TextKind,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        let key = self.extract_key(&frame, kind)?;
        let field_name = kind.done_field();
        let text = frame
            .value()
            .get("part")
            .and_then(Value::as_object)
            .and_then(|part| part.get(field_name))
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| self.failure(NativeStreamFailureKind::InvalidFrame))?;
        let slot = pending
            .push(frame)
            .map_err(|failure| self.pending_failure(failure))?;
        if self.fields.contains_key(&key) {
            let field = self.remove_field(&key);
            if field.raw != text {
                return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
            }
            if policy.enabled {
                let approved = self.process_complete(&field.raw, policy)?;
                self.approve_buffered(&field.delta_slots, &approved, pending, policy)?;
                self.rewrite_part(slot, kind, approved, pending, policy)?;
            } else {
                let full = self.finish_disabled(field, pending, policy)?;
                self.rewrite_part(slot, kind, full, pending, policy)?;
            }
        } else {
            let approved = self.process_complete(&text, policy)?;
            self.rewrite_part(slot, kind, approved, pending, policy)?;
        }
        self.mark_completed(key)
    }

    pub(crate) fn observations(&self) -> NativeStreamObservations {
        self.observations
    }

    #[cfg(test)]
    pub(crate) fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    fn accept_delta(
        &mut self,
        key: TextKey,
        text: String,
        slot: EventSlot,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        let mut field = self.take_or_default_field(&key)?;
        if policy.enabled {
            if field.raw.len().checked_add(text.len()).is_none_or(|len| len > self.max_retained_bytes)
            {
                return Err(self.failure(NativeStreamFailureKind::InputLimit));
            }
            field.raw.push_str(&text);
            field.delta_slots.push(slot);
            return self.insert_field(key, field);
        }
        if let Some(open) = field.open_slot.take() {
            field.approved.push_str(&open.approved);
            self.rewrite_delta(open.slot, open.approved, pending, policy)?;
        }
        if field.raw.len().checked_add(text.len()).is_none_or(|len| len > self.max_retained_bytes)
            || field.raw_carry.len().checked_add(text.len()).is_none_or(|len| len > self.max_retained_bytes)
        {
            return Err(self.failure(NativeStreamFailureKind::InputLimit));
        }
        field.raw.push_str(&text);
        field.raw_carry.push_str(&text);
        let approved = self.stream_disabled(&mut field, policy)?;
        if field.raw_carry.is_empty() && field.scrubbed_carry.is_empty() {
            field.approved.push_str(&approved);
            self.rewrite_delta(slot, approved, pending, policy)?;
        } else {
            field.open_slot = Some(OpenSlot { slot, approved });
        }
        self.insert_field(key, field)
    }

    fn accept_done(
        &mut self,
        key: TextKey,
        kind: TextKind,
        text: String,
        slot: EventSlot,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        if self.fields.contains_key(&key) {
            let field = self.remove_field(&key);
            if field.raw != text {
                return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
            }
            let (raw, approved) = if policy.enabled {
                let approved = self.process_complete(&field.raw, policy)?;
                self.approve_buffered(&field.delta_slots, &approved, pending, policy)?;
                (field.raw, approved)
            } else {
                let raw = field.raw.clone();
                let full = self.finish_disabled(field, pending, policy)?;
                (raw, full)
            };
            if kind == TextKind::CustomToolInput {
                self.put_custom_completed(key.clone(), raw, approved.clone())?;
            }
            self.rewrite_done(slot, kind, approved, pending, policy)?;
        } else if kind == TextKind::CustomToolInput
            && self.custom_completed.contains_key(&key)
        {
            let approved = match self.custom_completed.get(&key) {
                Some(completed) if completed.raw == text => completed.approved.clone(),
                _ => return Err(self.failure(NativeStreamFailureKind::InvalidFrame)),
            };
            self.rewrite_done(slot, kind, approved, pending, policy)?;
        } else {
            let approved = self.process_complete(&text, policy)?;
            if kind == TextKind::CustomToolInput {
                self.put_custom_completed(key.clone(), text, approved.clone())?;
            }
            self.rewrite_done(slot, kind, approved, pending, policy)?;
        }
        if kind == TextKind::CustomToolInput {
            Ok(())
        } else {
            self.mark_completed(key)
        }
    }

    fn finish_disabled(
        &mut self,
        mut field: TextField,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<String, NativeStreamFailure> {
        let flushed = Self::flush_disabled(&mut field, policy, &mut self.observations)?;
        let mut full = field.approved;
        if let Some(open) = field.open_slot.take() {
            full.push_str(&open.approved);
            let mut slot_text = open.approved;
            slot_text.push_str(&flushed);
            full.push_str(&flushed);
            self.rewrite_delta(open.slot, slot_text, pending, policy)?;
        } else if !flushed.is_empty() {
            return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
        }
        Ok(full)
    }

    fn extract_key(
        &mut self,
        frame: &NativeFrame,
        kind: TextKind,
    ) -> Result<TextKey, NativeStreamFailure> {
        let object = frame
            .value()
            .as_object()
            .ok_or_else(|| self.failure(NativeStreamFailureKind::InvalidFrame))?;
        let item_id = object
            .get("item_id")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| self.failure(NativeStreamFailureKind::InvalidFrame))?
            .to_string();
        let output_index = object
            .get("output_index")
            .and_then(Value::as_u64)
            .ok_or_else(|| self.failure(NativeStreamFailureKind::InvalidFrame))?;
        let content_index = match kind.index_field() {
            Some(field) => object
                .get(field)
                .and_then(Value::as_u64)
                .ok_or_else(|| self.failure(NativeStreamFailureKind::InvalidFrame))?,
            None => 0,
        };
        self.bind_identity(&item_id, output_index)?;
        Ok(TextKey { item_id, output_index, content_index, kind })
    }

    fn bind_identity(
        &mut self,
        item_id: &str,
        output_index: u64,
    ) -> Result<(), NativeStreamFailure> {
        if let Some(existing) = self.item_outputs.get(item_id) {
            if *existing != output_index {
                return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
            }
        }
        if let Some(existing) = self.output_items.get(&output_index) {
            if existing != item_id {
                return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
            }
        }
        if !self.item_outputs.contains_key(item_id)
            && !self.output_items.contains_key(&output_index)
            && self.item_outputs.len() >= MAX_IDENTITY_BINDINGS
        {
            return Err(self.failure(NativeStreamFailureKind::InputLimit));
        }
        self.item_outputs.insert(item_id.to_string(), output_index);
        self.output_items.insert(output_index, item_id.to_string());
        Ok(())
    }

    fn take_or_default_field(
        &mut self,
        key: &TextKey,
    ) -> Result<TextField, NativeStreamFailure> {
        if self.fields.contains_key(key) {
            return Ok(self.remove_field(key));
        }
        if self.fields.len() >= MAX_TEXT_FIELDS {
            return Err(self.failure(NativeStreamFailureKind::InputLimit));
        }
        Ok(TextField::default())
    }

    fn remove_field(&mut self, key: &TextKey) -> TextField {
        let field = self.fields.remove(key).unwrap_or_default();
        self.retained_bytes = self.retained_bytes.saturating_sub(field.retained_len());
        field
    }

    fn insert_field(
        &mut self,
        key: TextKey,
        field: TextField,
    ) -> Result<(), NativeStreamFailure> {
        let next = self
            .retained_bytes
            .checked_add(field.retained_len())
            .ok_or_else(|| self.failure(NativeStreamFailureKind::InputLimit))?;
        if next > self.max_retained_bytes {
            return Err(self.failure(NativeStreamFailureKind::InputLimit));
        }
        self.retained_bytes = next;
        self.fields.insert(key, field);
        Ok(())
    }

    fn mark_completed(&mut self, key: TextKey) -> Result<(), NativeStreamFailure> {
        if self.completed.contains(&key) {
            return Ok(());
        }
        if self.completed.len() >= MAX_COMPLETED_TEXT_FIELDS {
            return Err(self.failure(NativeStreamFailureKind::InputLimit));
        }
        self.completed.insert(key);
        Ok(())
    }

    fn failure(&self, kind: NativeStreamFailureKind) -> NativeStreamFailure {
        NativeStreamFailure::new(kind, self.observations)
    }

    fn pending_failure(&self, failure: NativeStreamFailure) -> NativeStreamFailure {
        let mut observations = self.observations;
        let other = failure.observations();
        observations.record_policy(other.final_action, other.rule_hits_total);
        observations.record_restoration(other.restoration);
        NativeStreamFailure::new(failure.kind(), observations)
    }
}
