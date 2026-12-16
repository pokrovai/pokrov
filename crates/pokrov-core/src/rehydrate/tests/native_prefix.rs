//! Native per-field safe-prefix restoration matches whole-field restoration.

use std::collections::BTreeMap;

use super::super::{
    rehydrate_text, CompiledSubstitution, RehydrateReport, RehydrationMap, TokenDeriver,
};
use crate::{
    rehydrate::substitution::compile_dictionary_rule,
    types::{DetectionCategory, DictionaryRule},
};

fn token_map() -> (RehydrationMap, String, CompiledSubstitution) {
    let deriver = TokenDeriver::new(b"native-prefix-key");
    let mut map = RehydrationMap::new();
    let token = map.token_for(&deriver, "acme-corp");
    let rule = DictionaryRule {
        rule_id: "custom.words".to_string(),
        category: DetectionCategory::Custom,
        priority: 100,
        enabled: true,
        words: BTreeMap::from([("secret".to_string(), "с3кр3т".to_string())]),
    };
    let compiled = compile_dictionary_rule(&rule, "p", 0).expect("dictionary entry compiles");
    let substitution = compiled.into_iter().next().expect("one entry");
    substitution.substitute("secret", &mut map);
    (map, token, substitution)
}

fn stream_restore(map: &RehydrationMap, chunks: &[&str]) -> (String, RehydrateReport) {
    let mut pending = String::new();
    let mut output = String::new();
    let mut report = RehydrateReport::default();
    for chunk in chunks {
        pending.push_str(chunk);
        let cut = map.safe_prefix_len(&pending);
        assert!(pending.is_char_boundary(cut), "cut {cut} must be UTF-8 boundary");
        let tail = pending.split_off(cut);
        if !pending.is_empty() {
            let (restored, leaf) = rehydrate_text(&pending, map);
            output.push_str(&restored);
            report.restored = report.restored.saturating_add(leaf.restored);
            report.unrestored = report.unrestored.saturating_add(leaf.unrestored);
        }
        pending = tail;
    }
    let (restored, leaf) = rehydrate_text(&pending, map);
    output.push_str(&restored);
    report.restored = report.restored.saturating_add(leaf.restored);
    report.unrestored = report.unrestored.saturating_add(leaf.unrestored);
    (output, report)
}

#[test]
fn native_prefix_matches_existing_token_and_dictionary_holdback() {
    let (map, token, substitution) = token_map();
    let body = &token["__PKV_".len()..token.len() - 2];
    let abbreviation = format!("__PKV_{}...__", &body[..6]);
    let variant = substitution.value().to_uppercase();
    let text = format!("前缀 café {token} {abbreviation} {variant} 🙂 secret");
    let (whole, whole_report) = rehydrate_text(&text, &map);

    for cut in (0..=text.len()).filter(|cut| text.is_char_boundary(*cut)) {
        let (first, second) = text.split_at(cut);
        let (streamed, report) = stream_restore(&map, &[first, second]);
        assert_eq!(streamed, whole, "split at byte {cut}");
        assert_eq!(report.restored, whole_report.restored, "restored at {cut}");
        assert_eq!(report.unrestored, whole_report.unrestored, "unrestored at {cut}");
    }

    let chunks: Vec<&str> = text
        .char_indices()
        .map(|(start, ch)| &text[start..start + ch.len_utf8()])
        .collect();
    let (streamed, report) = stream_restore(&map, &chunks);
    assert_eq!(streamed, whole);
    assert_eq!(report.restored, whole_report.restored);

    let empty = RehydrationMap::new();
    for cut in (0..=text.len()).filter(|cut| text.is_char_boundary(*cut)) {
        assert_eq!(empty.safe_prefix_len(&text[..cut]), cut);
    }
    assert_eq!(empty.safe_prefix_len(&text), text.len());
    let (plain, report) = stream_restore(&empty, &chunks);
    assert_eq!(plain, text);
    assert_eq!(report.restored, 0);
    assert_eq!(report.unrestored, 0);
}
