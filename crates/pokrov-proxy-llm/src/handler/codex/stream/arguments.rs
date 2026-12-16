//! Native function-call argument assembly and consistent rewriting.
//!
//! Each function call owns its own raw fragment assembly and ordered event
//! slots. Executable arguments are released only after the complete JSON has
//! passed credential scrubbing, optional output policy and permitted string
//! restoration. Every repeated complete representation is checked against the
//! assembled JSON before the single approved serialization is replayed.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::handler::codex::ArgumentSlots;

use super::super::{NativeOutputFailureCause, NativeOutputPolicy};
use super::{
    staging_output_cap, EventSlot, NativeFrame, NativeStreamFailure,
    NativeStreamFailureKind, NativeStreamObservations, PendingEvents,
};

mod rewrite;
use self::rewrite::resolve_delta_slots;

const MAX_CALLS: usize = 128;
const MAX_IDENTITY_BINDINGS: usize = 256;

/// Native call identity independent of the argument fragments.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct CallKey {
    pub(crate) item_id: String,
    pub(crate) output_index: u64,
}

struct CallBinding {
    call_id: String,
    name: String,
}

struct CallState {
    binding: CallBinding,
    raw: String,
    delta_slots: Vec<EventSlot>,
    approved: Option<String>,
}

impl CallState {
    fn new(call_id: String, name: String) -> Self {
        Self {
            binding: CallBinding { call_id, name },
            raw: String::new(),
            delta_slots: Vec::new(),
            approved: None,
        }
    }

    fn retained_len(&self) -> usize {
        let used = self.binding.call_id.len()
            .saturating_add(self.binding.name.len())
            .saturating_add(self.raw.len())
            .saturating_add(self.delta_slots.len().saturating_mul(std::mem::size_of::<EventSlot>()));
        used.saturating_add(self.approved.as_ref().map_or(0, String::len))
    }
}

/// Bounded per-request state for native function-call arguments.
pub(crate) struct NativeArguments {
    max_retained_bytes: usize,
    retained_bytes: usize,
    calls: BTreeMap<CallKey, CallState>,
    item_outputs: BTreeMap<String, u64>,
    output_items: BTreeMap<u64, String>,
    call_items: BTreeMap<String, String>,
    observations: NativeStreamObservations,
}

impl NativeArguments {
    pub(crate) fn new(max_retained_bytes: usize) -> Self {
        Self {
            max_retained_bytes,
            retained_bytes: 0,
            calls: BTreeMap::new(),
            item_outputs: BTreeMap::new(),
            output_items: BTreeMap::new(),
            call_items: BTreeMap::new(),
            observations: NativeStreamObservations::default(),
        }
    }

    /// Processes one native function-call event.
    pub(crate) fn accept(
        &mut self,
        frame: NativeFrame,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        match frame.event_type() {
            "response.output_item.added" => self.accept_added(frame, pending, policy),
            "response.output_item.done" => self.accept_item_done(frame, pending, policy),
            "response.function_call_arguments.delta" => self.accept_delta(frame, pending),
            "response.function_call_arguments.done" => self.accept_done(frame, pending, policy),
            _ => Err(self.invalid()),
        }
    }

    /// Rewrites one complete function-call item snapshot.
    ///
    /// A matching complete snapshot approves buffered fragments and resolves
    /// their ordered pending slots before the snapshot is rewritten.
    pub(crate) fn rewrite_item(
        &mut self,
        item: &mut Value,
        output_index: u64,
        policy: &NativeOutputPolicy,
        pending: &mut PendingEvents,
    ) -> Result<(), NativeStreamFailure> {
        let identity = item_identity(item)?;
        let key = self.bind_identity(&identity, output_index)?;
        self.ensure_new_call_capacity(&key)?;
        let call = self.take_or_new_call(&key, &identity);
        let Some(supplied) = identity.arguments.filter(|arguments| !arguments.is_empty()) else {
            let _ = self.put_call(&key, call);
            return Err(self.invalid());
        };
        let approved = self.approve_call(&key, call, supplied, policy)?;
        resolve_delta_slots(self, &key, pending, policy)?;
        set_item_arguments(item, &approved)?;
        Ok(())
    }

    /// Resolves one call item on an unsuccessful terminal snapshot.
    ///
    /// Completed calls keep their already-approved arguments after a
    /// consistency check; unfinished or unknown calls have their partial
    /// arguments removed so only the caller's discard pass drops their state.
    pub(crate) fn resolve_unsuccessful_item(
        &mut self,
        item: &mut Value,
        output_index: u64,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<Option<String>, NativeStreamFailure> {
        let identity = item_identity(item)?;
        let key = self.bind_identity(&identity, output_index)?;
        let Some(call) = self.take_call(&key) else {
            remove_item_arguments(item);
            return Ok(None);
        };
        let Some(approved) = call.approved.clone() else {
            self.put_call(&key, call)?;
            remove_item_arguments(item);
            return Ok(None);
        };
        if let Some(supplied) = identity.arguments.filter(|arguments| !arguments.is_empty()) {
            if let Err(failure) = ensure_consistent(&call.raw, &supplied) {
                let _ = self.put_call(&key, call);
                return Err(failure);
            }
        }
        self.put_call(&key, call)?;
        resolve_delta_slots(self, &key, pending, policy)?;
        remove_item_arguments(item);
        Ok(Some(approved))
    }

    /// Rejects a successful terminal while any executable call is unfinished.
    pub(crate) fn finish(&self) -> Result<(), NativeStreamFailure> {
        if self.calls.values().any(|call| call.approved.is_none()) {
            return Err(self.invalid());
        }
        Ok(())
    }

    /// Discards unfinished calls and their buffered argument slots.
    pub(crate) fn discard_unfinished(&mut self, pending: &mut PendingEvents) {
        let unfinished: Vec<CallKey> = self
            .calls
            .iter()
            .filter(|(_, call)| call.approved.is_none())
            .map(|(key, _)| key.clone())
            .collect();
        for key in unfinished {
            if let Some(call) = self.take_call(&key) {
                for slot in call.delta_slots {
                    pending.discard(slot);
                }
            }
        }
    }

    pub(crate) fn observations(&self) -> NativeStreamObservations { self.observations }

    fn accept_added(
        &mut self,
        frame: NativeFrame,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        let object = frame.value().as_object().ok_or_else(|| self.invalid())?;
        let output_index =
            output_index_of(object).map_err(|failure| self.pending_failure(failure))?;
        let item = object.get("item").ok_or_else(|| self.invalid())?;
        let identity = item_identity(item)?;
        let key = self.bind_identity(&identity, output_index)?;
        self.ensure_new_call_capacity(&key)?;
        let slot = self.push_frame(pending, frame)?;
        let arguments_present = identity.arguments.is_some();
        let call = self.take_or_new_call(&key, &identity);
        if let Some(arguments) = identity.arguments.filter(|arguments| !arguments.is_empty()) {
            let approved = self.approve_call(&key, call, arguments, policy)?;
            resolve_delta_slots(self, &key, pending, policy)?;
            self.rewrite_item_slot(slot, pending, policy, &approved)?;
            return self.approve_slot(pending, slot);
        }
        self.put_call(&key, call)?;
        let approved = arguments_present.then(String::new);
        self.approve_item_slot(slot, pending, policy, approved)
    }

    fn accept_delta(
        &mut self,
        frame: NativeFrame,
        pending: &mut PendingEvents,
    ) -> Result<(), NativeStreamFailure> {
        let object = frame.value().as_object().ok_or_else(|| self.invalid())?;
        let identity = event_identity(object)?;
        let delta = object.get("delta").and_then(Value::as_str)
            .ok_or_else(|| self.invalid())?.to_string();
        let key = CallKey {
            item_id: identity.item_id,
            output_index: identity.output_index,
        };
        let call = self.calls.get(&key).ok_or_else(|| self.invalid())?;
        if call.approved.is_some() {
            return Err(self.invalid());
        }
        if call.raw.len().checked_add(delta.len())
            .is_none_or(|length| length > self.max_retained_bytes)
        {
            return Err(self.input_limit());
        }
        let slot = self.push_frame(pending, frame)?;
        let mut call = self.take_call(&key).ok_or_else(|| self.invalid())?;
        call.raw.push_str(&delta);
        call.delta_slots.push(slot);
        self.put_call(&key, call)
    }

    fn take_call(&mut self, key: &CallKey) -> Option<CallState> {
        let call = self.calls.remove(key)?;
        self.retained_bytes = self.retained_bytes.saturating_sub(call.retained_len());
        Some(call)
    }

    fn put_call(&mut self, key: &CallKey, call: CallState) -> Result<(), NativeStreamFailure> {
        let next_total = self.retained_bytes.checked_add(call.retained_len())
            .ok_or_else(|| self.input_limit())?;
        if next_total > self.max_retained_bytes {
            return Err(self.input_limit());
        }
        self.retained_bytes = next_total;
        self.calls.insert(key.clone(), call);
        Ok(())
    }

    fn bind_identity(
        &mut self,
        identity: &ItemIdentity,
        output_index: u64,
    ) -> Result<CallKey, NativeStreamFailure> {
        if self.item_outputs.get(&identity.item_id).is_some_and(|existing| *existing != output_index)
            || self.output_items.get(&output_index).is_some_and(|e| e != &identity.item_id)
            || self.call_items.get(&identity.call_id).is_some_and(|e| e != &identity.item_id)
        {
            return Err(self.invalid());
        }
        let key = CallKey { item_id: identity.item_id.clone(), output_index };
        if self.calls.get(&key).is_some_and(|call| {
            call.binding.call_id != identity.call_id || call.binding.name != identity.name
        }) {
            return Err(self.invalid());
        }
        let new_item = !self.item_outputs.contains_key(&identity.item_id);
        let new_output = !self.output_items.contains_key(&output_index);
        let new_call = !self.call_items.contains_key(&identity.call_id);
        if (new_item || new_output || new_call) && self.item_outputs.len() >= MAX_IDENTITY_BINDINGS
        {
            return Err(self.input_limit());
        }
        self.item_outputs.insert(identity.item_id.clone(), output_index);
        self.output_items.insert(output_index, identity.item_id.clone());
        self.call_items.insert(identity.call_id.clone(), identity.item_id.clone());
        Ok(key)
    }

    fn accept_item_done(
        &mut self,
        frame: NativeFrame,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        let object = frame.value().as_object().ok_or_else(|| self.invalid())?;
        let output_index = output_index_of(object).map_err(|f| self.pending_failure(f))?;
        let identity = item_identity(object.get("item").ok_or_else(|| self.invalid())?)?;
        let key = self.bind_identity(&identity, output_index)?;
        self.ensure_new_call_capacity(&key)?;
        let call = self.take_or_new_call(&key, &identity);
        let Some(supplied) = identity.arguments.filter(|a| !a.is_empty()) else {
            let _ = self.put_call(&key, call);
            return Err(self.invalid());
        };
        let slot = self.push_frame(pending, frame)?;
        let approved = self.approve_call(&key, call, supplied, policy)?;
        resolve_delta_slots(self, &key, pending, policy)?;
        self.rewrite_item_slot(slot, pending, policy, &approved)?;
        self.approve_slot(pending, slot)
    }

    fn accept_done(
        &mut self,
        frame: NativeFrame,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<(), NativeStreamFailure> {
        let object = frame.value().as_object().ok_or_else(|| self.invalid())?;
        let identity = event_identity(object)?;
        let supplied = object.get("arguments").and_then(Value::as_str)
            .ok_or_else(|| self.invalid())?.to_string();
        let key = CallKey { item_id: identity.item_id, output_index: identity.output_index };
        if !self.calls.contains_key(&key) {
            return Err(self.invalid());
        }
        let slot = self.push_frame(pending, frame)?;
        let call = self.take_call(&key).ok_or_else(|| self.invalid())?;
        let approved = self.approve_call(&key, call, supplied, policy)?;
        resolve_delta_slots(self, &key, pending, policy)?;
        self.rewrite_arguments_slot(slot, pending, policy, &approved)?;
        self.approve_slot(pending, slot)
    }

    fn approve_call(
        &mut self,
        key: &CallKey,
        mut call: CallState,
        supplied: String,
        policy: &NativeOutputPolicy,
    ) -> Result<String, NativeStreamFailure> {
        if let Some(approved) = &call.approved {
            if let Err(failure) = ensure_consistent(&call.raw, &supplied) {
                let _ = self.put_call(key, call);
                return Err(failure);
            }
            let arguments = approved.clone();
            self.put_call(key, call)?;
            return Ok(arguments);
        }
        let authoritative = if call.raw.is_empty() {
            supplied
        } else {
            match ensure_consistent(&call.raw, &supplied) {
                Ok(()) => std::mem::take(&mut call.raw),
                Err(failure) => {
                    let _ = self.put_call(key, call);
                    return Err(failure);
                }
            }
        };
        match self.process_arguments(&authoritative, policy) {
            Ok(arguments) => {
                call.raw = authoritative;
                call.approved = Some(arguments.clone());
                self.put_call(key, call)?;
                Ok(arguments)
            }
            Err(failure) => {
                call.raw = authoritative;
                let _ = self.put_call(key, call);
                Err(failure)
            }
        }
    }

    fn process_arguments(&mut self, raw: &str, policy: &NativeOutputPolicy) -> Result<String, NativeStreamFailure> {
        let parsed = ArgumentSlots::decode_text(raw).map_err(|_| self.invalid())?;
        let budget = staging_output_cap(raw.len()).ok_or_else(|| self.evaluation_failed())?;
        match policy.process_arguments_value(Value::Array(vec![parsed]), Some(budget)) {
            Ok(approved) => {
                self.observations
                    .record_policy(approved.final_action, approved.rule_hits_total);
                self.observations.record_restoration(approved.restoration);
                let mut items = match approved.value {
                    Value::Array(items) if items.len() == 1 => items,
                    _ => return Err(self.invalid()),
                };
                let approved_value = items.pop().expect("single approved argument");
                ArgumentSlots::encode_text(&approved_value).map_err(|_| self.invalid())
            }
            Err(failure) => {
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
                let mut observations = self.observations;
                observations.record_policy(failure.final_action, failure.rule_hits_total);
                observations.record_restoration(failure.restoration);
                Err(NativeStreamFailure::new(kind, observations))
            }
        }
    }

    fn ensure_new_call_capacity(&self, key: &CallKey) -> Result<(), NativeStreamFailure> {
        if !self.calls.contains_key(key) && self.calls.len() >= MAX_CALLS {
            return Err(self.input_limit());
        }
        Ok(())
    }

    fn take_or_new_call(&mut self, key: &CallKey, identity: &ItemIdentity) -> CallState {
        self.take_call(key)
            .unwrap_or_else(|| CallState::new(identity.call_id.clone(), identity.name.clone()))
    }

    fn push_frame(
        &self,
        pending: &mut PendingEvents,
        frame: NativeFrame,
    ) -> Result<EventSlot, NativeStreamFailure> {
        pending.push(frame).map_err(|failure| self.pending_failure(failure))
    }

    fn approve_slot(
        &self,
        pending: &mut PendingEvents,
        slot: EventSlot,
    ) -> Result<(), NativeStreamFailure> {
        pending.approve(slot).map_err(|failure| self.pending_failure(failure))
    }

    fn invalid(&self) -> NativeStreamFailure {
        self.failure(NativeStreamFailureKind::InvalidFrame)
    }
    fn input_limit(&self) -> NativeStreamFailure {
        self.failure(NativeStreamFailureKind::InputLimit)
    }
    fn evaluation_failed(&self) -> NativeStreamFailure {
        self.failure(NativeStreamFailureKind::EvaluationFailed)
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

struct ItemIdentity {
    item_id: String,
    call_id: String,
    name: String,
    arguments: Option<String>,
}

struct EventIdentity {
    item_id: String,
    output_index: u64,
}

fn event_identity(object: &Map<String, Value>) -> Result<EventIdentity, NativeStreamFailure> {
    let item_id = object.get("item_id").and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(NativeStreamFailure::invalid_frame)?
        .to_string();
    Ok(EventIdentity { item_id, output_index: output_index_of(object)? })
}

fn output_index_of(object: &Map<String, Value>) -> Result<u64, NativeStreamFailure> {
    object.get("output_index").and_then(Value::as_u64)
        .ok_or_else(NativeStreamFailure::invalid_frame)
}

fn item_identity(item: &Value) -> Result<ItemIdentity, NativeStreamFailure> {
    let object = item.as_object().ok_or_else(NativeStreamFailure::invalid_frame)?;
    if object.get("type").and_then(Value::as_str) != Some("function_call") {
        return Err(NativeStreamFailure::invalid_frame());
    }
    let arguments = match object.get("arguments") {
        None => None,
        Some(Value::String(arguments)) => Some(arguments.clone()),
        Some(_) => return Err(NativeStreamFailure::invalid_frame()),
    };
    Ok(ItemIdentity {
        item_id: required_string(object, "id")?,
        call_id: required_string(object, "call_id")?,
        name: required_string(object, "name")?,
        arguments,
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

fn ensure_consistent(raw: &str, supplied: &str) -> Result<(), NativeStreamFailure> {
    let invalid = || NativeStreamFailure::invalid_frame();
    let assembled = ArgumentSlots::decode_text(raw).map_err(|_| invalid())?;
    let repeated = ArgumentSlots::decode_text(supplied).map_err(|_| invalid())?;
    if assembled == repeated { Ok(()) } else { Err(invalid()) }
}

fn remove_item_arguments(item: &mut Value) {
    if let Some(object) = item.as_object_mut() { object.remove("arguments"); }
}

fn set_item_arguments(item: &mut Value, arguments: &str) -> Result<(), NativeStreamFailure> {
    let object = item.as_object_mut().ok_or_else(NativeStreamFailure::invalid_frame)?;
    if !object.get("arguments").is_some_and(Value::is_string) {
        return Err(NativeStreamFailure::invalid_frame());
    }
    object.insert("arguments".to_string(), Value::String(arguments.to_string()));
    Ok(())
}
