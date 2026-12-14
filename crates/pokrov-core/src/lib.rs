use std::{
    collections::{hash_map::DefaultHasher, BTreeMap},
    hash::{Hash, Hasher},
    sync::Arc,
    time::Instant,
};

use audit::{build_audit_summary, build_explain_summary};
use detection::{
    compile_custom_rules, detect_payload, detect_payload_with_output_budget, CompiledCustomRule,
};
use dry_run::is_execution_enabled;
use policy::{category_hit_counts, resolve_overlaps, select_final_action};
use rehydrate::{
    compile_substitutions, CompiledSubstitution, EvaluateOutcome, RehydrationContext,
    RehydrationMap, TokenDeriver, REVERSIBLE_TEMPLATE,
};
use transform::{apply_transforms, output_upper_bound};

use crate::types::{
    DegradedSummary, EvaluateDecision, EvaluateError, EvaluateRequest, EvaluateResult,
    EvaluatorConfig, ExecutedSummary, FoundationExecutionTrace, FoundationTransformResult,
    EvaluateWithBudgetError, NormalizedHit, OutputBudget, OutputBudgetExceeded, PolicyAction,
    PolicyProfile, ResolvedHit, ResolvedLocationKind, ResolvedLocationRecord, ResolvedSpan,
    TransformPlan,
};

pub mod audit;
pub mod detection;
pub mod dry_run;
pub mod policy;
pub mod prompt_injection;
pub mod rehydrate;
pub mod transform;
pub mod traversal;
pub mod types;
pub mod util;

#[cfg(feature = "ner")]
pub mod ner_adapter;

#[cfg(feature = "ner")]
use ner_adapter::{NerAdapter, NerAdapterError, NerFailMode};

mod startup_approval;

pub use startup_approval::StartupInstructionApproval;

#[derive(Debug, Clone)]
struct CompiledProfile {
    profile: PolicyProfile,
    custom_rules: Vec<CompiledCustomRule>,
    substitutions: Vec<CompiledSubstitution>,
}

#[derive(Debug, Clone)]
struct EvaluationArtifacts {
    profile_id: String,
    mask_visible_suffix: u8,
    hits: Vec<crate::types::DetectionHit>,
    hit_limit_reached: bool,
    resolved_spans: Vec<ResolvedSpan>,
    decision: EvaluateDecision,
    transform: crate::types::TransformResult,
    explain: crate::types::ExplainSummary,
    audit: crate::types::AuditSummary,
    executed: ExecutedSummary,
    degraded: DegradedSummary,
    rehydration: RehydrationMap,
}

/// Internal pipeline failure that keeps budget exhaustion out of the public
/// `EvaluateError` enum. Only the budgeted entry point can observe the marker.
enum EvaluationPipelineError {
    Evaluation(EvaluateError),
    OutputBudgetExceeded,
}

impl From<EvaluateError> for EvaluationPipelineError {
    fn from(error: EvaluateError) -> Self {
        Self::Evaluation(error)
    }
}

impl From<OutputBudgetExceeded> for EvaluationPipelineError {
    fn from(_: OutputBudgetExceeded) -> Self {
        Self::OutputBudgetExceeded
    }
}

impl EvaluationPipelineError {
    fn into_evaluate_error(self) -> EvaluateError {
        match self {
            Self::Evaluation(error) => error,
            // Unbounded callers never install a budget, so this cannot occur.
            Self::OutputBudgetExceeded => EvaluateError::RuntimeFailure(
                "output budget exceeded without a caller budget".to_string(),
            ),
        }
    }

    fn into_budget_error(self) -> EvaluateWithBudgetError {
        match self {
            Self::Evaluation(error) => EvaluateWithBudgetError::Evaluation(error),
            Self::OutputBudgetExceeded => EvaluateWithBudgetError::OutputBudgetExceeded,
        }
    }
}

/// Evaluates sanitization requests against the configured policy profiles.
#[derive(Debug, Clone)]
pub struct SanitizationEngine {
    default_profile: String,
    profiles: Arc<BTreeMap<String, CompiledProfile>>,
    token_deriver: Option<TokenDeriver>,
    token_hex_len: usize,
    #[cfg(feature = "ner")]
    ner: Option<Arc<NerAdapter>>,
    #[cfg(feature = "ner")]
    ner_profile_entity_types: std::collections::HashMap<String, Vec<pokrov_ner::NerEntityType>>,
    #[cfg(feature = "ner")]
    ner_profile_fail_modes: std::collections::HashMap<String, NerFailMode>,
    #[cfg(feature = "ner")]
    skip_llm_tools_and_system_for_ner: bool,
    #[cfg(feature = "ner")]
    ner_skip_fields: Vec<regex::Regex>,
    #[cfg(feature = "ner")]
    ner_strip_values: Vec<regex::Regex>,
    #[cfg(feature = "ner")]
    ner_exclude_entity_patterns: Vec<regex::Regex>,
}

impl SanitizationEngine {
    /// Builds a sanitization engine from the static evaluator configuration.
    /// Fails closed when a profile uses `action token` or `action dictionary`
    /// without configured `rehydration_key` material.
    pub fn new(config: EvaluatorConfig) -> Result<Self, EvaluateError> {
        let token_deriver = config
            .rehydration_key
            .as_deref()
            .filter(|key| !key.is_empty())
            .map(|key| TokenDeriver::new(key.as_bytes()));

        let mut profiles = BTreeMap::new();

        for (profile_id, profile) in config.profiles {
            if profile.mask_visible_suffix > 8 {
                return Err(EvaluateError::InvalidProfile(format!(
                    "profile '{}' mask_visible_suffix must be <= 8",
                    profile_id
                )));
            }

            if token_deriver.is_none()
                && (profile.category_actions.pii == PolicyAction::Replace
                    || profile.custom_rules.iter().any(|rule| {
                        rule.replacement_template.as_deref() == Some(REVERSIBLE_TEMPLATE)
                    })
                    || !profile.dictionary_rules.is_empty())
            {
                return Err(EvaluateError::InvalidProfile(format!(
                    "profile '{profile_id}' uses action token or dictionary but sanitization.rehydration_key \
                     is unset or could not be resolved (env:/file: secret ref required)"
                )));
            }

            let substitutions = compile_substitutions(&profile)?;
            let mut custom_rules = compile_custom_rules(&profile)?;
            // Substitution rules are appended so explicit custom rules scan
            // first and keep precedence on overlapping occurrences.
            custom_rules.extend(substitutions.iter().map(CompiledSubstitution::substitution_rule));
            profiles.insert(
                profile_id.clone(),
                CompiledProfile { profile, custom_rules, substitutions },
            );
        }

        if !profiles.contains_key(&config.default_profile) {
            return Err(EvaluateError::InvalidProfile(format!(
                "default profile '{}' is missing",
                config.default_profile
            )));
        }

        Ok(Self {
            default_profile: config.default_profile,
            profiles: Arc::new(profiles),
            token_deriver,
            token_hex_len: rehydrate::DEFAULT_TOKEN_HEX_LEN,
            #[cfg(feature = "ner")]
            ner: None,
            #[cfg(feature = "ner")]
            ner_profile_entity_types: std::collections::HashMap::new(),
            #[cfg(feature = "ner")]
            ner_profile_fail_modes: std::collections::HashMap::new(),
            #[cfg(feature = "ner")]
            skip_llm_tools_and_system_for_ner: true,
            #[cfg(feature = "ner")]
            ner_skip_fields: Vec::new(),
            #[cfg(feature = "ner")]
            ner_strip_values: Vec::new(),
            #[cfg(feature = "ner")]
            ner_exclude_entity_patterns: Vec::new(),
        })
    }

    /// Sets the lowercase-hex body length of minted tokens. Fails closed when
    /// `len` is outside `8..=64`, in release builds as well.
    pub fn with_token_hex_len(mut self, len: usize) -> Result<Self, EvaluateError> {
        if !(rehydrate::MIN_TOKEN_HEX_LEN..=rehydrate::MAX_TOKEN_HEX_LEN).contains(&len) {
            return Err(EvaluateError::InvalidInput(
                "sanitization.rehydration_token_hex_len must be within 8..=64".to_string(),
            ));
        }
        self.token_hex_len = len;
        Ok(self)
    }

    #[cfg(feature = "ner")]
    pub fn with_ner(mut self, adapter: Arc<NerAdapter>) -> Self {
        self.ner = Some(adapter);
        self
    }

    #[cfg(feature = "ner")]
    pub fn with_ner_profiles(
        mut self,
        profiles: std::collections::HashMap<String, Vec<pokrov_ner::NerEntityType>>,
    ) -> Self {
        self.ner_profile_entity_types = profiles;
        self
    }

    #[cfg(feature = "ner")]
    pub fn with_ner_fail_modes(
        mut self,
        fail_modes: std::collections::HashMap<String, NerFailMode>,
    ) -> Self {
        self.ner_profile_fail_modes = fail_modes;
        self
    }

    #[cfg(feature = "ner")]
    pub fn with_ner_llm_skip_filter(mut self, enabled: bool) -> Self {
        self.skip_llm_tools_and_system_for_ner = enabled;
        self
    }

    /// Appends regex patterns for JSON pointer paths that NER should skip.
    #[cfg(feature = "ner")]
    pub fn with_ner_skip_fields(mut self, patterns: Vec<regex::Regex>) -> Self {
        self.ner_skip_fields = patterns;
        self
    }

    /// Appends regex patterns for text content that NER should strip
    /// (replace with spaces) before inference. Detected spans are remapped
    /// back to the original text offsets.
    #[cfg(feature = "ner")]
    pub fn with_ner_strip_values(mut self, patterns: Vec<regex::Regex>) -> Self {
        self.ner_strip_values = patterns;
        self
    }

    /// Sets regex patterns that exclude NER hits whose recognized text
    /// matches (e.g., `^_E_` skips GraphQL entity type markers).
    #[cfg(feature = "ner")]
    pub fn with_ner_exclude_entity_patterns(mut self, patterns: Vec<regex::Regex>) -> Self {
        self.ner_exclude_entity_patterns = patterns;
        self
    }

    /// Collects NER hits from string leaves and appends them to the detection hit list.
    /// Deduplicates texts via HashSet to avoid redundant inference on identical values.
    #[cfg(feature = "ner")]
    fn apply_ner_detection(
        &self,
        payload: &serde_json::Value,
        path_class: crate::types::PathClass,
        profile_id: &str,
        ner: &Arc<NerAdapter>,
        hits: &mut Vec<crate::types::DetectionHit>,
    ) -> Result<(), NerAdapterError> {
        use std::collections::HashSet;

        let mut items: Vec<(String, String)> = Vec::new();
        traversal::visit_string_leaves(payload, &mut |pointer, text| {
            if should_skip_ner_pointer(
                self.skip_llm_tools_and_system_for_ner,
                path_class,
                payload,
                pointer,
            ) {
                return;
            }
            if !self.ner_skip_fields.is_empty() {
                let segments: Vec<&str> = pointer.split('/').collect();
                if segments.iter().any(|s| self.ner_skip_fields.iter().any(|re| re.is_match(s))) {
                    return;
                }
            }
            if text.len() >= 3 && looks_like_ner_candidate(text) {
                items.push((pointer.to_string(), text.to_string()));
            }
        });
        if items.is_empty() {
            return Ok(());
        }

        let mut seen: HashSet<&str> = HashSet::with_capacity(items.len());
        let mut unique_texts: Vec<String> = Vec::new();
        let mut text_to_indices: std::collections::HashMap<String, Vec<usize>> =
            std::collections::HashMap::new();

        for (idx, (_, text)) in items.iter().enumerate() {
            if seen.insert(text.as_str()) {
                unique_texts.push(text.clone());
            }
            text_to_indices.entry(text.clone()).or_default().push(idx);
        }

        let stripped_texts: Vec<String> = if self.ner_strip_values.is_empty() {
            unique_texts.clone()
        } else {
            unique_texts
                .iter()
                .map(|text| strip_regex_regions(text, &self.ner_strip_values))
                .collect()
        };

        let Some(compiled_profile) = self.profiles.get(profile_id) else {
            return Ok(());
        };
        let category_actions = &compiled_profile.profile.category_actions;

        let stripped_refs: Vec<(String, &str)> =
            stripped_texts.iter().map(|t| (t.clone(), t.as_str())).collect();

        let batch_results =
            if let Some(profile_types) = self.ner_profile_entity_types.get(profile_id) {
                ner.recognize_batch_sync_with_types(&stripped_refs, profile_types)
            } else {
                ner.recognize_batch_sync(&stripped_refs)
            };

        let batch_results = batch_results?;

        for (unique_idx, (_, normalized)) in batch_results.iter().enumerate() {
            let unique_text = &unique_texts[unique_idx];
            if let Some(indices) = text_to_indices.get(unique_text) {
                for &item_idx in indices {
                    let pointer = &items[item_idx].0;
                    let source_text = &items[item_idx].1;
                    for nh in normalized {
                        if !self.ner_exclude_entity_patterns.is_empty() {
                            let entity_text = &source_text[nh.start..nh.end.min(source_text.len())];
                            let trimmed = entity_text.trim_matches('"');
                            if self
                                .ner_exclude_entity_patterns
                                .iter()
                                .any(|re| re.is_match(trimmed))
                            {
                                continue;
                            }
                        }
                        let Some((start, end)) =
                            normalize_ner_span_bounds(source_text, nh.start, nh.end)
                        else {
                            continue;
                        };
                        let action = category_actions.action_for(nh.category);
                        let replacement_template = if action == PolicyAction::Replace {
                            Some(REVERSIBLE_TEMPLATE.to_string())
                        } else if nh.replacement_template_present {
                            Some(String::new())
                        } else {
                            None
                        };
                        hits.push(crate::types::DetectionHit {
                            rule_id: nh.rule_id.clone(),
                            category: nh.category,
                            json_pointer: pointer.clone(),
                            start,
                            end,
                            action,
                            priority: nh.priority,
                            replacement_template,
                        });
                    }
                }
            }
        }

        Ok(())
    }

    #[cfg(feature = "ner")]
    fn ner_fail_mode_for_profile(&self, profile_id: &str, ner: &NerAdapter) -> NerFailMode {
        self.ner_profile_fail_modes.get(profile_id).copied().unwrap_or_else(|| ner.fail_mode())
    }

    #[cfg(feature = "ner")]
    fn ner_failure_reason_code(error: &NerAdapterError) -> &'static str {
        match error {
            NerAdapterError::Timeout(_) => "ner_inference_timeout",
            NerAdapterError::EngineFailed(_) => "ner_inference_failed",
        }
    }

    #[cfg(feature = "ner")]
    fn ner_fail_closed_reason_code(error: &NerAdapterError) -> &'static str {
        match error {
            NerAdapterError::Timeout(_) => "fail_closed:ner_inference_timeout",
            NerAdapterError::EngineFailed(_) => "fail_closed:ner_inference_failed",
        }
    }

    /// Evaluates one payload through the current sanitization pipeline.
    /// No request-scoped map survives this call, so `[PKV_TOKEN]` marker rules
    /// cannot mint tokens here: in `EvaluationMode::Enforce` an untokenized
    /// fragment passes through verbatim for output paths, while dry-run renders
    /// the constant `[PKV_TOKEN]` marker for operator visibility. Use
    /// `evaluate_with_rehydration` on paths that restore responses.
    pub fn evaluate(&self, request: EvaluateRequest) -> Result<EvaluateResult, EvaluateError> {
        let artifacts = self.evaluate_internal_unbounded(&request, false, true)?;
        Ok(Self::result_from_artifacts(request, artifacts))
    }

    /// Evaluates one payload with a caller-supplied output expansion budget.
    /// The budget bounds configured replacement templates retained by detection
    /// and the conservative rendered-string upper bound checked before
    /// transformations materialize. JSON escaping and framing remain the
    /// caller's responsibility. Other evaluation paths stay unbounded.
    pub fn evaluate_with_output_budget(
        &self,
        request: EvaluateRequest,
        max_output_bytes: usize,
    ) -> Result<EvaluateResult, EvaluateWithBudgetError> {
        let mut output_budget = OutputBudget::new(max_output_bytes);
        let artifacts = self
            .evaluate_internal(&request, false, true, Some(&mut output_budget))
            .map_err(EvaluationPipelineError::into_budget_error)?;
        Ok(Self::result_from_artifacts(request, artifacts))
    }

    fn result_from_artifacts(
        request: EvaluateRequest,
        artifacts: EvaluationArtifacts,
    ) -> EvaluateResult {
        EvaluateResult {
            request_id: request.request_id,
            profile_id: artifacts.profile_id,
            mode: request.mode,
            decision: artifacts.decision,
            transform: artifacts.transform,
            explain: artifacts.explain,
            audit: artifacts.audit,
            executed: artifacts.executed,
            degraded: artifacts.degraded,
        }
    }

    fn evaluate_internal_unbounded(
        &self,
        request: &EvaluateRequest,
        mint_tokens: bool,
        log_ner_failure: bool,
    ) -> Result<EvaluationArtifacts, EvaluateError> {
        self.evaluate_internal(request, mint_tokens, log_ner_failure, None)
            .map_err(EvaluationPipelineError::into_evaluate_error)
    }

    /// Evaluates one payload and returns the result together with the
    /// request-scoped rehydration map for response-side token restoration.
    pub fn evaluate_with_rehydration(
        &self,
        request: EvaluateRequest,
    ) -> Result<EvaluateOutcome, EvaluateError> {
        let artifacts = self.evaluate_internal_unbounded(&request, true, true)?;

        Ok(EvaluateOutcome {
            result: EvaluateResult {
                request_id: request.request_id,
                profile_id: artifacts.profile_id,
                mode: request.mode,
                decision: artifacts.decision,
                transform: artifacts.transform,
                explain: artifacts.explain,
                audit: artifacts.audit,
                executed: artifacts.executed,
                degraded: artifacts.degraded,
            },
            rehydration: artifacts.rehydration,
            hit_limit_reached: artifacts.hit_limit_reached,
        })
    }

    /// Produces the shared foundation contract trace for runtime and evaluation proofs.
    pub fn trace_foundation_flow(
        &self,
        request: EvaluateRequest,
    ) -> Result<FoundationExecutionTrace, EvaluateError> {
        let artifacts = self.evaluate_internal_unbounded(&request, false, true)?;
        let resolved_hits = artifacts
            .resolved_spans
            .iter()
            .map(ResolvedHit::from_resolved_span)
            .collect::<Vec<_>>();
        let result = EvaluateResult {
            request_id: request.request_id.clone(),
            profile_id: artifacts.profile_id,
            mode: request.mode,
            decision: artifacts.decision.clone(),
            transform: artifacts.transform.clone(),
            explain: artifacts.explain,
            audit: artifacts.audit,
            executed: artifacts.executed,
            degraded: artifacts.degraded,
        };

        Ok(FoundationExecutionTrace::from_contracts(
            &request,
            &result,
            artifacts.hits.iter().map(NormalizedHit::from_detection_hit).collect::<Vec<_>>(),
            resolved_hits,
            TransformPlan::from_decision(
                request.mode,
                &artifacts.resolved_spans,
                &result.decision,
                artifacts.mask_visible_suffix,
            ),
            FoundationTransformResult::from_transform_result(&result.transform),
        ))
    }

    fn evaluate_internal(
        &self,
        request: &EvaluateRequest,
        mint_tokens: bool,
        log_ner_failure: bool,
        mut output_budget: Option<&mut OutputBudget>,
    ) -> Result<EvaluationArtifacts, EvaluationPipelineError> {
        if request.request_id.trim().is_empty() {
            return Err(
                EvaluateError::InvalidInput("request_id must not be empty".to_string()).into(),
            );
        }

        // Used only on the NER failure path; keep it referenced when the
        // feature is disabled so the shared signature stays warning-free.
        let _ = log_ner_failure;

        if request.effective_language.trim().is_empty() {
            return Err(
                EvaluateError::InvalidInput("effective_language must not be empty".to_string())
                    .into(),
            );
        }

        let profile_id = if request.profile_id.trim().is_empty() {
            self.default_profile.clone()
        } else {
            request.profile_id.clone()
        };

        let Some(compiled_profile) = self.profiles.get(&profile_id) else {
            return Err(EvaluateError::InvalidProfile(profile_id).into());
        };

        let started = Instant::now();
        let (scan, budget_exceeded) = match output_budget.as_deref_mut() {
            Some(budget) => {
                let outcome = detect_payload_with_output_budget(
                    &request.payload,
                    &compiled_profile.profile,
                    &compiled_profile.custom_rules,
                    &request.allowlist_additions,
                    Some(budget),
                );
                (outcome.scan, outcome.budget_exceeded)
            }
            None => (
                detect_payload(
                    &request.payload,
                    &compiled_profile.profile,
                    &compiled_profile.custom_rules,
                    &request.allowlist_additions,
                ),
                false,
            ),
        };
        if budget_exceeded && !scan.hits.iter().any(|hit| hit.action == PolicyAction::Block) {
            return Err(OutputBudgetExceeded.into());
        }
        #[allow(unused_mut)]
        let mut hits = scan.hits;
        #[allow(unused_mut)]
        let mut degraded_reasons: Vec<String> = Vec::new();
        #[allow(unused_mut)]
        let mut fail_closed_applied = false;

        #[cfg(feature = "ner")]
        {
            if let Some(ref ner) = self.ner {
                if compiled_profile.profile.ner_enabled {
                    if let Err(error) = self.apply_ner_detection(
                        &request.payload,
                        request.path_class,
                        &profile_id,
                        ner,
                        &mut hits,
                    ) {
                        if log_ner_failure {
                            tracing::warn!(
                                error = %error,
                                profile_id = %profile_id,
                                "NER batch inference failed"
                            );
                        }
                        let reason = Self::ner_failure_reason_code(&error);
                        if !degraded_reasons.iter().any(|existing| existing == reason) {
                            degraded_reasons.push(reason.to_string());
                        }
                        if self.ner_fail_mode_for_profile(&profile_id, ner)
                            == NerFailMode::FailClosed
                            && is_execution_enabled(request.mode)
                        {
                            fail_closed_applied = true;
                            let fail_closed_reason = Self::ner_fail_closed_reason_code(&error);
                            if !degraded_reasons
                                .iter()
                                .any(|existing| existing == fail_closed_reason)
                            {
                                degraded_reasons.push(fail_closed_reason.to_string());
                            }
                        }
                    }
                }
            }
        }
        let resolved_spans = resolve_overlaps(&hits);
        let final_action = select_final_action(&resolved_spans);
        let hits_by_category = category_hit_counts(&hits);

        let resolved_locations = resolved_spans
            .iter()
            .map(|span| ResolvedLocationRecord {
                location_kind: ResolvedLocationKind::JsonField,
                json_pointer: Some(span.json_pointer.clone()),
                logical_field_path: Some(logical_field_path(&span.json_pointer)),
                category: span.category,
                effective_action: span.effective_action,
                start: Some(span.start),
                end: Some(span.end),
            })
            .collect::<Vec<_>>();

        let mut decision = EvaluateDecision {
            final_action,
            rule_hits_total: hits.len() as u32,
            deterministic_candidates_total: hits
                .iter()
                .filter(|hit| hit.rule_id.starts_with("deterministic."))
                .count() as u32,
            suppressed_candidates_total: suppressed_candidates_total(&resolved_spans),
            hits_by_category,
            hits_by_family: family_counts(&hits, resolved_spans.len() as u32),
            reason_codes: decision_reason_codes(&resolved_spans),
            resolved_locations,
            replay_identity: replay_identity(&profile_id, request, &resolved_spans),
        };
        if fail_closed_applied {
            decision.final_action = PolicyAction::Block;
            let fail_closed_winner = "winner:fail_closed.ner_inference";
            if !decision.reason_codes.iter().any(|existing| existing == fail_closed_winner) {
                decision.reason_codes.push(fail_closed_winner.to_string());
            }
        }

        let mut rehydration_map = RehydrationMap::with_token_hex_len(self.token_hex_len);
        // Rendering of the reversible `[PKV_TOKEN]` marker depends on two
        // independent decisions: whether this call keeps a request-scoped map
        // (`mint_tokens`) and whether the mode executes policy at all.
        // - minting input path: hits become tokens restorable from the map;
        // - non-minting Enforce (LLM/MCP output paths): a fragment that was
        //   never tokenized on input passes through verbatim, because emitting
        //   the constant marker would corrupt the trusted client's transcript;
        // - dry-run or any map-discarding caller: the constant marker stays
        //   visible so operators see what would be masked.
        let rehydration_context = if mint_tokens {
            self.token_deriver
                .as_ref()
                .filter(|_| is_execution_enabled(request.mode))
                .map(|deriver| RehydrationContext {
                    deriver,
                    map: &mut rehydration_map,
                    substitutions: &compiled_profile.substitutions,
                })
        } else {
            None
        };
        let verbatim_unminted_replace = !mint_tokens && is_execution_enabled(request.mode);
        if !budget_exceeded {
            if let Some(budget) = output_budget {
                let bound = output_upper_bound(
                    &request.payload,
                    &resolved_spans,
                    decision.final_action,
                    rehydration_context.is_some(),
                );
                budget.charge_output_bound(bound)?;
            }
        }
        let transform = apply_transforms(
            &request.payload,
            &resolved_spans,
            decision.final_action,
            compiled_profile.profile.mask_visible_suffix,
            verbatim_unminted_replace,
            rehydration_context,
        );
        let executed = ExecutedSummary {
            execution_enabled: is_execution_enabled(request.mode),
            stages_completed: vec![
                "input_normalization".to_string(),
                "recognizer_execution".to_string(),
                "analysis_and_suppression".to_string(),
                "policy_resolution".to_string(),
                "transformation".to_string(),
                "safe_explain".to_string(),
                "audit_summary".to_string(),
            ],
            recognizer_families_executed: recognizer_families_executed(
                &compiled_profile.custom_rules,
                #[cfg(feature = "ner")]
                self.ner.is_some(),
                #[cfg(not(feature = "ner"))]
                false,
            ),
            transform_applied: transform.transformed_fields_count > 0,
        };
        let degraded = DegradedSummary {
            is_degraded: !degraded_reasons.is_empty(),
            reasons: degraded_reasons,
            fail_closed_applied,
            missing_execution_paths: Vec::new(),
        };
        let explain = build_explain_summary(
            &profile_id,
            request.mode,
            &decision,
            &resolved_spans,
            &executed,
            &degraded,
        );
        let audit = build_audit_summary(
            request,
            &profile_id,
            &decision,
            &resolved_spans,
            &executed,
            &degraded,
            started.elapsed(),
        );

        Ok(EvaluationArtifacts {
            profile_id,
            mask_visible_suffix: compiled_profile.profile.mask_visible_suffix,
            hits,
            hit_limit_reached: scan.hit_limit_reached,
            resolved_spans,
            decision,
            transform,
            explain,
            audit,
            executed,
            degraded,
            rehydration: rehydration_map,
        })
    }
}

fn recognizer_families_executed(
    custom_rules: &[CompiledCustomRule],
    ner_enabled: bool,
) -> Vec<String> {
    let mut families = vec!["builtin".to_string()];
    if custom_rules.iter().any(|rule| rule.rule_id.starts_with("deterministic.")) {
        families.push("deterministic".to_string());
    }
    if custom_rules.iter().any(|rule| rule.rule_id.starts_with("custom.")) {
        families.push("custom".to_string());
    }
    if ner_enabled {
        families.push("ner".to_string());
    }
    families
}

fn replay_identity(
    profile_id: &str,
    request: &EvaluateRequest,
    resolved_spans: &[crate::types::ResolvedSpan],
) -> String {
    let mut hasher = DefaultHasher::new();
    profile_id.hash(&mut hasher);
    request.mode.hash(&mut hasher);
    request.path_class.hash(&mut hasher);
    request.effective_language.hash(&mut hasher);
    request.entity_scope_filters.hash(&mut hasher);
    request.recognizer_family_filters.hash(&mut hasher);
    request.allowlist_additions.hash(&mut hasher);

    for span in resolved_spans {
        span.json_pointer.hash(&mut hasher);
        span.start.hash(&mut hasher);
        span.end.hash(&mut hasher);
        span.winning_rule_id.hash(&mut hasher);
        span.category.hash(&mut hasher);
        span.effective_action.hash(&mut hasher);
        span.priority.hash(&mut hasher);
    }

    format!("{:016x}", hasher.finish())
}

fn family_counts(
    hits: &[crate::types::DetectionHit],
    resolved_hits_total: u32,
) -> BTreeMap<String, u32> {
    let mut counts = BTreeMap::from([
        ("normalized_hit".to_string(), hits.len() as u32),
        ("resolved_hit".to_string(), resolved_hits_total),
        ("builtin".to_string(), 0),
        ("custom".to_string(), 0),
        ("deterministic".to_string(), 0),
        ("ner".to_string(), 0),
    ]);

    for hit in hits {
        let key = if hit.rule_id.starts_with("ner.") {
            "ner"
        } else if hit.rule_id.starts_with("deterministic.") {
            "deterministic"
        } else if hit.rule_id.starts_with("custom.") {
            "custom"
        } else {
            "builtin"
        };
        if let Some(value) = counts.get_mut(key) {
            *value += 1;
        }
    }

    counts
}

fn decision_reason_codes(resolved_spans: &[crate::types::ResolvedSpan]) -> Vec<String> {
    resolved_spans.iter().map(|span| format!("winner:{}", span.winning_rule_id)).collect()
}

fn suppressed_candidates_total(resolved_spans: &[crate::types::ResolvedSpan]) -> u32 {
    resolved_spans.iter().map(|span| span.suppressed_rule_ids.len() as u32).sum()
}

fn logical_field_path(pointer: &str) -> String {
    pointer
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(|segment| segment.replace("~1", "/").replace("~0", "~"))
        .collect::<Vec<_>>()
        .join(".")
}

#[cfg(feature = "ner")]
fn should_skip_ner_pointer(
    skip_llm_tools_and_system_for_ner: bool,
    path_class: crate::types::PathClass,
    payload: &serde_json::Value,
    pointer: &str,
) -> bool {
    if !skip_llm_tools_and_system_for_ner {
        return false;
    }

    if path_class != crate::types::PathClass::Llm {
        return false;
    }

    if pointer == "/tools" || pointer.starts_with("/tools/") {
        return true;
    }

    let Some(rest) = pointer.strip_prefix("/messages/") else {
        return false;
    };
    let mut parts = rest.split('/');
    let Some(idx_segment) = parts.next() else {
        return false;
    };
    let Ok(message_idx) = idx_segment.parse::<usize>() else {
        return false;
    };
    let Some(field) = parts.next() else {
        return false;
    };
    if field != "content" {
        return false;
    }

    llm_message_role(payload, message_idx).is_some_and(|role| {
        role.eq_ignore_ascii_case("system") || role.eq_ignore_ascii_case("developer")
    })
}

#[cfg(feature = "ner")]
fn llm_message_role(payload: &serde_json::Value, message_idx: usize) -> Option<&str> {
    payload
        .as_object()
        .and_then(|root| root.get("messages"))
        .and_then(serde_json::Value::as_array)
        .and_then(|messages| messages.get(message_idx))
        .and_then(serde_json::Value::as_object)
        .and_then(|message| message.get("role"))
        .and_then(serde_json::Value::as_str)
}

#[cfg(test)]
#[path = "startup_approval_tests.rs"]
mod startup_approval_tests;

#[cfg(all(test, feature = "ner"))]
#[path = "ner_filter_tests.rs"]
mod ner_filter_tests;

#[cfg(feature = "ner")]
fn looks_like_ner_candidate(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }

    let first_char = match trimmed.chars().next() {
        Some(c) => c,
        None => return false,
    };

    if first_char.is_ascii_digit()
        && (trimmed.contains(':') || trimmed.contains('-') || trimmed.contains('/'))
    {
        return false;
    }

    let mut has_alpha = false;
    for word in trimmed.split_whitespace() {
        for c in word.chars() {
            if c.is_alphabetic() {
                has_alpha = true;
                break;
            }
        }
        if has_alpha {
            break;
        }
    }
    if !has_alpha {
        return false;
    }

    if trimmed.len() < 2 {
        return false;
    }

    true
}

/// Replaces all regex matches in `text` with spaces, preserving byte length.
/// Stripped text has identical byte offsets to the original, so NER spans
/// can be applied directly without remapping.
#[cfg(feature = "ner")]
fn strip_regex_regions(text: &str, patterns: &[regex::Regex]) -> String {
    let mut stripped: Vec<u8> = text.as_bytes().to_vec();
    for re in patterns {
        for mat in re.find_iter(text) {
            for b in &mut stripped[mat.start()..mat.end()] {
                *b = b' ';
            }
        }
    }
    // Only ASCII space bytes are written, so the result is always valid UTF-8.
    String::from_utf8(stripped).expect("replacing ASCII bytes in valid UTF-8 produces valid UTF-8")
}

#[cfg(feature = "ner")]
fn normalize_ner_span_bounds(text: &str, start: usize, end: usize) -> Option<(usize, usize)> {
    if text.is_empty() {
        return None;
    }

    let mut start = start.min(text.len());
    let mut end = end.min(text.len());
    if start >= end {
        return None;
    }

    // NER offsets must be normalized to UTF-8 boundaries before slicing.
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    while end < text.len() && !text.is_char_boundary(end) {
        end += 1;
    }
    if start >= end {
        return None;
    }

    // Some NER models return sub-token pieces for names in mixed-language text.
    // Expand to surrounding token characters to avoid partial-redaction leaks.
    while start > 0 {
        let Some((prev_start, prev_char)) = text[..start].char_indices().next_back() else {
            break;
        };
        if is_sensitive_token_char(prev_char) {
            start = prev_start;
        } else {
            break;
        }
    }

    while end < text.len() {
        let Some(next_char) = text[end..].chars().next() else {
            break;
        };
        if is_sensitive_token_char(next_char) {
            end += next_char.len_utf8();
        } else {
            break;
        }
    }

    (start < end).then_some((start, end))
}

#[cfg(feature = "ner")]
fn is_sensitive_token_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '\'')
}

#[cfg(test)]
#[path = "lib/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "lib/substitution_tests.rs"]
mod substitution_tests;

#[cfg(test)]
#[path = "lib/output_budget_tests.rs"]
mod output_budget_tests;
