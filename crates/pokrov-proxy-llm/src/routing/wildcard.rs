//! Wildcard route records, longest-prefix matching and prefix substitution.
//!
//! Route model wildcards and prefix aliases share one normalized prefix
//! namespace. A winning wildcard record forwards a route model wildcard
//! unchanged and substitutes the configured model prefix for a prefix alias.

use std::sync::Arc;

use pokrov_config::model::GuardCarrier;

use crate::guards::CompiledGuardPlan;

#[derive(Debug, Clone)]
pub(super) struct WildcardRouteRecord {
    pub(super) provider_id: String,
    /// Index in the configured route list, used only for safe startup
    /// diagnostics. Never model- or client-facing.
    pub(super) config_route_index: usize,
    /// Normalized client-facing prefix matched by wildcard lookup.
    pub(super) prefix: String,
    pub(super) pattern: String,
    /// Configured route model prefix substituted for a prefix alias match.
    pub(super) model_prefix: String,
    /// Whether this record came from a prefix alias rather than the route
    /// model pattern.
    pub(super) prefix_alias: bool,
    pub(super) output_sanitization: bool,
    pub(super) guard_carrier: GuardCarrier,
    pub(super) guard_plan: Option<Arc<CompiledGuardPlan>>,
}

impl WildcardRouteRecord {
    /// Returns the model forwarded upstream for one matched request.
    pub(super) fn canonical_model(&self, requested_model: &str) -> String {
        let trimmed = requested_model.trim();
        if !self.prefix_alias {
            // Model pattern matches preserve the requested model's case.
            return trimmed.to_string();
        }

        // Normalization is ASCII-only, so the normalized matched prefix has
        // the same byte length as its counterpart in the trimmed request.
        let suffix = &trimmed[self.prefix.len()..];
        let mut canonical = String::with_capacity(self.model_prefix.len() + suffix.len());
        canonical.push_str(&self.model_prefix);
        canonical.push_str(suffix);
        canonical
    }
}

/// Wildcard records merged under one normalized prefix, sorted longest first.
#[derive(Debug, Clone)]
pub(super) struct WildcardEntry {
    pub(super) prefix: String,
    pub(super) legacy: Option<WildcardRouteRecord>,
    pub(super) native: [Option<WildcardRouteRecord>; 2],
}

impl WildcardEntry {
    pub(super) fn records(&self) -> impl Iterator<Item = &WildcardRouteRecord> {
        self.legacy.iter().chain(self.native.iter().flatten())
    }

    pub(super) fn pattern(&self) -> Option<&str> {
        self.records().next().map(|record| record.pattern.as_str())
    }
}

/// Returns the longest matching wildcard entry for a normalized model.
pub(super) fn match_wildcard<'a>(
    wildcard_routes: &'a [WildcardEntry],
    normalized_model: &str,
) -> Option<&'a WildcardEntry> {
    // Wildcard entries are sorted by prefix length, so the first match is
    // also the longest match; bare `*` (empty prefix) is the last resort.
    wildcard_routes
        .iter()
        .find(|wildcard| normalized_model.starts_with(&wildcard.prefix))
}
