//! Restored live SSE response construction.
//!
//! Restoration, optional Responses endpoint conversion and response headers
//! are assembled here so the main streaming handler stays focused on dispatch
//! and policy. Legacy paths never populate forwarded upstream headers.

use std::time::Instant;

use futures_util::StreamExt;
use http::{HeaderMap, StatusCode};
use pokrov_config::UpstreamAuthMode;
use pokrov_core::{rehydrate::RehydrationMap, types::PolicyAction};

use crate::{
    handler::LLMProxyHandler,
    stream::ResponsesChunkConverter,
    types::{
        LLMProxyBody, LLMProxyResponse, RouteResolution, SseBodyStream,
        UpstreamCredentialOrigin, RESPONSES_ENDPOINT,
    },
};

impl LLMProxyHandler {
    /// Builds the restored live SSE response, converting Responses endpoints
    /// and attaching the shared terminal audit and empty legacy headers.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn restored_live_response(
        &self,
        request_id: String,
        endpoint: &'static str,
        profile_id: &str,
        model: &str,
        route: &RouteResolution,
        final_action: PolicyAction,
        total_hits: u32,
        status: StatusCode,
        started: Instant,
        estimated_token_units: u32,
        auth_mode: UpstreamAuthMode,
        credential_origin: UpstreamCredentialOrigin,
        tokenized_spans_total: u32,
        source_stream: SseBodyStream,
        rehydration_map: RehydrationMap,
    ) -> LLMProxyResponse {
        if endpoint == RESPONSES_ENDPOINT {
            let restored_stream = self.rehydrating_byte_stream(
                source_stream,
                rehydration_map,
                self.stream_audit(
                    endpoint,
                    &request_id,
                    profile_id,
                    model,
                    route,
                    final_action,
                    total_hits,
                    status.as_u16(),
                    started,
                    estimated_token_units,
                    auth_mode,
                    credential_origin,
                    tokenized_spans_total,
                ),
            );
            let converted_stream = converting_responses_stream(restored_stream, request_id.clone());
            return LLMProxyResponse {
                request_id,
                status,
                headers: HeaderMap::new(),
                body: LLMProxyBody::SseStream(converted_stream),
            };
        }

        let audit = self.stream_audit(
            endpoint,
            &request_id,
            profile_id,
            model,
            route,
            final_action,
            total_hits,
            status.as_u16(),
            started,
            estimated_token_units,
            auth_mode,
            credential_origin,
            tokenized_spans_total,
        );
        let restored_stream =
            self.rehydrating_byte_stream(source_stream, rehydration_map, audit);
        LLMProxyResponse {
            request_id,
            status,
            headers: HeaderMap::new(),
            body: LLMProxyBody::SseStream(restored_stream),
        }
    }
}

/// Wraps the rehydrated chat-SSE stream with conversion to `/v1/responses`
/// event shape. The converter's pending tail is flushed on end of stream and
/// ahead of a forwarded error so already-received bytes never vanish.
fn converting_responses_stream(stream: SseBodyStream, request_id: String) -> SseBodyStream {
    struct State {
        stream: SseBodyStream,
        converter: ResponsesChunkConverter,
        pending_error: Option<reqwest::Error>,
        done: bool,
    }

    futures_util::stream::unfold(
        State {
            stream,
            converter: ResponsesChunkConverter::new(&request_id),
            pending_error: None,
            done: false,
        },
        |mut state| async move {
            if let Some(error) = state.pending_error.take() {
                // Brief yield so the transport can flush the converter tail
                // before the error aborts the connection.
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                return Some((Err(error), state));
            }
            if state.done {
                return None;
            }
            match state.stream.next().await {
                Some(Ok(chunk)) => {
                    let converted = state.converter.feed(&chunk);
                    Some((Ok(bytes::Bytes::from(converted)), state))
                }
                Some(Err(error)) => {
                    let tail = state.converter.finish();
                    if tail.is_empty() {
                        Some((Err(error), state))
                    } else {
                        state.pending_error = Some(error);
                        Some((Ok(bytes::Bytes::from(tail)), state))
                    }
                }
                None => {
                    let tail = state.converter.finish();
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
