use serde_json::Value;

/// Visits text-bearing string leaves in deterministic JSON-pointer order.
///
/// Base64 data URIs are opaque binary payloads and are not visited.
pub fn visit_string_leaves(value: &Value, visitor: &mut dyn FnMut(&str, &str)) {
    let mut pointer = String::new();
    visit_recursive(value, &mut pointer, visitor);
}

/// True for base64 data URIs.
///
/// The bytes after the comma are binary data encoded as text. Rewriting any
/// match inside them would invalidate the encoding and break upstream decoding
/// of images, audio, and file inputs, so detection and transformation must
/// treat the whole leaf as opaque.
fn is_base64_data_uri(text: &str) -> bool {
    let Some(scheme) = text.get(..5) else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("data:") {
        return false;
    }
    let rest = &text[5..];
    let Some(comma) = rest.find(',') else {
        return false;
    };
    rest[..comma].split(';').any(|parameter| parameter.eq_ignore_ascii_case("base64"))
}

/// Sums the byte lengths of all string leaves, including opaque base64 data
/// URIs, without building JSON pointers.
pub(crate) fn string_leaf_bytes(value: &Value) -> usize {
    match value {
        Value::String(text) => text.len(),
        Value::Array(items) => items
            .iter()
            .fold(0usize, |total, item| total.saturating_add(string_leaf_bytes(item))),
        Value::Object(map) => map
            .values()
            .fold(0usize, |total, item| total.saturating_add(string_leaf_bytes(item))),
        _ => 0,
    }
}

/// Concatenates every text-bearing string leaf into one newline-joined block.
/// Whole-text classifiers (e.g. prompt injection) consume content as data
/// regardless of field boundaries, so leaf order is preserved verbatim.
/// Base64 data URIs are skipped because their encoded bytes are opaque.
pub fn collect_string_leaves_text(value: &Value) -> String {
    let mut out = String::new();
    visit_string_leaves(value, &mut |_, text| {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(text);
    });
    out
}

/// Maps text-bearing string leaves, preserving JSON shape.
///
/// Base64 data URIs are copied unchanged; they are never passed to `mapper`.
pub fn map_string_leaves(
    value: &Value,
    mapper: &mut dyn FnMut(&str, &str) -> String,
) -> (Value, u32) {
    let mut transformed_fields = 0;
    let mut pointer = String::new();
    let mapped = map_recursive(value, &mut pointer, mapper, &mut transformed_fields);
    (mapped, transformed_fields)
}

fn visit_recursive(value: &Value, pointer: &mut String, visitor: &mut dyn FnMut(&str, &str)) {
    match value {
        Value::String(text) => {
            if !is_base64_data_uri(text) {
                visitor(pointer, text);
            }
        }
        Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                let base_len = pointer.len();
                push_pointer_segment(pointer, &idx.to_string());
                visit_recursive(item, pointer, visitor);
                pointer.truncate(base_len);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                let base_len = pointer.len();
                push_pointer_segment(pointer, key);
                visit_recursive(item, pointer, visitor);
                pointer.truncate(base_len);
            }
        }
        _ => {}
    }
}

fn map_recursive(
    value: &Value,
    pointer: &mut String,
    mapper: &mut dyn FnMut(&str, &str) -> String,
    transformed_fields: &mut u32,
) -> Value {
    match value {
        Value::String(text) if is_base64_data_uri(text) => value.clone(),
        Value::String(text) => {
            let transformed = mapper(pointer, text);
            if transformed != *text {
                *transformed_fields += 1;
            }
            Value::String(transformed)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .enumerate()
                .map(|(idx, item)| {
                    let base_len = pointer.len();
                    push_pointer_segment(pointer, &idx.to_string());
                    let mapped = map_recursive(item, pointer, mapper, transformed_fields);
                    pointer.truncate(base_len);
                    mapped
                })
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| {
                    let base_len = pointer.len();
                    push_pointer_segment(pointer, key);
                    let mapped = map_recursive(item, pointer, mapper, transformed_fields);
                    pointer.truncate(base_len);
                    (key.clone(), mapped)
                })
                .collect(),
        ),
        _ => value.clone(),
    }
}

fn push_pointer_segment(pointer: &mut String, raw_segment: &str) {
    pointer.push('/');
    for ch in raw_segment.chars() {
        match ch {
            '~' => pointer.push_str("~0"),
            '/' => pointer.push_str("~1"),
            other => pointer.push(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{map_string_leaves, visit_string_leaves};

    #[test]
    fn maps_only_string_leaves_and_preserves_shape() {
        let input = json!({
            "a": "secret",
            "nested": {
                "b": 42,
                "c": ["alpha", true, {"x": "beta"}]
            }
        });

        let (mapped, transformed_fields) =
            map_string_leaves(&input, &mut |_ptr, text| format!("***{text}***"));

        assert_eq!(mapped["nested"]["b"], 42);
        assert_eq!(mapped["nested"]["c"][1], true);
        assert_eq!(mapped["a"], "***secret***");
        assert_eq!(mapped["nested"]["c"][2]["x"], "***beta***");
        assert_eq!(transformed_fields, 3);
    }

    #[test]
    fn traverses_json_pointer_paths_deterministically() {
        let input = json!({"messages": [{"content": "a"}, {"content": "b"}]});
        let mut seen = Vec::new();

        visit_string_leaves(&input, &mut |pointer, _| seen.push(pointer.to_string()));

        assert_eq!(seen, vec!["/messages/0/content", "/messages/1/content"]);
    }

    #[test]
    fn skips_base64_data_uri_leaves() {
        let data_uri = "data:image/png;base64,AAAAsbereUeoAAA=";
        let input = json!({
            "messages": [{
                "content": [
                    {"type": "text", "text": "sber office"},
                    {"type": "image_url", "image_url": {"url": data_uri}}
                ],
                "role": "user"
            }],
            "note": "sber",
            "text_uri": "data:text/plain,sber"
        });
        let mut seen = Vec::new();

        visit_string_leaves(&input, &mut |pointer, _| seen.push(pointer.to_string()));

        assert_eq!(
            seen,
            vec![
                "/messages/0/content/0/text",
                "/messages/0/content/0/type",
                "/messages/0/content/1/type",
                "/messages/0/role",
                "/note",
                "/text_uri",
            ]
        );

        let (mapped, transformed_fields) =
            map_string_leaves(&input, &mut |_ptr, text| format!("***{text}***"));

        assert_eq!(mapped["messages"][0]["content"][1]["image_url"]["url"], data_uri);
        assert_eq!(mapped["text_uri"], "***data:text/plain,sber***");
        assert_eq!(mapped["note"], "***sber***");
        assert_eq!(transformed_fields, 6);
    }
}
