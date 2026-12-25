//! Owns which input representation one request sends: projected, tool-history replay
//! or stable-context fallback.

use codex_api::ResponseCreateWsRequest;
use codex_api::ResponsesApiRequest;
use codex_api::ResponsesWsRequest;
use codex_protocol::config_types::ReasoningSummary as ReasoningSummaryConfig;
use codex_protocol::error::Result;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use tracing::trace;

use crate::client::CurrentClientSetup;
use crate::client::ModelClientSession;
use crate::client::history::VerifiedRequestHistory;
use crate::client_common::Prompt;
use crate::client_common::SelectedInputRepresentation;
use crate::responses_metadata::CodexResponsesMetadata;

/// Everything a logical request is rebuilt from when its representation changes.
#[derive(Clone, Copy)]
pub(super) struct RequestInputs<'a> {
    pub(super) prompt: &'a Prompt,
    pub(super) model_info: &'a ModelInfo,
    pub(super) effort: &'a Option<ReasoningEffortConfig>,
    pub(super) summary: ReasoningSummaryConfig,
    pub(super) service_tier: &'a Option<String>,
    pub(super) responses_metadata: &'a CodexResponsesMetadata,
}

pub(super) struct SelectedPayload {
    pub(super) ws_request: ResponsesWsRequest,
    /// The full logical request behind `ws_request`, in the same representation.
    pub(super) request: ResponsesApiRequest,
    pub(super) selected_representation: SelectedInputRepresentation,
    /// Present only while the payload still inherits a proven predecessor.
    pub(super) verified_history: Option<VerifiedRequestHistory>,
}

impl ModelClientSession {
    pub(super) async fn select_history_payload(
        &mut self,
        inputs: RequestInputs<'_>,
        client_setup: &CurrentClientSetup,
        mut request: ResponsesApiRequest,
        mut selected_representation: SelectedInputRepresentation,
        ws_payload: ResponseCreateWsRequest,
    ) -> Result<SelectedPayload> {
        let RequestInputs {
            prompt,
            model_info,
            effort,
            summary,
            service_tier,
            responses_metadata,
        } = inputs;
        // Resolve the predecessor before constructing the lazy fallback builder.
        self.resolve_pending_websocket_history().await;
        let tool_history_substitutions = prompt.tool_history_substitutions_for_request(
            /* use_stable_context_fallback */ false,
        );
        let tool_history_replay = SelectedInputRepresentation::BothFallbacks;
        let build_tool_history_fail_open_request: Option<
            std::pin::Pin<Box<dyn std::future::Future<Output = Result<ResponsesApiRequest>> + Send + '_>>,
        > = if tool_history_substitutions.is_empty() {
            None
        } else {
            let client = self.client.clone();
            let fallback_setup = client_setup;
            let fallback_effort = effort.clone();
            let fallback_service_tier = service_tier.clone();
            let comparison_options = request.prompt_cache_options.clone();
            Some(Box::pin(async move {
                let mut fallback_request = client.build_responses_request(
                    fallback_setup,
                    prompt,
                    model_info,
                    fallback_effort,
                    summary,
                    fallback_service_tier,
                    responses_metadata,
                    tool_history_replay,
                ).await?;
                fallback_request.prompt_cache_options = comparison_options;
                client.prepare_response_items_for_request(&mut fallback_request.input);
                Ok(fallback_request)
            }))
        };
        let (mut ws_request, tool_history_fail_open_override, mut verified_history) =
            self.prepare_websocket_request(
                ws_payload,
                &request,
                prompt,
                build_tool_history_fail_open_request,
            ).await?;
        if let Some(fallback_request) = tool_history_fail_open_override {
            request = fallback_request;
            selected_representation = tool_history_replay;
        }
        let inherited_stable_context_matches = self
            .websocket_session
            .last_request_history
            .as_ref()
            .is_some_and(|baseline| {
                baseline.stable_context_fingerprint
                    == prompt.stable_context_manifest.fingerprint()
            });
        let ResponsesWsRequest::ResponseCreate(final_payload) = &mut ws_request;
        if final_payload.previous_response_id.is_some()
            && !inherited_stable_context_matches
            && verified_history.is_none()
        {
            trace!(target: "codex_core::client", "discarding unproven provider inheritance before stable-context dispatch");
            final_payload.previous_response_id = None;
            // A replay that already removed tool-history substitutions must
            // stay unreplaced when we also discard provider inheritance.
            if !selected_representation.uses_tool_history_fallback() {
                selected_representation = SelectedInputRepresentation::StableContextFallback;
                let mut fallback_request = self.client.build_responses_request(
                    client_setup,
                    prompt,
                    model_info,
                    effort.clone(),
                    summary,
                    service_tier.clone(),
                    responses_metadata,
                    selected_representation,
                ).await?;
                fallback_request.prompt_cache_options = request.prompt_cache_options.clone();
                self.client
                    .prepare_response_items_for_request(&mut fallback_request.input);
                request = fallback_request;
            }
            final_payload.input = request.input.clone();
            verified_history = None;
        }
        Ok(SelectedPayload {
            ws_request,
            request,
            selected_representation,
            verified_history,
        })
    }
}
