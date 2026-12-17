//! Completed native text fields retained for repeated full representations.

use super::super::driver::ItemFamily;
use super::super::NativeStreamFailure;
use super::super::NativeStreamFailureKind;
use super::{NativeTextState, TextKey, TextKind, MAX_COMPLETED_TEXT_FIELDS};

const ITEM_FAMILY_RECORD_BASE: u64 = u64::MAX - 3;

/// Raw and released text retained for one completed logical field.
pub(super) struct CompletedText {
    pub(super) raw: String,
    pub(super) approved: String,
}

/// Builds the reserved completed-map key carrying one item family record.
///
/// The custom-tool-input kind with an otherwise unreachable content index keeps
/// family records disjoint from every real text or custom field key.
pub(super) fn item_family_key(
    item_id: &str,
    output_index: u64,
    family: ItemFamily,
) -> TextKey {
    let offset = match family {
        ItemFamily::Text => 0,
        ItemFamily::FunctionCall => 1,
        ItemFamily::CustomToolCall => 2,
        ItemFamily::Other => 3,
    };
    TextKey {
        item_id: item_id.to_string(),
        output_index,
        content_index: ITEM_FAMILY_RECORD_BASE + offset,
        kind: TextKind::CustomToolInput,
    }
}

pub(super) fn item_family_record_family(key: &TextKey) -> Option<ItemFamily> {
    if key.kind != TextKind::CustomToolInput {
        return None;
    }
    match key.content_index {
        index if index == ITEM_FAMILY_RECORD_BASE => Some(ItemFamily::Text),
        index if index == ITEM_FAMILY_RECORD_BASE + 1 => Some(ItemFamily::FunctionCall),
        index if index == ITEM_FAMILY_RECORD_BASE + 2 => Some(ItemFamily::CustomToolCall),
        index if index == ITEM_FAMILY_RECORD_BASE + 3 => Some(ItemFamily::Other),
        _ => None,
    }
}

pub(super) fn is_item_family_record(key: &TextKey) -> bool {
    item_family_record_family(key).is_some()
}

impl CompletedText {
    fn retained_len(&self) -> usize {
        self.raw.len().saturating_add(self.approved.len())
    }
}

impl NativeTextState {
    pub(super) fn put_completed(
        &mut self,
        key: TextKey,
        raw: String,
        approved: String,
    ) -> Result<(), NativeStreamFailure> {
        let exists = self.completed.contains_key(&key);
        if !exists
            && self
                .completed
                .keys()
                .filter(|existing| !is_item_family_record(existing))
                .count()
                >= MAX_COMPLETED_TEXT_FIELDS
        {
            return Err(self.failure(NativeStreamFailureKind::InputLimit));
        }
        let key_len = key.item_id.len();
        let next_len = raw
            .len()
            .saturating_add(approved.len())
            .saturating_add(key_len);
        let previous = self.completed.remove(&key).map_or(0, |completed| {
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
        self.completed
            .insert(key, CompletedText { raw, approved });
        Ok(())
    }

    /// Reuses the recorded approved text when the repeated raw value matches.
    pub(super) fn completed_approved(
        &self,
        key: &TextKey,
        raw: &str,
    ) -> Result<Option<String>, NativeStreamFailure> {
        let Some(completed) = self.completed.get(key) else {
            return Ok(None);
        };
        if completed.raw != raw {
            return Err(self.failure(NativeStreamFailureKind::InvalidFrame));
        }
        Ok(Some(completed.approved.clone()))
    }
}
