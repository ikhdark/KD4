//! Reads one turn of a recorded rollout into the replies and expectations of a run.
//!
//! Only the rollout file itself is read. Payload files belong to the home that
//! wrote it, and response items are always stored inline.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::PathBuf;

use anyhow::Context;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::RolloutLine;
use serde_json::Value;

use super::source::ModelFacts;
use super::source::ModelStep;
use super::source::Recording;
use super::source::ReplyEnd;
use super::source::TurnSource;
use super::source::Usage;

/// Local bookkeeping that a Responses output item does not carry.
const LOCAL_ITEM_FIELDS: [&str; 3] =
    ["internal_chat_message_metadata_passthrough", "turn_id", "sampling_request_id"];
/// Identity prefix of the user's own message, as opposed to context the harness adds.
const USER_MESSAGE_ID_PREFIX: &str = "msg_user_";

#[derive(Default)]
struct RecordedRequest {
    produced: Vec<Value>,
    appended: Vec<Value>,
    usage: Option<Usage>,
}

pub(super) fn parse(text: &str, turn: Option<&str>) -> anyhow::Result<TurnSource> {
    let lines: Vec<Value> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .enumerate()
        .map(|(index, line)| {
            serde_json::from_str(line).with_context(|| format!("rollout line {}", index + 1))
        })
        .collect::<anyhow::Result<_>>()?;
    let (turn_id, start) = select_turn(&lines, turn)?;
    let end = lines[start + 1..]
        .iter()
        .position(|line| started_turn(line).is_some())
        .map_or(lines.len(), |offset| start + 1 + offset);
    let turn_lines = &lines[start..end];

    let context = turn_lines
        .iter()
        .find(|line| line["type"] == "turn_context")
        .map(|line| &line["payload"])
        .context("the recorded turn has no turn_context, so its model and folder are unknown")?;
    let cwd = context["cwd"].as_str().context("the recorded turn has no working folder")?;
    let model = ModelFacts {
        slug: context["model"].as_str().context("the recorded turn has no model")?.to_string(),
        context_window: turn_lines[0]["payload"]["model_context_window"]
            .as_i64()
            .context("the recorded turn has no context window")?,
        reasoning_effort: context["effort"].as_str().map(str::to_owned),
        takes_effort_updates: true,
        model_messages: None,
    };

    let mut prompt = None;
    let mut plan_updates: HashMap<String, BTreeMap<usize, String>> = HashMap::new();
    let mut detached_records = 0;
    let mut requests: Vec<RecordedRequest> = Vec::new();
    let mut last_request = None;
    for line in turn_lines {
        let payload = &line["payload"];
        match line["type"].as_str().unwrap_or_default() {
            "context_replay" if payload["capture"]["has_sampling_boundary"] == true => {
                // A retry sends the same request again and gets one recorded reply.
                let request = payload["sampling_request_id"].as_str();
                if request != last_request {
                    last_request = request;
                    requests.push(RecordedRequest::default());
                }
            }
            "response_item" => {
                let item = strip_local_fields(payload);
                match requests.last_mut() {
                    Some(request) if is_model_output(&item) => request.produced.push(item),
                    Some(request) => request.appended.push(item),
                    None if prompt.is_none() => prompt = user_text(&item),
                    None => {}
                }
            }
            "rollout_payload_artifact" => detached_records += 1,
            "event_msg" => match payload["type"].as_str().unwrap_or_default() {
                "token_count" => {
                    if let Some(request) = requests.last_mut()
                        && let Some(usage) = last_usage(payload)
                    {
                        request.usage = Some(usage);
                    }
                }
                "item_completed" => {
                    if let Some((call_id, ordinal, arguments)) = plan_update(&payload["item"]) {
                        plan_updates.entry(call_id).or_default().insert(ordinal, arguments);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    anyhow::ensure!(!requests.is_empty(), "the recorded turn sent no request");

    let mut outputs = HashMap::new();
    let mut steps = VecDeque::new();
    let mut appended = VecDeque::new();
    let recorded_requests = requests.len();
    for request in requests {
        // The request that an interruption or the end of the file cut off has no reply.
        if request.produced.is_empty() {
            break;
        }
        for item in &request.appended {
            if is_tool_output(item)
                && let Some(call_id) = item["call_id"].as_str()
            {
                let output: FunctionCallOutputPayload = serde_json::from_value(item["output"].clone())
                    .with_context(|| format!("recorded output of {call_id}"))?;
                outputs.insert(call_id.to_string(), output);
            }
        }
        steps.push_back(ModelStep {
            items: request.produced,
            end: ReplyEnd::Completed(request.usage),
            delay: std::time::Duration::ZERO,
            select_effort: None,
        });
        appended.push_back(request.appended);
    }
    Ok(TurnSource {
        prompt: prompt.context("the recorded turn has no user text")?,
        model,
        steps,
        workers: Default::default(),
        recording: Some(Recording {
            turn_id,
            cwd: PathBuf::from(cwd),
            approval_policy: context["approval_policy"].as_str().map(str::to_owned),
            requests: recorded_requests,
            appended,
            outputs,
            plan_updates: plan_updates
                .into_iter()
                .map(|(call_id, updates)| (call_id, updates.into_values().collect()))
                .collect(),
            prior: prior_items(&lines[..start])?,
            detached_records,
        }),
    })
}

fn started_turn(line: &Value) -> Option<&str> {
    (line["type"] == "event_msg" && line["payload"]["type"] == "task_started")
        .then(|| line["payload"]["turn_id"].as_str())
        .flatten()
}

fn select_turn(lines: &[Value], turn: Option<&str>) -> anyhow::Result<(String, usize)> {
    let turns: Vec<(&str, usize)> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| Some((started_turn(line)?, index)))
        .collect();
    let selected = match turn {
        Some(turn) => turns.iter().find(|(id, _)| *id == turn),
        None if turns.len() == 1 => turns.first(),
        None => None,
    };
    let (id, index) = selected.with_context(|| {
        let known = turns.iter().map(|(id, _)| *id).collect::<Vec<_>>().join(", ");
        format!("choose one recorded turn with --turn; the recording has: {known}")
    })?;
    Ok(((*id).to_string(), *index))
}

/// Earlier turns go through the same reconstruction as a fork of that thread.
fn prior_items(lines: &[Value]) -> anyhow::Result<Vec<RolloutItem>> {
    if !lines.iter().any(|line| started_turn(line).is_some()) {
        return Ok(Vec::new());
    }
    lines
        .iter()
        .filter(|line| line["type"] != "rollout_payload_artifact" && line["type"] != "session_meta")
        .map(|line| {
            serde_json::from_value::<RolloutLine>(line.clone())
                .map(|line| line.item)
                .context("an earlier turn has a record this build cannot read")
        })
        .collect()
}

fn strip_local_fields(item: &Value) -> Value {
    let mut item = item.clone();
    if let Some(fields) = item.as_object_mut() {
        for name in LOCAL_ITEM_FIELDS {
            fields.remove(name);
        }
    }
    item
}

pub(super) fn is_tool_output(item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some("function_call_output" | "custom_tool_call_output" | "tool_search_output")
    )
}

pub(super) fn is_model_output(item: &Value) -> bool {
    match item["type"].as_str() {
        Some("message") => item["role"] == "assistant",
        Some("reasoning" | "function_call" | "custom_tool_call" | "tool_search_call") => true,
        _ => false,
    }
}

fn user_text(item: &Value) -> Option<String> {
    let own = item["type"] == "message"
        && item["role"] == "user"
        && item["id"].as_str().is_some_and(|id| id.starts_with(USER_MESSAGE_ID_PREFIX));
    own.then(|| {
        item["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    })
}

fn last_usage(event: &Value) -> Option<Usage> {
    let usage = event["info"].get("last_token_usage")?;
    let count = |name: &str| usage[name].as_i64().unwrap_or(0);
    Some(Usage {
        input_tokens: count("input_tokens"),
        cached_input_tokens: count("cached_input_tokens"),
        output_tokens: count("output_tokens"),
        reasoning_output_tokens: count("reasoning_output_tokens"),
    })
}

/// The owning model call, position and arguments of one successful plan update.
fn plan_update(item: &Value) -> Option<(String, usize, String)> {
    let arguments = &item["arguments"];
    if item["tool"] != "code_mode_tool_call"
        || arguments["tool_name"] != "update_plan"
        || item["success"] != true
    {
        return None;
    }
    let ordinal = arguments["runtime_tool_call_id"].as_str()?.rsplit('-').next()?.parse().ok()?;
    let record: Value = serde_json::from_str(item["content_items"][0]["text"].as_str()?).ok()?;
    Some((
        arguments["parent_call_id"].as_str()?.to_string(),
        ordinal,
        record["payload"]["arguments"].as_str()?.to_string(),
    ))
}
