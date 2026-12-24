//! Overflow record schema, request serialization and raw byte accounting.

use std::collections::{BTreeMap, BTreeSet};

use codex_protocol::protocol::{
    NextSampleBlockReason, ToolExecutionId, ToolLifecycleContext, ToolLifecycleTimerWait,
    TokenUsage, TurnTimingProviderTokenUsage, TurnTimingToolCall, TurnTimingToolLifecycleEvent,
};
use codex_protocol::timing::{ResponseQueueTiming, TurnTimingBlockingInterval, TurnTimingDependencyEdge};
use serde::Serialize;
use serde_json::Value;

use super::MAX_PENDING_RAW_BYTES;
use crate::turn_timing::{ModelRequestTiming, ModelRequestTimingFields};

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::turn_timing) enum ArchiveEvent {
    Dependency { edge: TurnTimingDependencyEdge },
    ToolCall {
        call: Box<TurnTimingToolCall>,
        #[serde(skip_serializing_if = "Option::is_none")]
        relay_delivered_at_ns: Option<u64>,
        #[serde(skip_serializing_if = "is_zero")]
        handler_lifecycle_events_omitted_count: u32,
    },
    Lifecycle {
        execution_id: ToolExecutionId,
        call_id: String,
        lifecycle_events: Vec<TurnTimingToolLifecycleEvent>,
        timer_waits: Vec<ToolLifecycleTimerWait>,
        retry_count: u32,
        reentry_count: u32,
        timer_waits_omitted_count: u32,
        #[serde(skip_serializing_if = "is_zero")]
        handler_lifecycle_events_omitted_count: u32,
        output_collected_at_ms: Option<u64>,
        first_poll_to_output_collected_ms: Option<u64>,
        first_poll_to_output_collected_ns: Option<u64>,
        process_alive_at_delivery: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        relay_delivered_at_ns: Option<u64>,
        spawn_to_exit_ns: Option<u64>,
        exit_to_delivery_ns: Option<u64>,
        spawn_to_delivery_ns: Option<u64>,
    },
    SampleBlockReason { reason: NextSampleBlockReason },
    TimerWait { wait: ToolLifecycleTimerWait },
    ModelVisible { execution_id: Option<ToolExecutionId>, at_ms: Option<u64> },
    ProcessExit {
        execution_id: ToolExecutionId,
        event: Option<TurnTimingToolLifecycleEvent>,
        spawn_to_exit_ms: Option<u64>,
        spawn_to_exit_ns: Option<u64>,
    },
    ModelResumed { at_ms: u64, context: ToolLifecycleContext, generation_id: String, dispatch_scoped: bool },
    ReadyToDispatch { duration_ns: u64 },
    BlockingInterval { interval: TurnTimingBlockingInterval },
    ModelRequest { request: ArchivedRequest },
    ModelPhysicalAttempt { attempt: ArchivedPhysicalAttempt },
    ModelTransportObservation { observation_kind: &'static str, observation: Value },
    ModelAttemptDispatch {
        sampling_request_id: String,
        physical_attempt_id: String,
        at_ms: u64,
        recovery_induced: bool,
    },
    ModelAttemptOutcome {
        physical_attempt_id: String,
        at_ms: u64,
        outcome: &'static str,
        native_actionable_output_observed: bool,
        usage: Option<TokenUsage>,
    },
    ModelAttemptUsage {
        sampling_request_id: String,
        physical_attempt_id: String,
        usage: TokenUsage,
    },
    ModelAttemptStream {
        sampling_request_id: String,
        physical_attempt_id: String,
        first_token_ms: Option<u64>,
        stream_delivery: Option<String>,
    },
}

#[derive(Debug, Serialize)]
pub(in crate::turn_timing) struct ArchivedPhysicalAttempt {
    pub sampling_request_id: String,
    pub physical_attempt_id: String,
    pub was_dispatched: bool,
    pub proven_unsent: bool,
    pub response_created: bool,
    pub request_sha256: Option<String>,
    pub section_sha256: Option<BTreeMap<String, String>>,
    pub response_id: Option<String>,
    pub response_queue_timing: Option<BTreeMap<String, ResponseQueueTiming>>,
    pub stream_delivery: Option<String>,
    pub provider_token_usage: Option<TurnTimingProviderTokenUsage>,
}

#[derive(Debug)]
pub(in crate::turn_timing) struct ArchivedRequest {
    request: ModelRequestTiming,
}

impl ArchivedRequest {
    pub(in crate::turn_timing) fn new(request: ModelRequestTiming) -> Self {
        Self { request }
    }

    fn heap_bytes(&self) -> usize {
        let request = &self.request;
        let categories_bytes = request.request_token_categories.as_ref().map_or(0, |categories| {
            string_map_bytes(&categories.prompt_section_sha256).saturating_add(
                vector_with_heap_bytes(&categories.fixed_prefix_changed_categories, String::capacity),
            )
        });
        [
            size_of::<ModelRequestTimingFields>(),
            string_bytes(&request.logical_context_sha256),
            string_bytes(&request.relevant_state_fingerprint),
            string_bytes(&request.failure_fingerprint),
            string_bytes(&request.sampling_request_id),
            string_bytes(&request.estimator_model),
            string_bytes(&request.diagnostics_owner_attempt_id),
            string_bytes(&request.structured_action_fingerprint),
            string_bytes(&request.token_usage_physical_attempt_id),
            string_bytes(&request.prompt_cache_key_fingerprint),
            request.ready_to_dispatch_span_ns.as_ref().map_or(0, |(name, _, _)| name.capacity()),
            vector_with_heap_bytes(&request.physical_attempt_ids, String::capacity),
            vector_bytes(&request.progress_kinds),
            set_string_bytes(&request.dispatched_attempt_ids),
            set_string_bytes(&request.proven_unsent_attempt_ids),
            set_string_bytes(&request.retry_source_response_created_ids),
            string_map_bytes(&request.stream_delivery_by_attempt),
            string_map_bytes(&request.request_sha256_by_attempt),
            string_map_bytes(&request.response_id_by_attempt),
            map_bytes(&request.request_section_sha256_by_attempt, string_map_bytes),
            map_bytes(&request.response_queue_timing_by_attempt, |stages| map_bytes(stages, |_| 0)),
            map_bytes(&request.token_usage_by_attempt, |_| 0),
            categories_bytes,
        ].into_iter().fold(0, usize::saturating_add)
    }
}

impl Serialize for ArchivedRequest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Use the canonical request projection on the blocking writer. Do not
        // clone/encode nested maps on the live path that evicts the row.
        let mut saturated_fields = 0;
        let row = self.request.protocol_model_request(&mut saturated_fields);
        #[derive(Serialize)]
        struct Record<'a> {
            timing: codex_protocol::protocol::TurnTimingModelRequest,
            saturated_fields: u32,
            logical_request_sequence: u64,
            generation_owner: bool,
            final_answer_emitted: bool,
            failure_fingerprint: Option<&'a str>,
            structured_action_fingerprint: Option<&'a str>,
            dispatched_attempt_ids: &'a BTreeSet<String>,
            proven_unsent_attempt_ids: &'a BTreeSet<String>,
        }
        Record {
            timing: row,
            saturated_fields,
            logical_request_sequence: self.request.logical_request_sequence,
            generation_owner: self.request.generation_owner,
            final_answer_emitted: self.request.final_answer_emitted,
            failure_fingerprint: self.request.failure_fingerprint.as_deref(),
            structured_action_fingerprint: self.request.structured_action_fingerprint.as_deref(),
            dispatched_attempt_ids: &self.request.dispatched_attempt_ids,
            proven_unsent_attempt_ids: &self.request.proven_unsent_attempt_ids,
        }.serialize(serializer)
    }
}

fn map_bytes<V>(map: &BTreeMap<String, V>, heap: impl Fn(&V) -> usize) -> usize {
    // Charge tree node overhead conservatively as well as owned string buffers.
    let row = size_of::<(String, V)>().saturating_mul(4);
    let mut size = row.saturating_mul(map.len());
    for (key, value) in map {
        if size > MAX_PENDING_RAW_BYTES { break; }
        size = size.saturating_add(key.capacity()).saturating_add(heap(value));
    }
    size
}

fn string_map_bytes(map: &BTreeMap<String, String>) -> usize {
    map_bytes(map, String::capacity)
}

fn set_string_bytes(set: &BTreeSet<String>) -> usize {
    let mut size = size_of::<String>().saturating_mul(4).saturating_mul(set.len());
    for value in set {
        if size > MAX_PENDING_RAW_BYTES { break; }
        size = size.saturating_add(value.capacity());
    }
    size
}

fn value_heap_bytes(value: &Value, depth: u8) -> usize {
    if depth == 32 {
        return MAX_PENDING_RAW_BYTES.saturating_add(1);
    }
    match value {
        Value::String(value) => value.capacity(),
        Value::Number(value) => value.as_str().len(),
        Value::Array(values) => {
            let mut bytes = vector_bytes(values);
            for value in values {
                if bytes > MAX_PENDING_RAW_BYTES { break; }
                bytes = bytes.saturating_add(value_heap_bytes(value, depth + 1));
            }
            bytes
        }
        Value::Object(values) => {
            let mut bytes = size_of::<(String, Value)>().saturating_mul(4).saturating_mul(values.len());
            for (name, value) in values {
                if bytes > MAX_PENDING_RAW_BYTES { break; }
                bytes = bytes.saturating_add(name.capacity())
                    .saturating_add(value_heap_bytes(value, depth + 1));
            }
            bytes
        }
        _ => 0,
    }
}

fn is_zero(value: &impl PartialEq<u32>) -> bool {
    *value == 0
}

fn string_bytes(value: &Option<String>) -> usize {
    value.as_ref().map_or(0, String::capacity)
}

fn vector_bytes<T>(values: &Vec<T>) -> usize {
    values.capacity().saturating_mul(size_of::<T>())
}

fn vector_with_heap_bytes<T>(values: &Vec<T>, heap_bytes: impl Fn(&T) -> usize) -> usize {
    let mut total = vector_bytes(values);
    for value in values {
        if total > MAX_PENDING_RAW_BYTES {
            break;
        }
        total = total.saturating_add(heap_bytes(value));
    }
    total
}

fn timer_wait_bytes(waits: &Vec<ToolLifecycleTimerWait>) -> usize {
    vector_with_heap_bytes(waits, |wait| wait.wait_kind.capacity())
}

impl ArchiveEvent {
    // Count owned backing allocations, including spare capacity. The slot
    // budget separately bounds the channel and reservation bookkeeping.
    pub(super) fn heap_bytes(&self) -> usize {
        match self {
            Self::Dependency { edge } => edge
                .dependent
                .capacity()
                .saturating_add(edge.prerequisite.capacity())
                .saturating_add(edge.relation.capacity()),
            Self::ToolCall { call, .. } => {
                let git_dependencies = &call.workspace_evidence_before_timed_out_git_dependencies;
                [
                    size_of::<TurnTimingToolCall>(),
                    call.call_id.capacity(),
                    call.tool_name.capacity(),
                    call.execution_id.0.capacity(),
                    call.sampling_generation_id.0.capacity(),
                    string_bytes(&call.parent_call_id),
                    string_bytes(&call.parent_cell_id),
                    string_bytes(&call.runtime_tool_call_id),
                    string_bytes(&call.outcome),
                    vector_bytes(&call.lifecycle_events),
                    timer_wait_bytes(&call.timer_waits),
                    vector_with_heap_bytes(git_dependencies, String::capacity),
                ]
                .into_iter()
                .fold(0, usize::saturating_add)
            }
            Self::Lifecycle {
                execution_id,
                call_id,
                lifecycle_events,
                timer_waits,
                ..
            } => execution_id
                .0
                .capacity()
                .saturating_add(call_id.capacity())
                .saturating_add(vector_bytes(lifecycle_events))
                .saturating_add(timer_wait_bytes(timer_waits)),
            Self::TimerWait { wait } => wait.wait_kind.capacity(),
            Self::ModelVisible { execution_id, .. } => {
                execution_id.as_ref().map_or(0, |id| id.0.capacity())
            }
            Self::ProcessExit { execution_id, .. } => execution_id.0.capacity(),
            Self::ModelResumed { generation_id, .. } => generation_id.capacity(),
            Self::BlockingInterval { interval } => interval
                .dependent
                .capacity()
                .saturating_add(interval.prerequisite.capacity()),
            Self::SampleBlockReason { .. } | Self::ReadyToDispatch { .. } => 0,
            Self::ModelRequest { request } => request.heap_bytes(),
            Self::ModelTransportObservation { observation, .. } => value_heap_bytes(observation, 0),
            Self::ModelPhysicalAttempt { attempt } => [
                attempt.sampling_request_id.capacity(),
                attempt.physical_attempt_id.capacity(),
                string_bytes(&attempt.request_sha256),
                string_bytes(&attempt.response_id),
                string_bytes(&attempt.stream_delivery),
                attempt.section_sha256.as_ref().map_or(0, string_map_bytes),
                attempt.response_queue_timing.as_ref().map_or(0, |stages| map_bytes(stages, |_| 0)),
            ].into_iter().fold(0, usize::saturating_add),
            Self::ModelAttemptDispatch { sampling_request_id, physical_attempt_id, .. }
            | Self::ModelAttemptUsage { sampling_request_id, physical_attempt_id, .. } =>
                sampling_request_id.capacity().saturating_add(physical_attempt_id.capacity()),
            Self::ModelAttemptOutcome { physical_attempt_id, .. } => physical_attempt_id.capacity(),
            Self::ModelAttemptStream { sampling_request_id, physical_attempt_id, stream_delivery, .. } =>
                sampling_request_id.capacity().saturating_add(physical_attempt_id.capacity())
                    .saturating_add(string_bytes(stream_delivery)),
        }
    }
}
