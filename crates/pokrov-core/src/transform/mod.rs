use std::collections::BTreeMap;

use serde_json::Value;

use crate::{
    rehydrate::{
        CompiledSubstitution, RehydrationContext, MAX_SUBSTITUTION_BYTES, MAX_TOKEN_BYTES,
        REVERSIBLE_PLACEHOLDER, REVERSIBLE_TEMPLATE, SUBSTITUTION_PLACEHOLDER,
    },
    traversal::{map_string_leaves, string_leaf_bytes},
    types::{PolicyAction, ResolvedSpan, TransformResult},
};

pub fn apply_transforms(
    payload: &Value,
    resolved_spans: &[ResolvedSpan],
    final_action: PolicyAction,
    mask_visible_suffix: u8,
    verbatim_unminted_replace: bool,
    mut rehydration: Option<RehydrationContext<'_>>,
) -> TransformResult {
    if final_action == PolicyAction::Block {
        return TransformResult {
            final_action,
            sanitized_payload: None,
            blocked: true,
            transformed_fields_count: 0,
            transform_metadata: vec!["policy_block".to_string()],
        };
    }

    let mut spans_by_pointer: BTreeMap<&str, Vec<&ResolvedSpan>> = BTreeMap::new();
    for span in resolved_spans {
        spans_by_pointer.entry(span.json_pointer.as_str()).or_default().push(span);
    }

    for spans in spans_by_pointer.values_mut() {
        spans.sort_by(|left, right| {
            left.start.cmp(&right.start).then_with(|| left.end.cmp(&right.end))
        });
    }

    let (sanitized_payload, transformed_fields_count) =
        map_string_leaves(payload, &mut |pointer, text| {
            let Some(spans) = spans_by_pointer.get(pointer) else {
                return text.to_string();
            };

            apply_spans(
                text,
                spans,
                mask_visible_suffix,
                verbatim_unminted_replace,
                rehydration.as_mut(),
            )
        });

    let tokenized = rehydration.as_ref().is_some_and(|context| !context.map.is_empty());

    TransformResult {
        final_action,
        sanitized_payload: Some(sanitized_payload),
        blocked: false,
        transformed_fields_count,
        transform_metadata: if transformed_fields_count == 0 {
            vec!["pass_through".to_string()]
        } else if tokenized {
            vec!["json_string_leaf_mutation".to_string(), "reversible_tokenization".to_string()]
        } else {
            vec!["json_string_leaf_mutation".to_string()]
        },
    }
}

/// Conservative upper bound for the string-leaf bytes rendered by
/// `apply_transforms`: every input string byte plus, for each resolved span,
/// the largest replacement the transform can emit. Replaced fragments remain
/// counted in the input term, so the bound is intentionally loose but never
/// smaller than the actual output.
pub(crate) fn output_upper_bound(
    payload: &Value,
    spans: &[ResolvedSpan],
    final_action: PolicyAction,
    mints_tokens: bool,
) -> usize {
    if final_action == PolicyAction::Block {
        return 0;
    }
    let input_bytes = string_leaf_bytes(payload);
    let replacement_bytes = spans.iter().fold(0usize, |total, span| {
        total.saturating_add(replacement_upper_bound(span, mints_tokens))
    });
    input_bytes.saturating_add(replacement_bytes)
}

fn replacement_upper_bound(span: &ResolvedSpan, mints_tokens: bool) -> usize {
    let fragment_bytes = span.end.saturating_sub(span.start);
    match span.effective_action {
        PolicyAction::Allow | PolicyAction::Mask => fragment_bytes,
        PolicyAction::Redact => "[REDACTED]".len(),
        PolicyAction::Block => "[BLOCKED]".len(),
        PolicyAction::Replace => match span.replacement_template.as_deref() {
            Some(REVERSIBLE_TEMPLATE) if mints_tokens => MAX_TOKEN_BYTES,
            Some(REVERSIBLE_TEMPLATE) => REVERSIBLE_PLACEHOLDER.len(),
            Some(template)
                if CompiledSubstitution::template_index(template).is_some() && mints_tokens =>
            {
                fragment_bytes.saturating_mul(4 * MAX_SUBSTITUTION_BYTES)
            }
            Some(template) if CompiledSubstitution::template_index(template).is_some() => {
                SUBSTITUTION_PLACEHOLDER.len()
            }
            Some("[ID_HASH]") => "[ID_HASH:".len() + 16 + 1,
            Some(template) => template.len(),
            None => "[REPLACED]".len(),
        },
    }
}

fn apply_spans(
    text: &str,
    spans: &[&ResolvedSpan],
    mask_visible_suffix: u8,
    verbatim_unminted_replace: bool,
    rehydration: Option<&mut RehydrationContext<'_>>,
) -> String {
    if spans.is_empty() {
        return text.to_string();
    }

    let mut rehydration = rehydration;
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;

    for span in spans {
        if span.start > cursor {
            out.push_str(&text[cursor..span.start]);
        }

        let clamped_end = span.end.min(text.len());
        if clamped_end <= span.start {
            continue;
        }

        let fragment = &text[span.start..clamped_end];
        out.push_str(&render_span(
            fragment,
            span,
            mask_visible_suffix,
            verbatim_unminted_replace,
            rehydration.as_deref_mut(),
        ));
        cursor = clamped_end;
    }

    if cursor < text.len() {
        out.push_str(&text[cursor..]);
    }

    out
}

/// Renders one resolved span. A span won by a substitution renders every
/// substitution entry merged into it, so a cap-exhausted tail does not leave
/// lower-priority keys literal upstream.
fn render_span(
    fragment: &str,
    span: &ResolvedSpan,
    mask_visible_suffix: u8,
    verbatim_unminted_replace: bool,
    mut rehydration: Option<&mut RehydrationContext<'_>>,
) -> String {
    let substitution_index = if span.effective_action == PolicyAction::Replace {
        span.replacement_template.as_deref().and_then(CompiledSubstitution::template_index)
    } else {
        None
    };
    if let (Some(winning_index), Some(context)) = (substitution_index, rehydration.as_deref_mut()) {
        if context.substitutions.get(winning_index).is_some() {
            return render_substitution_span(fragment, span, winning_index, context);
        }
    }
    transform_fragment(
        fragment,
        span.effective_action,
        span.replacement_template.as_deref(),
        mask_visible_suffix,
        verbatim_unminted_replace,
        rehydration,
    )
}

/// Applies the winning substitution entry first, then every entry of a
/// suppressed dictionary rule in descending word length (lower index breaks
/// ties).
fn render_substitution_span(
    fragment: &str,
    span: &ResolvedSpan,
    winning_index: usize,
    context: &mut RehydrationContext<'_>,
) -> String {
    let substitutions = context.substitutions;
    let map = &mut *context.map;
    let mut merged = merged_substitution_indexes(span, winning_index, substitutions);
    merged.sort_by(|left, right| {
        substitutions[*right]
            .key()
            .chars()
            .count()
            .cmp(&substitutions[*left].key().chars().count())
            .then_with(|| left.cmp(right))
    });
    let mut rendered = substitutions[winning_index].substitute(fragment, map);
    for index in merged {
        rendered = substitutions[index].substitute(&rendered, map);
    }
    rendered
}

/// Entry indexes of every dictionary rule suppressed by the winning span,
/// excluding the winning entry and deduped.
fn merged_substitution_indexes(
    span: &ResolvedSpan,
    winning_index: usize,
    substitutions: &[CompiledSubstitution],
) -> Vec<usize> {
    let mut merged = Vec::new();
    for (index, entry) in substitutions.iter().enumerate() {
        if index != winning_index
            && span.suppressed_rule_ids.iter().any(|rule_id| rule_id.as_str() == entry.rule_id())
            && !merged.contains(&index)
        {
            merged.push(index);
        }
    }
    merged
}

fn transform_fragment(
    fragment: &str,
    action: PolicyAction,
    replacement_template: Option<&str>,
    mask_visible_suffix: u8,
    verbatim_unminted_replace: bool,
    rehydration: Option<&mut RehydrationContext<'_>>,
) -> String {
    match action {
        PolicyAction::Allow => fragment.to_string(),
        PolicyAction::Mask => mask_fragment(fragment, mask_visible_suffix as usize),
        PolicyAction::Replace => match replacement_template {
            // Three-way contract for the reversible marker:
            // - with a request-scoped map, mint the token (input path);
            // - without a map on an executing output path, pass the fragment
            //   through verbatim: it was never tokenized on input, so there is
            //   nothing to restore, and the trusted client must not receive a
            //   constant marker in place of the model-generated text;
            // - otherwise (dry-run, map-discarding callers), keep the stable
            //   PKV marker visible so operators see what would be masked.
            Some(REVERSIBLE_TEMPLATE) => match rehydration {
                Some(context) => context.map.token_for(context.deriver, fragment),
                None if verbatim_unminted_replace => fragment.to_string(),
                None => REVERSIBLE_PLACEHOLDER.to_string(),
            },
            Some("[ID_HASH]") => stable_hash_replacement(fragment),
            Some(template) => match CompiledSubstitution::template_index(template) {
                Some(index) => match rehydration {
                    Some(context) => match context.substitutions.get(index) {
                        Some(entry) => entry.substitute(fragment, context.map),
                        None => template.to_string(),
                    },
                    None if verbatim_unminted_replace => fragment.to_string(),
                    None => SUBSTITUTION_PLACEHOLDER.to_string(),
                },
                None => template.to_string(),
            },
            None => "[REPLACED]".to_string(),
        },
        PolicyAction::Redact => "[REDACTED]".to_string(),
        PolicyAction::Block => "[BLOCKED]".to_string(),
    }
}

fn stable_hash_replacement(fragment: &str) -> String {
    const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x00000100000001B3;

    let mut hash = FNV_OFFSET_BASIS;
    for byte in fragment.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    format!("[ID_HASH:{hash:016x}]")
}

fn mask_fragment(fragment: &str, visible_suffix: usize) -> String {
    let mut chars = fragment.chars().collect::<Vec<_>>();
    let len = chars.len();
    let visible = visible_suffix.min(len);

    for ch in chars.iter_mut().take(len.saturating_sub(visible)) {
        if !ch.is_whitespace() {
            *ch = '*';
        }
    }

    chars.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::{
        rehydrate::RehydrationContext,
        types::{DetectionCategory, PolicyAction, ResolvedSpan},
    };

    use super::apply_transforms;

    #[test]
    fn applies_mask_replace_and_redact_actions() {
        let payload = json!({"message": "api_key=secret-123 user@example.com"});
        let spans = vec![
            ResolvedSpan {
                json_pointer: "/message".to_string(),
                start: 8,
                end: 18,
                winning_rule_id: "secret".to_string(),
                category: DetectionCategory::Secrets,
                effective_action: PolicyAction::Mask,
                priority: 1,
                replacement_template: None,
                suppressed_rule_ids: Vec::new(),
            },
            ResolvedSpan {
                json_pointer: "/message".to_string(),
                start: 19,
                end: 35,
                winning_rule_id: "email".to_string(),
                category: DetectionCategory::Pii,
                effective_action: PolicyAction::Redact,
                priority: 1,
                replacement_template: None,
                suppressed_rule_ids: Vec::new(),
            },
        ];

        let transformed = apply_transforms(&payload, &spans, PolicyAction::Redact, 4, false, None);

        assert!(!transformed.blocked);
        let text = transformed
            .sanitized_payload
            .as_ref()
            .and_then(|value| value.get("message"))
            .and_then(|value| value.as_str())
            .expect("message should exist");
        assert_eq!(text, "api_key=******-123 [REDACTED]");
    }

    #[test]
    fn block_short_circuit_removes_payload() {
        let payload = json!({"message": "secret"});
        let transformed = apply_transforms(&payload, &[], PolicyAction::Block, 4, false, None);

        assert!(transformed.blocked);
        assert!(transformed.sanitized_payload.is_none());
    }

    #[test]
    fn replace_with_id_hash_marker_uses_stable_hash() {
        let payload = json!({"id": "11111111-2222-3333-4444-555555555555"});
        let spans = vec![ResolvedSpan {
            json_pointer: "/id".to_string(),
            start: 0,
            end: 36,
            winning_rule_id: "builtin.pii.person_id_field".to_string(),
            category: DetectionCategory::Pii,
            effective_action: PolicyAction::Replace,
            priority: 1,
            replacement_template: Some("[ID_HASH]".to_string()),
            suppressed_rule_ids: Vec::new(),
        }];

        let transformed = apply_transforms(&payload, &spans, PolicyAction::Redact, 4, false, None);
        let actual = transformed
            .sanitized_payload
            .as_ref()
            .and_then(|value| value.get("id"))
            .and_then(|value| value.as_str())
            .expect("id should be present");
        assert_eq!(actual, "[ID_HASH:5ff56bf05c1d58f9]");
    }

    #[test]
    fn reversible_template_emits_token_and_records_fragment() {
        use crate::rehydrate::{RehydrationMap, TokenDeriver, REVERSIBLE_TEMPLATE};

        let deriver = TokenDeriver::new(b"test-key");
        let mut map = RehydrationMap::new();
        let payload = json!({"pkg": "use acme-corp-utils::init"});
        let spans = vec![ResolvedSpan {
            json_pointer: "/pkg".to_string(),
            start: 4,
            end: 13,
            winning_rule_id: "custom.org".to_string(),
            category: DetectionCategory::CorporateMarkers,
            effective_action: PolicyAction::Replace,
            priority: 1,
            replacement_template: Some(REVERSIBLE_TEMPLATE.to_string()),
            suppressed_rule_ids: Vec::new(),
        }];

        let transformed = apply_transforms(
            &payload,
            &spans,
            PolicyAction::Replace,
            4,
            false,
            Some(RehydrationContext { deriver: &deriver, map: &mut map, substitutions: &[] }),
        );

        let text = transformed
            .sanitized_payload
            .as_ref()
            .and_then(|value| value.get("pkg"))
            .and_then(|value| value.as_str())
            .expect("pkg should exist");
        assert!(!text.contains("acme-corp"));
        assert!(text.contains("__PKV_"));
        assert_eq!(map.spans_total(), 1);
        assert!(transformed
            .transform_metadata
            .iter()
            .any(|marker| marker == "reversible_tokenization"));
    }

    #[test]
    fn reversible_template_without_context_uses_pkv_placeholder() {
        use crate::rehydrate::REVERSIBLE_TEMPLATE;

        let payload = json!({"pkg": "acme-corp"});
        let spans = vec![ResolvedSpan {
            json_pointer: "/pkg".to_string(),
            start: 0,
            end: 9,
            winning_rule_id: "custom.org".to_string(),
            category: DetectionCategory::CorporateMarkers,
            effective_action: PolicyAction::Replace,
            priority: 1,
            replacement_template: Some(REVERSIBLE_TEMPLATE.to_string()),
            suppressed_rule_ids: Vec::new(),
        }];

        let transformed = apply_transforms(&payload, &spans, PolicyAction::Replace, 4, false, None);

        let text = transformed
            .sanitized_payload
            .as_ref()
            .and_then(|value| value.get("pkg"))
            .and_then(|value| value.as_str())
            .expect("pkg should exist");
        assert_eq!(text, "[PKV_TOKEN]");
    }

    #[test]
    fn reversible_template_renders_by_map_and_execution_context() {
        use crate::rehydrate::{RehydrationMap, TokenDeriver, REVERSIBLE_TEMPLATE};

        let fragment = "acme-corp";
        let payload = json!({"pkg": fragment});
        let spans = vec![ResolvedSpan {
            json_pointer: "/pkg".to_string(),
            start: 0,
            end: fragment.len(),
            winning_rule_id: "custom.org".to_string(),
            category: DetectionCategory::CorporateMarkers,
            effective_action: PolicyAction::Replace,
            priority: 1,
            replacement_template: Some(REVERSIBLE_TEMPLATE.to_string()),
            suppressed_rule_ids: Vec::new(),
        }];

        // Input path: a request-scoped map mints a restorable token.
        let deriver = TokenDeriver::new(b"test-key");
        let mut map = RehydrationMap::new();
        let minted = apply_transforms(
            &payload,
            &spans,
            PolicyAction::Replace,
            4,
            false,
            Some(RehydrationContext { deriver: &deriver, map: &mut map, substitutions: &[] }),
        );
        let minted_text = minted.sanitized_payload.as_ref().expect("payload transformed")["pkg"]
            .as_str()
            .expect("string leaf")
            .to_string();
        assert!(minted_text.starts_with("__PKV_"), "minted: {minted_text}");
        assert_eq!(minted.transformed_fields_count, 1);
        assert!(minted
            .transform_metadata
            .iter()
            .any(|marker| marker == "reversible_tokenization"));

        // Output path without a map: the unminted fragment stays verbatim and
        // the metadata reports a pass-through, not a mutation.
        let verbatim =
            apply_transforms(&payload, &spans, PolicyAction::Replace, 4, true, None);
        assert_eq!(verbatim.sanitized_payload.as_ref(), Some(&payload));
        assert_eq!(verbatim.transformed_fields_count, 0);
        assert_eq!(verbatim.transform_metadata, vec!["pass_through".to_string()]);

        // Dry-run: the marker stays visible for operators.
        let placeholder =
            apply_transforms(&payload, &spans, PolicyAction::Replace, 4, false, None);
        let placeholder_text = placeholder.sanitized_payload.as_ref().expect("payload")["pkg"]
            .as_str()
            .expect("string leaf");
        assert_eq!(placeholder_text, "[PKV_TOKEN]");
        assert_eq!(placeholder.transformed_fields_count, 1);
    }

    #[test]
    fn leaves_base64_data_uri_untouched_even_with_span() {
        let data_uri = "data:image/png;base64,AAAAsbereUeoAAA=";
        let payload = json!({"image_url": {"url": data_uri}});
        let start = data_uri.find("sber").expect("fixture must contain the match");
        let spans = vec![ResolvedSpan {
            json_pointer: "/image_url/url".to_string(),
            start,
            end: start + 4,
            winning_rule_id: "custom.sber_marker".to_string(),
            category: DetectionCategory::CorporateMarkers,
            effective_action: PolicyAction::Replace,
            priority: 1,
            replacement_template: None,
            suppressed_rule_ids: Vec::new(),
        }];

        let transformed = apply_transforms(&payload, &spans, PolicyAction::Replace, 4, false, None);

        assert_eq!(transformed.sanitized_payload.as_ref(), Some(&payload));
        assert_eq!(transformed.transformed_fields_count, 0);
    }
}
