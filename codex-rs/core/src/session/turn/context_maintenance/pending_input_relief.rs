//! Owns making room for input that has not entered history yet.

use std::sync::Arc;

use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ResponseItem;
use tokio_util::sync::CancellationToken;
use tracing::instrument;

use crate::client::ModelClientSession;
use crate::session::context_window;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use super::ConsumedOutputRetirement;
use super::EarlyCheckpoint;
use super::ProjectedPromptPressure;
use super::run_auto_compact;
use super::soft_limit_deferral::FINAL_ANSWER_TOKEN_RESERVE;
use super::soft_limit_deferral::can_defer_compaction_once;
use super::super::planning_failure_with_timing;
use crate::session::turn::pending_plan::MAINTENANCE_OBSERVATION;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::session::turn) enum PendingInputMaintenance {
    None,
    Replan,
    DeferSoftLimit,
}

#[instrument(target = "codex_core::session::turn", level = "trace", skip_all)]
#[allow(clippy::too_many_arguments)]
pub(in crate::session::turn) async fn run_pending_input_pre_sampling_compact(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    client_session: &mut ModelClientSession,
    step_context: Arc<StepContext>,
    projected_prompt_pressure: ProjectedPromptPressure,
    pending_body_floor_tokens: i64,
    pending_body_growth_tokens: i64,
    allow_pending_input_compaction: bool,
    cancellation_token: &CancellationToken,
) -> CodexResult<PendingInputMaintenance> {
    // Compare one absolute projection of the next prompt against the limits. Adding the pure
    // plan's full tool schema estimate to the previous server usage double-counts the stable tool
    // prefix and causes premature compaction churn.
    let token_status = context_window::projected_context_window_token_status(
        sess.as_ref(),
        turn_context.as_ref(),
        projected_prompt_pressure.total_tokens,
        projected_prompt_pressure.auto_compact_scope_tokens,
    )
    .await;
    if !token_status.token_limit_reached {
        return Ok(PendingInputMaintenance::None);
    }
    // Previous-model maintenance already ran. A restored remote checkpoint with
    // little new history is a poor candidate for another summary. Count the entire
    // new tail (even retained items); do not assume tool results are disposable.
    // Changes in current instructions, tools and limits still contribute to the
    // projected and immutable prepared-request checks, not the old checkpoint.
    if !token_status.full_context_window_limit_reached
        && can_defer_compaction_once(
            true,
            projected_prompt_pressure.total_tokens,
            token_status.full_context_window_limit,
        )
        && let Some(tail_tokens) = remote_checkpoint_tail_below_reserve(sess, pending_body_growth_tokens).await
    {
        tracing::debug!(target: "codex_core::session::turn",
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "pending_low_yield_compaction_deferred",
            branch = "deferred",
            soft_basis = ?turn_context.config.model_auto_compact_token_limit_scope,
            completed_tool_history_projection = turn_context.config.completed_tool_history_projection,
            projected_tokens = projected_prompt_pressure.total_tokens,
            tail_tokens,
            "{MAINTENANCE_OBSERVATION}"
        );
        return Ok(PendingInputMaintenance::DeferSoftLimit);
    }
    // This total floor contains only incoming items. For BodyAfterPrefix,
    // retirement may reduce active history below the existing prefill baseline
    // without resetting that baseline. Preserve that possible credit rather
    // than claiming the raw input is an unconditional scoped floor.
    let pending_scope_floor_tokens = match turn_context.config.model_auto_compact_token_limit_scope {
        AutoCompactTokenLimitScope::Total => pending_body_floor_tokens,
        AutoCompactTokenLimitScope::BodyAfterPrefix => pending_body_floor_tokens
            .saturating_sub(
                token_status
                    .auto_compact_window_prefill_tokens
                    .unwrap_or(token_status.active_context_tokens)
                    .max(0),
            )
            .max(0),
    };
    // The reduced budget belongs to the old prefix. A fresh checkpoint
    // may free that space; only the unadjusted limit proves input alone fails.
    let input_limit = turn_context.model_info.auto_compact_token_limit();
    if input_limit
        .is_some_and(|limit| pending_scope_floor_tokens >= limit)
        || token_status
            .full_context_window_limit
            .is_some_and(|limit| pending_body_floor_tokens >= limit)
    {
        tracing::debug!(target: "codex_core::session::turn",
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "incoming_floor_refused",
            incoming_tokens = pending_body_floor_tokens,
            scoped_floor_tokens = pending_scope_floor_tokens,
            scope = ?turn_context.config.model_auto_compact_token_limit_scope,
            soft_limit = ?input_limit,
            full_limit = ?token_status.full_context_window_limit,
            "{MAINTENANCE_OBSERVATION}"
        );
        return Err(planning_failure_with_timing(
            turn_context,
            "the incoming input alone exceeds its configured token limit; compacting prior history cannot make it fit. Reduce the input or start a new task",
        ));
    }
    if !allow_pending_input_compaction {
        return Err(planning_failure_with_timing(
            turn_context,
            "the prompt still exceeds its configured token limit after compaction; stopping before another model request. Reduce attached context or start a new task",
        ));
    }

    // Pending input and the planned prefix are not in history yet. With no prior
    // items, neither compactor can free space for this projected request.
    if token_status.full_context_window_limit_reached
        && sess.state.lock().await.history.raw_items().is_empty()
    {
        return Err(planning_failure_with_timing(
            turn_context,
            "the projected prompt exceeds the model context window and there is no prior history to compact. Reduce the input or attached context",
        ));
    }

    // Reuse the step context the pending-turn plan was built from. Capturing another one
    // would re-run AGENTS.md discovery and MCP runtime resolution for the same step, and any
    // compaction invalidates this plan and restarts the loop with a fresh capture anyway.
    tracing::debug!(target: "codex_core::session::turn",
        turn_id = %turn_context.sub_id,
        thread_id = %sess.thread_id,
        maintenance_event = "pending_pressure_relief_started",
        incoming_tokens = pending_body_floor_tokens,
        scoped_floor_tokens = pending_scope_floor_tokens,
        projected_tokens = projected_prompt_pressure.total_tokens,
        projected_scoped_tokens = projected_prompt_pressure.auto_compact_scope_tokens,
        "{MAINTENANCE_OBSERVATION}"
    );
    run_auto_compact(
        sess,
        step_context,
        client_session,
        /*prefetched_world_state*/ None,
        CompactionReason::ContextLimit,
        CompactionPhase::PreTurn,
        /*allow_remote*/ true,
        // This trigger is the local projection of the next prompt, not a
        // provider rejection, so free retirement of consumed results is tried
        // first against that same projection.
        ConsumedOutputRetirement::Eligible {
            projected_pressure: Some(projected_prompt_pressure),
        },
        // An early checkpoint only runs inside a turn.
        EarlyCheckpoint::None,
        cancellation_token,
    )
    .await?;
    Ok(PendingInputMaintenance::Replan)
}

async fn remote_checkpoint_tail_below_reserve(sess: &Session, pending_tokens: i64) -> Option<i64> {
    if pending_tokens >= FINAL_ANSWER_TOKEN_RESERVE {
        return None;
    }
    let history = sess.state.lock().await.history.clone();
    let mut tokens = pending_tokens;
    for item in history.raw_items().iter().rev() {
        if matches!(item, ResponseItem::Compaction { .. }) {
            return Some(tokens);
        }
        tokens = tokens.saturating_add(history.estimate_history_item_tokens(item));
        if tokens >= FINAL_ANSWER_TOKEN_RESERVE {
            return None;
        }
    }
    None
}
