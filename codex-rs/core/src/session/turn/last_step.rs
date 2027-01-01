//! Completes the last step of a plan when the answer that finishes it is there.

use std::sync::Arc;

use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;

use crate::plan_store::PlanToolArgs;
use crate::session::candidate;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::TurnExecutionControl;
use crate::tools::context::SharedTurnDiffTracker;

/// Call it with a finished answer in hand. The step stays open when anything else does, when a
/// check still runs or when changed code has not run: then the answer is held and says why.
pub(super) async fn complete_with_answer(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    turn_execution: &mut TurnExecutionControl,
    turn_diff_tracker: &SharedTurnDiffTracker,
) {
    let Some(step) = turn_execution.actionable_plan().and_then(|plan| plan.last_open_step()).map(str::to_owned) else {
        return;
    };
    if turn_execution.has_running_checks()
        || sess.input_queue.has_pending_input(&sess.active_turn).await
        || candidate::is_beside(sess, turn_context).await
        || candidate::current(sess, turn_context, turn_diff_tracker).await.gap
            .is_some_and(|gap| gap.holds_answer(turn_context))
    {
        return;
    }
    let store = &sess.services.plan_store;
    let _publication = store.publication_guard().await;
    let published = async {
        let staged = store.stage_tool(PlanToolArgs::completing(&step)).await.map_err(std::io::Error::other)?;
        sess.persist_rollout_items_then_sync(&[RolloutItem::ResponseItem(staged.snapshot_item())]).await?;
        Ok::<_, std::io::Error>(candidate::commit_published(staged, turn_context, &[]))
    }.await;
    match published {
        Ok(update) => sess.send_event(turn_context, EventMsg::PlanUpdate(update.current)).await,
        Err(error) => {
            tracing::warn!(target: super::LOG_TARGET, %error, "the last plan step could not be completed with its answer");
            return;
        }
    }
    turn_execution.refresh_plan(store.execution_snapshot().await);
}