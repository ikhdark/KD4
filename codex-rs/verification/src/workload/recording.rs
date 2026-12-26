use super::*;

// CommandExecution serializes its cwd as a PathUri. Never compare file:
// syntax to a host path or treat an opaque/foreign URI as a local cwd.
fn recorded_dir(path: &str, cwd: &str) -> bool {
    if path.starts_with("file:") {
        codex_utils_path_uri::PathUri::parse(path)
            .ok()
            .and_then(|uri| uri.to_abs_path().ok())
            .is_some_and(|dir| same_path(&dir.as_path().to_string_lossy(), cwd))
    } else {
        same_path(path, cwd)
    }
}

impl Binding {
    /// Recorded argv is never forwarded. Only the independently supplied
    /// literal binding can execute; a recorded match supplies provenance.
    pub(super) fn bind_recording(
        &mut self,
        scan: Option<crate::recorded::Scan>,
        gaps: &mut Vec<Value>,
    ) -> Result<Option<Value>, String> {
        let Some(scan) = scan else {
            if self.recording.is_some() || self.recorded_program.is_some() {
                return Err("missing recording".into());
            }
            return Ok(None);
        };
        let program = self
            .recorded_program
            .as_ref()
            .ok_or("recorded_program required for workload replay")?;
        let query = self.recording.as_ref().ok_or("unbound recording")?;
        if query.selection.is_some()
            || query.offset != 0
            || query.section.is_some()
            || query.limit.is_some()
        {
            return Err(
                "workload replay needs a full population; use selection only for diagnosis".into(),
            );
        }
        let rows = scan.population["commands"]
            .as_array()
            .ok_or("missing commands")?;
        let cwd = self
            .recorded_cwd
            .as_deref()
            .or(self.workdir.as_deref())
            .ok_or("missing replay cwd")?;
        let mut selected = BTreeSet::new();
        for command in &self.recorded_commands {
            if command.source >= query.paths.len()
                || command.line == 0
                || !selected.insert((command.source as u64, command.line))
            {
                return Err("recorded_commands must identify unique command rows".into());
            }
        }
        let mut available = 0_usize;
        let mut total = 0_usize;
        let mut matched = 0_usize;
        let mut unique = BTreeSet::new();
        let mut threads = BTreeSet::new();
        for row in rows.iter().filter(|row| {
            row["program"]
                .as_str()
                .is_some_and(|p| same_path(p, program))
        }) {
            available += 1;
            if !self.recorded_commands.is_empty()
                && !selected.remove(&(
                    row["source"].as_u64().unwrap_or(u64::MAX),
                    row["line"].as_u64().unwrap_or(0),
                ))
            {
                continue;
            }
            total += 1;
            if row["complete"] != true
                || row["program_exit_observed"] != true
                || !row["cwd"].as_str().is_some_and(|s| recorded_dir(s, cwd))
            {
                continue;
            }
            let Some(thread) = row["thread"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            let Some(id) = row["id"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            let (Some(source), Some(line)) = (row["source"].as_u64(), row["line"].as_u64()) else {
                continue;
            };
            if !unique.insert((source, thread, row["turn"].as_str(), id)) {
                continue;
            }
            let mut matched_case = false;
            for c in &mut self.cases {
                if row["args"] != json!(c.args) || row["exit_code"] != c.exit_code {
                    continue;
                }
                c.origin.push(json!({"thread":thread,"id":id,"turn":row["turn"],"source":source,"line":line,"cwd":row["cwd"],"sampling_request_id":row["sampling_request_id"],"recorded_stdout_sha256":row["stdout_sha256"],"recorded_stderr_sha256":row["stderr_sha256"]}));
                threads.insert(thread);
                matched_case = true;
            }
            if matched_case {
                matched += 1;
            }
        }
        for (source, line) in selected {
            gaps.push(json!({"reason":"missing_recorded_command","source":source,"line":line}));
        }
        for c in &self.cases {
            if c.origin.is_empty() && c.isolates.is_empty() && c.follow_up.is_empty() && !c.control
            {
                gaps.push(json!({"reason":"unbound_replay_case","id":c.id}));
            }
            if self.baseline.is_none()
                && c.expected.is_none()
                && (c.origin.is_empty()
                    || c.origin.iter().any(|o| {
                        !o["recorded_stdout_sha256"].is_string()
                            || !o["recorded_stderr_sha256"].is_string()
                    }))
            {
                return Err("missing exact recorded streams; supply a full expected output or an independent baseline".into());
            }
        }
        for thread in &query.required_threads {
            if !threads.contains(thread.as_str()) {
                gaps.push(json!({"reason":"missing_thread_replay","thread":thread}));
            }
        }
        if matched == 0 {
            gaps.push(json!({"reason":"empty_recorded_selection","population":total}));
        }
        if matched < total {
            gaps.push(json!({"reason":"incomplete_recorded_population","population":total,"matched":matched}));
        }
        let integrity = scan.population["gaps"]
            .as_array()
            .ok_or("recording lacks gap accounting")?;
        if !integrity.is_empty() {
            gaps.push(json!({"reason":"recording_gaps","count":integrity.len(),"first":integrity.first()}));
        }
        for missing in scan.population["coverage"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| r["kind"] == "worker_not_in_population")
        {
            gaps.push(missing.clone());
        }
        if matched == 0
            || !self
                .cases
                .iter()
                .any(|c| !c.origin.is_empty() && c.follow_up.is_empty() && c.isolates.is_empty())
        {
            if matched != 0 {
                gaps.push(json!({"reason":"no_matching_primary_replay"}));
            }
            self.cases.clear();
        } else {
            self.cases.retain(|c| {
                !c.origin.is_empty()
                    || !c.follow_up.is_empty()
                    || !c.isolates.is_empty()
                    || c.control
            });
        }
        Ok(Some(
            json!({"selected":matched,"population":total,"available_program_commands":available,"pins":scan.pins,"recorded_cwd":cwd,"analysis":crate::recorded::analysis(&scan.population).0}),
        ))
    }
}
