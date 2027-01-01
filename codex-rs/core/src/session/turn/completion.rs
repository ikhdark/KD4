//! Assess completion evidence and run the admitted stop hook before publication.

mod changed_tests;
mod stop_hook;

use std::sync::Arc;

use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;
use tokio_util::sync::CancellationToken;

use crate::bounded_path_list::bounded_path_list;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::TurnExecutionControl;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::handlers::workspace::edits_during_run;
use crate::session::candidate::Candidate;
use crate::session::candidate::DeliveryScope;
use crate::session::step_context::StepContext;
use crate::session::turn_execution::SamplingRequestSettledState;
use crate::session::turn_execution::WaitOwnerAdapter;
use crate::session::turn_execution::warn_unverified_completion;
pub(super) use stop_hook::CompletionStopHookReport;
pub(super) use stop_hook::completion_stop_hook_event;
pub(super) use stop_hook::run_completion_stop_hook;
use changed_tests::ExistingTestChanges;
use changed_tests::changed_existing_tests;
use codex_async_utils::OrCancelExt;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::SurfacedToolResult;

use super::held_delivery::BlockedNativeDelivery;
use super::loop_state::TurnLoopState;

const HOOK_CHANGED_FILES: &str =
    "A Stop hook changed files after this answer was written, so no earlier run covers them:";
const WORK_CHANGED_AFTER_ANSWER: &str =
    "The work changed after this answer was written. The answer and earlier runs may not cover its current state.";
pub(super) const RESULT_MISSES_EDITS: &str =
    "Files changed after a build, check or test run had started, so its result does not cover them.";
const RESULT_NOT_COMPARED: &str =
    "Whether files changed during a build, check or test run could not be established, so its result may not cover the current source.";

/// What the checks found, for the user and for a request that goes back to the model.
struct AssessedCompletion {
    assessment: codex_protocol::protocol::TurnCompletionAssessment,
    runtime_gap: Option<crate::session::candidate::RuntimeGap>,
    failed_runs: Option<String>,
    /// Rows of files that changed while a check ran, which the model was not told.
    missed_edits: Vec<serde_json::Value>,
}

async fn assess_completion_state(
    sess: &Session,
    turn_context: &TurnContext,
    execution: &TurnExecutionControl,
    tracker: &SharedTurnDiffTracker,
    mutation_revision: u64,
    hook: &CompletionStopHookReport,
    work_moved: bool,
    delivery: Option<&DeliveryScope>,
    native_delivery_environment: Option<&crate::session::turn_context::TurnEnvironment>,
    cancellation: &CancellationToken,
) -> AssessedCompletion {
    let changed_existing = tracker.lock().await.changed_existing_contents();
    // One scan budget includes queueing and the conventional fallback.
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
    let analysis_cancellation = cancellation.clone();
    let paths = changed_existing.iter().map(|(path, ..)| path.clone()).collect();
    let changed_tests = tokio::task::spawn_blocking(move || {
        changed_existing_tests(changed_existing, &analysis_cancellation, deadline)
    })
    .await
    .unwrap_or_else(|_| ExistingTestChanges::not_compared(paths));
    let hook_may_have_changed_state = hook.mutation_receipt.is_some();
    let hook_gap = (!hook.changed_files.is_empty())
        .then(|| format!("{HOOK_CHANGED_FILES} {}.", bounded_path_list(&hook.changed_files)));
    let mut assessment = execution
        .completion_assessment(&turn_context.config.cwd, mutation_revision, hook_gap)
        .await;
    assessment.advisories.extend(hook.failure.clone());
    if let Some(ledger) = turn_context.extension_data.get::<codex_verification::ledger::Ledger>() {
        if let Some(gap) = ledger.completion_gap(|call_id| {
            crate::session::resume_inventory::inspection(serde_json::json!({"call_id": call_id}))
        }) {
            crate::task_disposition::TaskSettlement::HandoffWithGaps.record(
                &mut assessment.task_disposition, "unsettled behavioral evidence",
            );
            assessment.verification_gaps.push(gap);
        }
        if let Some(features) = ledger.unverified() {
            assessment.advisories.push(format!("The latest result was not verified: {features}."));
        }
    }
    assessment.advisories.extend(crate::tools::reruns::completion_note(sess, turn_context).await);
    let mut runtime_gap = None;
    let mut failed_runs = None;
    let mut missed_edits = Vec::new();
    let mut stale_delivery = false;
    // The root agent answers for what its workers changed.
    if !turn_context.session_source.is_non_root_agent() {
        let Candidate { scope: current, gap, failed_last, ran } =
            crate::session::candidate::current(sess, turn_context, tracker).await;
        crate::session::candidate::record_runs(sess, turn_context, &ran, gap.as_ref()).await;
        assessment.advisories.extend(failed_last.clone());
        failed_runs = failed_last;
        if let Some(scope) = delivery {
            stale_delivery = if hook_may_have_changed_state {
                !scope.unchanged_after_hook(sess, turn_context).await
            } else {
                gap.as_ref().is_some_and(|gap| gap.holds_answer(turn_context)) || !scope.matches(&current)
            };
        }
        if let Some(gap) = &gap {
            crate::task_disposition::TaskSettlement::HandoffWithGaps.record(
                &mut assessment.task_disposition, "required runtime evidence",
            );
            assessment.verification_gaps.push(gap.record());
        }
        runtime_gap = gap;
    }
    // A hook's own effects are already named above.
    if stale_delivery || (work_moved && !hook_may_have_changed_state) {
        crate::task_disposition::TaskSettlement::HandoffWithGaps.record(
            &mut assessment.task_disposition, "work changed before publication",
        );
        assessment.verification_gaps.push(WORK_CHANGED_AFTER_ANSWER.into());
    }
    // A native final can bypass the next sampling pass and its input notice.
    let mut not_compared = false;
    if let Some(environment) = native_delivery_environment {
        let runs = edits_during_run::settle_ended(sess, turn_context, Some(environment)).await;
        if !runs.missed.is_empty() {
            assessment.advisories.push(RESULT_MISSES_EDITS.into());
            missed_edits = runs.missed;
        }
        not_compared = !runs.not_compared.is_empty();
    }
    // The next pass over a kept run comes only with the next turn.
    if not_compared || edits_during_run::has_failed_pass(sess, turn_context.environments.primary()) {
        assessment.advisories.push(RESULT_NOT_COMPARED.into());
    }
    assessment.advisories.extend(changed_tests.advisories());
    AssessedCompletion { assessment, runtime_gap, failed_runs, missed_edits }
}

/// Tell the client what is not established about the answer it is about to get.
/// Nothing is said about an answer that goes back to the model instead.
pub(super) async fn report_completion(
    sess: &Session,
    turn_context: &TurnContext,
    assessment: &codex_protocol::protocol::TurnCompletionAssessment,
) {
    if let Some(message) = assessment.verification_warning() {
        // A truthful limitation is allowed, but must not silently look like
        // verified task completion. Do not auto-loop on a genuine blocker.
        warn_unverified_completion(sess, turn_context, message).await;
    }
    if !assessment.advisories.is_empty() {
        sess.send_event(
            turn_context,
            EventMsg::Warning(WarningEvent {
                message: format!("Completion advisory: {}", assessment.advisories.join(" ")),
            }),
        )
        .await;
        sess.note_steering(turn_context, "warning", "completion_advisory").await;
    }
}

pub(super) struct CompletionChecks {
    pub(super) completion_message: Option<String>,
    pub(super) reused_final: bool,
    pub(super) completion_stop_report: CompletionStopHookReport,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_completion_checks(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    step_context: &Arc<StepContext>,
    candidate: &Option<SurfacedToolResult>,
    used_carried_delivery: bool,
    prior_delivery: &Option<BlockedNativeDelivery>,
    delivery_scope: &Option<DeliveryScope>,
    turn_execution: &TurnExecutionControl,
    turn_diff_tracker: &SharedTurnDiffTracker,
    settled_state: &SamplingRequestSettledState,
    cancellation_token: &CancellationToken,
) -> CodexResult<CompletionChecks> {
    let completion_message = match candidate.as_ref() {
        Some(result) => result.canonical_message.clone(),
        None => state.output_state.answer_text(),
    };
    let reused_final = used_carried_delivery && candidate.is_some();
    // The admitted modern terminal hooks settle before the
    // final-state proof and publication boundary.
    let completion_stop_report = run_completion_stop_hook(
        sess,
        turn_context,
        state.stop_hook_active,
        completion_message.clone(),
        candidate.is_some() || turn_context.extension_data
            .get::<crate::output_item_completion::DeferredFinalOutput>()
            .is_some(),
        turn_diff_tracker,
        cancellation_token,
    ).await?;
    let completion_mutation_revision =
        turn_diff_tracker.lock().await.current_mutation_revision();
    // An approved Stop command always records one unknown
    // mutation, even when it only reports a verdict. Its
    // receipt may preserve this candidate, never validation
    // evidence or another writer's/context revision.
    let answer_mutation_revision = if completion_stop_report
        .mutation_receipt
        .as_ref()
        .is_some_and(|receipt| {
            receipt.covers_only_hook_effect(
                settled_state.mutation_revision,
                completion_mutation_revision,
            )
        }) {
        settled_state.mutation_revision
    } else {
        completion_mutation_revision
    };
    // A native result and an assistant answer share the
    // same settled revision, including the hook exception.
    let work_moved = state.output_state.revision.as_deref() != Some(
        turn_execution
            .baselines_with_tool_exposure_revision(
                answer_mutation_revision,
                turn_context.deferred_tool_activation_revision(),
            )
            .relevant_state_fingerprint()
            .as_str(),
    );
    let admitted = if used_carried_delivery {
        prior_delivery.as_ref().map(|proof| &proof.delivery_scope)
    } else {
        delivery_scope.as_ref()
    };
    let AssessedCompletion { assessment, runtime_gap, failed_runs, missed_edits } = Box::pin(assess_completion_state(
        sess,
        turn_context,
        turn_execution,
        turn_diff_tracker,
        completion_mutation_revision,
        &completion_stop_report,
        work_moved,
        candidate.as_ref().filter(|result| {
            result.adapter == WaitOwnerAdapter::CodeModeDelivery.as_str()
        }).and(admitted),
        candidate.as_ref().and_then(|_| step_context.environments.primary()),
        cancellation_token,
    )).or_cancel(cancellation_token).await.map_err(|_| CodexErr::TurnAborted)?;
    state.completion_assessment = Some(assessment);
    state.runtime_gap = runtime_gap;
    state.failed_runs = failed_runs;
    state.missed_edits = missed_edits;
    Ok(CompletionChecks {
        completion_message,
        reused_final,
        completion_stop_report,
    })
}
