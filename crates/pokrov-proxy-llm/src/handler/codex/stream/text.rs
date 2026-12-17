//! Independent per-field native text and reasoning processing.
//!
//! Each field identity owns its own credential, policy and restoration carry.
//! Both policy modes release safe prefixes as soon as possible; enabled policy
//! evaluates each source frame's scrubbed text with the live per-frame policy shape.

use std::collections::{BTreeMap, VecDeque};

use serde_json::Value;

use super::super::NativeOutputPolicy;
use super::{
    EventSlot, NativeFrame, NativeStreamFailure, NativeStreamFailureKind,
    NativeStreamObservations, PendingEvents,
};

mod completed;
mod custom;
mod kind;
mod processing;
mod rewrite;
mod snapshot;

use self::completed::CompletedText;
use self::custom::{CustomBinding, CustomCompleted};
pub(crate) use self::snapshot::collect_item_texts;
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

struct PendingFrame {
    slot: EventSlot,
    scrubbed: String,
    raw_held: usize,
    source_bytes: usize,
    policy_done: bool,
    piece: String,
}

#[derive(Default)]
struct TextField {
    raw: String,
    approved: String,
    raw_carry: String,
    frames: VecDeque<PendingFrame>,
    restore_carry: String,
}

impl TextField {
    fn retained_len(&self) -> usize {
        let frame_bytes = self
            .frames
            .iter()
            .map(|frame| frame.scrubbed.len().saturating_add(frame.piece.len()))
            .fold(0usize, usize::saturating_add);
        let frames = self
            .frames
            .len()
            .saturating_mul(std::mem::size_of::<PendingFrame>())
            .saturating_add(frame_bytes);
        self.raw.len().saturating_add(self.approved.len())
            .saturating_add(self.raw_carry.len())
            .saturating_add(frames)
            .saturating_add(self.restore_carry.len())
    }
}

/// Request-owned native text and reasoning state.
pub(crate) struct NativeTextState {
    max_retained_bytes: usize,
    retained_bytes: usize,
    fields: BTreeMap<TextKey, TextField>,
    completed: BTreeMap<TextKey, CompletedText>,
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
            completed: BTreeMap::new(),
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
        frame_source_bytes: usize,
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
            && (self.completed.contains_key(&key) || self.custom_completed.contains_key(&key))
        {
            return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
        }
        let slot = pending
            .push(frame)
            .map_err(|failure| self.pending_failure(failure))?;
        if done {
            self.accept_done(key, kind, text, slot, pending, policy)
        } else {
            self.accept_delta(key, text, slot, frame_source_bytes, pending, policy)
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
            let (raw, approved) = self.flush_field_owned(field, pending, policy)?;
            self.put_completed(key, raw, approved)?;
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
        let approved = if self.fields.contains_key(&key) {
            let field = self.remove_field(&key);
            if field.raw != text {
                return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
            }
            let (raw, approved) = self.flush_field_owned(field, pending, policy)?;
            self.put_completed(key.clone(), raw, approved.clone())?;
            approved
        } else if let Some(approved) = self.completed_approved(&key, &text)? {
            approved
        } else {
            let approved = self.process_complete(&text, policy)?;
            self.put_completed(key.clone(), text, approved.clone())?;
            approved
        };
        self.rewrite_part(slot, kind, approved, pending, policy)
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
        source_bytes: usize,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        let mut field = self.take_or_default_field(&key)?;
        if field.frames.len() == 1
            && field.frames.front().is_some_and(|frame| frame.policy_done)
        {
            let frame = field.frames.pop_front().expect("sole frame exists");
            field.approved.push_str(&frame.piece);
            self.rewrite_delta(frame.slot, frame.piece, pending, policy)?;
        }
        if field.raw.len().checked_add(text.len()).is_none_or(|len| len > self.max_retained_bytes)
            || field.raw_carry.len().checked_add(text.len()).is_none_or(|len| len > self.max_retained_bytes)
        {
            return Err(self.failure(NativeStreamFailureKind::InputLimit));
        }
        let raw_held = text.len();
        field.raw.push_str(&text);
        field.raw_carry.push_str(&text);
        field.frames.push_back(PendingFrame {
            slot,
            scrubbed: String::new(),
            raw_held,
            source_bytes,
            policy_done: false,
            piece: String::new(),
        });
        self.stream_piece(&mut field, pending, policy)?;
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
            let (raw, approved) = self.flush_field_owned(field, pending, policy)?;
            if kind == TextKind::CustomToolInput {
                self.put_custom_completed(key.clone(), raw, approved.clone())?;
            } else {
                self.put_completed(key.clone(), raw, approved.clone())?;
            }
            self.rewrite_done(slot, kind, approved, pending, policy)?;
        } else if kind == TextKind::CustomToolInput {
            let approved = if let Some(completed) = self.custom_completed.get(&key) {
                if completed.raw != text {
                    return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
                }
                completed.approved.clone()
            } else {
                let approved = self.process_complete(&text, policy)?;
                self.put_custom_completed(key.clone(), text, approved.clone())?;
                approved
            };
            self.rewrite_done(slot, kind, approved, pending, policy)?;
        } else if let Some(approved) = self.completed_approved(&key, &text)? {
            self.rewrite_done(slot, kind, approved, pending, policy)?;
        } else {
            let approved = self.process_complete(&text, policy)?;
            self.put_completed(key.clone(), text, approved.clone())?;
            self.rewrite_done(slot, kind, approved, pending, policy)?;
        }
        Ok(())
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

    pub(super) fn bind_identity(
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
