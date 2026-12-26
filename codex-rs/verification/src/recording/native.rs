//! KD4 item lifecycle, model-issued calls and independent nested receipts.

use super::*;

#[derive(Default)]
pub(super) struct Native {
    // Both execution and call identifiers can recur after a process restart.
    commands: BTreeMap<(String, String), Pair>,
    receipts: BTreeMap<(String, String), EvidenceSlot<At>>,
    calls: BTreeMap<String, EvidenceSlot<(At, Value)>>,
    returns: BTreeMap<String, EvidenceSlot<At>>,
    pub(super) prepared: BTreeMap<(String, String), EvidenceSlot<(At, Value)>>,
}

#[derive(Default)]
struct Pair {
    start: Option<(At, Value)>,
    end: Option<(At, Value)>,
    duplicate: bool,
}

pub(super) fn build(v: &Value) -> Value {
    fields(
        v,
        &[
            "version",
            "commit",
            "dirty",
            "profile",
            "built",
            "executable_sha256",
        ],
    )
}

impl Session {
    pub(super) fn kd4(&mut self, at: At, row: &Value, report: &mut Report) {
        let p = &row["payload"];
        let turn = key(&p["turn_id"]);
        let kind = key(&row["type"]);
        if !self.bind(at, key(&p["thread_id"]), report) {
            return;
        }
        match kind {
            "session_meta" => {
                if !self.bind(at, key(&p["id"]), report) {
                    return;
                }
                if !self.facts["session_id"].is_null() {
                    report.gap(at, "duplicate_session_meta", &self.thread);
                    return;
                }
                self.facts = fields(
                    p,
                    &[
                        "session_id",
                        "cwd",
                        "thread_source",
                        "agent_path",
                        "agent_role",
                        "originator",
                        "cli_version",
                        "model_provider",
                        "forked_from_id",
                    ],
                );
                let parent = id(&p["parent_thread_id"])
                    .or_else(|| id(&p["source"]["subagent"]["thread_spawn"]["parent_thread_id"]));
                self.facts["parent_thread_id"] = json!(parent);
                self.facts["worker"] = (parent.is_some()
                    || p["thread_source"] == "subagent"
                    || p["source"].get("subagent").is_some())
                .into();
                self.facts["build"] = build(&p["harness_build"]);
                self.facts["session_source"] = json!(id(&p["source"]));
            }
            "session_diagnostics" => {
                let link = &p["runtime_journal"];
                if let Some(clock) = id(&link["clock_id"]) {
                    if id(&link["scope"]) != Some(self.thread.as_str()) {
                        report.gap(at, "journal_thread_mismatch", clock);
                    } else {
                        self.journals.insert(clock.to_owned(), at);
                        if let Some(pid) = link["pid"].as_u64()
                            && self
                                .journal_pids
                                .insert(clock.to_owned(), pid)
                                .is_some_and(|old| old != pid)
                        {
                            report.gap(at, "conflicting_journal_pid", clock);
                        }
                    }
                }
            }
            "turn_context" => {
                if turn.is_empty() {
                    report.gap(at, "settings_without_turn", "");
                    return;
                }
                let mut settings = fields(
                    p,
                    &[
                        "model",
                        "effort",
                        "service_tier",
                        "cwd",
                        "approval_policy",
                        "validation_mode",
                        "personality",
                    ],
                );
                if let Some(profile) = p.get("permission_profile") {
                    settings["permission_profile_sha256"] = digest(&profile.to_string()).into();
                }
                self.settings(turn, at, settings);
            }
            "sampling_boundary" | "context_replay" => {
                if self.bind(at, key(&p["capture"]["thread_id"]), report) {
                    self.timing.marker(at, kind, p, report);
                }
            }
            "rollout_payload_artifact" => {
                let omitted = match key(&p["item_type"]) {
                    "context_replay" => "wire_references_not_hydrated",
                    "sampling_boundary" => "checkpoints_not_hydrated",
                    "tool_manifest" => "manifests_not_hydrated",
                    _ => {
                        report.gap(at, "unhydrated_record", key(&p["item_type"]));
                        return;
                    }
                };
                if p["item_type"] == "context_replay" {
                    report.captures.push(
                        at.row(json!({"thread":self.thread,"payload_sha256":p["sha256"],
                        "bytes":p["bytes"],"state":"external_reference"})),
                    );
                }
                report.count(omitted);
                self.unhydrated.entry(omitted).or_insert((at, 0)).1 += 1;
            }
            "response_item" => self.native.response(at, p, report),
            "event_msg" => match key(&p["type"]) {
                "task_started" | "task_complete" | "turn_aborted" => {
                    if turn.is_empty() {
                        report.gap(at, "missing_turn_id", "");
                        return;
                    }
                    let facts = self.turns.entry(turn.to_owned()).or_default();
                    let start = p["type"] == "task_started";
                    let field = if start { "start_line" } else { "terminal_line" };
                    if !facts[field].is_null() {
                        report.gap(at, "duplicate_turn_boundary", turn);
                        return;
                    }
                    facts[field] = at.line.into();
                    if !start {
                        if facts["start_line"].is_null() {
                            report.gap(at, "terminal_without_turn_start", turn);
                        }
                        facts["terminal"] = p["type"].clone();
                        let timing = &p["timing"];
                        facts["timing"] = fields(
                            timing,
                            &[
                                "schemaVersion",
                                "profileValid",
                                "classificationComplete",
                                "startedAtUnixMs",
                                "completedAtUnixMs",
                                "toolCallTimingOverflow",
                                "modelRequestHistoryTruncated",
                            ],
                        );
                        self.timing.terminal(at, &self.thread, turn, timing, report);
                    }
                }
                "item_started" | "item_completed" => {
                    let item = &p["item"];
                    let ended = p["type"] == "item_completed";
                    match key(&item["type"]) {
                        "CommandExecution" if item["source"] != "unified_exec_interaction" => {
                            self.native.observe(at, p, ended, report);
                        }
                        "DynamicToolCall"
                            if ended
                                && item["namespace"] == "codex.internal"
                                && item["tool"] == "code_mode_tool_call" =>
                        {
                            self.native.receipt(at, &self.thread, turn, item, report);
                        }
                        "SubAgentActivity" => {
                            if let Some(child) = id(&item["agent_thread_id"]) {
                                self.workers.entry(child.to_owned()).or_insert(at);
                            }
                        }
                        "CollabAgentToolCall" if ended => {
                            for child in item["receiver_thread_ids"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(id)
                            {
                                self.workers.entry(child.to_owned()).or_insert(at);
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
}

impl Native {
    fn response(&mut self, at: At, p: &Value, report: &mut Report) {
        let call = key(&p["call_id"]);
        let output = match key(&p["type"]) {
            "custom_tool_call" | "function_call" => false,
            "custom_tool_call_output" | "function_call_output" => true,
            _ => return,
        };
        if call.is_empty() {
            report.gap(at, "missing_call_id", "");
        } else if output {
            if !register_evidence(&mut self.returns, call.to_owned(), at) {
                report.gap(at, "duplicate_call_result", call);
            }
        } else {
            let data = fields(p, &["turn_id", "sampling_request_id", "name"]);
            if !register_evidence(&mut self.calls, call.to_owned(), (at, data)) {
                report.gap(at, "duplicate_call", call);
            }
        }
    }

    fn receipt(&mut self, at: At, thread: &str, turn: &str, item: &Value, report: &mut Report) {
        report.count("nested_tool_results");
        if item["success"] == false {
            report.count("nested_tool_errors");
        }
        let args = &item["arguments"];
        if args["tool_name"] != "exec_command" {
            return;
        }
        let call = key(&args["call_id"]);
        if item["success"] == false
            && let Some(text) = item["content_items"][0]["text"].as_str()
            && let Ok(body) = serde_json::from_str::<Value>(text)
            && body["result"]["payload_authority"] == "requested"
        {
            // A pre-dispatch refusal is not a failed process or a lost start.
            report.count("command_refusals");
            report.calls.push(
                at.row(json!({"thread":thread,"turn":turn,"id":call,"kind":"command_refusal"})),
            );
            return;
        }
        if turn.is_empty() || call.is_empty() {
            report.gap(at, "missing_nested_result_identity", call);
            return;
        }
        if !register_evidence(&mut self.receipts, (turn.to_owned(), call.to_owned()), at) {
            report.gap(at, "duplicate_nested_result", call);
        }
    }

    fn observe(&mut self, at: At, p: &Value, ended: bool, report: &mut Report) {
        report.count(if ended {
            "command_returns"
        } else {
            "command_starts"
        });
        let item = &p["item"];
        let turn = key(&p["turn_id"]);
        let call = key(&item["id"]);
        let Some(argv) = item["command"].as_array().filter(|args| {
            args.first().and_then(id).is_some() && args.iter().all(Value::is_string)
        }) else {
            report.gap(at, "invalid_argv", call);
            return;
        };
        if turn.is_empty() || call.is_empty() {
            report.gap(at, "missing_command_identity", call);
            return;
        }
        let mut observation = fields(
            item,
            &[
                "execution_id",
                "parent_call_id",
                "runtime_tool_call_id",
                "process_id",
            ],
        );
        observation["cwd"] = json!(id(&item["cwd"]));
        observation["command_source"] = json!(id(&item["source"]));
        observation["program"] = argv[0].clone();
        observation["args"] = json!(&argv[1..]);
        observation["cell"] = json!(id(&item["parent_cell_id"]));
        observation["id"] = json!(id(&item["execution_id"]).unwrap_or(call));
        observation["call_id"] = call.into();
        let pair = self
            .commands
            .entry((turn.to_owned(), call.to_owned()))
            .or_default();
        let slot = if ended {
            &mut pair.end
        } else {
            &mut pair.start
        };
        if slot.is_some() {
            pair.duplicate = true;
            report.gap(
                at,
                if ended {
                    "duplicate_command_return"
                } else {
                    "duplicate_command_start"
                },
                call,
            );
        } else {
            let mut event = json!({"input":observation});
            if ended {
                event["end_ms"] = json!(p["completed_at_ms"].as_i64());
                terminal(item, &mut event, report);
            } else {
                event["start_ms"] = json!(p["started_at_ms"].as_i64());
                if item["status"] != "in_progress" {
                    pair.duplicate = true;
                    report.gap(at, "invalid_command_start", call);
                }
            }
            *slot = Some((at, event));
        }
    }

    pub(super) fn finish(mut self, thread: &str, report: &mut Report) {
        let mut identities = BTreeMap::new();
        for ((turn, _), pair) in &self.commands {
            if let Some((_, end)) = &pair.end {
                let execution = key(&end["input"]["id"]);
                *identities
                    .entry((turn.clone(), execution.to_owned()))
                    .or_insert(0_u64) += 1;
            }
        }
        for ((turn, call), pair) in self.commands {
            let receipt = self.receipts.remove(&(turn.clone(), call.clone()));
            let Some((at, mut command)) = pair.end else {
                if let Some((at, _)) = pair.start {
                    report.gap(at, "missing_command_return", &call);
                }
                continue;
            };
            let mut matched = !pair.duplicate;
            let start_ms = if let Some((start, v)) = pair.start {
                if v["input"] != command["input"] || start.line >= at.line {
                    report.gap(at, "command_start_mismatch", &call);
                    matched = false;
                }
                command["start_line"] = start.line.into();
                v["start_ms"].as_i64()
            } else {
                report.gap(at, "missing_command_start", &call);
                matched = false;
                None
            };
            let Some(input) = command.as_object_mut().and_then(|m| m.remove("input")) else {
                report.gap(at, "missing_command_input", &call);
                continue;
            };
            let execution = key(&input["id"]);
            let identity = (turn.clone(), execution.to_owned());
            if identities.get(&identity) != Some(&1) {
                report.gap(at, "duplicate_execution_id", execution);
                matched = false;
            }
            if input["cwd"].is_null() {
                report.gap(at, "missing_command_cwd", &call);
                matched = false;
            }
            if let Some(EvidenceSlot::Unique((loc, prepared))) = self.prepared.remove(&identity) {
                command["prepared"] = loc.row(prepared);
            }
            if let Some(parent) = id(&input["parent_call_id"]) {
                match self.calls.get(parent) {
                    Some(EvidenceSlot::Unique((loc, owner)))
                        if owner["turn_id"] == turn
                            && command["start_line"].as_u64().is_some_and(|line| loc.line < line) =>
                    {
                        command["sampling_request_id"] = owner["sampling_request_id"].clone();
                    }
                    Some(EvidenceSlot::Ambiguous) => report.gap(at, "ambiguous_command_parent", parent),
                    _ => report.gap(at, "missing_command_parent", parent),
                }
                if receipt.is_none() {
                    report.gap(at, "missing_nested_result", &call);
                }
            }
            if let Value::Object(fields) = input {
                for (k, v) in fields {
                    command[k] = v;
                }
            }
            let terminal = command["terminal"].as_bool() == Some(true);
            command["turn"] = turn.into();
            command["thread"] = thread.into();
            command["start_ms"] = json!(start_ms);
            command["receipt_line"] = match receipt {
                Some(EvidenceSlot::Unique(loc))
                    if command["start_line"].as_u64().is_some_and(|line| line < loc.line) =>
                {
                    loc.line.into()
                }
                Some(EvidenceSlot::Unique(loc)) => {
                    report.gap(loc, "nested_result_without_prior_command_start", &call);
                    Value::Null
                }
                Some(EvidenceSlot::Ambiguous) | None => Value::Null,
            };
            report.command(at, command, matched && !thread.is_empty(), terminal);
        }
        for ((_, call), slot) in self.receipts {
            if let EvidenceSlot::Unique(at) = slot {
                report.gap(at, "nested_result_without_command", &call);
            }
        }
        for ((_, execution), slot) in self.prepared {
            if let EvidenceSlot::Unique((at, _)) = slot {
                report.coverage(at, "prepared_without_process", &execution);
            }
        }
        for (call, slot) in self.calls {
            let result = self.returns.remove(&call);
            let EvidenceSlot::Unique((at, mut data)) = slot else {
                continue;
            };
            match result {
                Some(EvidenceSlot::Unique(result)) if result.line > at.line => {
                    data["result_line"] = result.line.into();
                }
                Some(EvidenceSlot::Unique(result)) => report.gap(result, "call_result_out_of_order", &call),
                Some(EvidenceSlot::Ambiguous) => {}
                None => report.gap(at, "missing_call_result", &call),
            }
            data["thread"] = thread.into();
            data["id"] = call.into();
            report.calls.push(at.row(data));
        }
        for (call, slot) in self.returns {
            if let EvidenceSlot::Unique(at) = slot {
                report.gap(at, "orphan_call_result", &call);
            }
        }
    }
}

fn terminal(item: &Value, command: &mut Value, report: &mut Report) {
    let meta = &item["output_metadata"];
    let status = key(&item["status"]);
    let exit = item["exit_code"].as_i64();
    let outcome = match key(&meta["outcome"]) {
        "partial_paths" => Some("partial_paths"),
        "differences_found" => Some("differences_found"),
        "format_differences" => Some("format_differences"),
        "no_match" => Some("search_no_match"),
        _ if meta["search_no_match"] == true => Some("search_no_match"),
        _ => None,
    };
    let failure = match status {
        "declined" => Some(Failure::Declined),
        _ if meta["sandbox_denied"] == true => Some(Failure::SandboxDenied),
        _ if !meta["shutdown"].is_null() => Some(Failure::Shutdown),
        _ if !meta["failure_cause"].is_null() => Some(Failure::Harness),
        _ if outcome == Some("partial_paths") => Some(Failure::PartialPaths),
        "completed" if exit == Some(0) || (exit == Some(1) && outcome.is_some()) => None,
        _ if exit.is_some_and(|n| n != 0) => Some(Failure::NonzeroExit),
        _ => Some(Failure::ToolError),
    };
    command["terminal"] = (matches!(status, "completed" | "failed")
        && exit.is_some()
        && meta["process_exited"] == true
        && meta["output_drained"] == true
        && (meta["shutdown"].is_null() || meta["shutdown"] == "shutdown_confirmed"))
        .into();
    command["program_exit_observed"] = (command["terminal"] == true
        && Failure::is_program_exit(failure.as_ref())).into();
    command["exit_code"] = json!(exit);
    command["failure"] = json!(failure);
    command["outcome"] = json!(outcome);
    let stdout = match (
        item["stdout"].as_str(),
        item["stdout_from_aggregated_output"].as_bool(),
    ) {
        (Some(s), None) => Some(s),
        (None, Some(true)) => item["aggregated_output"].as_str(),
        _ => None,
    };
    if meta["streams_are_exact"] == true
        && meta["decoding_lossy"] == false
        && let (Some(stdout), Some(stderr)) = (stdout, item["stderr"].as_str())
    {
        command["stdout_sha256"] = digest(stdout).into();
        command["stderr_sha256"] = digest(stderr).into();
    } else {
        report.count("unavailable_exact_command_streams");
    }
}
