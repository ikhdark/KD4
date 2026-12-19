//! Maintain compatibility and recheck the token budget across model transitions.

use std::sync::Arc;

use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use tokio_util::sync::CancellationToken;
use tracing::instrument;

use crate::client::ModelClientSession;
use crate::session::PreviousTurnSettings;
use crate::session::context_window;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

use super::ConsumedOutputRetirement;
use super::PreSamplingCompactionReason;
use super::proactive_retirement::retire_consumed_tool_outputs_for_model_switch;
use super::run_auto_compact;

#[instrument(target = "codex_core::session::turn", level = "trace", skip_all)]
pub(in crate::session::turn) async fn run_history_pre_sampling_compact(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    client_session: &mut ModelClientSession,
    check_previous_model: bool,
    completed_model_transition: &mut Option<(PreviousTurnSettings, PreviousTurnSettings)>,
    cancellation_token: &CancellationToken,
) -> CodexResult<Option<PreSamplingCompactionReason>> {
    if check_previous_model
        && maybe_run_model_transition_compact(
            sess,
            turn_context,
            client_session,
            completed_model_transition,
            cancellation_token,
        )
        .await?
    {
        return Ok(Some(PreSamplingCompactionReason::ModelTransition));
    }
    if check_previous_model && turn_context.config.completed_tool_history_projection {
        retire_consumed_tool_outputs_for_model_switch(sess, turn_context, cancellation_token).await;
    }
    Ok(None)
}

/// Returns true only when both turns declare compaction compatibility hashes and they differ.
/// A missing hash does not provide enough information to trigger compaction.
fn comp_hash_changed(previous: Option<&str>, current: Option<&str>) -> bool {
    previous
        .zip(current)
        .is_some_and(|(previous, current)| previous != current)
}

/// Compacts on the current model when changing compaction compatibility or switching
/// to a smaller context window under pressure.
///
/// Returns an error if required model metadata or compaction is unavailable.
async fn maybe_run_model_transition_compact(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    client_session: &mut ModelClientSession,
    completed_model_transition: &mut Option<(PreviousTurnSettings, PreviousTurnSettings)>,
    cancellation_token: &CancellationToken,
) -> CodexResult<bool> {
    let Some(previous_turn_settings) = sess.previous_turn_settings().await else {
        return Ok(false);
    };
    let transition = (
        previous_turn_settings.clone(),
        PreviousTurnSettings {
            model: turn_context.model_info.slug.clone(),
            comp_hash: turn_context.model_info.comp_hash.clone(),
        },
    );
    // The publication owner retries stale plans without publishing new previous
    // turn settings. Remember only successful maintenance for this exact model /
    // hash transition across both inner and outer planning retries.
    if completed_model_transition.as_ref() == Some(&transition) {
        tracing::debug!(target: "codex_core::session::turn",
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "model_transition_reused",
            planning_generation = sess.services.planning_generation(),
            "pending-turn maintenance observation"
        );
        return Ok(false);
    }
    let should_compact_for_comp_hash_change = comp_hash_changed(
        previous_turn_settings.comp_hash.as_deref(),
        turn_context.model_info.comp_hash.as_deref(),
    );
    let previous_model = previous_turn_settings.model;
    if !should_compact_for_comp_hash_change && previous_model == turn_context.model_info.slug {
        return Ok(false);
    }
    let downshift_window = if previous_model != turn_context.model_info.slug {
        let config = &turn_context.config;
        let previous = sess.services.models_manager
            .get_model_info(
                &previous_model,
                &config.to_models_manager_config(),
                config.http_client_factory(),
            )
            .await?;
        turn_context.model_context_window().filter(|new_window| {
            previous.effective_context_window()
                .is_some_and(|old_window| old_window > *new_window)
        })
    } else {
        None
    };
    if should_compact_for_comp_hash_change {
        let step_context = sess
            .capture_step_context(Arc::clone(turn_context))
            .await?;
        let diagnostic_started = tracing::enabled!(target: "codex_core::session::turn::context_maintenance", tracing::Level::DEBUG)
            .then(std::time::Instant::now);
        tracing::debug!(target: "codex_core::session::turn",
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "model_transition_started",
            reason = "comp_hash_changed",
            "pending-turn maintenance observation"
        );
        run_auto_compact(
            sess,
            step_context,
            /*selected_skill_invocations*/ &[],
            client_session,
            /*prefetched_world_state*/ None,
            CompactionReason::CompHashChanged,
            CompactionPhase::PreTurn,
            /*allow_remote*/ true,
            // Compaction here re-establishes compatibility with a changed
            // prompt, not window headroom; retiring outputs cannot do that.
            ConsumedOutputRetirement::Unavailable,
            cancellation_token,
        )
        .await?;
        // Compatibility and a smaller window can require maintenance together.
        // The compatibility reason takes precedence, not its fit contract.
        if downshift_window.is_some() {
            validate_downshift_compaction_budget(sess, turn_context, cancellation_token).await?;
        }
        *completed_model_transition = Some(transition);
        tracing::debug!(target: "codex_core::session::turn",
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "model_transition_completed",
            reason = "comp_hash_changed",
            elapsed_us = diagnostic_started.map(|started| started.elapsed().as_micros() as u64),
            "pending-turn maintenance observation"
        );
        return Ok(true);
    }

    let Some(new_context_window) = downshift_window else {
        return Ok(false);
    };
    let active_context_tokens = sess.get_context_tokens_for_turn(turn_context).await;
    let downshift_limit_reached = match turn_context
        .config
        .model_auto_compact_token_limit_scope
    {
        AutoCompactTokenLimitScope::Total => {
            let new_auto_compact_limit = turn_context
                .model_info
                .auto_compact_token_limit()
                .unwrap_or(i64::MAX);
            active_context_tokens > new_auto_compact_limit
                || active_context_tokens >= new_context_window
        }
        AutoCompactTokenLimitScope::BodyAfterPrefix => active_context_tokens >= new_context_window,
    };
    if downshift_limit_reached {
        let step_context = sess
            .capture_step_context(Arc::clone(turn_context))
            .await?;
        let diagnostic_started = tracing::enabled!(target: "codex_core::session::turn::context_maintenance", tracing::Level::DEBUG)
            .then(std::time::Instant::now);
        tracing::debug!(target: "codex_core::session::turn",
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "model_transition_started",
            reason = "model_downshift",
            "pending-turn maintenance observation"
        );
        run_auto_compact(
            sess,
            step_context,
            /*selected_skill_invocations*/ &[],
            client_session,
            /*prefetched_world_state*/ None,
            CompactionReason::ModelDownshift,
            CompactionPhase::PreTurn,
            /*allow_remote*/ true,
            // The smaller model needs a summary sized for its own window, which
            // retiring consumed results to pins does not establish.
            ConsumedOutputRetirement::Unavailable,
            cancellation_token,
        )
        .await?;
        validate_downshift_compaction_budget(sess, turn_context, cancellation_token).await?;
        *completed_model_transition = Some(transition);
        tracing::debug!(target: "codex_core::session::turn",
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "model_transition_completed",
            reason = "model_downshift",
            elapsed_us = diagnostic_started.map(|started| started.elapsed().as_micros() as u64),
            "pending-turn maintenance observation"
        );
        return Ok(true);
    }
    Ok(false)
}

/// Check the next request after the checkpoint commits. Pending planning and
/// prepared admission still own the limits of the complete next request.
async fn validate_downshift_compaction_budget(
    sess: &Session,
    turn_context: &TurnContext,
    cancellation_token: &CancellationToken,
) -> CodexResult<()> {
    if cancellation_token.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    let status = context_window::context_window_token_status(sess, turn_context).await;
    if cancellation_token.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    if status.token_limit_reached {
        return Err(CodexErr::Fatal(format!(
            "The remote checkpoint was saved, but continuation would exceed the token limit for {}. Reduce context or start a new task.",
            turn_context.model_info.slug,
        )));
    }
    Ok(())
}
