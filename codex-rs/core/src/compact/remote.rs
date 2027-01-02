//! Remote Responses compaction and installation of the provider's opaque checkpoint.

use std::sync::Arc;

use crate::Prompt;
use crate::client::ModelClientSession;
use super::ahead::AheadCompaction;
use super::ahead::ReadyCheckpoint;
use super::ahead::Unused;
use super::analytics::CompactionAnalyticsAttempt;
use super::analytics::CompactionAnalyticsDetails;
use super::analytics::compaction_status_from_result;
use self::history::process_compacted_history_with_retained_input;
use crate::context::world_state::WorldState;
use crate::hook_runtime::run_post_compact_hook_gate;
use crate::hook_runtime::run_pre_compact_hook_gate;
use crate::responses_metadata::CodexResponsesMetadata;
use crate::responses_metadata::CompactionTurnMetadata;
use crate::responses_retry::ResponsesRecoveryWait;
use crate::session::history_replacement::ReplacementBasis;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn::ReliefLedger;
use crate::session::turn_context::TurnContext;
use crate::turn_timing::TurnTimingState;
use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_analytics::CompactionTrigger;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::ContextCompactionItem;
use codex_protocol::items::ContextCompactionStatus;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use codex_protocol::protocol::CompactionOperation;
use tokio_util::sync::CancellationToken;

mod attempt;
mod fit;
mod history;
mod request;
pub(super) use attempt::RemoteCompactV2Attempt;
pub(super) use attempt::RequestLane;
pub(super) use attempt::run_remote_compact_v2_attempt;
use request::RemoteCompactionV2Output;
use request::collect_compaction_output;
use request::remote_compaction_progress_timeout;
use request::run_remote_compaction_request_v2;

/// Where a compaction takes its checkpoint from.
pub(crate) enum CheckpointSource<'a> {
    /// Ask the provider now. The turn waits for the whole generation.
    Provider,
    /// The attempt beside the turn. Wait for what is left of it, and ask the
    /// provider when it yields nothing usable.
    Ahead(&'a mut AheadCompaction),
    /// A checkpoint that is already there. Install it, or change nothing.
    Ready(ReadyCheckpoint),
}

/// Which checkpoint went in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InstalledCheckpoint {
    Provider,
    Ahead,
}

impl InstalledCheckpoint {
    /// The `branch` of a relief row in the session's diagnostics.
    pub(crate) fn branch(self) -> &'static str {
        match self {
            Self::Provider => "inline_remote",
            Self::Ahead => "prepared_ahead",
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_inline_remote_compact_task(
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    client_session: &mut ModelClientSession,
    world_state: &WorldState,
    reason: CompactionReason,
    phase: CompactionPhase,
    source: CheckpointSource<'_>,
    cancellation_token: &CancellationToken,
) -> CodexResult<Option<InstalledCheckpoint>> {
    // A finished checkpoint may still not go in, so it leaves a waiting manual
    // request to the boundary that owns it.
    let already_there = matches!(source, CheckpointSource::Ready(_));
    let queue = (!already_there)
        .then(|| step_context.turn.extension_data.get::<super::inline::InlineCompaction>())
        .flatten();
    let requested = queue.as_ref().is_some_and(|queue| queue.begin());
    let manual = requested || matches!(reason, CompactionReason::UserRequested);
    let compaction_metadata = if manual {
        CompactionTurnMetadata::new(
            CompactionTrigger::Manual,
            match reason {
                CompactionReason::ModelDownshift | CompactionReason::CompHashChanged => reason,
                CompactionReason::ContextLimit | CompactionReason::UserRequested => CompactionReason::UserRequested,
            },
            phase,
        )
    } else {
        CompactionTurnMetadata::new(CompactionTrigger::Auto, reason, phase)
    };
    if !already_there {
        crate::tasks::emit_compact_metric(&sess.services.session_telemetry, manual);
    }
    let result = run_remote_compact_task_inner(
        sess,
        step_context,
        Some(client_session),
        world_state,
        compaction_metadata,
        source,
        cancellation_token,
    )
    .await;
    if let Some(queue) = queue {
        queue.finish();
    }
    if already_there && matches!(result, Ok(Some(_))) {
        crate::tasks::emit_compact_metric(&sess.services.session_telemetry, manual);
    }
    result
}

pub(crate) async fn run_remote_compact_task(
    sess: Arc<Session>,
    turn_context: Arc<TurnContext>,
    cancellation_token: &CancellationToken,
) -> CodexResult<()> {
    // Standalone compaction is its own request boundary, so it captures a fresh step.
    let step_context = sess.capture_step_context(Arc::clone(&turn_context)).await?;
    sess.emit_turn_started(&turn_context).await;

    let compaction_metadata = CompactionTurnMetadata::new(
        CompactionTrigger::Manual,
        CompactionReason::UserRequested,
        CompactionPhase::StandaloneTurn,
    );
    let world_state = sess.build_world_state_for_step(step_context.as_ref()).await;
    run_remote_compact_task_inner(
        &sess,
        &step_context,
        /*client_session*/ None,
        &world_state,
        compaction_metadata,
        CheckpointSource::Provider,
        cancellation_token,
    )
    .await
    .map(|_| ())
}

#[allow(clippy::too_many_arguments)]
async fn run_remote_compact_task_inner(
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    client_session: Option<&mut ModelClientSession>,
    world_state: &WorldState,
    compaction_metadata: CompactionTurnMetadata,
    source: CheckpointSource<'_>,
    cancellation_token: &CancellationToken,
) -> CodexResult<Option<InstalledCheckpoint>> {
    let turn_context = &step_context.turn;
    // A finished checkpoint goes in within one step. Nothing is shown for it
    // unless it did.
    let already_there = matches!(source, CheckpointSource::Ready(_));
    let trigger = compaction_metadata.trigger();
    let reason = compaction_metadata.reason();
    let phase = compaction_metadata.phase();
    tracing::info!(target: "codex_core::compact",
        turn_id = %turn_context.sub_id,
        branch = if client_session.is_some() { "inline_remote" } else { "manual_remote" },
        ?trigger, ?reason, ?phase, "selected remote compaction"
    );
    let mut analytics_details = CompactionAnalyticsDetails {
        active_context_tokens_before: Some(sess.get_total_token_usage().await),
        ..Default::default()
    };
    let attempt = CompactionAnalyticsAttempt::begin(
        sess.as_ref(),
        turn_context.as_ref(),
        trigger,
        reason,
        phase,
    )
    .await;
    if cancellation_token.is_cancelled()
        || run_pre_compact_hook_gate(sess, turn_context, trigger).await
    {
        let error = CodexErr::TurnAborted;
        attempt
            .track(
                sess.as_ref(),
                codex_analytics::CompactionStatus::Interrupted,
                Some(&error),
                analytics_details,
            )
            .await;
        return Err(error);
    }
    let mut context_compaction_item = ContextCompactionItem::new();
    context_compaction_item.source = Some(match trigger {
        CompactionTrigger::Manual => codex_protocol::items::ContextCompactionSource::Manual,
        CompactionTrigger::Auto => codex_protocol::items::ContextCompactionSource::Automatic,
    });
    if !already_there {
        sess.emit_compaction_started(turn_context, &context_compaction_item)
            .await;
    }
    let fixed_prefix = sess.auto_compact_window_snapshot().await.fixed_prefix_tokens;
    let result = run_remote_compact_task_inner_impl(
        sess,
        step_context,
        client_session,
        world_state,
        compaction_metadata,
        source,
        &mut analytics_details,
        &mut context_compaction_item,
        cancellation_token,
    )
    .await;
    if let Ok(Some(installed)) = &result {
        ReliefLedger::expect_after_summary(sess, installed.branch(), fixed_prefix.unwrap_or(0));
    }
    if already_there {
        if matches!(result, Ok(None)) {
            return Ok(None);
        }
        sess.emit_compaction_started(turn_context, &context_compaction_item)
            .await;
    }
    sess.emit_compaction_completed(
        turn_context,
        context_compaction_item,
        match &result {
            Ok(_) => ContextCompactionStatus::Completed,
            Err(CodexErr::Interrupted | CodexErr::TurnAborted) => ContextCompactionStatus::Cancelled,
            Err(_) => ContextCompactionStatus::Failed,
        },
    )
    .await;
    let status = compaction_status_from_result(&result);
    let codex_error = result.as_ref().err();
    if result.is_ok() && run_post_compact_hook_gate(sess, turn_context, trigger).await {
        // The hook stops continuation, not the already durable installation.
        tracing::info!(
            target: "codex_core::compact",
            {
                event.name = "codex.compaction.post_hook_stopped",
                thread_id = %sess.thread_id,
                turn_id = %turn_context.sub_id,
                ?trigger,
                ?phase,
            },
            "post-compact hook stopped continuation after installation"
        );
        attempt
            .track(sess.as_ref(), status, codex_error, analytics_details)
            .await;
        return Err(CodexErr::TurnAborted);
    }
    attempt
        .track(sess.as_ref(), status, codex_error, analytics_details)
        .await;
    if let Err(error) = &result
        && !matches!(error, CodexErr::TurnAborted | CodexErr::Interrupted)
    {
        sess.track_turn_codex_error(turn_context, error);
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn run_remote_compact_task_inner_impl(
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    mut client_session: Option<&mut ModelClientSession>,
    world_state: &WorldState,
    compaction_metadata: CompactionTurnMetadata,
    source: CheckpointSource<'_>,
    analytics_details: &mut CompactionAnalyticsDetails,
    compaction_item: &mut ContextCompactionItem,
    cancellation_token: &CancellationToken,
) -> CodexResult<Option<InstalledCheckpoint>> {
    let (prepared, or_ask_provider) = match source {
        CheckpointSource::Provider => (None, true),
        CheckpointSource::Ahead(ahead) => (
            ahead.finish(sess, &step_context.turn, cancellation_token).await?,
            true,
        ),
        CheckpointSource::Ready(checkpoint) => (Some(checkpoint), false),
    };
    if let Some(ReadyCheckpoint(prepared)) = prepared {
        let installed = install_remote_checkpoint(
            sess,
            &step_context.turn,
            client_session.as_deref_mut(),
            world_state,
            compaction_metadata,
            *prepared,
            ReplacementBasis::SettledPrefix,
            analytics_details,
            compaction_item,
            cancellation_token,
        )
        .await;
        match installed {
            Ok(()) => return Ok(Some(InstalledCheckpoint::Ahead)),
            // The history moved on, it would free too little, or preparing it
            // failed. Nothing was written, so the turn goes on without it.
            Err(CodexErr::InvalidRequest(reason)) => {
                Unused::NotInstalled.record(sess, &step_context.turn, Some(reason)).await;
            }
            Err(error) => return Err(error),
        }
    }
    if !or_ask_provider {
        return Ok(None);
    }

    // Until the provider has answered with an early checkpoint in place, the
    // history before it is the one it is known to accept.
    let unconfirmed = super::ahead::unconfirmed(sess).await;
    let source_history = match &unconfirmed {
        Some(unconfirmed) => unconfirmed.before.clone(),
        None => sess.clone_history().await,
    };
    let mut recovery_wait = ResponsesRecoveryWait::default();
    let mut attempt = run_remote_compact_v2_attempt(
        sess,
        step_context,
        client_session.as_deref_mut(),
        compaction_metadata,
        analytics_details,
        source_history,
        RequestLane::Turn(&mut recovery_wait),
        cancellation_token,
    )
    .await?;
    let basis = match unconfirmed {
        Some(unconfirmed) => {
            attempt.source_history = unconfirmed.installed.clone();
            ReplacementBasis::BeforeUnconfirmed
        }
        None => ReplacementBasis::WholeHistory,
    };
    install_remote_checkpoint(
        sess,
        &step_context.turn,
        client_session,
        world_state,
        compaction_metadata,
        attempt,
        basis,
        analytics_details,
        compaction_item,
        cancellation_token,
    )
    .await?;
    Ok(Some(InstalledCheckpoint::Provider))
}

#[allow(clippy::too_many_arguments)]
async fn install_remote_checkpoint(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    client_session: Option<&mut ModelClientSession>,
    world_state: &WorldState,
    compaction_metadata: CompactionTurnMetadata,
    attempt: RemoteCompactV2Attempt,
    basis: ReplacementBasis,
    analytics_details: &mut CompactionAnalyticsDetails,
    compaction_item: &mut ContextCompactionItem,
    cancellation_token: &CancellationToken,
) -> CodexResult<()> {
    let RemoteCompactV2Attempt {
        source_history,
        retained_input,
        compaction_output,
        token_usage,
        owned_client_session: _owned_client_session,
        ..
    } = attempt;
    if let Some(token_usage) = token_usage.as_ref() {
        let live_tokens = analytics_details.active_context_tokens_before;
        analytics_details.record_compaction_receipt(token_usage);
        if basis != ReplacementBasis::WholeHistory {
            // The receipt covers the snapshot, not what the turn added since.
            analytics_details.active_context_tokens_before = live_tokens;
        }
    }
    let retained_images = retained_input.retained_images;
    let omitted_images = retained_input.omitted_images;
    let omitted_text = retained_input.omitted_text;
    // The common installer refreshes a plan fallback only when its actual
    // rendered initial context lacks authoritative task state.
    analytics_details.retained_image_count = Some(retained_images);
    let built = process_compacted_history_with_retained_input(
        sess.as_ref(),
        turn_context.as_ref(),
        compaction_output,
        retained_input.items,
        world_state,
    )
    .await;
    let (new_history, world_state_baseline, fragment_digests) = match basis {
        ReplacementBasis::WholeHistory | ReplacementBasis::BeforeUnconfirmed => built?,
        // Nothing is written yet, so a prepared checkpoint is only dropped here.
        ReplacementBasis::SettledPrefix => {
            let built = built.map_err(super::ahead::dropped)?;
            super::ahead::require_relief(sess, turn_context, &source_history, &built.0).await?;
            built
        }
    };

    let reference_context_item = Some(turn_context.to_turn_context_item_async().await);
    if cancellation_token.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    sess.replace_compacted_history(
        turn_context,
        source_history,
        basis,
        new_history,
        (reference_context_item, world_state_baseline, fragment_digests),
        compaction_metadata.reason(),
        CompactionOperation {
            request: serde_json::to_value(compaction_metadata).map_err(|error| {
                CodexErr::Fatal(format!("failed to encode compaction operation: {error}"))
            })?,
        },
        cancellation_token.clone(),
    )
    .await?;
    if let Some(client_session) = client_session {
        // Refreshed instructions and local recovery/pin metadata were not part of
        // the provider's response. Send the complete installed checkpoint once;
        // never mark that locally injected content as already inherited.
        client_session.invalidate_incremental_history("installed remote checkpoint");
    }

    compaction_item.tokens_before = analytics_details.active_context_tokens_before;
    compaction_item.tokens_after = Some(sess.get_total_token_usage().await);
    compaction_item.retained_image_count = Some(retained_images);
    compaction_item.omitted_image_count = Some(omitted_images);
    compaction_item.omitted_text = Some(omitted_text);

    Ok(())
}

/// One request beside the turn. The caller drops every error, so this neither
/// retries nor reports, and `timing` alone observes its usage.
#[allow(clippy::too_many_arguments)]
async fn request_checkpoint_beside_turn(
    sess: &Session,
    turn_context: &TurnContext,
    request_effort: Option<ReasoningEffortConfig>,
    client_session: &mut ModelClientSession,
    prompt: &Prompt,
    responses_metadata: &CodexResponsesMetadata,
    timing: &Arc<TurnTimingState>,
    cancellation_token: &CancellationToken,
) -> CodexResult<RemoteCompactionV2Output> {
    client_session.set_turn_timing(Arc::clone(timing));
    timing.begin_compaction_generation();
    let request_wait = timing.begin_model_request_wait();
    let service_tier =
        crate::session::turn::service_tier_for_sampling(sess, turn_context).await;
    let stream = tokio::select! {
        _ = cancellation_token.cancelled() => Err(CodexErr::TurnAborted),
        result = client_session.stream(
            prompt,
            &turn_context.model_info,
            &turn_context.session_telemetry,
            request_effort,
            codex_protocol::config_types::ReasoningSummary::None,
            service_tier,
            responses_metadata,
        ) => result,
    };
    drop(request_wait);
    if let Err(CodexErr::UsageLimitReached(limit)) = &stream
        && let Some(snapshot) = limit.rate_limits.as_deref()
    {
        timing.record_provider_quota_windows(
            snapshot, crate::client_common::QuotaSource::Refusal, client_session.quota_context(),
        );
    }
    collect_compaction_output(
        stream?,
        Some(timing),
        /*accounting_context*/ None,
        client_session.quota_context(),
        &turn_context.model_info.slug,
        cancellation_token,
    )
    .await
}
