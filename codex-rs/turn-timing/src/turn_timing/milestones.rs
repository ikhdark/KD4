use std::collections::VecDeque;
use std::time::Duration;

use codex_api::ResponseEvent;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::TurnTimingGenerationPurpose;
use codex_protocol::protocol::TurnTimingToolCallSource;
use sha2::Digest;
use sha2::Sha256;

use crate::output_text::{assistant_output_text_digest, has_assistant_output_text};
use super::{
    NANOS_PER_MILLISECOND, PreFirstModelOutputTiming, TurnTimingState, duration_from_nanos,
    response_event_records_actionable_output, response_event_records_model_content,
    response_event_records_model_output, response_event_records_visible_output,
};

/// Item id, first-content ms, full-content ms and content SHA-256.
type FinalContentObservation = (String, Option<u64>, Option<u64>, Option<String>);

#[derive(Clone, Debug, Default)]
pub(super) struct FinalContentObservations {
    active_item: Option<String>,
    // Bounded by candidates, not final text length. No content is retained.
    items: VecDeque<FinalContentObservation>,
    direct_ms: Option<u64>,
}

impl FinalContentObservations {
    fn observe(
        &mut self,
        event: &ResponseEvent,
        elapsed_ms: u64,
        added_nonempty: bool,
        done_text: Option<(bool, String)>,
    ) {
        match event {
            ResponseEvent::OutputItemAdded(ResponseItem::Message {
                id: Some(id), role, ..
            }) if role == "assistant" => {
                self.active_item = Some(id.to_string());
                if !self.items.iter().any(|entry| entry.0 == id.to_string()) {
                    if self.items.len() == 32 {
                        self.items.pop_front();
                    }
                    let first = added_nonempty.then_some(elapsed_ms);
                    self.items.push_back((id.to_string(), first, None, None));
                }
            }
            ResponseEvent::OutputItemAdded(_) | ResponseEvent::Completed { .. } => {
                self.active_item = None;
            }
            ResponseEvent::OutputTextDelta(delta) if !delta.is_empty() => {
                if let Some(entry) = self
                    .items
                    .iter_mut()
                    .find(|entry| Some(&entry.0) == self.active_item.as_ref())
                {
                    entry.1.get_or_insert(elapsed_ms);
                }
            }
            ResponseEvent::OutputItemDone(
                ResponseItem::Message {
                    id: Some(id), role, ..
                },
            ) if role == "assistant" => {
                if !self.items.iter().any(|entry| entry.0 == id.to_string()) {
                    if self.items.len() == 32 {
                        self.items.pop_front();
                    }
                    self.items.push_back((id.to_string(), None, None, None));
                }
                if let Some(entry) = self
                    .items
                    .iter_mut()
                    .find(|entry| entry.0 == id.to_string())
                    && let Some((nonempty, digest)) = done_text
                {
                    if entry.3.as_ref().is_some_and(|previous| *previous != digest) {
                        // Reused identity with different content is not an
                        // idempotent replay of the earlier full payload.
                        entry.1 = None;
                        entry.2 = Some(elapsed_ms);
                    }
                    if nonempty {
                        entry.1.get_or_insert(elapsed_ms);
                    }
                    entry.2.get_or_insert(elapsed_ms);
                    entry.3 = Some(digest);
                }
                self.active_item = None;
            }
            _ => {}
        }
    }
}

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

    pub fn record_direct_final_content(&self) {
        let mut state = self.state();
        state.final_content.direct_ms = state
            .started_sample
            .and_then(|start| {
                self.clock
                    .sample()
                    .time
                    .monotonic_ns
                    .checked_sub(start.time.monotonic_ns)
            })
            .and_then(|ns| u64::try_from(ns / NANOS_PER_MILLISECOND).ok());
    }

    pub fn final_tail(
        &self,
        message: Option<&codex_protocol::protocol::AcceptedFinalMessage>,
        surfaced: Option<&codex_protocol::protocol::SurfacedToolResult>,
    ) -> Option<codex_protocol::protocol::TurnFinalTail> {
        if message.is_none() && surfaced.is_none() {
            return None;
        }
        let reconciled_at = self.clock.sample().time.monotonic_ns;
        let text = message
            .map(|message| message.text.as_str())
            .or_else(|| surfaced.and_then(|result| result.canonical_message.as_deref()));
        let digest = text.map(|text| hex::encode(Sha256::digest(text.as_bytes())));
        let text_codepoints = text.map(|text| text.chars().count() as u64);
        let whitespace_words = text.map(|text| text.split_whitespace().count() as u64);
        let state = self.state();
        let reconciled_host_ms = state.started_sample
            .and_then(|start| reconciled_at.checked_sub(start.time.monotonic_ns))
            .and_then(|ns| u64::try_from(ns / NANOS_PER_MILLISECOND).ok());
        let observed = message.and_then(|message| {
            state
                .final_content
                .items
                .iter()
                .find(|entry| entry.0 == message.item_id && entry.3 == digest)
        });
        let direct_ms = surfaced.filter(|_| message.is_none())
            .and(state.final_content.direct_ms)
            .filter(|_| text.is_some());
        let source_call_id = surfaced.filter(|_| message.is_none()).and_then(|s| s.source_call_id.clone());
        let source_sampling_request_id = source_call_id.as_ref().and_then(|id| {
            if state.tool_call_timing_overflow != 0 || state.model_request_history_truncated {
                return None;
            }
            let mut calls = state.tool_calls.iter().filter(|c|
                c.source == TurnTimingToolCallSource::Direct && c.call_id == *id);
            let generation = calls.next()?.generation_index?;
            if calls.next().is_some() { return None; }
            let mut requests = state.model_requests.iter().filter(|r| r.generation_index == generation);
            let request = requests.next()?;
            requests.next().is_none().then(|| request.sampling_request_id.clone()).flatten()
        });
        Some(codex_protocol::protocol::TurnFinalTail {
            answer_origin: Some(if message.is_some() { "provider_message" } else { "surfaced_tool_result" }.into()),
            measurement_basis: Some(if observed.is_some() { "matched_message_observations" } else if direct_ms.is_some() { "complete_text_host_observation" } else { "unobserved" }.into()),
            source_call_id,
            source_sampling_request_id,
            measurement_version: 1,
            item_id: message.map(|message| message.item_id.clone()),
            canonical_sha256: digest,
            text_codepoints,
            text_utf8_bytes: text.map(|text| text.len() as u64),
            whitespace_words,
            first_content_host_ms: observed.and_then(|entry| entry.1).or(direct_ms),
            full_content_host_ms: observed.and_then(|entry| entry.2).or(direct_ms),
            reconciled_host_ms,
            // Neither requiredness nor a native render is observable here.
            required_evidence: None,
            native_render_ack: None,
        })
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
