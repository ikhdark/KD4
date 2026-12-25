//! Owns running the Stop hook against a finished answer.

use std::sync::Arc;

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::build_hook_prompt_message;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::WarningEvent;
use tokio_util::sync::CancellationToken;

use crate::hook_runtime::run_turn_stop_hooks;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::SharedTurnDiffTracker;

#[derive(Default)]
pub(in crate::session::turn) struct CompletionStopHookReport {
    /// A label for the answer. Only `should_block` and `should_stop` hold it back.
    pub(super) failure: Option<String>,
    pub(in crate::session::turn) mutation_receipt: Option<crate::tools::parallel::WorkspaceHookMutationReceipt>,
    pub(in crate::session::turn) should_block: bool,
    pub(in crate::session::turn) continuation_prompt: Option<ResponseItem>,
    pub(in crate::session::turn) continuation_feedback: Vec<String>,
    pub(in crate::session::turn) should_stop: bool,
    pub(in crate::session::turn) stop_reason: Option<String>,
}

pub(in crate::session::turn) fn completion_stop_hook_event(source: &SessionSource) -> Option<codex_hooks::HookEventName> {
    match source {
        SessionSource::SubAgent(codex_protocol::protocol::SubAgentSource::ThreadSpawn {
            ..
        }) => Some(codex_hooks::HookEventName::SubagentStop),
        SessionSource::SubAgent(_) => None,
        _ => Some(codex_hooks::HookEventName::Stop),
    }
}

pub(in crate::session::turn) async fn run_completion_stop_hook(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    stop_hook_active: bool,
    last_agent_message: Option<String>,
    candidate_withheld: bool,
    tracker: &SharedTurnDiffTracker,
    cancellation: &CancellationToken,
) -> CodexResult<CompletionStopHookReport> {
    if cancellation.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    // Use the same hook registry and dispatch evidence for the workspace lease
    // decision, the preview and execution.
    let parent = crate::hook_runtime::lifecycle_owner(turn_context);
    let (owner, owner_turn, owner_tracker, owner_cancel) = match &parent {
        Some(p) => (&p.session, &p.turn, &p.tracker, &p.cancel),
        None => (sess, turn_context, tracker, cancellation),
    };
    let hooks = owner.hooks();
    let dispatched_mcp_servers = owner_turn.dispatched_mcp_servers();
    let event = completion_stop_hook_event(&turn_context.session_source);
    let (stop, mutation_receipt, failure) = if event.is_some_and(|event| {
        hooks.has_terminal_handler_for(event, &dispatched_mcp_servers)
    }) {
        // Configuration can refresh while an answer is streaming. Do not run
        // newly admitted effects against a candidate that already escaped the
        // publication fence. A fresh completion attempt can hold it normally.
        if last_agent_message.is_some() && !candidate_withheld {
            return Ok(CompletionStopHookReport {
                failure: Some("Completion hooks changed while this answer was being written, so none ran for it.".into()),
                ..Default::default()
            });
        }
        let hook_session = Arc::clone(sess);
        let hook_turn = Arc::clone(turn_context);
        let hook_owner = Arc::clone(owner_turn);
        let result = crate::tools::parallel::run_workspace_hook_with_receipt(
            Arc::clone(owner),
            Arc::clone(owner_turn),
            Arc::clone(owner_tracker),
            owner_cancel.clone(),
            async move {
                run_turn_stop_hooks(
                    &hook_session,
                    &hook_turn,
                    &hook_owner,
                    &hooks,
                    &dispatched_mcp_servers,
                    stop_hook_active,
                    last_agent_message,
                )
                .await
            },
        )
        .await;
        match result {
            Ok((observed, receipt)) => {
                let receipt = if parent.is_some() && receipt.is_some() {
                    // Parent and worker trackers have independent revision spaces.
                    Some(crate::tools::parallel::WorkspaceHookMutationReceipt::record(sess, tracker).await)
                } else { receipt };
                (observed.stop, receipt, observed.failure)
            }
            Err(error) => (
                codex_hooks::StopOutcome::default(),
                None,
                Some(format!("Completion hooks failed and were ignored: {error}. Their effects are not assumed absent.")),
            ),
        }
    } else {
        (codex_hooks::StopOutcome::default(), None, None)
    };
    if cancellation.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    let continuation_prompt = stop
        .should_block
        .then(|| build_hook_prompt_message(&stop.continuation_fragments))
        .flatten();
    if stop.should_block && continuation_prompt.is_none() {
        let reason = stop
            .block_reason
            .as_deref()
            .filter(|reason| !reason.trim().is_empty())
            .map(|reason| format!(": {reason}"))
            .unwrap_or_default();
        sess.send_event(
            turn_context,
            EventMsg::Warning(WarningEvent {
                message: format!(
                    "Stop hook blocked completion without actionable feedback{reason}."
                ),
            }),
        )
        .await;
    }
    Ok(CompletionStopHookReport {
        failure,
        mutation_receipt,
        should_block: stop.should_block,
        continuation_prompt,
        continuation_feedback: stop
            .continuation_fragments
            .iter()
            .map(|fragment| fragment.text.clone())
            .collect(),
        should_stop: stop.should_stop,
        stop_reason: stop.stop_reason,
    })
}
