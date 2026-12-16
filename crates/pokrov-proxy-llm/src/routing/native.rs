//! Slot-aware native route selection and credential-shape mode preflight.
//!
//! The winning entry keeps the existing exact-then-longest-wildcard rule. The
//! credential shape only selects among the native records of that entry:
//! a single claimant keeps its mode binding for both shapes, while a dual
//! claim selects the record whose configured mode matches the shape (or the
//! inherited record when the explicit claimant has the opposite mode).

use pokrov_config::UpstreamAuthMode;

use crate::{errors::LLMProxyError, types::RouteResolution};

use super::{MatchedRoute, ProviderRouteTable, NATIVE_UNMATCHED_MODEL_LABEL};

impl ProviderRouteTable {
    /// Resolves a route for the native Codex Responses endpoints for one
    /// credential shape.
    pub fn resolve_codex(
        &self,
        request_id: &str,
        model: &str,
        shape: UpstreamAuthMode,
    ) -> Result<RouteResolution, LLMProxyError> {
        let Some(matched) = self.match_native(model, shape) else {
            return Err(LLMProxyError::model_not_routed(
                request_id,
                NATIVE_UNMATCHED_MODEL_LABEL,
            ));
        };
        self.provider_resolution(request_id, model, matched, true)
    }

    /// Returns the winning native provider's effective upstream auth mode
    /// without exposing or copying credentials. `None` means the model is not
    /// claimed by a native provider; unavailable native winners still report
    /// their effective mode.
    pub(crate) fn codex_auth_mode_for_model(
        &self,
        model: &str,
        global: UpstreamAuthMode,
        shape: UpstreamAuthMode,
    ) -> Option<UpstreamAuthMode> {
        let matched = self.match_native(model, shape)?;
        let provider = self.providers.get(matched.provider_id())?;
        provider
            .codex_passthrough
            .then(|| provider.upstream_auth_mode.unwrap_or(global))
    }

    /// Selects the native record of the winning entry for a credential shape.
    ///
    /// A single native claim keeps its record for both shapes so request
    /// validation applies the existing strict mode contract. A dual claim
    /// picks the record whose configured mode equals the shape, else the
    /// inherited record when the other claimant is explicitly the opposite.
    fn match_native(&self, model: &str, shape: UpstreamAuthMode) -> Option<MatchedRoute<'_>> {
        let entry = self.match_entry(model)?;
        let [first, second] = entry.native_candidates();
        match (first, second) {
            (Some(record), None) | (None, Some(record)) => Some(record),
            (Some(first), Some(second)) => {
                let mode_of = |record: &MatchedRoute<'_>| {
                    self.providers
                        .get(record.provider_id())
                        .map(|provider| provider.upstream_auth_mode)
                };
                if mode_of(&first) == Some(Some(shape)) {
                    Some(first)
                } else if mode_of(&second) == Some(Some(shape)) {
                    Some(second)
                } else if mode_of(&first) == Some(None) {
                    Some(first)
                } else if mode_of(&second) == Some(None) {
                    Some(second)
                } else {
                    None
                }
            }
            (None, None) => None,
        }
    }
}
