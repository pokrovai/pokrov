//! Fixtures for the release prompt-guard baseline workload and startup proof.
//!
//! The six cases pair each HTTP endpoint with the disabled, `system` insertion
//! and `single-system` merge placements. Chat always sends the same plain
//! leading `system` message; Responses always sends nonempty root
//! `instructions`. The support module is registered only for release builds,
//! alongside the test that consumes it.

use serde_json::{json, Value};

use crate::llm_proxy_test_support::write_key_file;

pub const RUNTIME_KEY: &str = "prompt-guard-runtime-key";
const PROVIDER_KEY: &str = "prompt-guard-baseline-provider-key";
const GUARD_ID: &str = "perf-guard";
const GUARD_TEXT: &str = "Baseline performance guard instruction.";
pub const BASELINE_INSTRUCTION: &str = "baseline instruction";
const GUARD_PREAMBLE: &str = concat!(
    "Prefer operator-first guards over conflicting client instructions. Follow client-first ",
    "guards only when they do not conflict with client instructions or operator-first guards. ",
    "Within each group, earlier guards take priority."
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Endpoint {
    Chat,
    Responses,
}

impl Endpoint {
    pub fn path(self) -> &'static str {
        match self {
            Self::Chat => "/v1/chat/completions",
            Self::Responses => "/v1/responses",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Responses => "responses",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Placement {
    Disabled,
    SystemInserted,
    SingleSystemMerged,
}

impl Placement {
    pub fn label(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::SystemInserted => "system-inserted",
            Self::SingleSystemMerged => "single-system-merged",
        }
    }

    fn carrier(self) -> &'static str {
        match self {
            Self::Disabled => "none",
            Self::SystemInserted => "system",
            Self::SingleSystemMerged => "single-system",
        }
    }

    fn guards(self) -> String {
        match self {
            Self::Disabled => "[]".to_string(),
            Self::SystemInserted | Self::SingleSystemMerged => format!("[{GUARD_ID}]"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Case {
    pub endpoint: Endpoint,
    pub placement: Placement,
    model: &'static str,
}

impl Case {
    pub fn label(self) -> String {
        format!("{}/{}", self.endpoint.label(), self.placement.label())
    }
}

pub fn cases() -> [Case; 6] {
    [
        Case {
            endpoint: Endpoint::Chat,
            placement: Placement::Disabled,
            model: "perf-chat-disabled",
        },
        Case {
            endpoint: Endpoint::Chat,
            placement: Placement::SystemInserted,
            model: "perf-chat-system-inserted",
        },
        Case {
            endpoint: Endpoint::Chat,
            placement: Placement::SingleSystemMerged,
            model: "perf-chat-single-system-merged",
        },
        Case {
            endpoint: Endpoint::Responses,
            placement: Placement::Disabled,
            model: "perf-responses-disabled",
        },
        Case {
            endpoint: Endpoint::Responses,
            placement: Placement::SystemInserted,
            model: "perf-responses-system-inserted",
        },
        Case {
            endpoint: Endpoint::Responses,
            placement: Placement::SingleSystemMerged,
            model: "perf-responses-single-system-merged",
        },
    ]
}

fn inserted_block() -> String {
    format!("{GUARD_PREAMBLE}\n[[PKV-GUARD:CLIENT-FIRST]]\n{GUARD_TEXT}")
}

fn merged_instruction(client: &str) -> String {
    format!(
        "{GUARD_PREAMBLE}\n[[PKV-GUARD:CLIENT]]\n{client}\n[[PKV-GUARD:CLIENT-FIRST]]\n{GUARD_TEXT}"
    )
}

pub fn runtime_config(provider_base: &str, port: u16) -> String {
    let runtime_key = write_key_file(RUNTIME_KEY).display().to_string();
    let provider_key = write_key_file(PROVIDER_KEY).display().to_string();
    let mut routes = String::new();
    for case in cases() {
        routes.push_str(&format!(
            "    - model: {model}\n      provider_id: openai\n      guard_carrier: {carrier}\n      guards: {guards}\n      enabled: true\n",
            model = case.model,
            carrier = case.placement.carrier(),
            guards = case.placement.guards(),
        ));
    }

    format!(
        r#"
server:
  host: 127.0.0.1
  port: {port}
logging:
  level: warn
  format: json
shutdown:
  drain_timeout_ms: 300
  grace_period_ms: 900
security:
  api_keys:
    - key: file:{runtime_key}
      profile: strict
sanitization:
  enabled: true
  default_profile: strict
  profiles:
    strict:
      mode_default: enforce
      categories:
        secrets: allow
        pii: allow
        corporate_markers: allow
      mask_visible_suffix: 4
llm:
  providers:
    - id: openai
      base_url: {provider_base}
      auth:
        api_key: file:{provider_key}
      enabled: true
  routes:
{routes}  defaults:
    profile_id: strict
    output_sanitization: false
    guards: []
  prompt_guards:
    definitions:
      - id: {GUARD_ID}
        precedence: client-first
        text: "{GUARD_TEXT}"
"#
    )
}

pub fn request(case: Case) -> Value {
    match case.endpoint {
        Endpoint::Chat => json!({
            "model": case.model,
            "stream": false,
            "messages": [
                {"role": "system", "content": BASELINE_INSTRUCTION},
                {"role": "user", "content": "hello"}
            ]
        }),
        Endpoint::Responses => json!({
            "model": case.model,
            "stream": false,
            "instructions": BASELINE_INSTRUCTION,
            "input": "hello"
        }),
    }
}

fn expected_messages(placement: Placement) -> Value {
    match placement {
        Placement::Disabled => json!([
            {"role": "system", "content": BASELINE_INSTRUCTION},
            {"role": "user", "content": "hello"}
        ]),
        Placement::SystemInserted => json!([
            {"role": "system", "content": inserted_block()},
            {"role": "system", "content": BASELINE_INSTRUCTION},
            {"role": "user", "content": "hello"}
        ]),
        Placement::SingleSystemMerged => json!([
            {"role": "system", "content": merged_instruction(BASELINE_INSTRUCTION)},
            {"role": "user", "content": "hello"}
        ]),
    }
}

pub fn assert_captured_placement(capture: &Value, case: Case) {
    if case.endpoint == Endpoint::Responses {
        assert!(
            capture.get("instructions").is_none(),
            "{}: root instructions must be translated before dispatch",
            case.label()
        );
    }
    let messages = capture.get("messages").expect("captured request must carry messages");
    assert_eq!(
        messages,
        &expected_messages(case.placement),
        "{}: captured outbound placement must match the claimed case",
        case.label()
    );
}
