use std::collections::VecDeque;
use std::sync::Arc;

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::NextSampleBlockReason;
use codex_protocol::protocol::ToolLifecycleTimerWait;
use futures::future::BoxFuture;
use futures::StreamExt;
use futures::stream::FuturesOrdered;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::error;
use tracing::instrument;
use tracing::trace;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::state::SamplingAdmission;
use crate::state::TurnTerminalCoordinator;
use crate::stream_events_utils::InFlightToolCall;
use crate::stream_events_utils::InFlightToolResult;
use crate::tools::code_mode::PendingContinuationAcknowledgment;
use crate::tools::context::RequiredToolTerminal;
use crate::tools::parallel::ToolCallRuntime;
use crate::turn_timing::TurnTimingState;

/// Shared preview token budget for one background completion batch. The
/// contextual envelope separately limits bytes after escaping.
const BACKGROUND_COMPLETION_OUTPUT_TOKENS: usize = 700;
const BACKGROUND_COMPLETION_LIMIT: usize = 4;
pub(super) type BackgroundCommandCompletion = (u32, crate::tools::context::ExecCommandToolOutput);

impl Session {
    /// Automatic drains have no tool invocation to run the launch's PostToolUse.
    /// Leave first collection to the normal interaction handler when it has work.
    pub(crate) fn command_completion_requires_hook(&self) -> bool {
        let hooks = self.hooks();
        if !hooks.has_handler_for(codex_protocol::protocol::HookEventName::PostToolUse) {
            return false;
        }
        let name = crate::tools::hook_names::HookToolName::exec_command();
        !hooks.plan_post_tool_use(name.name(), name.matcher_aliases()).is_empty()
    }
}

/// Render the results of ordinary empty polls. A short batch uses one
/// fragment; oversized batches keep each terminal receipt intact rather than
/// letting the envelope splice together fields from different commands.
async fn background_completion_receipts(
    sess: &Session,
    receipts: &[BackgroundCommandCompletion],
) -> Vec<ResponseItem> {
    use crate::context::AdditionalContextUserFragment;
    use crate::context::ContextualUserFragment;

    fn encode(entries: &[serde_json::Value]) -> String {
        serde_json::json!({
            "background_completion": entries,
            "note": concat!(
                "Execution evidence only. Check shutdown and success separately from exit. ",
                "Use continuation only for remaining output. Do not restart. ",
                "Only available references support read_tool_output. The recovery tail cannot restore uncaptured bytes. ",
                "For cached streams use manage_process/interact with session_id, incarnation, chars:\"\", recover_streams:true; check streams_complete.",
            ),
        })
        .to_string()
    }

    fn fragment(value: String) -> ResponseItem {
        ContextualUserFragment::into(AdditionalContextUserFragment::new(
            "background_completion".to_string(),
            value,
        ))
    }

    fn set_preview(
        entry: &mut serde_json::Value,
        output: &crate::tools::context::ExecCommandToolOutput,
        tokens: usize,
    ) {
        let preview = output.truncated_output(tokens);
        entry["current_chunk_display_complete"] = (preview.as_bytes() == output.raw_output.as_slice()
            && output.collector_complete != Some(false)
            && output.output_ranges.as_ref().is_none_or(|ranges| ranges.gap.is_none()))
            .into();
        entry["output"] = preview.into();
    }

    if receipts.is_empty() {
        return Vec::new();
    }
    let per_receipt_tokens = (BACKGROUND_COMPLETION_OUTPUT_TOKENS / receipts.len()).max(120);
    let mut entries = Vec::with_capacity(receipts.len());
    for (session_id, output) in receipts {
        let reference = crate::tools::command_output_artifact::RawOutputArtifact::output_reference(
            output.raw_output_artifact.as_ref(),
        );
        let incarnation = sess.services.unified_exec_manager.receipt_incarnation(*session_id).await;
        let artifact_id = output
            .raw_output_artifact
            .as_ref()
            .and_then(|artifact| artifact.model_projection().0.map(|id| id.to_string()));
        let collected = output.process_exited && output.process_id.is_none()
            && output.output_drained() == Some(true);
        let mut entry = serde_json::json!({
            "call_id": output.event_call_id,
            "session_id": session_id,
            "command": output.hook_command.as_deref().map(|command| {
                command.chars().take(160).collect::<String>()
            }),
            "exit_code": output.exit_code,
            "process_exited": output.process_exited,
            "output_drained": output.output_drained(),
            "incarnation": incarnation,
            "shutdown": output.session_capabilities.and_then(|caps| caps.shutdown),
            "success": if collected { output.terminal_success() } else { None },
            "capture_complete": reference["capture_complete"],
            "retrieval_availability": reference["retrieval_availability"],
            "missing_bytes": reference["missing_bytes"],
            "retained_bytes": reference["retained_bytes"],
            "error": output.error,
            "raw_output_artifact_id": artifact_id,
        });
        set_preview(&mut entry, output, per_receipt_tokens);
        if let Some(id) = &output.validation_receipt_id {
            entry["validation_receipt_id"] = serde_json::json!(id);
            if let Some(evidence) = &output.criterion_evidence {
                entry["criterion_evidence"] = serde_json::json!(evidence);
            }
        }
        // Reuse the capture owner's executable selector. An ID alone may be
        // pending, private to a failed writer or wholly unavailable.
        if artifact_id.is_some()
            && entry["raw_output_artifact_id"] == reference["artifact_id"]
            && reference["retrieval_availability"] == codex_tool_artifacts::RetrievalAvailability::Available.as_str()
            && reference["retained_bytes"].as_u64().is_some_and(|bytes| bytes > 0)
            && let Some(recovery) = reference.get("recovery")
        {
            entry["recovery"] = recovery.clone();
        }
        if let Some(handle) = output.collection_handle() {
            entry["continuation"] = serde_json::json!(handle);
        }
        entries.push(entry);
    }
    let batch = encode(&entries);
    if !AdditionalContextUserFragment::value_requires_recovery(&batch) {
        return vec![fragment(batch)];
    }

    entries
        .into_iter()
        .zip(receipts)
        .map(|(mut entry, (_, output))| {
            let mut value = encode(std::slice::from_ref(&entry));
            if AdditionalContextUserFragment::value_requires_recovery(&value) {
                // Command, error and output are display text; never truncate
                // the handle, completion state or artifact identity.
                for key in ["command", "error"] {
                    if let Some(text) = entry[key].as_str()
                        && let Some((end, _)) = text.char_indices().nth(64)
                    {
                        entry[key] = format!("{}…", &text[..end]).into();
                    }
                }
                set_preview(&mut entry, output, 64);
                value = encode(std::slice::from_ref(&entry));
                if AdditionalContextUserFragment::value_requires_recovery(&value) {
                    entry["current_chunk_display_complete"] = false.into();
                    entry["output"] = "Output preview omitted.".into();
                    entry["command"] = serde_json::Value::Null;
                    entry["error"] = entry["error"].as_str().map(|_| "Error detail omitted.").into();
                    value = encode(std::slice::from_ref(&entry));
                    if AdditionalContextUserFragment::value_requires_recovery(&value) {
                        // Never clip an unusually large call ID or a proof that
                        // embeds it. Session, incarnation and recovery stay exact.
                        for key in ["call_id", "validation_receipt_id", "criterion_evidence"] {
                            entry[key] = serde_json::Value::Null;
                        }
                        value = encode(std::slice::from_ref(&entry));
                    }
                }
            }
            fragment(value)
        })
        .collect()
}

enum BackgroundCompletionDestination {
    CommandsBeforeHistory(Vec<u32>),
    FinalTool {
        call_id: String,
        response_items: Vec<ResponseItem>,
        pending_continuation_ack: Option<PendingContinuationAcknowledgment>,
    },
}

/// A sampling boundary can follow a response with no tool relay, or a
/// tracked command can become ready after the relay's final sweep. Commit these
/// receipts before history capture, without waiting for running commands.
pub(super) async fn collect_ready_commands_before_history(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    process_ids: Vec<u32>,
) -> std::io::Result<Vec<BackgroundCommandCompletion>> {
    if process_ids.is_empty() {
        return Ok(Vec::new());
    }
    collect_and_commit_background(
        sess,
        turn_context,
        BackgroundCompletionDestination::CommandsBeforeHistory(process_ids),
    )
    .await
}

/// Acquire commit ownership before polling can acknowledge output. If the turn
/// worker drops, stop polling but persist the collected prefix and any final
/// tool response before terminal history is flushed.
async fn collect_and_commit_background(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    destination: BackgroundCompletionDestination,
) -> std::io::Result<Vec<BackgroundCommandCompletion>> {
    let stop_collection = CancellationToken::new();
    let _stop_collection_on_drop = stop_collection.clone().drop_guard();
    let commit_owner = sess.retain_tool_dispatch_commit();
    let sess = Arc::clone(sess);
    let turn_context = Arc::clone(turn_context);
    let terminal_tasks = sess.terminal_tasks.clone();
    terminal_tasks
        .spawn(async move {
            let _commit_owner = commit_owner;
            let mut receipts = Vec::with_capacity(BACKGROUND_COMPLETION_LIMIT);
            let process_ids = match &destination {
                BackgroundCompletionDestination::CommandsBeforeHistory(ids) => Some(ids.as_slice()),
                BackgroundCompletionDestination::FinalTool { .. } => None,
            };
            tokio::select! {
                biased;
                _ = stop_collection.cancelled() => {}
                () = sess.services.unified_exec_manager.collect_exited_background_results(
                    turn_context.model_info.truncation_policy.into(),
                    BACKGROUND_COMPLETION_OUTPUT_TOKENS,
                    BACKGROUND_COMPLETION_LIMIT,
                    process_ids,
                    &mut receipts,
                ) => {}
            }
            let items = background_completion_receipts(&sess, &receipts).await;
            match destination {
                BackgroundCompletionDestination::CommandsBeforeHistory(_) => {
                    if !items.is_empty() {
                        sess.record_conversation_items(&turn_context, &items).await?;
                    }
                }
                BackgroundCompletionDestination::FinalTool {
                    call_id,
                    mut response_items,
                    pending_continuation_ack,
                } => {
                    response_items.extend(items);
                    sess.record_tool_completion_ordered(
                        &turn_context,
                        &call_id,
                        &response_items,
                        pending_continuation_ack,
                    )
                    .await?;
                }
            }
            if !receipts.is_empty() {
                turn_context.interventions.background_delivered();
            }
            Ok(receipts)
        })
        .await
        .map_err(std::io::Error::other)?
}

#[instrument(target = "codex_core::session::turn", level = "trace", skip_all)]
pub(super) async fn drain_in_flight_with_buffer(
    completed: &mut VecDeque<InFlightToolResult>,
    in_flight: &mut FuturesOrdered<BoxFuture<'static, InFlightToolResult>>,
    sess: Arc<Session>,
    turn_context: Arc<TurnContext>,
    terminal: &TurnTerminalCoordinator,
    reconcile_interruption: bool,
) -> CodexResult<(
    Option<RequiredToolTerminal>,
    Vec<BackgroundCommandCompletion>,
    bool,
)> {
    let mut first_error = None;
    let mut first_required_terminal = None;
    let mut background_completions = Vec::new();
    // None means the interrupted generation has no committed tool completions.
    let mut interruption_checkpoint = None;
    let mut active_without_pending_passes = 0_u8;
    loop {
        let pending_tool_count = completed.len().saturating_add(in_flight.len());
        let reason = reconcile_turn_progress(
            &turn_context.turn_timing_state,
            pending_tool_count,
            &mut active_without_pending_passes,
        );
        turn_context.turn_timing_state.record_next_sample_block_reason(reason);
        trace!(target: "codex_core::session::turn", ?reason, pending_tool_count, "tool relay reconciliation");
        let completion = if let Some(completion) = completed.pop_front() {
            completion
        } else {
            let Some(completion) = turn_context.turn_timing_state.observe_wait(
                "sampling", "tool-relay:ordered-results",
                codex_protocol::timing::TurnTimingBlockingCategory::DependencyWait,
                in_flight.next(),
            ).await else {
                break;
            };
            completion
        };
        let expected_execution_id = completion.timing.execution_id().clone();
        let stale_relay_error = (completion.execution_id != expected_execution_id).then(|| {
            CodexErr::Fatal(format!(
                "stale tool relay completion for {}: expected {}, received {}",
                completion.call_id, expected_execution_id.0, completion.execution_id.0,
            ))
        });
        if let Some(err) = stale_relay_error.as_ref() {
            error!(target: "codex_core::session::turn", "{err}");
            completion.timing.abandon_relay();
        } else {
            completion.timing.mark_relay_delivery(&completion.execution_id);
            turn_context
                .turn_timing_state
                .update_tool_dispatch_lifecycle(
                    &completion.call_id,
                    &completion.execution_id,
                    completion.timing.snapshot(tokio::time::Instant::now()),
                );
        }
        let (
            response_input,
            required_terminal,
            completion_error,
            failure_detail,
            pending_continuation_ack,
            settled_for_interruption,
        ) = match stale_relay_error {
            Some(err) => {
                let response_input =
                    ToolCallRuntime::failure_response_for_message(&completion.call, err.to_string());
                (response_input, None, Some(err), None, None, false)
            }
            None => match completion.result {
                Ok(completion) => (
                    completion.response,
                    completion.required_terminal,
                    None,
                    completion.failure_detail,
                    completion.pending_continuation_ack,
                    completion.settled_for_interruption,
                ),
                Err(err) => {
                    error!(target: "codex_core::session::turn", "in-flight tool future failed during drain: {err}");
                    let response_input =
                        ToolCallRuntime::failure_response_for_message(&completion.call, err.to_string());
                    (response_input, None, Some(err), None, None, false)
                }
            },
        };
        let mut response_items = vec![response_input.into()];
        response_items.extend(failure_detail);
        // Event-driven completion delivery: after the generation's final result,
        // attach terminal results of yielded commands that already exited so
        // the next request carries them without a model-issued poll.
        let collect_background = completed.is_empty()
            && in_flight.is_empty()
            && first_error.is_none()
            && first_required_terminal.is_none()
            && completion_error.is_none()
            && required_terminal.is_none();
        let call_id = completion.call_id;
        let commit = async {
            if !collect_background {
                sess.record_tool_completion_ordered(
                    &turn_context, &call_id, &response_items, pending_continuation_ack,
                )
                .await?;
                return Ok(Vec::new());
            }

            collect_and_commit_background(
                &sess,
                &turn_context,
                BackgroundCompletionDestination::FinalTool {
                    call_id,
                    response_items,
                    pending_continuation_ack,
                },
            )
            .await
        };
        tokio::pin!(commit);
        let commit_result = loop {
            tokio::select! {
                biased;
                result = &mut commit => break result,
                Some(result) = in_flight.next(), if !in_flight.is_empty() => {
                    // Keep admitted work progressing, but never deliver a
                    // successor before this durable ordered commit finishes.
                    completed.push_back(result);
                }
            }
        };
        match commit_result {
            Ok(receipts) => {
                background_completions.extend(receipts);
                if reconcile_interruption {
                    interruption_checkpoint = Some(
                        interruption_checkpoint.unwrap_or(true)
                            && settled_for_interruption
                            && required_terminal.is_none(),
                    );
                }
            }
            Err(err) => {
                if let SamplingAdmission::Fenced(generation) = terminal.sampling_admission() {
                    let _ = terminal.mark_interrupt_persistence_failed(&generation);
                    return Err(CodexErr::Fatal(format!(
                        "failed to append interrupted tool output in order: {err}"
                    )));
                }
                return Err(CodexErr::Fatal(format!(
                    "failed to durably append tool output in order: {err}"
                )));
            }
        }
        record_reconciliation(
            &turn_context.turn_timing_state,
            completed.len().saturating_add(in_flight.len()),
            &mut active_without_pending_passes,
            if completion_error.is_some() {
                "relay error delivery"
            } else {
                "relay delivery"
            },
        );
        if first_error.is_none() {
            first_error = completion_error;
        }
        if first_required_terminal.is_none() {
            first_required_terminal = required_terminal;
        }
    }
    first_error.map_or(
        Ok((
            first_required_terminal,
            background_completions,
            interruption_checkpoint.unwrap_or(false),
        )),
        Err,
    )
}

pub(super) fn reconcile_turn_progress(
    turn_timing_state: &TurnTimingState,
    pending_tool_count: usize,
    active_without_pending_passes: &mut u8,
) -> NextSampleBlockReason {
    let context = turn_timing_state.lifecycle_context();
    if pending_tool_count == 0 && context.active_tool_count > 0 {
        *active_without_pending_passes = active_without_pending_passes.saturating_add(1);
        trace!(target: "codex_core::session::turn",
            active_without_pending_passes = *active_without_pending_passes,
            active_tool_count = context.active_tool_count,
            "active tool lifecycle is awaiting a later reconciliation pass"
        );
    } else {
        *active_without_pending_passes = 0;
    }

    if context.active_tool_count > 0 {
        NextSampleBlockReason::WaitingForTool
    } else if context.relay_queue_depth > 0 {
        NextSampleBlockReason::WaitingForDelivery
    } else if context.parallel_gate_waiter_count > 0 || context.sampling_gate_waiter_count > 0 {
        NextSampleBlockReason::WaitingForGate
    } else if context.process_output_waiter_count > 0 {
        NextSampleBlockReason::WaitingForProcessCleanup
    } else if pending_tool_count > 0 {
        NextSampleBlockReason::WaitingForTool
    } else {
        NextSampleBlockReason::ReadyToSample
    }
}

pub(super) fn hold_sampling_readiness_for_ordered_prefix(
    reason: NextSampleBlockReason,
) -> NextSampleBlockReason {
    if reason == NextSampleBlockReason::ReadyToSample {
        // The provider request is not dispatchable until its sampling boundary (and, when
        // present, the matching tool manifest) has joined the ordered rollout. Keep the timing
        // state blocked until that append and context binding both succeed.
        NextSampleBlockReason::WaitingForDelivery
    } else {
        reason
    }
}

// Completion, relay enqueue and tool admission must not wait for diagnostic
// archive I/O. Keep their live reconciliation and reservation at the caller.
pub(crate) fn reconcile_turn_progress_event(
    turn_timing_state: &TurnTimingState,
    pending_tool_count: usize,
    event: &'static str,
) -> NextSampleBlockReason {
    let mut active_without_pending_passes = 0;
    record_reconciliation(
        turn_timing_state,
        pending_tool_count,
        &mut active_without_pending_passes,
        event,
    )
}

pub(crate) async fn reconcile_turn_progress_event_async(
    turn_timing_state: &TurnTimingState,
    pending_tool_count: usize,
    event: &'static str,
) {
    let mut active_without_pending_passes = 0;
    record_reconciliation_async(
        turn_timing_state,
        pending_tool_count,
        &mut active_without_pending_passes,
        event,
    )
    .await;
}

fn record_reconciliation(
    turn_timing_state: &TurnTimingState,
    pending_tool_count: usize,
    active_without_pending_passes: &mut u8,
    event: &'static str,
) -> NextSampleBlockReason {
    let reason = reconcile_turn_progress(
        turn_timing_state,
        pending_tool_count,
        active_without_pending_passes,
    );
    turn_timing_state.record_next_sample_block_reason(reason);
    trace_reconciliation(reason, pending_tool_count, event);
    reason
}

async fn record_reconciliation_async(
    turn_timing_state: &TurnTimingState,
    pending_tool_count: usize,
    active_without_pending_passes: &mut u8,
    event: &'static str,
) {
    let reason = reconcile_turn_progress(
        turn_timing_state,
        pending_tool_count,
        active_without_pending_passes,
    );
    turn_timing_state.record_next_sample_block_reason_async(reason).await;
    trace_reconciliation(reason, pending_tool_count, event);
}

pub(super) async fn record_sampling_timer_reconciliation(
    turn_timing_state: &TurnTimingState,
    wait: ToolLifecycleTimerWait,
    active_without_pending_passes: &mut u8,
    event: &'static str,
) {
    let reason = turn_timing_state
        .record_sampling_timer_wait_and_block_reason(wait, || {
            reconcile_turn_progress(turn_timing_state, 0, active_without_pending_passes)
        })
        .await;
    trace_reconciliation(reason, 0, event);
}

fn trace_reconciliation(reason: NextSampleBlockReason, pending_tool_count: usize, event: &'static str) {
    trace!(target: "codex_core::session::turn", ?reason, pending_tool_count, event, "turn progress reconciled");
}

pub(super) fn start_eager_tool_future(future: InFlightToolCall) -> BoxFuture<'static, InFlightToolResult> {
    // Dropping a raw Tokio JoinHandle detaches its task. Keeping the abort-on-drop
    // wrapper inside the ordered future makes collection teardown abort eager work.
    let call_id = future.call_id.clone();
    let call = future.call.clone();
    let execution_id = future.execution_id.clone();
    let timing = Arc::clone(&future.timing);
    let handle = AbortOnDropHandle::new(tokio::spawn(future.into_future()));
    Box::pin(async move {
        match handle.await {
            Ok(result) => result,
            Err(err) => {
                timing.mark_relay_enqueue();
                InFlightToolResult {
                    call,
                    call_id,
                    execution_id,
                    timing,
                    result: Err(CodexErr::Fatal(format!("eager tool task failed: {err}"))),
                }
            }
        }
    })
}
