//! Conservative restoration of abbreviated `__PKV_` markers.
//!
//! A model sometimes shortens a token it was told to copy verbatim, for
//! example `__PKV_173d...__` or a full-length body ending in `…`. Exact
//! restoration stays authoritative; this module only accepts an unambiguous
//! hint: at least four lowercase hex characters followed by exactly one
//! abbreviation marker (`...`, `…`, or a truncated `__` body). A hint that
//! matches zero or several known tokens stays literal and is counted as
//! unrestored. There is no fuzzy matching: uppercase or mutated hex never
//! matches, and a complete-shaped body is only restored by the exact path.
//!
//! A complete abbreviated form that ends exactly at a streaming delta
//! boundary is deliberately retained until the next byte or a terminal
//! flush. This keeps restoration boundary-invariant: the same input yields
//! the same output whether it arrives in one delta or is split across
//! several, and a following malformed extension (`...___`, `____`,
//! `....__`, a single `_`) is never half-restored. The current event emits
//! an empty text delta; the next event, the choice `finish_reason`, or the
//! `[DONE]`/clean-EOF carry flush restores the original exactly once. No
//! bytes are lost, and exact full-token matches are never delayed.

use super::{RehydrationMap, MAX_TOKEN_HEX_LEN, TOKEN_PREFIX};

/// Shortest hex hint accepted before an abbreviation marker. Shorter runs
/// name too many tokens to be a useful commitment.
const MIN_HINT_LEN: usize = 4;

const ELLIPSIS: &[u8] = b"...";
const HORIZONTAL_ELLIPSIS: &[u8] = "\u{2026}".as_bytes();
const SUFFIX: &[u8] = b"__";

/// Stack buffer sized for `__PKV_` plus the widest configured hex body.
const MAX_PREFIX_BYTES: usize = TOKEN_PREFIX.len() + MAX_TOKEN_HEX_LEN;

/// One accepted abbreviation. `consumed` covers the marker syntax, not the
/// token it stands for.
pub(crate) struct Restore<'m> {
    pub(crate) original: &'m str,
    pub(crate) consumed: usize,
    /// The marker was accepted without its optional trailing `__` and the
    /// tail ends there; a streaming caller waits one byte to absorb the
    /// suffix or disprove the form instead of emitting a stray underscore.
    open_suffix: bool,
    /// The suffix was consumed and the tail ends there. The form is retained
    /// for one delta: one more `_` in the next chunk would make the
    /// underscore run malformed (`...___`, `____`), and restoring now would
    /// leak a stray `_` only when the input happens to be split. Waiting
    /// keeps split and unsplit delivery identical; the next byte, choice
    /// finish, or EOF flush finalizes the form. At most one event of delay,
    /// no lost bytes.
    closed_extension: bool,
}

/// Result of parsing one `__PKV_` position.
pub(crate) enum State<'m> {
    Restore(Restore<'m>),
    /// The tail may still grow into an accepted abbreviation.
    Pending,
    /// No accepted abbreviation can start here.
    Invalid,
}

/// Parses an abbreviation beginning at `tail`, which must start with
/// `__PKV_`. Only a hint naming exactly one known token is restored.
pub(crate) fn parse<'m>(tail: &[u8], map: &'m RehydrationMap) -> State<'m> {
    debug_assert!(tail.starts_with(TOKEN_PREFIX.as_bytes()), "caller anchors at a marker");
    if map.is_empty() {
        return State::Invalid;
    }
    let body = &tail[TOKEN_PREFIX.len()..];
    let limit = map.token_hex_len();
    let hint_len = body.iter().take_while(|byte| is_lower_hex(**byte)).take(limit).count();
    if hint_len < MIN_HINT_LEN {
        return if body.len() == hint_len { State::Pending } else { State::Invalid };
    }
    let hint = &body[..hint_len];
    let rest = &body[hint_len..];
    if rest.is_empty() {
        return pending_if_candidate(map, hint);
    }

    match rest[0] {
        b'.' => ellipsis_marker(map, hint, rest, ELLIPSIS),
        0xe2 => ellipsis_marker(map, hint, rest, HORIZONTAL_ELLIPSIS),
        b'_' => {
            if hint_len == limit {
                // A full-length body followed by `_` can only start a
                // collision suffix, which exact and prefix matching own.
                return State::Invalid;
            }
            match rest.get(1) {
                // A single `_` is an incomplete suffix; a streaming caller
                // waits, a final input rejects it as literal.
                None => pending_if_candidate(map, hint),
                Some(b'_') => {
                    if rest.get(2) == Some(&b'_') {
                        State::Invalid
                    } else {
                        let closed = rest.len() == SUFFIX.len();
                        complete(
                            map,
                            hint,
                            TOKEN_PREFIX.len() + hint_len + SUFFIX.len(),
                            false,
                            closed,
                        )
                    }
                }
                Some(_) => State::Invalid,
            }
        }
        _ => State::Invalid,
    }
}

/// Streaming hold decision for a tail anchored at `__PKV_`: true when the
/// tail is undecided, may still absorb its optional `__` suffix, or is a
/// complete form ending exactly at the chunk boundary. A complete form is
/// held one delta so a malformed extension (`...___`, `____`, `....__`, a
/// single `_`) is not half-restored; the next delta, choice finish, or EOF
/// flush finalizes it. This is the deterministic, transport-partition
/// independent behavior: at most one event of delay, no lost bytes.
pub(crate) fn hold_at(tail: &[u8], map: &RehydrationMap) -> bool {
    if !tail.starts_with(TOKEN_PREFIX.as_bytes()) {
        return false;
    }
    match parse(tail, map) {
        State::Pending => true,
        State::Restore(restore) => restore.open_suffix || restore.closed_extension,
        State::Invalid => false,
    }
}

/// End of the marker-shaped run beginning at `tail`, including adjacent dot
/// or underscore bytes that make the form malformed. Holdback uses it so a
/// trailing-underscore prefix of a rejected form cannot be mistaken for the
/// start of another token.
pub(crate) fn run_end(tail: &[u8], map: &RehydrationMap) -> usize {
    debug_assert!(tail.starts_with(TOKEN_PREFIX.as_bytes()), "caller anchors at a marker");
    let body = &tail[TOKEN_PREFIX.len()..];
    let limit = map.token_hex_len();
    let hint_len = body.iter().take_while(|byte| is_lower_hex(**byte)).take(limit).count();
    let mut end = TOKEN_PREFIX.len() + hint_len;
    let rest = &tail[end..];
    if rest.starts_with(ELLIPSIS) {
        end += rest.iter().take_while(|byte| **byte == b'.').count();
    } else if rest.starts_with(HORIZONTAL_ELLIPSIS) {
        end += HORIZONTAL_ELLIPSIS.len();
    }
    let rest = &tail[end..];
    end += rest.iter().take_while(|byte| **byte == b'_').count();
    end
}

/// Accepted abbreviation at the head of `tail`, if any.
pub(crate) fn restore_at<'m>(tail: &[u8], map: &'m RehydrationMap) -> Option<Restore<'m>> {
    match parse(tail, map) {
        State::Restore(restore) => Some(restore),
        State::Pending | State::Invalid => None,
    }
}

fn is_lower_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

/// Accepts a `...` or `…` marker plus its optional `__` suffix. A form that
/// starts with the marker but not with `__` keeps `open_suffix` when the
/// tail ends there, so a streaming caller can absorb a following `__`
/// instead of emitting it literally.
fn ellipsis_marker<'m>(
    map: &'m RehydrationMap,
    hint: &[u8],
    rest: &[u8],
    marker: &[u8],
) -> State<'m> {
    if rest.len() < marker.len() {
        return if marker.starts_with(rest) {
            pending_if_candidate(map, hint)
        } else {
            State::Invalid
        };
    }
    if !rest.starts_with(marker) {
        return State::Invalid;
    }
    let after = &rest[marker.len()..];
    let consumed = TOKEN_PREFIX.len() + hint.len() + marker.len();
    match after.first() {
        None => complete(map, hint, consumed, true, false),
        Some(b'_') => match after.get(1) {
            // A single `_` is an incomplete suffix; a streaming caller
            // waits, a final input rejects it as literal.
            None => pending_if_candidate(map, hint),
            Some(b'_') => {
                if after.get(2) == Some(&b'_') {
                    State::Invalid
                } else {
                    let closed = after.len() == SUFFIX.len();
                    complete(map, hint, consumed + SUFFIX.len(), false, closed)
                }
            }
            Some(_) => State::Invalid,
        },
        // Another dot would extend a `...` marker. `…` is a distinct
        // character, so a following dot is ordinary text there.
        Some(b'.') if marker == ELLIPSIS => State::Invalid,
        Some(_) => complete(map, hint, consumed, false, false),
    }
}

fn pending_if_candidate(map: &RehydrationMap, hint: &[u8]) -> State<'static> {
    if has_candidate(map, hint) {
        State::Pending
    } else {
        State::Invalid
    }
}

fn complete<'m>(
    map: &'m RehydrationMap,
    hint: &[u8],
    consumed: usize,
    open_suffix: bool,
    closed_extension: bool,
) -> State<'m> {
    match unique_candidate(map, hint) {
        Some((_, original)) => {
            State::Restore(Restore { original, consumed, open_suffix, closed_extension })
        }
        None => State::Invalid,
    }
}

fn has_candidate(map: &RehydrationMap, hint: &[u8]) -> bool {
    let mut buffer = [0u8; MAX_PREFIX_BYTES];
    let Some(prefix) = build_prefix(&mut buffer, hint) else {
        return false;
    };
    map.tokens_from(prefix)
        .next()
        .is_some_and(|(token, _)| token.starts_with(prefix))
}

/// The only known token whose key starts with `__PKV_<hint>`. Returns `None`
/// for zero and for two or more candidates, so an ambiguous hint never
/// restores.
fn unique_candidate<'m>(map: &'m RehydrationMap, hint: &[u8]) -> Option<(&'m str, &'m str)> {
    let mut buffer = [0u8; MAX_PREFIX_BYTES];
    let prefix = build_prefix(&mut buffer, hint)?;
    let mut tokens = map.tokens_from(prefix).take_while(|(token, _)| token.starts_with(prefix));
    let first = tokens.next()?;
    if tokens.next().is_some() {
        return None;
    }
    Some((first.0.as_str(), first.1.as_str()))
}

fn build_prefix<'b>(buffer: &'b mut [u8; MAX_PREFIX_BYTES], hint: &[u8]) -> Option<&'b str> {
    let end = TOKEN_PREFIX.len() + hint.len();
    buffer[..TOKEN_PREFIX.len()].copy_from_slice(TOKEN_PREFIX.as_bytes());
    buffer[TOKEN_PREFIX.len()..end].copy_from_slice(hint);
    std::str::from_utf8(&buffer[..end]).ok()
}

#[cfg(test)]
mod tests {
    use super::super::{rehydrate_text, TokenDeriver};
    use super::*;

    fn map_with_token(fragment: &str) -> (RehydrationMap, String) {
        let deriver = TokenDeriver::new(b"abbreviation-test-key");
        let mut map = RehydrationMap::new();
        let token = map.token_for(&deriver, fragment);
        (map, token)
    }

    fn body(token: &str) -> &str {
        &token[TOKEN_PREFIX.len()..token.len() - SUFFIX.len()]
    }

    #[test]
    fn unique_ellipsis_forms_restore() {
        let (map, token) = map_with_token("acme-corp");
        let hint = &body(&token)[..6];
        for suffix in ["...", "...__", "…", "…__"] {
            let text = format!("use __PKV_{hint}{suffix} now");
            let (restored, report) = rehydrate_text(&text, &map);
            assert_eq!(restored, "use acme-corp now", "{suffix}");
            assert_eq!(report.restored, 1, "{suffix}");
            assert_eq!(report.unrestored, 0, "{suffix}");
        }
    }

    #[test]
    fn truncated_body_marker_restores() {
        let (map, token) = map_with_token("acme-corp");
        let hint = &body(&token)[..8];
        let text = format!("__PKV_{hint}__");
        let (restored, report) = rehydrate_text(&text, &map);
        assert_eq!(restored, "acme-corp");
        assert_eq!(report.restored, 1);
    }

    #[test]
    fn exact_match_wins_over_abbreviation() {
        let (map, token) = map_with_token("acme-corp");
        let (restored, report) = rehydrate_text(&token, &map);
        assert_eq!(restored, "acme-corp");
        assert_eq!(report.restored, 1);
        assert_eq!(report.unrestored, 0);
    }

    #[test]
    fn empty_hint_is_not_restored() {
        let (map, _) = map_with_token("acme-corp");
        let text = "__PKV_...__";
        let (restored, report) = rehydrate_text(text, &map);
        assert_eq!(restored, text);
        assert_eq!(report.unrestored, 1);
    }

    #[test]
    fn bare_hint_is_not_restored() {
        let (map, token) = map_with_token("acme-corp");
        let text = format!("__PKV_{}", &body(&token)[..6]);
        let (restored, report) = rehydrate_text(&text, &map);
        assert_eq!(restored, text);
        assert_eq!(report.unrestored, 1);
    }

    #[test]
    fn two_dot_marker_is_not_restored() {
        let (map, token) = map_with_token("acme-corp");
        let text = format!("__PKV_{}..__", &body(&token)[..6]);
        let (restored, report) = rehydrate_text(&text, &map);
        assert_eq!(restored, text);
        assert_eq!(report.unrestored, 1);
    }

    #[test]
    fn three_character_hint_is_not_restored() {
        let (map, token) = map_with_token("acme-corp");
        let text = format!("__PKV_{}...__", &body(&token)[..3]);
        let (restored, report) = rehydrate_text(&text, &map);
        assert_eq!(restored, text);
        assert_eq!(report.unrestored, 1);
    }

    #[test]
    fn uppercase_and_mutated_hex_are_not_restored() {
        let (map, token) = map_with_token("acme-corp");
        let hint = &body(&token)[..6];
        let text = format!("__PKV_{}...__", hint.to_uppercase());
        let (restored, report) = rehydrate_text(&text, &map);
        assert_eq!(restored, text);
        assert_eq!(report.unrestored, 1);
    }

    #[test]
    fn complete_shaped_unknown_body_is_not_restored() {
        let (map, token) = map_with_token("acme-corp");
        let unknown_body = "f".repeat(map.token_hex_len());
        let text = format!("__PKV_{unknown_body}__");
        let (restored, report) = rehydrate_text(&text, &map);
        assert_eq!(restored, text);
        assert_eq!(report.unrestored, 1);
        assert_ne!(unknown_body, body(&token));
    }

    #[test]
    fn ambiguous_hint_is_not_restored() {
        let deriver = TokenDeriver::new(b"abbreviation-test-key");
        let mut map = RehydrationMap::new();
        map.token_for(&deriver, "first");
        let hint = "abcd";
        for (name, body) in [("alpha", "000000000000"), ("beta", "111111111111")] {
            let token = format!("{TOKEN_PREFIX}{hint}{body}__");
            map.token_to_fragment.insert(token, name.to_string());
        }
        let text = format!("__PKV_{hint}...__");
        let (restored, report) = rehydrate_text(&text, &map);
        assert_eq!(restored, text);
        assert_eq!(report.unrestored, 1);
    }

    #[test]
    fn maximum_length_hint_stays_within_streaming_bounds() {
        let deriver = TokenDeriver::new(b"abbreviation-test-key");
        let mut map = RehydrationMap::with_token_hex_len(64);
        let token = map.token_for(&deriver, "acme-corp");
        let hint = body(&token);
        assert_eq!(hint.len(), 64);
        for marker in ["...__", "…__"] {
            let text = format!("__PKV_{hint}{marker}");
            assert!(text.len() <= 75, "the widest abbreviation fits the tail cap");
            let (restored, report) = rehydrate_text(&text, &map);
            assert_eq!(restored, "acme-corp");
            assert_eq!(report.restored, 1);
        }
    }

    #[test]
    fn malformed_marker_runs_stay_literal_and_count_once() {
        let (map, token) = map_with_token("acme-corp");
        let hint = &body(&token)[..6];
        let malformed = [
            format!("__PKV_{hint}....__"),
            format!("__PKV_{hint}...___"),
            format!("__PKV_{hint}..._"),
            format!("__PKV_{hint}___"),
            format!("__PKV_{hint}____"),
            format!("__PKV_{hint}…___"),
            format!("__PKV_{hint}…_"),
        ];
        for form in malformed {
            let (restored, report) = rehydrate_text(&form, &map);
            assert_eq!(restored, form, "{form}");
            assert_eq!(report.restored, 0, "{form}");
            assert_eq!(report.unrestored, 1, "{form}");
        }
    }

    #[test]
    fn well_formed_markers_consume_only_the_marker() {
        let (map, token) = map_with_token("acme-corp");
        let hint = &body(&token)[..6];
        for (form, tail) in [
            (format!("__PKV_{hint}...tail"), "tail"),
            (format!("__PKV_{hint}...__tail"), "tail"),
            (format!("__PKV_{hint}…tail"), "tail"),
            (format!("__PKV_{hint}…__tail"), "tail"),
            (format!("__PKV_{hint}__tail"), "tail"),
            (format!("__PKV_{hint}__."), "."),
            (format!("__PKV_{hint}...__."), "."),
        ] {
            let (restored, report) = rehydrate_text(&form, &map);
            assert_eq!(restored, format!("acme-corp{tail}"), "{form}");
            assert_eq!(report.restored, 1, "{form}");
            assert_eq!(report.unrestored, 0, "{form}");
        }
    }

    #[test]
    fn hold_at_waits_for_optional_suffix_or_marker_bytes() {
        let (map, token) = map_with_token("acme-corp");
        let hint = &body(&token)[..6];
        let held = [
            "__PKV_".to_string(),
            "__PKV_ab".to_string(),
            format!("__PKV_{hint}"),
            format!("__PKV_{hint}."),
            format!("__PKV_{hint}.."),
            format!("__PKV_{hint}..."),
            format!("__PKV_{hint}..._"),
            format!("__PKV_{hint}…"),
            format!("__PKV_{hint}_"),
            format!("__PKV_{hint}...__"),
            format!("__PKV_{hint}…__"),
            format!("__PKV_{hint}__"),
        ];
        for tail in held {
            assert!(hold_at(tail.as_bytes(), &map), "{tail}");
        }
        let decided = [
            format!("__PKV_{hint}...__x"),
            format!("__PKV_{hint}…__x"),
            format!("__PKV_{hint}__x"),
            format!("__PKV_{hint}...x"),
            format!("__PKV_{hint}....__"),
            format!("__PKV_{hint}...___"),
            format!("__PKV_{hint}..._x"),
            "__PKV_ab.x".to_string(),
        ];
        for tail in decided {
            assert!(!hold_at(tail.as_bytes(), &map), "{tail}");
        }
    }
}
