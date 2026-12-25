//! First-output milestones of a turn.

mod final_tail;

use std::time::Duration;

use codex_api::ResponseEvent;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::TurnTimingGenerationPurpose;

use crate::output_text::{assistant_output_text_digest, has_assistant_output_text};
use super::{
    NANOS_PER_MILLISECOND, PreFirstModelOutputTiming, TurnTimingState, duration_from_nanos,
    response_event_records_actionable_output, response_event_records_model_content,
    response_event_records_model_output, response_event_records_visible_output,
};
pub(super) use final_tail::FinalContentObservations;

impl TurnTimingState {
    pub fn record_user_input(&self) {
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if state.milestones.user_input_recorded_ns.is_none()
            && let Some(elapsed_ns) = state.elapsed_since_start(sample.time.monotonic_ns)
        {
            state.milestones.user_input_recorded_ns = Some(elapsed_ns);
        }
    }

    pub fn record_response_event_milestones(
        &self,
        event: &ResponseEvent,
    ) -> Option<Duration> {
        if self.runtime_async_observations_enabled() {
            let observed = match event {
                ResponseEvent::OutputTextDelta(text) => Some(("text_delta", text.len())),
                ResponseEvent::ToolCallInputDelta { delta, .. } => Some(("tool_input_delta", delta.len())),
                ResponseEvent::ReasoningContentDelta { delta, .. }
                    | ResponseEvent::ReasoningSummaryDelta { delta, .. } => Some(("reasoning_delta", delta.len())),
                ResponseEvent::OutputItemDone(_) => Some(("output_item_done", 0)),
                ResponseEvent::Completed { .. } => Some(("provider_completed", 0)),
                _ => None,
            };
            if let Some((kind, bytes)) = observed {
                let identity = self.latest_model_dispatch_identity();
                self.observe_runtime_queued("model_stream_event", identity.as_ref().map(|id| id.physical_attempt_id.as_str()).unwrap_or_default(),
                    serde_json::json!({"sampling_request_id":identity.as_ref().map(|id| &id.sampling_request_id),
                        "physical_attempt_id":identity.as_ref().map(|id| &id.physical_attempt_id),
                        "kind":kind, "bytes":bytes, "boundary":"core_response_event_not_token_or_client_paint"}));
            }
        }
        let records_model_output = response_event_records_model_output(event);
        let records_model_content = response_event_records_model_content(event);
        let records_actionable_output = response_event_records_actionable_output(event);
        let records_visible_output = response_event_records_visible_output(event);
        let records_completion = matches!(event, ResponseEvent::Completed { .. });
        let records_final_candidate = matches!(
            event,
            ResponseEvent::OutputItemAdded(_)
                | ResponseEvent::OutputItemDone(_)
                | ResponseEvent::OutputTextDelta(_)
        );
        if !records_model_output
            && !records_actionable_output
            && !records_visible_output
            && !records_completion
            && !records_final_candidate
        {
            return None;
        }
        // Capture the event boundary before scanning or hashing its payload.
        // Advance the shared timeline on lock acquisition as before; older
        // observations must not rewind it if another observer ran meanwhile.
        let content_at = matches!(event,
            ResponseEvent::OutputItemAdded(ResponseItem::Message { id: Some(_), .. })
                | ResponseEvent::OutputItemDone(ResponseItem::Message { id: Some(_), .. })
        ).then(|| self.clock.sample().time.monotonic_ns);
        let added_nonempty = match event {
            ResponseEvent::OutputItemAdded(item @ ResponseItem::Message { id: Some(_), .. }) => {
                has_assistant_output_text(item)
            }
            _ => false,
        };
        let done_text = match event {
            ResponseEvent::OutputItemDone(item @ ResponseItem::Message { id: Some(_), .. }) => {
                assistant_output_text_digest(item)
            }
            _ => None,
        };
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        let elapsed_ns = state.event_offset_ns(content_at.unwrap_or(sample.time.monotonic_ns))?;
        let compaction = state.current_generation_purpose
            == Some(TurnTimingGenerationPurpose::CompactionRecovery);
        if !compaction {
            state.final_content.observe(
                event,
                u64::try_from(elapsed_ns / NANOS_PER_MILLISECOND).unwrap_or(u64::MAX),
                added_nonempty,
                done_text,
            );
        }
        let records_visible_output = records_visible_output && !compaction;
        let first_content = records_model_content && !compaction
            && state.milestones.first_model_content_ns.is_none();
        if first_content {
            state
                .milestones
                .first_model_content_ns
                .get_or_insert(elapsed_ns);
        }
        if let ResponseEvent::OutputItemDone(ResponseItem::Message { role, phase, .. }) = event
            && role == "assistant"
            && records_visible_output
            && let Some(generation) = state.model_requests.last().map(|row| row.generation_index)
            && let Some(request) = state.model_requests.iter_mut().rev()
                .take_while(|row| row.generation_index == generation)
                .find(|row| row.generation_owner)
        {
            match phase {
                Some(codex_protocol::models::MessagePhase::FinalAnswer) => {
                    request.final_answer_emitted = true;
                    request.unchanged_relevant_state = false;
                }
                None => request.unphased_message_emitted = true,
                _ => {}
            }
        }
        if records_completion
            && let Some(request) = state.model_requests.last_mut()
            && request.completed_ns.is_none()
        {
            request.completed_ns = Some(elapsed_ns);
        }
        if records_model_output
            && let Some(request) = state.model_requests.last_mut()
            && request.first_model_output_ns.is_none()
        {
            request.first_model_output_ns = Some(elapsed_ns);
        }
        if records_actionable_output
            && let Some(request) = state.model_requests.last_mut()
            && request.first_actionable_output_ns.is_none()
        {
            request.first_actionable_output_ns = Some(elapsed_ns);
        }
        if records_actionable_output
            && !compaction
            && state.milestones.first_actionable_output_ns.is_none()
        {
            state.milestones.first_actionable_output_ns = Some(elapsed_ns);
        }
        if records_model_output && state.milestones.first_model_output_ns.is_none() {
            state.milestones.first_model_output_ns = Some(elapsed_ns);
            if state.pre_first_model_output.is_none()
                && let Some((dispatch_ready_ns, attributed_ns, phases)) =
                    state.dispatch_ready_snapshot.clone()
            {
                state.pre_first_model_output = Some(PreFirstModelOutputTiming {
                    captured_at_ns: elapsed_ns,
                    first_request_dispatch_ready_ns: dispatch_ready_ns,
                    client_critical_path_ns: dispatch_ready_ns,
                    attributed_client_union_ns: attributed_ns.min(dispatch_ready_ns),
                    unattributed_pre_output_ns: dispatch_ready_ns
                        .saturating_sub(attributed_ns.min(dispatch_ready_ns)),
                    history_snapshot_ns: phases.history_snapshot_ns,
                    normalization_ns: phases.normalization_ns,
                    prompt_construction_ns: phases.prompt_construction_ns,
                    request_transformation_ns: phases.request_transformation_ns,
                    serialization_ns: phases.serialization_ns,
                    transport_readiness_ns: phases.transport_readiness_ns,
                });
            }
        }
        first_content.then(|| duration_from_nanos(elapsed_ns))
    }

    /// First nonempty assistant text accepted by the host after filtering.
    /// Reasoning and completed-message time remain separate; this is not paint.
    pub fn record_assistant_text_publication(
        &self,
        event: &codex_protocol::protocol::EventMsg,
    ) {
        use codex_protocol::items::AgentMessageContent;
        use codex_protocol::protocol::EventMsg;
        let (item_id, phase) = match event {
            EventMsg::AgentMessageContentDelta(delta) if !delta.delta.is_empty() => {
                (Some(delta.item_id.as_str()), None)
            }
            EventMsg::ItemStarted(codex_protocol::protocol::ItemStartedEvent {
                item: TurnItem::AgentMessage(message), ..
            }) | EventMsg::ItemCompleted(codex_protocol::protocol::ItemCompletedEvent {
                item: TurnItem::AgentMessage(message), ..
            }) => {
                if !message.content.iter().any(|part| matches!(
                    part, AgentMessageContent::Text { text } if !text.is_empty()
                )) {
                    return;
                }
                (Some(message.id.as_str()), message.phase.clone())
            }
            _ => return,
        };
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if state.current_generation_purpose == Some(TurnTimingGenerationPurpose::CompactionRecovery)
            || state.milestones.first_assistant_text_ns.is_some()
        {
            return;
        }
        let Some(elapsed_ns) = state.elapsed_since_start(sample.time.monotonic_ns) else {
            return;
        };
        state.milestones.first_assistant_text_ns = Some(elapsed_ns);
        state.milestones.first_assistant_text_item_id = item_id.map(str::to_owned);
        state.milestones.first_assistant_text_phase = phase;
    }

    /// Host queue acceptance after consumer routing, not native rendering.
    pub fn record_visible_output_publication(&self) {
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if state.current_generation_purpose != Some(TurnTimingGenerationPurpose::CompactionRecovery)
            && let Some(elapsed_ns) = state.elapsed_since_start(sample.time.monotonic_ns)
        {
            state.milestones.first_visible_output_ns.get_or_insert(elapsed_ns);
        }
    }

    pub fn record_ttfm_for_turn_item(&self, item: &TurnItem) -> Option<Duration> {
        if !matches!(item, TurnItem::AgentMessage(_)) {
            return None;
        }
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if state.milestones.first_agent_message_ns.is_some() {
            return None;
        }
        let elapsed_ns = state.elapsed_since_start(sample.time.monotonic_ns)?;
        state.milestones.first_agent_message_ns = Some(elapsed_ns);
        Some(duration_from_nanos(elapsed_ns))
    }
}
