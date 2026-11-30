//! Local startup approval for static operator instruction material.
//!
//! Approval is scoped to the synthetic content leaf. The fixed wire role is
//! NER context, not operator material, so policy that only hits or transforms
//! the role cannot reject otherwise clean text.

use serde_json::Value;

use crate::{
    types::{EvaluateError, EvaluateRequest, EvaluationMode},
    SanitizationEngine,
};

/// Result of local startup approval for static operator instruction material.
///
/// Startup approval deliberately exposes no hit counts, fragments, locations
/// or transformed payloads: callers learn only whether the material is safe to
/// emit from the trusted framing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupInstructionApproval {
    Approved,
    Rejected,
}

impl SanitizationEngine {
    /// Approves one static operator instruction for startup emission.
    ///
    /// The material is evaluated once as synthetic LLM instruction content in
    /// the given wire role, under the configured profile, in enforce mode.
    /// Approval is scoped to the content leaf: the fixed synthetic role is NER
    /// context and is not operator material, so role-only policy hits,
    /// transforms or blocks do not reject otherwise clean text. Content is
    /// rejected on a deterministic/custom/NER hit at its pointer, on a
    /// transformed content leaf, on any degradation, or when truncation makes
    /// the content scan unverifiable. Tokens are never minted, no request
    /// allowlist additions apply and NER failures are not logged because this
    /// path handles operator text, not request data.
    pub fn approve_startup_instruction(
        &self,
        profile_id: &str,
        role: &str,
        text: &str,
    ) -> Result<StartupInstructionApproval, EvaluateError> {
        if !matches!(role, "system" | "developer") {
            return Err(EvaluateError::InvalidInput(
                "startup instruction role must be system or developer".to_string(),
            ));
        }

        // Insert content before role so the content leaf is visited first in
        // both the default sorted map and an insertion-ordered build. With a
        // positive hit cap, a content match is therefore retained before any
        // role candidate can exhaust the budget.
        let mut message = serde_json::Map::new();
        message.insert("content".to_string(), Value::String(text.to_string()));
        message.insert("role".to_string(), Value::String(role.to_string()));
        let payload = serde_json::json!({"messages": [Value::Object(message)]});
        let effective_profile_id = if profile_id.trim().is_empty() {
            self.default_profile.as_str()
        } else {
            profile_id
        };
        let request = EvaluateRequest {
            request_id: "prompt-guard-startup".to_string(),
            profile_id: effective_profile_id.to_string(),
            mode: EvaluationMode::Enforce,
            payload,
            path_class: crate::types::PathClass::Llm,
            effective_language: "en".to_string(),
            entity_scope_filters: Vec::new(),
            recognizer_family_filters: Vec::new(),
            allowlist_additions: Vec::new(),
        };
        let artifacts = self.evaluate_internal_unbounded(&request, false, false)?;

        let content_pointer = "/messages/0/content";
        let content_hit = artifacts
            .hits
            .iter()
            .any(|hit| pointer_is_content(&hit.json_pointer, content_pointer));
        let content_unchanged = match artifacts.transform.sanitized_payload.as_ref() {
            Some(sanitized) => sanitized_content_equals(sanitized, text),
            // `None` can mean only a non-content leaf blocked. If no content
            // hit was retained, the content leaf itself was not transformed,
            // so the absence of a content hit is sufficient.
            None => !content_hit,
        };

        // A zero hit cap can discard the first content match before it is
        // retained, making an apparently clean content leaf unverifiable when
        // truncation is reported. Reject that case; with a positive cap the
        // first content match is always retained.
        let max_hits_per_request = self
            .profiles
            .get(effective_profile_id)
            .map(|profile| profile.profile.max_hits_per_request)
            .unwrap_or(0);
        let max_hits_per_request = usize::try_from(max_hits_per_request).unwrap_or(usize::MAX);
        let content_scan_unverifiable = artifacts.hit_limit_reached
            && !content_hit
            && max_hits_per_request == 0;

        let approved = !content_hit
            && content_unchanged
            && !artifacts.degraded.is_degraded
            && !content_scan_unverifiable;

        Ok(if approved {
            StartupInstructionApproval::Approved
        } else {
            StartupInstructionApproval::Rejected
        })
    }
}

fn pointer_is_content(pointer: &str, content_pointer: &str) -> bool {
    pointer == content_pointer
        || pointer
            .strip_prefix(content_pointer)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn sanitized_content_equals(sanitized: &Value, text: &str) -> bool {
    sanitized
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| messages.first())
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str)
        == Some(text)
}
