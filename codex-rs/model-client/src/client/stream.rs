//! Logical sampling requests, retry accounting and prewarm stream entry points.

use std::sync::Arc;

use codex_otel::ModelAttemptRequestKind;
use codex_otel::SessionTelemetry;
use codex_otel::current_span_w3c_trace_context;
use codex_protocol::config_types::ReasoningSummary as ReasoningSummaryConfig;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::models::CLIENT_TOOL_EXECUTION;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use futures::StreamExt;
use tracing::warn;

use crate::client_common::Prompt;
use crate::client_common::ResponseEvent;
use crate::client_common::ResponseStream;
use crate::responses_metadata::CodexResponsesMetadata;
use super::transport::websocket_setup_fingerprint;
use super::{AttemptPreparedCallback, ModelClientSession, new_sampling_request_id};

impl ModelClientSession {
    /// Kind of the logical sampling request this dispatch carries. Compaction shares the
    /// turn's session but is not a sampling step, so it never advances the sequence.
    fn next_logical_request_kind(
        &mut self,
        responses_metadata: &CodexResponsesMetadata,
    ) -> ModelAttemptRequestKind {
        let request_kind = if self.logical_sampling_request_count == 0 {
            ModelAttemptRequestKind::Initial
        } else {
            ModelAttemptRequestKind::Continuation
        };
        let counted = !matches!(
            responses_metadata.request_kind,
            Some(crate::responses_metadata::CodexResponsesRequestKind::Compaction(_))
        );
        if counted {
            self.logical_sampling_request_count =
                self.logical_sampling_request_count.saturating_add(1);
        }
        self.last_logical_request_counted = counted;
        request_kind
    }

    /// The turn's outer recovery re-dispatches the same logical sampling request. Keep the
    /// failed dispatch's Initial/Continuation kind instead of counting another step.
    pub fn note_logical_request_replay(&mut self) {
        if std::mem::take(&mut self.last_logical_request_counted) {
            self.logical_sampling_request_count =
                self.logical_sampling_request_count.saturating_sub(1);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn prewarm_websocket(
        &mut self,
        prompt: &Prompt,
        model_info: &ModelInfo,
        session_telemetry: &SessionTelemetry,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &CodexResponsesMetadata,
    ) -> Result<()> {
        self.finish_websocket_preconnect().await?;
        if self.websocket_session.last_request.is_some() {
            return Ok(());
        }

        match self
            .stream_responses_websocket(
                prompt,
                model_info,
                session_telemetry,
                "",
                ModelAttemptRequestKind::Initial,
                effort,
                summary,
                service_tier,
                responses_metadata,
                /*warmup*/ true,
                current_span_w3c_trace_context(),
                None,
            )
            .await
        {
            Ok(mut stream) => {
                // Wait for the v2 warmup request to complete before sending the first turn request.
                while let Some(event) = stream.next().await {
                    match event {
                        Ok(ResponseEvent::Completed { .. }) => return Ok(()),
                        Err(err) => return Err(err),
                        _ => {}
                    }
                }
                Err(CodexErr::Stream(
                    "stream closed before response.completed".to_string(),
                    None,
                ))
            }
            Err(err) => Err(err),
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// Streams a single model request over Responses WebSocket.
    pub async fn stream(
        &mut self,
        prompt: &Prompt,
        model_info: &ModelInfo,
        session_telemetry: &SessionTelemetry,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &CodexResponsesMetadata,
    ) -> Result<ResponseStream> {
        // Compaction shares the retry owner and may consume a turn's startup
        // dial before sampling. Other callers retain their ordinary connection
        // attempt after speculation, even when retries are disabled.
        let compaction_owns_retry = matches!(
            responses_metadata.request_kind,
            Some(crate::responses_metadata::CodexResponsesRequestKind::Compaction(_))
        );
        if !compaction_owns_retry
            && let Err(error) = self.finish_websocket_preconnect().await
        {
            warn!(target: "codex_core::client", "standalone websocket preconnect failed; connecting at dispatch: {error:#}");
        }
        self.stream_with_attempt_prepared_inner(
            prompt,
            model_info,
            session_telemetry,
            effort,
            summary,
            service_tier,
            responses_metadata,
            None,
            false,
            compaction_owns_retry,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub fn stream_with_attempt_prepared<'a>(
        &'a mut self,
        prompt: &'a Prompt,
        model_info: &'a ModelInfo,
        session_telemetry: &'a SessionTelemetry,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &'a CodexResponsesMetadata,
        attempt_prepared: Option<AttemptPreparedCallback>,
    ) -> impl std::future::Future<Output = Result<ResponseStream>> + 'a {
        self.stream_with_attempt_prepared_inner(
            prompt,
            model_info,
            session_telemetry,
            effort,
            summary,
            service_tier,
            responses_metadata,
            attempt_prepared,
            true,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn stream_with_attempt_prepared_inner<'a>(
        &'a mut self,
        prompt: &'a Prompt,
        model_info: &'a ModelInfo,
        session_telemetry: &'a SessionTelemetry,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &'a CodexResponsesMetadata,
        attempt_prepared: Option<AttemptPreparedCallback>,
        turn_scoped: bool,
        compaction_owns_retry: bool,
    ) -> impl std::future::Future<Output = Result<ResponseStream>> + 'a {
        // A pending steer can win the biased select before the request is polled.
        self.request_entered_transport = false;
        // Construct the transport future outside the caller's polling frame;
        // the dispatch owner already heap-pins its input on this same task.
        codex_http_client::with_request_dispatch_scope(async move {
            // A receipt is valid only for this immediate ordinary dispatch.
            self.preconnect_failure_credit = false;
            self.dispatched_account = None;
            self.stream_retry_source = None;
            self.last_logical_request_counted = false;
            // Adopt a same-transport preconnect only if it is still usable. A failed
            // speculative dial has not dispatched a prompt.
            let failed_preconnect_setup =
                if let Err(error) = self.finish_websocket_preconnect().await {
                    warn!(target: "codex_core::client", "turn websocket preconnect failed: {error:#}");
                    let failed_setup = self.preconnect_failure_setup.take().and_then(|setup| {
                        setup
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take()
                    });
                    let honor_preconnect_failure =
                        turn_scoped || (compaction_owns_retry && Self::has_pending_websocket_retry_advice(&error));
                    if honor_preconnect_failure
                        && let Some(failed_setup) = failed_setup
                    {
                        let current = self.client.current_client_setup().await?;
                        if websocket_setup_fingerprint(
                            &current.api_provider,
                            current.api_auth.as_ref(),
                            current.include_attestation,
                        )
                            == Some(failed_setup)
                        {
                            // Let the ordinary retry owner charge this same-setup failure without a second handshake.
                            return Err(error);
                        }
                    }
                    // Only sampling credited ordinary speculative failures.
                    // Without live advice compaction still just redials.
                    if turn_scoped { failed_setup } else { None }
                } else {
                    self.preconnect_failure_setup.take();
                    None
                };
            self.failed_websocket_setup = None;
            let sampling_request_id = new_sampling_request_id();
            let request_kind = self.next_logical_request_kind(responses_metadata);
            let request_trace = current_span_w3c_trace_context();
            let result = Box::pin(self.stream_responses_websocket(
                prompt,
                model_info,
                session_telemetry,
                &sampling_request_id,
                request_kind,
                effort,
                summary,
                service_tier,
                responses_metadata,
                /*warmup*/ false,
                request_trace,
                attempt_prepared,
            )).await;
            if result.is_err() {
                // Do not transfer failures across auth/provider transitions or
                // credit an error that followed a successful handshake.
                self.preconnect_failure_credit = failed_preconnect_setup.is_some()
                    && failed_preconnect_setup == self.failed_websocket_setup;
            }
            result
        })
    }

    pub fn effective_input(&self) -> Option<&[ResponseItem]> {
        self.effective_input.as_ref().map(|input| input.as_ref())
    }

    /// Fail closed on any new catalog kind, including tools dynamically
    /// introduced through search. Inspect wire input, not local registrations.
    pub fn client_executed_tools_only(&self) -> bool {
        fn local(tool: &serde_json::Value) -> bool {
            match tool["type"].as_str() {
                Some("function" | "custom") => true,
                Some("tool_search") => tool["execution"] == CLIENT_TOOL_EXECUTION,
                Some("namespace") => tool["tools"].as_array()
                    .is_some_and(|members| members.iter().all(local)),
                _ => false,
            }
        }
        self.effective_input.as_ref().is_some_and(|input| input.iter().all(|item| match item {
            ResponseItem::AdditionalTools { tools, .. } => tools.iter().all(local),
            ResponseItem::ToolSearchOutput { tools, execution, .. } =>
                execution == CLIENT_TOOL_EXECUTION && tools.iter().all(local),
            _ => true,
        }))
    }

    pub fn effective_input_shared(&self) -> Option<Arc<[ResponseItem]>> {
        self.effective_input.as_deref().cloned()
    }

    /// The formatted provider history without synthetic policy or tool prefix
    /// items. Calibration already accounts for those through the prompt recipe.
    pub fn effective_history(&self) -> Option<&Arc<[ResponseItem]>> {
        self.effective_input.as_ref().map(codex_api::ResponsesInput::history)
    }

    pub fn effective_consumption_input(&self) -> Option<&[ResponseItem]> {
        self.effective_consumption_input.as_deref()
    }

    /// Whether a failed speculative dial spent one connection attempt for this request.
    pub fn take_preconnect_failure_credit(&mut self) -> bool {
        std::mem::take(&mut self.preconnect_failure_credit)
    }

    /// Whether a failed request could have reached the provider. Absence of
    /// response events is not proof that the generation was never dispatched.
    pub fn request_may_have_been_dispatched(&self) -> bool {
        self.request_entered_transport
    }
}
