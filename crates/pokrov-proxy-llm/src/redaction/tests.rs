use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::json;

use super::{redact_sse_body, redact_sse_stream, scrub_sse_frame, SecretScrubber, REDACTED};
use crate::types::SseBodyStream;

mod codex;

fn scrubber(secrets: &[&str]) -> SecretScrubber {
    SecretScrubber::new(secrets.iter().copied())
}

#[test]
fn redacts_exact_secret_occurrences() {
    let scrubber = scrubber(&["sk-live-123456"]);
    let redacted = scrubber.redact_str("key=sk-live-123456 end");

    assert_eq!(redacted, format!("key={REDACTED} end"));
}

#[test]
fn redacts_multiple_and_overlapping_secrets_longest_first() {
    let scrubber = scrubber(&["abcd", "abcdef", "bcde"]);
    let redacted = scrubber.redact_str("xxabcdefyybcdezzabcd");

    assert_eq!(redacted, format!("xx{REDACTED}yy{REDACTED}zz{REDACTED}"));
}

#[test]
fn no_secret_borrows_the_original_value() {
    let scrubber = scrubber(&["sk-live-123456"]);
    let redacted = scrubber.redact_str("nothing sensitive here");

    assert!(matches!(redacted, std::borrow::Cow::Borrowed(_)));
    assert_eq!(redacted, "nothing sensitive here");
}

#[test]
fn ignores_empty_short_and_duplicate_secrets() {
    let scrubber = scrubber(&["", "abc", "abcd", "abcd"]);
    let redacted = scrubber.redact_str("abc abcd");

    assert_eq!(redacted, format!("abc {REDACTED}"));
}

#[test]
fn redacts_json_string_values_and_keys() {
    let scrubber = scrubber(&["json-secret-value"]);
    let mut payload = json!({
        "json-secret-value": "prefix-json-secret-value-suffix",
        "nested": [{"text": "json-secret-value"}, 42, null],
    });

    assert!(scrubber.redact_json_in_place(&mut payload));
    let encoded = payload.to_string();

    assert!(!encoded.contains("json-secret-value"));
    assert!(encoded.contains(REDACTED));
    assert_eq!(payload["nested"][0]["text"], REDACTED);
}

#[test]
fn json_key_collision_preserves_untouched_key() {
    let scrubber = scrubber(&["SECRET"]);
    let mut payload = json!({"SECRET": 1, "[REDACTED]": 2});

    assert!(scrubber.redact_json_in_place(&mut payload));

    assert_eq!(payload["[REDACTED]"], 2);
    assert_eq!(payload.as_object().expect("object").len(), 2);
}

#[test]
fn non_ascii_secret_text_is_redacted() {
    let secret = "é-secret";
    let scrubber = SecretScrubber::new([secret]);

    let redacted = scrubber.redact_str("prefix é-secret suffix");

    assert!(!redacted.contains(secret));
    assert!(redacted.contains(REDACTED));
}

#[test]
fn sse_body_redacts_decoded_json_strings_and_keys() {
    let scrubber = scrubber(&["key/secret-1234", "json-secret"]);
    let body = concat!(
        "event: message\n",
        "data: {\"json-secret\":\"prefix key\\/secret-1234 suffix\",\"text\":\"caf\\u00e9-key\"}\n",
        "\n",
        "data: [DONE]\n\n"
    );

    let redacted = redact_sse_body(body, &scrubber);
    let payload = redacted
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .filter(|line| line.starts_with('{'))
        .expect("JSON data line");

    assert!(!redacted.contains("key/secret-1234"));
    assert!(!redacted.contains("key\\/secret-1234"));
    assert!(!redacted.contains("json-secret"));
    assert!(redacted.contains(REDACTED));
    assert!(redacted.contains("data: [DONE]"));
    assert!(serde_json::from_str::<serde_json::Value>(payload).is_ok());
}

#[test]
fn sse_body_preserves_data_field_when_it_matches_a_secret() {
    let scrubber = scrubber(&["data"]);
    let redacted = redact_sse_body("data: {\"text\":\"data\"}\n\n", &scrubber);
    let payload = redacted
        .strip_prefix("data: ")
        .expect("data line")
        .trim_end_matches('\n');

    assert!(redacted.starts_with("data: "));
    assert!(!redacted.contains("\"data\""));
    assert!(serde_json::from_str::<serde_json::Value>(payload).is_ok());
}

#[test]
fn sse_body_preserves_bare_json_literals() {
    let scrubber = scrubber(&["null"]);
    let redacted = redact_sse_body("data: {\"x\":null,\"text\":\"null\"}\n\n", &scrubber);
    let payload = redacted
        .strip_prefix("data: ")
        .expect("data line")
        .trim_end_matches('\n');

    assert!(redacted.contains("\"x\":null"));
    assert!(!redacted.contains("\"null\""));
    assert!(serde_json::from_str::<serde_json::Value>(payload).is_ok());
}

#[test]
fn sse_body_leaves_non_json_data_untouched_when_no_secret_matches() {
    let scrubber = scrubber(&["sk-secret"]);
    let redacted = redact_sse_body("data: [DONE]\n\n", &scrubber);

    assert_eq!(redacted, "data: [DONE]\n\n");
}

#[test]
fn sse_body_handles_cr_only_line_endings() {
    let scrubber = scrubber(&["key/secret-1234"]);
    let body = "event: message\rdata: {\"text\":\"key\\/secret-1234\"}\r\r";

    let redacted = redact_sse_body(body, &scrubber);

    assert!(!redacted.contains("key/secret-1234"));
    assert!(!redacted.contains("key\\/secret-1234"));
    assert!(redacted.contains(REDACTED));
}

#[test]
fn sse_body_handles_lf_cr_boundary() {
    let scrubber = scrubber(&["key/secret-1234"]);
    let body = "data: {\"text\":\"key\\/secret-1234\"}\n\rdata: {\"text\":\"key\\/secret-1234\"}\n\n";

    let redacted = redact_sse_body(body, &scrubber);

    assert!(!redacted.contains("key/secret-1234"));
    assert!(!redacted.contains("key\\/secret-1234"));
    assert_eq!(redacted.matches(REDACTED).count(), 2);
}

#[test]
fn sse_body_handles_bom_and_mixed_line_endings() {
    let scrubber = scrubber(&["key/secret-1234"]);
    let body = "\u{feff}data: {\"text\":\"key\\/secret-1234\"}\r\n\r";

    let redacted = redact_sse_body(body, &scrubber);

    assert!(redacted.starts_with('\u{feff}'));
    assert!(!redacted.contains("key/secret-1234"));
    assert!(!redacted.contains("key\\/secret-1234"));
    assert!(redacted.contains(REDACTED));
}

#[tokio::test]
async fn oversized_live_event_fails_closed() {
    let stream: SseBodyStream = futures_util::stream::iter(vec![
        Ok(Bytes::from_static(b"data: {\"text\":\"oversized-")),
        Ok(Bytes::from_static(b"secret\"}")),
    ])
    .boxed();

    let redacted = redact_sse_stream(stream, scrubber(&["oversized-secret"]), 8);
    let items: Vec<_> = redacted.collect().await;
    let body = items
        .into_iter()
        .map(|item| item.expect("stream chunk"))
        .fold(Vec::new(), |mut acc, chunk| {
            acc.extend_from_slice(&chunk);
            acc
        });
    let body = String::from_utf8(body).expect("utf-8");

    assert!(body.contains("upstream stream exceeded"));
    assert!(!body.contains("oversized-secret"));
}

#[tokio::test]
async fn exact_limit_event_with_split_delimiter_is_forwarded() {
    let stream: SseBodyStream = futures_util::stream::iter(vec![
        Ok(Bytes::from_static(b"data: 1234\n")),
        Ok(Bytes::from_static(b"\n")),
    ])
    .boxed();

    let redacted =
        redact_sse_stream(stream, scrubber(&["unrelated-secret"]), "data: 1234".len());
    let items: Vec<_> = redacted.collect().await;
    let body = items
        .into_iter()
        .map(|item| item.expect("stream chunk"))
        .fold(Vec::new(), |mut acc, chunk| {
            acc.extend_from_slice(&chunk);
            acc
        });

    assert_eq!(String::from_utf8(body).expect("utf-8"), "data: 1234\n\n");
}

#[tokio::test]
async fn complete_oversized_live_event_surfaces_error() {
    let stream: SseBodyStream = futures_util::stream::iter(vec![Ok(Bytes::from_static(
        b"data: {\"text\":\"oversized-secret\"}\n\n",
    ))])
    .boxed();

    let redacted = redact_sse_stream(stream, scrubber(&["oversized-secret"]), 8);
    let items: Vec<_> = redacted.collect().await;
    let body = items
        .into_iter()
        .map(|item| item.expect("stream chunk"))
        .fold(Vec::new(), |mut acc, chunk| {
            acc.extend_from_slice(&chunk);
            acc
        });
    let body = String::from_utf8(body).expect("utf-8");

    assert!(body.contains("upstream stream exceeded"));
    assert!(!body.contains("oversized-secret"));
}

#[tokio::test]
async fn sse_stream_redacts_event_split_across_chunks() {
    let stream: SseBodyStream = futures_util::stream::iter(vec![
        Ok(Bytes::from_static(b"data: {\"text\":\"split-")),
        Ok(Bytes::from_static(b"secret\"}\n\ndata: [DONE]\n\n")),
    ])
    .boxed();

    let redacted = redact_sse_stream(stream, scrubber(&["split-secret"]), 1024);
    let items: Vec<_> = redacted.collect().await;
    let body = items
        .into_iter()
        .map(|item| item.expect("stream chunk"))
        .fold(Vec::new(), |mut acc, chunk| {
            acc.extend_from_slice(&chunk);
            acc
        });
    let body = String::from_utf8(body).expect("utf-8");

    assert!(!body.contains("split-secret"));
    assert!(body.contains(REDACTED));
    assert!(body.contains("data: [DONE]"));
}

#[tokio::test]
async fn sse_stream_redacts_partial_event_at_eof() {
    let stream: SseBodyStream = futures_util::stream::iter(vec![Ok(Bytes::from_static(
        b"data: {\"text\":\"partial-secret\"}",
    ))])
    .boxed();

    let redacted = redact_sse_stream(stream, scrubber(&["partial-secret"]), 1024);
    let items: Vec<_> = redacted.collect().await;
    let body = items
        .into_iter()
        .map(|item| item.expect("stream chunk"))
        .fold(Vec::new(), |mut acc, chunk| {
            acc.extend_from_slice(&chunk);
            acc
        });
    let body = String::from_utf8(body).expect("utf-8");

    assert!(!body.contains("partial-secret"));
    assert!(body.contains(REDACTED));
}

#[test]
fn frame_scrub_preserves_crlf_delimiter() {
    let scrubber = SecretScrubber::new(["sk-live-123456"]);
    let frame = b"data: {\"text\":\"sk-live-123456\"}\r\n\r\n";
    let scrubbed = scrub_sse_frame(frame, &scrubber, true).expect("secret matches");
    let text = String::from_utf8(scrubbed).expect("utf-8");
    assert!(!text.contains("sk-live-123456"));
    assert!(text.ends_with("\r\n\r\n"));
}

#[test]
fn frame_scrub_borrows_when_no_secret_matches() {
    let scrubber = SecretScrubber::new(["sk-live-123456"]);
    assert!(scrub_sse_frame(b"data: clean\n\n", &scrubber, true).is_none());
}

#[test]
fn many_colliding_redacted_keys_get_unique_suffixes() {
    let secrets: Vec<String> = (0..200).map(|index| format!("SECRET{index:03}")).collect();
    let scrubber = SecretScrubber::new(secrets.iter());
    let mut payload = serde_json::Map::new();
    payload.insert("[REDACTED]".to_string(), json!(0));
    payload.insert("[REDACTED]#2".to_string(), json!(1));
    for (index, secret) in secrets.iter().enumerate() {
        payload.insert(secret.clone(), json!(index + 2));
    }
    let mut value = serde_json::Value::Object(payload);

    assert!(scrubber.redact_json_in_place(&mut value));
    let map = value.as_object().expect("object");
    assert_eq!(map.len(), 202);
    assert_eq!(map["[REDACTED]"], 0);
    assert_eq!(map["[REDACTED]#2"], 1);
    for suffix in 3..203 {
        assert!(map.contains_key(&format!("[REDACTED]#{suffix}")), "suffix {suffix}");
    }
}

#[test]
fn per_line_scrub_redacts_escaped_json_credential_on_one_line() {
    let scrubber = SecretScrubber::new(["sk-live-123456"]);
    let frame = concat!(
        "data: {\"text\":\"sk\\u002dlive\\u002d123456\"}\r\n",
        "data: {\"text\":\"clean\"}\r\n",
        "\r\n"
    );
    let scrubbed =
        scrub_sse_frame(frame.as_bytes(), &scrubber, true).expect("credential matches");
    let text = String::from_utf8(scrubbed).expect("utf-8");

    assert!(!text.contains("sk\\u002dlive"), "encoded secret must not remain");
    assert!(!text.contains("sk-live-123456"));
    assert_eq!(text.matches("data:").count(), 2, "both physical data lines remain");
    assert!(
        text.contains("data: {\"text\":\"clean\"}\r\n"),
        "untouched line stays byte-identical"
    );
    assert!(text.ends_with("\r\n\r\n"));
}

#[test]
fn per_line_scrub_does_not_join_malformed_data_lines() {
    let scrubber = SecretScrubber::new(["sk-live-123456"]);
    let frame =
        "event: sk-live-123456\ndata: {\"a\":\"sk-live-123456\",\ndata: \"b\":1}\n\n";
    let scrubbed =
        scrub_sse_frame(frame.as_bytes(), &scrubber, true).expect("control line matches");
    let text = String::from_utf8(scrubbed).expect("utf-8");

    assert_eq!(text.matches("data:").count(), 2);
    assert!(text.starts_with("event: [REDACTED]\n"));
    assert!(
        text.contains("data: {\"a\":\"sk-live-123456\",\n"),
        "a malformed data payload stays byte-identical"
    );
    assert!(text.contains("\ndata: \"b\":1}\n\n"));
    assert!(
        !text.contains("{\"a\":\"[REDACTED]\",\n\"b\""),
        "lines must not be joined into one payload"
    );
}

#[test]
fn per_line_scrub_never_repairs_malformed_data_or_decodes_its_credentials() {
    let secret = "sk-live-123456";
    let escaped = "sk\\u002dlive\\u002d123456";
    let scrubber = SecretScrubber::new([secret]);

    for payload in [
        format!("{{\"a\":\"{secret}\""),
        format!("{{\"a\":\"{escaped}\""),
    ] {
        let frame = format!("data: {payload}\n\n");
        assert_eq!(
            scrub_sse_frame(frame.as_bytes(), &scrubber, true),
            None,
            "malformed data must reach live policy unchanged"
        );
        assert!(
            serde_json::from_str::<serde_json::Value>(&payload).is_err(),
            "the malformed payload must not become parseable"
        );
    }
}

#[test]
fn per_line_scrub_preserves_empty_data_and_real_data() {
    let scrubber = SecretScrubber::new(["sk-live-123456"]);
    let frame = "data:\ndata: {\"text\":\"sk-live-123456\"}\n\n";
    let scrubbed = scrub_sse_frame(frame.as_bytes(), &scrubber, true).expect("secret matches");
    let text = String::from_utf8(scrubbed).expect("utf-8");

    assert_eq!(text.matches("data:").count(), 2);
    assert!(text.starts_with("data:\n"));
    assert!(text.contains("data: {\"text\":\"[REDACTED]\"}\n\n"));
}

#[test]
fn per_line_scrub_preserves_noninitial_bom_as_content() {
    let scrubber = SecretScrubber::new(["sk-live-123456"]);
    let frame = "\u{feff}data: {\"text\":\"sk-live-123456\"}\n\n";
    let scrubbed = scrub_sse_frame(frame.as_bytes(), &scrubber, false).expect("secret matches");
    let text = String::from_utf8(scrubbed).expect("utf-8");

    assert!(text.starts_with('\u{feff}'));
    assert!(!text.contains("sk-live-123456"));
    assert_eq!(text.matches("data:").count(), 1);
    assert!(text.contains("\u{feff}data: {\"text\":\"[REDACTED]\"}\n\n"));
}

#[test]
fn per_line_scrub_preserves_crlf_and_cr_endings() {
    let scrubber = SecretScrubber::new(["sk-live-123456"]);
    let frame = "data: {\"a\":\"sk-live-123456\"}\r\ndata: {\"b\":1}\r\r";
    let scrubbed = scrub_sse_frame(frame.as_bytes(), &scrubber, true).expect("secret matches");
    let text = String::from_utf8(scrubbed).expect("utf-8");

    assert!(text.contains("data: {\"a\":\"[REDACTED]\"}\r\n"));
    assert!(text.ends_with("data: {\"b\":1}\r\r"));
    assert_eq!(text.matches("data:").count(), 2);
}

#[test]
fn per_line_scrub_classifies_many_data_lines_once() {
    let scrubber = SecretScrubber::new(["not-present-secret"]);
    let mut frame = String::new();
    for index in 0..30_000 {
        frame.push_str(&format!("data: {{\"i\":{index}}}\n"));
    }
    frame.push('\n');

    assert!(scrub_sse_frame(frame.as_bytes(), &scrubber, true).is_none());
}

