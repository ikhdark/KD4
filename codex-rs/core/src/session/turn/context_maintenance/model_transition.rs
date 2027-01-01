//! Maintain compatibility and recheck the token budget across model transitions.

use std::sync::Arc;

use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ResponseItem;
use tokio_util::sync::CancellationToken;
use tracing::instrument;

use crate::client::ModelClientSession;
use crate::context_manager::ContextManager;
use crate::session::PreviousTurnSettings;
use crate::session::context_window;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

use super::ConsumedOutputRetirement;
use crate::session::turn::context_maintenance::cold_start_retirement::retire_consumed_tool_outputs_before_cold_start;
use super::run_auto_compact;
use crate::session::turn::pending_plan::MAINTENANCE_OBSERVATION;

#[instrument(target = "codex_core::session::turn", level = "trace", skip_all)]
/// Returns true when a model transition compacted the history.
pub(in crate::session::turn) async fn run_history_pre_sampling_compact(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    client_session: &mut ModelClientSession,
    check_previous_model: bool,
    completed_model_transition: &mut Option<(PreviousTurnSettings, PreviousTurnSettings)>,
    cancellation_token: &CancellationToken,
) -> CodexResult<bool> {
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
        return Ok(true);
    }
    if check_previous_model && turn_context.config.completed_tool_history_projection {
        retire_consumed_tool_outputs_before_cold_start(sess, turn_context, cancellation_token).await;
    }
    Ok(false)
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
            "{MAINTENANCE_OBSERVATION}"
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
            )
            .await?;
        turn_context.model_context_window().filter(|new_window| {
            previous.effective_context_window()
                .is_some_and(|old_window| old_window > *new_window)
        })
    } else {
        None
    };
    let (reason, reason_label) = if should_compact_for_comp_hash_change {
        (CompactionReason::CompHashChanged, "comp_hash_changed")
    } else {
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
                active_context_tokens >= new_auto_compact_limit
                    || active_context_tokens >= new_context_window
            }
            AutoCompactTokenLimitScope::BodyAfterPrefix => active_context_tokens >= new_context_window,
        };
        if !downshift_limit_reached {
            return Ok(false);
        }
        (CompactionReason::ModelDownshift, "model_downshift")
    };
    let step_context = sess
        .capture_step_context(Arc::clone(turn_context))
        .await?;
    let diagnostic_started = tracing::enabled!(target: "codex_core::session::turn::context_maintenance", tracing::Level::DEBUG)
        .then(std::time::Instant::now);
    tracing::debug!(target: "codex_core::session::turn",
        turn_id = %turn_context.sub_id,
        thread_id = %sess.thread_id,
        maintenance_event = "model_transition_started",
        reason = reason_label,
        "{MAINTENANCE_OBSERVATION}"
    );
    run_auto_compact(
        sess,
        step_context,
        client_session,
        /*prefetched_world_state*/ None,
        reason,
        CompactionPhase::PreTurn,
        /*allow_remote*/ true,
        // Exact retirement cannot restore compatibility or produce a
        // summary sized for a smaller model window.
        ConsumedOutputRetirement::Unavailable,
        super::EarlyCheckpoint::None,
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
        reason = reason_label,
        elapsed_us = diagnostic_started.map(|started| started.elapsed().as_micros() as u64),
        "{MAINTENANCE_OBSERVATION}"
    );
    Ok(true)
}

impl Session {
    /// Check the actual replacement, including any newly retained context,
    /// before writing the durable checkpoint. An impossible transition must
    /// leave the source history available for the next turn.
    pub(crate) fn validate_transition_checkpoint(
        turn: &TurnContext,
        reason: CompactionReason,
        source: &ContextManager,
        items: &[ResponseItem],
    ) -> CodexResult<()> {
        match reason {
            CompactionReason::ContextLimit | CompactionReason::UserRequested => return Ok(()),
            CompactionReason::ModelDownshift | CompactionReason::CompHashChanged => {}
        }
        let mut replacement = source.clone();
        replacement.replace(items.to_vec());
        let tokens = replacement
            .estimate_prepared_token_count_with_base_instructions(
                &turn.model_info.input_modalities,
                &turn.base_instructions,
            )
            .ok_or(CodexErr::ContextWindowExceeded)?;
        // Recomputing usage after installation establishes a new prefill
        // only for BodyAfterPrefix. The physical window always counts it.
        let (growth, prefill) = match turn.config.model_auto_compact_token_limit_scope {
            AutoCompactTokenLimitScope::Total => (tokens, None),
            AutoCompactTokenLimitScope::BodyAfterPrefix => (0, Some(tokens)),
        };
        let (_, exceeded) =
            context_window::prepared_context_window_limits_reached(turn, tokens, growth, prefill);
        if exceeded {
            return Err(CodexErr::ContextWindowExceeded);
        }
        Ok(())
    }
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
