//! Starts the real session, answers its model requests and watches the turn to its end.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use codex_builtin_extensions::install_builtin_extensions;
use codex_code_mode::CodeModeSessionProvider;
use codex_code_mode::ProcessOwnedCodeModeSessionProvider;
use codex_code_mode::SCRIPT_RUNNING;
use codex_core::CodexThread;
use codex_core::ScriptedInterruption;
use codex_core::ScriptedReply;
use codex_core::ThreadManager;
use codex_core::config::Config;
use codex_core::config::ConfigBuilder;
use codex_core::config::ConfigOverrides;
use codex_core::offline_driver::OfflineDriver;
use codex_exec_server::EnvironmentManager;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_home::CodexHomeUserInstructionsProvider;
use codex_login::AuthManager;
use codex_protocol::ThreadId;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InitialHistory;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ReplayDisposition;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::timing::observations;
use codex_protocol::user_input::UserInput;
use codex_utils_cli::CliConfigOverrides;
use serde_json::Value;
use serde_json::json;
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::DebugRunTurnCommand;
use super::ToolSource;
use super::counterfactual::Refusal;
use super::document::EndState;
use super::document::Observed;
use super::document::RequestKind;
use super::document::RunFacts;
use super::document::item_text;
use super::normalize::Normalizer;
use super::normalize::shown;
use super::normalize::spellings;
use super::recording::is_model_output;
use super::recording::is_tool_output;
use super::scripted::PendingRequest;
use super::scripted::QueuedModel;
use super::scripted::catalog_entry;
use super::scripted::compaction_reply;
use super::scripted::is_compaction;
use super::scripted::scripted_reply;
use super::source::ModelStep;
use super::source::Recording;
use super::source::ReplyEnd;
use super::source::TurnSource;
use super::source::WAIT_TOOL;
use super::tool_side::RecordedAnswers;
use super::tool_side::ToolSide;
use super::workers::WorkerScripts;

/// How long an ended turn may take to settle before the document is printed without it.
const SETTLE_LIMIT: Duration = Duration::from_secs(8);
/// Identity prefix of context the harness adds. It names folders, dates and tools of its run.
const HARNESS_CONTEXT_ID_PREFIX: &str = "msg_sctx_";
/// Depends on how long a command took.
const SLOW_COMMAND_NOTICE: &str = "<slow_command>";
/// Plan state that the harness stores in a rollout without sending it to the model.
const STORED_PLAN_STATE: &str = "<codex_plan_state";
/// As in an ordinary headless session.
const DEFAULT_APPROVAL_POLICY: &str = "never";

pub(super) async fn run(
    command: DebugRunTurnCommand,
    home: PathBuf,
    config_overrides: CliConfigOverrides,
) -> anyhow::Result<EndState> {
    let deadline = Instant::now() + Duration::from_secs(command.time_limit);
    let workspace = command.workspace.context("the offline turn needs a workspace")?;
    let workspace = dunce::canonicalize(&workspace)
        .with_context(|| format!("--workspace {} is not a folder", workspace.display()))?;
    anyhow::ensure!(workspace.is_dir(), "--workspace {} is not a folder", workspace.display());
    let mut source = TurnSource::load(&command.source, command.turn.as_deref())?;
    let tools = resolve_tools(command.tools, &mut source, &workspace)?;
    if tools == ToolSource::Real && source.starts_cells() {
        require_code_mode_host()?;
    }
    let refusal = command
        .refuse_call
        .map(|id| Refusal::select(&source, tools, id))
        .transpose()?;
    // Only the isolated child owns a runtime home. Select it before any writer starts.
    observations::configure_process(&home);
    let config = load_config(&source, &home, &workspace, config_overrides).await?;

    let mut folders = vec![(workspace.as_path(), "<workspace>"), (home.as_path(), "<home>")];
    if let Some(recording) = &source.recording {
        folders.push((recording.cwd.as_path(), "<workspace>"));
    }
    let normalizer = Normalizer::new(&folders)?;
    let sides = [normalizer.separate(), normalizer.separate()];
    let worker_normalizer = normalizer.separate();
    let workers = WorkerScripts::new(std::mem::take(&mut source.workers));
    let observed = Observed::new(normalizer);

    let recorded_answers = match (&mut source.recording, tools) {
        (Some(recording), ToolSource::Recorded) => Some(RecordedAnswers {
            refusal,
            outputs: std::mem::take(&mut recording.outputs),
            plan_updates: std::mem::take(&mut recording.plan_updates),
        }),
        _ => None,
    };
    let tool_side = Arc::new(ToolSide::new(workspace, home, recorded_answers)?);
    let (queue, requests) = mpsc::unbounded_channel();
    let driver = OfflineDriver {
        model: Arc::new(QueuedModel(queue)),
        tools: tool_side.clone(),
        catalog: vec![catalog_entry(&source.model)?],
    };
    let manager = thread_manager(&config, driver).await?;
    let mut options = manager.start_thread_options(config);
    if let Some(recording) = &mut source.recording
        && !recording.prior.is_empty()
    {
        options.initial_history = InitialHistory::Forked(std::mem::take(&mut recording.prior));
    }
    let started = Box::pin(manager.start_thread_with_options(options)).await?;
    let thread = started.thread;
    thread.request_raw_response_items();

    let mut turn = TurnRun {
        thread: Arc::clone(&thread),
        thread_id: started.thread_id,
        source,
        observed,
        workers,
        worker_normalizer,
        sides,
        added: Vec::new(),
        running_cell: None,
        matched: 0,
        difference: None,
        end: None,
        replay_disposition: None,
        completed: None,
    };
    let result = turn.drive(&manager, requests, deadline).await;
    let rollout = thread.rollout_path();
    // A submission-loop exit alone does not settle terminal or persistence producers.
    let shutdown = manager.shutdown_all_threads_bounded(SETTLE_LIMIT).await;
    if !shutdown.timed_out.is_empty() {
        eprintln!("the session did not shut down in time; its diagnostics may be incomplete");
    } else if !shutdown.submit_failed.is_empty() || !shutdown.completed.contains(&turn.thread_id) {
        eprintln!("the session did not shut down cleanly; its diagnostics may be incomplete");
    } else if !observations::drain_after_normal_shutdown(Duration::from_secs(2)) {
        eprintln!("{}", observations::JOURNAL_DRAIN_UNCONFIRMED);
    }
    result?;
    let diagnostics = match rollout {
        Some(path) => read_diagnostics(&path)?,
        None => Vec::new(),
    };
    let (end, document) = turn.finish(tools, &tool_side, diagnostics);
    super::print_document(&document)?;
    Ok(end)
}

/// A build of codex-cli alone leaves the host out, and every cell of the turn would fail.
fn require_code_mode_host() -> anyhow::Result<()> {
    let Err(error) = ProcessOwnedCodeModeSessionProvider::default().availability() else {
        return Ok(());
    };
    let program = std::env::current_exe()?;
    // Only a program in a target folder says where its host belongs.
    let build = program.parent().filter(|folder| folder.join(".cargo-lock").exists()).and_then(|folder| {
        let profile = match folder.file_name()?.to_str()? {
            "debug" => "dev",
            profile => profile,
        };
        Some(format!(
            "cargo build -p codex-cli -p codex-code-mode-host --profile {profile} --target-dir \"{}\"",
            folder.parent()?.display()
        ))
    });
    anyhow::bail!(
        "the script runs cells, which need codex-code-mode-host.exe beside codex.exe ({error}). In codex-rs: {}",
        build.as_deref().unwrap_or("cargo build -p codex-cli -p codex-code-mode-host")
    )
}

fn resolve_tools(
    requested: Option<ToolSource>,
    source: &mut TurnSource,
    workspace: &Path,
) -> anyhow::Result<ToolSource> {
    let Some(recording) = &source.recording else {
        anyhow::ensure!(
            requested != Some(ToolSource::Recorded),
            "--tools recorded needs a recording; a script has no tool results"
        );
        return Ok(ToolSource::Real);
    };
    let tools = requested.unwrap_or(ToolSource::Recorded);
    if tools == ToolSource::Real {
        anyhow::ensure!(
            !spellings(&recording.cwd)
                .iter()
                .zip(spellings(workspace))
                .any(|(recorded, given)| recorded.eq_ignore_ascii_case(&given)),
            "the recorded turn worked in this folder; give --workspace a copy, because real tools would change it again"
        );
        let renames: Vec<(String, String)> =
            spellings(&recording.cwd).into_iter().zip(spellings(workspace)).collect();
        for item in source.steps.iter_mut().flat_map(|step| &mut step.items) {
            rename_folder(item, &renames);
        }
    }
    Ok(tools)
}

/// Recorded calls name the folder they ran in. Point them at the workspace.
fn rename_folder(value: &mut Value, renames: &[(String, String)]) {
    match value {
        Value::String(text) => {
            for (recorded, given) in renames {
                if text.contains(recorded.as_str()) {
                    *text = text.replace(recorded.as_str(), given);
                }
            }
        }
        Value::Array(values) => values.iter_mut().for_each(|value| rename_folder(value, renames)),
        Value::Object(fields) => {
            fields.values_mut().for_each(|value| rename_folder(value, renames));
        }
        _ => {}
    }
}

async fn load_config(
    source: &TurnSource,
    home: &Path,
    workspace: &Path,
    config_overrides: CliConfigOverrides,
) -> anyhow::Result<Config> {
    // The command line comes last, so that it wins.
    let approval_policy = source
        .recording
        .as_ref()
        .and_then(|recording| recording.approval_policy.as_deref())
        .unwrap_or(DEFAULT_APPROVAL_POLICY);
    let mut overrides = vec![
        ("analytics.enabled".to_string(), toml::Value::Boolean(false)),
        ("approval_policy".to_string(), toml::Value::String(approval_policy.to_string())),
    ];
    if let Some(effort) = &source.model.reasoning_effort {
        overrides
            .push(("model_reasoning_effort".to_string(), toml::Value::String(effort.clone())));
    }
    overrides.extend(config_overrides.parse_overrides().map_err(anyhow::Error::msg)?);
    Ok(ConfigBuilder::default()
        .codex_home(home.to_path_buf())
        .cli_overrides(overrides)
        .harness_overrides(ConfigOverrides {
            model: Some(source.model.slug.clone()),
            cwd: Some(workspace.to_path_buf()),
            ..Default::default()
        })
        .build()
        .await?)
}

/// The manager of an ordinary headless session, with the driver in place of the service.
async fn thread_manager(config: &Config, driver: OfflineDriver) -> anyhow::Result<ThreadManager> {
    let auth_manager = AuthManager::shared_from_config(config).await;
    let state_db = codex_core::init_state_db(config).await;
    let installation_id = codex_core::resolve_installation_id(&config.codex_home).await?;
    let environment_manager = Arc::new(EnvironmentManager::local());
    let config = config.clone();
    tokio::task::spawn_blocking(move || {
        let mut extensions = ExtensionRegistryBuilder::<Config>::new();
        install_builtin_extensions(&mut extensions, Arc::clone(&auth_manager));
        let thread_store = codex_core::local_thread_store(&config, state_db.clone());
        let manager = ThreadManager::new(
            &config,
            auth_manager,
            SessionSource::Exec,
            environment_manager,
            Arc::new(extensions.build()),
            Arc::new(CodexHomeUserInstructionsProvider::new(config.codex_home.clone())),
            /*analytics_events_client*/ None,
            thread_store,
            state_db,
            installation_id,
            /*attestation_provider*/ None,
        );
        manager.with_offline_driver(&config, driver).map_err(anyhow::Error::from)
    })
    .await?
}

/// A reply waits at least this long behind a settings change, so that the next request follows it.
const SETTINGS_ARRIVE: Duration = Duration::from_millis(500);

struct TurnRun {
    thread: Arc<CodexThread>,
    thread_id: ThreadId,
    source: TurnSource,
    observed: Observed,
    workers: WorkerScripts,
    worker_normalizer: Normalizer,
    /// The recorded and the built side of the comparison.
    sides: [Normalizer; 2],
    /// What the turn added to its history since the last answered request.
    added: Vec<Value>,
    /// The cell that last reported to be still running.
    running_cell: Option<String>,
    /// Recorded requests whose history matched.
    matched: usize,
    difference: Option<Value>,
    end: Option<(EndState, String)>,
    /// What the turn's error told clients about sending its request again.
    replay_disposition: Option<ReplayDisposition>,
    completed: Option<TurnCompleteEvent>,
}

impl TurnRun {
    /// Events come first, so that a request is judged with all history before it.
    async fn drive(
        &mut self,
        manager: &ThreadManager,
        mut requests: mpsc::UnboundedReceiver<PendingRequest>,
        mut deadline: Instant,
    ) -> anyhow::Result<()> {
        self.thread
            .submit(
                vec![UserInput::Text { text: self.source.prompt.clone(), text_elements: Vec::new() }]
                    .into(),
            )
            .await?;
        loop {
            let ending = self.end.is_some();
            tokio::select! {
                biased;
                () = tokio::time::sleep_until(deadline) => {
                    if ending {
                        return Ok(());
                    }
                    self.stop(EndState::TimedOut, "the time limit passed".to_string()).await?;
                }
                event = self.thread.next_event() => {
                    if self.event(event?.msg).await? {
                        return Ok(());
                    }
                }
                Some(request) = requests.recv() => self.answer(manager, request).await,
            }
            if !ending && self.end.is_some() {
                deadline = Instant::now() + SETTLE_LIMIT;
            }
        }
    }

    async fn stop(&mut self, end: EndState, detail: String) -> anyhow::Result<()> {
        if self.end.is_none() {
            self.end = Some((end, detail));
            self.thread.submit(Op::Interrupt).await?;
        }
        Ok(())
    }

    /// Returns true when the turn is over.
    async fn event(&mut self, event: EventMsg) -> anyhow::Result<bool> {
        match event {
            EventMsg::RawResponseItem(event) => {
                let item = serde_json::to_value(&event.item)?;
                let harness_context = is_harness_context(&item);
                self.observed.history_item(&item, harness_context);
                if let Some(cell) = running_cell(&item) {
                    self.running_cell = Some(cell);
                }
                self.added.push(item);
            }
            EventMsg::ItemCompleted(event) => {
                let event = serde_json::to_value(&event)?;
                self.observed.completed_item(&event["item"]);
            }
            EventMsg::PlanUpdate(plan) => self.observed.plan(&serde_json::to_value(&plan)?),
            EventMsg::Warning(warning) => self.observed.warning(&warning.message),
            EventMsg::StreamError(error) => self.observed.warning(&error.message),
            EventMsg::Error(error) if error.affects_turn_status() && self.end.is_none() => {
                self.replay_disposition = error.replay_disposition;
                self.end = Some((EndState::Failed, error.message));
            }
            EventMsg::ExecApprovalRequest(request) => {
                let detail = format!("approval was requested for the command {}", request.command.join(" "));
                self.stop(EndState::ApprovalRequested, detail).await?;
            }
            EventMsg::ApplyPatchApprovalRequest(_) => {
                let detail = "approval was requested for a file change".to_string();
                self.stop(EndState::ApprovalRequested, detail).await?;
            }
            EventMsg::RequestUserInput(_) | EventMsg::ElicitationRequest(_) => {
                let detail = "the turn asked the user a question".to_string();
                self.stop(EndState::InputRequested, detail).await?;
            }
            EventMsg::TurnComplete(event) => {
                if let Some(error) = &event.error
                    && self.end.is_none()
                {
                    self.replay_disposition = error.replay_disposition;
                    self.end = Some((EndState::Failed, error.message.clone()));
                }
                self.completed = Some(event);
                return Ok(true);
            }
            EventMsg::TurnAborted(event) => {
                if self.end.is_none() {
                    let detail = format!("the turn was aborted: {:?}", event.reason);
                    self.end = Some((EndState::Aborted, detail));
                }
                return Ok(true);
            }
            EventMsg::ShutdownComplete => {
                self.end.get_or_insert((EndState::Aborted, "the session shut down".to_string()));
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }

    async fn answer(&mut self, manager: &ThreadManager, request: PendingRequest) {
        let PendingRequest { thread_id, body, reply } = request;
        let step = if thread_id != self.thread_id {
            self.workers.next(manager, &self.worker_normalizer, thread_id, &body).await
        } else {
            self.next_reply(&body)
        };
        // A closed receiver means that the turn gave the request up. Its next event says why.
        match step {
            Ok(mut step) => {
                if let Some(effort) = step.select_effort.take() {
                    step.delay = step.delay.max(SETTINGS_ARRIVE);
                    self.select_effort(effort).await;
                }
                let (delay, answer) = scripted_reply(step, &body);
                if delay.is_zero() {
                    let _ = reply.send(answer);
                } else {
                    tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        let _ = reply.send(answer);
                    });
                }
            }
            Err(ended) => {
                let _ = reply.send(ended);
            }
        }
    }

    /// The same operation that a client sends when the user changes the effort.
    async fn select_effort(&mut self, effort: String) {
        let selected = match serde_json::from_value(Value::String(effort)) {
            Ok(effort) => {
                let thread_settings = ThreadSettingsOverrides { effort: Some(Some(effort)), ..Default::default() };
                self.thread.submit(Op::ThreadSettings { thread_settings }).await.map(|_| ()).map_err(|error| error.to_string())
            }
            Err(error) => Err(error.to_string()),
        };
        if let Err(error) = selected {
            self.observed.warning(&format!("the script's select_effort was not applied: {error}"));
        }
    }

    fn next_reply(&mut self, body: &Value) -> Result<ModelStep, ScriptedReply> {
        if let Some((_, detail)) = &self.end {
            return Err(ScriptedReply::Refused { message: detail.clone() });
        }
        if is_compaction(body) {
            self.observed.request(RequestKind::Compaction, body);
            self.observed.reply_end("completed".to_string());
            return Err(compaction_reply(self.observed.sampling_requests(), body));
        }
        let index = self.observed.sampling_requests();
        self.observed.request(RequestKind::Sampling, body);
        let added = std::mem::take(&mut self.added);
        if index > 0 && !self.matches_recording(index, &added) {
            return Err(self.refuse(
                EndState::Diverged,
                format!("request {index} does not match the recording; see /recording/first_difference"),
            ));
        }
        self.matched += 1;
        match self.source.steps.pop_front() {
            Some(mut step) => {
                if let Some(cell) = &self.running_cell {
                    step.items.iter_mut().for_each(|item| name_running_cell(item, cell));
                }
                self.observed.reply_end(match &step.end {
                    ReplyEnd::Completed(_) => "completed".to_string(),
                    ReplyEnd::Interrupted(ScriptedInterruption::Close(Some(code))) => format!("closed with {code}"),
                    ReplyEnd::Interrupted(ScriptedInterruption::Close(None)) => "closed without a code".to_string(),
                    ReplyEnd::Interrupted(ScriptedInterruption::Dropped) => "connection dropped".to_string(),
                    ReplyEnd::Interrupted(ScriptedInterruption::Error(event)) => {
                        format!("error event with status {}", event["status"])
                    }
                });
                Ok(step)
            }
            None => Err(self.refuse(
                EndState::ScriptExhausted,
                format!("the turn sent request {index}, but the source has only {index} replies"),
            )),
        }
    }

    fn refuse(&mut self, end: EndState, message: String) -> ScriptedReply {
        self.observed.reply_end("refused".to_string());
        self.end = Some((end, message.clone()));
        ScriptedReply::Refused { message }
    }

    /// Compares what both turns added after the previous reply. `request` is the one it led to.
    fn matches_recording(&mut self, request: usize, added: &[Value]) -> bool {
        let Some(recorded) = self
            .source
            .recording
            .as_mut()
            .and_then(|recording: &mut Recording| recording.appended.pop_front())
        else {
            return true;
        };
        let compared = |items: &[Value], normalizer: &Normalizer| -> Vec<(String, String)> {
            items
                .iter()
                .filter(|item| is_compared(item))
                .map(|item| {
                    let kind = item["role"].as_str().or_else(|| item["type"].as_str());
                    (kind.unwrap_or_default().to_string(), normalizer.text(&item_text(item)))
                })
                .collect()
        };
        let (recorded, built) = (compared(&recorded, &self.sides[0]), compared(added, &self.sides[1]));
        let Some(item) = (0..recorded.len().max(built.len()))
            .find(|&index| recorded.get(index) != built.get(index))
        else {
            return true;
        };
        let side = |items: &[(String, String)]| {
            items.get(item).map(|(kind, text)| json!({"kind": kind, "text": shown(text)}))
        };
        let offset = match (recorded.get(item), built.get(item)) {
            (Some((_, recorded)), Some((_, built))) => Some(
                recorded.bytes().zip(built.bytes()).take_while(|(left, right)| left == right).count(),
            ),
            _ => None,
        };
        self.difference = Some(json!({
            "request": request,
            "added_item": item,
            "first_different_byte": offset,
            "recorded": side(&recorded),
            "built": side(&built),
        }));
        false
    }

    fn finish(
        mut self,
        tools: ToolSource,
        tool_side: &ToolSide,
        diagnostics: Vec<Value>,
    ) -> (EndState, Value) {
        let requests = self.observed.sampling_requests();
        if self.end.is_none() && self.source.recording.is_some() {
            let added = std::mem::take(&mut self.added);
            // A changed decision can end the turn before another request triggers comparison.
            let history_matched = requests == 0 || self.matches_recording(requests, &added);
            if !self.source.steps.is_empty() {
                self.end = Some((
                    EndState::Diverged,
                    format!("the turn ended after {requests} requests, but the recording continues"),
                ));
            } else if !history_matched {
                self.end = Some((
                    EndState::Diverged,
                    "the turn ended differently than the recording; see /recording/first_difference".to_string(),
                ));
            }
        }
        let (end, detail) = match self.end {
            Some((end, detail)) => (end, Some(detail)),
            None => (EndState::Completed, None),
        };
        let difference = self.difference;
        let matched = self.matched;
        let (tool_log, counterfactual) = tool_side.take_log();
        let recording = self.source.recording.map(|recording| {
            let mut comparison = json!({
                "turn_id": recording.turn_id,
                "requests_recorded": recording.requests,
                "requests_matched": matched,
                "first_difference": difference,
                "payload_records_not_read": recording.detached_records,
                "compared": "tool results and messages that the harness added before each request, without its own context blocks and slow-command notices",
            });
            if let Some(report) = counterfactual {
                comparison["counterfactual"] = report;
            }
            comparison
        });
        let (final_answer, stop_cause, assessment) = match self.completed {
            Some(event) => {
                let timing = event.timing.map(|timing| json!({
                    "stop_cause": timing.stop_cause,
                    "assessment": timing.completion_assessment,
                })).unwrap_or_default();
                (event.last_agent_message, timing["stop_cause"].clone(), timing["assessment"].clone())
            }
            None => (None, Value::Null, Value::Null),
        };
        let (workers, worker_requests_refused) = self.workers.into_document();
        let document = self.observed.into_document(RunFacts {
            end,
            detail,
            replay_disposition: self.replay_disposition,
            model: self.source.model.slug,
            tools,
            tool_log,
            replies_unused: self.source.steps.len(),
            workers,
            worker_requests_refused,
            diagnostics,
            final_answer,
            stop_cause,
            completion_assessment: assessment,
            recording,
        });
        (end, document)
    }
}

/// The cell that a tool result reports as still running.
fn running_cell(item: &Value) -> Option<String> {
    if !is_tool_output(item) {
        return None;
    }
    let text = item_text(item);
    text.strip_prefix(SCRIPT_RUNNING)?.split_whitespace().next().map(str::to_owned)
}

/// Complete a scripted wait that names no cell.
fn name_running_cell(item: &mut Value, cell: &str) {
    if item["name"] != WAIT_TOOL {
        return;
    }
    let Some(Ok(Value::Object(mut arguments))) = item["arguments"].as_str().map(serde_json::from_str) else {
        return;
    };
    if !arguments.contains_key("cell_id") {
        arguments.insert("cell_id".to_string(), json!(cell));
        item["arguments"] = json!(Value::Object(arguments).to_string());
    }
}

fn is_harness_context(item: &Value) -> bool {
    item["id"].as_str().is_some_and(|id| id.starts_with(HARNESS_CONTEXT_ID_PREFIX))
}

fn is_compared(item: &Value) -> bool {
    !is_model_output(item)
        && !is_harness_context(item)
        && item["type"] != "configuration_update"
        && item["type"] != "compaction"
        && ![SLOW_COMMAND_NOTICE, STORED_PLAN_STATE]
            .iter()
            .any(|marker| item_text(item).starts_with(marker))
}

fn read_diagnostics(rollout: &Path) -> anyhow::Result<Vec<Value>> {
    let text = std::fs::read_to_string(rollout)
        .with_context(|| format!("could not read the new rollout {}", rollout.display()))?;
    let mut observations = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let mut line: Value = serde_json::from_str(line)?;
        if line["type"] == "session_diagnostics"
            && let Value::Array(rows) = line["payload"]["observations"].take()
        {
            observations.extend(rows);
        }
    }
    Ok(observations)
}
