//! Streaming holdback: how much of a pending tail can be emitted without
//! splitting a token or substitution variant that may still complete.
//!
//! Tokens are scanned through their `__PKV_` markers, so a complete token
//! advances the resolved boundary and its own `__` terminator can never be
//! mistaken for the start of the next token. With dictionary rules active, a
//! complete variant before the next marker is resolved the same way, and the
//! final window is also checked for a proper variant prefix.

use std::ops::Bound;

use super::{abbreviation, find_subslice, RehydrationMap, MAX_SUBSTITUTION_BYTES, TOKEN_PREFIX};

/// Earliest index at which the pending tail is a proper prefix of a known
/// token or substitution variant; bytes before it can never complete a match
/// and may be emitted. Scans `__PKV_` occurrences left to right: complete
/// token matches advance the resolved boundary so a token's own `__`
/// terminator is not mistaken for the start of the next token.
pub(super) fn holdback_index(pending: &[u8], map: &RehydrationMap) -> usize {
    let len = pending.len();
    let substitutions = map.has_substitutions();
    let mut resolved_end = 0usize;
    let mut scan = 0usize;
    // Cached next complete variant after `scan`: absolute start and byte
    // length. `variant_scanned` separates "no variant in this suffix" — which
    // stays true for every later suffix — from "not searched yet".
    let mut variant_match: Option<(usize, usize)> = None;
    let mut variant_scanned = false;
    while scan < len {
        let Some(offset) = find_subslice(&pending[scan..], TOKEN_PREFIX.as_bytes()) else {
            break;
        };
        let pos = scan + offset;
        if substitutions {
            if !variant_scanned || variant_match.is_some_and(|(start, _)| start < scan) {
                variant_match = map
                    .substitutions
                    .find(&pending[scan..])
                    .map(|(start, variant, _)| (scan + start, variant.len()));
                variant_scanned = true;
            }
            // A complete variant wholly before the next marker is already
            // resolved, so its bytes are never held and a marker shape inside
            // it is not treated as a token start. An exact tie stays with the
            // token branch, matching the restore pass.
            if let Some((start, variant_len)) = variant_match {
                if start < pos {
                    resolved_end = start + variant_len;
                    scan = resolved_end;
                    variant_scanned = false;
                    continue;
                }
            }
        }
        if let Some((token, _)) = map.longest_match_at(&pending[pos..]) {
            resolved_end = pos + token.len();
            scan = resolved_end;
            continue;
        }
        if is_proper_token_prefix(&pending[pos..], map) {
            return pos;
        }
        if abbreviation::hold_at(&pending[pos..], map) {
            return pos;
        }
        if let Some(restored) = abbreviation::restore_at(&pending[pos..], map) {
            // A complete abbreviation owns its trailing `__`; without this
            // boundary the fallback below would mistake that suffix for the
            // start of the next token.
            resolved_end = pos + restored.consumed;
            scan = resolved_end;
            continue;
        }
        // A rejected marker stays wholly literal: skip its dot/underscore
        // run so the fallback cannot restore a valid prefix of a malformed
        // form (`__PKV_...__` from `...____`) or reuse its underscores.
        resolved_end = resolved_end.max(pos + abbreviation::run_end(&pending[pos..], map));
        scan = resolved_end;
    }

    // Tails shorter than `__PKV_` cannot be found by the scan above but may
    // still grow into a token (e.g. a chunk ending in `__`). They are only
    // considered beyond the last resolved token boundary.
    let tail_start = len.saturating_sub(TOKEN_PREFIX.len() - 1).max(resolved_end);
    let mut hold = None;
    for idx in tail_start..len {
        if is_proper_token_prefix(&pending[idx..], map) {
            hold = Some(idx);
            break;
        }
    }
    if substitutions {
        // A proper variant prefix is shorter than the widest configured
        // value, so only the final window can still grow into a variant.
        // Complete variants are resolved from one value-length before that
        // window because a hold inside one would split a match the restore
        // pass resolves as a unit.
        let variant_start = len.saturating_sub(MAX_SUBSTITUTION_BYTES - 1).max(resolved_end);
        let mut cursor = variant_start.saturating_sub(MAX_SUBSTITUTION_BYTES);
        while cursor < len {
            let complete = map
                .substitutions
                .find(&pending[cursor..])
                .map(|(offset, variant, _)| (cursor + offset, variant.len()));
            let stop = complete.map_or(len - 1, |(start, _)| start);
            // Bytes before the resolved boundary already belong to a complete
            // token, abbreviation or variant; a hold there would split it.
            let check_start = cursor.max(resolved_end);
            // A proper prefix may start before, or exactly at, the next
            // complete variant: a longer variant can absorb that start.
            let mut found = None;
            for check in check_start..=stop {
                if map.substitutions.is_prefix(&pending[check..]) {
                    found = Some(check);
                    break;
                }
            }
            if let Some(check) = found {
                hold = Some(hold.map_or(check, |current| current.min(check)));
                break;
            }
            let Some((start, variant_len)) = complete else {
                break;
            };
            // A token prefix inside a complete variant is never restorable:
            // hold at the variant start, but never before the resolved
            // boundary that already owns those bytes.
            if hold.is_some_and(|current| current > start && current < start + variant_len) {
                hold = Some(start.max(resolved_end));
            }
            cursor = start + variant_len;
        }
    }
    hold.unwrap_or(len)
}

/// Whether `tail` is a non-empty strict prefix of at least one known
/// token. Keys starting with `tail` sort adjacently, so the first
/// `range` entry decides — no full-map scan per holdback check.
pub(super) fn is_proper_token_prefix(tail: &[u8], map: &RehydrationMap) -> bool {
    if tail.is_empty() {
        return false;
    }
    let Ok(tail) = std::str::from_utf8(tail) else {
        return false;
    };
    map.token_to_fragment
        .range::<str, _>((Bound::Included(tail), Bound::Unbounded))
        .next()
        .is_some_and(|(token, _)| token.len() > tail.len() && token.starts_with(tail))
}
