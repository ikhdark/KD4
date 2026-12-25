//! Owns whether a dispatch may enter its handler, decided once its lease is held.

use std::sync::Arc;
use std::sync::OnceLock;

use codex_protocol::protocol::ToolLifecycleBoundary;
use tokio::sync::OwnedRwLockWriteGuard;

use crate::FunctionCallError;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::parallel::dispatch_input::SettledDispatchInput;
use crate::tools::parallel::dispatch_task::DispatchTask;
use crate::tools::parallel::input_fence::admit_code_mode_user_intent;
use crate::tools::parallel::workspace_gate::GateBudget;
use crate::tools::parallel::workspace_gate::WorkspaceAdmissionPlan;
use crate::tools::parallel::workspace_gate::WorkspaceGateGuard;
use crate::tools::parallel::workspace_gate::acquire_workspace_gate_for_call;
use crate::tools::registry::AnyToolResult;

pub(super) enum HandlerAdmission {
    /// Run the handler under this lease; `None` when the call bypasses the gate.
    Admitted(Option<WorkspaceGateGuard>),
    /// The lease did not come in time. This result answers the call instead.
    LeaseTimedOut(Box<AnyToolResult>),
    /// The cancellation owner won the race. It aborts the dispatch, which must
    /// neither return nor enter the handler.
    CancellationOwns,
}

impl DispatchTask {
    pub(super) async fn admit_to_handler(
        &self,
        workspace_admission: WorkspaceAdmissionPlan,
        hook_lease: Option<&Arc<OwnedRwLockWriteGuard<()>>>,
        bypass_outer_gate: bool,
        input: &mut SettledDispatchInput,
        dispatch_deadline_gate: Option<Arc<OnceLock<Arc<WorkspaceGateGuard>>>>,
    ) -> Result<HandlerAdmission, FunctionCallError> {
        let Self {
            runtime: ToolCallRuntime {
                session,
                step_context,
                parallel_execution: lock,
                global_gate_holders,
                workspace_execution,
                code_mode_user_intent,
                ..
            },
            router,
            source,
            timing,
            admission_cancellation_token,
            dispatch_state: admission_dispatch_state,
            ..
        } = self;
        let turn = &step_context.turn;
        let SettledDispatchInput { evidence_call, pending_dispatch, .. } = input;
        let enters_workspace_gate = hook_lease.is_none() && !bypass_outer_gate;
        timing.record_boundary_with_live_gate(ToolLifecycleBoundary::WorkspaceGateWaitStart, enters_workspace_gate);
        let mut gate_guard = if let Some(lease) = hook_lease {
            Some(WorkspaceGateGuard::HookExclusive {
                _guard: Arc::clone(lease),
            })
        } else if bypass_outer_gate {
            None
        } else {
            // If a hold interrupts a queued scoped acquisition, retry
            // conservatively under the global gate after release. The
            // hook has already run and must never be replayed.
            // Use the registered owner, not a namespaced lookalike or lease mode.
            let gate_budget = GateBudget::for_native(
                router.native_name(&evidence_call.tool_name),
            );
            let mut first_admission = Some(workspace_admission);
            Some(
                match session.services.elicitations.acquire_while_dispatch_clear(
                    pending_dispatch,
                    || acquire_workspace_gate_for_call(
                        Arc::clone(lock),
                        Arc::clone(workspace_execution),
                        first_admission.take().unwrap_or_else(WorkspaceAdmissionPlan::exclusive),
                        &turn.turn_timing_state,
                        global_gate_holders,
                        evidence_call,
                        source,
                        gate_budget,
                    ),
                )
                    .await
                {
                    Ok(guard) => guard,
                    Err(result) => {
                        timing.record_boundary(ToolLifecycleBoundary::WorkspaceGateWaitEnd);
                        timing.mark_output_collected();
                        // Complete without entering the handler or invoking
                        // storage/hooks that could consume the relay margin.
                        if !admission_dispatch_state.try_admit() {
                            return Ok(HandlerAdmission::CancellationOwns);
                        }
                        admission_dispatch_state.try_complete();
                        return Ok(HandlerAdmission::LeaseTimedOut(Box::new(result.into_tool_result(
                            evidence_call.call_id.clone(),
                            evidence_call.payload.clone(),
                        ))));
                    }
                },
            )
        };
        timing.record_boundary_with_live_gate(ToolLifecycleBoundary::WorkspaceGateWaitEnd, enters_workspace_gate);
        if admission_cancellation_token.is_cancelled()
            || !admit_code_mode_user_intent(
                session,
                code_mode_user_intent.as_ref(),
                || admission_dispatch_state.try_admit(),
            )?
        {
            // The cancellation owner won the admission race. Release
            // any newly acquired guard without entering the handler;
            // the outer task immediately aborts this pending future and
            // emits the single terminal lifecycle result.
            drop(gate_guard);
            return Ok(HandlerAdmission::CancellationOwns);
        }
        // Retain the existing exclusive lease through a nested
        // deadline's journal write, even if cleanup releases the
        // handler task first. Do not change shared/bypassed admission.
        if let Some(slot) = dispatch_deadline_gate
            && gate_guard.as_ref().is_some_and(|guard| {
                guard.is_globally_exclusive() || guard.holds_native_footprint()
            })
        {
            let guard = Arc::new(gate_guard.take().unwrap_or_else(|| unreachable!("exclusive gate missing")));
            let _ = slot.set(Arc::clone(&guard));
            gate_guard = Some(WorkspaceGateGuard::NestedDeadline { _guard: guard });
        }
        Ok(HandlerAdmission::Admitted(gate_guard))
    }
}
