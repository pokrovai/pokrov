use std::{collections::BTreeMap, fmt};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod foundation;

pub use foundation::{
    foundation_baseline_run_matrix, foundation_baseline_systems, foundation_dataset_inventory,
    foundation_dataset_inventory_missing_metadata, foundation_evaluation_boundaries,
    foundation_evaluation_corpora, foundation_extension_points,
    foundation_phase_one_a_starter_corpus, foundation_quality_gates, foundation_stage_boundaries,
    foundation_starter_corpus_missing_groups, phase_one_en_ru_entity_pack, BaselineRequirementTier,
    BaselineRunRequirement, BaselineSystem, BaselineSystemRecord, DatasetAccessModel,
    DatasetExecutionScope, DatasetInventoryRecord, DatasetRepositoryStatus,
    DefaultOperatorDirection, DetectionMetrics, EntityLanguageRequirement,
    EntityPackCoverageReport, EntityPackDefinition, EntityPackLanguage, EntityRiskClass,
    EvaluationArtifactBoundary, EvaluationArtifactClass, EvaluationCase, EvaluationCaseMode,
    EvaluationCaseSource, EvaluationCorpusDefinition, EvaluationCorpusKind, EvaluationMetricGroups,
    EvaluationReport, EvaluationResult, EvidenceClass, ExtensionPointContract, ExtensionPointKind,
    FoundationExecutionTrace, FoundationTransformResult, HitLocationKind, NormalizedHit,
    OperatorOutcome, ParityMetrics, ParityReport, PipelineStageBoundary, QualityGateDefinition,
    QualityGateLevel, ReadinessScoreboard, RecognizerFamily, ReportOutputKind, ResolvedHit,
    RiskClassDirection, RuntimeMetrics, SecurityMetrics, StageArtifact, StageId,
    StarterCorpusCaseGroup, StarterCorpusDefinition, StarterCorpusVolumeTargets,
    SupportedEntityDefinition, SuppressionStatus, TransformPlan, TransformationMetrics,
    UnsupportedEntityDefinition, ValidationStatus,
};

/// Supported policy actions applied after detection and overlap resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PolicyAction {
    Allow,
    Mask,
    /// Reversible token replacement for rules that provide `[PKV_TOKEN]`, and
    /// for built-in PII hits when selected as the category action.
    #[serde(alias = "pkv")]
    Replace,
    Redact,
    Block,
}

impl PolicyAction {
    /// Returns strictness rank used for deterministic winner selection.
    pub const fn strictness_rank(self) -> u8 {
        match self {
            Self::Allow => 0,
            Self::Mask => 1,
            Self::Replace => 2,
            Self::Redact => 3,
            Self::Block => 4,
        }
    }
}

/// Evaluation execution mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvaluationMode {
    Enforce,
    DryRun,
}

/// Request class used for metadata-only audit context.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PathClass {
    #[default]
    Direct,
    Llm,
    Mcp,
}

/// Supported detection categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetectionCategory {
    Secrets,
    Pii,
    CorporateMarkers,
    Custom,
}

/// Deterministic validator applied to one matched candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeterministicValidatorKind {
    None,
    Luhn,
}

/// Candidate normalization mode applied before deterministic validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeterministicNormalizationMode {
    Preserve,
    Lowercase,
    AlnumLowercase,
}

/// Recognizer-scoped lexical context controls for deterministic pattern hits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeterministicContextPolicy {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub positive_terms: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub negative_terms: Vec<String>,
    #[serde(default = "default_context_score_boost")]
    pub score_boost: i16,
    #[serde(default = "default_context_score_penalty")]
    pub score_penalty: i16,
    pub window: u8,
    pub suppress_on_negative: bool,
}

const fn default_context_score_boost() -> i16 {
    10
}

const fn default_context_score_penalty() -> i16 {
    10
}

/// Deterministic rule kind derived from profile recognizer configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeterministicRuleKind {
    Pattern {
        validator: DeterministicValidatorKind,
        normalization: DeterministicNormalizationMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<DeterministicContextPolicy>,
    },
    DenylistExact,
}

/// Optional deterministic metadata attached to custom rules generated from recognizers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeterministicRuleMetadata {
    pub recognizer_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowlist_exact: Vec<String>,
    pub rule: DeterministicRuleKind,
}

/// Custom detection rule defined by profile configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomRule {
    pub rule_id: String,
    pub category: DetectionCategory,
    pub pattern: String,
    pub action: PolicyAction,
    pub priority: u16,
    pub replacement_template: Option<String>,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deterministic: Option<DeterministicRuleMetadata>,
}

/// Category defaults for built-in rule packs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryActions {
    pub secrets: PolicyAction,
    pub pii: PolicyAction,
    pub corporate_markers: PolicyAction,
    pub custom: PolicyAction,
}

impl CategoryActions {
    /// Returns default action for a category when a built-in hit is detected.
    pub const fn action_for(&self, category: DetectionCategory) -> PolicyAction {
        match category {
            DetectionCategory::Secrets => self.secrets,
            DetectionCategory::Pii => self.pii,
            DetectionCategory::CorporateMarkers => self.corporate_markers,
            DetectionCategory::Custom => self.custom,
        }
    }
}

/// One `action: dictionary` rule of a profile: several literal words that
/// share the rule identity carried by the engine's generated rules.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictionaryRule {
    pub rule_id: String,
    pub category: DetectionCategory,
    pub priority: u16,
    pub enabled: bool,
    pub words: BTreeMap<String, String>,
}

// Word and stand-in text is secret; the manual implementation renders only
// the entry count where the derive would print the whole map.
impl fmt::Debug for DictionaryRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DictionaryRule")
            .field("rule_id", &self.rule_id)
            .field("category", &self.category)
            .field("priority", &self.priority)
            .field("enabled", &self.enabled)
            .field("words", &self.words.len())
            .finish()
    }
}

/// Profile-level policy configuration.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyProfile {
    pub profile_id: String,
    pub mode_default: EvaluationMode,
    pub category_actions: CategoryActions,
    pub mask_visible_suffix: u8,
    #[serde(default = "default_max_hits_per_request")]
    pub max_hits_per_request: u32,
    pub custom_rules: Vec<CustomRule>,
    pub custom_rules_enabled: bool,
    /// Built-in detector IDs suppressed for this profile. The built-ins stay
    /// compiled but emit no hits; custom rules are unaffected.
    #[serde(default)]
    pub disabled_builtin_rules: Vec<String>,
    #[serde(default)]
    pub ner_enabled: bool,
    /// Dictionary rules of the profile. An empty list disables the feature.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dictionary_rules: Vec<DictionaryRule>,
}

impl fmt::Debug for PolicyProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PolicyProfile")
            .field("profile_id", &self.profile_id)
            .field("mode_default", &self.mode_default)
            .field("category_actions", &self.category_actions)
            .field("mask_visible_suffix", &self.mask_visible_suffix)
            .field("max_hits_per_request", &self.max_hits_per_request)
            .field("custom_rules", &self.custom_rules)
            .field("custom_rules_enabled", &self.custom_rules_enabled)
            .field("disabled_builtin_rules", &self.disabled_builtin_rules)
            .field("ner_enabled", &self.ner_enabled)
            // Debug output is loggable: expose only the rule count, never
            // words or stand-in values.
            .field("dictionary_rules", &self.dictionary_rules.len())
            .finish()
    }
}

const fn default_max_hits_per_request() -> u32 {
    4096
}

/// Top-level evaluator configuration shared with runtime bootstrap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvaluatorConfig {
    pub default_profile: String,
    pub profiles: BTreeMap<String, PolicyProfile>,
    /// Key material for deterministic `[PKV_TOKEN]` derivation. Never
    /// serialized: resolved from env/file secret refs at bootstrap only.
    #[serde(skip)]
    pub rehydration_key: Option<String>,
}

/// Public request passed from API layer into sanitization engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvaluateRequest {
    pub request_id: String,
    pub profile_id: String,
    pub mode: EvaluationMode,
    pub payload: Value,
    pub path_class: PathClass,
    pub effective_language: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entity_scope_filters: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recognizer_family_filters: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowlist_additions: Vec<String>,
}

/// Raw detection hit before overlap resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectionHit {
    pub rule_id: String,
    pub category: DetectionCategory,
    pub json_pointer: String,
    pub start: usize,
    pub end: usize,
    pub action: PolicyAction,
    pub priority: u16,
    pub replacement_template: Option<String>,
}

/// Retained hits from one detection scan plus its cap completeness.
///
/// `hit_limit_reached` is true when the profile's fine-grained hit cap was
/// exhausted and at least one remaining qualifying fragment was coalesced
/// into a tail hit. Coverage of qualifying fragments is still complete: the
/// cap bounds fine-grained hits only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectionScan {
    pub hits: Vec<DetectionHit>,
    pub hit_limit_reached: bool,
}

/// Non-overlapping span after deterministic overlap resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSpan {
    pub json_pointer: String,
    pub start: usize,
    pub end: usize,
    pub winning_rule_id: String,
    pub category: DetectionCategory,
    pub effective_action: PolicyAction,
    pub priority: u16,
    pub replacement_template: Option<String>,
    pub suppressed_rule_ids: Vec<String>,
}

/// Deterministic policy decision based on resolved spans.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvaluateDecision {
    pub final_action: PolicyAction,
    pub rule_hits_total: u32,
    pub deterministic_candidates_total: u32,
    pub suppressed_candidates_total: u32,
    pub hits_by_category: BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub hits_by_family: BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reason_codes: Vec<String>,
    pub resolved_locations: Vec<ResolvedLocationRecord>,
    pub replay_identity: String,
}

/// Supported resolved location classes shared by text and structured inputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolvedLocationKind {
    TextSpan,
    JsonField,
    LogicalField,
}

/// Serializable metadata-only resolved location view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedLocationRecord {
    pub location_kind: ResolvedLocationKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub json_pointer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logical_field_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<usize>,
    pub category: DetectionCategory,
    pub effective_action: PolicyAction,
}

/// Result of applying transform actions to JSON string leaves.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TransformResult {
    pub final_action: PolicyAction,
    pub sanitized_payload: Option<Value>,
    pub blocked: bool,
    pub transformed_fields_count: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transform_metadata: Vec<String>,
}

/// Explainability category summary without raw fragments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplainCategory {
    pub category: DetectionCategory,
    pub hits: u32,
    pub effective_action: PolicyAction,
}

/// Explainability payload returned to API consumers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplainSummary {
    pub profile_id: String,
    pub mode: EvaluationMode,
    pub final_action: PolicyAction,
    pub categories: Vec<ExplainCategory>,
    pub rule_hits_total: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub family_counts: BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub entity_counts: BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reason_codes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub confidence_buckets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provenance_summary: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub degradation_markers: Vec<String>,
}

/// Metadata-only audit event safe for logs and counters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditSummary {
    pub request_id: String,
    pub profile_id: String,
    pub mode: EvaluationMode,
    pub final_action: PolicyAction,
    pub rule_hits_total: u32,
    pub hits_by_category: BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub counts_by_family: BTreeMap<String, u32>,
    pub duration_ms: u64,
    pub path_class: PathClass,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub degradation_metadata: Vec<String>,
}

/// Metadata-only execution section reused by runtime and evaluation consumers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutedSummary {
    pub execution_enabled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stages_completed: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recognizer_families_executed: Vec<String>,
    pub transform_applied: bool,
}

/// Metadata-only degraded execution section reused by all consumers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DegradedSummary {
    pub is_degraded: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
    pub fail_closed_applied: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_execution_paths: Vec<String>,
}

/// Final evaluate response generated by the core pipeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvaluateResult {
    pub request_id: String,
    pub profile_id: String,
    pub mode: EvaluationMode,
    pub decision: EvaluateDecision,
    pub transform: TransformResult,
    pub explain: ExplainSummary,
    pub audit: AuditSummary,
    pub executed: ExecutedSummary,
    pub degraded: DegradedSummary,
}

/// Core evaluation errors mapped to API response codes by adapter layer.
#[derive(Debug, thiserror::Error)]
pub enum EvaluateError {
    #[error("invalid profile '{0}'")]
    InvalidProfile(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("runtime failure: {0}")]
    RuntimeFailure(String),
}

/// Error returned by the budgeted evaluation entry point.
///
/// The public [`EvaluateError`] enum intentionally keeps its original
/// variants so existing exhaustive callers keep compiling. Budget exhaustion
/// is reported only by `evaluate_with_output_budget`, which fails closed before
/// another replacement template or transformed payload is materialized.
#[derive(Debug)]
pub enum EvaluateWithBudgetError {
    /// The underlying evaluation failed before a budget was exhausted.
    Evaluation(EvaluateError),
    /// A retained replacement template or the transformed output bound would
    /// exceed the caller-provided budget.
    OutputBudgetExceeded,
}

impl std::fmt::Display for EvaluateWithBudgetError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Evaluation(error) => std::fmt::Display::fmt(error, formatter),
            Self::OutputBudgetExceeded => formatter.write_str("output budget exceeded"),
        }
    }
}

impl std::error::Error for EvaluateWithBudgetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Evaluation(error) => Some(error),
            Self::OutputBudgetExceeded => None,
        }
    }
}

impl From<EvaluateError> for EvaluateWithBudgetError {
    fn from(error: EvaluateError) -> Self {
        Self::Evaluation(error)
    }
}

/// Private marker for an exhausted caller budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OutputBudgetExceeded;

/// Caller-supplied cap for output expansion materialized by one evaluation.
///
/// Detection charges every configured replacement template it retains before
/// copying it. The pre-transform check then charges the portion of the
/// conservative rendered-string upper bound not already covered by those
/// copies, so the limit bounds each materialization phase without
/// double-counting template bytes that later appear in the output. It is a
/// peak-phase cap, not the sum of transient copies and the rendered payload.
#[derive(Debug)]
pub(crate) struct OutputBudget {
    limit: usize,
    used: usize,
}

impl OutputBudget {
    pub(crate) fn new(limit: usize) -> Self {
        Self { limit, used: 0 }
    }

    /// Charges bytes that are about to be materialized as one hit's
    /// configured replacement template.
    pub(crate) fn charge(&mut self, bytes: usize) -> Result<(), OutputBudgetExceeded> {
        let next = self.used.checked_add(bytes).ok_or(OutputBudgetExceeded)?;
        if next > self.limit {
            return Err(OutputBudgetExceeded);
        }
        self.used = next;
        Ok(())
    }

    /// Charges a conservative transformed-output bound, counting only the
    /// portion above bytes already charged for retained template copies.
    pub(crate) fn charge_output_bound(&mut self, bound: usize) -> Result<(), OutputBudgetExceeded> {
        let already_charged = self.used.min(bound);
        self.charge(bound - already_charged)
    }

    #[cfg(test)]
    pub(crate) fn used(&self) -> usize {
        self.used
    }
}
