//! Assess completion evidence and run the admitted stop hook before publication.

mod changed_tests;
mod stop_hook;

use std::sync::Arc;

use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;
use tokio_util::sync::CancellationToken;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::TurnExecutionControl;
use crate::tools::context::SharedTurnDiffTracker;
use crate::session::candidate_review::DeliveryScope;
use crate::session::step_context::StepContext;
use crate::session::turn_execution::SamplingRequestSettledState;
use crate::session::turn_execution::WaitOwnerAdapter;
use crate::session::turn_execution::warn_unverified_completion;
pub(super) use stop_hook::CompletionStopHookReport;
pub(super) use stop_hook::completion_stop_hook_event;
pub(super) use stop_hook::run_completion_stop_hook;
use changed_tests::ExistingTestChanges;
use changed_tests::changed_existing_tests;
use changed_tests::changed_tests_advisory;
use changed_tests::incomplete_test_evidence_advisory;
use codex_async_utils::OrCancelExt;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::SurfacedToolResult;

use super::held_delivery::BlockedNativeDelivery;
use super::loop_state::TurnLoopState;

const UNCERTAIN_EDIT_ATTRIBUTION: &str =
    "Do not attribute uncertain edits to this turn or treat this as proof that these files were unchanged.";
const PATH_INVENTORY_SERIALIZES: &str = "path inventory is JSON serializable";
const HOOK_MAY_HAVE_CHANGED_WORKSPACE: &str =
    "A Stop/SubagentStop hook may have changed workspace state. Earlier validation does not cover effects outside the re-observed inputs. The hook was not replayed to verify its effects.";
const CHECK_WITHOUT_RESULT: &str =
    "A check started in this turn had no result when the answer was sent.";
const REVIEWED_WORK_CHANGED: &str =
    "The reviewed work changed before this answer was sent. The review does not cover its current state.";
const WORK_CHANGED_AFTER_ANSWER: &str =
    "The work changed after this answer was written. The answer and earlier checks may not cover its current state.";
const COMPILATION_INPUTS_CHANGED: &str =
    "Named compilation inputs changed since admission. The result does not verify the current revision.";
const COMPILATION_RECHECK_INCOMPLETE: &str = "Compilation input recheck was incomplete.";
const TEST_FILES_CHANGED: &str =
    "Files matching test naming conventions were modified or deleted; review possible changes to expectations or execution policy. Test changes were not confirmed:";

/// Attribution uncertainty applies to all content, not just existing tests.
fn uncertain_content_advisory(paths: &[String]) -> Option<String> {
    let paths = paths.iter().fold(std::collections::BTreeMap::new(), |mut unique, path| {
        let key = if cfg!(windows) {
            path.replace('\\', "/").to_ascii_lowercase()
        } else {
            path.clone()
        };
        unique.entry(key).or_insert_with(|| path.clone());
        unique
    }).into_values().collect::<Vec<_>>();
    (!paths.is_empty()).then(|| format!(
        "File-content before/after attribution is uncertain: {}. {UNCERTAIN_EDIT_ATTRIBUTION}",
        serde_json::to_string(&paths).unwrap_or_else(|error| panic!("{PATH_INVENTORY_SERIALIZES}: {error:?}"))
    ))
}

/// Coalesce only repeated notifications for the same exact input pins.
/// The assessment itself remains complete for replay, resume and handoff.
#[derive(Default)]
struct InputPinWarning(std::sync::Mutex<Option<String>>);

fn completion_verification_warning(
    sess: &Session,
    execution: &TurnExecutionControl,
    assessment: &codex_protocol::protocol::TurnCompletionAssessment,
) -> Option<String> {
    // Final prose is not an evidence owner. Never classify quoted text,
    // table formatting or a short user message as proof of fulfillment.
    let plan = execution.unresolved_plan().filter(|plan| {
        assessment.failed_checks.is_empty()
            && assessment.validation_uncertainty.is_none()
            && assessment.verification_gaps.len() == plan.obligations.unresolved.len()
            && plan.obligations.unresolved.iter().all(|id| plan.is_input_pin(id))
    });
    let previous = sess.services.session_extension_data.get_or_init(InputPinWarning::default);
    let mut revision = previous.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(plan) = plan {
        if revision.as_ref() == Some(&plan.revision) {
            return None;
        }
        *revision = Some(plan.revision.clone());
        let ids = &plan.obligations.unresolved;
        let first = ids.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
        let more = if ids.len() > 3 { ", …" } else { "" };
        return Some(format!(
            "Unresolved user inputs ({}): {first}{more}. Plan revision {}. This turn is not a verified completion of that scope.",
            ids.len(), plan.revision,
        ));
    }
    *revision = None;
    drop(revision);
    assessment.verification_warning()
}

async fn assess_completion_state(
    sess: &Session,
    turn_context: &TurnContext,
    execution: &TurnExecutionControl,
    tracker: &SharedTurnDiffTracker,
    mutation_revision: u64,
    hook: &CompletionStopHookReport,
    work_moved: bool,
    delivery: Option<&crate::session::candidate_review::DeliveryScope>,
    native_delivery_environment: Option<&crate::session::turn_context::TurnEnvironment>,
    cancellation: &CancellationToken,
) -> (codex_protocol::protocol::TurnCompletionAssessment, Option<crate::session::candidate_review::RuntimeGap>) {
    let (changed_existing, uncertain_contents) = {
        let tracker = tracker.lock().await;
        (
            tracker.changed_existing_contents(),
            tracker.uncertain_content_paths(),
        )
    };
    // One scan budget includes queueing and the conventional fallback.
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
    let analysis_cancellation = cancellation.clone();
    let unavailable = changed_existing
        .iter()
        .map(|(path, ..)| (path.clone(), "analysis_worker_unavailable"))
        .collect();
    let mut changed_tests = tokio::task::spawn_blocking(move || {
        changed_existing_tests(changed_existing, &analysis_cancellation, deadline)
    })
    .await
    .unwrap_or_else(|_| ExistingTestChanges {
        incomplete: unavailable,
        ..Default::default()
    });
    changed_tests.incomplete.sort();
    changed_tests.incomplete.dedup();
    let hook_may_have_changed_state = hook.mutation_receipt.is_some();
    let hook_gap = hook_may_have_changed_state.then(|| {
        // Matching proof inputs cannot establish the absence of other effects.
        HOOK_MAY_HAVE_CHANGED_WORKSPACE.to_string()
    });
    let mut assessment = execution.completion_assessment(mutation_revision, hook_gap);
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
    if execution.has_pending_validation_for_stop() {
        assessment.verification_gaps.push(
            CHECK_WITHOUT_RESULT.into(),
        );
    }
    assessment.advisories.extend(crate::tools::reruns::completion_notes(sess, turn_context, tracker).await);
    let mut runtime_gap = None;
    let mut stale_delivery = false;
    if !turn_context.session_source.is_non_root_agent()
        && (execution.plan_snapshot().is_some() || delivery.is_some()
            || crate::session::candidate_review::requires_runtime(turn_context))
    {
        let (current, coverage) = crate::session::candidate_review::current(sess, turn_context, tracker).await;
        if let Some(scope) = delivery {
            stale_delivery = if hook_may_have_changed_state {
                !scope.unchanged_after_hook(sess, turn_context).await
            } else {
                !current.is_ok_and(|now| scope.matches(&now))
            };
        }
        if let Some(coverage) = coverage {
            runtime_gap = coverage.runtime_gap;
            if let Some(gap) = &runtime_gap {
                crate::task_disposition::TaskSettlement::HandoffWithGaps.record(
                    &mut assessment.task_disposition, "required runtime evidence",
                );
                assessment.verification_gaps.push(gap.message());
            }
            if let Some(gap) = coverage.gap {
                crate::task_disposition::TaskSettlement::HandoffWithGaps.record(
                    &mut assessment.task_disposition, "candidate review coverage",
                );
                assessment.verification_gaps.push(gap);
            }
            assessment.advisories.extend(coverage.notices);
            if let Some(disposition) = assessment.task_disposition.as_mut() {
                disposition.evidence_refs.extend(coverage.references);
            }
        }
    }
    // A hook's own effects are already named above. Runtime gaps still block delivery.
    let moved = if stale_delivery {
        Some(REVIEWED_WORK_CHANGED)
    } else if work_moved && !hook_may_have_changed_state {
        Some(WORK_CHANGED_AFTER_ANSWER)
    } else {
        None
    };
    if let Some(gap) = moved {
        crate::task_disposition::TaskSettlement::HandoffWithGaps.record(
            &mut assessment.task_disposition, "work changed before publication",
        );
        assessment.verification_gaps.push(gap.into());
    }
    // A native final can bypass the next sampling pass and its input notice.
    if let Some(environment) = native_delivery_environment {
        let drift = crate::tools::handlers::workspace::compilation::reconcile(
            sess, turn_context, Some(environment),
        ).await;
        if !drift.changes.is_empty() {
            assessment.advisories.push(
                COMPILATION_INPUTS_CHANGED.into(),
            );
        }
        if drift.incomplete {
            assessment.advisories.push(COMPILATION_RECHECK_INCOMPLETE.into());
        }
    }
    if let Some(advisory) = changed_tests_advisory(&changed_tests.changed) {
        assessment.advisories.push(advisory);
    }
    if !changed_tests.possible.is_empty() {
        assessment.advisories.push(format!(
            "{TEST_FILES_CHANGED} {}.",
            serde_json::to_string(&changed_tests.possible)
                .unwrap_or_else(|error| panic!("{PATH_INVENTORY_SERIALIZES}: {error:?}"))
        ));
    }
    if let Some(advisory) = incomplete_test_evidence_advisory(&changed_tests.incomplete) {
        assessment.advisories.push(advisory);
    }
    if let Some(advisory) = uncertain_content_advisory(&uncertain_contents) {
        assessment.advisories.push(advisory);
    }
    if let Some(message) = completion_verification_warning(sess, execution, &assessment) {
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
    (assessment, runtime_gap)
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
    turn_execution: &mut TurnExecutionControl,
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
    if completion_stop_report.mutation_receipt.is_some()
        && !completion_stop_report.should_block
        && !completion_stop_report.should_stop
        && turn_execution.plan_snapshot().is_some_and(|plan| {
            !plan.validation_receipts.is_empty()
        })
    {
        let plan = sess.services.plan_store.execution_snapshot().await;
        turn_execution.refresh_plan_for_settlement(
            sess, turn_context, plan, true,
        ).or_cancel(cancellation_token).await.map_err(|_| CodexErr::TurnAborted)?;
    }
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
        prior_delivery.as_ref().map(|proof| &proof.review)
    } else {
        delivery_scope.as_ref()
    };
    let (assessment, runtime_gap) = Box::pin(assess_completion_state(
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
    Ok(CompletionChecks {
        completion_message,
        reused_final,
        completion_stop_report,
    })
}
