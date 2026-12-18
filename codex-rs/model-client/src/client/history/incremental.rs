//! Select full or incremental replay, including tool-history fallbacks.

use std::sync::Arc;

use codex_api::ResponseCreateWsRequest;
use codex_api::ResponsesApiRequest;
use codex_api::ResponsesWsRequest;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::models::ResponseItem;
use tokio::sync::oneshot::error::TryRecvError;
use tracing::trace;

use crate::client::{LastResponse, ModelClientSession};
use crate::client_common::Prompt;
use super::{
    VerifiedRequestHistory, WEBSOCKET_HISTORY_NORMALIZATION_POLICY_VERSION,
    responses_request_properties_match, websocket_history_items_match,
};

impl ModelClientSession {
    /// Invalidates request-prefix reuse without discarding a healthy transport.
    ///
    /// Callers use this for compaction, truncation, rollback, reinjection,
    /// history replacement, and any model-visible state change. Reconnects and
    /// request-property/model changes are also guarded locally below.
    pub fn invalidate_incremental_history(&mut self, reason: &'static str) {
        self.prepared_startup_websocket_attempt = None;
        if let Some(baseline) = self.websocket_session.last_request_history.as_ref() {
            trace!(target: "codex_core::client",
                reason,
                history_generation = baseline.generation,
                "invalidating websocket incremental history"
            );
        }
        self.websocket_session.last_request = None;
        self.websocket_session.cached_accepted_ancestry = false;
        self.websocket_session.last_request_history = None;
        self.websocket_session.pending_history = None;
        self.websocket_session.history_seed = None;
        self.websocket_session.last_response_rx = None;
        self.websocket_session.last_response = None;
        self.websocket_session.last_response_from_untraced_warmup = false;
        self.websocket_session.next_history_generation = self
            .websocket_session
            .next_history_generation
            .wrapping_add(1)
            .max(1);
    }

    /// Invalidation for a transport change alone. The conversation is untouched,
    /// so the last proven input stays available to seed the replay's proof; every
    /// provider-held inheritance path is invalidated exactly as above.
    pub(in crate::client) fn invalidate_incremental_history_for_transport(&mut self, reason: &'static str) {
        let seed = self
            .websocket_session
            .proven_history_seed()
            .or_else(|| self.websocket_session.history_seed.take());
        self.invalidate_incremental_history(reason);
        self.websocket_session.history_seed = seed;
    }

    /// Central invalidation for an unknown realized context baseline. This
    /// disables every provider-held inheritance path while retaining a healthy
    /// transport for the next complete request.
    pub fn invalidate_provider_history_inheritance(&mut self, reason: &'static str) {
        self.invalidate_incremental_history(reason);
        // Provider inheritance and local diagnostics have separate lifetimes.
        // Keep the last dispatched measurement (including an unfinished
        // predecessor) so the full replay can report exactly where it diverged.
        // These measurements never authorize previous_response_id reuse.
    }

    fn get_incremental_items_with_history(
        &self,
        request: &ResponsesApiRequest,
        last_response: Option<&LastResponse>,
        allow_empty_delta: bool,
    ) -> Option<(Vec<ResponseItem>, Option<VerifiedRequestHistory>)> {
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

        if let Some(baseline) = self.websocket_session.last_request_history.as_ref()
            && baseline.normalization_policy_version
                == WEBSOCKET_HISTORY_NORMALIZATION_POLICY_VERSION
        {
            // Exact equality above covers the same exhaustive property projection
            // as this fingerprint. The baseline and previous request are installed
            // together, so reserializing the unchanged properties proves nothing new.
            let current_properties_fingerprint = baseline.request_properties_fingerprint;

            let mut expected_prefix = baseline.request_prefix;
            if let Some(response) = last_response
                && let Err(err) = expected_prefix.extend_items(&response.items_added)
            {
                trace!(target: "codex_core::client",
                    ?err,
                    "response-prefix hashing unavailable; using full comparison"
                );
                return self.get_incremental_items_full_compare(
                    previous_request,
                    request,
                    last_response,
                    allow_empty_delta,
                )
                .map(|items| (items, None));
            }
            if request.input.len() < expected_prefix.item_count {
                trace!(target: "codex_core::client", "incremental request failed, incompatible request length");
                return None;
            };
            // Exact normalized comparison proves the unchanged prefix without
            // serializing it again. Extend the already trusted digest only for
            // new response/input items, and carry it through remember().
            let incremental_items = self.get_incremental_items_full_compare(
                previous_request, request, last_response, allow_empty_delta,
            )?;
            let mut prefix = expected_prefix;
            let verified = prefix
                .extend_iter(request.input.iter().skip(expected_prefix.item_count))
                .ok()
                .map(|()| VerifiedRequestHistory {
                    prefix,
                    properties: current_properties_fingerprint,
                });
            return Some((
                incremental_items,
                verified,
            ));
        }

        self.get_incremental_items_full_compare(
            previous_request,
            request,
            last_response,
            allow_empty_delta,
        )
        .map(|items| (items, None))
    }

    /// Correctness fallback for missing/unknown hash state. Compare the
    /// normalized prefix without materializing copies of both histories.
    fn get_incremental_items_full_compare(
        &self,
        previous_request: &ResponsesApiRequest,
        request: &ResponsesApiRequest,
        last_response: Option<&LastResponse>,
        allow_empty_delta: bool,
    ) -> Option<Vec<ResponseItem>> {
        let response_items =
            last_response.map_or(&[][..], |response| response.items_added.as_ref());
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
        if !allow_empty_delta && request.input.len() == previous_len {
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
        let response = self.websocket_session.last_response.clone();
        if response
            .as_ref()
            .is_some_and(|last_response| !last_response.response_id.is_empty())
            && let Some(baseline) = self.websocket_session.last_request_history.as_mut()
        {
            baseline.provider_response_id_established = true;
        }
        response
    }

    fn substitutions_overlap_provider_history(
        &self,
        substitutions: &[codex_conversation::tool_history::ToolHistorySubstitution],
        response: &LastResponse,
        wire_index: impl Fn(usize) -> usize,
    ) -> bool {
        let previous = self.websocket_session.last_request.as_ref();
        let previous_len = previous.map_or(0, |request| request.input.len());
        codex_conversation::tool_history::substitutions_overlap_items(substitutions, |index| {
            let index = wire_index(index);
            if index < previous_len {
                previous.and_then(|request| request.input.get_item(index))
            } else {
                response.items_added.get(index - previous_len)
            }
        })
    }

    pub(in crate::client) async fn prepare_websocket_request(
        &mut self,
        mut payload: ResponseCreateWsRequest,
        request: &ResponsesApiRequest,
        prompt: &Prompt,
        mut build_tool_history_fail_open_request: Option<
            std::pin::Pin<Box<dyn std::future::Future<Output = Result<ResponsesApiRequest>> + Send + '_>>,
        >,
    ) -> Result<(
        ResponsesWsRequest,
        Option<ResponsesApiRequest>,
        Option<VerifiedRequestHistory>,
    )> {
        // Appended context changes the manifest without changing the inherited
        // prefix. The request-property and normalized-prefix checks below are
        // authoritative; a manifest change alone must not discard that proof.
        let tool_history_substitutions = prompt.tool_history_substitutions_for_request(
            /* use_stable_context_fallback */ false,
        );
        // Preparation can be abandoned by admission or steering. Do not make its
        // selected projection sticky or retire the completed predecessor yet.
        let tool_history_fail_open_pending =
            self.tool_history_fail_open_pending && !tool_history_substitutions.is_empty();
        let mut logical_request_override = None;
        if tool_history_fail_open_pending {
            let build_fallback_request =
                build_tool_history_fail_open_request.take().ok_or_else(|| {
                    CodexErr::Fatal(
                        "tool-history fail-open replay is missing its rebuilt request".to_string(),
                    )
                })?;
            let fallback_request = build_fallback_request.await?;
            payload.input = fallback_request.input.clone();
            logical_request_override = Some(fallback_request);
        }
        let last_response = self.get_last_response();
        // A socket reset loses provider ancestry, not the proven wire prefix.
        // Prefer the admitted bounded-output representation only if it restores
        // the entire prior prefix. Never transplant bytes across retirement,
        // source changes or incompatible projections.
        if last_response.is_none() && logical_request_override.is_none()
            && let Some(seed) = self.websocket_session.history_seed.as_ref()
            && !seed.proves_prefix_of(request)
            && let Some(build) = build_tool_history_fail_open_request.take()
        {
            let fallback = build.await?;
            if seed.proves_prefix_of(&fallback) {
                payload.input = fallback.input.clone();
                logical_request_override = Some(fallback);
            }
        }
        let effective_request = logical_request_override.as_ref().unwrap_or(request);
        let Some(last_response) = last_response else {
            return Ok((
                ResponsesWsRequest::ResponseCreate(payload),
                logical_request_override,
                None,
            ));
        };
        if !tool_history_substitutions.is_empty() && !tool_history_fail_open_pending {
            // Substitutions index the prepared conversation, not the wire input.
            // Formatting preserves item positions, but request composition can
            // remove configuration updates and prepend the Responses Lite envelope,
            // which can carry hoisted history items.
            let envelope_len = request.input.prepended_items().len();
            let mut removed_updates = Vec::new();
            if request.input.len() - envelope_len < prompt.input.len() {
                removed_updates.extend(
                    prompt.input.iter().enumerate().filter_map(|(index, item)| {
                        matches!(item, ResponseItem::ConfigurationUpdate { .. }).then_some(index)
                    }),
                );
            }
            let wire_index = |index| {
                request.input.history_wire_index(
                    index - removed_updates.partition_point(|&update| update < index),
                )
            };
            if !codex_conversation::tool_history::substitutions_match_items(
                tool_history_substitutions,
                |index| request.input.get_item(wire_index(index)),
            ) {
                trace!(target: "codex_core::client", "completed-tool substitution metadata did not match request input");
            }
            if self.substitutions_overlap_provider_history(
                tool_history_substitutions,
                &last_response,
                wire_index,
            ) {
                let build_fallback_request =
                    build_tool_history_fail_open_request.take().ok_or_else(|| {
                        CodexErr::Fatal(
                            "tool-history rebase is missing its fail-open request".to_string(),
                        )
                    })?;
                let fallback_request = build_fallback_request.await?;
                debug_assert!(
                    !tool_history_substitutions.iter().any(|substitution| {
                        fallback_request.input.iter().any(|item| {
                            codex_conversation::tool_history::canonical_textual_output_identity(item)
                                .is_some_and(|(call_id, text)| {
                                    call_id == substitution.call_id
                                        && codex_conversation::tool_history::sha256(text.as_bytes())
                                            == substitution.substituted_output_sha256
                                })
                        })
                    }),
                    "tool-history fail-open request retained substituted receipts"
                );
                if let Some((incremental_items, verified_history)) = self
                    .get_incremental_items_with_history(
                        &fallback_request,
                        Some(&last_response),
                        true,
                    )
                    && !last_response.response_id.is_empty()
                {
                    payload.previous_response_id = Some(last_response.response_id.clone());
                    payload.input = incremental_items.into();
                    return Ok((
                        ResponsesWsRequest::ResponseCreate(payload),
                        Some(fallback_request),
                        verified_history,
                    ));
                }
                trace!(target: "codex_core::client", "completed-tool fallback did not match inherited history");
                payload.previous_response_id = None;
                payload.input = fallback_request.input.clone();
                return Ok((
                    ResponsesWsRequest::ResponseCreate(payload),
                    Some(fallback_request),
                    None,
                ));
            }
        }
        let Some((incremental_items, verified_history)) = self.get_incremental_items_with_history(
            effective_request,
            Some(&last_response),
            /*allow_empty_delta*/ true,
        ) else {
            return Ok((
                ResponsesWsRequest::ResponseCreate(payload),
                logical_request_override,
                None,
            ));
        };

        if last_response.response_id.is_empty() {
            trace!(target: "codex_core::client", "incremental request failed, no previous response id");
            return Ok((
                ResponsesWsRequest::ResponseCreate(payload),
                logical_request_override,
                None,
            ));
        }

        Ok((
            ResponsesWsRequest::ResponseCreate(ResponseCreateWsRequest {
                previous_response_id: Some(last_response.response_id.clone()),
                input: incremental_items.into(),
                ..payload
            }),
            logical_request_override,
            verified_history,
        ))
    }
}
