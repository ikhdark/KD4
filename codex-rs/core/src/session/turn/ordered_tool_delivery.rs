//! Relaying in-flight tool results to history in provider order.

use std::collections::VecDeque;
use std::sync::Arc;

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use futures::future::BoxFuture;
use futures::StreamExt;
use futures::stream::FuturesOrdered;
use tokio_util::task::AbortOnDropHandle;
use tracing::error;
use tracing::instrument;
use tracing::trace;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::state::SamplingAdmission;
use crate::state::TurnTerminalCoordinator;
use crate::output_item_completion::InFlightToolCall;
use crate::output_item_completion::InFlightToolResult;
use crate::tools::parallel::required_terminal::RequiredToolTerminal;
use crate::tools::parallel::ToolCallRuntime;
use crate::session::turn::background_completions::BackgroundCommandCompletion;
use crate::session::turn::sample_readiness::reconcile_turn_progress;
use crate::session::turn::background_completions::BackgroundCompletionDestination;
use crate::session::turn::background_completions::collect_and_commit_background;
use crate::session::turn::sample_readiness::record_reconciliation;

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
