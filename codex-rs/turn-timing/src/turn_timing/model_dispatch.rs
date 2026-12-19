use std::sync::Arc;

use codex_protocol::protocol::NextSampleBlockReason;
use codex_protocol::protocol::ToolLifecycleBoundary;
use codex_protocol::protocol::TurnTimingAttemptKind;
use codex_protocol::protocol::TurnTimingGenerationDisposition;
use codex_protocol::protocol::TurnTimingGenerationPurpose;
use codex_protocol::protocol::TurnTimingGenerationReason;

use super::{
    ArchiveEvent, ArchiveProducer, GuardKind, MAX_MODEL_REQUEST_PHYSICAL_ATTEMPT_IDS,
    MAX_MODEL_REQUEST_TIMINGS, ModelRequestTiming, ModelRequestTimingFields, TurnTimingGuard,
    TurnTimingState, TurnTimingStateInner, blocking, detail_archive, retries, u128_to_u64_ms,
};

impl TurnTimingStateInner {
    pub(super) fn end_provider_activity(&mut self, observed_ns: u128) {
        // A terminal observation can precede acquisition of the timing lock.
        self.advance(observed_ns.max(self.last_monotonic_ns.unwrap_or_default()));
        self.active_provider_attempt = None;
        self.activity.provider_request_dispatched = false;
    }
}

impl TurnTimingState {
    pub fn record_model_attempt_identity(
        &self,
        sampling_request_id: &str,
        physical_attempt_id: &str,
    ) {
        let mut archive = ArchiveProducer::default();
        let mut state = self.state();
        let Some(request) = state.model_requests.last_mut() else {
            state.invalid_transition();
            return;
        };
        let mismatched_sampling_request = match request.sampling_request_id.as_deref() {
            None => {
                request.sampling_request_id = Some(sampling_request_id.to_string());
                false
            }
            Some(existing) => existing != sampling_request_id,
        };
        if mismatched_sampling_request {
            state.invalid_transition();
            return;
        }
        request.diagnostics_owner_attempt_id.get_or_insert_with(|| physical_attempt_id.to_string());
        let mut detail_evicted = None;
        if !request
            .physical_attempt_ids
            .iter()
            .any(|existing| existing == physical_attempt_id)
        {
            if request.physical_attempt_ids.len() >= MAX_MODEL_REQUEST_PHYSICAL_ATTEMPT_IDS {
                let evicted = request.physical_attempt_ids.remove(0);
                if request.dispatched_attempt_ids.contains(&evicted) {
                    self.model_usage_receipts.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                        .retain_evicted_attempt(request, &evicted);
                }
                detail_evicted = Some(detail_archive::ArchivedPhysicalAttempt {
                    sampling_request_id: sampling_request_id.to_owned(),
                    was_dispatched: request.dispatched_attempt_ids.remove(&evicted),
                    response_created: request.retry_source_response_created_ids.remove(&evicted),
                    request_sha256: request.request_sha256_by_attempt.remove(&evicted),
                    section_sha256: request.request_section_sha256_by_attempt.remove(&evicted),
                    response_id: request.response_id_by_attempt.remove(&evicted),
                    response_queue_timing: request.response_queue_timing_by_attempt.remove(&evicted),
                    stream_delivery: request.stream_delivery_by_attempt.remove(&evicted),
                    provider_token_usage: request.token_usage_by_attempt.remove(&evicted)
                        .map(|usage| usage.receipt),
                    physical_attempt_id: evicted.clone(),
                });
                if request.token_usage_physical_attempt_id.as_deref() == Some(evicted.as_str()) {
                    // This was the newest retained receipt, so no other
                    // retained attempt had usage to promote.
                    request.token_usage_physical_attempt_id = None;
                    request.token_usage = None;
                    request.output_tokens = 0;
                    request.reasoning_output_tokens = 0;
                }
            }
            request
                .physical_attempt_ids
                .push(physical_attempt_id.to_string());
        }
        if let Some(attempt) = detail_evicted {
            state.archive_model_record(&mut archive, || ArchiveEvent::ModelPhysicalAttempt { attempt });
            state.model_request_history_truncated = true;
            state.counters.physical_attempt_detail_eviction_count = state
                .counters
                .physical_attempt_detail_eviction_count
                .saturating_add(1);
        }
    }

    pub fn begin_model_request_wait(self: &Arc<Self>) -> TurnTimingGuard {
        let mut archive = ArchiveProducer::default();
        {
            let mut state = self.state();
            let now_ns = self.clock.sample().time.monotonic_ns;
            state.advance(now_ns);
            // Ordinary requests start collecting at history preparation. Retry
            // and compaction attempts may enter directly at this boundary.
            state
                .pending_request_setup
                .get_or_insert_with(Default::default);
            if state.current_generation_index.is_none() {
                state.start_generation(
                    now_ns,
                    TurnTimingGenerationReason::Other,
                    Some(TurnTimingGenerationPurpose::InitialReasoning),
                    TurnTimingGenerationDisposition::DecisionBearing,
                    None,
                );
            }
            let is_continuation = !state.model_requests.is_empty();
            let generation_index = state.current_generation_index.unwrap_or_default();
            let generation_reason = state.current_generation_reason;
            let generation_purpose = state.current_generation_purpose;
            let disposition = state.current_generation_disposition;
            let relevant_state_fingerprint = state.current_relevant_state_fingerprint.clone();
            let failure_fingerprint = state.current_failure_fingerprint.clone();
            let generation_owner = state.model_requests.last()
                .is_none_or(|request| request.generation_index != generation_index);
            let attempt_kind = std::mem::take(&mut state.next_attempt_kind);
            let logical_request_sequence = state.measurements.logical_request();
            state.current_request_dispatched_ids.clear();
            state.active_provider_attempt = None;
            state.activity.provider_request_dispatched = false;
            if state.model_requests.len() >= MAX_MODEL_REQUEST_TIMINGS {
                let request = state.model_requests.remove(0);
                {
                    let mut receipts = self.model_usage_receipts.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    for attempt in &request.dispatched_attempt_ids {
                        receipts.retain_evicted_attempt(&request, attempt);
                    }
                }
                let archived = detail_archive::ArchivedRequest::new(request);
                state.archive_model_record(&mut archive, || ArchiveEvent::ModelRequest { request: archived });
                state.model_request_history_truncated = true;
                state.counters.model_request_detail_eviction_count = state
                    .counters
                    .model_request_detail_eviction_count
                    .saturating_add(1);
            }
            state.model_requests.push(ModelRequestTiming(Arc::new(ModelRequestTimingFields {
                generation_index,
                generation_reason,
                generation_purpose,
                disposition,
                relevant_state_fingerprint,
                failure_fingerprint,
                attempt_kind,
                generation_owner,
                logical_request_sequence,
                is_continuation,
                next_structured_action_changed: true,
                ..Default::default()
            })));
        }
        self.begin_guard(GuardKind::ModelRequestWait)
    }

    pub fn record_provider_terminal(&self, sampling_request_id: &str, physical_attempt_id: &str) {
        let mut state = self.state();
        if !state.active_provider_attempt.as_ref().is_some_and(|(request, attempt)| {
            request == sampling_request_id && attempt == physical_attempt_id
        }) {
            return;
        }
        state.end_provider_activity(self.clock.sample().time.monotonic_ns);
    }

    /// Last physical entry reported by the transport dispatch owner, not stream creation.
    pub fn latest_model_dispatch_identity(
        &self,
    ) -> Option<codex_api::ResponseAttemptIdentity> {
        let state = self.state();
        let request = state.model_requests.last()?;
        if state.current_generation_index != Some(request.generation_index) { return None; }
        let physical_attempt_id = request.physical_attempt_ids.iter().rev()
            .find(|id| request.dispatched_attempt_ids.contains(*id))?;
        Some(codex_api::ResponseAttemptIdentity {
            sampling_request_id: request.sampling_request_id.clone()?,
            physical_attempt_id: physical_attempt_id.clone(),
        })
    }

    /// Records a lifecycle-admitted creation on the owning WebSocket attempt.
    /// No other attempt, pre-entry stream, or finalized turn can acquire it.
    pub fn record_retry_source_response_created(&self, source: &codex_api::ResponseAttemptIdentity) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() {
            return;
        }
        let generation_index = state.current_generation_index;
        if let Some(request) = state.model_requests.last_mut()
            && Some(request.generation_index) == generation_index
            && request.sampling_request_id.as_deref() == Some(source.sampling_request_id.as_str())
            && request.dispatched_attempt_ids.contains(&source.physical_attempt_id)
        {
            request.retry_source_response_created_ids.insert(source.physical_attempt_id.clone());
        }
    }

    /// Called at transport entry, after preparation/authentication, not at readiness.
    /// Registered identities fence stale callbacks and deduplicate notifications.
    pub fn mark_model_attempt_dispatched(
        &self,
        sampling_request_id: &str,
        physical_attempt_id: &str,
        internal_retry: bool,
    ) {
        self.set_live_sampling_phase(None);
        let mut archive = ArchiveProducer::default();
        let mut state = self.state();
        if !state.model_requests.last().is_some_and(|request| {
            request.sampling_request_id.as_deref() == Some(sampling_request_id)
                && request.physical_attempt_ids.iter().any(|id| id == physical_attempt_id)
        }) {
            state.invalid_transition();
            return;
        }
        if !state.current_request_dispatched_ids.insert(physical_attempt_id.to_owned()) {
            return;
        }
        let Some(request) = state.model_requests.last_mut() else {
            unreachable!("request identity was checked under the same lock");
        };
        request.dispatched_attempt_ids.insert(physical_attempt_id.to_owned());
        let attempt_kind = if internal_retry {
            TurnTimingAttemptKind::Retry
        } else {
            request.attempt_kind
        };
        request.dispatched_attempt_count = request.dispatched_attempt_count.saturating_add(1);
        let first_dispatch = request.dispatch_ns.is_none();
        let generation_index = request.generation_index;
        let resumed_generation_id = format!("generation-{}", request.generation_index);
        state.prior_dispatched_usage_identity = state.latest_dispatched_usage_identity.replace((
            sampling_request_id.to_owned(),
            physical_attempt_id.to_owned(),
        ));
        // The sampling owner advances generations only after the preceding
        // request closes. Retain that control edge, including continuations
        // without a tool result; physical retries do not add it again. An
        // earlier generation that was dispatched and cut short closed too.
        let previous_generation = first_dispatch.then(|| state.model_requests.iter().rev().skip(1)
            .find(|request| request.completed_ns.is_some()
                || (request.generation_index != generation_index && request.dispatch_ns.is_some()))
            .map(|request| format!("generation-{}", request.generation_index))).flatten();
        let sample = self.clock.sample();
        state.retry_decisions.finish(sample.time.monotonic_ns, Some(retries::RetryExecution {
            generation_index: Some(generation_index),
            sampling_request_id,
            physical_attempt_id,
        }));
        state.advance(sample.time.monotonic_ns);
        state.active_provider_attempt = Some((
            sampling_request_id.to_owned(), physical_attempt_id.to_owned(),
        ));
        state.activity.provider_request_dispatched = true;
        let elapsed_ns = state.elapsed_since_start(sample.time.monotonic_ns);
        if let Some(elapsed_ns) = elapsed_ns {
            let at_ms = u128_to_u64_ms(elapsed_ns);
            let recovery_induced = attempt_kind != TurnTimingAttemptKind::Primary;
            if !state.measurements.dispatch(sampling_request_id, physical_attempt_id, elapsed_ns, recovery_induced) {
                state.archive_model_record(&mut archive, || ArchiveEvent::ModelAttemptDispatch {
                    sampling_request_id: sampling_request_id.to_owned(),
                    physical_attempt_id: physical_attempt_id.to_owned(),
                    at_ms, recovery_induced,
                });
            }
        }
        let lifecycle_context = self.lifecycle_context();
        let ready = state.ready_to_sample_ns.take().zip(elapsed_ns);
        let ready_to_dispatch_ns = ready.map(|(start, end)|
            u64::try_from(end.saturating_sub(start)).unwrap_or(u64::MAX));
        let mut consumed_tools = Vec::new();
        if let Some(model_resumed_at_ms) = state
            .elapsed_since_start(sample.time.monotonic_ns)
            .map(u128_to_u64_ms)
        {
            state.archive_record(&mut archive, false, || ArchiveEvent::ModelResumed { at_ms: model_resumed_at_ms, context: lifecycle_context, generation_id: resumed_generation_id.clone(), dispatch_scoped: true });
            for tool_call in state.tool_calls.iter_mut().rev() {
                if tool_call.model_resumed_at_ms.is_some() {
                    continue;
                }
                if tool_call.output_model_visible_at_ms.is_some()
                    || tool_call.delivered_at_ms.is_some()
                {
                    // Relay delivery alone does not prove that a nested output
                    // became an input to this model request.
                    if tool_call.output_model_visible_at_ms.is_some() {
                        consumed_tools.push(tool_call.execution_id.0.clone());
                    }
                    tool_call.model_resumed_at_ms = Some(model_resumed_at_ms);
                    tool_call.ready_to_sample_to_dispatch_ns = ready_to_dispatch_ns;
                    if !tool_call
                        .lifecycle_events
                        .iter()
                        .any(|event| event.boundary == ToolLifecycleBoundary::NextModelSampleStart)
                    {
                        tool_call.lifecycle_events.push(
                            codex_protocol::protocol::TurnTimingToolLifecycleEvent {
                                boundary: ToolLifecycleBoundary::NextModelSampleStart,
                                at_ms: model_resumed_at_ms,
                                context: lifecycle_context,
                                retry_count: tool_call.retry_count,
                                reentry_count: tool_call.reentry_count,
                            },
                        );
                    }
                    tool_call.next_sample_block_reason = NextSampleBlockReason::ReadyToSample;
                }
            }
        }
        let unrecorded_consumptions = std::mem::take(&mut state.unrecorded_tool_result_consumptions);
        let mut dropped_dependencies = Vec::new();
        if let Some(evidence) = state.activity_timeline.blocking.as_mut() {
            if let Some(previous) = previous_generation {
                dropped_dependencies.extend(blocking::record_dependency(evidence,
                    resumed_generation_id.clone(), previous, "continues_generation"));
            }
            for execution_id in consumed_tools {
                dropped_dependencies.extend(blocking::record_dependency(evidence, resumed_generation_id.clone(), execution_id, "consumes_tool_result"));
            }
            evidence.dropped_dependencies =
                evidence.dropped_dependencies.saturating_add(unrecorded_consumptions);
        }
        for edge in dropped_dependencies {
            state.archive_record(&mut archive, true, || ArchiveEvent::Dependency { edge });
        }
        if state.dispatch_ready_snapshot.is_none()
            && let Some(elapsed_ns) = elapsed_ns
        {
            state.dispatch_ready_snapshot = Some((
                elapsed_ns,
                state.attributed_client_union_ns,
                state.client_critical_phases.clone(),
            ));
        }
        if let Some((ready_to_sample_ns, elapsed_ns)) = ready
            && first_dispatch && let Some(request) = state.model_requests.last_mut()
        {
            request.ready_to_dispatch_span_ns =
                Some((physical_attempt_id.to_owned(), ready_to_sample_ns, elapsed_ns));
        }
        if let Some(duration_ns) = ready_to_dispatch_ns {
            state.archive_record(&mut archive, false, || ArchiveEvent::ReadyToDispatch { duration_ns });
        }
        let setup_phases = state.pending_request_setup.take();
        if let Some(elapsed_ns) = elapsed_ns
            && let Some(request) = state.model_requests.last_mut()
            && request.dispatch_ns.is_none()
        {
            request.setup_phases = setup_phases;
            request.dispatch_ns = Some(elapsed_ns);
        }
        // First-dispatch timing belongs to the sampling row; additive attempt
        // accounting belongs to each unique physical transport identity.
        match attempt_kind {
            TurnTimingAttemptKind::Primary => {
                state.counters.attempts_by_kind.primary =
                    state.counters.attempts_by_kind.primary.saturating_add(1);
            }
            TurnTimingAttemptKind::Retry => {
                state.counters.model_retry_count = state.counters.model_retry_count.saturating_add(1);
                state.counters.attempts_by_kind.retry =
                    state.counters.attempts_by_kind.retry.saturating_add(1);
            }
        }
        state.counters.model_request_count = state.counters.model_request_count.saturating_add(1);
        drop(state);
        if self.runtime_async_observations_enabled() {
            self.observe_runtime_queued("model_dispatched", physical_attempt_id, serde_json::json!({
                "sampling_request_id":sampling_request_id, "physical_attempt_id":physical_attempt_id,
                "generation_id":format!("generation-{generation_index}"), "internal_retry":internal_retry,
                "owner_at_ns":sample.time.monotonic_ns}));
        }
    }

    pub fn mark_model_request_attempt_ended(&self) {
        let mut state = self.state();
        state.advance(self.clock.sample().time.monotonic_ns);
        state.active_provider_attempt = None;
        state.activity.provider_request_dispatched = false;
    }
}
