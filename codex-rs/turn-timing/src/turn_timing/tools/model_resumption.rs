//! Links a dispatched model request to the tool results it consumes, and says which rows still wait for one.

use codex_protocol::protocol::NextSampleBlockReason;
use codex_protocol::protocol::ToolLifecycleBoundary;
use codex_protocol::protocol::TurnTimingToolCall;

use crate::turn_timing::ArchiveEvent;
use crate::turn_timing::ArchiveProducer;
use crate::turn_timing::TurnTimingStateInner;
use crate::turn_timing::blocking;
use crate::turn_timing::labels::DependencyRelation;
use crate::turn_timing::u128_to_u64_ms;

/// The rows added since the last one a model request resumed, newest first.
/// An undelivered row older than a resumed one is not included, although
/// [`consume_tool_results`] can still resume it.
pub(in crate::turn_timing) fn rows_since_last_resumed(
    tool_calls: &mut [TurnTimingToolCall],
) -> impl Iterator<Item = &mut TurnTimingToolCall> {
    tool_calls.iter_mut().rev()
        .take_while(|tool_call| tool_call.model_resumed_at_ms.is_none())
}

pub(in crate::turn_timing) fn consume_tool_results(
    archive: &mut ArchiveProducer,
    state: &mut std::sync::MutexGuard<'_, TurnTimingStateInner>,
    resumed_generation_id: &str,
    previous_generation: Option<String>,
    sample: crate::turn_timing::ClockSample,
    lifecycle_context: codex_protocol::protocol::ToolLifecycleContext,
    ready_to_dispatch_ns: Option<u64>,
) {
    let mut consumed_tools = Vec::new();
    if let Some(model_resumed_at_ms) = state
        .elapsed_since_start(sample.time.monotonic_ns)
        .map(u128_to_u64_ms)
    {
        state.archive_record(archive, false, || ArchiveEvent::ModelResumed { at_ms: model_resumed_at_ms, context: lifecycle_context, generation_id: resumed_generation_id.to_owned(), dispatch_scoped: true });
        for tool_call in state.tool_calls.iter_mut().rev() {
            // Rows without delivery stay pending behind newer resumed ones.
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
                resumed_generation_id.to_owned(), previous, DependencyRelation::ContinuesGeneration));
        }
        for execution_id in consumed_tools {
            dropped_dependencies.extend(blocking::record_dependency(evidence, resumed_generation_id.to_owned(), execution_id, DependencyRelation::ConsumesToolResult));
        }
        evidence.dropped_dependencies =
            evidence.dropped_dependencies.saturating_add(unrecorded_consumptions);
    }
    for edge in dropped_dependencies {
        state.archive_record(archive, true, || ArchiveEvent::Dependency { edge });
    }
}
