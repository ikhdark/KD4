//! What drives a run: the input, the model's replies and the facts of the recorded turn.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use codex_core::ScriptedInterruption;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::protocol::RolloutItem;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

use super::recording;

/// Observes a running cell. Its scripted form names no cell, see `expand_item`.
pub(super) const WAIT_TOOL: &str = "wait";
const EXEC_TOOL: &str = "exec";

/// Selects KD4's own prompt policy, like the models in daily use.
const DEFAULT_MODEL: &str = "gpt-6.3-astra";
const DEFAULT_CONTEXT_WINDOW: i64 = 258_400;

pub(super) struct TurnSource {
    pub(super) prompt: String,
    pub(super) model: ModelFacts,
    pub(super) steps: VecDeque<ModelStep>,
    /// Replies for worker threads by task name. A recording has none.
    pub(super) workers: BTreeMap<String, VecDeque<ModelStep>>,
    /// Set when the source is a recording.
    pub(super) recording: Option<Recording>,
}

pub(super) struct ModelFacts {
    pub(super) slug: String,
    pub(super) context_window: i64,
    pub(super) reasoning_effort: Option<String>,
    pub(super) model_messages: Option<codex_protocol::openai_models::ModelMessages>,
    /// Whether a later request can change the effort behind what was sent before.
    pub(super) takes_effort_updates: bool,
}

pub(super) struct ModelStep {
    pub(super) items: Vec<Value>,
    pub(super) end: ReplyEnd,
    /// How long the model takes before it sends this reply.
    pub(super) delay: Duration,
    /// What the user selects while the model works on this reply.
    pub(super) select_effort: Option<String>,
}

pub(super) enum ReplyEnd {
    /// Without usage, the run estimates it.
    Completed(Option<Usage>),
    Interrupted(ScriptedInterruption),
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Usage {
    pub(super) input_tokens: i64,
    #[serde(default)]
    pub(super) cached_input_tokens: i64,
    #[serde(default)]
    pub(super) output_tokens: i64,
    #[serde(default)]
    pub(super) reasoning_output_tokens: i64,
}

impl Usage {
    pub(super) fn wire(self) -> Value {
        json!({
            "input_tokens": self.input_tokens,
            "input_tokens_details": {"cached_tokens": self.cached_input_tokens},
            "output_tokens": self.output_tokens,
            "output_tokens_details": {"reasoning_tokens": self.reasoning_output_tokens},
            "total_tokens": self.input_tokens + self.output_tokens,
        })
    }
}

pub(super) struct Recording {
    pub(super) turn_id: String,
    pub(super) cwd: PathBuf,
    pub(super) approval_policy: Option<String>,
    pub(super) requests: usize,
    /// What the recorded turn added to its history after each request.
    pub(super) appended: VecDeque<Vec<Value>>,
    /// Recorded results by call ID.
    pub(super) outputs: HashMap<String, FunctionCallOutputPayload>,
    /// Arguments of the plan updates that each recorded call made.
    pub(super) plan_updates: HashMap<String, Vec<String>>,
    /// Records of earlier turns, for the ordinary history reconstruction.
    pub(super) prior: Vec<RolloutItem>,
    /// Records that point to payload files next to the recording. They are not read.
    pub(super) detached_records: usize,
}

impl TurnSource {
    pub(super) fn load(path: &Path, turn: Option<&str>) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("could not read {}", path.display()))?;
        if is_recording(path) {
            return recording::parse(&text, turn);
        }
        anyhow::ensure!(turn.is_none(), "--turn applies to a recorded rollout (.jsonl)");
        parse_script(&text).with_context(|| format!("invalid script {}", path.display()))
    }

    /// Whether a reply runs Code Mode. Workers only answer what a cell of the main thread started.
    pub(super) fn starts_cells(&self) -> bool {
        self.steps.iter().flat_map(|step| &step.items).any(|item| item["name"] == EXEC_TOOL)
    }
}

pub(super) fn is_recording(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "jsonl")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Script {
    prompt: String,
    responses: Vec<Value>,
    #[serde(default)]
    workers: BTreeMap<String, Vec<Value>>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    context_window: Option<i64>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    model_messages: Option<codex_protocol::openai_models::ModelMessages>,
    #[serde(default)]
    takes_effort_updates: Option<bool>,
}

/// A reply that says how it ends, with at most one of the three ends. It completes without one.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptedStep {
    items: Vec<Value>,
    usage: Option<Usage>,
    close: Option<Value>,
    error: Option<WireError>,
    #[serde(default)]
    delay_ms: u64,
    select_effort: Option<String>,
}

/// The wire `error` event without its type.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireError {
    status: u16,
    error: serde_json::Map<String, Value>,
    #[serde(default)]
    headers: serde_json::Map<String, Value>,
}

const LOST_CONNECTION: &str = "drop";

/// Refuses what it does not know: a reply whose end was ignored would complete instead.
fn parse_step(response: Value) -> anyhow::Result<ModelStep> {
    if let Value::Array(items) = response {
        return Ok(ModelStep { items, end: ReplyEnd::Completed(None), delay: Duration::ZERO, select_effort: None });
    }
    let ScriptedStep { items, usage, close, error, delay_ms, select_effort } = serde_json::from_value(response)?;
    let end = match (usage, close, error) {
        (usage, None, None) => ReplyEnd::Completed(usage),
        (None, Some(close), None) => ReplyEnd::Interrupted(parse_close(&close)?),
        (None, None, Some(WireError { status, error, headers })) => {
            anyhow::ensure!((400..=599).contains(&status), "status {status} is not an error");
            let members = [
                ("status", json!(status)),
                ("error", Value::Object(error)),
                ("headers", Value::Object(headers)),
            ];
            ReplyEnd::Interrupted(ScriptedInterruption::Error(
                members.into_iter().map(|(name, value)| (name.to_string(), value)).collect(),
            ))
        }
        _ => anyhow::bail!("give at most one of \"usage\", \"close\" and \"error\" next to \"items\""),
    };
    Ok(ModelStep { items, end, delay: Duration::from_millis(delay_ms), select_effort })
}

fn parse_close(close: &Value) -> anyhow::Result<ScriptedInterruption> {
    if close == LOST_CONNECTION {
        return Ok(ScriptedInterruption::Dropped);
    }
    // The codes that RFC 6455 and its registry allow in a close frame, and its name for none.
    match close.as_u64().and_then(|code| u16::try_from(code).ok()) {
        Some(1005) => Ok(ScriptedInterruption::Close(None)),
        Some(code @ (1000..=1003 | 1007..=1013 | 3000..=4999)) => {
            Ok(ScriptedInterruption::Close(Some(code)))
        }
        _ => anyhow::bail!("\"close\" is {close}, but must be a code that a close frame can carry, or \"{LOST_CONNECTION}\""),
    }
}

fn parse_script(text: &str) -> anyhow::Result<TurnSource> {
    let script: Script = serde_json::from_str(text)?;
    let steps = expand_steps(script.responses, "")?;
    let workers = script
        .workers
        .into_iter()
        .map(|(name, replies)| {
            let steps = expand_steps(replies, &format!("{name}_"))?;
            Ok((name, steps))
        })
        .collect::<anyhow::Result<_>>()?;
    Ok(TurnSource {
        prompt: script.prompt,
        model: ModelFacts {
            slug: script.model.unwrap_or_else(|| DEFAULT_MODEL.to_string()),
            context_window: script.context_window.unwrap_or(DEFAULT_CONTEXT_WINDOW),
            reasoning_effort: script.reasoning_effort,
            model_messages: script.model_messages,
            takes_effort_updates: script.takes_effort_updates.unwrap_or(true),
        },
        steps,
        workers,
        recording: None,
    })
}

/// `thread` keeps the identities of different threads apart. It is empty for the main one.
fn expand_steps(
    responses: Vec<Value>,
    thread: &str,
) -> anyhow::Result<VecDeque<ModelStep>> {
    responses
        .into_iter()
        .enumerate()
        .map(|(step, response)| {
            let ModelStep { items, end, delay, select_effort } =
                parse_step(response).with_context(|| format!("{thread}responses/{step}"))?;
            let items = items
                .into_iter()
                .enumerate()
                .map(|(index, item)| expand_item(item, thread, step, index))
                .collect::<anyhow::Result<_>>()?;
            Ok(ModelStep { items, end, delay, select_effort })
        })
        .collect()
}
fn expand_item(item: Value, thread: &str, step: usize, index: usize) -> anyhow::Result<Value> {
    let place = format!("{thread}responses/{step}/{index}");
    let Value::Object(mut item) = item else {
        anyhow::bail!("{place} is not an object");
    };
    if item.contains_key("type") {
        let kind = item["type"].as_str().unwrap_or_default().to_string();
        item.entry("id").or_insert_with(|| json!(format!("item_{thread}{step}_{index}")));
        if matches!(kind.as_str(), "function_call" | "custom_tool_call") {
            item.entry("call_id").or_insert_with(|| json!(format!("call_{thread}{step}_{index}")));
        }
        return Ok(Value::Object(item));
    }
    let shorthand = (item.len() == 1).then(|| item.into_iter().next()).flatten();
    match shorthand {
        Some((key, Value::String(text))) if key == EXEC_TOOL => Ok(json!({
            "type": "custom_tool_call",
            "id": format!("item_{thread}{step}_{index}"),
            "call_id": format!("call_{thread}{step}_{index}"),
            "name": EXEC_TOOL,
            "input": text,
        })),
        Some((key, Value::String(text))) if key == "answer" || key == "say" => Ok(json!({
            "type": "message",
            "id": format!("msg_{thread}{step}_{index}"),
            "role": "assistant",
            "phase": if key == "answer" { "final_answer" } else { "commentary" },
            "content": [{"type": "output_text", "text": text}],
        })),
        // The run adds the ID of the running cell, which no script can know.
        Some((key, Value::Object(arguments))) if key == WAIT_TOOL => Ok(json!({
            "type": "function_call",
            "id": format!("item_{thread}{step}_{index}"),
            "call_id": format!("call_{thread}{step}_{index}"),
            "name": WAIT_TOOL,
            "arguments": Value::Object(arguments).to_string(),
        })),
        _ => anyhow::bail!(
            "{place} must have a \"type\" or be exactly one of {{\"exec\": text}}, {{\"wait\": {{}}}}, {{\"answer\": text}}, {{\"say\": text}}"
        ),
    }
}
