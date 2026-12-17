//! Native Codex JSON output processing.
//!
//! One approved native payload always passes credential scrubbing, optional
//! output policy and permitted request-map restoration in that order. The
//! processor never re-mints tokens, converts to Chat envelopes or repairs
//! server-modified protocol fields.

use std::{collections::BTreeSet, sync::Arc};

use pokrov_core::{
    rehydrate::{
        rehydrate_text_bounded, RehydrateReport, RehydrationMap, RestoreLimitExceeded,
    },
    types::{EvaluateRequest, EvaluateWithBudgetError, EvaluationMode, PathClass, PolicyAction},
    SanitizationEngine,
};
use serde_json::Value;

use crate::redaction::SecretScrubber;

use super::{
    provider_error::{
        reinsert_provider_diagnostics, withdraw_provider_diagnostics, SafeDiagnostics,
    },
    structure::{ArgumentSlots, StructuralFields},
};

/// Shared processing state for native JSON values and live SSE representations.
pub(crate) struct NativeOutputPolicy {
    pub(crate) evaluator: Arc<SanitizationEngine>,
    pub(crate) request_id: String,
    pub(crate) profile_id: String,
    pub(crate) enabled: bool,
    pub(crate) scrubber: SecretScrubber,
    pub(crate) rehydration: RehydrationMap,
}

/// Fully processed native payload ready for emission.
pub(crate) struct ApprovedNativeValue {
    pub(crate) value: Value,
    pub(crate) final_action: PolicyAction,
    pub(crate) rule_hits_total: u32,
    pub(crate) restoration: RehydrateReport,
}

/// Approved text piece from one live per-frame policy evaluation.
pub(crate) struct ApprovedTextPiece {
    pub(crate) text: String,
    pub(crate) final_action: PolicyAction,
    pub(crate) rule_hits_total: u32,
}

/// Bounded failure classification for unsafe native output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NativeOutputFailureCause {
    MalformedContent,
    CredentialStructuralConflict,
    PolicyStructuralConflict,
    PolicyBlocked,
    OutputBudgetExceeded,
    RestorationBudgetExceeded,
    EvaluationFailed,
}

/// Bounded failure plus completed policy totals observed before the failure.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NativeOutputFailure {
    pub(crate) cause: NativeOutputFailureCause,
    pub(crate) final_action: PolicyAction,
    pub(crate) rule_hits_total: u32,
    pub(crate) restoration: RehydrateReport,
}

impl NativeOutputFailure {
    const fn new(
        cause: NativeOutputFailureCause,
        final_action: PolicyAction,
        rule_hits_total: u32,
    ) -> Self {
        Self {
            cause,
            final_action,
            rule_hits_total,
            restoration: RehydrateReport { restored: 0, unrestored: 0 },
        }
    }
}

impl NativeOutputPolicy {
    /// Processes one complete native value through scrub, policy and restore.
    ///
    /// `output_budget` bounds evaluator output and restoration; native JSON and
    /// live stream callers supply the staged output budget.
    pub(crate) fn process_value(
        &self,
        value: Value,
        output_budget: Option<usize>,
    ) -> Result<ApprovedNativeValue, NativeOutputFailure> {
        self.process_inner(value, output_budget, true)
    }

    /// Processes the non-assembled remainder of one native SSE frame with the
    /// same pre-scrub structural baseline as a complete frame.
    pub(crate) fn process_remainder_value(
        &self,
        value: Value,
        output_budget: Option<usize>,
    ) -> Result<ApprovedNativeValue, NativeOutputFailure> {
        self.process_inner(value, output_budget, true)
    }

    /// Processes decoded executable function-call arguments without stripping
    /// or sanitizing user payload members that share protocol field names.
    pub(crate) fn process_arguments_value(
        &self,
        value: Value,
        output_budget: Option<usize>,
    ) -> Result<ApprovedNativeValue, NativeOutputFailure> {
        self.process_inner(value, output_budget, false)
    }

    /// Evaluates one already-scrubbed text piece with the live per-frame
    /// policy shape. No structural capture, argument decoding or restoration:
    /// scrub and restoration are owned by the streaming caller.
    pub(crate) fn evaluate_text_piece(
        &self,
        text: &str,
        output_budget: Option<usize>,
    ) -> Result<ApprovedTextPiece, NativeOutputFailure> {
        let request = EvaluateRequest {
            request_id: self.request_id.clone(),
            profile_id: self.profile_id.clone(),
            mode: EvaluationMode::Enforce,
            payload: Value::String(text.to_string()),
            path_class: PathClass::Llm,
            effective_language: "en".to_string(),
            entity_scope_filters: Vec::new(),
            recognizer_family_filters: Vec::new(),
            allowlist_additions: Vec::new(),
        };
        let evaluated = match output_budget {
            Some(max_output_bytes) => match self
                .evaluator
                .evaluate_with_output_budget(request, max_output_bytes)
            {
                Ok(result) => result,
                Err(EvaluateWithBudgetError::OutputBudgetExceeded) => {
                    return Err(NativeOutputFailure::new(
                        NativeOutputFailureCause::OutputBudgetExceeded,
                        PolicyAction::Allow,
                        0,
                    ));
                }
                Err(EvaluateWithBudgetError::Evaluation(_)) => {
                    return Err(NativeOutputFailure::new(
                        NativeOutputFailureCause::EvaluationFailed,
                        PolicyAction::Allow,
                        0,
                    ));
                }
            },
            None => self.evaluator.evaluate(request).map_err(|_| {
                NativeOutputFailure::new(
                    NativeOutputFailureCause::EvaluationFailed,
                    PolicyAction::Allow,
                    0,
                )
            })?,
        };
        let final_action = evaluated.decision.final_action;
        let rule_hits_total = evaluated.decision.rule_hits_total;
        if evaluated.transform.blocked || final_action == PolicyAction::Block {
            return Err(NativeOutputFailure::new(
                NativeOutputFailureCause::PolicyBlocked,
                final_action,
                rule_hits_total,
            ));
        }
        let Some(sanitized) = evaluated.transform.sanitized_payload else {
            return Err(NativeOutputFailure::new(
                NativeOutputFailureCause::EvaluationFailed,
                final_action,
                rule_hits_total,
            ));
        };
        let Value::String(text) = sanitized else {
            return Err(NativeOutputFailure::new(
                NativeOutputFailureCause::EvaluationFailed,
                final_action,
                rule_hits_total,
            ));
        };
        Ok(ApprovedTextPiece { text, final_action, rule_hits_total })
    }

    fn process_inner(
        &self,
        mut value: Value,
        output_budget: Option<usize>,
        protocol: bool,
    ) -> Result<ApprovedNativeValue, NativeOutputFailure> {
        if protocol {
            strip_protocol_logprobs(&mut value);
        }
        let diagnostics = if protocol {
            withdraw_provider_diagnostics(&mut value)
        } else {
            SafeDiagnostics::default()
        };
        let slots = ArgumentSlots::decode(&mut value).map_err(|_| {
            NativeOutputFailure::new(
                NativeOutputFailureCause::MalformedContent,
                PolicyAction::Allow,
                0,
            )
        })?;
        let structural = StructuralFields::capture(&value);
        self.scrubber.redact_json_in_place(&mut value);
        if !structural.unchanged(&value) {
            return Err(NativeOutputFailure::new(
                NativeOutputFailureCause::CredentialStructuralConflict,
                PolicyAction::Allow,
                0,
            ));
        }

        let mut final_action = PolicyAction::Allow;
        let mut rule_hits_total = 0u32;
        if self.enabled {
            let request = EvaluateRequest {
                request_id: self.request_id.clone(),
                profile_id: self.profile_id.clone(),
                mode: EvaluationMode::Enforce,
                payload: value,
                path_class: PathClass::Llm,
                effective_language: "en".to_string(),
                entity_scope_filters: Vec::new(),
                recognizer_family_filters: Vec::new(),
                allowlist_additions: Vec::new(),
            };
            let evaluated = match output_budget {
                Some(max_output_bytes) => match self
                    .evaluator
                    .evaluate_with_output_budget(request, max_output_bytes)
                {
                    Ok(result) => result,
                    Err(EvaluateWithBudgetError::OutputBudgetExceeded) => {
                        return Err(NativeOutputFailure::new(
                            NativeOutputFailureCause::OutputBudgetExceeded,
                            PolicyAction::Allow,
                            0,
                        ));
                    }
                    Err(EvaluateWithBudgetError::Evaluation(_)) => {
                        return Err(NativeOutputFailure::new(
                            NativeOutputFailureCause::EvaluationFailed,
                            PolicyAction::Allow,
                            0,
                        ));
                    }
                },
                None => self.evaluator.evaluate(request).map_err(|_| {
                    NativeOutputFailure::new(
                        NativeOutputFailureCause::EvaluationFailed,
                        PolicyAction::Allow,
                        0,
                    )
                })?,
            };
            final_action = evaluated.decision.final_action;
            rule_hits_total = evaluated.decision.rule_hits_total;
            if evaluated.transform.blocked || final_action == PolicyAction::Block {
                return Err(NativeOutputFailure::new(
                    NativeOutputFailureCause::PolicyBlocked,
                    final_action,
                    rule_hits_total,
                ));
            }
            let Some(sanitized) = evaluated.transform.sanitized_payload else {
                return Err(NativeOutputFailure::new(
                    NativeOutputFailureCause::EvaluationFailed,
                    final_action,
                    rule_hits_total,
                ));
            };
            if !structural.unchanged(&sanitized) {
                return Err(NativeOutputFailure::new(
                    NativeOutputFailureCause::PolicyStructuralConflict,
                    final_action,
                    rule_hits_total,
                ));
            }
            value = sanitized;
        }

        let mut restoration = RehydrateReport::default();
        if !self.rehydration.is_empty() {
            let protected: BTreeSet<String> = structural.protected_pointers().into_iter().collect();
            let mut remaining = output_budget.unwrap_or(usize::MAX);
            if restore_permitted(
                &mut value,
                &protected,
                &self.rehydration,
                &mut remaining,
                &mut restoration,
            )
            .is_err()
            {
                return Err(NativeOutputFailure {
                    cause: NativeOutputFailureCause::RestorationBudgetExceeded,
                    final_action,
                    rule_hits_total,
                    restoration,
                });
            }
        }
        slots.encode(&mut value).map_err(|_| NativeOutputFailure {
            cause: NativeOutputFailureCause::MalformedContent,
            final_action,
            rule_hits_total,
            restoration,
        })?;
        if protocol {
            reinsert_provider_diagnostics(&mut value, diagnostics);
        }

        Ok(ApprovedNativeValue { value, final_action, rule_hits_total, restoration })
    }
}

fn strip_protocol_logprobs(value: &mut Value) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    object.remove("logprobs");
    if let Some(part) = object.get_mut("part").and_then(Value::as_object_mut) {
        part.remove("logprobs");
    }
    if let Some(item) = object.get_mut("item") {
        strip_item_logprobs(item);
    }
    if let Some(response) = object.get_mut("response").and_then(Value::as_object_mut) {
        response.remove("logprobs");
        strip_output_item_logprobs(response.get_mut("output"));
    }
    strip_output_item_logprobs(object.get_mut("output"));
}

fn strip_output_item_logprobs(output: Option<&mut Value>) {
    let Some(Value::Array(items)) = output else {
        return;
    };
    for item in items {
        strip_item_logprobs(item);
    }
}

fn strip_item_logprobs(item: &mut Value) {
    let Some(object) = item.as_object_mut() else {
        return;
    };
    object.remove("logprobs");
    strip_content_logprobs(object.get_mut("content"));
}

fn strip_content_logprobs(content: Option<&mut Value>) {
    let Some(Value::Array(parts)) = content else {
        return;
    };
    for part in parts {
        if let Some(object) = part.as_object_mut() {
            object.remove("logprobs");
        }
    }
}

fn restore_permitted(
    value: &mut Value,
    protected: &BTreeSet<String>,
    map: &RehydrationMap,
    remaining: &mut usize,
    report: &mut RehydrateReport,
) -> Result<(), RestoreLimitExceeded> {
    let mut pointer = String::new();
    restore_node(value, &mut pointer, false, protected, map, remaining, report)
}

fn restore_node(
    value: &mut Value,
    pointer: &mut String,
    is_protected: bool,
    protected: &BTreeSet<String>,
    map: &RehydrationMap,
    remaining: &mut usize,
    report: &mut RehydrateReport,
) -> Result<(), RestoreLimitExceeded> {
    match value {
        Value::String(text) if !is_protected => {
            let (restored, leaf_report) = rehydrate_text_bounded(text, map, *remaining)?;
            *remaining = remaining.saturating_sub(restored.len());
            report.restored = report.restored.saturating_add(leaf_report.restored);
            report.unrestored = report.unrestored.saturating_add(leaf_report.unrestored);
            if restored != *text {
                *text = restored;
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                let base_len = pointer.len();
                push_pointer_segment(pointer, &index.to_string());
                let child_protected = is_protected || protected.contains(pointer.as_str());
                restore_node(item, pointer, child_protected, protected, map, remaining, report)?;
                pointer.truncate(base_len);
            }
        }
        Value::Object(object) => {
            // Restoring object keys would corrupt the JSON contract, so only
            // string values are visited.
            for (key, item) in object.iter_mut() {
                let base_len = pointer.len();
                push_pointer_segment(pointer, key);
                let child_protected = is_protected || protected.contains(pointer.as_str());
                restore_node(item, pointer, child_protected, protected, map, remaining, report)?;
                pointer.truncate(base_len);
            }
        }
        _ => {}
    }
    Ok(())
}

fn push_pointer_segment(pointer: &mut String, segment: &str) {
    pointer.push('/');
    for ch in segment.chars() {
        match ch {
            '~' => pointer.push_str("~0"),
            '/' => pointer.push_str("~1"),
            other => pointer.push(other),
        }
    }
}
