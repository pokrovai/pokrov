//! Reversible tokenization: deterministic keyed pseudonyms with per-request
//! restore maps. Fragments marked by the `[PKV_TOKEN]` replacement template are
//! substituted with identifier-safe tokens before upstream forwarding and
//! restored verbatim on the response path back to the client. Configured
//! dictionary rules render case-matched stand-in values and are restored from
//! the same request-scoped map.

use std::{collections::BTreeMap, fmt, ops::Bound};

use serde_json::Value;
use sha2::{Digest, Sha256};

use holdback::{holdback_index, is_proper_token_prefix};
use substitution::SubstitutionTable;

use crate::{traversal::map_string_leaves, types::EvaluateResult};

/// Replacement template sentinel marking a `replace` rule as reversible.
/// Hits on such rules emit deterministic tokens and record the original
/// fragment in the request-scoped `RehydrationMap`.
pub const REVERSIBLE_TEMPLATE: &str = "[PKV_TOKEN]";

/// Constant shown by evaluation/dry-run paths when no request-scoped map can
/// own a minted token. It marks the reversible rule without emitting a token
/// that could not be restored.
pub const REVERSIBLE_PLACEHOLDER: &str = REVERSIBLE_TEMPLATE;

const TOKEN_PREFIX: &str = "__PKV_";
const TOKEN_SUFFIX: &str = "__";

/// Default lowercase-hex body length: a 24-byte `__PKV_<16 hex>__` token.
pub(crate) const DEFAULT_TOKEN_HEX_LEN: usize = 16;

/// Narrowest configurable hex body. Shorter bodies would raise the (already
/// negligible) chance of an accidental token match and weaken the mapping.
pub(crate) const MIN_TOKEN_HEX_LEN: usize = 8;

/// Widest configurable hex body; bounds every streaming tail buffer.
pub(crate) const MAX_TOKEN_HEX_LEN: usize = 64;

/// Maximum bytes a collision-disambiguated token can occupy: the base token
/// without its suffix, `_c`, eight hex digits, and the closing `__`. Sized for
/// the widest configurable body (64 hex) so every buffer bound stays static.
pub(crate) const MAX_TOKEN_BYTES: usize =
    TOKEN_PREFIX.len() + MAX_TOKEN_HEX_LEN + "_c".len() + 8 + TOKEN_SUFFIX.len();

mod abbreviation;
mod bounded;
mod holdback;
mod sse;
mod substitution;

pub use bounded::{rehydrate_text_bounded, RestoreLimitExceeded};
use bounded::{restore_text, RestoreBuffer};

pub use sse::{
    event_boundary_end, has_ambiguous_chat_tool_members, EventRehydrator, SseStreamRehydrator,
    MAX_EVENT_BUFFER_BYTES,
};

pub use substitution::{
    compile_substitutions, CompiledSubstitution, MAX_SUBSTITUTION_BYTES, SUBSTITUTION_PLACEHOLDER,
};

/// Derives deterministic pseudonym tokens from secret key material.
/// Keyed HMAC-SHA256 keeps tokens stable across requests and proxy paths
/// (LLM and MCP) without any persistent vault; dictionary recovery of a
/// fragment from its token requires the key.
#[derive(Clone)]
pub struct TokenDeriver {
    key: Vec<u8>,
}

impl TokenDeriver {
    pub fn new(key: &[u8]) -> Self {
        Self { key: key.to_vec() }
    }

    /// HMAC-SHA256 digest of the fragment under the derivation key — the
    /// single source of every token byte, base and collision suffix alike.
    fn digest_for(&self, fragment: &str) -> [u8; 32] {
        hmac_sha256(&self.key, fragment.as_bytes())
    }
}

/// Best-effort scrub of derivation key material on teardown.
impl Drop for TokenDeriver {
    fn drop(&mut self) {
        self.key.fill(0);
    }
}

impl fmt::Debug for TokenDeriver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TokenDeriver(***)")
    }
}

/// Per-request token and substitution-variant map. Deliberately not
/// serializable: original fragments must never reach audit, logs, or API
/// responses.
#[derive(Clone)]
pub struct RehydrationMap {
    token_to_fragment: BTreeMap<String, String>,
    fragment_to_token: BTreeMap<String, String>,
    substitutions: SubstitutionTable,
    spans_total: u32,
    token_hex_len: usize,
}

impl Default for RehydrationMap {
    fn default() -> Self {
        Self {
            token_to_fragment: BTreeMap::new(),
            fragment_to_token: BTreeMap::new(),
            substitutions: SubstitutionTable::default(),
            spans_total: 0,
            token_hex_len: DEFAULT_TOKEN_HEX_LEN,
        }
    }
}

impl RehydrationMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds an empty map whose minted tokens use a `len`-character
    /// lowercase-hex body. Asserted rather than fallible: callers reach this
    /// through the validated engine builder.
    pub(crate) fn with_token_hex_len(len: usize) -> Self {
        assert!(
            (MIN_TOKEN_HEX_LEN..=MAX_TOKEN_HEX_LEN).contains(&len),
            "rehydration token hex length must be within 8..=64"
        );
        Self { token_hex_len: len, ..Self::default() }
    }

    /// Whether no token or substitution variant was recorded for this request.
    pub fn is_empty(&self) -> bool {
        self.token_to_fragment.is_empty() && !self.substitutions.is_active()
    }

    /// Whether any substitution variant was registered for this request.
    pub(crate) fn has_substitutions(&self) -> bool {
        self.substitutions.is_active()
    }

    /// Total resolved spans that were tokenized or substituted (same fragment
    /// may repeat).
    pub fn spans_total(&self) -> u32 {
        self.spans_total
    }

    /// Configured lowercase-hex characters in a token body.
    pub(crate) fn token_hex_len(&self) -> usize {
        self.token_hex_len
    }

    /// `__PKV_` plus the configured hex body — the fixed prefix every token
    /// shares, which narrows `BTreeMap` lookups to one collision domain.
    pub(crate) fn token_base_len(&self) -> usize {
        TOKEN_PREFIX.len() + self.token_hex_len
    }

    /// Returns the deterministic token for a fragment:
    /// `__PKV_<hex body>__`, where the body is the first `token_hex_len`
    /// characters (default 16) of the fragment's lowercase keyed HMAC-SHA256.
    /// The mapping is a pure function of (key, fragment, length): identical
    /// fragments yield identical tokens across requests and insertion order
    /// can never affect the result, as FR-002 requires.
    ///
    /// For completeness the map still disambiguates a collision with a
    /// `_c<8hex>` suffix drawn from chained HMAC material
    /// (`fragment#pkv-collision-<level>`); the suffix sequence is
    /// deterministic per fragment.
    pub fn token_for(&mut self, deriver: &TokenDeriver, fragment: &str) -> String {
        self.spans_total += 1;
        if let Some(token) = self.fragment_to_token.get(fragment) {
            return token.clone();
        }

        let digest = hex_encode(&deriver.digest_for(fragment));
        let mut base =
            String::with_capacity(TOKEN_PREFIX.len() + self.token_hex_len + TOKEN_SUFFIX.len());
        base.push_str(TOKEN_PREFIX);
        base.push_str(&digest[..self.token_hex_len]);
        base.push_str(TOKEN_SUFFIX);

        let mut token = base.clone();
        let mut level = 0u32;
        while self.token_to_fragment.contains_key(&token) {
            level += 1;
            let suffix = collision_suffix(deriver, fragment, level);
            token =
                format!("{}_c{}{}", &base[..base.len() - TOKEN_SUFFIX.len()], suffix, TOKEN_SUFFIX);
        }

        self.token_to_fragment.insert(token.clone(), fragment.to_string());
        self.fragment_to_token.insert(fragment.to_string(), token.clone());
        token
    }

    /// Longest prefix of `pending` that can be restored and emitted without
    /// splitting a known token, abbreviation or substitution variant.
    ///
    /// The returned length is always a valid UTF-8 boundary and leaves any
    /// unresolved suffix for the next call. The map is never modified.
    pub fn safe_prefix_len(&self, pending: &str) -> usize {
        if self.is_empty() {
            return pending.len();
        }
        let boundary = holdback::holdback_index(pending.as_bytes(), self).min(pending.len());
        floor_char_boundary(pending, boundary)
    }

    /// Longest known token matching the head of `text`, or `None`.
    /// Collision-suffixed tokens share the base prefix, so longest wins.
    /// The `__PKV_<hex body>` base narrows the BTreeMap range scan to the
    /// collision domain, keeping lookups O(log n + collisions).
    fn longest_match_at(&self, text: &[u8]) -> Option<(&str, &str)> {
        let base_len = self.token_base_len();
        if text.len() < base_len {
            return None;
        }
        // Tokens are pure ASCII; non-UTF-8 here cannot match any key prefix.
        let base_prefix = std::str::from_utf8(&text[..base_len]).ok()?;
        self.token_to_fragment
            .range::<str, _>((Bound::Included(base_prefix), Bound::Unbounded))
            .take_while(|(token, _)| token.starts_with(base_prefix))
            .filter(|(token, _)| text.starts_with(token.as_bytes()))
            .max_by_key(|(token, _)| token.len())
            .map(|(token, original)| (token.as_str(), original.as_str()))
    }

    /// Known tokens at or after `prefix` in key order. The caller stops once
    /// keys no longer start with `prefix`; the returned entries borrow only
    /// the map, so a stack-built prefix may be used for the lookup.
    pub(crate) fn tokens_from(
        &self,
        prefix: &str,
    ) -> std::collections::btree_map::Range<'_, String, String> {
        self.token_to_fragment.range::<str, _>((Bound::Included(prefix), Bound::Unbounded))
    }
}

impl fmt::Debug for RehydrationMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RehydrationMap")
            .field("tokens", &self.token_to_fragment.len())
            .field("substitutions", &self.substitutions.len())
            .field("spans_total", &self.spans_total)
            .finish()
    }
}

/// Evaluation result paired with the request-scoped rehydration map.
/// Returned by `SanitizationEngine::evaluate_with_rehydration`.
pub struct EvaluateOutcome {
    pub result: EvaluateResult,
    pub rehydration: RehydrationMap,
    /// True when the deterministic/custom detection pass exhausted the
    /// shared profile's fine-grained hit cap and coalesced remaining
    /// qualifying matches into tail hits.
    pub hit_limit_reached: bool,
}

/// Borrowed context threaded through the transform stage so `replace` rules
/// carrying the reversible sentinel or an index-only substitution template can
/// allocate tokens or variants and record originals.
pub struct RehydrationContext<'a> {
    pub deriver: &'a TokenDeriver,
    pub map: &'a mut RehydrationMap,
    /// Compiled substitutions of the evaluated profile, indexed by the
    /// `[PKV_SUBST:<index>]` template position.
    pub substitutions: &'a [CompiledSubstitution],
}

/// Restore-pass counters. `restored` counts map hits — tokens and substitution
/// variants — substituted back; `unrestored` counts `__PKV_` marker
/// occurrences that matched no known token — model-mutated or foreign tokens
/// left visible by design.
#[derive(Clone, Copy, Debug, Default)]
pub struct RehydrateReport {
    pub restored: u32,
    pub unrestored: u32,
}

/// Restores every exact token or substitution variant occurrence in `text`.
/// The input is scanned in a single pass and restored fragments are never
/// re-scanned, so originals that themselves contain token-looking text cannot
/// corrupt the output.
pub fn rehydrate_text(text: &str, map: &RehydrationMap) -> (String, RehydrateReport) {
    restore_text(text, map, None).expect("unbounded restoration cannot exceed a budget")
}

/// Restores token and substitution variant occurrences across all JSON string
/// leaves, preserving structure. Takes the value by ownership so empty maps
/// cost no clone on the hot response path.
pub fn rehydrate_value(value: Value, map: &RehydrationMap) -> (Value, RehydrateReport) {
    if map.is_empty() {
        return (value, RehydrateReport::default());
    }
    let mut report = RehydrateReport::default();
    let (mapped, _) = map_string_leaves(&value, &mut |_pointer, text| {
        let (out, leaf) = rehydrate_text(text, map);
        report.restored = report.restored.saturating_add(leaf.restored);
        report.unrestored = report.unrestored.saturating_add(leaf.unrestored);
        out
    });
    (mapped, report)
}


/// Restores `__PKV_` tokens only. This is the original single-pass loop used
/// for profiles without dictionary rules.
fn rehydrate_tokens_only(
    data: &[u8],
    map: &RehydrationMap,
    out: &mut RestoreBuffer,
) -> Result<RehydrateReport, RestoreLimitExceeded> {
    let mut report = RehydrateReport::default();
    let mut rest = data;

    while let Some(pos) = find_subslice(rest, TOKEN_PREFIX.as_bytes()) {
        out.append(&rest[..pos])?;
        let candidate = &rest[pos..];
        if let Some((token, original)) = map.longest_match_at(candidate) {
            out.append(original.as_bytes())?;
            report.restored += 1;
            rest = &candidate[token.len()..];
            continue;
        }
        if let Some(restored) = abbreviation::restore_at(candidate, map) {
            out.append(restored.original.as_bytes())?;
            report.restored += 1;
            rest = &candidate[restored.consumed..];
            continue;
        }
        // Any `__PKV_` marker surviving restoration is an anomaly worth
        // counting: mutated tokens stay visible to the client.
        report.unrestored += 1;
        out.append(TOKEN_PREFIX.as_bytes())?;
        rest = &candidate[TOKEN_PREFIX.len()..];
    }

    out.append(rest)?;
    Ok(report)
}

/// Restores tokens and substitution variants. The next variant match is
/// cached so token-heavy leaves do not rescan the remaining bytes per token.
fn rehydrate_tokens_and_variants(
    data: &[u8],
    map: &RehydrationMap,
    out: &mut RestoreBuffer,
) -> Result<RehydrateReport, RestoreLimitExceeded> {
    let mut report = RehydrateReport::default();
    let mut rest = data;
    let mut variant_match = map.substitutions.find(rest);
    let mut token_match = find_subslice(rest, TOKEN_PREFIX.as_bytes());

    loop {
        // A complete variant before the next marker restores here. An exact
        // tie stays with the token branch, matching the token-only path.
        if let Some((offset, variant, original)) = variant_match {
            if token_match.is_none_or(|pos| offset < pos) {
                out.append(&rest[..offset])?;
                out.append(original.as_bytes())?;
                report.restored += 1;
                let skipped = offset + variant.len();
                rest = &rest[skipped..];
                variant_match = map.substitutions.find(rest);
                // A marker search only shortens with the suffix, so a marker
                // no longer present stays absent; one swallowed by this
                // variant match is searched again.
                token_match = match token_match {
                    Some(pos) if pos >= skipped => Some(pos - skipped),
                    Some(_) => find_subslice(rest, TOKEN_PREFIX.as_bytes()),
                    None => None,
                };
                continue;
            }
        }
        let Some(pos) = token_match else {
            break;
        };
        out.append(&rest[..pos])?;
        let candidate = &rest[pos..];
        let (restored, consumed) = if let Some((token, original)) = map.longest_match_at(candidate)
        {
            (Some(original), token.len())
        } else if let Some(restored) = abbreviation::restore_at(candidate, map) {
            (Some(restored.original), restored.consumed)
        } else {
            (None, TOKEN_PREFIX.len())
        };
        match restored {
            Some(original) => {
                out.append(original.as_bytes())?;
                report.restored += 1;
            }
            None => {
                // Any `__PKV_` marker surviving restoration is an anomaly
                // worth counting: mutated tokens stay visible to the client.
                report.unrestored += 1;
                out.append(TOKEN_PREFIX.as_bytes())?;
            }
        }
        rest = &candidate[consumed..];
        token_match = find_subslice(rest, TOKEN_PREFIX.as_bytes());
        // Keep the cached match while it stays ahead of the bytes consumed by
        // this step; otherwise the scan resumes in the remaining suffix.
        let skipped = pos + consumed;
        variant_match = match variant_match {
            Some((offset, variant, original)) if offset >= skipped => {
                Some((offset - skipped, variant, original))
            }
            Some(_) => map.substitutions.find(rest),
            None => None,
        };
    }

    out.append(rest)?;
    Ok(report)
}

/// Counts `__PKV_` marker occurrences in bytes that pass through unrestored
/// (verbatim overflow or error-path flushes). Every marker — known token or
/// foreign — stays visible and counts as unrestored.
pub(crate) fn count_unrestored_markers(data: &[u8], map: &RehydrationMap) -> u32 {
    let mut count = 0u32;
    let mut rest = data;
    while let Some(pos) = find_subslice(rest, TOKEN_PREFIX.as_bytes()) {
        count = count.saturating_add(1);
        let candidate = &rest[pos..];
        match map.longest_match_at(candidate) {
            Some((token, _)) => rest = &candidate[token.len()..],
            None => rest = &candidate[TOKEN_PREFIX.len()..],
        }
    }
    count
}

/// Largest UTF-8 character boundary not greater than `index`.
fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

fn hex_encode(bytes: &[u8]) -> String {
    use fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Deterministic `_c<8hex>` suffix material for collision `level` (1-based):
/// chained HMAC over `fragment#pkv-collision-<level>` — the base token
/// already consumes the entire fragment digest. Because every suffix derives
/// from the fragment's own keyed hash chain, the escalation sequence never
/// depends on request content or mint ordering.
fn collision_suffix(deriver: &TokenDeriver, fragment: &str, level: u32) -> String {
    let extended =
        hmac_sha256(&deriver.key, format!("{fragment}#pkv-collision-{level}").as_bytes());
    hex_encode(&extended[..4])
}

/// HMAC-SHA256 per RFC 2104 over the workspace `sha2` dependency; kept local
/// to avoid pulling an extra crypto crate for a single construction.
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK_LEN: usize = 64;

    let mut block_key = [0u8; BLOCK_LEN];
    if key.len() > BLOCK_LEN {
        let hashed = Sha256::digest(key);
        block_key[..hashed.len()].copy_from_slice(&hashed);
    } else {
        block_key[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_LEN];
    let mut opad = [0x5cu8; BLOCK_LEN];
    for idx in 0..BLOCK_LEN {
        ipad[idx] ^= block_key[idx];
        opad[idx] ^= block_key[idx];
    }

    let inner = Sha256::new().chain_update(ipad).chain_update(message).finalize();
    Sha256::new().chain_update(opad).chain_update(inner).finalize().into()
}

#[cfg(test)]
mod tests;
