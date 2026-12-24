use crate::FunctionCallError;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::SharedTurnDiffTracker;
use std::sync::Arc;
use super::HOOK_USER_INTENT;
use super::HOOK_WORKSPACE_LEASE;
use super::PRE_HOOK_DISPATCH;
use super::TOOL_HOOK_EFFECTS;
use super::workspace_gate::acquire_non_cohort_workspace_gate;
use tokio_util::either::Either;
use tokio_util::sync::CancellationToken;

// Steering can win before packet admission, while waiting on a pre-hook,
// or at the final handler fence. Never certify earlier hook effects as absent.
pub(in crate::tools) fn input_change_refusal(
    cell_id: &str,
    authoring_epoch: u64,
    current_epoch: u64,
    runtime_call_id: Option<&str>,
) -> codex_protocol::tool_failure::ToolFailure {
    use codex_protocol::tool_failure::{ToolDispatchState, ToolFailure, ToolFailureCode};

    let message = "Input changed before dispatch. Preserve completed results and incorporate the new input before continuing in a new cell. Do not replay prior effects.";
    let hook_entered = TOOL_HOOK_EFFECTS.try_with(|effects|
        effects.load(std::sync::atomic::Ordering::Acquire) & TOOL_HOOK_ENTERED != 0
    ).unwrap_or(false);
    let mut failure = if hook_entered {
        ToolFailure::new(ToolFailureCode::StaleInput, message)
    } else {
        ToolFailure::no_effects(ToolFailureCode::StaleInput, message)
    };
    failure.dispatch_state = Some(ToolDispatchState::NotAdmitted);
    let mut details = serde_json::json!({
        "type": "input_changed_decision_required", "started": false,
        "cell_id": cell_id, "authoring_epoch": authoring_epoch, "current_epoch": current_epoch,
    });
    if let Some(call_id) = runtime_call_id {
        details["runtime_tool_call_id"] = call_id.into();
    }
    failure.details = Some(details);
    failure
}

pub(super) fn admit_code_mode_user_intent<T>(
    session: &Session,
    intent: Option<&(String, u64)>,
    admit: impl FnOnce() -> T,
) -> Result<T, FunctionCallError> {
    let Some((cell_id, epoch)) = intent else {
        return Ok(admit());
    };
    session
        .input_queue
        .admit_code_mode_tool(*epoch, admit)
        .map_err(|current_epoch| {
            FunctionCallError::structured(input_change_refusal(cell_id, *epoch, current_epoch, None))
        })
}

/// Arbitrary command hooks have unknown effects. Keep their lease and mutation
/// accounting alive even if their caller is cancelled; hook timeouts still apply.
// Poll entry and cancellation close the same admission state. Once entry
// wins, the retained hook owner may finish, but replay is not certified.
pub(super) const TOOL_HOOK_ENTERED: u8 = 1;
pub(super) const TOOL_HOOK_CLOSED: u8 = 2;

pub(crate) async fn run_workspace_hook<T: Send + 'static>(
    session: Arc<Session>,
    turn: Arc<TurnContext>,
    tracker: SharedTurnDiffTracker,
    cancellation: CancellationToken,
    work: impl std::future::Future<Output = T> + Send + 'static,
) -> Result<T, FunctionCallError> {
    run_workspace_hook_with_receipt(session, turn, tracker, cancellation, work)
        .await
        .map(|(value, _)| value)
}

/// Identifies only the hook owner's own conservative mutation accounting.
/// It does not certify the command's effects or make earlier validation current.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WorkspaceHookMutationReceipt {
    before_revision: u64,
    after_revision: u64,
}

impl WorkspaceHookMutationReceipt {
    pub(crate) async fn record(session: &Session, tracker: &SharedTurnDiffTracker) -> Self {
        let receipt = {
            let mut tracker = crate::tools::tool_dispatch_trace::observe_resource_wait(
                "resource:diff_tracker",
                tracker.lock(),
            ).await;
            let before_revision = tracker.current_mutation_revision();
            tracker.record_unknown_mutation();
            Self { before_revision, after_revision: tracker.current_mutation_revision() }
        };
        session.invalidate_tool_history_sources(None, None).await;
        receipt
    }

    pub(crate) fn covers_only_hook_effect(&self, candidate: u64, current: u64) -> bool {
        self.before_revision == candidate
            && self.after_revision == current
            && self.before_revision.checked_add(1) == Some(self.after_revision)
    }
}

pub(crate) async fn run_workspace_hook_with_receipt<T: Send + 'static>(
    session: Arc<Session>,
    turn: Arc<TurnContext>,
    tracker: SharedTurnDiffTracker,
    cancellation: CancellationToken,
    work: impl std::future::Future<Output = T> + Send + 'static,
) -> Result<(T, Option<WorkspaceHookMutationReceipt>), FunctionCallError> {
    let inherited = HOOK_WORKSPACE_LEASE.try_with(Clone::clone).ok().flatten();
    let pre_hook_dispatch = PRE_HOOK_DISPATCH.try_with(|_| ()).is_ok();
    let dispatch_hook_effects = TOOL_HOOK_EFFECTS.try_with(Clone::clone).ok();
    let user_intent = HOOK_USER_INTENT.try_with(Clone::clone).ok().flatten();
    let commit = session.retain_tool_dispatch_commit();
    let terminal_tasks = session.terminal_tasks.clone();
    // Tool hooks cross a task boundary. Carry only blocking attribution into
    // their retained owner; hook subprocesses are not tool process evidence.
    let blocking_timing = crate::tools::tool_dispatch_trace::active_tool_dispatch_timing();
    let run_hook = Box::pin(async move {
        let _commit = commit;
        let cancelled = || FunctionCallError::RespondToModel("hook cancelled before execution".into());
        let coordinator = &turn.workspace_execution_coordinator;
        let mut permit = None;
        let _lease = match inherited {
            Some(lease) => lease,
            None => {
                let acquire = async {
                    let acquire = || acquire_non_cohort_workspace_gate(
                        Arc::clone(&coordinator.parallel_execution).write_owned(),
                        &turn.turn_timing_state,
                        &coordinator.global_gate_holders,
                    );
                    if pre_hook_dispatch {
                        session.services.elicitations.acquire_while_dispatch_clear(
                            &mut permit, acquire,
                        ).await
                    } else {
                        acquire().await
                    }
                };
                tokio::select! {
                    lease = acquire => Arc::new(lease),
                    _ = cancellation.cancelled() => return Err(cancelled()),
                }
            },
        };
        if cancellation.is_cancelled() {
            return Err(cancelled());
        }
        // The hook may have waited for a writer since its parent was checked.
        // Linearize its own effects against successful steering, without holding
        // the synchronous input fence across execution or storage work.
        admit_code_mode_user_intent(&session, user_intent.as_ref(), || ())?;
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut hook = Box::pin(futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
            codex_hooks::observe_command_effects(Arc::clone(&entered), work),
        )));
        // Like handler admission, hook entry is its first poll, not future
        // construction. Keep the reservation until that boundary so a hold
        // cannot acknowledge between workspace acquisition and hook entry.
        let first_poll = std::future::poll_fn(|cx| {
            if let Some(effects) = dispatch_hook_effects.as_ref() {
                use std::sync::atomic::Ordering;
                if effects.try_update(Ordering::AcqRel, Ordering::Acquire,
                    |state| (state & TOOL_HOOK_CLOSED == 0).then_some(state | TOOL_HOOK_ENTERED))
                    .is_err()
                {
                    return std::task::Poll::Ready(Err(cancelled()));
                }
            }
            let result = std::future::Future::poll(hook.as_mut(), cx);
            drop(permit.take());
            std::task::Poll::Ready(Ok(result))
        }).await?;
        let result = match first_poll {
            std::task::Poll::Ready(result) => result,
            std::task::Poll::Pending => hook.await,
        };
        let mutation_receipt = if entered.load(std::sync::atomic::Ordering::Acquire) {
            Some(WorkspaceHookMutationReceipt::record(&session, &tracker).await)
        } else {
            None
        };
        match result {
            Ok(value) => Ok((value, mutation_receipt)),
            Err(_) => {
                tracing::warn!(target: "codex_core::tools::parallel", "workspace hook owner panicked");
                Err(FunctionCallError::Fatal("workspace hook owner panicked".into()))
            }
        }
    });
    let owned_hook = if let Some(timing) = blocking_timing {
        Either::Left(crate::tools::tool_dispatch_trace::scope_tool_blocking_timing(timing, run_hook))
    } else {
        Either::Right(run_hook)
    };
    terminal_tasks.spawn(owned_hook).await
        .map_err(|error| FunctionCallError::Fatal(format!("hook owner failed: {error}")))?
}
