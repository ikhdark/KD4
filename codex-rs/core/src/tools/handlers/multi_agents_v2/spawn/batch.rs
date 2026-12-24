//! Direct spawn envelopes. Admission and rollback remain per child in the launch owner.
use super::*;
use crate::tools::handlers::ParsedFunctionArguments;
use crate::tools::handlers::deserialize_argument_value;
use crate::tools::hook_names::HookToolName;
use codex_protocol::tool_failure::ToolEffectsState;
use codex_tools::JsonToolOutput;
use futures::StreamExt;
use std::collections::HashSet;

fn decode_spawn(input: &JsonValue) -> Result<SpawnAgentArgs, FunctionCallError> {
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
            .chain(rows(&assignment["relevant_handles"]))
            .any(JsonValue::is_array)
        || rows(&assignment["prohibited_changes"])
            .any(|row| row.is_array() || rows(&row["scopes"]).any(JsonValue::is_array))
    {
        return Err(pre_effect_refusal(
            "spawn_agent_arguments",
            "Supply each spawn and its contract records as JSON objects, not positional arrays.",
        ));
    }
    deserialize_argument_value(input)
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
    let parsed = ParsedFunctionArguments::from_payload(&invocation.payload).ok_or_else(|| {
        FunctionCallError::RespondToModel("collab handler received unsupported payload".into())
    })?;
    let input = parsed.checked_value().map_err(|error| FunctionCallError::structured(error.clone()))?;
    let Some(items) = input.get("assignments") else {
        let args = decode_spawn(input)?;
        return handle_spawn_agent(&invocation, args, None).await.map(boxed_tool_output);
    };
    let Some(items) = items.as_array().filter(|items| {
        !items.is_empty() && input.as_object().is_some_and(|fields| fields.len() == 1)
    }) else {
        return Err(pre_effect_refusal(
            "spawn_agent_batch",
            "Supply only a nonempty assignments array or one single-spawn argument object.",
        ));
    };

    // The registry matches hooks once per tool invocation, not per array item.
    // Never substitute a list for a hooked worker's input or skip its post hook
    // on partial success. Single calls still run through the normal hook path.
    let hooks = invocation.session.hooks();
    let name = HookToolName::spawn_agent();
    if hooks.has_pre_tool_use_handler_for(name.name(), name.matcher_aliases())
        || !hooks.plan_post_tool_use(name.name(), name.matcher_aliases()).is_empty()
    {
        return Err(pre_effect_refusal(
            "spawn_agent_batch_hooks",
            "Spawn hooks require one direct call per assignment. No worker was launched.",
        ));
    }

    let mut names = HashSet::new();
    let requests = items.iter().map(|item| {
        let args = decode_spawn(item)?;
        if !names.insert(args.task_name.clone()) {
            return Err(pre_effect_refusal(
                "spawn_agent_task_name",
                "Repeated task_name in this batch; only the first occurrence is eligible.",
            ));
        }
        Ok(args)
    }).collect::<Vec<_>>();
    // Bound concurrent setup by configured capacity, not by inferred free slots.
    // The live reservation is still authoritative. No detached work or retries.
    let limit = invocation.step_context.turn.config.multi_agent_v2.child_capacity();
    let invocation = &invocation;
    let results = futures::stream::iter(requests.into_iter().enumerate())
        .map(|(index, request)| async move {
            let result = match request {
                Err(error) => Err(error),
                Ok(_) if invocation.cancellation_token.is_cancelled() => {
                    Err(FunctionCallError::structured(ToolFailure::no_effects(
                        ToolFailureCode::Cancelled,
                        "Spawn cancelled before this item started.",
                    )))
                }
                Ok(args) => handle_spawn_agent(invocation, args, Some(index)).await,
            };
            match result {
                Ok(result) => Outcome::Spawned { result: Box::new(result) },
                Err(error) => Outcome::Failed { tool_failure: Box::new(error.failure()) },
            }
        })
        .buffered(limit.max(1))
        .collect::<Vec<_>>()
        .await;
    Ok(batch_output(results))
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Outcome {
    Spawned { result: Box<SpawnAgentResult> },
    Failed { tool_failure: Box<ToolFailure> },
}

fn batch_output(results: Vec<Outcome>) -> Box<dyn ToolOutput> {
    let failures: Vec<_> = results.iter().filter_map(|result| match result {
        Outcome::Spawned { .. } => None,
        Outcome::Failed { tool_failure } => Some(tool_failure),
    }).collect();
    let success = failures.is_empty();
    let mut value = serde_json::json!({ "results": results });
    if !success {
        let mut failure = ToolFailure::new(
            ToolFailureCode::Failed,
            "Inspect results in input order. Never replay the batch or relaunch successes.",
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
    let mut model = value.clone();
    if let Some(rows) = model["results"].as_array_mut() {
        for result in rows.iter_mut().filter_map(|row| row.get_mut("result")) {
            *result = display::spawn(result.take());
        }
    }
    boxed_tool_output(JsonToolOutput::with_success(value, Some(success)).with_model_value(model))
}
