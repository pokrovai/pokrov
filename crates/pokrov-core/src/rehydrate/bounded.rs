//! Bounded native restoration with per-fragment budget charging.

use super::{
    rehydrate_tokens_and_variants, rehydrate_tokens_only, RehydrationMap, RehydrateReport,
};

/// The restored text would exceed the caller's byte limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoreLimitExceeded;

/// Restores text without appending any fragment that exceeds the byte limit.
/// No partially restored text is returned on exhaustion.
pub fn rehydrate_text_bounded(
    text: &str,
    map: &RehydrationMap,
    max_bytes: usize,
) -> Result<(String, RehydrateReport), RestoreLimitExceeded> {
    restore_text(text, map, Some(max_bytes))
}

pub(super) fn restore_text(
    text: &str,
    map: &RehydrationMap,
    limit: Option<usize>,
) -> Result<(String, RehydrateReport), RestoreLimitExceeded> {
    let data = text.as_bytes();
    let mut buffer = RestoreBuffer {
        output: Vec::with_capacity(data.len().min(limit.unwrap_or(usize::MAX))),
        remaining: limit,
    };
    let report = if map.is_empty() {
        buffer.append(data)?;
        RehydrateReport::default()
    } else if map.has_substitutions() {
        rehydrate_tokens_and_variants(data, map, &mut buffer)?
    } else {
        rehydrate_tokens_only(data, map, &mut buffer)?
    };
    // Tokens are pure ASCII; replacing them with UTF-8 fragments preserves
    // validity of the surrounding text.
    let restored_text = String::from_utf8(buffer.output)
        .expect("rehydration replaces ASCII tokens within valid UTF-8 input");
    Ok((restored_text, report))
}

pub(super) struct RestoreBuffer {
    output: Vec<u8>,
    remaining: Option<usize>,
}

impl RestoreBuffer {
    pub(super) fn append(&mut self, bytes: &[u8]) -> Result<(), RestoreLimitExceeded> {
        if let Some(remaining) = &mut self.remaining {
            *remaining = remaining.checked_sub(bytes.len()).ok_or(RestoreLimitExceeded)?;
        }
        self.output.extend_from_slice(bytes);
        Ok(())
    }
}
