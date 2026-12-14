use super::*;
use crate::agent::control::SpawnAgentOptions;
use crate::agent::next_thread_spawn_depth;
use crate::agent::task_metrics::assignment_kind_label;
use crate::context::ContextualUserFragment;
use crate::context::TaskCapsuleFragment;
use crate::tools::handlers::multi_agents_spec::SpawnAgentToolOptions;
use crate::tools::handlers::multi_agents_spec::create_spawn_agent_tool_v2;
use codex_agent_task_store::AcceptanceCriterion;
use codex_agent_task_store::AgentTaskBindingDraft;
use codex_agent_task_store::Assignment;
use codex_agent_task_store::AssignmentDraft;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AssignmentKind;
use codex_agent_task_store::AssignmentRelation;
use codex_agent_task_store::Attempt;
use codex_agent_task_store::AttemptState;
use codex_agent_task_store::IntegrationPlan;
use codex_agent_task_store::DependencyAdmission;
use codex_agent_task_store::LocalAgentTaskStore;
use codex_agent_task_store::RelationKind;
use codex_agent_task_store::RelevantHandle;
use codex_agent_task_store::RepoScope;
use codex_agent_task_store::StoreError;
use codex_agent_task_store::TaskActor;
use codex_agent_task_store::TaskCapsuleHandle;
use codex_agent_task_store::TaskCapsuleV1;
use codex_agent_task_store::normalize_repo_path;
use codex_agent_task_store::repository_lineage_id;
use codex_agent_task_store::repository_workspace_id;
use codex_agent_task_store::repo_path_identity_keys;
use codex_context_fragments::ModelContextBudget;
use codex_git_utils::get_git_repo_root;
use codex_otel::SessionTelemetry;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::tool_failure::ToolDispatchState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::ToolSpec;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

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
        Box::pin(async move { handle_spawn_agent(invocation).await.map(boxed_tool_output) })
    }
}

struct AdmittedLaunchGuard {
    session: Arc<crate::session::session::Session>,
    telemetry: SessionTelemetry,
    assignment_id: AssignmentId,
    attempt_id: codex_agent_task_store::AttemptId,
    launch_lease: Option<crate::agent::task_coordinator::TaskLaunchLease>,
}

impl Drop for AdmittedLaunchGuard {
    fn drop(&mut self) {
        let Some(launch_lease) = self.launch_lease.take() else {
            return;
        };
        let session = Arc::clone(&self.session);
        let assignment_id = self.assignment_id;
        let attempt_id = self.attempt_id;
        let telemetry = self.telemetry.clone();
        self.session.terminal_tasks.spawn(async move {
            // Keep the attempt fenced until rollback has settled or ownership is lost.
            let _launch_lease = launch_lease;
            let control = &session.services.agent_control;
            let coordinator = control.task_coordinator();
            if let Some(binding) = coordinator.binding_for_assignment(assignment_id)
                && binding.attempt_id == attempt_id
                && let Some(thread) = binding
                    .thread_id
                    .as_deref()
                    .and_then(|id| ThreadId::from_string(id).ok())
            {
                // The existing runtime construction guard owns shutdown. Do not
                // erase a binding while its original worker can still report.
                if control.wait_for_agent_termination(thread).await.is_err() {
                    return;
                }
            }
            if let (Some(store), Ok(actor)) = (coordinator.store(), coordinator.root_actor()) {
                if let Err(error) = store
                    .abandon_agent_task_checked(
                        actor,
                        assignment_id,
                        Some(attempt_id),
                        "spawn observer ended before launch committed; no work was replayed".into(),
                    )
                    .await
                {
                    tracing::warn!(%error, %assignment_id, "failed to settle cancelled agent launch");
                }
                if let Err(error) = coordinator.remove_agent_task_binding(assignment_id, attempt_id).await {
                    tracing::warn!(%error, %assignment_id, "failed to remove cancelled agent launch binding");
                }
                coordinator
                    .maybe_emit_terminal_metrics(assignment_id, &telemetry)
                    .await;
            }
        });
    }
}

// Park only an already authorized request, before reserving a slot or
// creating an assignment. No deferred job survives its caller.
const LIVE_SPAWN_DEPENDENCY_WAIT: Duration = Duration::from_secs(3);

async fn wait_for_live_spawn_dependency(
    session: &crate::session::session::Session,
    cwd: &AbsolutePathBuf,
    dependency: AssignmentId,
    cancellation: &CancellationToken,
) -> Result<(), FunctionCallError> {
    let control = &session.services.agent_control;
    let coordinator = control.task_coordinator();
    let (Some(store), Some(root), Some(binding)) = (
        coordinator.store(),
        coordinator.root_session_id(),
        coordinator.binding_for_assignment(dependency),
    ) else {
        return Ok(());
    };
    let Some(thread) = binding.thread_id.as_deref().and_then(|id| ThreadId::from_string(id).ok()) else {
        return Ok(());
    };
    let cwd = cwd.to_path_buf();
    let ready = async {
        let workspace = AbortOnDropHandle::new(session.terminal_tasks.spawn_blocking(move || {
            let repo = get_git_repo_root(&cwd).unwrap_or(cwd);
            repository_workspace_id(&repo)
        }))
        .await
        .ok()?
        .ok()?;
        // Subscribe from a cursor observed before reading the attempt. A receipt
        // committed between the read and subscription is therefore not missed.
        let mut cursor = store.current_wake_cursor(&root).await.ok()?;
        let task = coordinator.get_agent_task_authorization(dependency).await.ok()?;
        if workspace != task.assignment.workspace_id
            || task.current_attempt.state != AttemptState::Active
            || task.current_attempt.attempt_id != binding.attempt_id
        {
            return Some(());
        }
        let mut status = control.subscribe_status(thread).await.ok()?;
        if matches!(*status.borrow(), AgentStatus::Interrupted | AgentStatus::Shutdown | AgentStatus::NotFound) {
            return Some(());
        }
        loop {
            let wake = tokio::select! {
                read = store.wait_for_wake_events(root.clone(), cursor) => read.ok()?,
                _ = status.wait_for(|status| matches!(
                    status, AgentStatus::Interrupted | AgentStatus::Shutdown | AgentStatus::NotFound
                )) => return Some(()),
            };
            let current = coordinator.get_agent_task_authorization(dependency).await.ok()?;
            if current.current_attempt.state != AttemptState::Active
                || current.current_attempt.attempt_id != binding.attempt_id
            {
                return Some(());
            }
            if wake.latest_event_id == cursor {
                break;
            }
            cursor = wake.latest_event_id;
        }
        Some(())
    };
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(FunctionCallError::RespondToModel(
            "spawn_agent cancelled".to_string(),
        )),
        // Every outcome flows through the existing admission oracle. A watch,
        // timeout or terminal state alone is never permission to launch.
        _ = tokio::time::timeout(LIVE_SPAWN_DEPENDENCY_WAIT, ready) => Ok(()),
    }
}

/// What a spawn call left behind for its caller to settle on failure.
#[derive(Default)]
struct SpawnCoverage {
    retained: bool,
    child_started: bool,
}

async fn handle_spawn_agent(
    invocation: ToolInvocation,
) -> Result<SpawnAgentResult, FunctionCallError> {
    let session = Arc::clone(&invocation.session);
    let turn = Arc::clone(&invocation.step_context.turn);
    let call_id = invocation.call_id.clone();
    let mut coverage = SpawnCoverage::default();
    let result = spawn_agent_with_coverage(invocation, &mut coverage).await;
    // The row opened before admission says the parent owns work left by this
    // dispatch. A dispatch that never started a child left none, and the open
    // row later held the final answer for bookkeeping in the audited sessions.
    if result.is_err() && coverage.retained && !coverage.child_started
        && let Err(error) = session.settle_unlaunched_delegation_coverage(&turn, &call_id).await
    {
        tracing::warn!(%error, "failed to settle delegation coverage for an unlaunched spawn");
    }
    result
}

async fn spawn_agent_with_coverage(
    invocation: ToolInvocation,
    coverage: &mut SpawnCoverage,
) -> Result<SpawnAgentResult, FunctionCallError> {
    let ToolInvocation {
        session,
        step_context,
        payload,
        call_id,
        cancellation_token,
        ..
    } = invocation;
    let turn = Arc::clone(&step_context.turn);
    let arguments = function_arguments(payload)?;
    let args: SpawnAgentArgs = parse_arguments(&arguments)?;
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
    // The operation follows from the deliverable, scope and relation. Both
    // admission stages validate the same derived contract against the store.
    let assignment_kind = args.assignment.kind();
    let independent_review = args.independent_review || assignment_kind == AssignmentKind::Review;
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
        return Err(FunctionCallError::RespondToModel(
            "spawn_agent cancelled".to_string(),
        ));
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
            .into_draft(session.thread_id.to_string(), assignment_kind, independent_review);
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

    let coverage_id = session
        .retain_delegation_coverage(&turn, &call_id)
        .await
        .map_err(|error| {
            FunctionCallError::RespondToModel(format!(
                "agent_control/spawn: parent coverage could not be retained; no worker was started: {error}"
            ))
        })?;
    coverage.retained = coverage_id.is_some();

    // Reject known execution saturation, then reserve registry identity and V2
    // residency before durable assignment preparation. Acquire the execution
    // permit only when the prepared runtime is about to receive initial input.
    let kind_label = assignment_kind_label(assignment_kind);
    turn.session_telemetry.counter(
        "codex.multi_agent.typed_spawn_lifecycle",
        1,
        &[("outcome", "attempted"), ("assignment_kind", kind_label)],
    );
    let reservation = {
        let mut observation = SpawnReservationObservation::new(&turn, &call_id);
        let result = session
            .services
            .agent_control
            .prepare_typed_spawn(spawn_source.clone(), Some(session.thread_id))
            .await;
        observation.outcome = if result.is_ok() { "reserved" } else { "rejected" };
        result
    };
    let prepared_typed_spawn = match reservation {
        Ok(prepared) => {
            turn.session_telemetry.counter(
                "codex.multi_agent.typed_spawn_lifecycle",
                1,
                &[("outcome", "reserved"), ("assignment_kind", kind_label)],
            );
            prepared
        }
        Err(error) => {
            turn.session_telemetry.counter(
                "codex.multi_agent.typed_spawn_lifecycle",
                1,
                &[
                    ("outcome", "reservation_rejected"),
                    ("assignment_kind", kind_label),
                ],
            );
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
        kind_label,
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
        let draft = args.assignment.into_draft(root_session_id, assignment_kind, independent_review);
        if cancellation_token.is_cancelled() {
            return Err(FunctionCallError::RespondToModel(
                "spawn_agent cancelled".to_string(),
            ));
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
                let assignment_abandoned = match store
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
                let binding_cleanup = if assignment_abandoned {
                    match coordinator
                        .remove_agent_task_binding(assignment.assignment_id, attempt.attempt_id)
                        .await
                    {
                        Ok(true) => "removed",
                        Ok(false) => "already_absent",
                        Err(cleanup_error) => {
                            tracing::warn!(
                                assignment_id = %assignment.assignment_id,
                                %cleanup_error,
                                "failed to remove binding after TaskCapsule failure"
                            );
                            "unconfirmed"
                        }
                    }
                } else {
                    "unconfirmed"
                };
                coordinator
                    .maybe_emit_terminal_metrics(assignment.assignment_id, &turn.session_telemetry)
                    .await;
                // Keep rollback armed only when settlement still needs recovery.
                if binding_cleanup != "unconfirmed" {
                    drop(admitted_launch_guard.launch_lease.take());
                }
                return Err(prelaunch_capsule_failure(
                    error,
                    assignment.assignment_id,
                    attempt.attempt_id,
                    assignment_abandoned,
                    binding_cleanup,
                ));
            }
        };
        let launch_payload = capsule_with_launch_pins(&canonical_capsule, &admitted.dependency_admissions)
            .unwrap_or_else(|| model_capsule_payload(canonical_capsule));
        (assignment, attempt, launch_payload)
    };
    // Keep receipt instructions in child configuration, not the canonical capsule.
    let instructions = config.developer_instructions.get_or_insert_default();
    if !instructions.is_empty() {
        instructions.push_str("\n\n");
    }
    let assignment = &typed_task.0;
    instructions.push_str(TYPED_RECEIPT_LIFECYCLE);
    instructions.push_str(typed_assignment_guidance(assignment));
    if assignment.write_scope.is_empty() {
        instructions.push_str(TYPED_READ_ONLY);
    } else {
        instructions.push_str(TYPED_WRITABLE_VALIDATION);
    }
    if assignment.relation.is_some() {
        instructions.push_str(TYPED_RELATION_HANDOFF);
    }
    if !assignment.dependencies.is_empty() {
        instructions.push_str(TYPED_DEPENDENCY_RECEIPTS);
    }
    instructions.push_str(&typed_receipt_arguments(assignment, &typed_task.1));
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
                    ),
            ),
        )
        .await
    }
    .await;
    let spawned_agent = match spawned_agent {
        Ok(spawned_agent) => spawned_agent,
        Err(error) => {
            let assignment_id = typed_task.0.assignment_id;
            let attempt_id = typed_task.1.attempt_id;
            let control = session.services.agent_control.clone();
            let child_thread_id = control.task_coordinator().binding_for_assignment(assignment_id)
                .filter(|binding| binding.attempt_id == attempt_id)
                .and_then(|binding| binding.thread_id)
                .and_then(|id| ThreadId::from_string(&id).ok());
            coverage.child_started = child_thread_id.is_some();
            let telemetry = turn.session_telemetry.clone();
            let failure_reason = error.to_string();
            let cleanup = async move {
                if let Some(child_thread_id) = child_thread_id
                    && let Err(error) = control.wait_for_agent_termination(child_thread_id).await
                {
                    tracing::warn!(%child_thread_id, %error, "could not observe failed spawned child termination");
                    return;
                }
                {
                    let coordinator = control.task_coordinator();
                    if let Some(store) = coordinator.store() {
                        if let Err(rollback_error) = store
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
            return Err(collab_spawn_error(error));
        }
    };
    drop(admitted_launch_guard.launch_lease.take());
    drop(admitted_launch_guard);

    typed_reservation_metric.mark_retained();
    let new_thread_id = spawned_agent.thread_id;
    if turn.turn_timing_state.runtime_async_observations_enabled() {
        turn.turn_timing_state.observe_runtime_queued("agent_spawned", &call_id, serde_json::json!({
            "parent_thread_id":session.thread_id, "parent_turn_id":turn.sub_id,
            "child_thread_id":new_thread_id, "assignment_id":typed_task.0.assignment_id.to_string(),
            "agent_path":new_agent_path.to_string()}));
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
    if let Some(coverage_id) = coverage_id.as_deref() {
        session.record_delegation_dispatch(&turn, &call_id, coverage_id, typed_task.0.assignment_id);
    }
    emit_sub_agent_activity(
        &session,
        &turn,
        SubAgentActivityItem {
            id: call_id,
            agent_thread_id: new_thread_id,
            agent_path: new_agent_path.clone(),
            kind: SubAgentActivityKind::Started,
        },
    )
    .await;
    turn.session_telemetry.counter(
        "codex.multi_agent.spawn",
        /*inc*/ 1,
        &[("assignment_kind", kind_label), ("version", "v2")],
    );
    let task_name = String::from(new_agent_path);
    let assignment_id = typed_task.0.assignment_id.to_string();
    let attempt_id = typed_task.1.attempt_id.to_string();
    let integration_plan = typed_task.0.integration_plan;
    effective_capabilities["task_contract"] = serde_json::json!({
        "typed_prohibitions": typed_task.0.prohibited_changes.len(),
        "acceptance": "unverified_until_evidence_assessed",
        "source_identity": "see_saved_task_capsule",
    });

    let hide_agent_metadata = turn.config.multi_agent_v2.hide_spawn_agent_metadata;
    if hide_agent_metadata {
        Ok(SpawnAgentResult::HiddenMetadata {
            effective_capabilities,
            task_name,
            assignment_id,
            attempt_id,
            integration_plan,
            overlap_warnings,
            coverage_id,
        })
    } else {
        Ok(SpawnAgentResult::WithNickname {
            effective_capabilities,
            task_name,
            nickname,
            assignment_id,
            attempt_id,
            integration_plan,
            overlap_warnings,
            coverage_id,
        })
    }
}

struct TypedSpawnReservationMetric {
    session_telemetry: SessionTelemetry,
    kind_label: &'static str,
    retained: bool,
}

struct SpawnReservationObservation<'a> {
    turn: &'a crate::TurnContext,
    call_id: &'a str,
    started: Option<Instant>,
    outcome: &'static str,
}

impl<'a> SpawnReservationObservation<'a> {
    fn new(turn: &'a crate::TurnContext, call_id: &'a str) -> Self {
        Self {
            turn,
            call_id,
            started: turn.turn_timing_state.runtime_async_observations_enabled().then(Instant::now),
            outcome: "future_dropped",
        }
    }
}

impl Drop for SpawnReservationObservation<'_> {
    fn drop(&mut self) {
        let Some(started) = self.started else { return };
        self.turn.turn_timing_state.observe_runtime_queued(
            "agent_spawn_reservation",
            self.call_id,
            serde_json::json!({
                "elapsed_ns": u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                "outcome": self.outcome,
            }),
        );
    }
}

impl TypedSpawnReservationMetric {
    fn new(session_telemetry: SessionTelemetry, kind_label: &'static str) -> Self {
        Self {
            session_telemetry,
            kind_label,
            retained: false,
        }
    }

    fn mark_retained(&mut self) {
        self.retained = true;
        self.session_telemetry.counter(
            "codex.multi_agent.typed_spawn_lifecycle",
            1,
            &[("outcome", "retained"), ("assignment_kind", self.kind_label)],
        );
    }
}

impl Drop for TypedSpawnReservationMetric {
    fn drop(&mut self) {
        if !self.retained {
            self.session_telemetry.counter(
                "codex.multi_agent.typed_spawn_lifecycle",
                1,
                &[("outcome", "reservation_released"), ("assignment_kind", self.kind_label)],
            );
        }
    }
}

fn emit_admission_overlap_metrics(
    session_telemetry: &SessionTelemetry,
    overlaps: &codex_agent_task_store::AdmissionOverlapSummary,
) {
    let count = overlaps.benign_read_overlap_count;
    if count > 0 {
        session_telemetry.counter(
            "codex.multi_agent.admission_overlap",
            i64::from(count),
            &[("kind", "benign_read_read"), ("outcome", "admitted")],
        );
    }
}

fn emit_admission_rejection_metric(session_telemetry: &SessionTelemetry) {
    session_telemetry.counter(
        "codex.multi_agent.admission",
        1,
        &[("outcome", "rejected"), ("reason", "other")],
    );
}




// Race only read-only pre-admission work, never reservation consumption or
// durable admission. Abort queued work on drop; an already-running blocking
// probe has no commit authority and stays tracked until it actually returns.
async fn await_spawn_read_only<T: Send + 'static>(
    session: &crate::session::session::Session,
    cancellation_token: &CancellationToken,
    probe: impl FnOnce() -> T + Send + 'static,
) -> Result<Result<T, tokio::task::JoinError>, FunctionCallError> {
    tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => Err(FunctionCallError::RespondToModel(
            "spawn_agent cancelled".to_string(),
        )),
        result = async {
            AbortOnDropHandle::new(session.terminal_tasks.spawn_blocking(probe)).await
        } => Ok(result),
    }
}

async fn await_spawn_or_cancel<T>(
    cancellation_token: &CancellationToken,
    spawn: impl std::future::Future<Output = Result<T, CodexErr>>,
) -> Result<T, CodexErr> {
    tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => Err(CodexErr::TurnAborted),
        result = spawn => result,
    }
}

impl CoreToolRuntime for Handler {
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpawnAgentArgs {
    assignment: TypedAssignmentArgs,
    task_name: String,
    cwd: Option<String>,
    #[serde(default)]
    independent_review: bool,
    service_tier: Option<String>,
}

impl SpawnAgentArgs {
    fn validate_generic(&self) -> Result<(), FunctionCallError> {
        if self.cwd.as_deref().is_some_and(|cwd| !Path::new(cwd).is_absolute()) {
            return Err(pre_effect_refusal("spawn_agent_cwd", "agent_control/spawn: cwd must be an absolute local directory; assignment scopes remain repository-relative"));
        }
        if self.independent_review && !self.assignment.write_scope.is_empty() {
            return Err(pre_effect_refusal(
                "spawn_agent_assignment",
                "agent_control/spawn: independent review requires an empty write_scope",
            ));
        }
        Ok(())
    }

}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TypedAssignmentArgs {
    objective: String,
    acceptance_criteria: Vec<AcceptanceCriterion>,
    read_scope: Vec<RepoScope>,
    write_scope: Vec<RepoScope>,
    stop_condition: String,
    #[serde(default)]
    dependencies: Vec<AssignmentId>,
    #[serde(default)]
    risk_hints: Vec<String>,
    required_evidence: Vec<String>,
    // Absent means no extra prohibition, the same contract as an explicit [].
    #[serde(default)]
    prohibited_changes: Vec<codex_agent_task_store::WriteProhibition>,
    #[serde(default)]
    contract_claims: Vec<String>,
    #[serde(default)]
    relevant_handles: Vec<RelevantHandle>,
    relation: Option<AssignmentRelation>,
}

impl TypedAssignmentArgs {
    fn kind(&self) -> AssignmentKind {
        match self.relation.as_ref().map(|relation| relation.kind) {
            Some(RelationKind::Review) => AssignmentKind::Review,
            None if self.write_scope.is_empty() => AssignmentKind::ReadOnly,
            None => AssignmentKind::ScopedWrite,
        }
    }

    fn into_draft(
        self,
        root_session_id: String,
        assignment_kind: AssignmentKind,
        independent_review: bool,
    ) -> AssignmentDraft {
        AssignmentDraft {
            root_session_id,
            independent_review,
            assignment_kind,
            capability_profile: assignment_kind.capability_profile(),
            objective: self.objective,
            acceptance_criteria: self.acceptance_criteria,
            read_scope: self.read_scope,
            write_scope: self.write_scope,
            stop_condition: self.stop_condition,
            dependencies: self.dependencies,
            risk_hints: self.risk_hints,
            required_evidence: self.required_evidence,
            prohibited_changes: self.prohibited_changes,
            contract_claims: self.contract_claims,
            relation: self.relation,
        }
    }
}

async fn construct_and_attach_task_capsule(
    store: &LocalAgentTaskStore,
    repo_root: &Path,
    assignment: &Assignment,
    attempt: &Attempt,
    handles: Vec<RelevantHandle>,
) -> Result<String, StoreError> {
    let scopes = assignment
        .read_scope
        .iter()
        .chain(&assignment.write_scope)
        .cloned()
        .collect::<Vec<_>>();
    let normalized_handles = normalize_relevant_handles(repo_root, &scopes, handles).await?;

    // Writable assignments need an immutable host baseline for write
    // authorization and later reconciliation. For read-only assignments,
    // capture is diagnostic and limited to the declared handles.
    let manifest_scopes = if assignment.write_scope.is_empty() {
        normalized_handles.iter().map(|handle| RepoScope { path: match handle {
            TaskCapsuleHandle::File { path, .. } | TaskCapsuleHandle::Symbol { path, .. } => path.clone(),
        }, recursive: false }).collect::<Vec<_>>()
    } else { assignment.write_scope.clone() };
    let manifest_root = repo_root.to_path_buf();
    let capture = tokio::task::spawn_blocking(move ||
        codex_agent_task_store::capture_source_manifest(&manifest_root, &manifest_scopes))
        .await;
    let (source_manifest, source_manifest_error) = match capture {
        Ok(Ok(manifest)) => (Some(manifest), None),
        Ok(Err(StoreError::Io(error))) if assignment.write_scope.is_empty() => (
            None,
            Some(format!("diagnostic source manifest unavailable: {}", error.kind())),
        ),
        Err(error) if assignment.write_scope.is_empty() => (
            None,
            Some(format!("diagnostic source manifest task did not complete: {error}")),
        ),
        Ok(Err(error)) => return Err(error),
        Err(error) => return Err(StoreError::CorruptData(error.to_string())),
    };
    let capsule = TaskCapsuleV1 {
        schema_version: 1,
        assignment_id: assignment.assignment_id,
        attempt_id: attempt.attempt_id,
        assignment_kind: assignment.assignment_kind,
        capability_profile: assignment.capability_profile,
        requirements: assignment.acceptance_criteria.clone(),
        objective: assignment.objective.clone(),
        read_scope: assignment.read_scope.clone(),
        write_scope: assignment.write_scope.clone(),
        stop_condition: assignment.stop_condition.clone(),
        dependencies: assignment.dependencies.clone(),
        risk_hints: assignment.risk_hints.clone(),
        contract_claims: assignment.contract_claims.clone(),
        relation: assignment.relation.clone(),
        integration_plan: assignment.integration_plan,
        relevant_handles: normalized_handles,
        workspace_epoch: assignment.start_epoch,
        workspace_manifest_hash: source_manifest.as_ref().map(|manifest| manifest.sha256.clone()).unwrap_or_default(),
        source_manifest,
        source_manifest_error,
        prohibited_changes: assignment.prohibited_changes.clone(),
        required_evidence: assignment.required_evidence.clone(),
    };
    let canonical_payload = serde_json::to_string(&capsule)?;
    let rendered = TaskCapsuleFragment::new(model_capsule_payload(canonical_payload.clone())).render();
    if !ModelContextBudget::default().try_take(&rendered) {
        let entries = capsule.source_manifest.as_ref().map_or(0, |manifest| manifest.entries.len());
        return Err(StoreError::InvalidTaskCapsule(format!(
            "canonical TaskCapsuleV1 exceeds the model context-size policy: {} bytes remain after omitting its {entries} source manifest entries (objective {} bytes, {} criteria, {} handles, {} scopes); shorten those fields",
            rendered.len(),
            capsule.objective.len(),
            capsule.requirements.len(),
            capsule.relevant_handles.len(),
            capsule.read_scope.len() + capsule.write_scope.len(),
        )));
    }
    store
        .attach_task_capsule(
            assignment.assignment_id,
            attempt.attempt_id,
            canonical_payload.clone(),
        )
        .await?;
    Ok(canonical_payload)
}

/// Source identities are diagnostic. When they alone push the capsule past the
/// model budget, the worker receives the manifest hash, scopes and entry count;
/// the saved canonical capsule keeps every entry. A recursive write scope was
/// refused at spawn for its file count in the audited sessions.
fn model_capsule_payload(payload: String) -> String {
    if ModelContextBudget::default().try_take(&TaskCapsuleFragment::new(payload.clone()).render()) {
        return payload;
    }
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&payload) else {
        return payload;
    };
    let Some(manifest) = value.get_mut("source_manifest").and_then(serde_json::Value::as_object_mut) else {
        return payload;
    };
    let omitted = manifest.get("entries").and_then(serde_json::Value::as_array).map_or(0, Vec::len);
    if omitted == 0 {
        return payload;
    }
    manifest.insert("entries".to_string(), serde_json::Value::Array(Vec::new()));
    manifest.insert("entries_omitted".to_string(), omitted.into());
    value.to_string()
}

/// Enrich only the child launch context. Do not change the immutable V1
/// contract or reject a previously admissible capsule to fit optional hints.
fn capsule_with_launch_pins(
    canonical: &str,
    admissions: &[DependencyAdmission],
) -> Option<String> {
    #[derive(serde::Serialize)]
    struct ReceiptPin<'a> {
        assignment_id: AssignmentId,
        attempt_id: codex_agent_task_store::AttemptId,
        receipt_sha256: &'a str,
    }

    if admissions.is_empty() {
        return None;
    }
    let pins = admissions
        .iter()
        .map(|admission| ReceiptPin {
            assignment_id: admission.assignment_id,
            attempt_id: admission.attempt_id,
            receipt_sha256: &admission.receipt_sha256,
        })
        .collect::<Vec<_>>();
    let pins = serde_json::to_string(&pins).ok()?;
    let prefix = canonical.strip_suffix('}')?;
    let launch_payload = model_capsule_payload(format!(r#"{prefix},"dependency_receipt_pins":{pins}}}"#));
    let rendered = TaskCapsuleFragment::new(launch_payload.clone()).render();
    ModelContextBudget::default()
        .try_take(&rendered)
        .then_some(launch_payload)
}

/// Normalize relevant handles exactly as a TaskCapsule launch attaches them:
/// covered by the assignment scopes, regular files only, and unique under the
/// store's canonical path identity rather than independent case folding.
async fn normalize_relevant_handles(
    repo_root: &Path,
    scopes: &[RepoScope],
    handles: Vec<RelevantHandle>,
) -> Result<Vec<TaskCapsuleHandle>, StoreError> {
    let mut normalized_handles = Vec::with_capacity(handles.len());
    let mut file_handles = HashSet::new();
    let mut symbol_handles = HashSet::new();

    let normalization_root = repo_root.to_path_buf();
    let handles = tokio::task::spawn_blocking(move || {
        let handles = handles
            .into_iter()
            .map(|handle| {
                let path = normalize_repo_path(&normalization_root, handle.path())?;
                Ok((handle, path))
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        let paths = handles
            .iter()
            .map(|(_, path)| path.clone())
            .collect::<Vec<_>>();
        let keys = repo_path_identity_keys(&normalization_root, &paths)?;
        Ok::<_, StoreError>(
            handles
                .into_iter()
                .zip(keys)
                .map(|((handle, path), key)| (handle, path, key))
                .collect::<Vec<_>>(),
        )
    })
    .await
    .map_err(|error| {
        StoreError::CorruptData(format!("task capsule handle normalization failed: {error}"))
    })??;
    for (handle, path, path_key) in handles {
        if !scopes.iter().any(|scope| scope.covers_path(&path)) {
            return Err(StoreError::InvalidTaskCapsule(format!(
                "relevant handle {path:?} is outside the assignment read/write scope"
            )));
        }
        let existed = match tokio::fs::metadata(repo_root.join(&path)).await {
            Ok(metadata) if metadata.is_dir() => {
                return Err(StoreError::InvalidTaskCapsule(format!(
                    "relevant handle {path:?} resolves to a directory"
                )));
            }
            Ok(metadata) if !metadata.is_file() => {
                return Err(StoreError::InvalidTaskCapsule(format!(
                    "relevant handle {path:?} is not a regular file"
                )));
            }
            Ok(_) => true,
            Err(error) if error.kind() == ErrorKind::NotFound => false,
            Err(error) => return Err(StoreError::Io(error)),
        };

        match handle {
            RelevantHandle::File { .. } => {
                if !file_handles.insert(path_key) {
                    return Err(StoreError::InvalidTaskCapsule(format!(
                        "duplicate file handle for {path:?}"
                    )));
                }
                normalized_handles.push(TaskCapsuleHandle::File {
                    path,
                    existed,
                    content_hash: None,
                });
            }
            RelevantHandle::Symbol { symbol, .. } => {
                let symbol = symbol.trim().to_string();
                if symbol.is_empty() {
                    return Err(StoreError::InvalidTaskCapsule(format!(
                        "symbol handle for {path:?} has an empty locator"
                    )));
                }
                if !symbol_handles.insert((path_key, symbol.clone())) {
                    return Err(StoreError::InvalidTaskCapsule(format!(
                        "duplicate symbol handle for {path:?} and locator {symbol:?}"
                    )));
                }
                normalized_handles.push(TaskCapsuleHandle::Symbol {
                    path,
                    symbol,
                    existed,
                    content_hash: None,
                });
            }
        }
    }
    Ok(normalized_handles)
}

// Select from the admitted contract, never the task name or objective text.
// Independent review can also cover root-owned work without a sealed target.
fn typed_assignment_guidance(assignment: &Assignment) -> &'static str {
    match assignment.assignment_kind {
        AssignmentKind::ReadOnly if !assignment.independent_review => {
            "\n\nInvestigator: Trace the question from the triggering input through the owner to the affected consumer. Distinguish observed facts from hypotheses, check competing explanations and cite the decisive locations. Report remaining uncertainty and the smallest useful next step."
        }
        AssignmentKind::ScopedWrite => {
            "\n\nImplementer: Trace the requested behavior to its owner, honor the assigned contract and preserve valid callers and user changes. Make the smallest complete scoped change. Inspect the final diff and verify both the affected behavior and what must stay unchanged. Report required changes beyond your scope to root."
        }
        AssignmentKind::ReadOnly | AssignmentKind::Review => {
            "\n\nReviewer: Independently compare the specified change with its baseline and requirements. Trace affected callers, failure paths and preserved behavior. For each confirmed defect give severity, location, trigger, observed or inferred impact and supporting evidence; distinguish pre-existing issues. Lead the receipt summary with the reviewed revision or attempt and your recommendation: changes needed, no defects found within stated coverage, or insufficient evidence. Identify material gaps. Completion describes your review, not target acceptance. Do not edit or set gates."
        }
    }
}

const TYPED_READ_ONLY: &str = "\n\nRead-only: Commands are not sandboxed to this assignment. Use native reads or known non-mutating commands. Do not create report files, logs, caches or build outputs, even in scratch, or change shared state. If required evidence would need such effects, report the exact gap to root.";
const TYPED_RELATION_HANDOFF: &str = "\n\nGet the review target handoff with agent_task/get on your OWN assignment_id without attempt_id. Match the target's admitted attempt to its current sealed receipt before relying on it. Recover only needed fields via canonical_recovery and the supplied pointers. Reuse matching evidence from this read. Report missing or superseded targets to root; never silently judge a replacement attempt. Recheck relevant live source for drift.";
const TYPED_RECEIPT_LIFECYCLE: &str = "This is an explicit typed assignment. Before acting on a follow-up, use agent_task/get with your own assignment_id to recover the current attempt and effective contract; the immutable bootstrap may describe an earlier attempt. Otherwise use agent_task/get only for required handoffs, missing contract details or ambiguous evidence. The receipt automatically cites unambiguous eligible recorded evidence for passing criteria. Before your final response, call agent_task/submit_receipt with the actual outcome and available evidence; report missing validation honestly. A final response alone does not seal this typed assignment. Your read_scope names primary inputs and overlap identity, not a read restriction: read and search any other relevant, permitted file; write_scope and prohibited_changes limit changes.";
const TYPED_DEPENDENCY_RECEIPTS: &str = "\n\nUse dependency_receipt_pins to identify the admitted prerequisite receipts. Fetch any not already supplied by exact assignment_id and attempt_id. If the pins are absent or you are resuming, use agent_task/get with your own assignment_id and read task.dependency_admissions (for compact results, use dependency_provenance.recovery_json_pointer with canonical_recovery.artifact_id via read_tool_output); do not substitute a prerequisite's latest attempt. These pins are historical, not current authorization.";
const TYPED_WRITABLE_VALIDATION: &str = "\n\nCommands are not sandboxed to your write scope. Use guarded apply_patch in the bound repository for edits, never shell writes. Check indirect effects before running commands; keep generated output and process effects within authorized limits. Use permitted native tools to verify your work. Run permitted checks assigned by the contract, including explicitly assigned builds or benchmarks, or one direct check of your changed files. The parent coordinates shared runs and owns remaining verification; report exact inputs and gaps. Do not search for fixtures, retained evidence, prior results or workloads the contract does not name; report that verification as not run. For report_only criteria, put the actual outcome, input identity and raw result or locator in criterion_results.evidence. Report failures and unperformed work honestly. Reports do not replace native source evidence or root acceptance.";

/// The one mandatory call's argument shape with this assignment's criterion
/// IDs. Every typed worker submits a receipt, so stating the shape once in
/// the stable child instructions replaces a schema lookup per worker.
fn typed_receipt_arguments(assignment: &Assignment, attempt: &Attempt) -> String {
    let results = assignment
        .effective_criteria(attempt.amendment.as_ref())
        .iter()
        .map(|criterion| {
            serde_json::json!({
                "criterion_id": criterion.id,
                "status": "passed|failed|not_run",
                "evidence": "<actual result or locator>",
            })
        })
        .collect::<Vec<_>>();
    let declared_changes = if assignment.write_scope.is_empty() {
        serde_json::json!([])
    } else {
        serde_json::json!([{"path": "<repository-relative path>", "summary": "<change>"}])
    };
    let arguments = serde_json::json!({
        "status": "completed|needs_main|blocked|failed",
        "summary": "<outcome>",
        "criterion_results": results,
        "declared_changes": declared_changes,
    });
    format!(
        "\n\nBase agent_task/submit_receipt arguments for the contract admitted at spawn; call it with these directly, without printing its description first (replace each placeholder; a correction may add criterion IDs but never removes the original IDs; declared_changes is [] when nothing changed; add blockers, risks or next_action only when they exist; normally omit evidence_ref and validation_call_ids for auto-citation; explicitly cite criterion_results[].evidence_ref for historical execution or when automatic citation cannot identify the evidence):\n{arguments}"
    )
}

/// A correctable argument refusal raised before the first spawn effect
/// (capacity reservation, task-store work, capsule capture or thread launch).
/// Refusals after this boundary must account for prior effects.
/// `kind` names the refusing check; the handler-refusal marker keeps a direct
/// call's own reason instead of a schema re-explanation (registry.rs).
fn pre_effect_refusal(kind: &str, message: impl Into<String>) -> FunctionCallError {
    FunctionCallError::structured(codex_protocol::tool_failure::ToolFailure::handler_refusal(
        codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
        message,
        kind,
    ))
}

/// A session or environment capability refusal raised before the first
/// spawn effect. Different arguments cannot make the spawn available.
fn pre_effect_capability_refusal(message: impl Into<String>) -> FunctionCallError {
    FunctionCallError::structured(codex_protocol::tool_failure::ToolFailure::no_effects(
        codex_protocol::tool_failure::ToolFailureCode::PermissionDenied,
        message,
    ))
}

/// Only the tier is caller-selectable. Inherited settings and preflight
/// failures are not argument errors. Nothing has been admitted yet.
fn pre_effect_settings_refusal(error: FunctionCallError) -> FunctionCallError {
    let FunctionCallError::RespondToModel(message) = error else {
        return error;
    };
    if message.starts_with("Service tier `") {
        return pre_effect_refusal("spawn_agent_settings", message);
    }
    FunctionCallError::structured(codex_protocol::tool_failure::ToolFailure::no_effects(
        codex_protocol::tool_failure::ToolFailureCode::Failed,
        message,
    ))
}

fn prelaunch_capsule_failure(
    error: StoreError,
    assignment_id: AssignmentId,
    attempt_id: codex_agent_task_store::AttemptId,
    assignment_abandoned: bool,
    binding_cleanup: &'static str,
) -> FunctionCallError {
    use codex_protocol::tool_failure::{ToolFailure, ToolFailureCode};

    let (assignment_cleanup, cleanup_message) = if assignment_abandoned {
        ("abandoned", "Assignment abandonment committed.")
    } else {
        ("unconfirmed", "Assignment abandonment could not be confirmed.")
    };
    let detail = typed_task_store_error_message(error);
    let mut failure = ToolFailure::new(
        ToolFailureCode::Failed,
        format!(
            "{detail}\nNo worker launched. The spawn reservation was released. {cleanup_message} Binding cleanup: {binding_cleanup}."
        ),
    )
    .with_completed_execution();
    // Admission and residency housekeeping have already run. Do not claim
    // no effects or mark the durable assignment as not admitted.
    failure.details = Some(serde_json::json!({
        "stage": "task_capsule",
        "worker_launched": false,
        "reservation_cleanup": "released",
        "assignment_id": assignment_id,
        "attempt_id": attempt_id,
        "assignment_cleanup": assignment_cleanup,
        "binding_cleanup": binding_cleanup,
    }));
    FunctionCallError::structured(failure)
}

fn typed_task_store_error(error: StoreError) -> FunctionCallError {
    FunctionCallError::RespondToModel(typed_task_store_error_message(error))
}

fn typed_task_store_error_message(error: StoreError) -> String {
    let storage_failure = task_store_failure_kind(&error).is_some();
    let detail = task_store_error_detail("spawn_agent", error);
    if storage_failure {
        // Name the next action once: a vague failure cost a generation per
        // retry and per re-planned batch of spawns in the audited sessions.
        format!(
            "agent_control/spawn: no new agent was returned: {detail}. Report that delegation was unavailable. Continue locally only if the user's requirements permit solo work; required delegation remains an unmet obligation. Do not claim subagents were used or automatically replay the spawn."
        )
    } else {
        format!("agent_control/spawn: {detail}")
    }
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum SpawnAgentResult {
    WithNickname {
        effective_capabilities: JsonValue,
        task_name: String,
        nickname: Option<String>,
        assignment_id: String,
        attempt_id: String,
        integration_plan: IntegrationPlan,
        overlap_warnings: Vec<codex_agent_task_store::TaskOverlapWarning>,
        #[serde(skip_serializing_if = "Option::is_none")]
        coverage_id: Option<String>,
    },
    HiddenMetadata {
        effective_capabilities: JsonValue,
        task_name: String,
        assignment_id: String,
        attempt_id: String,
        integration_plan: IntegrationPlan,
        overlap_warnings: Vec<codex_agent_task_store::TaskOverlapWarning>,
        #[serde(skip_serializing_if = "Option::is_none")]
        coverage_id: Option<String>,
    },
}

impl SpawnAgentResult {
    fn display_value(&self) -> JsonValue {
        display::spawn(tool_output_code_mode_result(self, "spawn_agent"))
    }
}

impl ToolOutput for SpawnAgentResult {
    fn log_preview(&self) -> String {
        tool_output_json_text(self, "spawn_agent")
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        Some(codex_tools::ToolOutputProjectionMetadata::from_json(&self.display_value(), true, None))
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<codex_tools::CanonicalToolResult> {
        // The default uses spillable display text; retain the full original snapshot instead.
        Some(codex_tools::CanonicalToolResult::text(tool_output_json_text(self, "spawn_agent")))
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        tool_output_response_item(call_id, payload, &self.display_value(), Some(true), "spawn_agent")
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        tool_output_code_mode_result(self, "spawn_agent")
    }
}
