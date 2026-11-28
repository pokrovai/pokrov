/// Normalizes model ids and aliases using ASCII case folding.
/// Non-ASCII symbols are preserved intentionally for deterministic v1 behavior.
pub fn normalize_model_key(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}

/// Returns the prefix of a route model that uses a single trailing `*`.
///
/// Returns `None` when the value is not a wildcard or when the wildcard shape
/// is invalid: interior `*`, a `*` that is not the final character, or
/// whitespace immediately before the `*`. A bare `*` returns an empty prefix.
pub fn wildcard_model_prefix(value: &str) -> Option<&str> {
    let prefix = value.strip_suffix('*')?;
    if prefix.contains('*') || prefix.ends_with(char::is_whitespace) {
        return None;
    }

    Some(prefix)
}

#[cfg(test)]
mod tests {
    use super::{normalize_model_key, wildcard_model_prefix};

    #[test]
    fn applies_ascii_case_folding_and_trim() {
        assert_eq!(normalize_model_key("  OPENAI/GPT-4O-MINI  "), "openai/gpt-4o-mini");
    }

    #[test]
    fn preserves_non_ascii_codepoints() {
        assert_eq!(normalize_model_key("  Модель/Τεστ  "), "Модель/Τεστ");
    }

    #[test]
    fn accepts_single_trailing_star_wildcards() {
        assert_eq!(wildcard_model_prefix("zai/*"), Some("zai/"));
        assert_eq!(wildcard_model_prefix("gpt-*"), Some("gpt-"));
        assert_eq!(wildcard_model_prefix("*"), Some(""));
    }

    #[test]
    fn rejects_invalid_wildcard_shapes() {
        assert_eq!(wildcard_model_prefix("zai/glm-5.4"), None);
        assert_eq!(wildcard_model_prefix("za*i"), None);
        assert_eq!(wildcard_model_prefix("zai/**"), None);
        assert_eq!(wildcard_model_prefix("zai/*x"), None);
        assert_eq!(wildcard_model_prefix("zai/ *"), None);
        assert_eq!(wildcard_model_prefix("zai/\t*"), None);
    }
}
