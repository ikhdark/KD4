//! Select full or incremental replay.

use std::sync::Arc;

use codex_api::ResponseCreateWsRequest;
use codex_api::ResponsesApiRequest;
use codex_protocol::models::ResponseItem;
use tokio::sync::oneshot::error::TryRecvError;
use tracing::trace;

use crate::client::{LastResponse, ModelClientSession};
use super::{responses_request_properties_match, websocket_history_items_match};

impl ModelClientSession {
    /// Stops inheriting the provider's copy of the history without discarding a
    /// healthy transport: the next request replays its complete input.
    ///
    /// Callers use this for compaction, truncation, rollback, reinjection,
    /// history replacement, an unknown realized context baseline, a transport
    /// change, and any model-visible state change. Request-property and model
    /// changes are also guarded locally below. Local diagnostics keep the last
    /// dispatched measurement, so the full replay can report where it diverged.
    pub fn invalidate_incremental_history(&mut self, reason: &'static str) {
        if self.websocket_session.last_request.is_some() {
            trace!(target: "codex_core::client", reason, "invalidating websocket incremental history");
        }
        self.websocket_session.last_request = None;
        self.websocket_session.cached_accepted_ancestry = false;
        self.websocket_session.last_response_rx = None;
        self.websocket_session.last_response = None;
    }

    /// The input items after the previous request and its response, if both are
    /// an exact prefix of `request`.
    fn incremental_items(
        &self,
        request: &ResponsesApiRequest,
        last_response: &LastResponse,
    ) -> Option<Vec<ResponseItem>> {
        let previous_request = self.websocket_session.last_request.as_ref()?;
        // Responses Lite carries the catalog in input, where the prefix check
        // still protects it. Tool choice gates the current frame, not the
        // previously processed input. Restore tools only after a completed,
        // accepted turn that actually supplied a catalog.
        let tool_choice_transition = match (
            previous_request.tool_choice.as_str(),
            request.tool_choice.as_str(),
        ) {
            ("auto", "none") => true,
            ("none", "auto") => self.websocket_session.cached_accepted_ancestry
                && previous_request.input.prepended_items().iter().any(|item| {
                    matches!(item, ResponseItem::AdditionalTools { tools, .. } if !tools.is_empty())
                }),
            _ => false,
        };
        if !responses_request_properties_match(previous_request, request)
            || (previous_request.tool_choice != request.tool_choice && !tool_choice_transition)
        {
            trace!(target: "codex_core::client", "incremental request failed, websocket reuse properties didn't match");
            return None;
        }

        let response_items = last_response.items_added.as_ref();
        let previous_len = previous_request
            .input
            .len()
            .checked_add(response_items.len())?;
        if request.input.len() < previous_len {
            trace!(target: "codex_core::client", "incremental request failed, incompatible request length");
            return None;
        };
        if !previous_request
            .input
            .iter()
            .chain(response_items)
            .zip(request.input.iter().take(previous_len))
            .all(|(previous, current)| websocket_history_items_match(previous, current))
        {
            trace!(target: "codex_core::client", "incremental request failed, items didn't match");
            return None;
        }
        Some(request.input.iter().skip(previous_len).cloned().collect())
    }

    pub(in crate::client) fn get_last_response(&mut self) -> Option<Arc<LastResponse>> {
        if let Some(receiver) = self.websocket_session.last_response_rx.as_mut() {
            match receiver.try_recv() {
                Ok(response) => {
                    self.websocket_session.last_response = Some(Arc::new(response));
                    self.websocket_session.last_response_rx = None;
                }
                Err(TryRecvError::Closed) => self.websocket_session.last_response_rx = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        self.websocket_session.last_response.clone()
    }

    /// Continue the previous response when the provider holds an exact prefix of
    /// `request`; otherwise `payload` keeps the complete input.
    pub(in crate::client) fn prepare_websocket_request(
        &mut self,
        payload: ResponseCreateWsRequest,
        request: &ResponsesApiRequest,
    ) -> ResponseCreateWsRequest {
        let Some(last_response) = self.get_last_response() else {
            return payload;
        };
        let Some(incremental_items) = self.incremental_items(request, &last_response) else {
            return payload;
        };
        if last_response.response_id.is_empty() {
            trace!(target: "codex_core::client", "incremental request failed, no previous response id");
            return payload;
        }
        ResponseCreateWsRequest {
            previous_response_id: Some(last_response.response_id.clone()),
            input: incremental_items.into(),
            ..payload
        }
    }
}
