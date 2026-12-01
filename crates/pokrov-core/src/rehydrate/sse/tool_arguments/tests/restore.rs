//! Token restoration across whole, split, byte-wise, and nested arguments,
//! including final-delta ordering before choice finish.

use super::*;

#[test]
fn restores_whole_and_every_argument_split() {
    let (map, tokens) = map_for(&["acme-corp"]);
    let token = &tokens[0];
    assert_eq!(token.len(), 24);
    assert!(token.len() <= MAX_TOKEN_BYTES);
    let whole = format!("{{\"name\":\"{token}-utils\",\"count\":3}}");
    let (text, report) = feed_all(&map, &[event(0, &[(0, &whole)], false)], 0, 0);
    assert_eq!(text, "{\"name\":\"acme-corp-utils\",\"count\":3}");
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["name"], "acme-corp-utils");
    assert_eq!(report.restored, 1);
    for split in 1..token.len() {
        let left = format!("{{\"name\":\"{}", &token[..split]);
        let right = format!("{}-utils\",\"count\":3}}", &token[split..]);
        let (text, report) = feed_all(
            &map,
            &[event(0, &[(0, &left)], false), event(0, &[(0, &right)], false)],
            0,
            0,
        );
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap()["name"],
            "acme-corp-utils",
            "split {split}"
        );
        assert_eq!(report.restored, 1);
    }
    let mut byte_events = vec![event(0, &[(0, "{\"v\":\"")], false)];
    byte_events
        .extend(token.bytes().map(|b| event(0, &[(0, std::str::from_utf8(&[b]).unwrap())], false)));
    byte_events.push(event(0, &[(0, "\"}")], false));
    let (text, report) = feed_all(&map, &byte_events, 0, 0);
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["v"], "acme-corp");
    assert_eq!(report.restored, 1);
    let adjacent = format!("{{\"v\":\"{token}{token}\"}}");
    let (text, report) = feed_all(&map, &[event(0, &[(0, &adjacent)], false)], 0, 0);
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["v"], "acme-corpacme-corp");
    assert_eq!(report.restored, 2);
    let (text, _) =
        feed_all(&map, &[event(0, &[(0, &format!("{{\"v\":\"{token}\"}}"))], false)], 0, 0);
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["v"], "acme-corp");
    let stray = format!("{{\"v\":\"__PKV_zz_{token}\"}}");
    let (text, report) = feed_all(&map, &[event(0, &[(0, &stray)], false)], 0, 0);
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["v"], "__PKV_zz_acme-corp");
    assert_eq!(report.restored, 1);
    assert_eq!(report.unrestored, 1);
    let (deriver, mut nested) = (deriver(), RehydrationMap::new());
    let inner = nested.token_for(&deriver, "innocent");
    let outer = nested.token_for(&deriver, &format!("pre{inner}post"));
    let (text, report) =
        feed_all(&nested, &[event(0, &[(0, &format!("{{\"v\":\"{outer}\"}}"))], false)], 0, 0);
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["v"], format!("pre{inner}post"));
    assert_eq!(report.restored, 1);
    let (collision, token) = collision_map("collision-victim");
    for split in 1..token.len() {
        let first = event(0, &[(0, &format!("{{\"v\":\"{}", &token[..split]))], false);
        let second = event(0, &[(0, &format!("{}\"}}", &token[split..]))], false);
        let (text, report) = feed_all(&collision, &[first, second], 0, 0);
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["v"], "collision-victim");
        assert_eq!(report.restored, 1);
    }
}

#[test]
fn processes_final_delta_before_choice_finish() {
    let (map, tokens) = map_for(&["final-token"]);
    let token = &tokens[0];
    let first = event(0, &[(0, &format!("{{\"v\":\"{}", &token[..12]))], false);
    let last = event(0, &[(0, &format!("{}\"}}", &token[12..]))], true);
    let (text, report) = feed_all(&map, &[first, last], 0, 0);
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["v"], "final-token");
    assert_eq!(report.restored, 1);
    let mut harness = Harness::new(map.clone());
    harness.rehydrator.rehydrate_event(&event(
        0,
        &[(0, &format!("{{\"v\":\"{}", &token[..12]))],
        false,
    ));
    let out = harness.rehydrator.rehydrate_event(&finish_event(0));
    let (prelude, body) = out.split_once("\n\n").expect("suffix flushes first");
    let parsed: Value = serde_json::from_str(prelude.strip_prefix("data: ").unwrap()).unwrap();
    assert_eq!(parsed["object"], "chat.completion.chunk");
    assert_eq!(parsed["id"], "chatcmpl-test");
    assert_eq!(parsed["model"], "test-model");
    assert_eq!(parsed["created"], 1);
    assert!(parsed["choices"][0]["finish_reason"].is_null());
    assert!(parsed["choices"][0]["delta"]["tool_calls"][0].get("id").is_none());
    assert_eq!(body, finish_event(0));
    assert_eq!(harness.report().restored, 0);
    let mut harness = Harness::new(map.clone());
    for (choice, tool) in [(0, 0), (0, 1), (1, 0)] {
        harness.rehydrator.rehydrate_event(&event(
            choice,
            &[(tool, &format!("{{\"v\":\"{}", &token[..12]))],
            false,
        ));
    }
    let out = harness.rehydrator.rehydrate_event(&event(
        0,
        &[(0, &format!("{}\"}}", &token[12..]))],
        true,
    ));
    let blocks: Vec<&str> = out.split("\n\n").collect();
    assert_eq!(blocks.len(), 2);
    assert!(blocks[0].contains(&token[..12]));
    assert!(!blocks[0].contains("\"stop\""));
    assert!(blocks[1].contains("final-token"));
    assert!(blocks[1].contains("finish_reason"));
    assert_eq!(harness.rehydrator.chat_arguments.as_ref().unwrap().streams.len(), 1);
    assert!(harness.rehydrator.rehydrate_event("data: [DONE]").contains(&token[..12]));
    assert!(harness.rehydrator.finish().is_empty());
    let (map, tokens) = map_for(&["done-token"]);
    let token = &tokens[0];
    let mut harness = Harness::new(map.clone());
    harness.rehydrator.rehydrate_event(&event(
        0,
        &[(0, &format!("{{\"v\":\"{}", &token[..12]))],
        false,
    ));
    let out = harness.rehydrator.rehydrate_event("data: [DONE]");
    let (prelude, done) = out.split_once("\n\n").expect("suffix flushes before DONE");
    assert!(prelude.contains(&token[..12]));
    assert_eq!(done, "data: [DONE]");
    assert!(harness.rehydrator.finish().is_empty());
    let after = event(1, &[(0, &format!("{{\"v\":\"{token}\"}}"))], false);
    assert_eq!(harness.rehydrator.rehydrate_event(&after), after);
    let (map, tokens) = map_for(&["late-token"]);
    let token = &tokens[0];
    let mut harness = Harness::new(map);
    harness.rehydrator.rehydrate_event(&event(0, &[(0, &format!("{{\"v\":\"{token}\"}}"))], true));
    assert_eq!(harness.report().restored, 1);
    let late = event(0, &[(0, &format!("{{\"v\":\"{token}\"}}"))], false);
    assert_eq!(harness.rehydrator.rehydrate_event(&late), late);
    assert_eq!(harness.report().restored, 1);
    let (map, tokens) = map_for(&["env-token"]);
    let token = &tokens[0];
    let args = serde_json::to_string(&format!("{{\"v\":\"{}", &token[..12])).unwrap();
    let oversized = format!("data: {{\"id\":\"{}\",\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"function\":{{\"arguments\":{args}}}}}]}}}}]}}", "x".repeat(257));
    let mut harness = Harness::new(map.clone());
    assert_eq!(harness.rehydrator.rehydrate_event(&oversized), oversized);
    assert_eq!(harness.report().unrestored, 1);
    assert!(harness.rehydrator.finish().is_empty());
    let bare = format!("data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"function\":{{\"arguments\":{args}}}}}]}}}}]}}");
    let mut harness = Harness::new(map);
    harness.rehydrator.rehydrate_event(&bare);
    let events = parse_events(&harness.rehydrator.finish().join("\n\n"));
    assert_eq!(events[0]["object"], "chat.completion.chunk");
    assert!(
        events[0].get("id").is_none()
            && events[0].get("model").is_none()
            && events[0].get("created").is_none()
    );
    let fractional = format!("data: {{\"created\":1.5,\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"function\":{{\"arguments\":{args}}}}}]}}}}]}}");
    let mut harness = Harness::new(map_for(&["env-token"]).0);
    harness.rehydrator.rehydrate_event(&fractional);
    assert_eq!(parse_events(&harness.rehydrator.finish().join("\n\n"))[0]["created"], 1.5);
}

#[test]
fn restores_abbreviated_markers_split_across_argument_deltas() {
    let (map, tokens) = map_for(&["abbreviated-argument"]);
    let token = &tokens[0];
    let body = &token["__PKV_".len()..token.len() - 2];
    let hint = &body[..6];
    let forms = [
        format!("__PKV_{hint}...__"),
        format!("__PKV_{hint}\u{2026}__"),
        format!("__PKV_{hint}__"),
    ];
    for form in &forms {
        for cut in (1..form.len()).filter(|cut| form.is_char_boundary(*cut)) {
            let (head, tail) = form.split_at(cut);
            let first = event(0, &[(0, &format!("{{\"v\":\"{head}"))], false);
            let second = event(0, &[(0, &format!("{tail}\"}}"))], false);
            let (text, report) = feed_all(&map, &[first, second], 0, 0);
            assert_eq!(
                serde_json::from_str::<Value>(&text).unwrap()["v"],
                "abbreviated-argument",
                "{form:?} cut {cut}"
            );
            assert_eq!(report.restored, 1, "{form:?} cut {cut}");
            assert_eq!(report.unrestored, 0, "{form:?} cut {cut}");
        }
    }
}

#[test]
fn keeps_an_ambiguous_abbreviation_literal_and_json_valid() {
    let mut map = RehydrationMap::new();
    let hint = "abcd";
    for (name, body) in [("alpha", "oooooooooooo"), ("beta", "111111111111")] {
        map.token_to_fragment.insert(format!("__PKV_{hint}{body}__"), name.to_string());
    }
    let marker = format!("__PKV_{hint}...__");
    let args = format!("{{\"v\":\"{marker}\"}}");
    let (text, report) = feed_all(&map, &[event(0, &[(0, &args)], false)], 0, 0);
    let parsed: Value =
        serde_json::from_str(&text).expect("an ambiguous abbreviation must stay JSON-valid");
    assert_eq!(parsed["v"], marker);
    assert_eq!(report.restored, 0);
    assert_eq!(report.unrestored, 1);
}

#[test]
fn restores_an_open_ellipsis_before_the_closing_quote() {
    let (map, tokens) = map_for(&["open-abbreviation"]);
    let token = &tokens[0];
    let body = &token["__PKV_".len()..token.len() - 2];
    let hint = &body[..6];
    for marker in ["...", "\u{2026}"] {
        let args = format!("{{\"v\":\"__PKV_{hint}{marker}\"}}");
        let (text, report) = feed_all(&map, &[event(0, &[(0, &args)], false)], 0, 0);
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap()["v"],
            "open-abbreviation",
            "{marker}"
        );
        assert_eq!(report.restored, 1, "{marker}");
        assert_eq!(report.unrestored, 0, "{marker}");
    }
}

#[test]
fn finish_restores_a_held_abbreviation() {
    let (map, tokens) = map_for(&["finish-abbreviation"]);
    let token = &tokens[0];
    let body = &token["__PKV_".len()..token.len() - 2];
    let hint = &body[..6];
    for form in [format!("__PKV_{hint}..."), format!("__PKV_{hint}...__")] {
        let mut harness = Harness::new(map.clone());
        let first = event(0, &[(0, &format!("{{\"v\":\"{form}"))], false);
        let first_out = harness.rehydrator.rehydrate_event(&first);
        assert!(!first_out.contains("__PKV_"), "{form} must stay held until finish");

        let out = harness.rehydrator.rehydrate_event(&finish_event(0));
        let restored: String =
            parse_events(&out).iter().filter_map(|event| arg_for(event, 0, 0)).collect();
        assert_eq!(restored, "finish-abbreviation", "{form}");
        assert_eq!(harness.report().restored, 1, "{form}");
        assert_eq!(harness.report().unrestored, 0, "{form}");
        assert!(harness.rehydrator.finish().is_empty(), "{form} must not flush twice");
        assert_eq!(harness.report().restored, 1, "{form}");
    }
}

#[test]
fn eof_restores_a_held_abbreviation() {
    let (map, tokens) = map_for(&["eof-abbreviation"]);
    let token = &tokens[0];
    let body = &token["__PKV_".len()..token.len() - 2];
    let hint = &body[..6];
    for form in [format!("__PKV_{hint}..."), format!("__PKV_{hint}...__")] {
        let mut harness = Harness::new(map.clone());
        harness.rehydrator.rehydrate_event(&event(
            0,
            &[(0, &format!("{{\"v\":\"{form}"))],
            false,
        ));
        let flushed = harness.rehydrator.finish().join("\n\n");
        let restored: String =
            parse_events(&flushed).iter().filter_map(|event| arg_for(event, 0, 0)).collect();
        assert_eq!(restored, "eof-abbreviation", "{form}");
        assert_eq!(harness.report().restored, 1, "{form}");
        assert_eq!(harness.report().unrestored, 0, "{form}");
        assert!(harness.rehydrator.finish().is_empty(), "{form} must not flush twice");
        assert_eq!(harness.report().restored, 1, "{form}");
    }
}

#[test]
fn ambiguous_held_abbreviation_stays_literal_and_counts_once() {
    let mut map = RehydrationMap::new();
    let hint = "abcd";
    for (name, body) in [("alpha", "000000000000"), ("beta", "111111111111")] {
        map.token_to_fragment.insert(format!("__PKV_{hint}{body}__"), name.to_string());
    }
    let marker = format!("__PKV_{hint}...");
    for via_finish in [true, false] {
        let mut harness = Harness::new(map.clone());
        let first_out = harness.rehydrator.rehydrate_event(&event(
            0,
            &[(0, &format!("{{\"v\":\"{marker}"))],
            false,
        ));
        let out = if via_finish {
            harness.rehydrator.rehydrate_event(&finish_event(0))
        } else {
            harness.rehydrator.finish().join("\n\n")
        };
        let mut literal = String::new();
        for parsed in parse_events(&first_out).iter().chain(parse_events(&out).iter()) {
            if let Some(text) = arg_for(parsed, 0, 0) {
                literal.push_str(text);
            }
        }
        assert_eq!(literal, format!("{{\"v\":\"{marker}"), "ambiguous marker must stay literal");
        assert_eq!(harness.report().restored, 0);
        assert_eq!(harness.report().unrestored, 1, "counted exactly once");
        assert!(harness.rehydrator.finish().is_empty());
        assert_eq!(harness.report().unrestored, 1, "no double count");
    }
}

#[test]
fn keeps_malformed_abbreviations_literal_across_argument_deltas() {
    let (map, tokens) = map_for(&["malformed-argument"]);
    let token = &tokens[0];
    let body = &token["__PKV_".len()..token.len() - 2];
    let hint = &body[..6];
    let malformed = [
        format!("__PKV_{hint}....__"),
        format!("__PKV_{hint}...___"),
        format!("__PKV_{hint}..._"),
        format!("__PKV_{hint}___"),
        format!("__PKV_{hint}____"),
        format!("__PKV_{hint}…___"),
        format!("__PKV_{hint}…_"),
    ];
    for form in &malformed {
        for cut in (0..=form.len()).filter(|cut| form.is_char_boundary(*cut)) {
            let (head, tail) = form.split_at(cut);
            let mut harness = Harness::new(map.clone());
            let mut arguments = String::new();
            for event in [
                event(0, &[(0, &format!("{{\"v\":\"{head}"))], false),
                event(0, &[(0, &format!("{tail}\"}}"))], false),
            ] {
                let out = harness.rehydrator.rehydrate_event(&event);
                for parsed in parse_events(&out) {
                    if let Some(text) = arg_for(&parsed, 0, 0) {
                        arguments.push_str(text);
                    }
                }
            }
            let flushed = harness.rehydrator.finish().join("\n\n");
            for parsed in parse_events(&flushed) {
                if let Some(text) = arg_for(&parsed, 0, 0) {
                    arguments.push_str(text);
                }
            }
            assert_eq!(
                arguments,
                format!("{{\"v\":\"{form}\"}}"),
                "{form:?} cut {cut} must stay literal"
            );
            assert_eq!(harness.report().restored, 0);
            assert_eq!(harness.report().unrestored, 1, "{form:?} cut {cut} must count once");
            assert!(harness.rehydrator.finish().is_empty());
            assert_eq!(harness.report().unrestored, 1);
        }
    }
}

#[test]
fn flushed_held_abbreviation_escapes_the_original() {
    let fragment = "acme\"corp\\line\nnext";
    let (map, tokens) = map_for(&[fragment]);
    let token = &tokens[0];
    let body = &token["__PKV_".len()..token.len() - 2];
    let form = format!("__PKV_{}...", &body[..6]);
    let mut harness = Harness::new(map);
    harness.rehydrator.rehydrate_event(&event(
        0,
        &[(0, &format!("{{\"v\":\"{form}"))],
        false,
    ));
    let flushed = harness.rehydrator.finish().join("\n\n");
    let arguments: String =
        parse_events(&flushed).iter().filter_map(|event| arg_for(event, 0, 0)).collect();
    let decoded: Value = serde_json::from_str(&format!("{{\"v\":\"{arguments}\"}}"))
        .expect("restored argument content must stay valid inner JSON");
    assert_eq!(decoded["v"], fragment);
    assert_eq!(harness.report().restored, 1);
    assert_eq!(harness.report().unrestored, 0);
}

#[test]
fn unbounded_envelope_release_restores_a_held_abbreviation() {
    let (map, tokens) = map_for(&["release-abbreviation"]);
    let token = &tokens[0];
    let body = &token["__PKV_".len()..token.len() - 2];
    let form = format!("__PKV_{}...", &body[..6]);
    let mut harness = Harness::new(map);
    let first = format!(
        "data: {}",
        json!({
            "id": "i".repeat(MAX_ENVELOPE_FIELD_BYTES + 1),
            "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{"index": 0, "function": {"arguments": format!("{{\"v\":\"{form}")}}]},
                "finish_reason": null
            }]
        })
    );
    let out = harness.rehydrator.rehydrate_event(&first);
    let arguments: String =
        parse_events(&out).iter().filter_map(|event| arg_for(event, 0, 0)).collect();
    assert_eq!(arguments, "{\"v\":\"release-abbreviation");
    assert_eq!(harness.report().restored, 1);
    assert_eq!(harness.report().unrestored, 0);
}

#[test]
fn eof_counts_a_held_ambiguous_prefix_once() {
    let mut map = RehydrationMap::new();
    let hint = "abcd";
    for (name, body) in [("alpha", "000000000000"), ("beta", "111111111111")] {
        map.token_to_fragment.insert(format!("__PKV_{hint}{body}__"), name.to_string());
    }
    let mut harness = Harness::new(map);
    let first_out = harness.rehydrator.rehydrate_event(&event(
        0,
        &[(0, &format!("{{\"v\":\"__PKV_{hint}"))],
        false,
    ));
    let flushed = harness.rehydrator.finish().join("\n\n");
    let mut arguments = String::new();
    for parsed in parse_events(&first_out).iter().chain(parse_events(&flushed).iter()) {
        if let Some(text) = arg_for(parsed, 0, 0) {
            arguments.push_str(text);
        }
    }
    assert_eq!(arguments, format!("{{\"v\":\"__PKV_{hint}"));
    assert_eq!(harness.report().restored, 0);
    assert_eq!(harness.report().unrestored, 1);
    assert!(harness.rehydrator.finish().is_empty());
    assert_eq!(harness.report().unrestored, 1);
}
