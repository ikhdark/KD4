//! Owns which workspace lease one dispatch claims.

use std::sync::Arc;

use codex_command_analysis::command_mutation::CommandWorkspaceAccess;
use codex_protocol::protocol::ToolLifecycleBoundary;
use tokio::sync::OwnedRwLockWriteGuard;

use crate::tools::context::ToolInvocation;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::parallel::dispatch_input::SettledDispatchInput;
use crate::tools::parallel::dispatch_task::DispatchTask;
use crate::tools::parallel::workspace_classification::is_passive_workspace_poll;
use crate::tools::parallel::workspace_classification::native_footprint_custody;
use crate::tools::parallel::workspace_classification::native_workspace_analysis_cwd;
use crate::tools::parallel::workspace_gate::WorkspaceAdmissionPlan;
use crate::tools::parallel::workspace_gate::acquire_non_cohort_workspace_gate;
use crate::tools::parallel::workspace_gate::workspace_admission_plan;
use crate::tools::parallel::workspace_gate::workspace_resource_key_for_admission;

pub(super) struct WorkspaceLeaseClaim {
    pub(super) admission: WorkspaceAdmissionPlan,
    /// Held already when a post hook may run: the hook inherits this lease.
    pub(super) hook_lease: Option<Arc<OwnedRwLockWriteGuard<()>>>,
    pub(super) bypass_outer_gate: bool,
    pub(super) passive_poll: bool,
    pub(super) command_access: CommandWorkspaceAccess,
}

impl DispatchTask {
    pub(super) async fn claim_workspace_lease(
        &self,
        input: &mut SettledDispatchInput,
        supports_parallel: bool,
        workspace_capable: bool,
    ) -> WorkspaceLeaseClaim {
        let Self {
            runtime: ToolCallRuntime {
                session,
                step_context,
                tracker,
                parallel_execution: lock,
                global_gate_holders,
                canonical_workspace_resources,
                ..
            },
            router,
            source,
            timing,
            dispatch_state,
            invocation_cancellation_token,
            ..
        } = self;
        let turn = &step_context.turn;
        let SettledDispatchInput {
            evidence_call,
            command_access,
            workspace_admission_classification,
            native_additions,
            pending_dispatch,
            ..
        } = input;
        let mut command_access = *command_access;
        let delegates_admission = router.delegates_workspace_admission(evidence_call);
        let bypass_outer_gate = delegates_admission || router.is_workspace_independent(evidence_call);
        timing.record_boundary(ToolLifecycleBoundary::ResourceResolutionStart);
        // Delegated calls never consume a repository lease. In particular,
        // do not queue process control behind a blocking Git root probe.
        let resource_key = if bypass_outer_gate {
            None
        } else {
            workspace_resource_key_for_admission(
                workspace_admission_classification,
                canonical_workspace_resources,
                supports_parallel,
                workspace_capable,
                native_workspace_analysis_cwd(step_context, &evidence_call.payload).is_some()
                    || (native_additions.as_ref().is_some_and(|paths| !paths.is_empty())
                        && native_footprint_custody(step_context, &evidence_call.payload)),
            )
            .await
        };
        let additions = if let (Some(root), Some(paths), Some(environment)) = (
            resource_key.as_ref(),
            native_additions.as_ref(),
            step_context.environments.primary(),
        ) {
            if environment.native_cwd().as_path() == turn.config.cwd.as_path()
            {
                crate::scoped_workspace_gate::NativeAdditions::resolve(
                    root,
                    turn.config.cwd.as_path(),
                    paths,
                )
                .await
            } else {
                None
            }
        } else {
            None
        };
        let supports_parallel =
            supports_parallel && (native_additions.is_none() || additions.is_some());
        timing.record_boundary(ToolLifecycleBoundary::ResourceResolutionEnd);
        let passive_poll = is_passive_workspace_poll(router, evidence_call);
        let post_hook_may_run = router.post_tool_use_hook_may_run(&ToolInvocation {
            session: Arc::clone(session),
            step_context: Arc::clone(step_context),
            cancellation_token: invocation_cancellation_token.clone(),
            tracker: Arc::clone(tracker),
            call_id: evidence_call.call_id.clone(),
            tool_name: evidence_call.tool_name.clone(),
            source: source.clone(),
            payload: evidence_call.payload.clone(),
        });
        if post_hook_may_run {
            dispatch_state.note_post_tool_hook();
        }
        let hook_lease = if post_hook_may_run
            && !passive_poll
            && !delegates_admission
        {
            Some(Arc::new(session.services.elicitations.acquire_while_dispatch_clear(
                pending_dispatch,
                || acquire_non_cohort_workspace_gate(
                    Arc::clone(lock).write_owned(),
                    &turn.turn_timing_state,
                    global_gate_holders,
                ),
            ).await))
        } else {
            None
        };
        // A public name alone cannot opt a custom handler into shared execution.
        if !router.semantic_capabilities(&evidence_call.tool_name).native_command {
            command_access = CommandWorkspaceAccess::Unproven;
        }
        let shared_observation = router.permits_shared_workspace_observation(evidence_call);
        let mut workspace_admission = workspace_admission_plan(
            shared_observation,
            workspace_admission_classification,
            resource_key,
            supports_parallel,
            workspace_capable,
        );
        // The shell-aware command analysis is its own proof: a history
        // read observes no worktree file, yet it can overlap readers.
        workspace_admission.shared_resource |= command_access.shares_lease();
        workspace_admission.native_additions = additions;
        // Passive process observations serialize at the handle's interaction lock.
        // Share only with readers; a possible completion hook still needs exclusion.
        // The same shell-aware proof that grants shared known-root
        // admission also joins the unknown-root read cohort, so readers
        // outside a repository no longer take the global exclusive gate
        // one at a time. Writers still exclude them.
        workspace_admission.native_read_cohort = !post_hook_may_run
            && (passive_poll || (codex_code_mode::is_workspace_read_name(&evidence_call.tool_name.name)
            && shared_observation
            && workspace_admission_classification.source_scope_complete
            && !workspace_admission_classification.source_dependencies.is_empty())
            || command_access.shares_lease());
        WorkspaceLeaseClaim {
            admission: workspace_admission,
            hook_lease,
            bypass_outer_gate,
            passive_poll,
            command_access,
        }
    }
}
