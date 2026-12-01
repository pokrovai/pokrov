//! Chat Completions delta text restoration shared by the generic JSON branch
//! and the tool-argument event pipeline.
//!
//! Eligible `choices[].delta.content` and `choices[].delta.reasoning_content`
//! strings are detached before the generic leaf pass, restored through one
//! per-`(choice, field)` token carry, and written back into the original
//! choice position. Restored originals never re-enter the generic pass.
//!
//! A choice with a non-null `finish_reason` flushes both of its text legs as
//! synthetic `chat.completion.chunk` events. When the finishing frame itself
//! carries text, the held suffix and a re-emitted finish notification follow
//! that text so delivery never inverts last text and held suffix. Every
//! synthetic event reuses the approved chunk's bounded identity envelope.
//!
//! A choice without an explicit numeric `index` cannot be mapped safely on
//! the wire: its text restores complete tokens within the current event only
//! and never joins a carry, so a split token stays visible instead of being
//! emitted under a guessed index.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use super::{CarryKey, ChatTextField, EventRehydrator, MAX_CARRY_KEYS};
use crate::rehydrate::{holdback_index, rehydrate_text};

/// Largest `id`/`model`/`system_fingerprint` copied into a synthetic chunk.
/// A longer value is omitted rather than truncated.
const MAX_CHAT_ENVELOPE_FIELD_BYTES: usize = 256;

/// Bounded provider chunk envelope copied onto synthetic Chat events. Only
/// identity members are copied; `usage`, `logprobs` and other payload members
/// never are.
#[derive(Clone)]
pub(crate) struct ChatEnvelope {
    id: Option<String>,
    model: Option<String>,
    created: Option<Value>,
    system_fingerprint: Option<String>,
}

impl ChatEnvelope {
    /// Extracts a Chat chunk envelope from the restored event. Returns `None`
    /// only when the chunk supplies no identity member at all, which keeps a
    /// previously cached envelope. When identity members are supplied but
    /// rejected (non-string, non-numeric, or over the byte limit), the
    /// returned envelope keeps only accepted members from this chunk — possibly
    /// none — so a rejected field never revives an older value.
    pub(crate) fn from_chunk(json: &Value) -> Option<Self> {
        const MEMBERS: [&str; 4] = ["id", "model", "created", "system_fingerprint"];
        if !MEMBERS.iter().any(|member| json.get(*member).is_some()) {
            return None;
        }
        Some(Self {
            id: bounded_member(json, "id"),
            model: bounded_member(json, "model"),
            created: json.get("created").filter(|value| value.is_number()).cloned(),
            system_fingerprint: bounded_member(json, "system_fingerprint"),
        })
    }

    /// Copies the envelope onto a synthetic event object.
    fn apply(&self, event: &mut Map<String, Value>) {
        if let Some(id) = &self.id {
            event.insert("id".to_string(), Value::String(id.clone()));
        }
        if let Some(model) = &self.model {
            event.insert("model".to_string(), Value::String(model.clone()));
        }
        if let Some(created) = &self.created {
            event.insert("created".to_string(), created.clone());
        }
        if let Some(fingerprint) = &self.system_fingerprint {
            event.insert(
                "system_fingerprint".to_string(),
                Value::String(fingerprint.clone()),
            );
        }
    }
}

/// Returns a bounded string member, omitting non-string and over-long values
/// instead of truncating them.
fn bounded_member(json: &Value, name: &str) -> Option<String> {
    let value = json.get(name)?.as_str()?;
    (value.len() <= MAX_CHAT_ENVELOPE_FIELD_BYTES).then(|| value.to_string())
}

/// Values detached from one event and the choices that terminate in it.
pub(crate) struct ChatTextPass {
    detached: Vec<DetachedText>,
    terminal: Vec<TerminalChoice>,
}

struct DetachedText {
    position: usize,
    explicit_index: Option<i64>,
    field: ChatTextField,
    text: String,
}

struct TerminalChoice {
    position: usize,
    explicit_index: Option<i64>,
    /// Whether this event delivers non-empty text for the terminating choice;
    /// a held suffix then follows that text instead of preceding it.
    has_text: bool,
}

/// Restoration result: synthetic events that must precede or follow the
/// restored body, and whether that body changed.
pub(crate) struct ChatTextRestore {
    pub(crate) before: Vec<String>,
    pub(crate) after: Vec<String>,
    pub(crate) changed: bool,
}

impl ChatTextPass {
    /// Detaches every eligible string before `rehydrate_value` runs. Values
    /// are moved out and replaced with an empty placeholder so writeback can
    /// address the exact choice position and field.
    pub(crate) fn detach(json: &mut Value) -> Self {
        let mut pass = Self { detached: Vec::new(), terminal: Vec::new() };
        if !json.get("choices").is_some_and(Value::is_array) {
            return pass;
        }
        let choices = json.get_mut("choices").and_then(Value::as_array_mut).expect("checked array");
        for (position, choice) in choices.iter_mut().enumerate() {
            let explicit_index = choice.get("index").and_then(Value::as_i64);
            let mut has_text = false;
            if let Some(delta) = choice.get_mut("delta").and_then(Value::as_object_mut) {
                for field in ChatTextField::ALL {
                    let Some(Value::String(slot)) = delta.get_mut(field.key()) else { continue };
                    let text = std::mem::take(slot);
                    has_text |= !text.is_empty();
                    pass.detached.push(DetachedText {
                        position,
                        explicit_index,
                        field,
                        text,
                    });
                }
            }
            if choice.get("finish_reason").is_some_and(|reason| !reason.is_null()) {
                pass.terminal.push(TerminalChoice { position, explicit_index, has_text });
            }
        }
        pass
    }

    /// Writes each restored value back into `restored` and flushes the text
    /// carries of terminating choices. The caller re-serializes `restored`
    /// when the result reports a change.
    pub(crate) fn restore(
        self,
        rehydrator: &mut EventRehydrator,
        restored: &mut Value,
    ) -> ChatTextRestore {
        let had_detached_text = !self.detached.is_empty();
        let had_pending_carries = !rehydrator.delta_carry.is_empty();
        let mut changed = false;
        for entry in self.detached {
            let processed = match entry.explicit_index {
                Some(choice) => process_delta_content(
                    rehydrator,
                    CarryKey::ChatText { choice, field: entry.field },
                    &entry.text,
                ),
                None => restore_in_place(rehydrator, &entry.text),
            };
            changed |= processed != entry.text;
            let path = format!("/choices/{}/delta/{}", entry.position, entry.field.key());
            if let Some(slot) = restored.pointer_mut(&path) {
                *slot = Value::String(processed);
            }
        }
        // Synthetic events must carry the identity the client will see, so a
        // needed envelope is read from the restored chunk after the generic
        // pass and text writeback. Capturing is skipped for ordinary chunks
        // that cannot contribute a holdback, a pending carry, or a terminal
        // flush; this keeps the hot path from re-reading identity on every
        // Chat chunk. A chunk without identity members keeps the cache.
        let terminal_has_carry = self.terminal.iter().any(|terminal| {
            terminal.explicit_index.is_some_and(|choice| {
                ChatTextField::ALL.iter().any(|field| {
                    rehydrator
                        .delta_carry
                        .contains_key(&CarryKey::ChatText { choice, field: *field })
                })
            })
        });
        if (had_detached_text || had_pending_carries || terminal_has_carry)
            && restored.get("choices").is_some_and(Value::is_array)
        {
            if let Some(observed) = ChatEnvelope::from_chunk(restored) {
                rehydrator.chat_envelope = Some(observed);
            }
        }
        let mut before = Vec::new();
        let mut after = Vec::new();
        for terminal in self.terminal {
            // A choice without an explicit index has no safe wire identity and
            // never owns a carry, so it is skipped before any lookup.
            let Some(index) = terminal.explicit_index else { continue };
            let keys = ChatTextField::ALL.map(|field| CarryKey::ChatText { choice: index, field });
            let carries = take_carries(rehydrator, &keys);
            if carries.is_empty() {
                continue;
            }
            let envelope = rehydrator.chat_envelope.as_ref();
            if terminal.has_text {
                let path = format!("/choices/{}/finish_reason", terminal.position);
                let reason = restored
                    .pointer_mut(&path)
                    .map(|slot| std::mem::replace(slot, Value::Null))
                    .unwrap_or(Value::Null);
                changed = true;
                after.extend(synthesize_carry_events(carries, envelope));
                after.push(synthesize_finish_event(index, reason, envelope));
            } else {
                before.extend(carries);
            }
        }
        let envelope = rehydrator.chat_envelope.as_ref();
        ChatTextRestore { before: synthesize_carry_events(before, envelope), after, changed }
    }
}

/// Restores complete known tokens in one event without starting a carry. An
/// absent index cannot be mapped safely on the wire, so a split token stays
/// literal (fail-visible).
fn restore_in_place(rehydrator: &mut EventRehydrator, text: &str) -> String {
    let (restored, report) = rehydrate_text(text, &rehydrator.map);
    rehydrator.accumulate(report);
    restored
}

/// Joins the carry for `key` with the next delta text, holds back the trailing
/// proper token prefix, and restores complete tokens in the emittable part.
/// A leg without a prior carry scans the detached string in place and copies
/// only the held suffix. Past `MAX_CARRY_KEYS` distinct legs the carry join is
/// skipped so a hostile leg spray cannot grow the map without bound; complete
/// in-event tokens still restore.
pub(crate) fn process_delta_content(
    rehydrator: &mut EventRehydrator,
    key: CarryKey,
    content: &str,
) -> String {
    if !rehydrator.delta_carry.contains_key(&key) && rehydrator.delta_carry.len() >= MAX_CARRY_KEYS
    {
        return restore_in_place(rehydrator, content);
    }
    let Some(mut carry) = rehydrator.delta_carry.remove(&key) else {
        let cut = holdback_index(content.as_bytes(), &rehydrator.map);
        let (emit, tail) = content.split_at(cut);
        if !tail.is_empty() {
            rehydrator.delta_carry.insert(key, tail.to_string());
        }
        let (restored, report) = rehydrate_text(emit, &rehydrator.map);
        rehydrator.accumulate(report);
        return restored;
    };
    carry.push_str(content);
    let cut = holdback_index(carry.as_bytes(), &rehydrator.map);
    let (emit, tail) = carry.split_at(cut);
    if !tail.is_empty() {
        rehydrator.delta_carry.insert(key, tail.to_string());
    }
    let (restored, report) = rehydrate_text(emit, &rehydrator.map);
    rehydrator.accumulate(report);
    restored
}

/// Drains the carries of the given (terminated) legs into synthetic events.
pub(crate) fn flush_carries(rehydrator: &mut EventRehydrator, keys: &[CarryKey]) -> Vec<String> {
    let carries = take_carries(rehydrator, keys);
    synthesize_carry_events(carries, rehydrator.chat_envelope.as_ref())
}

/// Drains every pending carry without ending the response identity. Used by
/// mid-stream barriers that continue the stream (oversize/ambiguous bypass,
/// error drains) and must keep the envelope cache for later synthetic chunks.
pub(crate) fn drain_all_carries(rehydrator: &mut EventRehydrator) -> Vec<String> {
    let keys: Vec<CarryKey> = rehydrator.delta_carry.keys().copied().collect();
    flush_carries(rehydrator, &keys)
}

/// Terminal carry flush for `[DONE]` and clean EOF: drains every pending
/// carry, then clears the cached envelope because the response identity ends
/// here and a reused restorer must not stamp a later response with it.
pub(crate) fn flush_all_carries(rehydrator: &mut EventRehydrator) -> Vec<String> {
    let events = drain_all_carries(rehydrator);
    rehydrator.chat_envelope = None;
    events
}

/// Removes the carries for `keys`. A held carry can be a complete
/// abbreviation (for example `__PKV_173d...` awaiting its optional `__`), so
/// the same restore pass runs over it before it is flushed. Incomplete
/// prefixes and ambiguous forms stay literal and count once.
fn take_carries(rehydrator: &mut EventRehydrator, keys: &[CarryKey]) -> Vec<(CarryKey, String)> {
    let mut carries = Vec::new();
    for key in keys {
        if let Some(carry) = rehydrator.delta_carry.remove(key) {
            if !carry.is_empty() {
                let (restored, report) = rehydrate_text(&carry, &rehydrator.map);
                rehydrator.accumulate(report);
                carries.push((*key, restored));
            }
        }
    }
    carries
}

/// Groups Chat carries into one choice entry per explicit index so both fields
/// of a choice share an entry, then appends the Responses text events.
fn synthesize_carry_events(
    carries: Vec<(CarryKey, String)>,
    envelope: Option<&ChatEnvelope>,
) -> Vec<String> {
    let mut by_choice: BTreeMap<i64, Map<String, Value>> = BTreeMap::new();
    let mut responses = Vec::new();
    for (key, carry) in carries {
        match key {
            CarryKey::ChatText { choice, field } => {
                by_choice
                    .entry(choice)
                    .or_default()
                    .insert(field.key().to_string(), Value::String(carry));
            }
            CarryKey::ResponsesText => responses.push(format!(
                "data: {}",
                json!({"type": "response.output_text.delta", "delta": carry})
            )),
        }
    }
    let mut events = Vec::new();
    if !by_choice.is_empty() {
        let choices: Vec<Value> = by_choice
            .into_iter()
            .map(|(index, delta)| json!({"index": index, "delta": delta}))
            .collect();
        events.push(format!("data: {}", synthetic_chunk(envelope, choices)));
    }
    events.extend(responses);
    events
}

/// Builds a `chat.completion.chunk` object with the identity envelope and the
/// given choice entries. No other provider payload member is copied.
fn synthetic_chunk(envelope: Option<&ChatEnvelope>, choices: Vec<Value>) -> Value {
    let mut event = Map::new();
    event.insert("object".to_string(), Value::String("chat.completion.chunk".to_string()));
    if let Some(envelope) = envelope {
        envelope.apply(&mut event);
    }
    event.insert("choices".to_string(), Value::Array(choices));
    Value::Object(event)
}

/// Finishing frame whose last text was delivered before the held suffix and
/// whose finish notification is therefore re-emitted after it.
fn synthesize_finish_event(
    index: i64,
    reason: Value,
    envelope: Option<&ChatEnvelope>,
) -> String {
    let choice = json!({"index": index, "delta": {}, "finish_reason": reason});
    format!("data: {}", synthetic_chunk(envelope, vec![choice]))
}

#[cfg(test)]
mod tests;
