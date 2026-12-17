//! Native custom tool call input assembly and consistent rewriting.
//!
//! Free-form custom tool input is streamed through the text field machinery
//! without a JSON validity gate. Complete representations from the done event,
//! item completion and terminal snapshots are consistency-checked against the
//! assembled input and rewritten to the single approved value.

use serde_json::{Map, Value};

use super::super::super::NativeOutputPolicy;
use super::super::remainder::{process_frame_remainder, FieldSegment, HeldField};
use super::super::{
    EventSlot, NativeFrame, NativeStreamFailure, NativeStreamFailureKind, PendingEvents,
};
use super::{NativeTextState, TextField, TextKey, TextKind};

const MAX_CUSTOM_BINDINGS: usize = 256;
const MAX_COMPLETED_CUSTOM_INPUTS: usize = 128;

/// Protocol identity bound to one custom tool call item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CustomBinding {
    pub(super) call_id: String,
    pub(super) name: String,
}

/// Approved input retained for repeated complete representations.
pub(super) struct CustomCompleted {
    pub(super) raw: String,
    pub(super) approved: String,
}

impl CustomCompleted {
    pub(super) fn retained_len(&self) -> usize {
        self.raw.len().saturating_add(self.approved.len())
    }
}

struct CustomItemIdentity {
    item_id: String,
    call_id: String,
    name: String,
    input: Option<String>,
}

impl NativeTextState {
    /// Processes one custom tool call item-added event.
    pub(crate) fn accept_custom_item_added(
        &mut self,
        frame: NativeFrame,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        let object = frame.value().as_object().ok_or_else(|| self.invalid())?;
        let output_index = output_index_of(object).map_err(|f| self.pending_failure(f))?;
        let item = object.get("item").ok_or_else(|| self.invalid())?;
        let identity = custom_item_identity(item)?;
        let key = custom_key(identity.item_id.clone(), output_index);
        self.bind_custom_identity(&key, &identity)?;
        let slot = pending
            .push(frame)
            .map_err(|failure| self.pending_failure(failure))?;
        match identity.input {
            Some(input) if !input.is_empty() => {
                let approved =
                    self.approve_supplied_custom(&key, input, policy, pending)?;
                self.rewrite_custom_item_slot(slot, Some(&approved), pending, policy)?;
                self.approve_custom_slot(pending, slot)
            }
            Some(input) => {
                if let Some(completed) = self.custom_completed.get(&key) {
                    if completed.raw != input {
                        return Err(self.invalid());
                    }
                    let approved = completed.approved.clone();
                    self.rewrite_custom_item_slot(slot, Some(&approved), pending, policy)?;
                    return self.approve_custom_slot(pending, slot);
                }
                if self
                    .fields
                    .get(&key)
                    .is_some_and(|field| !field.raw.is_empty())
                {
                    return Err(self.invalid());
                }
                self.rewrite_custom_item_slot(slot, Some(""), pending, policy)?;
                self.approve_custom_slot(pending, slot)
            }
            None => {
                self.rewrite_custom_item_slot(slot, None, pending, policy)?;
                self.approve_custom_slot(pending, slot)
            }
        }
    }

    /// Processes one custom tool call item-done event.
    pub(crate) fn accept_custom_item_done(
        &mut self,
        frame: NativeFrame,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        let object = frame.value().as_object().ok_or_else(|| self.invalid())?;
        let output_index = output_index_of(object).map_err(|f| self.pending_failure(f))?;
        let item = object.get("item").ok_or_else(|| self.invalid())?;
        let identity = custom_item_identity(item)?;
        let supplied = identity.input.clone().ok_or_else(|| self.invalid())?;
        let key = custom_key(identity.item_id.clone(), output_index);
        self.bind_custom_identity(&key, &identity)?;
        let slot = pending
            .push(frame)
            .map_err(|failure| self.pending_failure(failure))?;
        let approved = self.approve_supplied_custom(&key, supplied, policy, pending)?;
        self.rewrite_custom_item_slot(slot, Some(&approved), pending, policy)?;
        self.approve_custom_slot(pending, slot)
    }

    /// Rewrites one complete custom tool call item snapshot to the approved
    /// input, approving any buffered fragments first.
    pub(crate) fn rewrite_custom_item(
        &mut self,
        item: &mut Value,
        output_index: u64,
        policy: &NativeOutputPolicy,
        pending: &mut PendingEvents,
    ) -> Result<(), NativeStreamFailure> {
        let identity = custom_item_identity(item)?;
        let supplied = identity.input.clone().ok_or_else(|| self.invalid())?;
        let key = custom_key(identity.item_id.clone(), output_index);
        self.bind_custom_identity(&key, &identity)?;
        let approved = self.approve_supplied_custom(&key, supplied, policy, pending)?;
        set_item_input(item, &approved)
    }

    /// Resolves one custom tool call item on an unsuccessful terminal snapshot.
    ///
    /// Completed calls keep their approved input after a consistency check;
    /// unfinished or unknown calls have their input removed so only the
    /// caller's discard pass drops their state.
    pub(crate) fn resolve_unsuccessful_custom_item(
        &mut self,
        item: &mut Value,
        output_index: u64,
    ) -> Result<Option<String>, NativeStreamFailure> {
        let identity = custom_item_identity(item)?;
        let key = custom_key(identity.item_id.clone(), output_index);
        self.bind_custom_identity(&key, &identity)?;
        let Some(completed) = self.custom_completed.get(&key) else {
            remove_item_input(item);
            return Ok(None);
        };
        if let Some(supplied) = &identity.input {
            if completed.raw != *supplied {
                return Err(self.invalid());
            }
        }
        let approved = completed.approved.clone();
        remove_item_input(item);
        Ok(Some(approved))
    }

    /// Rejects a successful terminal while any custom input call is unfinished.
    pub(crate) fn finish_custom(&self) -> Result<(), NativeStreamFailure> {
        if self
            .fields
            .keys()
            .any(|key| key.kind == TextKind::CustomToolInput)
        {
            return Err(self.invalid());
        }
        Ok(())
    }

    /// Discards unfinished custom input fields and their pending slots.
    pub(crate) fn discard_unfinished_custom(&mut self, pending: &mut PendingEvents) {
        let unfinished: Vec<TextKey> = self
            .fields
            .keys()
            .filter(|key| key.kind == TextKind::CustomToolInput)
            .cloned()
            .collect();
        for key in unfinished {
            let field = self.remove_field(&key);
            for frame in field.frames {
                pending.discard(frame.slot);
            }
        }
    }

    pub(super) fn put_custom_completed(
        &mut self,
        key: TextKey,
        raw: String,
        approved: String,
    ) -> Result<(), NativeStreamFailure> {
        let exists = self.custom_completed.contains_key(&key);
        if !exists && self.custom_completed.len() >= MAX_COMPLETED_CUSTOM_INPUTS {
            return Err(self.failure(NativeStreamFailureKind::InputLimit));
        }
        let key_len = key.item_id.len();
        let next_len = raw
            .len()
            .saturating_add(approved.len())
            .saturating_add(key_len);
        let previous = self.custom_completed.remove(&key).map_or(0, |completed| {
            completed.retained_len().saturating_add(key_len)
        });
        let adjusted = self.retained_bytes.saturating_sub(previous);
        let next_total = adjusted
            .checked_add(next_len)
            .ok_or_else(|| self.failure(NativeStreamFailureKind::InputLimit))?;
        if next_total > self.max_retained_bytes {
            return Err(self.failure(NativeStreamFailureKind::InputLimit));
        }
        self.retained_bytes = next_total;
        self.custom_completed
            .insert(key, CustomCompleted { raw, approved });
        Ok(())
    }

    fn approve_supplied_custom(
        &mut self,
        key: &TextKey,
        supplied: String,
        policy: &NativeOutputPolicy,
        pending: &mut PendingEvents,
    ) -> Result<String, NativeStreamFailure> {
        if let Some(completed) = self.custom_completed.get(key) {
            if completed.raw != supplied {
                return Err(self.invalid());
            }
            return Ok(completed.approved.clone());
        }
        if self.fields.contains_key(key) {
            let field = self.remove_field(key);
            if field.raw != supplied {
                return Err(self.invalid());
            }
            return self.complete_custom_field(key, field, policy, pending);
        }
        let approved = self.process_complete(&supplied, policy)?;
        self.put_custom_completed(key.clone(), supplied, approved.clone())?;
        Ok(approved)
    }

    fn complete_custom_field(
        &mut self,
        key: &TextKey,
        field: TextField,
        policy: &NativeOutputPolicy,
        pending: &mut PendingEvents,
    ) -> Result<String, NativeStreamFailure> {
        let raw = field.raw.clone();
        let approved = self.flush_field(field, pending, policy)?;
        self.put_custom_completed(key.clone(), raw, approved.clone())?;
        Ok(approved)
    }

    fn rewrite_custom_item_slot(
        &mut self,
        slot: EventSlot,
        approved: Option<&str>,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        let held = match approved {
            Some(text) => vec![HeldField {
                path: vec![
                    FieldSegment::Key("item"),
                    FieldSegment::Key("input"),
                ],
                text: text.to_string(),
            }],
            None => Vec::new(),
        };
        let frame = pending
            .frame_mut(slot)
            .map_err(|failure| self.pending_failure(failure))?;
        process_frame_remainder(frame, &held, policy, &mut self.observations)?;
        pending
            .approve(slot)
            .map_err(|failure| self.pending_failure(failure))
    }

    fn approve_custom_slot(
        &self,
        pending: &mut PendingEvents,
        slot: EventSlot,
    ) -> Result<(), NativeStreamFailure> {
        pending
            .approve(slot)
            .map_err(|failure| self.pending_failure(failure))
    }

    fn bind_custom_identity(
        &mut self,
        key: &TextKey,
        identity: &CustomItemIdentity,
    ) -> Result<(), NativeStreamFailure> {
        self.bind_identity(&identity.item_id, key.output_index)?;
        if let Some(binding) = self.custom_bindings.get(key) {
            if binding.call_id != identity.call_id || binding.name != identity.name {
                return Err(self.invalid());
            }
            return Ok(());
        }
        if self.custom_bindings.iter().any(|(other, binding)| {
            other != key && binding.call_id == identity.call_id
        }) {
            return Err(self.invalid());
        }
        if self.custom_bindings.len() >= MAX_CUSTOM_BINDINGS {
            return Err(self.failure(NativeStreamFailureKind::InputLimit));
        }
        self.custom_bindings.insert(
            key.clone(),
            CustomBinding {
                call_id: identity.call_id.clone(),
                name: identity.name.clone(),
            },
        );
        Ok(())
    }

    fn invalid(&self) -> NativeStreamFailure {
        self.failure(NativeStreamFailureKind::InvalidFrame)
    }
}

fn custom_key(item_id: String, output_index: u64) -> TextKey {
    TextKey {
        item_id,
        output_index,
        content_index: 0,
        kind: TextKind::CustomToolInput,
    }
}

fn custom_item_identity(item: &Value) -> Result<CustomItemIdentity, NativeStreamFailure> {
    let object = item
        .as_object()
        .ok_or_else(NativeStreamFailure::invalid_frame)?;
    if object.get("type").and_then(Value::as_str) != Some("custom_tool_call") {
        return Err(NativeStreamFailure::invalid_frame());
    }
    let input = match object.get("input") {
        None => None,
        Some(Value::String(input)) => Some(input.clone()),
        Some(_) => return Err(NativeStreamFailure::invalid_frame()),
    };
    Ok(CustomItemIdentity {
        item_id: required_string(object, "id")?,
        call_id: required_string(object, "call_id")?,
        name: required_string(object, "name")?,
        input,
    })
}

fn required_string(
    object: &Map<String, Value>,
    field: &'static str,
) -> Result<String, NativeStreamFailure> {
    object
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(NativeStreamFailure::invalid_frame)
}

fn output_index_of(object: &Map<String, Value>) -> Result<u64, NativeStreamFailure> {
    object
        .get("output_index")
        .and_then(Value::as_u64)
        .ok_or_else(NativeStreamFailure::invalid_frame)
}

fn remove_item_input(item: &mut Value) {
    if let Some(object) = item.as_object_mut() {
        object.remove("input");
    }
}

fn set_item_input(item: &mut Value, input: &str) -> Result<(), NativeStreamFailure> {
    let object = item
        .as_object_mut()
        .ok_or_else(NativeStreamFailure::invalid_frame)?;
    if !object.get("input").is_some_and(Value::is_string) {
        return Err(NativeStreamFailure::invalid_frame());
    }
    object.insert("input".to_string(), Value::String(input.to_string()));
    Ok(())
}
