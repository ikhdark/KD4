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
const ROOT_ONLY: &str = "agent_control/spawn: only the root actor may admit a new worker";
const RACE: &str = "race";

fn already_queued(task_name: &str) -> String {
    format!("`{task_name}` is already queued. Use another task_name, or withdraw the queued worker with interrupt.")
}

const REPEATED_TASK_NAME: &str =
    "Repeated task_name in this batch; only the first occurrence is eligible.";
const BATCH_FAILURE: &str =
    "Some workers were not started; results are in input order. Correct and send those. A repeated spawn with an unchanged contract returns the worker that it started.";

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

/// A batch runs the hooks itself, once per worker.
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
        let request = decode_spawn(input)?;
        if let Some(repeated) = repeated::find(&invocation.session, &request).await {
            return Ok(repeated.into_output());
        }
        let mut pending = prepare(&invocation, admit(&invocation, &request)?, request, None).await?;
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

    let mut names = HashSet::new();
    let mut decode = |input: &JsonValue| {
        let request = decode_spawn(input)?;
        if !names.insert(request.task_name.clone()) {
            return Err(argument_refusal(
                REPEATED_TASK_NAME,
                SPAWN_TASK_NAME,
            ));
        }
        Ok(request)
    };
    let mut inputs = Vec::with_capacity(items.len());
    let mut requests = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        // An entry that a hook refused has no input, and nothing of it starts.
        let input = batch_hooks::before(&invocation, index, item).await;
        requests.push(input.as_ref().map_or_else(|_| Ok(None), |input| decode(input).map(Some)));
        inputs.push(input);
    }
    let mut requests = requests.into_iter().zip(&mut inputs).map(|(request, input)| match request? {
        Some(request) => Ok(request),
        None => Err(std::mem::replace(input, Ok(JsonValue::Null)).err().unwrap_or_else(schema::unsupported_payload)),
    }).collect::<Vec<Result<SpawnRequest, FunctionCallError>>>();
    let mut checkouts = items.iter().map(|_| None).collect::<Vec<_>>();
    if race == Some(true) {
        refuse_unfit_race(&requests).await?;
        for (request, checkout) in requests.iter_mut().zip(&mut checkouts) {
            let Ok(request) = request else { continue };
            request.rival = true;
            *checkout = match rival_checkouts::provide(&invocation, request).await {
                Ok(checkout) => checkout,
                Err(error) => {
                    rival_checkouts::discard(checkouts).await;
                    return Err(error);
                }
            };
        }
    }
    let requests = prepare_all(&invocation, requests).await;
    // Bound concurrent setup by configured capacity, not by inferred free slots.
    // The live reservation is still authoritative.
    let limit = invocation.step_context.turn.config.multi_agent_v2.child_capacity();
    let (invocation, inputs) = (&invocation, &inputs);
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
                Ok(Prepared::Repeated(outcome)) => Ok(outcome),
                Ok(Prepared::New(pending)) => start_or_queue(invocation, *pending).await,
            };
            let (mut outcome, entrant) = match result {
                Ok(SpawnOutcome::Started(result, assignment_id)) => {
                    let stage = watch::Sender::new(SpawnStage::Started(assignment_id)).subscribe();
                    let entrant = (result.task_name.clone(), stage);
                    (Outcome::Spawned { result: Box::new(result), hook_feedback: None }, Some(entrant))
                }
                Ok(SpawnOutcome::Queued(result)) => {
                    let entrant = (result.task_name.clone(), result.stage.clone());
                    (Outcome::Queued { result, hook_feedback: None }, Some(entrant))
                }
                Err(error) => (Outcome::Failed { tool_failure: Box::new(error.failure()) }, None),
            };
            if let (Some(Ok(input)), false) = (inputs.get(index), matches!(outcome, Outcome::Failed { .. })) {
                let said = batch_hooks::after(invocation, index, input, &outcome).await;
                if let Outcome::Spawned { hook_feedback, .. } | Outcome::Queued { hook_feedback, .. } = &mut outcome {
                    *hook_feedback = said;
                }
            }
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
        let mut racing = Vec::new();
        for (entrant, checkout) in entrants.into_iter().zip(&mut checkouts) {
            if let Some((path, stage)) = entrant {
                racing.push(Entrant { path, stage, checkout: checkout.take() });
            }
        }
        // Those of workers that were not started.
        rival_checkouts::discard(checkouts).await;
        watch_race(invocation, racing).await;
    }
    Ok(batch_output(outcomes))
}

/// One spawn of a batch before any of them starts.
enum Prepared {
    New(Box<PendingSpawn>),
    Repeated(SpawnOutcome),
}

/// Resolves the workers that a registered spawn names, and those that it has to wait for.
async fn prepare(
    invocation: &ToolInvocation,
    ticket: SpawnTicket,
    mut request: SpawnRequest,
    index: Option<usize>,
) -> Result<PendingSpawn, FunctionCallError> {
    let session = &invocation.session;
    refuse_external_tools(invocation, &request.assignment).await?;
    let contract = repeated::contract_of(&request);
    // Rivals have a checkout each and answer the same question on purpose.
    let footprint = if request.rival { None } else { Footprint::of(invocation, &request).await.map(Arc::new) };
    if let Some(footprint) = &footprint
        && let Some(predecessor) = unfinished_predecessor::find(session, &request.assignment, footprint).await
    {
        request.assignment.takes_over = Some(predecessor);
    }
    let mut prerequisites = Prerequisites::of(session, &ticket, &request.assignment)?;
    if let Some(footprint) = footprint {
        let writers = write_order::earlier_writers(session, &footprint).await;
        prerequisites.add_writers(session, &ticket, writers);
        ticket.writes(footprint);
    }
    Ok(PendingSpawn { request, contract, ticket, prerequisites, index })
}

/// Siblings can name each other in any order, so every name is registered before the first
/// reference is resolved, and every wait is known before the first worker starts.
async fn prepare_all(
    invocation: &ToolInvocation,
    requests: Vec<Result<SpawnRequest, FunctionCallError>>,
) -> Vec<Result<Prepared, FunctionCallError>> {
    enum Admitted {
        New(SpawnTicket, SpawnRequest),
        Repeated(SpawnOutcome),
    }
    // Every name has to be registered before the first reference is resolved.
    let mut admitted = Vec::with_capacity(requests.len());
    for request in requests {
        admitted.push(match request {
            Ok(request) => match repeated::find(&invocation.session, &request).await {
                Some(repeated) => Ok(Admitted::Repeated(repeated)),
                None => admit(invocation, &request).map(|ticket| Admitted::New(ticket, request)),
            },
            Err(error) => Err(error),
        });
    }
    let mut prepared = Vec::with_capacity(admitted.len());
    for (index, admitted) in admitted.into_iter().enumerate() {
        prepared.push(match admitted {
            Ok(Admitted::New(ticket, request)) => prepare(invocation, ticket, request, Some(index)).await
                .map(|pending| Prepared::New(Box::new(pending))),
            Ok(Admitted::Repeated(outcome)) => Ok(Prepared::Repeated(outcome)),
            Err(error) => Err(error),
        });
    }
    // Link all before judging any, because only the last link closes a cycle. Judge all before
    // refusing any, because a refused worker leaves the ledger and its cycle with it.
    let mut link_all = || prepared.iter_mut()
        .map(|entry| match entry {
            Ok(Prepared::New(pending)) => pending.link(),
            _ => Ok(()),
        })
        .collect::<Vec<_>>();
    // The first round only lets go of the writers' order where the caller asked for another one.
    drop(link_all());
    let links = link_all();
    prepared.into_iter().zip(links).map(|(entry, link)| entry.and_then(|entry| link.map(|()| entry))).collect()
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
    UnstartedSpawns::of(&invocation.session).admit(&path, repeated::contract_of(request))
        .ok_or_else(|| argument_refusal(already_queued(&request.task_name), SPAWN_TASK_NAME))
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Outcome {
    Spawned {
        result: Box<SpawnAgentResult>,
        #[serde(skip_serializing_if = "Option::is_none")]
        hook_feedback: Option<String>,
    },
    Queued {
        result: QueuedSpawn,
        #[serde(skip_serializing_if = "Option::is_none")]
        hook_feedback: Option<String>,
    },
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
