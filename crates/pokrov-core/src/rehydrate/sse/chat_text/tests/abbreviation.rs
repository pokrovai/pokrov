//! Abbreviated-marker restoration across Chat text deltas and carry flushes.

use super::*;

fn forms_for(token: &str) -> [String; 3] {
    let body = &token["__PKV_".len()..token.len() - 2];
    let hint = &body[..6];
    [
        format!("__PKV_{hint}...__"),
        format!("__PKV_{hint}\u{2026}__"),
        format!("__PKV_{hint}__"),
    ]
}

fn collected_text(output: &str, field: &str) -> String {
    payloads(output).iter().flat_map(|event| field_texts(std::slice::from_ref(event), field)).collect()
}

#[test]
fn restores_abbreviated_forms_split_at_every_character_boundary() {
    let (map, tokens) = map_for(&["abbreviated-fragment"]);
    for mode in MODES {
        for field in FIELDS {
            for form in forms_for(&tokens[0]) {
                for cut in (0..=form.len()).filter(|cut| form.is_char_boundary(*cut)) {
                    let (first, second) = form.split_at(cut);
                    let mut rehydrator = mode.rehydrator(map.clone());
                    let first_out = rehydrator.rehydrate_event(&field_event(0, field, first));
                    let second_out = rehydrator.rehydrate_event(&field_event(0, field, second));
                    let flushed = rehydrator.finish().join("\n\n");
                    let text = format!(
                        "{}{}{}",
                        collected_text(&first_out, field),
                        collected_text(&second_out, field),
                        collected_text(&flushed, field)
                    );
                    assert_eq!(
                        text, "abbreviated-fragment",
                        "{mode:?} {field} {form:?} cut {cut}"
                    );
                    assert!(!first_out.contains("__PKV_"), "{mode:?} {field} {form:?} cut {cut}");
                    assert_eq!(rehydrator.report().restored, 1);
                    assert_eq!(rehydrator.report().unrestored, 0);
                }
            }
        }
    }
}

#[test]
fn finish_restores_a_held_abbreviation_awaiting_its_suffix() {
    let (map, tokens) = map_for(&["held-abbreviation"]);
    let body = &tokens[0]["__PKV_".len()..tokens[0].len() - 2];
    let form = format!("__PKV_{}...", &body[..6]);
    for mode in MODES {
        for field in FIELDS {
            let mut rehydrator = mode.rehydrator(map.clone());
            let out = rehydrator.rehydrate_event(&field_event(0, field, &form));
            assert_eq!(collected_text(&out, field), "", "{mode:?} {field}");
            let flushed = rehydrator.finish().join("\n\n");
            assert_eq!(collected_text(&flushed, field), "held-abbreviation");
            assert_eq!(rehydrator.report().restored, 1);
            assert_eq!(rehydrator.report().unrestored, 0);
        }
    }
}

#[test]
fn malformed_abbreviations_stay_literal_across_every_character_boundary() {
    let (map, tokens) = map_for(&["malformed-fragment"]);
    let body = &tokens[0]["__PKV_".len()..tokens[0].len() - 2];
    let hint = &body[..6];
    let malformed = [
        format!("__PKV_{hint}....__"),
        format!("__PKV_{hint}...___"),
        format!("__PKV_{hint}..._"),
        format!("__PKV_{hint}___"),
        format!("__PKV_{hint}____"),
        format!("__PKV_{hint}\u{2026}___"),
        format!("__PKV_{hint}\u{2026}_"),
    ];
    for mode in MODES {
        for field in FIELDS {
            for form in &malformed {
                for cut in (0..=form.len()).filter(|cut| form.is_char_boundary(*cut)) {
                    let (first, second) = form.split_at(cut);
                    let mut rehydrator = mode.rehydrator(map.clone());
                    let first_out = rehydrator.rehydrate_event(&field_event(0, field, first));
                    let second_out = rehydrator.rehydrate_event(&field_event(0, field, second));
                    let flushed = rehydrator.finish().join("\n\n");
                    let text = format!(
                        "{}{}{}",
                        collected_text(&first_out, field),
                        collected_text(&second_out, field),
                        collected_text(&flushed, field)
                    );
                    assert_eq!(
                        text, *form,
                        "{mode:?} {field} {form:?} cut {cut} must stay literal"
                    );
                    assert_eq!(rehydrator.report().restored, 0);
                    assert_eq!(
                        rehydrator.report().unrestored, 1,
                        "{mode:?} {field} {form:?} cut {cut} must count once"
                    );
                    assert!(rehydrator.finish().is_empty());
                    assert_eq!(rehydrator.report().unrestored, 1);
                }
            }
        }
    }
}

#[test]
fn complete_forms_at_delta_boundary_restore_on_next_delta() {
    let (map, tokens) = map_for(&["next-delta-fragment"]);
    for mode in MODES {
        for field in FIELDS {
            for form in forms_for(&tokens[0]) {
                let mut rehydrator = mode.rehydrator(map.clone());
                let first_out = rehydrator.rehydrate_event(&field_event(0, field, &form));
                assert_eq!(
                    field_texts(&payloads(&first_out), field),
                    [""],
                    "{mode:?} {field} {form:?} must write an empty delta"
                );
                assert_eq!(rehydrator.report().restored, 0);

                let second_out =
                    rehydrator.rehydrate_event(&field_event(0, field, " tail"));
                assert_eq!(
                    collected_text(&second_out, field),
                    "next-delta-fragment tail",
                    "{mode:?} {field} {form:?}"
                );
                assert_eq!(rehydrator.report().restored, 1);
                assert_eq!(rehydrator.report().unrestored, 0);
                assert!(rehydrator.finish().is_empty());
            }
        }
    }
}

#[test]
fn choice_finish_and_eof_flush_complete_boundary_abbreviations() {
    let (map, tokens) = map_for(&["finish-boundary-fragment"]);
    for form in forms_for(&tokens[0]) {
        for mode in MODES {
            for field in FIELDS {
                let mut rehydrator = mode.rehydrator(map.clone());
                let first_out = rehydrator.rehydrate_event(&field_event(0, field, &form));
                assert_eq!(field_texts(&payloads(&first_out), field), [""]);
                let finish_out = rehydrator.rehydrate_event(&finish_event(0));
                assert_eq!(collected_text(&finish_out, field), "finish-boundary-fragment");
                assert_eq!(rehydrator.report().restored, 1);
                assert_eq!(rehydrator.report().unrestored, 0);
                assert!(rehydrator.finish().is_empty());

                let mut rehydrator = mode.rehydrator(map.clone());
                rehydrator.rehydrate_event(&field_event(0, field, &form));
                let flushed = rehydrator.finish().join("\n\n");
                assert_eq!(collected_text(&flushed, field), "finish-boundary-fragment");
                assert_eq!(rehydrator.report().restored, 1);
                assert_eq!(rehydrator.report().unrestored, 0);
                assert!(rehydrator.finish().is_empty());
            }
        }
    }
}

#[test]
fn malformed_extension_is_boundary_invariant() {
    let (map, tokens) = map_for(&["boundary-invariant-fragment"]);
    let body = &tokens[0]["__PKV_".len()..tokens[0].len() - 2];
    let hint = &body[..6];
    let cases = [
        (format!("__PKV_{hint}...___"), format!("__PKV_{hint}...__"), "_"),
        (format!("__PKV_{hint}____"), format!("__PKV_{hint}__"), "__"),
        (format!("__PKV_{hint}....__"), format!("__PKV_{hint}..."), ".__"),
    ];
    for (form, head, tail) in cases {
        for mode in MODES {
            for field in FIELDS {
                let mut single = mode.rehydrator(map.clone());
                let single_out = single.rehydrate_event(&field_event(0, field, &form));
                let single_text = collected_text(&single_out, field);
                assert_eq!(single_text, form, "{mode:?} {field} one delta");
                assert_eq!(single.report().restored, 0);
                assert_eq!(single.report().unrestored, 1);

                let mut split = mode.rehydrator(map.clone());
                let head_out = split.rehydrate_event(&field_event(0, field, &head));
                assert_eq!(field_texts(&payloads(&head_out), field), [""]);
                let tail_out = split.rehydrate_event(&field_event(0, field, tail));
                let split_text = format!(
                    "{}{}",
                    collected_text(&head_out, field),
                    collected_text(&tail_out, field)
                );
                assert_eq!(
                    split_text, single_text,
                    "{mode:?} {field} {form:?} split must equal one delta"
                );
                assert_eq!(split_text, form);
                assert_eq!(split.report().restored, 0);
                assert_eq!(split.report().unrestored, 1);
                assert!(single.finish().is_empty());
                assert!(split.finish().is_empty());
            }
        }
    }
}

#[test]
fn exact_full_token_restores_in_the_same_delta() {
    let (map, tokens) = map_for(&["exact-fragment"]);
    for mode in MODES {
        for field in FIELDS {
            let mut rehydrator = mode.rehydrator(map.clone());
            let out = rehydrator.rehydrate_event(&field_event(0, field, &tokens[0]));
            assert_eq!(collected_text(&out, field), "exact-fragment");
            assert_eq!(rehydrator.report().restored, 1);
            assert_eq!(rehydrator.report().unrestored, 0);
            assert!(rehydrator.finish().is_empty());
        }
    }
}
