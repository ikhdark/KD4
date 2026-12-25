//! Coordinate typed task admission, capsule construction, child startup and handoff.

use super::*;
use crate::agent::control::SpawnAgentOptions;
use crate::agent::control::completion::Acceptance;
use crate::agent::next_thread_spawn_depth;
use codex_tools::builtin_specs::SpawnAgentToolOptions;
use codex_tools::builtin_specs::create_spawn_agent_tool_v2;
use codex_agent_task_store::AgentTaskBindingDraft;
use codex_agent_task_store::AssignmentKind;
use codex_agent_task_store::StoreError;
use codex_agent_task_store::TaskActor;
use codex_agent_task_store::repository_lineage_id;
use codex_git_utils::get_git_repo_root;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::tool_failure::ToolDispatchState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::ToolSpec;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::sync::Arc;

mod admission_metrics;
mod arguments;
mod batch;
mod capsule;
mod dependency_wait;
mod launch;
mod refusals;
mod result;
mod rollback;
pub(in crate::tools::handlers) mod service_tier;
pub(in crate::tools::handlers) mod session_source;
pub(in crate::tools::handlers) mod startup_preflight;
mod worker_instructions;

const SPAWN_TRACE_TARGET: &str = module_path!();

use crate::tools::handlers::multi_agents_v2::spawn::rollback::AdmittedLaunchGuard;
use crate::tools::handlers::multi_agents_v2::spawn::admission_metrics::ReservationOutcome;
use crate::tools::handlers::multi_agents_v2::spawn::admission_metrics::SpawnLifecycle;
use crate::tools::handlers::multi_agents_v2::spawn::admission_metrics::SpawnReservationObservation;
use crate::tools::handlers::multi_agents_v2::spawn::admission_metrics::TypedSpawnReservationMetric;
use launch::await_spawn_or_cancel;
use launch::await_spawn_read_only;
use crate::tools::handlers::multi_agents_v2::spawn::admission_metrics::emit_admission_overlap_metrics;
use crate::tools::handlers::multi_agents_v2::spawn::admission_metrics::emit_admission_rejection_metric;
use launch::spawn_cancelled;
use crate::tools::handlers::multi_agents_v2::spawn::dependency_wait::wait_for_live_spawn_dependency;

use crate::tools::handlers::multi_agents_v2::spawn::worker_instructions::append_worker_instructions;
use capsule::capsule_with_launch_pins;
use capsule::construct_and_attach_task_capsule;
use capsule::model_capsule_payload;
pub(crate) use result::SpawnAgentResult;
use arguments::SpawnAgentArgs;
use refusals::CapsuleCleanup;
use refusals::pre_effect_capability_refusal;
use refusals::pre_effect_settings_refusal;
use refusals::prelaunch_capsule_failure;
use refusals::typed_task_store_error;

#[derive(Default)]
pub(crate) struct Handler {
    options: SpawnAgentToolOptions,
}

impl Handler {
    pub(crate) fn new(options: SpawnAgentToolOptions) -> Self {
        Self { options }
    }
}

impl ToolExecutor<ToolInvocation> for Handler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("spawn_agent")
    }

    fn spec(&self) -> ToolSpec {
        create_spawn_agent_tool_v2(self.options.clone())
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        // V2 admission reserves capacity and identity before asynchronous setup;
        // durable task admission and rollback own their synchronization. Holding
        // the parent tool gate across startup only serializes independent children.
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(batch::dispatch(invocation))
    }
}

async fn handle_spawn_agent(
    invocation: &ToolInvocation,
    args: SpawnAgentArgs,
    index: Option<usize>,
) -> Result<SpawnAgentResult, FunctionCallError> {
    let mut coverage = None;
    let result = spawn_agent_with_coverage(invocation, args, index, &mut coverage).await;
    if let Some(unlaunched) = coverage
        && let Err(error) = unlaunched.refused().await
    {
        tracing::warn!(%error, "failed to settle delegation coverage for an unlaunched spawn");
    }
    result
}

async fn spawn_agent_with_coverage(
    invocation: &ToolInvocation,
    args: SpawnAgentArgs,
    index: Option<usize>,
    coverage: &mut Option<crate::session::PendingDelegation>,
) -> Result<SpawnAgentResult, FunctionCallError> {
    let session = Arc::clone(&invocation.session);
    let step_context = Arc::clone(&invocation.step_context);
    let cancellation_token = invocation.cancellation_token.clone();
    let turn = Arc::clone(&step_context.turn);
    // Timing joins to the outer tool call. Plan rows, rollback and activity
    // need distinct, stable dispatch identities even when one sibling fails.
    let call_id = &invocation.call_id;
    let dispatch_id = index.map_or_else(|| call_id.clone(), |i| format!("{call_id}:spawn:{i}"));
    // Reject the canonical lexical domain before configuration, environment
    // observation or task-store startup can run.
    AgentPath::root()
        .join(&args.task_name)
        .map_err(|error| pre_effect_refusal("spawn_agent_task_name", error))?;
    args.validate_generic()?;
    if turn.session_source.is_non_root_agent() {
        return Err(pre_effect_capability_refusal(
            "agent_control/spawn: only the root actor may admit a new worker",
        ));
    }
    // Both admission stages validate the same scope-derived contract.
    let assignment_kind = args.assignment.kind();
    let session_source = turn.session_source.clone();
    let child_depth = next_thread_spawn_depth(&session_source);
    let mut config = build_agent_spawn_config_for_step(&step_context)?;
    // Durable assignment admission is host-only. Resolve the same step
    // authority used by native tools before touching the local task store.
    let primary = crate::tools::handlers::wait_for_observed_tool_environment(
        &step_context.environments,
        &cancellation_token,
    )
    .await?
    // `None` means no local environment was ready or starting.
    .ok_or_else(|| {
        pre_effect_capability_refusal(
            "agent_control/spawn: durable assignments require a selected local environment",
        )
    })?;
    if cancellation_token.is_cancelled() {
        return Err(spawn_cancelled());
    }
    let admission_cwd = primary.native_cwd().clone();
    let admission_cwd = if let Some(cwd) = args.cwd.as_deref() {
        let selected = tokio::fs::canonicalize(cwd).await.map_err(|error| {
            pre_effect_refusal("spawn_agent_cwd", format!("agent_control/spawn: cannot resolve cwd {cwd}: {error}"))
        })?;
        if !tokio::fs::metadata(&selected).await.is_ok_and(|metadata| metadata.is_dir()) {
            return Err(pre_effect_refusal("spawn_agent_cwd", "agent_control/spawn: cwd must be an existing local directory",
            ));
        }
        if !config.permissions.file_system_sandbox_policy()
            .can_read_path_with_cwd(&selected, admission_cwd.as_path())
        {
            return Err(pre_effect_refusal("spawn_agent_cwd", "agent_control/spawn: selected cwd is outside inherited read permissions",
            ));
        }
        // Changing a task's location is not a permission grant. Pin any implicit
        // project root to the parent's directory before changing the child cwd.
        if config.permissions.workspace_roots().is_empty() {
            config.permissions.set_workspace_roots(vec![admission_cwd.clone()]);
        }
        if config.workspace_roots.is_empty() {
            config.workspace_roots = config.permissions.workspace_roots().to_vec();
        }
        AbsolutePathBuf::from_absolute_path(selected)
            .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?
    } else {
        admission_cwd
    };
    // Durable admission normalizes the assignment again, but only after capacity
    // reservation and task-store work. Run the same read-only normalization
    // against the same repository root first so a correctable contract or scope
    // refusal can report that nothing started. The durable root session id is
    // known only after store startup; normalization checks only that it is
    // non-empty, so this probe uses the caller's session id. Other outcomes,
    // including an unresolvable repository identity, keep the staged path.
    {
        let cwd = admission_cwd.to_path_buf();
        let draft = args.assignment
            .clone()
            .into_draft(session.thread_id.to_string(), assignment_kind);
        let stop = cancellation_token.clone();
        let refusal = await_spawn_read_only(&session, &cancellation_token, move || {
            let repo_root = get_git_repo_root(&cwd).unwrap_or(cwd);
            if stop.is_cancelled()
                || repository_lineage_id(&repo_root).is_err()
                || stop.is_cancelled()
            {
                return None;
            }
            match draft.normalize(&repo_root) {
                Err(error @ (StoreError::InvalidAssignment(_) | StoreError::InvalidScope(_))) => {
                    Some(error)
                }
                _ => None,
            }
        })
        .await?
        .unwrap_or(None);
        if let Some(error) = refusal {
            // Keep the admission rejection count the staged path recorded for
            // this refusal; no reservation was attempted, so no lifecycle count.
            emit_admission_rejection_metric(&turn.session_telemetry);
            let kind = if matches!(error, StoreError::InvalidScope(_)) {
                "spawn_agent_scope"
            } else {
                "spawn_agent_assignment"
            };
            return Err(pre_effect_refusal(kind, format!("agent_control/spawn: {error}")));
        }
    }
    apply_spawn_agent_service_tier(
        &session,
        &mut config,
        args.assignment.write_scope.is_empty(),
        args.service_tier.as_deref(),
    )
    .await
    .map_err(pre_effect_settings_refusal)?;
    config.cwd = admission_cwd.clone();
    worker_startup_preflight(&session, &turn, &config, &primary, &cancellation_token)
        .await
        .map_err(pre_effect_settings_refusal)?;

    if !turn.session_source.is_non_root_agent()
        && let [dependency] = args.assignment.dependencies.as_slice()
    {
        wait_for_live_spawn_dependency(&session, &admission_cwd, *dependency, &cancellation_token).await?;
    }

    let spawn_source = thread_spawn_source(
        session.thread_id,
        &turn.session_source,
        child_depth,
        Some(args.task_name.clone()),
    )?;
    let new_agent_path = spawn_source.get_agent_path().ok_or_else(|| {
        FunctionCallError::RespondToModel(
            "spawned agent is missing a canonical task name".to_string(),
        )
    })?;

    let mut retained = session
        .retain_delegation_coverage(&turn, &dispatch_id)
        .await
        .map_err(|error| {
            FunctionCallError::RespondToModel(format!(
                "agent_control/spawn: parent coverage could not be retained; no worker was started: {error}"
            ))
        })?;
    let coverage_id = std::mem::take(&mut retained.id);
    *coverage = Some(retained);

    // Reject known execution saturation, then reserve registry identity and V2
    // residency before durable assignment preparation. Acquire the execution
    // permit only when the prepared runtime is about to receive initial input.
    SpawnLifecycle::Attempted.record(&turn.session_telemetry, assignment_kind);
    let reservation = {
        let mut observation = SpawnReservationObservation::new(&turn, call_id);
        let result = session
            .services
            .agent_control
            .prepare_typed_spawn(spawn_source.clone(), Some(session.thread_id))
            .await;
        observation.outcome = if result.is_ok() {
            ReservationOutcome::Reserved
        } else {
            ReservationOutcome::Rejected
        };
        result
    };
    let prepared_typed_spawn = match reservation {
        Ok(prepared) => {
            SpawnLifecycle::Reserved.record(&turn.session_telemetry, assignment_kind);
            prepared
        }
        Err(error) => {
            SpawnLifecycle::ReservationRejected.record(&turn.session_telemetry, assignment_kind);
            let capacity_refused = matches!(&error, CodexErr::AgentLimitReached { .. });
            let error = match collab_spawn_error(error) {
                FunctionCallError::RespondToModel(message) if capacity_refused => {
                    // Reservation can perform residency housekeeping, but it
                    // precedes assignment admission. Fresh admission after a
                    // capacity change cannot repeat a previously admitted child.
                    let mut failure = ToolFailure::new(ToolFailureCode::Failed, message)
                        .with_completed_execution();
                    failure.dispatch_state = Some(ToolDispatchState::NotAdmitted);
                    failure.safe_next_actions = vec![
                        "No assignment or child was admitted. Continue independent work or wait for a real capacity change before requesting fresh admission; existing checks still apply.".to_string(),
                    ];
                    FunctionCallError::structured(failure)
                }
                other => other,
            };
            return Err(error);
        }
    };
    let mut typed_reservation_metric = TypedSpawnReservationMetric::new(
        turn.session_telemetry.clone(),
        assignment_kind,
    );
    let consumed_typed_spawn;
    let mut admitted_launch_guard;
    let overlap_warnings;
    let typed_task = {
        let coordinator = session.services.agent_control.task_coordinator();
        let store = coordinator.store().ok_or_else(|| {
            FunctionCallError::RespondToModel(
                "agent_control/spawn: durable typed assignment store became unavailable".to_string(),
            )
        })?;
        let root_session_id = coordinator.root_session_id().ok_or_else(|| {
            FunctionCallError::RespondToModel(
                "agent_control/spawn: durable typed assignments require persistent local session state"
                    .to_string(),
            )
        })?;
        session
            .services
            .agent_control
            .reconcile_live_typed_actor_heartbeats()
            .await
            .map_err(typed_task_store_error)?;
        // Resolve again at the durable stage rather than reusing the advisory
        // probe's root.
        let cwd = admission_cwd.to_path_buf();
        let repo_root = await_spawn_read_only(&session, &cancellation_token, move || {
            get_git_repo_root(&cwd).unwrap_or(cwd)
        })
        .await?
        .map_err(|error| {
            FunctionCallError::RespondToModel(format!(
                "agent_control/spawn: repository root discovery failed: {error}"
            ))
        })?;
        let relevant_handles = args.assignment.relevant_handles.clone();
        let draft = args.assignment.into_draft(root_session_id, assignment_kind);
        if cancellation_token.is_cancelled() {
            return Err(spawn_cancelled());
        }
        consumed_typed_spawn = match session
            .services
            .agent_control
            .consume_prepared_typed_spawn(
                prepared_typed_spawn,
                &spawn_source,
                Some(session.thread_id),
            )
        {
            Ok(consumed) => consumed,
            Err(error) => {
                return Err(collab_spawn_error(error));
            }
        };
        let (admitted, launch_lease) = match coordinator
            .create_admitted_assignment(
                &repo_root,
                draft,
                new_agent_path.to_string(),
                args.task_name.clone(),
            )
            .await
        {
            Ok(task) => task,
            Err(error) => {
                emit_admission_rejection_metric(&turn.session_telemetry);
                if matches!(&error, StoreError::DependencyBlocked { .. }) {
                    let mut failure = codex_protocol::tool_failure::ToolFailure::new(
                        codex_protocol::tool_failure::ToolFailureCode::Failed,
                        format!("agent_control/spawn: {}", task_store_error_detail("spawn_agent", error)),
                    )
                    .with_completed_execution();
                    failure.dispatch_state = Some(
                        codex_protocol::tool_failure::ToolDispatchState::NotAdmitted,
                    );
                    failure.safe_next_actions = vec![
                        "No downstream assignment or child was admitted. Reconcile the prerequisite's current accepted receipt before requesting fresh admission; existing permissions and admission checks still apply. Store initialization or residency housekeeping may have occurred."
                            .to_string(),
                    ];
                    return Err(FunctionCallError::structured(failure));
                }
                return Err(typed_task_store_error(error));
            }
        };
        emit_admission_overlap_metrics(&turn.session_telemetry, &admitted.overlaps);
        overlap_warnings = admitted.overlaps.warnings;
        let assignment = admitted.assignment;
        let attempt = admitted.attempt;
        admitted_launch_guard = AdmittedLaunchGuard {
            session: Arc::clone(&session),
            telemetry: turn.session_telemetry.clone(),
            assignment_id: assignment.assignment_id,
            attempt_id: attempt.attempt_id,
            launch_lease: Some(launch_lease),
        };
        let canonical_capsule = match construct_and_attach_task_capsule(
            store.as_ref(),
            &repo_root,
            &assignment,
            &attempt,
            relevant_handles,
        )
        .await
        {
            Ok(payload) => payload,
            Err(error) => {
                let assignment_abandoned = match coordinator
                    .abandon_agent_task_checked(
                        TaskActor::RootSession(assignment.root_session_id.clone()),
                        assignment.assignment_id,
                        Some(attempt.attempt_id),
                        format!("TaskCapsule construction failed before launch: {error}"),
                    )
                    .await
                {
                    Ok(_) => true,
                    Err(rollback_error) => {
                        tracing::warn!(
                            assignment_id = %assignment.assignment_id,
                            %rollback_error,
                            "failed to abandon typed assignment after TaskCapsule failure"
                        );
                        false
                    }
                };
                let cleanup = if assignment_abandoned {
                    match coordinator
                        .remove_agent_task_binding(assignment.assignment_id, attempt.attempt_id)
                        .await
                    {
                        Ok(true) => CapsuleCleanup::Removed,
                        Ok(false) => CapsuleCleanup::AlreadyAbsent,
                        Err(cleanup_error) => {
                            tracing::warn!(
                                assignment_id = %assignment.assignment_id,
                                %cleanup_error,
                                "failed to remove binding after TaskCapsule failure"
                            );
                            CapsuleCleanup::BindingUnconfirmed
                        }
                    }
                } else {
                    CapsuleCleanup::AbandonmentUnconfirmed
                };
                coordinator
                    .maybe_emit_terminal_metrics(assignment.assignment_id, &turn.session_telemetry)
                    .await;
                // Keep rollback armed only when settlement still needs recovery.
                if matches!(cleanup, CapsuleCleanup::Removed | CapsuleCleanup::AlreadyAbsent) {
                    drop(admitted_launch_guard.launch_lease.take());
                }
                return Err(prelaunch_capsule_failure(
                    error,
                    assignment.assignment_id,
                    attempt.attempt_id,
                    cleanup,
                ));
            }
        };
        let launch_payload = capsule_with_launch_pins(&canonical_capsule, &admitted.dependency_admissions)
            .unwrap_or_else(|| model_capsule_payload(canonical_capsule));
        (assignment, attempt, launch_payload)
    };
    append_worker_instructions(
        config.developer_instructions.get_or_insert_default(),
        &typed_task.0,
        &typed_task.1,
    );
    let options = SpawnAgentOptions {
        parent_turn_id: Some(turn.sub_id.clone()),
        captured_environments: Some(step_context.environments.clone()),
    };
    let binding = AgentTaskBindingDraft {
        assignment_id: typed_task.0.assignment_id,
        attempt_id: typed_task.1.attempt_id,
        agent_path: new_agent_path.to_string(),
        task_name: args.task_name.clone(),
        thread_id: None,
    };
    let mut effective_capabilities = JsonValue::Null;
    let spawned_agent = async {
        // Recheck after workspace/capsule preparation, through the same selected
        // backend. Errors enter the normal admitted-launch cleanup below.
        let launch_environment = crate::tools::handlers::wait_for_observed_tool_environment(
            &step_context.environments,
            &cancellation_token,
        )
        .await
        .map_err(|error| CodexErr::InvalidRequest(error.to_string()))?
        .ok_or_else(|| {
            CodexErr::InvalidRequest("worker launch environment disappeared".into())
        })?;
        effective_capabilities =
            worker_startup_preflight(&session, &turn, &config, &launch_environment, &cancellation_token)
                .await
                .map_err(|error| CodexErr::InvalidRequest(error.to_string()))?;
        coverage.as_ref().ok_or_else(|| CodexErr::Fatal("missing retained dispatch".into()))?
            .bind_spawn(binding.assignment_id).await
            .map_err(|error| CodexErr::InvalidRequest(format!("cannot persist spawn coverage: {error}")))?;
        await_spawn_or_cancel(
            &cancellation_token,
            Box::pin(
                session
                    .services
                    .agent_control
                    .spawn_agent_with_prepared_typed_task_capsule(
                        config,
                        typed_task.2,
                        binding,
                        options,
                        consumed_typed_spawn,
                        coverage.take().ok_or_else(|| CodexErr::Fatal("missing retained dispatch".into()))?,
                    ),
            ),
        )
        .await
    }
    .await;
    let spawned_agent = match spawned_agent {
        Ok(spawned_agent) => spawned_agent,
        Err(failure) => {
            let assignment_id = typed_task.0.assignment_id;
            let attempt_id = typed_task.1.attempt_id;
            let control = session.services.agent_control.clone();
            let child_thread_id = control.task_coordinator().binding_for_assignment(assignment_id)
                .filter(|binding| binding.attempt_id == attempt_id)
                .and_then(|binding| binding.thread_id)
                .and_then(|id| ThreadId::from_string(&id).ok());
            let error = failure.into_error();
            let telemetry = turn.session_telemetry.clone();
            let failure_reason = error.to_string();
            let cleanup = async move {
                // The tracked cleanup now owns the launch fence. A dropped caller must
                // not start a second rollback alongside it.
                let mut launch = admitted_launch_guard;
                if let Some(child_thread_id) = child_thread_id
                    && let Err(error) = control.wait_for_agent_termination(child_thread_id).await
                {
                    tracing::warn!(%child_thread_id, %error, "could not observe failed spawned child termination");
                    return;
                }
                {
                    let coordinator = control.task_coordinator();
                    if coordinator.store().is_some() {
                        if let Err(rollback_error) = coordinator
                            .abandon_agent_task_checked(
                                TaskActor::RootSession(control.session_id().to_string()),
                                assignment_id,
                                Some(attempt_id),
                                format!(
                                    "spawn failed before the typed agent was returned: {failure_reason}"
                                ),
                            )
                            .await
                        {
                            tracing::warn!(
                                assignment_id = %assignment_id,
                                %rollback_error,
                                "failed to abandon typed assignment after spawn failure"
                            );
                        }
                        // The child may have sealed its own terminal receipt during shutdown.
                        // Removal checks terminal state independently of explicit abandonment.
                        if let Err(cleanup_error) =
                            coordinator.remove_agent_task_binding(assignment_id, attempt_id).await
                        {
                            tracing::warn!(
                                assignment_id = %assignment_id,
                                %cleanup_error,
                                "failed to remove typed task binding after spawn failure"
                            );
                        } else {
                            // Terminal state and binding cleanup were confirmed. Keep the
                            // guard armed on errors for its normal recovery path.
                            drop(launch.launch_lease.take());
                        }
                        coordinator
                            .maybe_emit_terminal_metrics(assignment_id, &telemetry)
                            .await;
                    }
                }
            };
            if child_thread_id.is_some() {
                // Dropping the spawn future queues rollback. Its child can still report
                // usage until shutdown completes, so keep binding and metrics alive.
                // Preserve the runtime's commit barrier. If its bounded cancellation
                // supervisor drops this waiter, the tracked cleanup still owns the work.
                if let Err(error) = session.terminal_tasks.spawn(cleanup).await {
                    tracing::warn!(%error, "failed spawned child finalization task failed");
                }
            } else {
                cleanup.await;
            }
            let error = collab_spawn_error(error);
            if index.is_some() {
                let mut failure = error.failure();
                failure.details = Some(serde_json::json!({
                    "stage": "launch",
                    "assignment_id": assignment_id,
                    "attempt_id": attempt_id,
                    "coverage_id": coverage_id,
                }));
                return Err(FunctionCallError::structured(failure));
            }
            return Err(error);
        }
    };
    drop(admitted_launch_guard.launch_lease.take());
    drop(admitted_launch_guard);

    typed_reservation_metric.mark_retained();
    let new_thread_id = spawned_agent.thread_id;
    if turn.turn_timing_state.runtime_async_observations_enabled() {
        turn.turn_timing_state.observe_runtime_queued("agent_spawned", call_id, serde_json::json!({
            "parent_thread_id":session.thread_id, "parent_turn_id":turn.sub_id,
            "child_thread_id":new_thread_id, "assignment_id":typed_task.0.assignment_id.to_string(),
            "agent_path":new_agent_path.to_string()}));
    }
    // Publish the parent coverage link before optional metadata can suspend.
    session.record_delegation_dispatch(&turn, &dispatch_id, &coverage_id, typed_task.0.assignment_id);
    if assignment_kind == AssignmentKind::ScopedWrite {
        crate::session::candidate_review::track(&turn, typed_task.0.assignment_id, typed_task.1.attempt_id);
    }
    let agent_snapshot = session
        .services
        .agent_control
        .get_agent_config_snapshot(new_thread_id)
        .await;
    let nickname = agent_snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.session_source.get_nickname())
        .or(spawned_agent.metadata.agent_nickname);
    emit_sub_agent_activity(
        &session,
        &turn,
        SubAgentActivityItem {
            id: dispatch_id,
            agent_thread_id: new_thread_id,
            agent_path: new_agent_path.clone(),
            kind: SubAgentActivityKind::Started,
        },
    )
    .await;
    turn.session_telemetry.counter(
        "codex.multi_agent.spawn",
        /*inc*/ 1,
        &[("assignment_kind", assignment_kind.as_str()), ("version", "v2")],
    );
    let task_name = String::from(new_agent_path);
    let assignment_id = typed_task.0.assignment_id.to_string();
    let attempt_id = typed_task.1.attempt_id.to_string();
    let integration_plan = typed_task.0.integration_plan;
    effective_capabilities["task_contract"] = serde_json::json!({
        "typed_prohibitions": typed_task.0.prohibited_changes.len(),
        "acceptance": Acceptance::UnverifiedUntilEvidenceAssessed,
        "source_identity": "see_saved_task_capsule",
    });

    let hide_agent_metadata = turn.config.multi_agent_v2.hide_spawn_agent_metadata;
    Ok(SpawnAgentResult {
        effective_capabilities,
        task_name,
        nickname: (!hide_agent_metadata).then_some(nickname),
        assignment_id,
        attempt_id,
        integration_plan,
        overlap_warnings,
        coverage_id,
    })
}

impl CoreToolRuntime for Handler {
    // Namespace wrappers forward hook identity. A batch never has a
    // single-worker hook payload, even if configuration changes in flight.
    fn pre_tool_use_hook_name(
        &self,
        _tool_name: &ToolName,
        payload: &ToolPayload,
    ) -> Option<crate::tools::hook_names::HookToolName> {
        batch::single_hook_name(payload)
    }

    fn post_tool_use_hook_name(
        &self,
        invocation: &ToolInvocation,
    ) -> Option<crate::tools::hook_names::HookToolName> {
        batch::single_hook_name(&invocation.payload)
    }


    fn waits_for_runtime_cancellation(&self) -> bool {
        true
    }

    fn cancellation_requires_commit_barrier(&self) -> bool {
        true
    }

    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }
}
