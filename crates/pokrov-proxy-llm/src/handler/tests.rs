use serde_json::json;

use super::{restore_tool_definitions, wildcard_model_unmodified};

#[test]
fn wildcard_model_comparison_requires_identical_strings() {
    let original = json!({"model": "Zai/GLM-5.4"});
    assert!(wildcard_model_unmodified(&original, &json!({"model": "Zai/GLM-5.4"})));
    assert!(!wildcard_model_unmodified(&original, &json!({"model": "zai/glm-5.4"})));
    assert!(!wildcard_model_unmodified(&original, &json!({"model": "[PKV_TOKEN]"})));
    assert!(!wildcard_model_unmodified(&original, &json!({})));
    assert!(!wildcard_model_unmodified(&original, &json!({"model": 42})));
    assert!(!wildcard_model_unmodified(&json!({}), &json!({"model": 42})));
}

#[test]
fn restore_tool_definitions_keeps_original_tools_payload() {
    let original = json!({
        "model": "qwen3.5:9b",
        "tools": [
            {
                "type": "function",
                "function": {
                    "name": "context7_resolve-library-id",
                    "parameters": {
                        "$schema": "https://json-schema.org/draft/2020-12/schema"
                    }
                }
            }
        ]
    });
    let mut sanitized = json!({
        "model": "qwen3.5:9b",
        "tools": [
            {
                "type": "function",
                "function": {
                    "name": "***********************y-id",
                    "parameters": {
                        "$schema": "***********************************ema#"
                    }
                }
            }
        ]
    });

    restore_tool_definitions(&original, &mut sanitized);

    assert_eq!(sanitized["tools"], original["tools"]);
}
