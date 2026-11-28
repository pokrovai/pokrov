use pokrov_config::model::GuardCarrier;
use serde_json::Value;

use crate::{errors::LLMProxyError, types::LLMRequestEnvelope};

/// Result of translating a Responses request into the chat-completions shape.
#[derive(Debug)]
pub(crate) struct ResponsesNormalization {
    pub(crate) payload: Value,
    /// True when a nonempty root `instructions` string became the leading message.
    pub(crate) synthesized_instruction: bool,
}

/// Maps a Responses request to the chat-completions shape without exposing
/// the internal instruction provenance to callers.
pub fn normalize_responses_payload(
    request_id: &str,
    payload: Value,
) -> Result<Value, LLMProxyError> {
    Ok(normalize_responses_with_provenance(request_id, payload)?.payload)
}

pub(crate) fn normalize_responses_with_provenance(
    request_id: &str,
    payload: Value,
) -> Result<ResponsesNormalization, LLMProxyError> {
    let object = payload.as_object().ok_or_else(|| {
        LLMProxyError::invalid_request(request_id, "request body must be a JSON object")
    })?;

    let model = object
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            LLMProxyError::invalid_request(request_id, "field 'model' must be a non-empty string")
        })?;
    let stream = object.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let input = object
        .get("input")
        .ok_or_else(|| LLMProxyError::invalid_request(request_id, "field 'input' is required"))?;

    // Validate the root instruction type before translating `input` so a
    // malformed instruction is reported as such even when both fields are bad.
    let instruction = match object.get("instructions") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.is_empty() => None,
        Some(Value::String(text)) => Some(serde_json::json!({
            "role": "system",
            "content": text,
        })),
        Some(_) => {
            return Err(LLMProxyError::invalid_request(
                request_id,
                "field 'instructions' must be a string or null",
            ));
        }
    };

    let mut messages = normalize_responses_input(request_id, input)?;
    let synthesized_instruction = instruction.is_some();
    if let Some(instruction) = instruction {
        messages.insert(0, instruction);
    }

    let mut mapped = serde_json::Map::from_iter([
        ("model".to_string(), Value::String(model.to_string())),
        ("stream".to_string(), Value::Bool(stream)),
        ("messages".to_string(), Value::Array(messages)),
    ]);

    if let Some(metadata) = object.get("metadata").and_then(Value::as_object) {
        mapped.insert("metadata".to_string(), Value::Object(metadata.clone()));
    }

    Ok(ResponsesNormalization {
        payload: Value::Object(mapped),
        synthesized_instruction,
    })
}

fn normalize_responses_input(request_id: &str, input: &Value) -> Result<Vec<Value>, LLMProxyError> {
    match input {
        Value::String(text) => Ok(vec![serde_json::json!({
            "role": "user",
            "content": text,
        })]),
        Value::Object(message) => {
            normalize_responses_message_object(request_id, message).map(|item| vec![item])
        }
        Value::Array(items) => {
            if items.is_empty() {
                return Err(LLMProxyError::invalid_request(
                    request_id,
                    "field 'input' must contain at least one item",
                ));
            }

            items
                .iter()
                .enumerate()
                .map(|(idx, item)| match item {
                    Value::String(text) => Ok(serde_json::json!({
                        "role": "user",
                        "content": text,
                    })),
                    Value::Object(message) => {
                        normalize_responses_message_object(request_id, message)
                    }
                    _ => Err(LLMProxyError::invalid_request(
                        request_id,
                        format!("input[{idx}] is not supported in minimal responses subset"),
                    )),
                })
                .collect()
        }
        _ => Err(LLMProxyError::invalid_request(
            request_id,
            "field 'input' is not supported in minimal responses subset",
        )),
    }
}

fn normalize_responses_message_object(
    request_id: &str,
    message: &serde_json::Map<String, Value>,
) -> Result<Value, LLMProxyError> {
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            LLMProxyError::invalid_request(request_id, "input message requires non-empty 'role'")
        })?;
    let content = message.get("content").ok_or_else(|| {
        LLMProxyError::invalid_request(request_id, "input message requires 'content'")
    })?;

    match content {
        Value::String(_) | Value::Array(_) => {}
        _ => {
            return Err(LLMProxyError::invalid_request(
                request_id,
                "input message 'content' must be a string or array",
            ));
        }
    }

    Ok(serde_json::json!({
        "role": role,
        "content": content,
    }))
}

/// Selects the wire role for the internally synthesized Responses instruction.
///
/// The resolved carrier decides the baseline before policy evaluates the
/// envelope. Only the provenance-marked leading message in the canonical
/// `system` role is eligible: an explicit client role is never remapped, and a
/// role changed by policy is never repaired afterwards.
pub(crate) fn materialize_synthesized_instruction_role(
    envelope: &mut LLMRequestEnvelope,
    guard_carrier: GuardCarrier,
    synthesized_instruction: bool,
) {
    if !synthesized_instruction {
        return;
    }

    let baseline_role = guard_carrier.instruction_role();
    if baseline_role == "system" {
        return;
    }

    let Some(first_message) = envelope
        .original_payload
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .and_then(|messages| messages.first_mut())
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    if first_message.get("role").and_then(Value::as_str) != Some("system") {
        return;
    }
    first_message.insert("role".to_string(), Value::String(baseline_role.to_string()));

    // Keep the normalized envelope consistent with the policy input copy.
    if let Some(message) = envelope.messages.first_mut() {
        if message.role == "system" {
            message.role = baseline_role.to_string();
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::normalize_responses_with_provenance;

    #[test]
    fn prepends_a_nonempty_instruction_once_without_a_wire_field() {
        let normalized = normalize_responses_with_provenance(
            "req-1",
            json!({
                "model": "gpt-4o-mini",
                "input": "hello",
                "instructions": "  keep bytes  ",
            }),
        )
        .expect("request should normalize");

        assert!(normalized.synthesized_instruction);
        assert_eq!(normalized.payload["messages"][0]["role"], "system");
        assert_eq!(normalized.payload["messages"][0]["content"], "  keep bytes  ");
        assert_eq!(normalized.payload["messages"][1]["role"], "user");
        assert!(normalized.payload.get("instructions").is_none());
    }

    #[test]
    fn absent_null_and_empty_instructions_add_no_message() {
        for payload in [
            json!({"model": "gpt-4o-mini", "input": "hello"}),
            json!({"model": "gpt-4o-mini", "input": "hello", "instructions": null}),
            json!({"model": "gpt-4o-mini", "input": "hello", "instructions": ""}),
        ] {
            let normalized = normalize_responses_with_provenance("req-1", payload)
                .expect("request should normalize");
            assert!(!normalized.synthesized_instruction);
            assert_eq!(normalized.payload["messages"].as_array().map(Vec::len), Some(1));
        }
    }

    #[test]
    fn invalid_instruction_types_and_input_keep_their_error_markers() {
        let error = normalize_responses_with_provenance(
            "req-1",
            json!({"model": "gpt-4o-mini", "input": "hello", "instructions": 42}),
        )
        .expect_err("non-string instructions must fail");
        assert_eq!(error.code().as_str(), "invalid_request");
        assert!(!error.to_string().contains("minimal responses subset"));

        let error = normalize_responses_with_provenance(
            "req-1",
            json!({"model": "gpt-4o-mini", "input": [42], "instructions": "hello"}),
        )
        .expect_err("unsupported input must fail independently");
        assert!(error.to_string().contains("minimal responses subset"));
    }
}
