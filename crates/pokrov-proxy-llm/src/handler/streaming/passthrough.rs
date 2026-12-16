//! Live passthrough stream assembly for the LLM proxy.
//!
//! This module owns the per-chunk SSE rehydration wrapper and delegates the
//! deferred terminal audit to [`audit::StreamAuditContext`]. Chat Completions
//! streams additionally enable the tool-argument mode of the shared byte
//! driver; every other endpoint keeps the default event-or-text driver.

use std::time::Instant;

use futures_util::StreamExt;
use pokrov_config::UpstreamAuthMode;
use pokrov_core::{
    rehydrate::{RehydrationMap, SseStreamRehydrator},
    types::PolicyAction,
};

use crate::types::{RouteResolution, SseBodyStream, UpstreamCredentialOrigin};

use super::super::{support::mode_as_str, LLMProxyHandler};

/// Deferred terminal accounting shared by passthrough and live sanitized
/// streams.
mod audit;
pub(in crate::handler) use audit::{StreamAuditContext, StreamEnd};

/// Client-visible endpoint that carries modern Chat Completions tool calls.
/// Tool-argument restoration must never run for the Responses compatibility
/// endpoint, which reuses the same handler internals.
const CHAT_COMPLETIONS_ENDPOINT: &str = "/v1/chat/completions";

impl LLMProxyHandler {
    /// Builds the deferred terminal-audit context carried inside a passthrough
    /// or live sanitized Chat stream. The input action and hit totals seed the
    /// record; policy and restoration observations arrive as the body drains.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn stream_audit(
        &self,
        endpoint: &'static str,
        request_id: &str,
        profile_id: &str,
        model: &str,
        route: &RouteResolution,
        final_action: PolicyAction,
        total_hits: u32,
        upstream_status: u16,
        started: Instant,
        estimated_token_units: u32,
        auth_mode: UpstreamAuthMode,
        credential_origin: UpstreamCredentialOrigin,
        tokenized_spans_total: u32,
    ) -> StreamAuditContext {
        StreamAuditContext::new(
            request_id.to_string(),
            endpoint,
            profile_id.to_string(),
            Some(route.provider_id.clone()),
            model.to_string(),
            final_action,
            total_hits,
            Some(upstream_status),
            started,
            estimated_token_units,
            mode_as_str(auth_mode),
            credential_origin,
            tokenized_spans_total,
            self.metrics.clone(),
        )
    }

    /// Wraps a passthrough byte stream with SSE-aware `[PKV_TOKEN]`
    /// restoration. The terminal audit is emitted exactly once by the
    /// context's explicit finish or its cancellation fallback.
    ///
    /// The Chat Completions driver is selected only after the empty-map fast
    /// path: without request tokens there is nothing to restore and the raw
    /// stream must pass through untouched. That legacy path explicitly records
    /// completion before returning the untouched stream; it is not a
    /// cancellation.
    pub(super) fn rehydrating_byte_stream(
        &self,
        stream: SseBodyStream,
        map: RehydrationMap,
        audit: StreamAuditContext,
    ) -> SseBodyStream {
        rehydrate_passthrough_stream(stream, map, audit)
    }
}

/// Shared passthrough wrapper body, free of handler state so terminal audit
/// transitions can be exercised directly.
pub(super) fn rehydrate_passthrough_stream(
    stream: SseBodyStream,
    map: RehydrationMap,
    mut audit: StreamAuditContext,
) -> SseBodyStream {
    if map.is_empty() {
        // Nothing can be restored. The legacy passthrough path emitted its
        // terminal record synchronously when the wrapper was built; keep that
        // behavior and explicitly record completion rather than relying on
        // Drop, which would mislabel the stream as a client cancellation.
        audit.finish(StreamEnd::Complete);
        return stream;
    }

    let rehydrator = if audit.endpoint() == CHAT_COMPLETIONS_ENDPOINT {
        SseStreamRehydrator::new_chat_completions(map)
    } else {
        SseStreamRehydrator::new(map)
    };

    struct State {
        stream: SseBodyStream,
        rehydrator: SseStreamRehydrator,
        audit: StreamAuditContext,
        pending_error: Option<reqwest::Error>,
        done: bool,
    }

    impl State {
        // The rehydrator reports cumulative totals. The audit context charges
        // metric hooks by positive deltas and snapshots the latest report for
        // the terminal record.
        fn report(&mut self) {
            self.audit.observe_restoration(self.rehydrator.report());
        }
    }

    futures_util::stream::unfold(
        State { stream, rehydrator, audit, pending_error: None, done: false },
        move |mut state| async move {
            if let Some(error) = state.pending_error.take() {
                // Brief yield so the transport can flush the just-emitted
                // buffered tail before the error aborts the connection.
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                state.audit.finish(StreamEnd::TransportError);
                return Some((Err(error), state));
            }
            if state.done {
                return None;
            }
            match state.stream.next().await {
                Some(Ok(chunk)) => {
                    let emitted = state.rehydrator.feed(&chunk);
                    state.report();
                    Some((Ok(bytes::Bytes::from(emitted)), state))
                }
                Some(Err(error)) => {
                    // Buffered bytes and pending token-prefix carries must
                    // reach the client before the error propagates.
                    let tail = state.rehydrator.drain();
                    state.report();
                    if tail.is_empty() {
                        state.audit.finish(StreamEnd::TransportError);
                        Some((Err(error), state))
                    } else {
                        state.pending_error = Some(error);
                        Some((Ok(bytes::Bytes::from(tail)), state))
                    }
                }
                None => {
                    let tail = state.rehydrator.finish();
                    state.report();
                    state.audit.finish(StreamEnd::Complete);
                    if tail.is_empty() {
                        None
                    } else {
                        state.done = true;
                        Some((Ok(bytes::Bytes::from(tail)), state))
                    }
                }
            }
        },
    )
    .filter(|item| {
        std::future::ready(match item {
            Ok(bytes) => !bytes.is_empty(),
            Err(_) => true,
        })
    })
    .boxed()
}
