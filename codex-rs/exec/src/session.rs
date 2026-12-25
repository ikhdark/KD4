//! Execute one in-process session, from client startup through interruptible shutdown.

mod client_start;
mod interrupts;
mod settlement;
mod thread_open;
mod turn_events;

use codex_app_server::in_process::DEFAULT_IN_PROCESS_CHANNEL_CAPACITY;
use codex_app_server::in_process::InProcessStartArgs;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use codex_config::thread_config_loader_for_endpoint;
use codex_exec_server::EnvironmentManager;
use codex_exec_server::ExecServerRuntimePaths;
use codex_git_utils::get_git_repo_root;
use codex_protocol::protocol::SessionSource;
use tracing::info;
use tracing::warn;

use crate::EventProcessorWithJsonOutput;
use crate::ExecRunArgs;
use crate::cli::Command as ExecCommand;
use crate::event_processor::EventProcessor;
use crate::event_processor::human::EventProcessorWithHumanOutput;
use crate::input::InitialOperation;
use crate::output::ExecOutput;
use crate::server::RequestIdSequencer;
use crate::server::send_request_with_response;
use crate::strict_output_schema;
pub(super) use interrupts::ExecForcedShutdown;
use interrupts::ExecInterrupts;
use settlement::Settlement;
use thread_open::open_thread;

/// Everything the steps of a session report to its exit status.
#[derive(Default)]
struct ExecOutcome {
    // Track whether a fatal turn error was reported for automation-friendly
    // exit status. A human stderr delivery error does not revoke an
    // independent accepted stdout or last-message destination.
    error_seen: bool,
    terminal_notification_seen: bool,
    stream_error: Option<String>,
    unsubscribe: bool,
    output_errors: Vec<std::io::Error>,
}

/// A session whose thread is open, from turn submission to settlement.
struct ExecSession {
    output: ExecOutput,
    interrupts: ExecInterrupts,
    request_ids: RequestIdSequencer,
    thread_id: String,
    json_mode: bool,
    outcome: ExecOutcome,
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
    let in_process_start_args = InProcessStartArgs {
        arg0_paths,
        config: std::sync::Arc::new(config.clone()),
        cli_overrides,
        loader_overrides,
        strict_config,
        cloud_config_bundle,
        thread_config_loader: thread_config_loader_for_endpoint(
            config.experimental_thread_config_endpoint.as_deref(),
        ),
        log_db: None,
        state_db: state_db.clone(),
        environment_manager: std::sync::Arc::new(environment_manager),
        config_warnings: client_start::config_warnings(&config),
        session_source: SessionSource::Exec,
        initialize: client_start::initialize_params(json_mode, json_progress),
        // Rendering can fall this far behind before best-effort events are dropped.
        channel_capacity: 2 * DEFAULT_IN_PROCESS_CHANNEL_CAPACITY,
    };

    let mut request_ids = RequestIdSequencer::new();
    let mut client = codex_app_server::in_process::start(in_process_start_args)
        .await
        .map_err(|err| {
            anyhow::anyhow!("failed to initialize in-process app-server client: {err}")
        })?;
    client_start::print_runtime_warnings(client.initialize_response());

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

    let mut bootstrap_events = std::collections::VecDeque::new();
    // Use the start/resume response as the authoritative bootstrap payload.
    // Waiting for a later streamed `SessionConfigured` event adds up to 10s of
    // avoidable startup latency on the in-process path.
    let session_configured = open_thread(
        &mut client,
        &mut bootstrap_events,
        &mut request_ids,
        &config,
        command.as_ref(),
        state_db.as_ref(),
    )
    .await?;
    let thread_id = session_configured.thread_id.to_string();

    exec_span.record("thread.id", thread_id.as_str());

    let interrupts = ExecInterrupts::listen();
    let mut session = ExecSession {
        output: ExecOutput::start(event_processor),
        interrupts,
        request_ids,
        thread_id,
        json_mode,
        outcome: ExecOutcome::default(),
    };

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
    let start_ready = session.interrupts.wait_for(
        session.output.run(move |processor| {
            processor.print_config_summary(&config, &prompt_summary, &session_configured);
            processor.record_turn_submission();
        }),
        || None
    ).await.and_then(std::convert::identity);
    let task_id = match start_ready {
        Ok(((), error)) => {
            let output_failed = error.is_some();
            session.outcome.output_errors.extend(error);
            if output_failed && json_mode {
                Err("failed to deliver the exec stream header".to_owned())
            } else if session.interrupts.requested {
                Err("interrupted before submitting the turn".to_owned())
            } else {
                session.interrupts.wait_for(
                    send_request_with_response::<TurnStartResponse>(
                        &client,
                        ClientRequest::TurnStart {
                            request_id: session.request_ids.next(),
                            params: TurnStartParams {
                                thread_id: session.thread_id.clone(),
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
                ).await
                .and_then(std::convert::identity)
                .map(|response| response.turn.id)
            }
        }
        Err(message) => Err(message),
    };

    match task_id {
        Ok(task_id) => {
            session.follow_turn(&mut client, &mut bootstrap_events, &exec_span, task_id).await;
        }
        Err(message) => session.outcome.stream_error = Some(message),
    }

    let Settlement { shutdown_error, cleanup_finished } =
        session.settle(client, state_db, last_message_output).await;
    if let Some(reason) = session.interrupts.forced {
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
    let ExecOutcome { error_seen, stream_error, output_errors, .. } = session.outcome;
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
