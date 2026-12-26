//! Claude persists some call-started rows before their assistant blocks.
//! Match the three streams by tool use ID; message timestamps are not starts.

use super::*;

#[derive(Default)]
pub(super) struct Claude {
    prompt: String,
    prompts: BTreeMap<String, String>,
    calls: BTreeMap<String, Tool>,
    requests: BTreeMap<String, Api>,
}

#[derive(Default)]
struct Tool {
    emitted: Option<(At, Value)>,
    started: Option<(At, Value)>,
    result: Option<(At, Value)>,
    ambiguous: bool,
}

#[derive(Default)]
struct Api {
    start: Option<At>,
    start_ms: Option<i64>,
    turn: String,
    response: Option<At>,
    response_ms: Option<i64>,
    request_id: String,
    ambiguous: bool,
}

fn shell(name: &str) -> bool {
    matches!(name, "PowerShell" | "Bash")
}

fn input(v: &Value) -> Value {
    let name = key(&v["name"]);
    json!({"name":name, "command":if shell(name) { id(&v["input"]["command"]) } else { None }})
}

impl Session {
    pub(super) fn claude(&mut self, at: At, row: &Value, report: &mut Report) {
        let session = key(&row["sessionId"]);
        if !session.is_empty() {
            if !self.facts["session_id"].is_null() && self.facts["session_id"] != session {
                report.gap(at, "conflicting_session", session);
                return;
            }
            self.facts["session_id"] = session.into();
        }
        if let Some(agent) = id(&row["agentId"]) {
            if !self.bind(at, agent, report) {
                return;
            }
            self.facts["parent_thread_id"] = session.into();
        }
        if let Some(worker) = row["isSidechain"].as_bool() {
            self.facts["worker"] = (worker || self.facts["worker"] == true).into();
        }
        if let Some(cwd) = id(&row["cwd"]) {
            self.facts["cwd"] = cwd.into();
        }
        let data = &mut self.claude;
        let stamp = millis(&row["timestamp"]);
        let message = &row["message"];
        let content = message["content"].as_array().map_or(&[][..], Vec::as_slice);
        match key(&row["type"]) {
            "api-request" => {
                let Some(request) = id(&row["id"]) else {
                    report.gap(at, "missing_request_id", "");
                    return;
                };
                let api = data.requests.entry(request.to_owned()).or_default();
                if api.start.replace(at).is_some() {
                    api.ambiguous = true;
                    report.gap(at, "duplicate_api_request", request);
                }
                api.start_ms = stamp;
                api.turn.clone_from(&data.prompt);
                report.count("api_request_records");
            }
            "call-started" => {
                let Some(tool) = data.tool(at, &row["toolUseId"], report) else {
                    return;
                };
                let start =
                    json!({"input":input(row), "prompt_uuid":id(&row["promptUuid"]), "time":stamp});
                if tool.started.replace((at, start)).is_some() {
                    tool.ambiguous = true;
                    report.gap(at, "duplicate_claude_start", key(&row["toolUseId"]));
                }
                if shell(key(&row["name"])) {
                    report.count("command_starts");
                }
            }
            "assistant" => {
                let mut turn = data.prompt.clone();
                if let Some(r) = id(&row["requestRef"]) {
                    let api = data.requests.entry(r.to_owned()).or_default();
                    let provider = key(&row["requestId"]);
                    if !api.request_id.is_empty() && api.request_id != provider {
                        api.ambiguous = true;
                        report.gap(at, "conflicting_api_response", r);
                    }
                    api.request_id = provider.to_owned();
                    if api.response_ms.is_none() || stamp >= api.response_ms {
                        api.response = Some(at);
                        api.response_ms = stamp;
                    }
                    if !api.turn.is_empty() {
                        turn.clone_from(&api.turn);
                    }
                } else {
                    report.gap(at, "assistant_without_request_ref", key(&message["id"]));
                }
                for item in content.iter().filter(|v| v["type"] == "tool_use") {
                    let Some(tool) = data.tool(at, &item["id"], report) else {
                        continue;
                    };
                    let emitted = json!({"input":input(item), "uuid":id(&row["uuid"]), "turn":turn,
                        "cell":id(&message["id"]), "request":id(&row["requestRef"]), "cwd":id(&row["cwd"])});
                    if tool.emitted.replace((at, emitted)).is_some() {
                        tool.ambiguous = true;
                        report.gap(at, "duplicate_claude_call", key(&item["id"]));
                    }
                }
                let mut settings = fields(
                    row,
                    &["requestedModel", "effort", "perTurnEffort", "version"],
                );
                settings["model"] = json!(id(&message["model"]));
                self.settings(&turn, at, settings);
            }
            "user" => {
                let mut results = content
                    .iter()
                    .filter(|v| v["type"] == "tool_result")
                    .peekable();
                if results.peek().is_none() {
                    if let Some(prompt) = id(&row["turnPromptId"]).or_else(|| id(&row["promptId"]))
                    {
                        data.prompt = prompt.to_owned();
                        if let Some(uuid) = id(&row["uuid"]) {
                            data.prompts.insert(uuid.to_owned(), prompt.to_owned());
                        }
                    }
                    return;
                }
                let single = results.clone().count() == 1;
                for item in results {
                    let Some(tool) = data.tool(at, &item["tool_use_id"], report) else {
                        continue;
                    };
                    let detail = if single {
                        &row["toolUseResult"]
                    } else {
                        &Value::Null
                    };
                    let result = json!({"time":stamp, "turn":id(&row["promptId"]), "cwd":id(&row["cwd"]),
                        "assistant":id(&row["sourceToolAssistantUUID"]), "error":item["is_error"].as_bool(),
                        "interrupted":detail["interrupted"] == true, "live":!detail["backgroundTaskId"].is_null(),
                        "exit_code":detail["exitCode"].as_i64()});
                    if tool.result.replace((at, result)).is_some() {
                        tool.ambiguous = true;
                        report.gap(at, "duplicate_claude_result", key(&item["tool_use_id"]));
                    }
                }
            }
            _ => {}
        }
    }
}

impl Claude {
    fn tool(&mut self, at: At, value: &Value, report: &mut Report) -> Option<&mut Tool> {
        if let Some(tool) = id(value) {
            Some(self.calls.entry(tool.to_owned()).or_default())
        } else {
            report.gap(at, "missing_tool_use_id", "");
            None
        }
    }

    pub(super) fn finish(self, thread: &str, report: &mut Report) {
        for (request, api) in self.requests {
            let Some(start) = api.start else {
                if let Some(loc) = api.response {
                    report.gap(loc, "response_without_api_request", &request);
                }
                continue;
            };
            if api.ambiguous
                || api.request_id.is_empty()
                || api.response.is_none()
                || api.turn.is_empty()
                || thread.is_empty()
            {
                report.gap(start, "api_request_without_unique_response", &request);
                continue;
            }
            if !matches!((api.start_ms, api.response_ms), (Some(a),Some(b)) if a <= b) {
                report.gap(start, "invalid_request_timestamps", &request);
                continue;
            }
            // Response blocks are observable bounds, not a transport close.
            report.requests.push(start.row(json!({"thread":thread,"turn":api.turn,"id":request,
                "provider_id":api.request_id,"start_ms":api.start_ms,"end_ms":api.response_ms,
                "response_line":api.response.map(|a|a.line),"basis":"api_request_to_last_assistant_block"})));
        }
        for (call, tool) in self.calls {
            let Some((at, emitted)) = tool.emitted else {
                if let Some((loc, _)) = tool.started {
                    report.gap(loc, "start_without_tool_use", &call);
                }
                if let Some((loc, _)) = tool.result {
                    report.gap(loc, "orphan_tool_result", &call);
                }
                continue;
            };
            let name = key(&emitted["input"]["name"]);
            let turn = key(&emitted["turn"]);
            let mut record = at.row(
                json!({"id":call,"thread":thread,"turn":turn,"cell":emitted["cell"],
                "name":name,"request":emitted["request"]}),
            );
            let Some((end, result)) = tool.result else {
                report.gap(at, "missing_tool_result", &call);
                report.calls.push(record);
                continue;
            };
            record["result_line"] = end.line.into();
            record["error"] = result["error"].clone();
            report.calls.push(record);
            let mut matched = !tool.ambiguous && !thread.is_empty() && !turn.is_empty();
            if end.line <= at.line
                || (result["assistant"].is_string() && result["assistant"] != emitted["uuid"])
                || (result["turn"].is_string() && result["turn"] != turn)
            {
                report.gap(end, "tool_result_identity_mismatch", &call);
                matched = false;
            }
            if !shell(name) {
                continue;
            }
            report.count("command_returns");
            report.count("unavailable_exact_command_streams");
            let mut start_ms = None;
            let mut start_line = None;
            if let Some((start, data)) = tool.started {
                let prompt = self.prompts.get(key(&data["prompt_uuid"]));
                if start.line >= end.line
                    || data["input"] != emitted["input"]
                    || prompt.is_some_and(|s| s != turn)
                {
                    report.gap(start, "command_start_mismatch", &call);
                    matched = false;
                }
                start_line = Some(start.line);
                start_ms = data["time"].as_i64();
            } else {
                report.gap(at, "missing_command_start", &call);
                matched = false;
            }
            let command = id(&emitted["input"]["command"]);
            let cwd = id(&emitted["cwd"]).or_else(|| id(&result["cwd"]));
            if command.is_none() || cwd.is_none() {
                report.gap(at, "missing_command_input", &call);
                matched = false;
            }
            let failure = if result["interrupted"] == true {
                Some(Failure::Interrupted)
            } else if result["exit_code"].as_i64().is_some_and(|v| v != 0) {
                Some(Failure::NonzeroExit)
            } else if result["error"] == true {
                Some(Failure::ToolError)
            } else {
                None
            };
            let terminal = result["live"] == false && result["error"].is_boolean();
            let program_exit_observed = terminal && result["exit_code"].is_i64()
                && Failure::is_program_exit(failure.as_ref());
            let outcome = match &failure {
                Some(Failure::Interrupted) => Some("interrupted"),
                Some(_) => Some("failed"),
                None if terminal => Some("success"),
                None => None,
            };
            report.command(end, json!({"thread":thread,"turn":turn,"id":call,"cell":emitted["cell"],
                "program":name,"args":command.into_iter().collect::<Vec<_>>(),"cwd":cwd,"start_line":start_line,
                "emitted_line":at.line,"start_ms":start_ms,"end_ms":result["time"],"exit_code":result["exit_code"],
                "program_exit_observed":program_exit_observed,
                "failure":failure,"outcome":outcome,"sampling_request_id":emitted["request"]}), matched, terminal);
        }
    }
}
