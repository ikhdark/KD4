//! Execute one in-process session, from client startup through interruptible shutdown.

use codex_app_server_client::DEFAULT_IN_PROCESS_CHANNEL_CAPACITY;
use codex_app_server_client::EnvironmentManager;
use codex_app_server_client::ExecServerRuntimePaths;
use codex_app_server_client::InProcessAppServerClient;
use codex_app_server_client::InProcessClientStartArgs;
use codex_app_server_client::InProcessServerEvent;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::TurnInterruptParams;
use codex_app_server_protocol::TurnInterruptResponse;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use codex_app_server_protocol::TurnStatus;
use codex_git_utils::get_git_repo_root;
use codex_protocol::protocol::SessionSource;
use tokio::sync::mpsc;
use tracing::Instrument;
use tracing::info;
use tracing::warn;

use crate::CodexStatus;
use crate::EventProcessorWithJsonOutput;
use crate::ExecRunArgs;
use crate::cli::Command as ExecCommand;
use crate::event_processor::EventProcessor;
use crate::event_processor::human::EventProcessorWithHumanOutput;
use crate::input::InitialOperation;
use crate::output::ExecOutput;
use crate::recovery;
use crate::recovery::recover_completed_turn_items;
use crate::recovery::should_backfill_turn_completed_items;
use crate::resume::resolve_resume_thread_id;
use crate::server::RequestIdSequencer;
use crate::server::handle_server_request;
use crate::server::lagged_event_warning_message;
use crate::server::prepare_server_notification;
use crate::server::request_shutdown;
use crate::server::send_bootstrap_request_with_response;
use crate::server::send_request_with_response;
use crate::server::should_process_notification;
use crate::strict_output_schema;
use crate::thread_lifecycle::session_configured_from_thread_resume_response;
use crate::thread_lifecycle::session_configured_from_thread_start_response;
use crate::thread_lifecycle::thread_resume_params_from_config;
use crate::thread_lifecycle::thread_start_params_from_config;

/// Desktop publish/restart prompt (`publishLocalCodex`) from the app-server's
/// runtime provenance; exec has no Desktop build to publish.
/// Runtime warnings that ask for a Desktop republish or restart, which exec cannot act on.
const DESKTOP_RUNTIME_WARNING_CODES: [&str; 2] = ["localBuildDirty", "runningBinaryMismatch"];

/// Notifications that only feed streaming `item.progress` records. `--json`
/// consumers get the complete `item.completed` snapshots without them unless
/// they pass `--json-progress`; human output renders them and keeps the stream.
fn json_stream_opt_out_methods(json_mode: bool, json_progress: bool) -> Vec<String> {
    if !json_mode || json_progress {
        return Vec::new();
    }
    [
        "item/agentMessage/delta",
        "item/commandExecution/outputDelta",
        "item/mcpToolCall/progress",
    ]
    .map(str::to_string)
    .to_vec()
}

type PendingInterrupt = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<TurnInterruptResponse, String>> + Send>,
>;

#[derive(Debug)]
pub(super) struct ExecForcedShutdown(String);

impl std::fmt::Display for ExecForcedShutdown {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ExecForcedShutdown {}

#[derive(Default)]
struct ExecInterrupts {
    requested: bool,
    channel_closed: bool,
    interrupt_dispatched: bool,
    pending: Option<PendingInterrupt>,
    deadline: Option<tokio::time::Instant>,
    forced: Option<String>,
}

impl ExecInterrupts {
    /// All post-listener waits share the same deadline. If the first signal
    /// arrives during turn/start, arm the deadline immediately; dispatch
    /// turn/interrupt once the newly reserved ID is known.
    async fn wait_for<T>(
        &mut self,
        operation: impl std::future::Future<Output = T>,
        interrupt_rx: &mut mpsc::Receiver<()>,
        mut request_interrupt: impl FnMut() -> Option<PendingInterrupt>,
    ) -> Result<T, String> {
        if let Some(reason) = &self.forced {
            return Err(reason.clone());
        }
        tokio::pin!(operation);
        let reason = loop {
            if self.requested && !self.interrupt_dispatched
                && let Some(request) = request_interrupt()
            {
                self.interrupt_dispatched = true;
                self.pending = Some(request);
            }
            tokio::select! {
                biased;
                _ = async {
                    match self.deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => break "interruption deadline expired; turn or shutdown settlement remains unconfirmed",
                signal = interrupt_rx.recv(), if !self.channel_closed => {
                    if signal.is_none() {
                        self.channel_closed = true;
                    } else if self.requested {
                        break "second interrupt requested forced shutdown; turn or shutdown settlement remains unconfirmed";
                    } else {
                        self.requested = true;
                        self.deadline = Some(tokio::time::Instant::now() + std::time::Duration::from_secs(10));
                    }
                }
                result = async {
                    match self.pending.as_mut() {
                        Some(interrupt) => interrupt.await,
                        None => std::future::pending().await,
                    }
                }, if self.pending.is_some() => {
                    self.pending = None;
                    if let Err(error) = result { warn!(target: crate::EXEC_LOG_TARGET, "turn/interrupt failed: {error}"); }
                }
                result = &mut operation => return Ok(result),
            }
        };
        self.forced = Some(reason.to_owned());
        Err(reason.to_owned())
    }
}

/// Returns whether the turn failed after its failure was reported, so the caller
/// can exit nonzero once session state and telemetry are released.
pub(super) async fn run_exec_session(args: ExecRunArgs) -> anyhow::Result<bool> {
    let ExecRunArgs {
        arg0_paths,
        cli_overrides,
        loader_overrides,
        strict_config,
        cloud_config_bundle,
        command,
        mut config,
        exec_span,
        initial_operation,
        prompt_summary,
        json_mode,
        json_progress,
        last_message_file,
        skip_git_repo_check,
        stderr_with_ansi,
    } = args;

    let event_processor: Box<dyn EventProcessor> = match json_mode {
        true => Box::new(EventProcessorWithJsonOutput::new(last_message_file.clone())),
        _ => Box::new(EventProcessorWithHumanOutput::create_with_ansi(
            stderr_with_ansi,
            &config,
            last_message_file.clone(),
        )),
    };
    let default_cwd = config.cwd.to_path_buf();
    let default_approval_policy = config.permissions.approval_policy.value();

    if !skip_git_repo_check && get_git_repo_root(&default_cwd).is_none() {
        eprintln!("Not inside a trusted directory and --skip-git-repo-check was not specified.");
        std::process::exit(1);
    }

    // Bind before starting the agent so sandboxed tool activity cannot redirect
    // the final unsandboxed write through a link, junction or rename.
    let last_message_output = last_message_file
        .as_deref()
        .map(|path| {
            codex_file_system::BoundOutput::open(path).map_err(|error| {
                anyhow::anyhow!(
                    "failed to open last message file {}: {error}",
                    path.display()
                )
            })
        })
        .transpose()?;

    if command.is_none()
        && json_mode
        && skip_git_repo_check
        && let Some(output) = last_message_file.as_deref()
    {
        config.bind_isolated_exec_inputs(output);
    }

    let local_runtime_paths =
        ExecServerRuntimePaths::from_optional_path(arg0_paths.codex_self_exe.clone())?;
    let state_db = codex_core::init_state_db(&config).await;
    let environment_manager = EnvironmentManager::local(local_runtime_paths);
    // Unlike shared in-process handles, this command owns one runtime home.
    codex_protocol::timing::observations::configure_process(config.codex_home.as_path());
    let in_process_start_args = InProcessClientStartArgs {
        arg0_paths,
        config: std::sync::Arc::new(config.clone()),
        cli_overrides,
        loader_overrides,
        strict_config,
        cloud_config_bundle,
        log_db: None,
        state_db: state_db.clone(),
        environment_manager: std::sync::Arc::new(environment_manager),
        config_warnings: Vec::new(),
        session_source: SessionSource::Exec,
        client_name: "codex_exec".to_string(),
        client_version: env!("CARGO_PKG_VERSION").to_string(),
        experimental_api: true,
        mcp_server_openai_form_elicitation: false,
        opt_out_notification_methods: json_stream_opt_out_methods(json_mode, json_progress),
        // Only the JSON stream publishes settled file bodies to its consumer.
        file_change_effects: json_mode,
        channel_capacity: DEFAULT_IN_PROCESS_CHANNEL_CAPACITY,
    };

    let mut request_ids = RequestIdSequencer::new();
    let mut client = InProcessAppServerClient::start(in_process_start_args)
        .await
        .map_err(|err| {
            anyhow::anyhow!("failed to initialize in-process app-server client: {err}")
        })?;
    for warning in client
        .initialize_response()
        .runtime_warnings()
        .iter()
        .filter(|warning| !DESKTOP_RUNTIME_WARNING_CODES.contains(&warning.code.as_str()))
    {
        eprintln!(
            "{}",
            codex_app_server_client::format_runtime_warning(warning)
        );
    }

    // The embedded server reloads saved defaults and checks them against the
    // selected model. Don't promote an inherited effort to an explicit override
    // on thread/start, thread/resume or the subsequent turn/start.
    if config.model_reasoning_effort.is_some()
        && match config.model.as_deref() {
            Some(model) => config.inherits_reasoning_effort_for_model(model),
            None => matches!(command.as_ref(), Some(ExecCommand::Resume(_)))
                && config.has_inherited_reasoning_effort(),
        }
    {
        config.model_reasoning_effort = None;
    }
    let default_effort = config.model_reasoning_effort.clone();

    // Handle resume subcommand through existing `thread/list` + `thread/resume`
    // APIs so exec no longer reaches into rollout storage directly.
    let mut bootstrap_events = std::collections::VecDeque::new();
    let (primary_thread_id, fallback_session_configured) =
        if let Some(ExecCommand::Resume(args)) = command.as_ref() {
            let thread_id =
                resolve_resume_thread_id(&client, &config, state_db.as_ref(), args).await?;
            let response: ThreadResumeResponse = send_bootstrap_request_with_response(
                &mut client,
                &mut bootstrap_events,
                ClientRequest::ThreadResume {
                    request_id: request_ids.next(),
                    params: thread_resume_params_from_config(&config, thread_id),
                },
                "thread/resume",
            )
            .await
            .map_err(anyhow::Error::msg)?;
            let session_configured =
                session_configured_from_thread_resume_response(&response).map_err(anyhow::Error::msg)?;
            (session_configured.thread_id, session_configured)
        } else {
            let response: ThreadStartResponse = send_bootstrap_request_with_response(
                &mut client,
                &mut bootstrap_events,
                ClientRequest::ThreadStart {
                    request_id: request_ids.next(),
                    params: thread_start_params_from_config(&config),
                },
                "thread/start",
            )
            .await
            .map_err(anyhow::Error::msg)?;
            let session_configured =
                session_configured_from_thread_start_response(&response).map_err(anyhow::Error::msg)?;
            (session_configured.thread_id, session_configured)
        };

    let primary_thread_id_for_span = primary_thread_id.to_string();
    // Use the start/resume response as the authoritative bootstrap payload.
    // Waiting for a later streamed `SessionConfigured` event adds up to 10s of
    // avoidable startup latency on the in-process path.
    let session_configured = fallback_session_configured;

    exec_span.record("thread.id", primary_thread_id_for_span.as_str());

    // Only the first and second pending signals change shutdown behavior.
    let (interrupt_tx, mut interrupt_rx) = mpsc::channel::<()>(2);
    tokio::spawn(
        async move {
            while tokio::signal::ctrl_c().await.is_ok() {
                tracing::debug!(target: crate::EXEC_LOG_TARGET, "Keyboard interrupt");
                match interrupt_tx.try_send(()) {
                    Ok(()) | Err(mpsc::error::TrySendError::Full(())) => {}
                    Err(mpsc::error::TrySendError::Closed(())) => break,
                }
            }
        }
        .in_current_span(),
    );

    let output = ExecOutput::start(event_processor);
    let mut interrupts = ExecInterrupts::default();
    macro_rules! wait_for {
        ($operation:expr, $interrupt:expr) => {
            interrupts.wait_for($operation, &mut interrupt_rx, $interrupt).await
        };
    }

    let InitialOperation {
        items,
        mut output_schema,
        allow_no_prose,
    } = initial_operation;
    if let Some(schema) = &mut output_schema {
        strict_output_schema::lower_disjoint_output_records(schema);
    }
    let turn_cwd = session_configured.cwd.to_path_buf();
    info!(target: crate::EXEC_LOG_TARGET, "Codex initialized with event: {session_configured:?}");
    let mut output_errors = Vec::new();
    let start_ready = wait_for!(
        output.run(move |processor| {
            processor.print_config_summary(&config, &prompt_summary, &session_configured);
            processor.record_turn_submission();
        }),
        || None
    ).and_then(std::convert::identity);
    let task_id = match start_ready {
        Ok(((), error)) => {
            let output_failed = error.is_some();
            output_errors.extend(error);
            if output_failed && json_mode {
                Err("failed to deliver the exec stream header".to_owned())
            } else if interrupts.requested {
                Err("interrupted before submitting the turn".to_owned())
            } else {
                wait_for!(
                    send_request_with_response::<TurnStartResponse>(
                        &client,
                        ClientRequest::TurnStart {
                            request_id: request_ids.next(),
                            params: TurnStartParams {
                                thread_id: primary_thread_id_for_span.clone(),
                                client_user_message_id: None,
                                input: items.into_iter().map(Into::into).collect(),
                                responsesapi_client_metadata: None,
                                additional_context: None,
                                // Preserve the launch cwd after contention isolation.
                                cwd: Some(turn_cwd),
                                runtime_workspace_roots: None,
                                approval_policy: Some(default_approval_policy.into()),
                                permissions: None,
                                model: None,
                                service_tier: None,
                                effort: default_effort,
                                summary: None,
                                personality: None,
                                output_schema,
                                allow_no_prose: allow_no_prose.then_some(true),
                            },
                        },
                        "turn/start",
                    ),
                    || None
                )
                .and_then(std::convert::identity)
                .map(|response| response.turn.id)
            }
        }
        Err(message) => Err(message),
    };

    // Track whether a fatal turn error was reported for automation-friendly
    // exit status. A human stderr delivery error does not revoke an
    // independent accepted stdout or last-message destination.
    let mut error_seen = false;
    let mut terminal_notification_seen = false;
    let mut recovery_state = recovery::ExecRecoveryState::default();
    let mut stream_error = None;
    let mut unsubscribe = false;
    match task_id {
        Ok(task_id) => {
            info!(target: crate::EXEC_LOG_TARGET, "Sent prompt with event ID: {task_id}");
            exec_span.record("turn.id", task_id.as_str());
            let mut streamed_final_message_seen = false;
            let interrupt_handle = client.request_handle();
            let interrupt_id = request_ids.next();
            let request_interrupt = || {
                let handle = interrupt_handle.clone();
                let request = ClientRequest::TurnInterrupt {
                    request_id: interrupt_id.clone(),
                    params: TurnInterruptParams {
                        thread_id: primary_thread_id_for_span.clone(),
                        turn_id: task_id.clone(),
                    },
                };
                Some(Box::pin(async move {
                    handle
                        .request_typed::<TurnInterruptResponse>(request)
                        .await
                        .map_err(|error| error.to_string())
                }) as PendingInterrupt)
            };
            loop {
                let server_event = match wait_for!(
                    async {
                        match bootstrap_events.pop_front() {
                            Some(event) => Some(event),
                            None => client.next_event().await,
                        }
                    },
                    &request_interrupt
                ) {
                    Ok(Some(event)) => event,
                    Ok(None) => break,
                    Err(message) => {
                        stream_error = Some(message);
                        break;
                    }
                };
                let render_result = match server_event {
                    InProcessServerEvent::ServerRequest(request) => {
                        if let Err(message) = wait_for!(
                            handle_server_request(&client, request, &mut error_seen),
                            &request_interrupt
                        ) {
                            stream_error = Some(message);
                            break;
                        }
                        continue;
                    }
                    InProcessServerEvent::ServerNotification(mut notification) => {
                        if !should_process_notification(
                            &notification,
                            &primary_thread_id_for_span,
                            &task_id,
                        ) {
                            continue;
                        }
                        let received_at = u64::try_from(codex_protocol::timing::process_monotonic_ns()).ok();
                        recovery_state.backfill_complete_stream(&mut notification);
                        if should_backfill_turn_completed_items(&notification) {
                            let read_handle = client.request_handle();
                            let preparation = prepare_server_notification(
                                &primary_thread_id_for_span,
                                &task_id,
                                streamed_final_message_seen,
                                &mut notification,
                                async |completion| {
                                    recover_completed_turn_items(&read_handle, &mut request_ids, completion).await
                                },
                            );
                            match wait_for!(preparation, &request_interrupt).and_then(std::convert::identity) {
                                Ok(false) => continue,
                                Ok(true) => {}
                                Err(message) => {
                                    stream_error = Some(message);
                                    break;
                                }
                            }
                        }
                        recovery_state.observe(&notification);
                        let terminal = match &notification {
                            ServerNotification::Error(payload) if !payload.will_retry => {
                                error_seen = true;
                                None
                            }
                            ServerNotification::TurnCompleted(payload) =>
                                Some(payload.turn.status.clone()).filter(|status| *status != TurnStatus::InProgress),
                            _ => None,
                        };
                        error_seen |= matches!(&terminal, Some(TurnStatus::Failed | TurnStatus::Interrupted));
                        // Once terminal is known, the local deadline/second signal
                        // still bounds delivery, but no new turn/interrupt is needed.
                        let request_if_active = || {
                            if terminal.is_none() { request_interrupt() } else { None }
                        };
                        let rendered = wait_for!(
                            output.run(move |processor| {
                                processor.record_server_notification_received(received_at);
                                let status = processor.process_server_notification(notification);
                                (status, processor.has_streamed_final_message())
                            }),
                            request_if_active
                        ).and_then(std::convert::identity);
                        terminal_notification_seen |= terminal.is_some() && rendered.is_ok();
                        rendered
                    }
                    InProcessServerEvent::Lagged { skipped } => {
                        recovery_state.mark_gap();
                        let message = lagged_event_warning_message(skipped);
                        warn!(target: crate::EXEC_LOG_TARGET, "{message}");
                        wait_for!(
                            output.run(move |processor| {
                                let status = processor.process_warning(message);
                                (status, processor.has_streamed_final_message())
                            }),
                            &request_interrupt
                        ).and_then(std::convert::identity)
                    }
                };
                match render_result {
                    Ok(((status, has_final), error)) => {
                        streamed_final_message_seen = has_final;
                        let output_failed = error.is_some();
                        output_errors.extend(error);
                        unsubscribe = status == CodexStatus::InitiateShutdown;
                        if unsubscribe || (json_mode && output_failed) {
                            break;
                        }
                    }
                    Err(message) => {
                        stream_error = Some(message);
                        break;
                    }
                }
            }
        }
        Err(message) => stream_error = Some(message),
    }

    if !terminal_notification_seen && stream_error.is_none() {
        stream_error = Some(
            "in-process app-server event stream closed before the turn reached a terminal state"
                .to_owned(),
        );
    }
    if let Some(message) = stream_error.clone()
        && let Ok(((), error)) = wait_for!(
            output.run(move |processor| processor.process_event_stream_error(message)),
            || None
        ).and_then(std::convert::identity)
    {
        output_errors.extend(error);
    }

    // Canonical stdout does not depend on unsubscribe or persistence cleanup.
    // Keep the bound artifact behind client shutdown so surviving tool work
    // does not get an earlier opportunity to overwrite the published file.
    match wait_for!(output.run(|processor| processor.print_final_stdout()), || None)
        .and_then(std::convert::identity)
    {
        Ok((result, error)) => {
            output_errors.extend(result.err());
            output_errors.extend(error);
        }
        Err(message) => {
            stream_error.get_or_insert(message);
        }
    }
    if unsubscribe && let Err(error) = wait_for!(
        request_shutdown(&client, &mut request_ids, &primary_thread_id_for_span),
        || None
    ).and_then(std::convert::identity) {
        warn!(target: crate::EXEC_LOG_TARGET, "thread/unsubscribe failed during shutdown: {error}");
    }

    // Submit cleanup exactly once and retain its owner even if observation
    // expires. Dropping the observer never claims server or DB settlement.
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let cleanup = tokio::spawn(async move {
        let result = client.shutdown_until_complete().await;
        let _ = shutdown_tx.send(result);
        if let Some(state_db) = state_db {
            state_db.stop_backfill_worker().await;
        }
    });
    let shutdown_error = match wait_for!(shutdown_rx, || None) {
        Ok(Ok(result)) => result.err().map(|error| error.to_string()),
        Ok(Err(error)) => Some(format!("session cleanup owner stopped early: {error}")),
        Err(_) => None,
    };
    match wait_for!(
        output.run(move |processor| processor.print_final_output(last_message_output)),
        || None
    ).and_then(std::convert::identity) {
        Ok((result, error)) => {
            output_errors.extend(result.err());
            output_errors.extend(error);
        }
        Err(message) => {
            stream_error.get_or_insert(message);
        }
    }
    let (shutdown_error, cleanup_finished) = match wait_for!(cleanup, || None) {
        Ok(Ok(())) => (shutdown_error, true),
        Ok(Err(error)) => (shutdown_error.or_else(|| Some(format!("session cleanup failed: {error}"))), false),
        Err(_) => (shutdown_error, false),
    };
    if let Some(error) = shutdown_error.clone() {
        error_seen = true;
        match wait_for!(
            output.run(move |processor| processor.process_invocation_error(error)),
            || None
        ).and_then(std::convert::identity) {
            Ok(((), error)) => output_errors.extend(error),
            Err(message) => {
                stream_error.get_or_insert(message);
            }
        }
    }
    if let Some(reason) = interrupts.forced {
        return Err(ExecForcedShutdown(reason).into());
    }
    if cleanup_finished && shutdown_error.is_none()
        && !tokio::task::spawn_blocking(|| {
            codex_protocol::timing::client_probe::seal_after_normal_drain();
            codex_protocol::timing::observations::drain_after_normal_shutdown(
                std::time::Duration::from_secs(2),
            )
        }).await.unwrap_or(false)
    {
        warn!(target: crate::EXEC_LOG_TARGET, "runtime observation journal drain was not confirmed");
    }
    if !output_errors.is_empty() {
        let mut errors = output_errors.into_iter().map(|error| error.to_string()).collect::<Vec<_>>();
        errors.extend(shutdown_error);
        errors.extend(stream_error);
        anyhow::bail!("failed to deliver exec output: {}", errors.join("; "));
    }
    if let Some(message) = stream_error {
        anyhow::bail!(message);
    }
    Ok(error_seen)
}
