//! Direct spawn envelopes. Admission and rollback remain per child in the launch owner.
use super::*;
use crate::tools::handlers::ParsedFunctionArguments;
use crate::tools::handlers::deserialize_argument_value;
use crate::tools::hook_names::HookToolName;
use codex_protocol::tool_failure::ToolEffectsState;
use codex_tools::JsonToolOutput;
use futures::StreamExt;
use std::collections::HashSet;
use tokio::sync::watch;

const POSITIONAL_SPAWN_REFUSAL: &str =
    "Supply each spawn and its contract records as JSON objects, not positional arrays.";
const SPAWN_ENVELOPE_REFUSAL: &str =
    "Supply only a nonempty assignments array or one single-spawn argument object.";
const HOOKED_BATCH_REFUSAL: &str =
    "Matching spawn hooks require one direct call per assignment. This call admitted no assignment and started no worker.";
const HOOKED_BATCH_NEXT_ACTION: &str = concat!(
    "For each required assignment that still needs admission, call agent_control/spawn separately with its original task_name, assignment and optional cwd; omit assignments. ",
    "Keep each successful assignment_id and attempt_id, and follow the individual refusal for any failure. Do not duplicate existing work or drop any required assignment.",
);
const ROOT_ONLY: &str = "agent_control/spawn: only the root actor may admit a new worker";
const RACE: &str = "race";

fn already_queued(task_name: &str) -> String {
    format!("`{task_name}` is already queued. Use another task_name, or withdraw the queued worker with interrupt.")
}

const REPEATED_TASK_NAME: &str =
    "Repeated task_name in this batch; only the first occurrence is eligible.";
const BATCH_FAILURE: &str =
    "Inspect results in input order. Never replay the batch or relaunch successes.";

fn decode_spawn(input: &JsonValue) -> Result<SpawnRequest, FunctionCallError> {
    // Serde accepts positional sequences for named structs, including nested
    // scope and evidence records. Keep the ordinary decoder's field diagnostics
    // and defaults for objects, but never infer a contract from field order.
    fn rows(value: &JsonValue) -> impl Iterator<Item = &JsonValue> {
        value.as_array().into_iter().flatten()
    }

    let assignment = &input["assignment"];
    if !input.is_object()
        || assignment.is_array()
        || rows(&assignment["acceptance_criteria"])
            .any(|row| row.is_array() || row["evidence_policy"].is_array())
        || rows(&assignment["read_scope"])
            .chain(rows(&assignment["write_scope"]))
            .any(JsonValue::is_array)
        || rows(&assignment["prohibited_changes"])
            .any(|row| row.is_array() || rows(&row["scopes"]).any(JsonValue::is_array))
    {
        return Err(argument_refusal(
            POSITIONAL_SPAWN_REFUSAL,
            "spawn_agent_arguments",
        ));
    }
    deserialize_argument_value(input)
}

impl Handler {
    pub(crate) fn batch_available(hooks: &codex_hooks::Hooks) -> bool {
        // The registry matches hooks once per invocation, not per child. Use
        // the same identity and alias as the single-spawn hook path.
        let name = HookToolName::spawn_agent();
        !hooks.has_pre_tool_use_handler_for(name.name(), name.matcher_aliases())
            && hooks.plan_post_tool_use(name.name(), name.matcher_aliases()).is_empty()
    }
}

pub(super) fn single_hook_name(payload: &ToolPayload) -> Option<HookToolName> {
    let parsed = ParsedFunctionArguments::from_payload(payload)?;
    if parsed.value().is_ok_and(|input| input.get("assignments").is_some()) {
        return None;
    }
    Some(HookToolName::spawn_agent())
}

pub(super) async fn dispatch(
    invocation: ToolInvocation,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let parsed = ParsedFunctionArguments::from_payload(&invocation.payload).ok_or_else(schema::unsupported_payload)?;
    let input = parsed.checked_value().map_err(|error| FunctionCallError::structured(error.clone()))?;
    let Some(items) = input.get("assignments") else {
        let pending = prepare(&invocation, decode_spawn(input)?, None)?;
        pending.link()?;
        return start_or_queue(&invocation, pending).await.map(SpawnOutcome::into_output);
    };
    let race = input.get(RACE).and_then(JsonValue::as_bool);
    let Some(items) = items.as_array().filter(|items| {
        !items.is_empty() && input.as_object().is_some_and(|fields| fields.len() == 1 + usize::from(race.is_some()))
    }) else {
        return Err(argument_refusal(
            SPAWN_ENVELOPE_REFUSAL,
            "spawn_agent_batch",
        ));
    };

    // Recheck the live registry: the advertised tool plan may predate a hook
    // refresh. Refuse before any item is decoded, admitted or started.
    if !Handler::batch_available(&invocation.session.hooks()) {
        let mut failure = ToolFailure::handler_refusal(
            ToolFailureCode::InvalidInput,
            HOOKED_BATCH_REFUSAL,
            "spawn_agent_batch_hooks",
        );
        failure.safe_next_actions.push(HOOKED_BATCH_NEXT_ACTION.into());
        return Err(FunctionCallError::structured(failure));
    }

    let mut names = HashSet::new();
    let mut requests = items.iter().map(|item| {
        let request = decode_spawn(item)?;
        if !names.insert(request.task_name.clone()) {
            return Err(argument_refusal(
                REPEATED_TASK_NAME,
                SPAWN_TASK_NAME,
            ));
        }
        Ok(request)
    }).collect::<Vec<_>>();
    if race == Some(true) {
        refuse_unfit_race(&requests).await?;
        requests.iter_mut().flatten().for_each(|request| request.rival = true);
    }
    let requests = prepare_all(&invocation, requests);
    // Bound concurrent setup by configured capacity, not by inferred free slots.
    // The live reservation is still authoritative.
    let limit = invocation.step_context.turn.config.multi_agent_v2.child_capacity();
    let invocation = &invocation;
    let mut results = futures::stream::iter(requests.into_iter().enumerate())
        .map(|(index, request)| async move {
            let result = match request {
                Err(error) => Err(error),
                Ok(_) if invocation.cancellation_token.is_cancelled() => {
                    Err(FunctionCallError::structured(ToolFailure::no_effects(
                        ToolFailureCode::Cancelled,
                        "Spawn cancelled before this item started.",
                    )))
                }
                Ok(pending) => start_or_queue(invocation, pending).await,
            };
            let (outcome, entrant) = match result {
                Ok(SpawnOutcome::Started(result, assignment_id)) => {
                    let stage = watch::Sender::new(SpawnStage::Started(assignment_id)).subscribe();
                    let entrant = Entrant { path: result.task_name.clone(), stage };
                    (Outcome::Spawned { result: Box::new(result) }, Some(entrant))
                }
                Ok(SpawnOutcome::Queued(result)) => {
                    let entrant = Entrant { path: result.task_name.clone(), stage: result.stage.clone() };
                    (Outcome::Queued { result }, Some(entrant))
                }
                Err(error) => (Outcome::Failed { tool_failure: Box::new(error.failure()) }, None),
            };
            (index, outcome, entrant)
        })
        .buffer_unordered(limit.max(1))
        .collect::<Vec<_>>()
        .await;
    // Refill on settlement; input order belongs to the response, not admission.
    results.sort_unstable_by_key(|(index, ..)| *index);
    let (outcomes, entrants): (Vec<_>, Vec<_>) =
        results.into_iter().map(|(_, outcome, entrant)| (outcome, entrant)).unzip();
    if race == Some(true) {
        watch_race(invocation, entrants.into_iter().flatten().collect()).await;
    }
    Ok(batch_output(outcomes))
}

/// Registers a spawn under its name and resolves the workers it names.
fn prepare(
    invocation: &ToolInvocation,
    request: SpawnRequest,
    index: Option<usize>,
) -> Result<PendingSpawn, FunctionCallError> {
    let ticket = admit(invocation, &request)?;
    let prerequisites = Prerequisites::of(&invocation.session, &ticket, &request.assignment)?;
    Ok(PendingSpawn { request, ticket, prerequisites, index })
}

/// Siblings can name each other in any order, so every name is registered before the first
/// reference is resolved, and every wait is known before the first worker starts.
fn prepare_all(
    invocation: &ToolInvocation,
    requests: Vec<Result<SpawnRequest, FunctionCallError>>,
) -> Vec<Result<PendingSpawn, FunctionCallError>> {
    #[expect(clippy::needless_collect, reason = "Every name has to be registered before the first reference is resolved")]
    let admitted = requests.into_iter()
        .map(|request| request.and_then(|request| Ok((admit(invocation, &request)?, request))))
        .collect::<Vec<_>>();
    let pending = admitted.into_iter().enumerate().map(|(index, admitted)| {
        let (ticket, request) = admitted?;
        let prerequisites = Prerequisites::of(&invocation.session, &ticket, &request.assignment)?;
        Ok(PendingSpawn { request, ticket, prerequisites, index: Some(index) })
    }).collect::<Vec<_>>();
    // Link all before judging any, because only the last link closes a cycle. Judge all before
    // refusing any, because a refused worker leaves the ledger and its cycle with it.
    pending.iter().flatten().for_each(|pending| drop(pending.link()));
    let links = pending.iter().map(|pending| pending.as_ref().map_or(Ok(()), PendingSpawn::link)).collect::<Vec<_>>();
    pending.into_iter().zip(links).map(|(pending, link)| pending.and_then(|pending| link.map(|()| pending))).collect()
}

fn admit(invocation: &ToolInvocation, request: &SpawnRequest) -> Result<SpawnTicket, FunctionCallError> {
    // Reject the canonical lexical domain before configuration, environment
    // observation or task-store startup can run.
    let path = AgentPath::root().join(&request.task_name)
        .map_err(|error| argument_refusal(error, SPAWN_TASK_NAME))?;
    request.validate_generic()?;
    if invocation.step_context.turn.session_source.is_non_root_agent() {
        return Err(pre_effect_capability_refusal(ROOT_ONLY));
    }
    // A name in use must not reach the ledger, where it would hide the worker that has it.
    invocation.session.services.agent_control.registry().require_free_agent_path(&path)
        .map_err(taken_task_name)?;
    UnstartedSpawns::of(&invocation.session).admit(&path)
        .ok_or_else(|| argument_refusal(already_queued(&request.task_name), SPAWN_TASK_NAME))
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Outcome {
    Spawned { result: Box<SpawnAgentResult> },
    Queued { result: QueuedSpawn },
    Failed { tool_failure: Box<ToolFailure> },
}

fn batch_output(results: Vec<Outcome>) -> Box<dyn ToolOutput> {
    let failures: Vec<_> = results.iter().filter_map(|result| match result {
        Outcome::Spawned { .. } | Outcome::Queued { .. } => None,
        Outcome::Failed { tool_failure } => Some(tool_failure),
    }).collect();
    let success = failures.is_empty();
    let mut value = serde_json::json!({ "results": results });
    if !success {
        let mut failure = ToolFailure::new(
            ToolFailureCode::Failed,
            BATCH_FAILURE,
        ).with_completed_execution();
        failure.effects = if failures.iter().any(|f| f.effects == ToolEffectsState::Unknown) {
            ToolEffectsState::Unknown
        } else if failures.len() < results.len() || failures.iter().any(|f| f.effects == ToolEffectsState::Reported) {
            ToolEffectsState::Reported
        } else {
            ToolEffectsState::None
        };
        if failures.len() == results.len() && failures.iter().all(|f| {
            f.dispatch_state == Some(ToolDispatchState::NotAdmitted)
        }) {
            failure.dispatch_state = Some(ToolDispatchState::NotAdmitted);
        }
        value["tool_failure"] = serde_json::json!(failure);
    }
    boxed_tool_output(JsonToolOutput::with_success(value, Some(success)))
}
