#[path = "common/codex_test_support.rs"]
pub mod codex_test_support;
#[path = "performance/codex_native_overhead.rs"]
mod codex_native_overhead;
#[path = "performance/bootstrap_probes.rs"]
mod bootstrap_probes;
#[path = "performance/hardening_release_overhead_budget.rs"]
mod hardening_release_overhead_budget;
#[path = "common/hardening_test_support.rs"]
pub mod hardening_test_support;
#[path = "performance/llm_proxy_overhead_budget.rs"]
mod llm_proxy_overhead_budget;
#[path = "common/llm_proxy_test_support.rs"]
pub mod llm_proxy_test_support;
// The latency budget is defined for optimized builds: a debug run measures
// unoptimized sanitizer cost on a shared runner and fails on noise.
#[cfg(not(debug_assertions))]
#[path = "performance/llm_sse_tool_argument_overhead.rs"]
mod llm_sse_tool_argument_overhead;
#[path = "performance/mcp_mediation_overhead_budget.rs"]
mod mcp_mediation_overhead_budget;
#[path = "common/mcp_test_support.rs"]
pub mod mcp_test_support;
#[cfg(not(debug_assertions))]
#[path = "common/prompt_guard_baseline_test_support.rs"]
pub mod prompt_guard_baseline_test_support;
#[cfg(not(debug_assertions))]
#[path = "performance/prompt_guard_baseline.rs"]
mod prompt_guard_baseline;

#[cfg(not(debug_assertions))]
#[path = "performance/reversible_substitution_overhead.rs"]
mod reversible_substitution_overhead;
#[path = "performance/responses_proxy_overhead_budget.rs"]
mod responses_proxy_overhead_budget;
#[path = "common/sanitization_analyzer_contract_test_support.rs"]
pub mod sanitization_analyzer_contract_test_support;
#[path = "common/sanitization_deterministic_test_support.rs"]
pub mod sanitization_deterministic_test_support;
#[path = "performance/sanitization_evaluate_latency.rs"]
mod sanitization_evaluate_latency;
#[path = "performance/sanitization_foundation_contract_overhead.rs"]
mod sanitization_foundation_contract_overhead;
#[path = "common/sanitization_foundation_test_support.rs"]
pub mod sanitization_foundation_test_support;
#[cfg(not(debug_assertions))]
#[path = "common/sse_tool_argument_test_support.rs"]
pub mod sse_tool_argument_test_support;
