//! KDR's finite stdio adapter to the real public in-process client.
//! The diagnostic-only reconnect command is not a production app-server API.
//! The finite drain covers thread start/fork, turn start, and process spawn;
//! it is not a barrier for unrelated background work in the app-server.
use codex_app_server_client::InProcessAppServerClient;
use codex_app_server_client::InProcessClientStartArgs;
use codex_app_server_client::InProcessServerEvent;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::InitializeParams;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::RequestId;
use codex_arg0::Arg0DispatchPaths;
use codex_config::CloudConfigBundleLoader;
use codex_config::LoaderOverrides;
use codex_core::config::ConfigBuilder;
use codex_core::config::ConfigOverrides;
use codex_exec_server::EnvironmentManager;
use codex_exec_server::ExecServerRuntimePaths;
use codex_feedback::CodexFeedback;
use codex_protocol::ThreadId;
use codex_protocol::protocol::SessionSource;
use futures::FutureExt;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::error::Error;
use std::io::BufRead;
use std::io::Read;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::task::JoinSet;

type Failure = Box<dyn Error + Send + Sync>;

fn error_observation(error: &(dyn Error + 'static)) -> Value {
    let mut sources = Vec::new();
    let mut next = error.source();
    while let Some(source) = next {
        sources.push(json!({"display": source.to_string(), "debug": format!("{source:?}")}));
        next = source.source();
    }
    json!({"display": error.to_string(), "debug": format!("{error:?}"), "sources": sources})
}

async fn plugin_observation_deadline(mut deadline: watch::Receiver<Option<tokio::time::Instant>>) {
    loop {
        let current = *deadline.borrow_and_update();
        tokio::select! {
            () = async {
                match current {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => return,
            updated = deadline.changed() => {
                if updated.is_err() {
                    return;
                }
            }
        }
    }
}

async fn remote_bundle_observation(
    params: Value,
    overrides: Vec<(String, toml::Value)>,
    deadline: watch::Receiver<Option<tokio::time::Instant>>,
) -> Result<Value, Failure> {
    use codex_core_plugins::remote::RemotePluginServiceConfig;
    use codex_core_plugins::remote_bundle::download_and_install_remote_plugin_bundle_until_cancelled;
    use codex_core_plugins::remote_bundle::validate_remote_plugin_bundle;
    let home = PathBuf::from(std::env::var_os("CODEX_HOME").ok_or("explicit private CODEX_HOME required")?).canonicalize()?;
    let url = params.get("url").and_then(Value::as_str).ok_or("url required")?;
    let bundle = match validate_remote_plugin_bundle("kdr-remote-id", "kdr", "kdr-plugin", Some("1.0.0"), Some(url), params.get("appManifest").cloned()) {
        Ok(bundle) => bundle,
        Err(error) => return Ok(json!({"validationError": error_observation(&error)})),
    };
    let debug = format!("{bundle:?}");
    let stopping = plugin_observation_deadline(deadline);
    tokio::pin!(stopping);
    let config = tokio::select! {
        biased;
        () = &mut stopping => return Ok(json!({"bundleDebug": debug, "cancelled": true})),
        config = async {
            let config = ConfigBuilder::default()
                .codex_home(home.clone())
                .loader_overrides(observation_loader(&home)?)
                .cli_overrides(overrides)
                .build()
                .await?;
            Ok::<_, Failure>(config)
        } => config?,
    };
    let service = RemotePluginServiceConfig::new(
        config.chatgpt_base_url.clone(),
        config.http_client_factory(),
    );
    // Preserve cancelAfterMs as a download/installation admission budget;
    // the observation's EOF deadline also applies during config loading.
    let cancel_after = params.get("cancelAfterMs").and_then(Value::as_u64);
    let cancellation = async {
        tokio::select! {
            () = stopping => {}
            () = async {
                match cancel_after {
                    Some(ms) => tokio::time::sleep(std::time::Duration::from_millis(ms.min(60_000))).await,
                    None => std::future::pending().await,
                }
            } => {}
        }
    };
    // Never time out this await: the owner stops the pre-install stage on
    // cancellation, but any admitted blocking mutation must be joined.
    let result = download_and_install_remote_plugin_bundle_until_cancelled(
        home, bundle, service.http_clients(), cancellation,
    ).await;
    Ok(match result {
        Ok(None) => json!({"bundleDebug": debug, "cancelled": true}),
        Err(error) => json!({"bundleDebug": debug, "cancelled": false, "installError": error_observation(&error)}),
        Ok(Some(result)) => json!({"bundleDebug": debug, "cancelled": false, "installedPath": result.installed_path.display().to_string(), "installDebug": format!("{result:?}")}),
    })
}

fn emit(output: &std::sync::mpsc::SyncSender<Value>, value: Value) -> Result<(), Failure> {
    output.try_send(value).map_err(|error| std::io::Error::new(
        std::io::ErrorKind::WouldBlock, format!("bounded observation stdout unavailable: {error}"),
    ))?;
    Ok(())
}

async fn start(
    cli: &PathBuf,
    overrides: &[(String, toml::Value)],
    initialize: &InitializeParams,
) -> Result<InProcessAppServerClient, Failure> {
    let home = PathBuf::from(
        std::env::var_os("CODEX_HOME").ok_or("explicit private CODEX_HOME required")?,
    );
    let config = ConfigBuilder::default()
        .codex_home(home.clone())
        .loader_overrides(observation_loader(&home)?)
        .cli_overrides(overrides.to_vec())
        .harness_overrides(ConfigOverrides {
            codex_self_exe: Some(cli.clone()),
            ..Default::default()
        })
        .build()
        .await?;
    let paths = ExecServerRuntimePaths::from_optional_path(Some(cli.clone()))?;
    let environments = EnvironmentManager::from_codex_home_with_http_client_factory(
        config.codex_home.clone(),
        Some(paths),
        config.http_client_factory(),
    )
    .await?;
    let state_db = codex_core::init_state_db(&config).await;
    let capabilities = initialize.capabilities.clone().unwrap_or_default();
    let loader_overrides = observation_loader(&config.codex_home)?;
    Ok(InProcessAppServerClient::start(InProcessClientStartArgs {
        arg0_paths: Arg0DispatchPaths {
            codex_self_exe: Some(cli.clone()),
        },
        config: Arc::new(config),
        cli_overrides: overrides.to_vec(),
        loader_overrides,
        strict_config: false,
        cloud_config_bundle: CloudConfigBundleLoader::default(),
        feedback: CodexFeedback::new(),
        log_db: None,
        state_db,
        environment_manager: Arc::new(environments),
        config_warnings: Vec::new(),
        session_source: SessionSource::Exec,
        enable_codex_api_key_env: false,
        client_name: initialize.client_info.name.clone(),
        client_version: initialize.client_info.version.clone(),
        experimental_api: capabilities.experimental_api,
        mcp_server_openai_form_elicitation: capabilities.mcp_server_openai_form_elicitation,
        file_change_effects: capabilities.file_change_effects,
        opt_out_notification_methods: capabilities.opt_out_notification_methods.unwrap_or_default(),
        channel_capacity: 8,
    })
    .await?)
}

const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn observes(initialize: Option<&InitializeParams>, method: &str) -> bool {
    !initialize
        .and_then(|params| params.capabilities.as_ref())
        .and_then(|caps| caps.opt_out_notification_methods.as_ref())
        .is_some_and(|methods| methods.iter().any(|opt_out| opt_out == method))
}

enum RequestObservation {
    None,
    ThreadStarted,
    TurnCompleted(String),
    ProcessExited(String),
}

#[derive(Default)]
struct ProcessObservation {
    // The wire response precedes exit publication, but either may be consumed
    // first here. Count exits because a handle may be reused within a generation.
    starting: usize,
    running: usize,
    early_exits: usize,
}

#[derive(Default)]
struct Generation {
    started_threads: BTreeSet<String>,
    pending_thread_starts: BTreeSet<String>,
    completed_turns: BTreeSet<(String, String)>,
    pending_turns: BTreeSet<(String, String)>,
    processes: BTreeMap<String, ProcessObservation>,
}

impl Generation {
    fn settled(&self) -> bool {
        self.pending_thread_starts.is_empty()
            && self.pending_turns.is_empty()
            && self.processes.is_empty()
    }

    fn response(&mut self, observation: RequestObservation, response: &Value) -> Result<(), Failure> {
        match observation {
            RequestObservation::ThreadStarted => {
                if let Some(result) = response.get("result") {
                    let thread = result["thread"]["id"].as_str().ok_or("thread result missing id")?;
                    if !self.started_threads.remove(thread) {
                        self.pending_thread_starts.insert(thread.to_owned());
                    }
                }
            }
            RequestObservation::TurnCompleted(thread) => {
                // Replayed starts can return a terminal snapshot without sending
                // another notification. Only a live turn creates an obligation.
                if let Some(result) = response.get("result") {
                    let turn = &result["turn"];
                    let status = turn["status"].as_str().ok_or("turn/start result missing status")?;
                    if status == "inProgress" {
                        let turn = turn["id"].as_str().ok_or("turn/start result missing turn id")?;
                        let key = (ThreadId::from_string(&thread)?.to_string(), turn.to_owned());
                        if !self.completed_turns.contains(&key) {
                            self.pending_turns.insert(key);
                        }
                    }
                }
            }
            RequestObservation::ProcessExited(handle) => {
                let process = self.processes.get_mut(&handle).ok_or("missing process observation")?;
                process.starting -= 1;
                if response.get("result").is_some() {
                    if process.early_exits == 0 {
                        process.running += 1;
                    } else {
                        process.early_exits -= 1;
                    }
                }
                if process.starting == 0 && process.running == 0 {
                    self.processes.remove(&handle);
                }
            }
            RequestObservation::None => {}
        }
        Ok(())
    }

    fn notification(&mut self, value: &Value) -> Result<(), Failure> {
        let params = &value["params"];
        match value["method"].as_str() {
            Some("thread/started") => {
                if let Some(thread) = params["thread"]["id"].as_str()
                    && !self.pending_thread_starts.remove(thread)
                {
                    self.started_threads.insert(thread.to_owned());
                }
            }
            Some("turn/completed") => {
                if let (Some(thread), Some(turn)) =
                    (params["threadId"].as_str(), params["turn"]["id"].as_str())
                {
                    let key = (thread.to_owned(), turn.to_owned());
                    self.pending_turns.remove(&key);
                    // Another in-flight start can be a replay of this turn.
                    self.completed_turns.insert(key);
                }
            }
            Some("process/exited") => {
                if let Some(handle) = params["processHandle"].as_str()
                    && let Some(process) = self.processes.get_mut(handle)
                {
                    if process.running != 0 {
                        process.running -= 1;
                    } else if process.early_exits < process.starting {
                        process.early_exits += 1;
                    }
                    if process.starting == 0 && process.running == 0 {
                        self.processes.remove(handle);
                    }
                }
            }
            Some("process/exitUnconfirmed") => {
                return Err(format!(
                    "finite in-process observation incomplete: exit unconfirmed for process {}; cleanupPending={}",
                    params["processHandle"], params["cleanupPending"],
                ).into());
            }
            _ => {}
        }
        Ok(())
    }

    fn incomplete(&self, boundary: &str, requests: usize) -> Failure {
        format!(
            "{boundary}: admitted observation drain exceeded five seconds ({} requests, {} thread starts, {} turns, {} process handles still pending)",
            requests, self.pending_thread_starts.len(), self.pending_turns.len(), self.processes.len(),
        )
        .into()
    }
}

async fn emit_event(
    event: InProcessServerEvent,
    client: &InProcessAppServerClient,
    generation: &mut Generation,
    output: &std::sync::mpsc::SyncSender<Value>,
    retirement: Option<(&str, tokio::time::Instant)>,
) -> Result<(), Failure> {
    match event {
        InProcessServerEvent::ServerNotification(notification) => {
            let value = serde_json::to_value(notification)?;
            let observed = generation.notification(&value);
            emit(output, value)?;
            observed
        }
        InProcessServerEvent::ServerRequest(request) => {
            if let Some((boundary, deadline)) = retirement {
                tokio::time::timeout_at(deadline, client.reject_server_request(
                    request.id().clone(),
                    JSONRPCErrorError { code: -32000, message: boundary.into(), data: None },
                ))
                .await
                .map_err(|_| generation.incomplete(boundary, 0))??;
                Ok(())
            } else {
                emit(output, serde_json::to_value(request)?)
            }
        }
        InProcessServerEvent::Lagged { .. } => Err("finite in-process observation lost events".into()),
    }
}

async fn drain_generation(
    client: &mut InProcessAppServerClient,
    generation: &mut Generation,
    output: &std::sync::mpsc::SyncSender<Value>,
    boundary: &str,
    deadline: tokio::time::Instant,
) -> Result<(), Failure> {
    loop {
        // A momentarily empty queue proves nothing about pending asynchronous
        // work. Once its terminal events have been consumed, flush what is
        // already queued in this generation before retiring the receiver.
        let event = if generation.settled() {
            let Some(event) = client.next_event().now_or_never() else {
                return Ok(());
            };
            event
        } else {
            tokio::time::timeout_at(deadline, client.next_event())
                .await
                .map_err(|_| generation.incomplete(boundary, 0))?
        };
        if tokio::time::Instant::now() >= deadline {
            return Err(generation.incomplete(boundary, 0));
        }
        let event = event.ok_or("in-process event stream ended before observation drain")?;
        emit_event(event, client, generation, output, Some((boundary, deadline))).await?;
    }
}

async fn run() -> Result<(), Failure> {
    let mut arguments = std::env::args().skip(1);
    let first = arguments.next().ok_or("explicit matched Codex executable required")?;
    let cli = if first == "app-server" {
        if arguments.next().as_deref() != Some("--stdio") { return Err("stdio adapter required".into()); }
        PathBuf::from(std::env::var_os("CODEX_OBSERVATION_CLI").ok_or("explicit matched CLI environment required")?)
    } else { PathBuf::from(first) }.canonicalize()?;
    let mut overrides = Vec::new();
    while let Some(flag) = arguments.next() {
        if flag != "-c" {
            return Err("only explicit -c overrides admitted".into());
        }
        let assignment = arguments.next().ok_or("missing override")?;
        let (key, value) = assignment.split_once('=').ok_or("invalid override")?;
        let mut parsed: toml::Table = toml::from_str(&format!("value={value}"))?;
        overrides.push((
            key.to_string(),
            parsed.remove("value").ok_or("missing override value")?,
        ));
    }
    let mut client: Option<InProcessAppServerClient> = None;
    let mut initialize_params: Option<InitializeParams> = None;
    let (output_tx, output_rx) = std::sync::mpsc::sync_channel::<Value>(64);
    let (output_done_tx, mut output_done) = tokio::sync::oneshot::channel();
    let output = std::thread::spawn(move || {
        let result: Result<(), Failure> = (|| {
            let mut output = std::io::stdout().lock();
            while let Ok(value) = output_rx.recv() {
                serde_json::to_writer(&mut output, &value)?;
                output.write_all(b"\n")?;
                output.flush()?;
            }
            Ok(())
        })();
        let _ = output_done_tx.send(result);
    });
    let mut output_finished = false;
    let (input_tx, mut input_rx) = mpsc::channel(8);
    let input = std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        loop {
            let mut line = Vec::new();
            let read = (&mut input)
                .take(8 * 1024 * 1024 + 1)
                .read_until(b'\n', &mut line);
            let value = match read {
                Ok(0) => break,
                Ok(_) if line.len() <= 8 * 1024 * 1024 => {
                    serde_json::from_slice(&line).map_err(|e| e.to_string())
                }
                Ok(_) => Err("bounded input frame exceeded".into()),
                Err(error) => Err(error.to_string()),
            };
            if input_tx.blocking_send(value).is_err() {
                break;
            }
        }
    });
    let mut requests = JoinSet::new();
    let (plugin_deadline, plugin_deadlines) = watch::channel(None);
    let mut failure: Option<Failure> = None;
    let mut cleanup_failures = Vec::new();
    let mut input_closed = false;
    let mut eof_deadline = None;
    let mut generation = Generation::default();
    loop {
        let result: Result<bool, Failure> = async {
            tokio::select! {
                output = &mut output_done => {
                    output_finished = true;
                    output.map_err(|_| "stdout owner dropped")??;
                    return Err("stdout owner ended before admission closed".into());
                }
                _ = async {
                    match eof_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                }, if input_closed => return Err(generation.incomplete("EOF", requests.len())),
                incoming = input_rx.recv(), if !input_closed => {
                    let Some(incoming) = incoming else {
                        input_closed = true;
                        eof_deadline = Some(tokio::time::Instant::now() + DRAIN_TIMEOUT);
                        plugin_deadline.send_replace(eof_deadline);
                        return Ok(true)
                    };
                    let value: Value = incoming.map_err(std::io::Error::other)?;
                    let id = value.get("id").cloned().unwrap_or(Value::Null);
                    match value.get("method").and_then(Value::as_str) {
                        Some("initialize") => {
                            let params = serde_json::from_value::<InitializeParams>(value.get("params").cloned().unwrap_or(Value::Null));
                            match params {
                                Ok(params) if !params.capabilities.as_ref().is_some_and(|caps| caps.request_attestation)
                                    && params.client_info.title.is_none()
                                    && initialize_params.as_ref().is_none_or(|prior| prior == &params) => {
                                    if client.is_none() { client = Some(start(&cli, &overrides, &params).await?); }
                                    initialize_params = Some(params);
                                    emit(&output_tx, json!({"id":id,"result":client.as_ref().ok_or("client retired")?.initialize_response().raw()}))?;
                                }
                                _ => emit(&output_tx, json!({"id":id,"error":{"code":-32602,"message":"invalid, unsupported, or changed initialize parameters"}}))?,
                            }
                        },
                        Some("initialized") => {}, // public start already performed this handshake
                        Some("kdr/remotePluginBundle") => {
                            if requests.len() >= 64 { return Err("observation request capacity reached".into()); }
                            let params = value.get("params").cloned().unwrap_or(Value::Null);
                            let overrides = overrides.clone();
                            let deadline = plugin_deadlines.clone();
                            requests.spawn(async move {
                                let response = match remote_bundle_observation(params, overrides, deadline).await {
                                    Ok(result) => json!({"id": id, "result": result}),
                                    Err(error) => json!({"id": id, "error": {"code": -32000, "message": error.to_string()}}),
                                };
                                (response, RequestObservation::None)
                            });
                        },
                        Some("kdr/reconnect") => {
                            if !requests.is_empty() { return Err("reconnect requires settled requests".into()); }
                            drain_generation(
                                client.as_mut().ok_or("client retired")?,
                                &mut generation,
                                &output_tx,
                                "reconnect: old generation incomplete",
                                tokio::time::Instant::now() + DRAIN_TIMEOUT,
                            ).await?;
                            let retiring = client.take().ok_or("client retired")?;
                            let stale = retiring.request_handle();
                            retiring.shutdown_until_complete().await?;
                            generation = Generation::default();
                            let request: ClientRequest = serde_json::from_value(json!({"id":999999,"method":"thread/loaded/list","params":{}}))?;
                            let retired = stale.request(request).await.is_err();
                            client = Some(start(&cli, &overrides, initialize_params.as_ref().ok_or("initialize required")?).await?);
                            emit(&output_tx, json!({"id":id,"result":{"shutdownJoined":true,"retiredHandleRejected":retired,
                                "initialize":client.as_ref().ok_or("client retired")?.initialize_response().raw()}}))?;
                        },
                        Some(_) => {
                            if requests.len() >= 64 {
                                emit(&output_tx, json!({"id":id,"error":codex_app_server_protocol_types::overloaded_error(
                                    codex_app_server_protocol_types::OverloadReason::InFlightTaskCapacity,
                                    "observation adapter request capacity reached",
                                )}))?;
                                return Ok(true);
                            }
                            let request: ClientRequest = serde_json::from_value(value)?;
                            let terminal_methods: &[&str] = match &request {
                                ClientRequest::TurnStart { .. } => &["turn/completed"],
                                ClientRequest::ProcessSpawn { .. } => &["process/exited", "process/exitUnconfirmed"],
                                _ => &[],
                            };
                            if let Some(method) = terminal_methods.iter()
                                .find(|method| !observes(initialize_params.as_ref(), method))
                            {
                                emit(&output_tx, json!({"id":id,"error":{
                                    "code":-32602,
                                    "message":format!("finite observation requires the {method} notification for this request"),
                                }}))?;
                                return Ok(true);
                            }
                            let observation = match &request {
                                ClientRequest::ThreadStart { .. } | ClientRequest::ThreadFork { .. }
                                    if observes(initialize_params.as_ref(), "thread/started") =>
                                {
                                    RequestObservation::ThreadStarted
                                }
                                ClientRequest::TurnStart { params, .. } =>
                                    RequestObservation::TurnCompleted(params.thread_id.clone()),
                                ClientRequest::ProcessSpawn { params, .. } => {
                                    let handle = params.process_handle.clone();
                                    generation.processes.entry(handle.clone()).or_default().starting += 1;
                                    RequestObservation::ProcessExited(handle)
                                }
                                _ => RequestObservation::None,
                            };
                            let handle = client.as_ref().ok_or("client retired")?.request_handle();
                            requests.spawn(async move {
                                let response = match handle.request(request).await {
                                    Ok(Ok(result)) => json!({"id":id,"result":result}),
                                    Ok(Err(error)) => json!({"id":id,"error":error}),
                                    Err(error) => json!({"id":id,"error":{"code":-32000,"message":error.to_string()}}),
                                };
                                (response, observation)
                            });
                        },
                        None => {
                            let id: RequestId = serde_json::from_value(id)?;
                            if let Some(error) = value.get("error") {
                                client.as_ref().ok_or("client retired")?.reject_server_request(id, serde_json::from_value(error.clone())?).await?;
                            } else {
                                client.as_ref().ok_or("client retired")?.resolve_server_request(id, value.get("result").cloned().ok_or("missing server response")?).await?;
                            }
                        },
                    }
                },
                event = async { match client.as_mut() {
                    Some(client) => client.next_event().await,
                    None => std::future::pending().await,
                }} => {
                    let event = event.ok_or("in-process event stream ended before shutdown")?;
                    emit_event(
                        event,
                        client.as_ref().ok_or("client retired")?,
                        &mut generation,
                        &output_tx,
                        eof_deadline.map(|deadline| ("observation input closed", deadline)),
                    ).await?;
                },
                result = requests.join_next(), if !requests.is_empty() => {
                    let (response, observation) = result.ok_or("missing request owner")??;
                    generation.response(observation, &response)?;
                    emit(&output_tx, response)?;
                },
            }
            Ok(true)
        }.await;
        match result {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
        // The plugin owner can notice the same deadline and become ready on
        // the same select pass. Its cancelled response cannot make EOF success.
        if eof_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
            failure = Some(generation.incomplete("EOF", requests.len()));
            break;
        }
        if requests.is_empty() {
            generation.started_threads.clear();
            generation.completed_turns.clear();
            if let Some(deadline) = eof_deadline {
                if let Some(client) = client.as_mut() {
                    failure = drain_generation(
                        client, &mut generation, &output_tx, "EOF observation incomplete", deadline,
                    ).await.err();
                }
                break;
            }
        }
    }
    if failure.is_some() {
        // Also stop plugin preparation on non-EOF failures. The task joins below
        // retain ownership of any mutation the plugin store has already admitted.
        plugin_deadline.send_replace(Some(tokio::time::Instant::now()));
    }
    // Always use the production shutdown barrier, including on a failed observation.
    if let Some(client) = client
        && let Err(error) = client.shutdown_until_complete().await
    {
        if failure.is_none() { failure = Some(error.into()); }
        else { cleanup_failures.push(error.to_string()); }
    }
    while let Some(result) = requests.join_next().await {
        let result = result.map_err(|error| -> Failure { error.into() }).and_then(|(value, _)| emit(&output_tx, value));
        if let Err(error) = result {
            if failure.is_none() { failure = Some(error); }
            else { cleanup_failures.push(error.to_string()); }
        }
    }
    drop(output_tx);
    if !output_finished {
        let result: Result<(), Failure> = match tokio::time::timeout(std::time::Duration::from_secs(5), &mut output_done).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("stdout owner dropped".into()),
            Err(_) => Err("stdout owner remained blocked after cleanup".into()),
        };
        if let Err(error) = result {
            if failure.is_none() { failure = Some(error); }
            else { cleanup_failures.push(error.to_string()); }
        }
    }
    drop(input_rx);
    // On errors stdin can still be open; process ownership, not a blocking join,
    // bounds the failed observation. Normal EOF proves the reader has finished.
    if failure.is_none() {
        if input.join().is_err() { failure = Some("input reader panicked".into()); }
    }
    if failure.is_none() && output.join().is_err() {
        failure = Some("stdout owner panicked".into());
    }
    match failure {
        Some(error) if !cleanup_failures.is_empty() => Err(std::io::Error::other(format!(
            "{error}; secondary cleanup failures: {}", cleanup_failures.join("; "),
        )).into()),
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Private diagnostic inputs only. Never redirects machine-managed files or
/// changes the production loader's authority or fallback behavior.
fn observation_loader(home: &std::path::Path) -> Result<LoaderOverrides, Failure> {
    let home = home.canonicalize()?;
    let mut loader = LoaderOverrides::default();
    for (name, slot) in [
        ("CODEX_OBSERVATION_REQUIREMENTS", &mut loader.system_requirements_path),
        ("CODEX_OBSERVATION_MANAGED", &mut loader.managed_config_path),
    ] {
        if let Some(path) = std::env::var_os(name) {
            let path = PathBuf::from(path).canonicalize()?;
            if !path.starts_with(&home) || !path.is_file() { return Err("observation input must be a regular private-home file".into()); }
            *slot = Some(path);
        }
    }
    Ok(loader)
}

fn main() -> Result<(), Failure> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(16 * 1024 * 1024)
        .build()?
        .block_on(run())?;
    codex_protocol::timing::client_probe::seal_after_normal_drain();
    Ok(())
}
