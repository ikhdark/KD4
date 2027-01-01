//! The JSON document of a run: what was seen, shaped so that pointers and values stay the same.

use std::collections::BTreeMap;

use codex_protocol::protocol::ReplayDisposition;
use serde_json::Value;
use serde_json::json;

use super::DOCUMENT_SCHEMA;
use super::ToolSource;
use super::end_value;
use super::normalize::Normalizer;
use super::normalize::digest;
use super::normalize::shown;
use super::recording::is_model_output;
use super::recording::is_tool_output;
use super::tool_side::ToolLog;

const REAL_TOOLS: &str = "Real tools ran in the workspace. Calls whose arguments name a path outside it were refused. Commands had no operating system sandbox, so a program could still reach other files or the network.";
const RECORDED_TOOLS: &str = "No tool ran. Accepted calls used recorded results, and only their plan updates were applied to the real plan. File changes of the recorded turn were not repeated, so checks that depend on them saw none.";
const NESTED_CALL_TOOL: &str = "code_mode_tool_call";
/// Request members that identify one run or connection.
const RUN_IDENTITY_FIELDS: [&str; 4] =
    ["client_metadata", "previous_response_id", "prompt_cache_key", "type"];
/// Request members with an own digest.
const SEPARATE_FIELDS: [&str; 3] = ["input", "instructions", "tools"];
/// Diagnostic members that name one run or measure time.
const RUN_FACTS: [&str; 9] = [
    "call_id",
    "elapsed_ms",
    "operation_id",
    "physical_attempt_id",
    "response_id",
    "sampling_request_id",
    "since_full_upload_ms",
    "turn_id",
    "version",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EndState {
    Completed,
    Failed,
    Aborted,
    ApprovalRequested,
    InputRequested,
    Diverged,
    ScriptExhausted,
    TimedOut,
}

impl EndState {
    pub(super) fn finished(self) -> bool {
        self == Self::Completed
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Aborted => "aborted",
            Self::ApprovalRequested => "approval_requested",
            Self::InputRequested => "input_requested",
            Self::Diverged => "diverged",
            Self::ScriptExhausted => "script_exhausted",
            Self::TimedOut => "timed_out",
        }
    }
}

/// The document of a run that could not report anything itself.
pub(super) fn unavailable(end: EndState, detail: &str) -> Value {
    json!({"schema": DOCUMENT_SCHEMA, "end": end_value(end, Some(detail.to_string()), None)})
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RequestKind {
    Sampling,
    Compaction,
}

#[derive(Default)]
struct Call {
    request: Option<usize>,
    tool: String,
    input: String,
    output: Option<String>,
    /// By position in the cell. Not normalized yet, because parallel calls end in any order.
    nested: BTreeMap<usize, NestedCall>,
}

struct NestedCall {
    tool: Value,
    arguments: Value,
    success: Value,
    result: String,
}

/// Everything observed so far.
pub(super) struct Observed {
    normalizer: Normalizer,
    previous_input: Vec<Value>,
    /// The latest request as it was sent, with its run identities.
    previous_body: Value,
    prompt: Value,
    requests: Vec<Value>,
    sampling_requests: usize,
    compactions: usize,
    call_order: Vec<String>,
    calls: BTreeMap<String, Call>,
    notices: Vec<Value>,
    answers: Vec<Value>,
    warnings: Vec<String>,
    plan: Value,
}

/// The members that do not begin with exactly the bytes that the request before sent for them. Of
/// the input, that is everything but its closing bracket: what was sent can stay cached only then.
fn changed_bytes(before: &Value, now: &Value) -> Vec<String> {
    let names = before.as_object().into_iter().chain(now.as_object()).flat_map(|members| members.keys());
    let changed = names.filter(|name| {
        let (before, now) = (before[name.as_str()].to_string(), now[name.as_str()].to_string());
        if *name == "input" { !now.starts_with(before.strip_suffix(']').unwrap_or(&before)) } else { before != now }
    });
    changed.cloned().collect::<std::collections::BTreeSet<_>>().into_iter().collect()
}

impl Observed {
    pub(super) fn new(normalizer: Normalizer) -> Self {
        Self {
            normalizer,
            previous_input: Vec::new(),
            previous_body: Value::Null,
            prompt: Value::Null,
            requests: Vec::new(),
            sampling_requests: 0,
            compactions: 0,
            call_order: Vec::new(),
            calls: BTreeMap::new(),
            notices: Vec::new(),
            answers: Vec::new(),
            warnings: Vec::new(),
            plan: Value::Null,
        }
    }

    pub(super) fn sampling_requests(&self) -> usize {
        self.sampling_requests
    }

    pub(super) fn request(&mut self, kind: RequestKind, body: &Value) {
        let changed_bytes = (!self.previous_body.is_null()).then(|| changed_bytes(&self.previous_body, body));
        self.previous_body = body.clone();
        let mut body = body.clone();
        if let Some(fields) = body.as_object_mut() {
            fields.retain(|name, _| !RUN_IDENTITY_FIELDS.contains(&name.as_str()));
        }
        let body = self.normalizer.value(&body);
        let input = body["input"].as_array().cloned().unwrap_or_default();
        let settings: serde_json::Map<String, Value> = body
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(name, _)| !SEPARATE_FIELDS.contains(&name.as_str()))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        let kept = input.iter().zip(&self.previous_input).take_while(|(new, old)| new == old).count();
        // A model takes its tools either as a request member or as history items.
        let tools: Vec<&Value> = std::iter::once(&body)
            .chain(input.iter().filter(|item| item["type"] == "additional_tools"))
            .filter_map(|holder| holder["tools"].as_array())
            .flatten()
            .collect();
        let prompt = json!({
            "instructions_sha256": body["instructions"].as_str().map(digest),
            "tools_sha256": digest(&json!(tools).to_string()),
            "tools": tools.iter().flat_map(|tool| tool_names(tool)).collect::<Vec<_>>(),
            "settings": settings,
        });
        let digested = json!([&prompt, &input]).to_string();
        self.requests.push(json!({
            "index": self.requests.len(),
            "kind": match kind {
                RequestKind::Sampling => "sampling",
                RequestKind::Compaction => "compaction",
            },
            "sha256": digest(&digested),
            "input_items": input.len(),
            "history_rewritten": kept < self.previous_input.len(),
            "prompt_changed": !self.prompt.is_null() && self.prompt != prompt,
            "changed_bytes": changed_bytes,
            "new_items": input[kept..].iter().map(shown_item).collect::<Vec<_>>(),
        }));
        match kind {
            RequestKind::Sampling => self.sampling_requests += 1,
            RequestKind::Compaction => self.compactions += 1,
        }
        if self.prompt.is_null() {
            self.prompt = prompt;
        }
        self.previous_input = input;
    }

    /// How the source ends its reply to the latest request.
    pub(super) fn reply_end(&mut self, end: String) {
        if let Some(request) = self.requests.last_mut() {
            request["reply_end"] = Value::String(end);
        }
    }

    /// One item that the turn added to its history.
    pub(super) fn history_item(&mut self, item: &Value, harness_context: bool) {
        let text = self.normalizer.text(&item_text(item));
        // The request whose reply led to this item, as its index in `/requests/items`.
        let request = self.requests.len().checked_sub(1);
        let call_id = item["call_id"].as_str().unwrap_or_default();
        if is_tool_output(item) {
            if let Some(call) = self.calls.get_mut(call_id) {
                call.output = Some(text);
            }
        } else if item["type"] == "message" && is_model_output(item) {
            self.answers.push(json!({"request": request, "phase": item["phase"], "text": text}));
        } else if is_model_output(item) && !call_id.is_empty() {
            self.call_order.push(call_id.to_string());
            let call = self.calls.entry(call_id.to_string()).or_default();
            call.request = request;
            call.tool = item["name"].as_str().unwrap_or_default().to_string();
            call.input = text;
        } else if item["type"] == "message" && !harness_context && request.is_some() {
            self.notices.push(json!({"after_request": request, "role": item["role"], "text": shown(&text)}));
        }
    }

    /// One completed turn item. Only calls made by a Code Mode cell matter here.
    pub(super) fn completed_item(&mut self, item: &Value) {
        let arguments = &item["arguments"];
        if item["tool"] != NESTED_CALL_TOOL {
            return;
        }
        let (Some(parent), Some(ordinal)) = (
            arguments["parent_call_id"].as_str(),
            arguments["runtime_tool_call_id"]
                .as_str()
                .and_then(|id| id.rsplit('-').next())
                .and_then(|ordinal| ordinal.parse().ok()),
        ) else {
            return;
        };
        let record: Value = item["content_items"][0]["text"]
            .as_str()
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or_default();
        let result = match &record["result"] {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        let nested = NestedCall {
            tool: arguments["tool_name"].clone(),
            arguments: call_arguments(&record["payload"]),
            success: item["success"].clone(),
            result,
        };
        self.calls.entry(parent.to_string()).or_default().nested.insert(ordinal, nested);
    }

    pub(super) fn plan(&mut self, plan: &Value) {
        self.plan = self.normalizer.value(plan);
    }

    pub(super) fn warning(&mut self, text: &str) {
        self.warnings.push(self.normalizer.text(text));
    }

    /// The requests alone, for a thread whose events the run does not follow.
    pub(super) fn into_requests(self) -> Value {
        json!({
            "count": self.sampling_requests,
            "compactions": self.compactions,
            "items": self.requests,
        })
    }

    pub(super) fn into_document(self, facts: RunFacts) -> Value {
        let Self { normalizer, calls: mut by_id, .. } = self;
        let calls: Vec<Value> = self
            .call_order
            .iter()
            .filter_map(|call_id| by_id.remove(call_id))
            .map(|call| {
                let nested: Vec<Value> = call
                    .nested
                    .into_values()
                    .map(|nested| {
                        json!({
                            "tool": nested.tool,
                            "arguments": normalizer.value(&nested.arguments),
                            "success": nested.success,
                            "result": shown(&normalizer.text(&nested.result)),
                        })
                    })
                    .collect();
                json!({
                    "request": call.request,
                    "tool": call.tool,
                    "input": shown(&call.input),
                    "output": call.output.as_deref().map(shown),
                    "output_sha256": call.output.as_deref().map(digest),
                    "nested": nested,
                })
            })
            .collect();
        let diagnostics = |wanted: &[&str]| -> Vec<Value> {
            facts
                .diagnostics
                .iter()
                .filter(|row| row["kind"].as_str().is_some_and(|kind| wanted.contains(&kind)))
                .map(|row| {
                    let mut row = normalizer.value(row);
                    if let Some(data) = row["data"].as_object_mut() {
                        data.retain(|name, _| !RUN_FACTS.contains(&name.as_str()));
                    }
                    row
                })
                .collect()
        };
        json!({
            "schema": DOCUMENT_SCHEMA,
            "end": end_value(facts.end, facts.detail.map(|detail| normalizer.text(&detail)), facts.replay_disposition),
            "source": {
                "kind": if facts.recording.is_some() { "recording" } else { "script" },
                "model": facts.model,
                "replies_unused": facts.replies_unused,
            },
            "prompt": self.prompt,
            "requests": {
                "count": self.sampling_requests,
                "compactions": self.compactions,
                "worker_requests_refused": facts.worker_requests_refused,
                "items": self.requests,
            },
            "workers": facts.workers,
            "tools": {
                "mode": match facts.tools {
                    ToolSource::Real => "real",
                    ToolSource::Recorded => "recorded",
                },
                "note": match facts.tools {
                    ToolSource::Real => REAL_TOOLS,
                    ToolSource::Recorded => RECORDED_TOOLS,
                },
                "count": calls.len(),
                "calls": calls,
                "refused": facts.tool_log.refused.iter().map(|(tool, reason)| {
                    json!({"tool": tool, "reason": normalizer.text(reason)})
                }).collect::<Vec<_>>(),
                "plan_updates_applied": facts.tool_log.plan_updates_applied,
                "plan_update_errors": facts.tool_log.plan_update_errors.iter()
                    .map(|error| normalizer.text(error)).collect::<Vec<_>>(),
            },
            "plan": self.plan,
            "steering": {
                "fired": diagnostics(&["steering"]),
                "notices": self.notices,
            },
            // Streams that stopped the turn. `/requests/items` also shows the ones it continued from.
            "interruptions": diagnostics(&["sampling_stream_interrupted", "client_only_stream_interrupted"]),
            "gates": diagnostics(&["terminal_generation", "terminal_tool_call_refused"]),
            "relief": diagnostics(&["context_pressure_relief", "context_relief_outcome"]),
            "warnings": self.warnings,
            "answers": self.answers,
            "final_answer": facts.final_answer.map(|answer| normalizer.text(&answer)),
            "stop_cause": facts.stop_cause,
            "completion_assessment": normalizer.value(&facts.completion_assessment),
            "recording": facts.recording,
        })
    }
}

/// What is known once the turn has ended.
pub(super) struct RunFacts {
    pub(super) end: EndState,
    pub(super) detail: Option<String>,
    pub(super) replay_disposition: Option<ReplayDisposition>,
    pub(super) model: String,
    pub(super) tools: ToolSource,
    pub(super) tool_log: ToolLog,
    pub(super) replies_unused: usize,
    pub(super) workers: Value,
    pub(super) worker_requests_refused: usize,
    pub(super) diagnostics: Vec<Value>,
    pub(super) final_answer: Option<String>,
    pub(super) stop_cause: Value,
    pub(super) completion_assessment: Value,
    pub(super) recording: Option<Value>,
}

/// Text of an item as the model reads or wrote it.
pub(super) fn item_text(item: &Value) -> String {
    let body = match item["type"].as_str() {
        Some("message") => &item["content"],
        Some("function_call_output" | "custom_tool_call_output") => &item["output"],
        Some("function_call") => &item["arguments"],
        Some("custom_tool_call") => &item["input"],
        _ => item,
    };
    match body {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(|part| part["text"].as_str().map_or_else(|| part.to_string(), str::to_owned))
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

fn shown_item(item: &Value) -> Value {
    let text = item_text(item);
    json!({
        "type": item["type"],
        "role": item["role"],
        "bytes": text.len(),
        "sha256": digest(&text),
        "text": shown(&text),
    })
}

fn call_arguments(payload: &Value) -> Value {
    match payload["arguments"].as_str().or_else(|| payload["input"].as_str()) {
        Some(text) => serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string())),
        None => payload.clone(),
    }
}

/// A namespace is listed by its members, because those are what the model calls.
fn tool_names(tool: &Value) -> Vec<String> {
    let name = tool["name"].as_str().or_else(|| tool["type"].as_str()).unwrap_or_default();
    match tool["tools"].as_array() {
        Some(members) => members
            .iter()
            .flat_map(tool_names)
            .map(|member| format!("{name}.{member}"))
            .collect(),
        None => vec![name.to_string()],
    }
}
