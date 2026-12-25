//! Measures the tail that follows the final content of a turn.

use std::collections::VecDeque;

use codex_api::ResponseEvent;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::TurnTimingToolCallSource;
use sha2::Digest;
use sha2::Sha256;

use super::super::NANOS_PER_MILLISECOND;
use super::super::TurnTimingState;

/// Item id, first-content ms, full-content ms and content SHA-256.
type FinalContentObservation = (String, Option<u64>, Option<u64>, Option<String>);

#[derive(Clone, Debug, Default)]
pub(in crate::turn_timing) struct FinalContentObservations {
    active_item: Option<String>,
    // Bounded by candidates, not final text length. No content is retained.
    items: VecDeque<FinalContentObservation>,
    direct_ms: Option<u64>,
}

impl FinalContentObservations {
    pub(super) fn observe(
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
}
