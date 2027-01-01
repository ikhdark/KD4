//! Owns delivering results of background commands that finished on their own.

use std::sync::Arc;

use codex_protocol::models::ResponseItem;
use tokio_util::sync::CancellationToken;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::code_mode::PendingContinuationAcknowledgment;

/// Shared preview token budget for one background completion batch: what one
/// contextual envelope holds, which limits bytes after escaping separately. Of
/// 126 recorded results 33 were clipped at 2,000 tokens, and a later call
/// fetched the rest of 17.
const BACKGROUND_COMPLETION_OUTPUT_TOKENS: usize = 3_000;
/// The smallest preview before details beside the output are left out.
const MIN_PREVIEW_TOKENS: usize = 64;

const BACKGROUND_COMPLETION_LIMIT: usize = 4;

pub(in crate::session::turn) type BackgroundCommandCompletion = (u32, crate::tools::context::ExecCommandToolOutput);

/// Gives every result what it needs; results that need more share what the short ones leave.
fn preview_shares(needs: &[usize]) -> Vec<usize> {
    let mut order = (0..needs.len()).collect::<Vec<_>>();
    order.sort_by_key(|index| needs[*index]);
    let mut shares = vec![0; needs.len()];
    let mut left = BACKGROUND_COMPLETION_OUTPUT_TOKENS;
    for (taken, index) in order.into_iter().enumerate() {
        shares[index] = needs[index].min(left / (needs.len() - taken)).max(MIN_PREVIEW_TOKENS);
        left = left.saturating_sub(shares[index]);
    }
    shares
}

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

    /// With the whole output on display nothing is left to recover, and an
    /// empty field says nothing. An unknown success is a fact of its own.
    fn encode(entries: &[serde_json::Value]) -> String {
        let shown = entries.iter().cloned().map(|mut entry| {
            if entry["current_chunk_display_complete"] == true
                && let Some(fields) = entry.as_object_mut()
            {
                fields.retain(|key, value| key != "recovery" && (key == "success" || !value.is_null()));
            }
            entry
        }).collect::<Vec<_>>();
        serde_json::json!({"background_completion": shown}).to_string()
    }

    fn fragment(value: String) -> ResponseItem {
        AdditionalContextUserFragment::runtime_notice("background_completion", &value)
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

    // An end that a cell's result carried still settles the turn, without a second notice.
    let manager = &sess.services.unified_exec_manager;
    let mut news = Vec::with_capacity(receipts.len());
    for receipt in receipts {
        if !manager.end_announced(receipt.0).await {
            news.push(receipt);
        }
    }
    if news.is_empty() {
        return Vec::new();
    }
    let shares = preview_shares(
        &news.iter().map(|(_, output)| output.raw_output.len().div_ceil(4)).collect::<Vec<_>>(),
    );
    let mut entries = Vec::with_capacity(news.len());
    for ((session_id, output), share) in news.iter().zip(&shares) {
        let reference = crate::tools::command_output_artifact::RawOutputArtifact::output_reference(
            output.raw_output_artifact.as_ref(),
        );
        let incarnation = manager.receipt_incarnation(*session_id).await;
        let artifact_id = output
            .raw_output_artifact
            .as_ref()
            .and_then(|artifact| artifact.model_projection().0.map(|id| id.to_string()));
        let collected = output.process_exited && output.process_id.is_none()
            && output.output_drained() == Some(true);
        let mut entry = serde_json::json!({
            "call_id": output.event_call_id,
            "session_id": session_id,
            "command": output.hook_command.as_deref().map(crate::unified_exec::process_inventory::command_preview),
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
        set_preview(&mut entry, output, *share);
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
        .zip(news)
        .zip(shares)
        .map(|((mut entry, (_, output)), mut tokens)| {
            let mut value = encode(std::slice::from_ref(&entry));
            while tokens > MIN_PREVIEW_TOKENS && AdditionalContextUserFragment::value_requires_recovery(&value) {
                tokens = (tokens * 7 / 8).max(MIN_PREVIEW_TOKENS);
                set_preview(&mut entry, output, tokens);
                value = encode(std::slice::from_ref(&entry));
            }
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
                value = encode(std::slice::from_ref(&entry));
                if AdditionalContextUserFragment::value_requires_recovery(&value) {
                    entry["current_chunk_display_complete"] = false.into();
                    entry["output"] = "Output preview omitted.".into();
                    entry["command"] = serde_json::Value::Null;
                    entry["error"] = entry["error"].as_str().map(|_| "Error detail omitted.").into();
                    value = encode(std::slice::from_ref(&entry));
                    if AdditionalContextUserFragment::value_requires_recovery(&value) {
                        // Never clip an unusually large call ID. Session,
                        // incarnation and recovery stay exact.
                        entry["call_id"] = serde_json::Value::Null;
                        value = encode(std::slice::from_ref(&entry));
                    }
                }
            }
            fragment(value)
        })
        .collect()
}

pub(super) enum BackgroundCompletionDestination {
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
pub(in crate::session::turn) async fn collect_ready_commands_before_history(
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
pub(super) async fn collect_and_commit_background(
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
            let announced = !items.is_empty();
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
            if announced {
                turn_context.interventions.background_delivered();
            }
            Ok(receipts)
        })
        .await
        .map_err(std::io::Error::other)?
}
