//! Native structural baseline and argument slot tests.

use serde_json::{json, Value};

use super::structure::{ArgumentSlots, NativeShapeError, StructuralFields};

fn function_call_arguments() -> Value {
    json!({
        "quoted": "he said \"hello\"",
        "unicode": "café — 安全",
        "array": ["secret-value", 7, true, null, {"nested": "secret-value"}],
        "number": 42,
        "flag": false,
        "role": "user",
    })
}

fn native_request_with_arguments(arguments: String) -> Value {
    json!({
        "model": "gpt-5.4",
        "input": [
            {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "hello"}]
            },
            {
                "type": "function_call",
                "call_id": "call-1",
                "name": "lookup",
                "arguments": arguments
            },
            {
                "type": "function_call_output",
                "call_id": "call-1",
                "output": "{\"not\":\"executable\"}"
            },
            {
                "type": "custom_tool_call",
                "call_id": "call-2",
                "name": "patch",
                "input": "{\"free\":\"form\"}"
            }
        ],
        "tools": [{
            "type": "function",
            "name": "lookup",
            "description": "schema",
            "parameters": {
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "example {\"type\":\"function_call\",\"arguments\":\"{}\"}"
                    }
                }
            }
        }]
    })
}

#[test]
fn codex_structure_decodes_and_encodes_argument_slots() {
    let original = function_call_arguments();
    let mut payload = native_request_with_arguments(original.to_string());
    let slots = ArgumentSlots::decode(&mut payload).expect("valid argument JSON should decode");

    assert_eq!(payload["input"][1]["arguments"], original);
    assert!(payload["input"][1]["arguments"].is_object());
    assert!(payload["input"][2]["output"].is_string());
    assert!(payload["input"][3]["input"].is_string());
    assert!(payload["tools"][0]["parameters"]["properties"]["name"]["description"].is_string());

    payload["input"][1]["arguments"]["array"][0] = json!("[REDACTED]");
    payload["input"][1]["arguments"]["quoted"] = json!("he said \"[REDACTED]\"");

    slots.encode(&mut payload).expect("decoded slots should re-encode");
    let encoded = payload["input"][1]["arguments"]
        .as_str()
        .expect("encoded arguments must be a JSON string");
    let reparsed: Value = serde_json::from_str(encoded).expect("encoded arguments must be valid JSON");

    assert_eq!(reparsed["array"][0], "[REDACTED]");
    assert_eq!(reparsed["quoted"], "he said \"[REDACTED]\"");
    assert_eq!(reparsed["unicode"], "café — 安全");
    assert_eq!(reparsed["array"][1], 7);
    assert_eq!(reparsed["array"][2], true);
    assert_eq!(reparsed["array"][3], Value::Null);
    assert_eq!(reparsed["array"][4]["nested"], "secret-value");
    assert_eq!(reparsed["number"], 42);
    assert_eq!(reparsed["flag"], false);
    assert_eq!(reparsed["role"], "user");
    let keys: Vec<&String> = reparsed.as_object().expect("object").keys().collect();
    assert_eq!(
        keys,
        original.as_object().expect("object").keys().collect::<Vec<_>>()
    );
    assert_eq!(payload["input"][2]["output"], "{\"not\":\"executable\"}");
    assert_eq!(payload["input"][3]["input"], "{\"free\":\"form\"}");
}

#[test]
fn codex_structure_decodes_nested_response_locations() {
    let arguments = "{\"query\":\"café\"}";
    let mut payloads = [
        json!({
            "type": "function_call",
            "id": "fc_root",
            "call_id": "call_root",
            "name": "lookup",
            "arguments": arguments
        }),
        json!({
            "type": "response.function_call_arguments.done",
            "item_id": "fc_1",
            "output_index": 0,
            "arguments": arguments
        }),
        json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "type": "function_call",
                "id": "fc_1",
                "call_id": "call_1",
                "name": "lookup",
                "arguments": arguments
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_1",
                "status": "completed",
                "output": [{
                    "type": "function_call",
                    "id": "fc_1",
                    "call_id": "call_1",
                    "name": "lookup",
                    "arguments": arguments
                }]
            }
        }),
    ];

    for payload in &mut payloads {
        let slots = ArgumentSlots::decode(payload).expect("nested arguments should decode");
        let decoded = match payload.get("item").and_then(Value::as_object) {
            Some(_) => &payload["item"]["arguments"],
            None if payload.get("response").is_some() => {
                &payload["response"]["output"][0]["arguments"]
            }
            None => &payload["arguments"],
        };
        assert_eq!(decoded, &json!({"query": "café"}));
        slots.encode(payload).expect("nested slots should encode");
        let encoded = match payload.get("item").and_then(Value::as_object) {
            Some(_) => &payload["item"]["arguments"],
            None if payload.get("response").is_some() => {
                &payload["response"]["output"][0]["arguments"]
            }
            None => &payload["arguments"],
        };
        assert!(encoded.as_str().is_some());
        let reparsed: Value = serde_json::from_str(encoded.as_str().expect("string")).expect("json");
        assert_eq!(reparsed, json!({"query": "café"}));
    }
}

#[test]
fn codex_structure_rejects_malformed_arguments_without_excerpts() {
    let sentinel = "do-not-echo-this-excerpt";
    let mut malformed = native_request_with_arguments(format!("{{broken {sentinel}"));
    let error = ArgumentSlots::decode(&mut malformed).expect_err("malformed JSON must fail");
    assert_eq!(error, NativeShapeError::MalformedArgumentJson);
    assert!(!error.to_string().contains(sentinel));
    assert!(!format!("{error:?}").contains(sentinel));

    let mut non_string = native_request_with_arguments(String::new());
    non_string["input"][1]["arguments"] = json!({"already": "decoded"});
    let error = ArgumentSlots::decode(&mut non_string).expect_err("non-string must fail");
    assert_eq!(error, NativeShapeError::ArgumentsNotString);

    let mut missing = native_request_with_arguments("{\"ok\":true}".to_string());
    let slots = ArgumentSlots::decode(&mut missing).expect("valid JSON should decode");
    missing["input"].as_array_mut().expect("array").remove(1);
    let error = slots.encode(&mut missing).expect_err("missing slot must fail");
    assert_eq!(error, NativeShapeError::MissingArgumentSlot);
}

#[test]
fn codex_structure_protects_part_and_summary_types() {
    let event = json!({
        "type": "response.content_part.done",
        "item_id": "msg_1",
        "output_index": 0,
        "content_index": 0,
        "part": {"type": "output_text", "text": "hello"}
    });
    let baseline = StructuralFields::capture(&event);
    let mut changed = event.clone();
    changed["part"]["text"] = json!("changed text");
    assert!(baseline.unchanged(&changed), "part text is not structural");
    let mut changed = event;
    changed["part"]["type"] = json!("refusal");
    assert!(!baseline.unchanged(&changed), "part type must stay unchanged");

    let response = json!({
        "type": "response.completed",
        "response": {
            "id": "resp_1",
            "status": "completed",
            "output": [{
                "id": "rs_1",
                "type": "reasoning",
                "summary": [{"type": "summary_text", "text": "think"}]
            }]
        }
    });
    let baseline = StructuralFields::capture(&response);
    let mut changed = response.clone();
    changed["response"]["output"][0]["summary"][0]["text"] = json!("other text");
    assert!(baseline.unchanged(&changed), "summary text is not structural");
    let mut changed = response;
    changed["response"]["output"][0]["summary"][0]["type"] = json!("output_text");
    assert!(!baseline.unchanged(&changed), "summary type must stay unchanged");
}

#[test]
fn codex_structure_covers_custom_tool_calls_and_namespace_tools() {
    let event = json!({
        "type": "response.output_item.done",
        "output_index": 0,
        "item": {
            "type": "custom_tool_call",
            "id": "ctc_1",
            "call_id": "call_1",
            "name": "exec",
            "input": "const r = 1;"
        },
        "response": {
            "id": "resp_1",
            "status": "completed",
            "output": [{
                "type": "custom_tool_call",
                "id": "ctc_1",
                "call_id": "call_1",
                "name": "exec",
                "input": "const r = 1;"
            }]
        }
    });
    let baseline = StructuralFields::capture(&event);
    for mutate in [
        |value: &mut Value| value["item"]["input"] = json!("changed freeform"),
        |value: &mut Value| value["response"]["output"][0]["input"] = json!("changed"),
    ] {
        let mut candidate = event.clone();
        mutate(&mut candidate);
        assert!(baseline.unchanged(&candidate), "custom tool input is not structural");
    }
    let protected = baseline.protected_pointers();
    assert!(protected.contains(&"/item/type".to_string()));
    assert!(protected.contains(&"/item/id".to_string()));
    assert!(protected.contains(&"/item/call_id".to_string()));
    assert!(protected.contains(&"/item/name".to_string()));
    assert!(!protected.iter().any(|pointer| pointer.ends_with("/input")));
    let mutations: Vec<Box<dyn Fn(&mut Value)>> = vec![
        Box::new(|value| value["item"]["type"] = json!("function_call")),
        Box::new(|value| value["item"]["id"] = json!("ctc_2")),
        Box::new(|value| value["item"]["call_id"] = json!("call_2")),
        Box::new(|value| value["item"]["name"] = json!("other")),
        Box::new(|value| value["response"]["output"][0]["type"] = json!("message")),
        Box::new(|value| value["response"]["output"][0]["call_id"] = json!("call_2")),
        Box::new(|value| value["response"]["output"][0]["name"] = json!("other")),
    ];
    for mutate in mutations {
        let mut candidate = event.clone();
        mutate(&mut candidate);
        assert!(!baseline.unchanged(&candidate), "custom item protocol field mutation must fail");
    }

    let mut request = json!({
        "model": "gpt-5.4",
        "input": [
            {
                "type": "custom_tool_call",
                "id": "ctc_1",
                "call_id": "call_1",
                "name": "exec",
                "input": "not json {freeform"
            },
            {
                "type": "custom_tool_call_output",
                "call_id": "call_1",
                "output": [{"type": "input_text", "text": "result"}]
            },
            {
                "type": "additional_tools",
                "role": "developer",
                "tools": [{
                    "type": "namespace",
                    "name": "functions",
                    "description": "namespace description",
                    "tools": [{
                        "type": "function",
                        "name": "wait",
                        "description": "wait description",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "cell_id": {
                                    "type": "string",
                                    "description": "cell id",
                                    "example": "{\"type\":\"function_call\",\"arguments\":\"{}\"}"
                                }
                            }
                        }
                    }]
                }]
            }
        ],
        "tools": [{
            "type": "namespace",
            "name": "clock",
            "description": "clock description",
            "tools": [{
                "type": "function",
                "name": "now",
                "parameters": {"type": "object"}
            }]
        }]
    });
    let slots = ArgumentSlots::decode(&mut request).expect("freeform custom input is not decoded");
    let baseline = StructuralFields::capture(&request);
    request["input"][0]["input"] = json!("changed freeform");
    request["input"][1]["output"][0]["text"] = json!("changed result");
    request["input"][2]["tools"][0]["description"] = json!("changed description");
    request["input"][2]["tools"][0]["tools"][0]["parameters"]["properties"]["cell_id"]
        ["description"] = json!("changed schema description");
    request["tools"][0]["description"] = json!("changed clock");
    assert!(baseline.unchanged(&request), "payload strings are not structural");
    for (path, replacement) in [
        ("input[0].type", json!("function_call")),
        ("input[0].call_id", json!("call_2")),
        ("input[0].name", json!("other")),
        ("input[2].tools[0].name", json!("other")),
        ("input[2].tools[0].tools[0].name", json!("other")),
        ("input[2].tools[0].tools[0].type", json!("custom")),
        ("tools[0].name", json!("other")),
        ("tools[0].tools[0].name", json!("other")),
    ] {
        let mut candidate = request.clone();
        let mut current = &mut candidate;
        for segment in path.split('.') {
            if let Some(index) = segment.strip_prefix("input[").and_then(|rest| rest.strip_suffix(']')) {
                current = &mut current["input"][index.parse::<usize>().expect("index")];
            } else if let Some(index) = segment.strip_prefix("tools[").and_then(|rest| rest.strip_suffix(']')) {
                current = &mut current["tools"][index.parse::<usize>().expect("index")];
            } else {
                current = &mut current[segment];
            }
        }
        *current = replacement;
        assert!(!baseline.unchanged(&candidate), "path {path} must stay structural");
    }
    slots.encode(&mut request).expect("slots encode");
    assert_eq!(request["input"][0]["input"], "changed freeform");
    assert_eq!(request["input"][1]["output"][0]["text"], "changed result");
}

#[test]
fn codex_structure_protects_protocol_fields_only() {
    let arguments = json!({
        "role": "user",
        "type": "message",
        "name": "lookup",
        "call_id": "call-1",
        "id": "fc_1",
        "model": "gpt-5.4",
        "tool_choice": "auto",
        "nested": {"status": "completed"}
    });
    let mut payload = json!({
        "model": "gpt-5.4",
        "tool_choice": {"type": "function", "name": "lookup"},
        "previous_response_id": "resp_prev",
        "input": [
            {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "hello"}]
            },
            {
                "type": "function_call",
                "id": "fc_1",
                "call_id": "call-1",
                "name": "lookup",
                "arguments": arguments.to_string()
            }
        ],
        "tools": [{"type": "function", "name": "lookup", "description": "d"}]
    });
    let slots = ArgumentSlots::decode(&mut payload).expect("valid arguments should decode");
    let baseline = StructuralFields::capture(&payload);

    payload["input"][1]["arguments"]["role"] = json!("assistant");
    payload["input"][1]["arguments"]["type"] = json!("other");
    payload["input"][1]["arguments"]["name"] = json!("renamed");
    payload["input"][1]["arguments"]["call_id"] = json!("call-changed");
    payload["input"][1]["arguments"]["id"] = json!("fc_changed");
    payload["input"][1]["arguments"]["model"] = json!("other-model");
    payload["input"][1]["arguments"]["tool_choice"] = json!("none");
    payload["input"][1]["arguments"]["nested"]["status"] = json!("failed");
    assert!(baseline.unchanged(&payload));
    slots.encode(&mut payload).expect("slots should encode");

    let mutations: Vec<Box<dyn Fn(&mut Value)>> = vec![
        Box::new(|payload| payload["model"] = json!("gpt-5.5")),
        Box::new(|payload| payload["tool_choice"]["name"] = json!("other")),
        Box::new(|payload| payload["previous_response_id"] = json!("resp_other")),
        Box::new(|payload| payload["input"][0]["role"] = json!("assistant")),
        Box::new(|payload| payload["input"][0]["content"][0]["type"] = json!("output_text")),
        Box::new(|payload| payload["input"][1]["type"] = json!("custom_tool_call")),
        Box::new(|payload| payload["input"][1]["call_id"] = json!("call-2")),
        Box::new(|payload| payload["input"][1]["name"] = json!("other")),
        Box::new(|payload| payload["tools"][0]["name"] = json!("other")),
        Box::new(|payload| payload["tools"][0]["type"] = json!("custom")),
    ];
    for mutate in mutations {
        let mut candidate = payload.clone();
        let baseline_candidate = StructuralFields::capture(&payload);
        mutate(&mut candidate);
        assert!(
            !baseline_candidate.unchanged(&candidate),
            "mutating a protocol field must be detected"
        );
    }

    let event = json!({
        "type": "response.output_item.done",
        "output_index": 0,
        "item": {
            "type": "function_call",
            "id": "fc_1",
            "call_id": "call-1",
            "name": "lookup",
            "arguments": "{\"name\":\"free\"}"
        },
        "response": {
            "id": "resp_1",
            "status": "completed",
            "output": [{
                "type": "function_call",
                "id": "fc_1",
                "call_id": "call-1",
                "name": "lookup",
                "arguments": "{\"name\":\"free\"}"
            }]
        }
    });
    let baseline = StructuralFields::capture(&event);
    let mut changed = event.clone();
    changed["output_index"] = json!(1);
    assert!(!baseline.unchanged(&changed));
    let mut changed = event.clone();
    changed["item"]["id"] = json!("fc_2");
    assert!(!baseline.unchanged(&changed));
    let mut changed = event.clone();
    changed["response"]["output"][0]["name"] = json!("other");
    assert!(!baseline.unchanged(&changed));
    let mut safe = event;
    safe["item"]["arguments"] = json!("{\"name\":\"changed-free-content\"}");
    assert!(baseline.unchanged(&safe));
}
