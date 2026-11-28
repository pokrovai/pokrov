//! In-place composition of approved prompt guards into sanitized payloads.
//!
//! Composition runs once, after input policy and routing checks, on the owned
//! sanitized chat payload. Multi-message carriers prepend one pre-rendered
//! guard message. Single-slot carriers first prove the whole sanitized role
//! sequence is canonical and byte-identical to the pre-policy baseline, so an
//! incompatible shape dispatches the unchanged sanitized baseline. Static
//! framing comes from the compiled plan; only merged leading content is
//! rendered per request.

use pokrov_config::model::GuardCarrier;
use serde_json::Value;

use crate::{
    guards::{
        CompiledGuardPlan, GuardOmissionReason, GuardPlacement, RESERVED_FRAMING_PREFIX,
    },
    types::ALLOWED_ROLES,
};

/// Composes approved guards into `payload` and reports the immutable placement.
///
/// `baseline` is the normalized pre-policy wire payload. A single-slot merge
/// requires every sanitized role to equal its canonical spelling and the
/// baseline role at the same index; the comparison never copies client content.
pub(crate) fn compose_chat_guards(
    payload: &mut Value,
    carrier: GuardCarrier,
    plan: &CompiledGuardPlan,
    baseline: &Value,
) -> GuardPlacement {
    match carrier {
        GuardCarrier::None => GuardPlacement::Omitted(GuardOmissionReason::UnsupportedCarrier),
        GuardCarrier::System | GuardCarrier::Developer => {
            insert_guard_message(payload, carrier.instruction_role(), plan.inserted_block())
        }
        GuardCarrier::SingleSystem | GuardCarrier::SingleDeveloper => {
            compose_single_slot(payload, carrier, plan, baseline)
        }
    }
}

/// Prepends one guard message without inspecting client message content.
fn insert_guard_message(payload: &mut Value, role: &str, block: &str) -> GuardPlacement {
    let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) else {
        return omitted_shape();
    };
    messages.insert(0, guard_message(role, block));
    GuardPlacement::InsertedLeading
}

/// Validates every single-slot precondition before mutating the payload.
fn compose_single_slot(
    payload: &mut Value,
    carrier: GuardCarrier,
    plan: &CompiledGuardPlan,
    baseline: &Value,
) -> GuardPlacement {
    let Some(messages) = payload.get("messages").and_then(Value::as_array) else {
        return omitted_shape();
    };
    let Some(baseline_messages) = baseline.get("messages").and_then(Value::as_array) else {
        return omitted_shape();
    };
    if messages.len() != baseline_messages.len() {
        return omitted_shape();
    }

    let carrier_role = carrier.instruction_role();
    let mut leading_instruction = false;
    for (index, message) in messages.iter().enumerate() {
        let Some(raw_role) = message.get("role").and_then(Value::as_str) else {
            return omitted_shape();
        };
        let Some(role) = canonical_role(raw_role) else {
            return omitted_shape();
        };
        let Some(baseline_role) =
            baseline_messages[index].get("role").and_then(Value::as_str)
        else {
            return omitted_shape();
        };
        if raw_role != role || raw_role != baseline_role {
            return omitted_shape();
        }

        let instruction = role == "system" || role == "developer";
        if index == 0 {
            if instruction && raw_role != carrier_role {
                return omitted_shape();
            }
            leading_instruction = instruction;
        } else if instruction {
            return omitted_shape();
        }
    }

    if !leading_instruction {
        return insert_guard_message(payload, carrier_role, plan.inserted_block());
    }

    merge_leading_instruction(payload, plan)
}

/// Replaces only the eligible leading instruction content with fixed framing.
fn merge_leading_instruction(payload: &mut Value, plan: &CompiledGuardPlan) -> GuardPlacement {
    let Some(message) = payload
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .and_then(|messages| messages.first_mut())
        .and_then(Value::as_object_mut)
    else {
        return omitted_shape();
    };

    // Extra leading keys would be silently reinterpreted by a merge, so only
    // the exact instruction shape is eligible.
    if message.len() != 2
        || !message.contains_key("role")
        || !message.contains_key("content")
    {
        return omitted_shape();
    }
    let Some(client) = message.get("content").and_then(Value::as_str) else {
        return omitted_shape();
    };
    if client.contains(RESERVED_FRAMING_PREFIX) {
        return omitted_shape();
    }

    let client_first_section = plan.client_first_section();
    let mut capacity = plan.merge_prefix().len() + 1 + client.len();
    if let Some(section) = client_first_section {
        capacity += 1 + section.len();
    }
    let mut merged = String::with_capacity(capacity);
    merged.push_str(plan.merge_prefix());
    merged.push('\n');
    merged.push_str(client);
    if let Some(section) = client_first_section {
        merged.push('\n');
        merged.push_str(section);
    }

    let Some(content) = payload
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .and_then(|messages| messages.first_mut())
        .and_then(Value::as_object_mut)
        .and_then(|message| message.get_mut("content"))
    else {
        return omitted_shape();
    };
    *content = Value::String(merged);
    GuardPlacement::MergedLeading
}

fn guard_message(role: &str, content: &str) -> Value {
    let mut message = serde_json::Map::with_capacity(2);
    message.insert("role".to_string(), Value::String(role.to_string()));
    message.insert("content".to_string(), Value::String(content.to_string()));
    Value::Object(message)
}

/// Classifies a role after trimming but requires the raw bytes to stay exact.
fn canonical_role(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    ALLOWED_ROLES.iter().copied().find(|role| *role == trimmed)
}

fn omitted_shape() -> GuardPlacement {
    GuardPlacement::Omitted(GuardOmissionReason::IncompatibleClientShape)
}

#[cfg(test)]
mod tests {
    use pokrov_config::model::{GuardCarrier, GuardPrecedence};
    use serde_json::{json, Value};

    use super::{compose_chat_guards, GuardPlacement};
    use crate::guards::{CompiledGuard, CompiledGuardPlan, GuardOmissionReason};

    fn plan() -> CompiledGuardPlan {
        CompiledGuardPlan::new(vec![
            CompiledGuard {
                id: "operator".to_string(),
                precedence: GuardPrecedence::OperatorFirst,
                text: "operator body".to_string(),
            },
            CompiledGuard {
                id: "client".to_string(),
                precedence: GuardPrecedence::ClientFirst,
                text: "client body".to_string(),
            },
        ])
        .expect("guard selection should compile")
    }

    fn payload(messages: Value) -> Value {
        json!({"model": "test-model", "messages": messages})
    }

    fn omitted() -> GuardPlacement {
        GuardPlacement::Omitted(GuardOmissionReason::IncompatibleClientShape)
    }

    fn assert_incompatible(
        carrier: GuardCarrier,
        plan: &CompiledGuardPlan,
        baseline: &Value,
        sanitized: &Value,
    ) {
        let mut payload = sanitized.clone();
        assert_eq!(
            compose_chat_guards(&mut payload, carrier, plan, baseline),
            omitted(),
            "expected an incompatible client shape"
        );
        assert_eq!(&payload, sanitized, "an omission must not mutate the sanitized baseline");
    }

    fn content_ptr(payload: &Value, expected: &str) -> *const u8 {
        payload["messages"]
            .as_array()
            .expect("messages array")
            .iter()
            .filter_map(|message| message["content"].as_str())
            .find(|content| *content == expected)
            .expect("expected content string")
            .as_ptr()
    }

    fn string_ptr(value: &Value) -> *const u8 {
        value.as_str().expect("expected string leaf").as_ptr()
    }

    #[test]
    fn prompt_guard_single_slot_requires_unchanged_canonical_roles() {
        let plan = plan();
        let user = json!({"role": "user", "content": "hello"});
        let instruction = json!({"role": "system", "content": "leading client instruction"});

        let insertion_baseline = payload(json!([
            {"role": "user", "content": "hello"},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "call_1"}]},
            {"role": "tool", "content": "result", "tool_call_id": "call_1"}
        ]));
        let mut inserted = insertion_baseline.clone();
        assert_eq!(
            compose_chat_guards(&mut inserted, GuardCarrier::SingleSystem, &plan, &insertion_baseline),
            GuardPlacement::InsertedLeading
        );
        assert_eq!(
            inserted["messages"][0],
            json!({"role": "system", "content": plan.inserted_block()})
        );
        assert_eq!(inserted["messages"].as_array().map(Vec::len), Some(4));
        assert_eq!(
            inserted["messages"].as_array().expect("messages")[1..],
            insertion_baseline["messages"].as_array().expect("messages")[..]
        );

        let merge_baseline = payload(json!([
            {"role": "system", "content": "leading client instruction"},
            {"role": "user", "content": [{"type": "text", "text": "  spaced  "}]},
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "lookup", "arguments": "{}"}
                }]
            },
            {"role": "tool", "content": "tool result", "tool_call_id": "call_1"}
        ]));
        let mut merged = merge_baseline.clone();
        assert_eq!(
            compose_chat_guards(&mut merged, GuardCarrier::SingleSystem, &plan, &merge_baseline),
            GuardPlacement::MergedLeading
        );
        let expected_content = format!(
            "{}\nleading client instruction\n{}",
            plan.merge_prefix(),
            plan.client_first_section().expect("client-first section")
        );
        assert_eq!(merged["messages"][0]["role"], "system");
        assert_eq!(merged["messages"][0]["content"], expected_content);
        assert_eq!(
            merged["messages"].as_array().expect("messages")[1..],
            merge_baseline["messages"].as_array().expect("messages")[1..]
        );
        assert_eq!(merged["messages"][2]["tool_calls"], merge_baseline["messages"][2]["tool_calls"]);
        assert_eq!(merged["messages"][3]["tool_call_id"], "call_1");

        let later_instruction = payload(json!([
            {"role": "system", "content": "leading"},
            {"role": "user", "content": "hello"},
            {"role": "system", "content": "later instruction"}
        ]));
        assert_incompatible(
            GuardCarrier::SingleSystem,
            &plan,
            &later_instruction,
            &later_instruction,
        );

        let padded_leading = payload(json!([
            {"role": " system", "content": "leading"},
            {"role": "user", "content": "hello"}
        ]));
        assert_incompatible(GuardCarrier::SingleSystem, &plan, &padded_leading, &padded_leading);

        let padded_later = payload(json!([
            {"role": "system", "content": "leading"},
            {"role": " user ", "content": "hello"}
        ]));
        assert_incompatible(GuardCarrier::SingleSystem, &plan, &padded_later, &padded_later);

        let unknown_role = payload(json!([{"role": "wizard", "content": "hello"}]));
        assert_incompatible(GuardCarrier::SingleSystem, &plan, &unknown_role, &unknown_role);

        let missing_role = payload(json!([
            {"role": "system", "content": "leading"},
            {"content": "hello"}
        ]));
        assert_incompatible(GuardCarrier::SingleSystem, &plan, &missing_role, &missing_role);

        let non_string_role = payload(json!([
            {"role": "system", "content": "leading"},
            {"role": 42, "content": "hello"}
        ]));
        assert_incompatible(GuardCarrier::SingleSystem, &plan, &non_string_role, &non_string_role);

        let unchanged_turns = payload(json!([instruction.clone(), user.clone()]));
        let changed_away = payload(json!([
            {"role": "developer", "content": "leading client instruction"},
            user.clone()
        ]));
        assert_incompatible(GuardCarrier::SingleSystem, &plan, &unchanged_turns, &changed_away);
        assert_incompatible(GuardCarrier::SingleDeveloper, &plan, &unchanged_turns, &changed_away);

        let changed_into = payload(json!([{"role": "system", "content": "hello"}]));
        let baseline_user = payload(json!([user.clone()]));
        assert_incompatible(GuardCarrier::SingleSystem, &plan, &baseline_user, &changed_into);

        let changed_to_plain = payload(json!([
            {"role": "user", "content": "leading client instruction"},
            user
        ]));
        assert_incompatible(
            GuardCarrier::SingleSystem,
            &plan,
            &unchanged_turns,
            &changed_to_plain,
        );

        let shorter_baseline = payload(json!([{"role": "user", "content": "hello"}]));
        let longer_sanitized = payload(json!([
            {"role": "system", "content": "leading"},
            {"role": "user", "content": "hello"}
        ]));
        assert_incompatible(
            GuardCarrier::SingleSystem,
            &plan,
            &shorter_baseline,
            &longer_sanitized,
        );

        let developer_baseline = payload(json!([
            {"role": "developer", "content": "leading"},
            {"role": "user", "content": "hello"}
        ]));
        let system_sanitized = payload(json!([
            {"role": "system", "content": "leading"},
            {"role": "user", "content": "hello"}
        ]));
        assert_incompatible(
            GuardCarrier::SingleSystem,
            &plan,
            &developer_baseline,
            &system_sanitized,
        );
        assert_incompatible(
            GuardCarrier::SingleDeveloper,
            &plan,
            &developer_baseline,
            &system_sanitized,
        );

        let structured = payload(json!([
            {"role": "system", "content": [{"type": "text", "text": "leading"}]}
        ]));
        assert_incompatible(GuardCarrier::SingleSystem, &plan, &structured, &structured);

        let extra_keys = payload(json!([
            {"role": "system", "content": "leading", "name": "client"}
        ]));
        assert_incompatible(GuardCarrier::SingleSystem, &plan, &extra_keys, &extra_keys);

        for reserved in [
            "[[PKV-GUARD:start",
            "middle [[PKV-GUARD: copy",
            "end [[PKV-GUARD:",
        ] {
            let collision = payload(json!([{"role": "system", "content": reserved}]));
            assert_incompatible(GuardCarrier::SingleSystem, &plan, &collision, &collision);
        }

        let missing_messages = json!({"model": "test-model"});
        assert_incompatible(
            GuardCarrier::SingleSystem,
            &plan,
            &missing_messages,
            &payload(json!([{"role": "user", "content": "hello"}])),
        );

        let baseline_non_array = json!({"model": "test-model", "messages": "not-an-array"});
        assert_incompatible(
            GuardCarrier::SingleSystem,
            &plan,
            &baseline_non_array,
            &payload(json!([{"role": "user", "content": "hello"}])),
        );

        let baseline_non_string_role =
            json!({"model": "test-model", "messages": [{"role": 7, "content": "hello"}]});
        assert_incompatible(
            GuardCarrier::SingleSystem,
            &plan,
            &baseline_non_string_role,
            &payload(json!([{"role": "user", "content": "hello"}])),
        );
    }

    #[test]
    fn prompt_guard_composition_reuses_owned_payload() {
        let plan = plan();
        let insertion_baseline = payload(json!([
            {"role": "user", "content": "first user content"},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "call_1"}]},
            {"role": "tool", "content": "tool result content", "tool_call_id": "call_1"}
        ]));
        let mut inserted = insertion_baseline.clone();
        let user_pointer = content_ptr(&inserted, "first user content");
        let tool_pointer = content_ptr(&inserted, "tool result content");
        let model_pointer = string_ptr(&inserted["model"]);
        assert_eq!(
            compose_chat_guards(&mut inserted, GuardCarrier::System, &plan, &insertion_baseline),
            GuardPlacement::InsertedLeading
        );
        assert_eq!(content_ptr(&inserted, "first user content"), user_pointer);
        assert_eq!(content_ptr(&inserted, "tool result content"), tool_pointer);
        assert_eq!(string_ptr(&inserted["model"]), model_pointer);
        assert_eq!(inserted["messages"].as_array().map(Vec::len), Some(4));

        let omission_baseline = payload(json!([
            {"role": "system", "content": "leading client content"},
            {"role": "system", "content": "later instruction"},
            {"role": "user", "content": "first user content"}
        ]));
        let mut omitted_payload = omission_baseline.clone();
        let leading_pointer = content_ptr(&omitted_payload, "leading client content");
        let user_pointer = content_ptr(&omitted_payload, "first user content");
        assert_eq!(
            compose_chat_guards(
                &mut omitted_payload,
                GuardCarrier::SingleSystem,
                &plan,
                &omission_baseline
            ),
            omitted()
        );
        assert_eq!(content_ptr(&omitted_payload, "leading client content"), leading_pointer);
        assert_eq!(content_ptr(&omitted_payload, "first user content"), user_pointer);

        let merge_baseline = payload(json!([
            {"role": "system", "content": "leading client content"},
            {"role": "user", "content": "first user content"},
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [{"id": "call_1", "type": "function"}]
            },
            {"role": "tool", "content": "tool result content", "tool_call_id": "call_1"}
        ]));
        let mut merged = merge_baseline.clone();
        let leading_content_pointer = content_ptr(&merged, "leading client content");
        let leading_role_pointer = string_ptr(&merged["messages"][0]["role"]);
        let user_pointer = content_ptr(&merged, "first user content");
        let tool_pointer = content_ptr(&merged, "tool result content");
        let model_pointer = string_ptr(&merged["model"]);
        assert_eq!(
            compose_chat_guards(&mut merged, GuardCarrier::SingleSystem, &plan, &merge_baseline),
            GuardPlacement::MergedLeading
        );
        assert_ne!(
            merged["messages"][0]["content"].as_str().expect("merged content").as_ptr(),
            leading_content_pointer
        );
        assert_eq!(string_ptr(&merged["messages"][0]["role"]), leading_role_pointer);
        assert_eq!(merged["messages"][0]["role"], "system");
        assert_eq!(content_ptr(&merged, "first user content"), user_pointer);
        assert_eq!(content_ptr(&merged, "tool result content"), tool_pointer);
        assert_eq!(string_ptr(&merged["model"]), model_pointer);
        assert_eq!(
            merged["messages"].as_array().expect("messages")[1..],
            merge_baseline["messages"].as_array().expect("messages")[1..]
        );
        assert_eq!(merged["messages"].as_array().map(Vec::len), Some(4));
    }
}
