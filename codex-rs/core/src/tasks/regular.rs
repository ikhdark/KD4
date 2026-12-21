use std::future::Future;
use std::sync::Arc;

use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use crate::session::TurnInput;
use crate::session::turn::LogicalGenerationBudget;
use crate::session::turn::run_turn;
use crate::session::turn_context::TurnContext;
use crate::state::TaskKind;
use codex_protocol::ResponseItemId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;
use tracing::Instrument;
use tracing::trace_span;

use super::SessionTask;
use super::SessionTaskResult;
use super::TurnTaskResult;

#[derive(Default)]
pub(crate) struct RegularTask;

impl RegularTask {
    pub(crate) fn new() -> Self {
        Self
    }
}

impl SessionTask for RegularTask {
    fn kind(&self) -> TaskKind {
        TaskKind::Regular
    }

    fn span_name(&self) -> &'static str {
        "session_task.turn"
    }

    fn run(
        self: Arc<Self>,
        session: Arc<crate::session::session::Session>,
        ctx: Arc<TurnContext>,
        input: Vec<TurnInput>,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'static, SessionTaskResult> {
        Box::pin(async move {
            let sess = session;
            let turn_extension_data = Arc::clone(&ctx.extension_data);
            let run_turn_span = trace_span!("run_turn");
            // Emit the turn lifecycle immediately. Startup prewarm ownership is claimed only at the
            // first model-send boundary, after ordinary turn preparation has completed.
            let compaction = ctx.extension_data
                .get_or_init(crate::compact::inline::InlineCompaction::default);
            sess.emit_turn_started(&ctx).await;
            let mut next_input = input;
            let mut logical_generation_budget = LogicalGenerationBudget::default();
            // Re-entry handles late input in this same turn. Keep its sticky
            // routing state; dispatch still checks the exact inherited prefix.
            let mut continuing_client_session = None;
            loop {
                let mut final_response_client_session = None;
                let mut turn_result = Box::pin(run_turn(
                    Arc::clone(&sess),
                    (Arc::clone(&ctx), Arc::clone(&turn_extension_data)),
                    next_input,
                    continuing_client_session.take(),
                    &mut final_response_client_session,
                    &mut logical_generation_budget,
                    cancellation_token.child_token(),
                ))
                .instrument(run_turn_span.clone())
                .await?;
                if !should_reenter_regular_task(
                    &turn_result,
                    sess.input_queue.has_pending_input(&sess.active_turn),
                )
                .await
                {
                    // Hooks and pending-input admission have selected the final owner.
                    // Surfaced candidates already passed this exact prepared contract;
                    // ordinary (including absent) finals must satisfy it too. A turn that
                    // already recorded a terminal error has no final; keep that cause.
                    validate_final_response(&ctx, &turn_result).await?;
                    let reconciled_epoch = turn_result.reconciled_final_epoch;
                    // Recheck receipt-bound answers at their first client publication,
                    // after schema validation and completion hooks. Order that check
                    // and publication with any in-flight durable plan update.
                    let plan_store = &sess.services.plan_store;
                    let validation_publication = if reconciled_epoch.is_some() {
                        let publication = tokio::select! {
                            biased;
                            _ = cancellation_token.cancelled() => return Err(codex_protocol::error::CodexErr::TurnAborted),
                            guard = plan_store.publication_guard() => guard,
                        };
                        if let Some(mut plan) = plan_store.execution_snapshot().await
                            && ctx.extension_data.get::<crate::agent::task_coordinator::AuthoredReceiptSealed>().is_none()
                        {
                            if !plan.validation_receipts.is_empty() {
                                tokio::select! {
                                    biased;
                                    _ = cancellation_token.cancelled() => return Err(codex_protocol::error::CodexErr::TurnAborted),
                                    () = crate::session::turn_execution::observe_plan_validation(&sess, &ctx, &mut plan) => {}
                                }
                            }
                            // Open plan steps never withhold an answer. Only validation the
                            // harness itself retained, and which no longer matches the inputs,
                            // still does.
                            let stale = plan.obligations.unresolved.iter()
                                .filter(|id| plan.stale_validation_ids.contains(*id))
                                .collect::<Vec<_>>();
                            if !stale.is_empty() {
                                drop(publication);
                                turn_result.discard_unpublished_answer();
                                ctx.extension_data.remove::<crate::stream_events_utils::DeferredFinalOutput>();
                                let assessment = turn_result.completion_assessment.get_or_insert_with(Default::default);
                                for id in stale {
                                    let reason = plan.stale_validation_reasons.get(id).copied()
                                        .unwrap_or("receipt no longer matches the current inputs");
                                    let gap = format!("Declared plan requirement {id} is unresolved at final publication: retained native validation receipt rejected: {reason}.");
                                    if !assessment.verification_gaps.contains(&gap) {
                                        assessment.verification_gaps.push(gap);
                                    }
                                }
                                let disposition = assessment.task_disposition.get_or_insert_with(||
                                    codex_protocol::protocol::TurnTaskDisposition {
                                        schema_version: 1, plan_revision: None, input_revision: None,
                                        mutation_revision: 0, request_state: String::new(),
                                        artifact_state: "semantic_acceptance_unverified".into(),
                                        terminal_action: String::new(), unmet_obligations: Vec::new(),
                                        evidence_refs: Vec::new(), authority: "live plan publication guard".into(),
                                    });
                                disposition.plan_revision = Some(plan.revision.clone());
                                disposition.request_state = "incomplete".into();
                                disposition.terminal_action = "stopped_with_unresolved_obligations".into();
                                disposition.unmet_obligations.clone_from(&plan.obligations.unresolved);
                                crate::session::turn::emit_status_affecting_turn_error(
                                    &sess, &ctx, "stopped_incomplete",
                                    "Work stopped incomplete: retained native validation no longer matches the current inputs at final publication.",
                                ).await;
                                return Ok(turn_result);
                            }
                            Some(publication)
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    let mut published = true;
                    if let Some(message) = turn_result.accepted_final_message.as_ref() {
                        // A withheld draft is already in canonical history;
                        // fence its first client publication instead.
                        let guard = if let Some(epoch) = reconciled_epoch {
                            let guard = sess.input_queue.lock_reconciled_final_publication(epoch).await;
                            published = guard.is_some();
                            guard
                        } else {
                            None
                        };
                        if published {
                            crate::stream_events_utils::publish_deferred_final_output(
                                &sess, &ctx, &message.item_id,
                            ).await;
                        }
                        drop(guard);
                    }
                    // Completion metadata is not a transcript item. Publish direct
                    // answers through the normal persisted message lifecycle so
                    // clients see them both live and when reopening the thread.
                    let direct_final_message = turn_result
                        .surfaced_result
                        .as_ref()
                        .and_then(|result| result.canonical_message.as_ref());
                    let has_canonical_final =
                        turn_result.accepted_final_message.is_some() || direct_final_message.is_some();
                    if let Some(message) = direct_final_message {
                        published = sess.record_response_item_and_emit_turn_item_if_current(
                            &ctx,
                            ResponseItem::Message {
                                id: Some(ResponseItemId::new("msg")),
                                role: "assistant".to_string(),
                                content: vec![ContentItem::OutputText {
                                    text: message.clone(),
                                }],
                                phase: Some(MessagePhase::FinalAnswer),
                                internal_chat_message_metadata_passthrough: None,
                            },
                            reconciled_epoch,
                        )
                        .await?;
                        if published {
                            ctx.turn_timing_state.record_direct_final_content();
                        }
                    }
                    drop(validation_publication);
                    if !published {
                        ctx.extension_data.remove::<crate::stream_events_utils::DeferredFinalOutput>();
                        if !turn_result.defer_pending_input {
                            // The steering fence never drains the accepted input.
                            continuing_client_session = final_response_client_session;
                            next_input = Vec::new();
                            continue;
                        }
                        turn_result.discard_unpublished_answer();
                    } else if turn_result.surfaced_result.is_some() {
                        ctx.turn_timing_state.record_surfaced_final_answer();
                    }
                    // No further generation is owed. Compact the published final
                    // in this same turn, without manufacturing a follow-up request.
                    let compact_final = compaction.close();
                    // A native final is a local suffix, not part of the provider's
                    // completed response. The next request must still prove the exact
                    // preceding provider prefix before sending that suffix as a delta.
                    if published
                        && has_canonical_final
                        && let Some(client_session) = final_response_client_session.as_mut()
                        && !cancellation_token.is_cancelled()
                        && ctx.terminal_error.lock().await.is_none()
                    {
                        if compact_final {
                            Box::pin(crate::compact::inline::compact_at_boundary(
                                &sess,
                                &ctx,
                                &[],
                                client_session,
                                &cancellation_token,
                            ))
                            .await?;
                        } else {
                            client_session.mark_accepted_websocket_ancestry();
                        }
                    }
                    return Ok(turn_result);
                }
                continuing_client_session = final_response_client_session;
                next_input = Vec::new();
            }
        })
    }
}

impl TurnTaskResult {
    // Publication lost either its validation proof or its input epoch. Keep
    // the assessment, stop cause and pending-input disposition for handoff.
    fn discard_unpublished_answer(&mut self) {
        self.accepted_final_message = None;
        self.surfaced_result = None;
        self.last_agent_message = None;
        self.reconciled_final_epoch = None;
    }
}

async fn validate_final_response(
    ctx: &TurnContext,
    result: &TurnTaskResult,
) -> codex_protocol::error::Result<()> {
    if result.required_tool_terminal.is_none()
        && ctx.post_tool_stop_reason.get().is_none()
        && let Some(schema) = ctx.final_output_json_schema.as_ref()
        && ctx.terminal_error.lock().await.is_none()
    {
        schema
            .validate_text(
                result
                    .surfaced_result
                    .as_ref()
                    .and_then(|result| result.canonical_message.as_deref())
                    .or_else(|| {
                        result
                            .accepted_final_message
                            .as_ref()
                            .map(|message| message.text.as_str())
                    })
                    .or(result.last_agent_message.as_deref()),
            )
            .map_err(|error| ctx.final_response_validation_error(error))?;
    }
    Ok(())
}

async fn should_reenter_regular_task<F>(turn_result: &TurnTaskResult, has_pending_input: F) -> bool
where
    F: Future<Output = bool>,
{
    if turn_result.required_tool_terminal.is_some() || turn_result.defer_pending_input {
        false
    } else {
        has_pending_input.await
    }
}

