//! Coordinate typed task admission, capsule construction, child startup and handoff.

use super::*;
use crate::agent::control::SpawnAgentOptions;
use crate::agent::control::completion::Acceptance;
use crate::agent::next_thread_spawn_depth;
use codex_tools::builtin_specs::SpawnAgentToolOptions;
use codex_tools::builtin_specs::create_spawn_agent_tool_v2;
use codex_agent_task_store::AgentTaskBindingDraft;
use codex_protocol::AgentPath;
use codex_protocol::error::CodexErr;
use codex_protocol::tool_failure::ToolDispatchState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::ToolSpec;
use std::sync::Arc;

mod admission;
mod admission_metrics;
mod admission_probe;
mod arguments;
mod batch;
mod capsule;
mod dependency_wait;
mod launch;
mod refusals;
mod reservation;
mod result;
mod rollback;
pub(in crate::tools::handlers) mod session_source;
mod started;
pub(in crate::tools::handlers) mod startup_preflight;
mod worker_instructions;
mod working_directory;

const SPAWN_TRACE_TARGET: &str = module_path!();
const MISSING_RETAINED_DISPATCH: &str = "missing retained dispatch";

use admission::AdmissionTarget;
use admission::AdmittedSpawn;
use admission::admit_assignment;
use admission_probe::refuse_correctable_assignment;
use launch::await_spawn_or_cancel;
use launch::spawn_cancelled;
use crate::tools::handlers::multi_agents_v2::spawn::dependency_wait::wait_for_live_spawn_dependency;

use crate::tools::handlers::multi_agents_v2::spawn::worker_instructions::append_worker_instructions;
pub(crate) use result::SpawnAgentResult;
use arguments::SpawnAgentArgs;
use refusals::admitted_launch_failure;
use refusals::pre_effect_capability_refusal;
use refusals::pre_effect_settings_refusal;
use reservation::reserve_spawn;
use rollback::roll_back_launch;
use started::StartedWorker;
use started::record_started_worker;
use working_directory::admit_working_directory;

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
        .map_err(|error| argument_refusal(error, "spawn_agent_task_name"))?;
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
    let admission_cwd = admit_working_directory(&args, &mut config, &primary).await?;
    refuse_correctable_assignment(
        &session, &turn, &args.assignment, assignment_kind, &admission_cwd, &cancellation_token,
    ).await?;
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

    let reservation = reserve_spawn(&session, &turn, call_id, &spawn_source, assignment_kind).await?;
    let task_name = args.task_name.clone();
    let requested_criteria = args.assignment.criterion_count();
    let AdmittedSpawn {
        reservation_metric: mut typed_reservation_metric,
        consumed: consumed_typed_spawn,
        launch_guard: mut admitted_launch_guard,
        overlap_warnings,
        assignment,
        attempt,
        launch_payload,
    } = admit_assignment(
        &session,
        &turn,
        args,
        AdmissionTarget {
            cwd: &admission_cwd,
            spawn_source: &spawn_source,
            agent_path: &new_agent_path,
            assignment_kind,
        },
        reservation,
        &cancellation_token,
    ).await?;
    let launch_payload = capsule::with_overlap_warnings(launch_payload, &overlap_warnings);
    append_worker_instructions(
        config.developer_instructions.get_or_insert_default(),
        &assignment,
        &attempt,
    );
    let options = SpawnAgentOptions {
        parent_turn_id: Some(turn.sub_id.clone()),
        captured_environments: Some(step_context.environments.clone()),
    };
    let binding = AgentTaskBindingDraft {
        assignment_id: assignment.assignment_id,
        attempt_id: attempt.attempt_id,
        agent_path: new_agent_path.to_string(),
        task_name,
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
        coverage.as_ref().ok_or_else(|| CodexErr::Fatal(MISSING_RETAINED_DISPATCH.into()))?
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
                        launch_payload,
                        binding,
                        options,
                        consumed_typed_spawn,
                        coverage.take().ok_or_else(|| CodexErr::Fatal(MISSING_RETAINED_DISPATCH.into()))?,
                    ),
            ),
        )
        .await
    }
    .await;
    let spawned_agent = match spawned_agent {
        Ok(spawned_agent) => spawned_agent,
        Err(failure) => {
            let error = roll_back_launch(
                &session, failure.into_error(), turn.session_telemetry.clone(), admitted_launch_guard,
            ).await;
            return Err(admitted_launch_failure(
                error, assignment.assignment_id, attempt.attempt_id, &coverage_id,
            ));
        }
    };
    drop(admitted_launch_guard.launch_lease.take());
    drop(admitted_launch_guard);

    typed_reservation_metric.mark_retained();
    let nickname = record_started_worker(&session, &turn, call_id, StartedWorker {
        agent: spawned_agent,
        agent_path: &new_agent_path,
        assignment_id: assignment.assignment_id,
        attempt_id: attempt.attempt_id,
        assignment_kind,
        dispatch_id,
        coverage_id: &coverage_id,
    }).await;
    let task_name = String::from(new_agent_path);
    let assignment_id = assignment.assignment_id.to_string();
    let attempt_id = attempt.attempt_id.to_string();
    let integration_plan = assignment.integration_plan;
    effective_capabilities["task_contract"] = serde_json::json!({
        "typed_prohibitions": assignment.prohibited_changes.len(),
        "acceptance": Acceptance::UnverifiedUntilEvidenceAssessed,
        "source_identity": "see_saved_task_capsule",
    });
    if let Some(generated) = assignment.acceptance_criteria.get(requested_criteria..)
        && !generated.is_empty()
    {
        effective_capabilities["task_contract"]["generated_criteria"] = serde_json::json!(generated);
    }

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
