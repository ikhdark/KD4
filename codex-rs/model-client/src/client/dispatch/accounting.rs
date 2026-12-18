//! Capture transport lineage before admission. Deferred diagnostics use the same selection,
//! but cancellation or a failed measurement must never erase the essential attempt receipt.

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;

use bytes::Bytes;
use codex_api::ResponsesApiRequest;
use codex_otel::ModelAttemptProviderBaseline;
use codex_otel::ModelAttemptRequestKind;
use codex_otel::ModelAttemptRetryReason;
use codex_otel::SessionTelemetry;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;
use tracing::warn;

use crate::client::ModelClientSession;
use crate::client::PromptContextMeasurementDispatch;
use crate::client::attempt::ModelAttemptClock;
use crate::client::attempt::ModelAttemptGuard;
use crate::client::attempt::ModelAttemptState;
use crate::client::request_measurements::ModelRequestMeasurements;
use crate::client::request_measurements::PostDispatchRequestMeasurements;
use crate::client::request_measurements::SelectedInputRepresentation;
use crate::client::request_measurements::measure_responses_request_after_dispatch;
use crate::client_common::Prompt;
use crate::client_common::ResponseAttemptIdentity;
use crate::responses_metadata::CodexResponsesMetadata;

pub(super) struct AttemptAccounting<'a> {
    pub(super) request_session_telemetry: &'a SessionTelemetry,
    pub(super) responses_metadata: &'a CodexResponsesMetadata,
    pub(super) prompt: &'a Prompt,
    pub(super) request_kind: ModelAttemptRequestKind,
    pub(super) connection_reused: bool,
    pub(super) baseline_generation: Option<u64>,
    pub(super) provider_baseline: ModelAttemptProviderBaseline,
    pub(super) previous_response_id_present: bool,
    pub(super) selected_representation: SelectedInputRepresentation,
}

impl AttemptAccounting<'_> {
    pub(super) fn essential(
        &self,
        session: &ModelClientSession,
        identity: &ResponseAttemptIdentity,
        clock: &ModelAttemptClock,
    ) -> ModelAttemptGuard {
        // Transport lineage is already known at dispatch. The
        // essential receipt must not depend on async diagnostics.
        let mut measurements = ModelRequestMeasurements::default();
        measurements.baseline_generation = self.baseline_generation;
        measurements.provider_baseline = self.provider_baseline;
        measurements.previous_response_id_present = self.previous_response_id_present;
        measurements.selected_representation = Some(self.selected_representation);
        ModelAttemptGuard::new(
            self.request_session_telemetry.clone(),
            identity.clone(),
            0,
            ModelAttemptRetryReason::None,
            self.request_kind,
            Some(self.connection_reused),
            measurements,
            clock.clone(),
            self.responses_metadata.turn_id.clone(),
            session.turn_timing
                .as_ref()
                .and_then(|timing| timing.current_model_attempt_metadata()),
        )
    }

    pub(super) fn start_diagnostics(
        self,
        session: &mut ModelClientSession,
        logical_request: ResponsesApiRequest,
        attempt_clock: ModelAttemptClock,
        attempt_identity: ResponseAttemptIdentity,
        dispatched_request: &OnceLock<Bytes>,
        measurement_dispatch: &StdMutex<Option<PromptContextMeasurementDispatch>>,
    ) -> (JoinHandle<ModelAttemptGuard>, CancellationToken) {
        let Self {
            request_session_telemetry,
            responses_metadata,
            prompt,
            request_kind,
            connection_reused,
            baseline_generation,
            provider_baseline,
            previous_response_id_present,
            selected_representation,
        } = self;
        let logical_context_hash = session.turn_timing.as_ref()
            .map(|_| (session.logical_context_hash.begin(), attempt_identity.clone()));
        let prompt_cache_key = logical_request.prompt_cache_key.clone();
        let dispatched_request = dispatched_request.get().cloned();
        let measurement_cancellation = CancellationToken::new();
        let measurement_cancellation_for_task = measurement_cancellation.clone();
        let measurement_prompt = prompt.clone();
        let payload_timing = session.turn_timing
            .clone()
            .map(|timing| (timing, attempt_identity.clone()));
        let logical_input_measurements = session.logical_input_measurements.begin();
        let fallback_stable_context_manifest = prompt.stable_context_manifest.clone();
        let prompt_context_measurements = Arc::clone(&session.prompt_context_measurements);
        let turn_timing = session.turn_timing.clone();
        let generation = turn_timing
            .as_ref()
            .and_then(|timing| timing.current_model_attempt_metadata());
        let measurement_dispatch = measurement_dispatch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let attempt_task_identity = attempt_identity;
        let attempt_task_clock = attempt_clock;
        let attempt_task_telemetry = request_session_telemetry.clone();
        let turn_id = responses_metadata.turn_id.clone();
        let attempt_task = tokio::spawn(async move {
            let permit = ModelAttemptState::acquire_diagnostic_permit().await;
            let mut measurement_task =
                AbortOnDropHandle::new(measure_responses_request_after_dispatch(
                    logical_request,
                    measurement_prompt,
                    selected_representation,
                    measurement_cancellation_for_task,
                    /*logical_request_bytes*/ None,
                    dispatched_request,
                    payload_timing,
                    logical_context_hash,
                    logical_input_measurements,
                    permit,
                ));
            let PostDispatchRequestMeasurements {
                mut measurements,
                stable_context_manifest,
            } = match (&mut measurement_task).await {
                Ok(measurements) => measurements,
                Err(err) => {
                    warn!(target: "codex_core::client", error = %err, "model request diagnostics join failed after dispatch");
                    PostDispatchRequestMeasurements {
                        measurements: ModelRequestMeasurements::default(),
                        stable_context_manifest: fallback_stable_context_manifest,
                    }
                }
            };
            measurements.selected_representation = Some(selected_representation);
            measurements.record_stable_context(
                &stable_context_manifest,
                baseline_generation,
                provider_baseline,
                previous_response_id_present,
            );
            if let Some(dispatch) = measurement_dispatch {
                dispatch.compare_and_publish(
                    &prompt_context_measurements,
                    &mut measurements,
                    prompt_cache_key.as_deref(),
                ).await;
            }
            if let Some(timing) = turn_timing
                .as_ref()
                .filter(|_| !measurements.prompt_context_categories.is_empty())
            {
                timing.record_model_request_token_categories(
                    &attempt_task_identity.sampling_request_id,
                    &attempt_task_identity.physical_attempt_id,
                    measurements.request_token_categories(),
                );
                timing.record_model_request_cache_identity(
                    &attempt_task_identity.sampling_request_id,
                    &attempt_task_identity.physical_attempt_id,
                    measurements.fixed_prefix_reuse_eligible,
                    prompt_cache_key.as_deref(),
                );
            }
            if measurements.prompt_context_categories.is_empty()
                && let Some(timing) = turn_timing.as_ref()
            {
                timing.record_model_request_diagnostics_unavailable(
                    &attempt_task_identity.sampling_request_id,
                    &attempt_task_identity.physical_attempt_id,
                );
            }
            ModelAttemptGuard::new(
                attempt_task_telemetry,
                attempt_task_identity,
                0,
                ModelAttemptRetryReason::None,
                request_kind,
                Some(connection_reused),
                measurements,
                attempt_task_clock,
                turn_id,
                generation,
            ).diagnostics_only()
        }.in_current_span());
        (attempt_task, measurement_cancellation)
    }
}
