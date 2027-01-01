//! Coordinate typed task admission, capsule construction, child startup and handoff.

use super::*;
use crate::agent::control::SpawnAgentOptions;
use crate::agent::next_thread_spawn_depth;
use codex_tools::builtin_specs::create_spawn_agent_tool_v2;
use codex_agent_task_store::AgentTaskBindingDraft;
use codex_agent_task_store::AssignmentId;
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
mod batch_hooks;
mod capsule;
mod contract;
mod dependency_results;
mod handoff;
mod launch;
mod prerequisites;
mod race;
mod refusals;
mod repeated;
mod reservation;
mod rival_checkouts;
mod result;
mod rollback;
pub(in crate::tools::handlers) mod session_source;
mod staging;
mod started;
pub(in crate::tools::handlers) mod startup_preflight;
mod unfinished_predecessor;
pub(crate) mod unstarted;
pub(super) mod worker_instructions;
mod working_directory;
mod write_order;

const SPAWN_TRACE_TARGET: &str = module_path!();
const MISSING_RETAINED_DISPATCH: &str = "missing retained dispatch";
const SPAWN_TASK_NAME: &str = "spawn_agent_task_name";

use admission::AdmissionTarget;
use admission::AdmittedSpawn;
use admission::admit_assignment;
use admission_probe::refuse_correctable_assignment;
use admission_probe::refuse_external_tools;
use admission_probe::refuse_inadmissible_references;
use launch::await_spawn_or_cancel;
use launch::spawn_cancelled;
use crate::tools::handlers::multi_agents_v2::spawn::worker_instructions::append_worker_instructions;
pub(crate) use result::SpawnAgentResult;
use arguments::SpawnRequest;
use contract::CompletedSpawn;
use prerequisites::Prerequisites;
use prerequisites::ResolvedReferences;
use race::Entrant;
use race::refuse_unfit_race;
use race::watch_race;
use staging::PendingSpawn;
use staging::QueuedSpawn;
use staging::Slot;
use staging::SpawnOutcome;
use staging::start_or_queue;
use unstarted::SpawnStage;
use unstarted::SpawnTicket;
use unstarted::UnstartedSpawns;
use refusals::admitted_launch_failure;
use refusals::coverage_not_retained;
use refusals::pre_effect_capability_refusal;
use refusals::pre_effect_settings_refusal;
use refusals::taken_task_name;
use reservation::reserve_spawn;
use rollback::roll_back_launch;
use started::StartedWorker;
use started::record_started_worker;
use working_directory::admit_working_directory;
use write_order::Footprint;

pub(crate) struct Handler;

impl ToolExecutor<ToolInvocation> for Handler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("spawn_agent")
    }

    fn spec(&self) -> ToolSpec {
        create_spawn_agent_tool_v2()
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

/// Starts a worker whose prerequisites have ended. A queued worker brings the coverage that it
/// was given when it was queued; whatever is left of it afterwards belongs to no worker.
async fn launch_worker(
    invocation: &ToolInvocation,
    request: SpawnRequest,
    references: ResolvedReferences,
    index: Option<usize>,
    slot: Slot,
    ticket: &SpawnTicket,
    coverage: &mut Option<crate::session::PendingDelegation>,
) -> Result<(SpawnAgentResult, AssignmentId), FunctionCallError> {
    let result = spawn_agent_with_coverage(invocation, request, references, index, slot, ticket, coverage).await;
    if let Some(unlaunched) = coverage.take()
        && let Err(error) = unlaunched.refused().await
    {
        tracing::warn!(%error, "failed to settle delegation coverage for an unlaunched spawn");
    }
    result
}

/// Timing joins to the outer tool call. Plan rows, rollback and activity
/// need distinct, stable dispatch identities even when one sibling fails.
fn dispatch_id(call_id: &str, index: Option<usize>) -> String {
    index.map_or_else(|| call_id.to_string(), |index| format!("{call_id}:spawn:{index}"))
}

async fn spawn_agent_with_coverage(
    invocation: &ToolInvocation,
    request: SpawnRequest,
    references: ResolvedReferences,
    index: Option<usize>,
    slot: Slot,
    ticket: &SpawnTicket,
    coverage: &mut Option<crate::session::PendingDelegation>,
) -> Result<(SpawnAgentResult, AssignmentId), FunctionCallError> {
    let session = Arc::clone(&invocation.session);
    let step_context = Arc::clone(&invocation.step_context);
    let cancellation_token = invocation.cancellation_token.clone();
    let turn = Arc::clone(&step_context.turn);
    let call_id = &invocation.call_id;
    let dispatch_id = dispatch_id(call_id, index);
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
            "agent_control/spawn: durable assignments require a ready local environment",
        )
    })?;
    if cancellation_token.is_cancelled() {
        return Err(spawn_cancelled());
    }
    let rival = request.rival;
    let CompletedSpawn { args, related } =
        contract::complete(&session, request, references, primary.native_cwd()).await?;
    // Both admission stages validate the same scope-derived contract.
    let assignment_kind = args.assignment.kind();
    let admission_cwd = admit_working_directory(&args, &mut config, &primary).await?;
    refuse_correctable_assignment(
        &session, &turn, &args.assignment, assignment_kind, &admission_cwd, &cancellation_token,
    ).await?;
    config.cwd = admission_cwd.clone();
    worker_startup_preflight(&session, &turn, &config, &primary, &cancellation_token)
        .await
        .map_err(pre_effect_settings_refusal)?;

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


    if coverage.is_none() {
        *coverage = Some(session.retain_delegation_coverage(&turn, &dispatch_id).await.map_err(coverage_not_retained)?);
    }
    let coverage_id = coverage.as_ref().map(|coverage| coverage.id.clone()).unwrap_or_default();

    let reservation = reserve_spawn(&session, &turn, call_id, &spawn_source, assignment_kind).await?;
    // Stopping the other worker cannot be undone, so everything that could refuse its successor
    // comes first.
    if let Some(related) = &related {
        refuse_inadmissible_references(&session, &args.assignment, assignment_kind, &admission_cwd, &cancellation_token).await?;
        related.stop_predecessor(&session, &turn, new_agent_path.as_str(), &cancellation_token).await?;
    }
    let slot = match slot {
        Slot::Held(slot) => slot,
        Slot::AfterPredecessor => tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => return Err(spawn_cancelled()),
            slot = session.services.agent_control.wait_for_worker_slot() => slot,
        },
    };
    if !ticket.begin_launch() {
        return Err(spawn_cancelled());
    }
    let task_name = args.task_name.clone();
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
        slot,
        &cancellation_token,
    ).await?;
    let launch_payload = capsule::with_overlap_warnings(launch_payload, &overlap_warnings);
    let launch_payload = match &related {
        Some(related) => {
            let (name, versions) = related.for_new_worker(&session).await;
            capsule::with_related_work(launch_payload, name, &versions)
        }
        None => launch_payload,
    };
    let launch_payload = capsule::with_related_work(
        launch_payload, dependency_results::DEPENDENCY_RESULTS,
        &dependency_results::for_new_worker(&session, &assignment.dependencies).await,
    );
    append_worker_instructions(
        config.developer_instructions.get_or_insert_default(),
        &assignment,
        rival,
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
    let spawned_thread = async {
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
    let thread_id = match spawned_thread {
        Ok(thread_id) => thread_id,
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
    record_started_worker(&session, &turn, call_id, StartedWorker {
        thread_id,
        agent_path: &new_agent_path,
        assignment_id: assignment.assignment_id,
        attempt_id: attempt.attempt_id,
        assignment_kind,
        dispatch_id,
        coverage_id: &coverage_id,
    }).await;
    if let Some(related) = &related
        && let codex_agent_task_store::AssignmentRelation::TakesOver(target) = related.relation
    {
        session.settle_replaced_delegation(target.assignment_id, handoff::taken_over_by(new_agent_path.as_str())).await;
    }
    let task_name = String::from(new_agent_path);
    let admitted = assignment.assignment_id;
    let assignment_id = admitted.to_string();
    let attempt_id = attempt.attempt_id.to_string();
    let integration_plan = assignment.integration_plan;

    Ok((SpawnAgentResult {
        task_name,
        assignment_id,
        attempt_id,
        integration_plan,
        overlap_warnings,
        coverage_id,
        takes_over: related.as_ref().and_then(handoff::RelatedWork::predecessor),
        already_started: false,
    }, admitted))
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
