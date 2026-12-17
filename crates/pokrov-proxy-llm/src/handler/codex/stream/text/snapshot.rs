//! Repeated full-text resolution for output item and terminal snapshots.

use std::ops::Bound;

use serde_json::Value;

use super::super::driver::ItemFamily;
use super::super::remainder::{FieldSegment, HeldField};
use super::super::{
    NativeStreamFailure, NativeStreamFailureKind, NativeStreamObservations, PendingEvents,
};
use super::completed::{is_item_family_record, item_family_key, CompletedText};
use super::{NativeTextState, TextKey, TextKind, MAX_COMPLETED_TEXT_FIELDS};
use crate::handler::codex::NativeOutputPolicy;

const ITEM_FAMILY_RECORD_BYTES: usize =
    std::mem::size_of::<TextKey>() + std::mem::size_of::<CompletedText>();

/// One repeated text field whose raw snapshot value must match its committed
/// field before the released text is reused.
pub(crate) struct ItemTextField<'a> {
    pub(super) item_id: &'a str,
    pub(super) output_index: u64,
    pub(super) content_index: u64,
    pub(super) kind: TextKind,
    pub(super) path: Vec<FieldSegment>,
    pub(super) raw: String,
}

struct OwnedItemTextField {
    key: TextKey,
    path: Vec<FieldSegment>,
    raw: String,
}

/// Collects output_text/refusal/reasoning_text parts of `item.content` and
/// summary_text parts of `item.summary` with their array paths.
pub(crate) fn collect_item_texts<'a>(
    item: &'a Value,
    base: Vec<FieldSegment>,
    item_id: &'a str,
    output_index: u64,
) -> Result<Vec<ItemTextField<'a>>, NativeStreamFailure> {
    let object = item
        .as_object()
        .ok_or_else(NativeStreamFailure::invalid_frame)?;
    let mut fields = Vec::new();
    collect_parts(
        object.get("content"),
        "content",
        content_kind,
        &base,
        item_id,
        output_index,
        &mut fields,
    )?;
    collect_parts(
        object.get("summary"),
        "summary",
        summary_kind,
        &base,
        item_id,
        output_index,
        &mut fields,
    )?;
    Ok(fields)
}

impl NativeTextState {
    /// Checks identity, output-index and family consistency for one output
    /// item before any item-specific state machine consumes it.
    pub(crate) fn bind_item_identity(
        &mut self,
        item_id: &str,
        output_index: u64,
        family: ItemFamily,
    ) -> Result<(), NativeStreamFailure> {
        if item_id.trim().is_empty() {
            return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
        }
        self.ensure_identity_bound(item_id, output_index)?;
        let stored = self.stored_item_family(item_id, output_index);
        if stored.is_some_and(|existing| existing != family) {
            return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
        }
        let (has_text, has_custom) =
            self.implied_item_families(item_id, output_index, family);
        if has_text && has_custom {
            return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
        }
        if (has_text && family != ItemFamily::Text)
            || (has_custom && family != ItemFamily::CustomToolCall)
        {
            return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
        }
        if stored.is_none() {
            let record_len = item_id
                .len()
                .checked_add(ITEM_FAMILY_RECORD_BYTES)
                .ok_or_else(|| self.failure(NativeStreamFailureKind::InputLimit))?;
            let next_total = self
                .retained_bytes
                .checked_add(record_len)
                .ok_or_else(|| self.failure(NativeStreamFailureKind::InputLimit))?;
            if next_total > self.max_retained_bytes {
                return Err(self.failure(NativeStreamFailureKind::InputLimit));
            }
            self.retained_bytes = next_total;
            self.completed.insert(
                item_family_key(item_id, output_index, family),
                CompletedText {
                    raw: String::new(),
                    approved: String::new(),
                },
            );
        }
        Ok(())
    }

    /// Resolves collected texts against open fields (verify raw before
    /// flush + complete), the completed map (verify raw, reuse approved) and
    /// unseen texts (one whole-piece evaluation via process_complete,
    /// recorded).
    pub(crate) fn resolve_item_texts(
        &mut self,
        fields: Vec<ItemTextField<'_>>,
        pending: &mut PendingEvents,
        policy: &NativeOutputPolicy,
    ) -> Result<Vec<HeldField>, NativeStreamFailure> {
        if let Some(first) = fields.first() {
            let key_bytes = fields.len().saturating_mul(first.item_id.len());
            if key_bytes > self.max_retained_bytes {
                return Err(self.failure(NativeStreamFailureKind::InputLimit));
            }
        }
        self.validate_item_identities(&fields)?;
        let mut owned = Vec::with_capacity(fields.len());
        for field in fields {
            owned.push(OwnedItemTextField {
                key: TextKey {
                    item_id: field.item_id.to_string(),
                    output_index: field.output_index,
                    content_index: field.content_index,
                    kind: field.kind,
                },
                path: field.path,
                raw: field.raw,
            });
        }
        self.validate_item_texts(&owned)?;
        let mut held = Vec::with_capacity(owned.len());
        for field in owned {
            let OwnedItemTextField { key, path, raw } = field;
            let approved = if self.fields.contains_key(&key) {
                let open = self.remove_field(&key);
                if open.raw != raw {
                    return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
                }
                let approved = self.flush_field(open, pending, policy)?;
                self.put_completed(key, raw, approved.clone())?;
                approved
            } else if let Some(approved) = self.completed_approved(&key, &raw)? {
                approved
            } else {
                let approved = self.process_complete(&raw, policy)?;
                self.put_completed(key, raw, approved.clone())?;
                approved
            };
            held.push(HeldField { path, text: approved });
        }
        Ok(held)
    }

    fn ensure_identity_bound(
        &mut self,
        item_id: &str,
        output_index: u64,
    ) -> Result<(), NativeStreamFailure> {
        let bound = self
            .item_outputs
            .get(item_id)
            .is_some_and(|existing| *existing == output_index)
            && self
                .output_items
                .get(&output_index)
                .is_some_and(|existing| existing == item_id);
        if bound {
            return Ok(());
        }
        self.bind_identity(item_id, output_index)
    }

    fn stored_item_family(&self, item_id: &str, output_index: u64) -> Option<ItemFamily> {
        [
            ItemFamily::Text,
            ItemFamily::FunctionCall,
            ItemFamily::CustomToolCall,
            ItemFamily::Other,
        ]
        .into_iter()
        .find(|family| {
            let key = item_family_key(item_id, output_index, *family);
            self.completed.contains_key(&key)
        })
    }

    fn implied_item_families(
        &self,
        item_id: &str,
        output_index: u64,
        family: ItemFamily,
    ) -> (bool, bool) {
        if self.item_outputs.get(item_id) != Some(&output_index) {
            return (false, false);
        }
        let probe = TextKey {
            item_id: item_id.to_string(),
            output_index: 0,
            content_index: 0,
            kind: TextKind::OutputText,
        };
        // Text accepts implied text and custom calls accept implied custom
        // input, so each scans only the opposing family's state.
        let scan_text = family != ItemFamily::Text;
        let scan_custom = family != ItemFamily::CustomToolCall;
        let mut has_text = false;
        let mut has_custom = false;
        if scan_text {
            for (key, _) in self
                .fields
                .range((Bound::Included(&probe), Bound::Unbounded))
            {
                if key.item_id != item_id {
                    break;
                }
                if key.output_index == output_index {
                    if key.kind == TextKind::CustomToolInput {
                        has_custom = true;
                    } else {
                        has_text = true;
                    }
                }
                if has_text && has_custom {
                    return (has_text, has_custom);
                }
            }
            for (key, _) in self
                .completed
                .range((Bound::Included(&probe), Bound::Unbounded))
            {
                if key.item_id != item_id {
                    break;
                }
                if is_item_family_record(key) {
                    continue;
                }
                if key.output_index == output_index {
                    if key.kind == TextKind::CustomToolInput {
                        has_custom = true;
                    } else {
                        has_text = true;
                    }
                }
                if has_text && has_custom {
                    return (has_text, has_custom);
                }
            }
        }
        if scan_custom && family == ItemFamily::Text {
            // Open custom inputs share the fields map; completed custom inputs
            // are stored in custom_completed.
            for (key, _) in self
                .fields
                .range((Bound::Included(&probe), Bound::Unbounded))
            {
                if key.item_id != item_id {
                    break;
                }
                if key.output_index == output_index
                    && key.kind == TextKind::CustomToolInput
                {
                    has_custom = true;
                    break;
                }
            }
        }
        if scan_custom && !has_custom {
            for (key, _) in self
                .custom_completed
                .range((Bound::Included(&probe), Bound::Unbounded))
            {
                if key.item_id != item_id {
                    break;
                }
                if key.output_index == output_index {
                    has_custom = true;
                    break;
                }
            }
        }
        if scan_custom && !has_custom {
            for (key, _) in self
                .custom_bindings
                .range((Bound::Included(&probe), Bound::Unbounded))
            {
                if key.item_id != item_id {
                    break;
                }
                if key.output_index == output_index {
                    has_custom = true;
                    break;
                }
            }
        }
        (has_text, has_custom)
    }

    fn validate_item_identities(
        &mut self,
        fields: &[ItemTextField<'_>],
    ) -> Result<(), NativeStreamFailure> {
        for (index, field) in fields.iter().enumerate() {
            let duplicate = fields[..index].iter().any(|earlier| {
                earlier.item_id == field.item_id && earlier.output_index == field.output_index
            });
            if !duplicate {
                self.ensure_identity_bound(field.item_id, field.output_index)?;
            }
        }
        Ok(())
    }

    fn validate_item_texts(
        &self,
        fields: &[OwnedItemTextField],
    ) -> Result<(), NativeStreamFailure> {
        for field in fields {
            let key = &field.key;
            let conflict = self
                .fields
                .keys()
                .chain(self.completed.keys().filter(|stored| !is_item_family_record(stored)))
                .chain(self.custom_completed.keys())
                .any(|stored| conflicting_part_kind(stored, key));
            if conflict {
                return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
            }
            if let Some(open) = self.fields.get(key) {
                if open.raw != field.raw {
                    return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
                }
            }
            if let Some(completed) = self.completed.get(key) {
                if completed.raw != field.raw {
                    return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
                }
            }
        }
        self.check_item_text_limits(fields)
    }

    fn check_item_text_limits(
        &self,
        fields: &[OwnedItemTextField],
    ) -> Result<(), NativeStreamFailure> {
        let mut projected = self
            .completed
            .keys()
            .filter(|key| !is_item_family_record(key))
            .count();
        for (index, field) in fields.iter().enumerate() {
            let key = &field.key;
            if self.completed.contains_key(key)
                || fields[..index]
                    .iter()
                    .any(|earlier| &earlier.key == key)
            {
                continue;
            }
            projected = projected.saturating_add(1);
        }
        for stored in self.fields.keys() {
            if stored.kind != TextKind::CustomToolInput
                && !self.completed.contains_key(stored)
                && !fields
                    .iter()
                    .any(|collected| &collected.key == stored)
            {
                projected = projected.saturating_add(1);
            }
        }
        if projected > MAX_COMPLETED_TEXT_FIELDS {
            return Err(self.failure(NativeStreamFailureKind::InputLimit));
        }
        Ok(())
    }
}

fn conflicting_part_kind(stored: &TextKey, supplied: &TextKey) -> bool {
    stored.item_id == supplied.item_id
        && stored.output_index == supplied.output_index
        && stored.content_index == supplied.content_index
        && stored.kind != supplied.kind
        && stored.kind.index_field() == supplied.kind.index_field()
}

fn content_kind(part_type: &str) -> Option<TextKind> {
    match part_type {
        "output_text" => Some(TextKind::OutputText),
        "refusal" => Some(TextKind::Refusal),
        "reasoning_text" => Some(TextKind::ReasoningText),
        _ => None,
    }
}

fn summary_kind(part_type: &str) -> Option<TextKind> {
    match part_type {
        "summary_text" => Some(TextKind::ReasoningSummaryText),
        _ => None,
    }
}

fn collect_parts<'a>(
    container: Option<&Value>,
    container_key: &'static str,
    kind_for: fn(&str) -> Option<TextKind>,
    base: &[FieldSegment],
    item_id: &'a str,
    output_index: u64,
    fields: &mut Vec<ItemTextField<'a>>,
) -> Result<(), NativeStreamFailure> {
    let Some(container) = container else {
        return Ok(());
    };
    let parts = container
        .as_array()
        .ok_or_else(NativeStreamFailure::invalid_frame)?;
    for (index, part) in parts.iter().enumerate() {
        let part = part
            .as_object()
            .ok_or_else(NativeStreamFailure::invalid_frame)?;
        let Some(kind) = part
            .get("type")
            .and_then(Value::as_str)
            .and_then(kind_for)
        else {
            continue;
        };
        if fields.len() >= MAX_COMPLETED_TEXT_FIELDS {
            return Err(NativeStreamFailure::input_limit(
                NativeStreamObservations::default(),
            ));
        }
        let field_name = kind.done_field();
        let raw = part
            .get(field_name)
            .and_then(Value::as_str)
            .ok_or_else(NativeStreamFailure::invalid_frame)?;
        let mut path = base.to_vec();
        path.push(FieldSegment::Key(container_key));
        path.push(FieldSegment::Index(index));
        path.push(FieldSegment::Key(field_name));
        fields.push(ItemTextField {
            item_id,
            output_index,
            content_index: index as u64,
            kind,
            path,
            raw: raw.to_string(),
        });
    }
    Ok(())
}
