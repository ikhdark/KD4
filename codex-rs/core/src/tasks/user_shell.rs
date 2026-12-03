use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use codex_exec_server::ExecOutputStream as ServerExecOutputStream;
use codex_exec_server::ExecParams;
use codex_exec_server::ExecProcess;
use codex_exec_server::ProcessOutputChunk;
use codex_exec_server::ReadResponse;
use futures::future::BoxFuture;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::error;
use tracing::warn;
use uuid::Uuid;

use crate::exec::ExecCapturePolicy;
use crate::exec::ExecExpiration;
use crate::exec::StdoutStream;
use crate::exec::execute_exec_request;
use crate::exec_env::exec_env_policy_from_shell_policy;
use crate::exec_env::CODEX_THREAD_ID_ENV_VAR;
use crate::exec_env::create_env;
use crate::sandboxing::ExecRequest;
use crate::session::TurnInput;
use crate::session::turn_context::TurnContext;
use crate::shell::Shell;
use crate::state::TaskKind;
use crate::tools::command_output_artifact::RawOutputArtifact;
use crate::tools::command_output_artifact::capture::RawOutputArtifactTask;
use crate::tools::format_exec_output_str;
use crate::tools::project_exec_output_text;
use crate::unified_exec::UNIFIED_EXEC_OUTPUT_MAX_BYTES;
use crate::unified_exec::head_tail_buffer::HeadTailBuffer;

use crate::tools::runtimes::maybe_wrap_shell_lc_with_snapshot_file;
use crate::user_shell_command::user_shell_command_record_item_from_formatted_output;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_protocol::exec_output::StreamOutput;
use codex_protocol::items::CommandExecutionItem;
use codex_protocol::items::CommandExecutionOutputMetadata;
use codex_protocol::items::CommandExecutionStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecCommandOutputDeltaEvent;
use codex_protocol::protocol::ExecCommandSource;
use codex_protocol::protocol::ExecOutputStream;
use codex_protocol::protocol::TurnStartedEvent;
use codex_sandboxing::SandboxType;
use codex_shell_command::parse_command::parse_command;
use codex_shell_command::powershell::extract_powershell_command;
use codex_shell_command::powershell::preserve_powershell_native_exit_code;

use super::SessionTask;
use super::SessionTaskResult;
use crate::session::session::Session;
use codex_protocol::models::PermissionProfile;

const USER_SHELL_TIMEOUT_MS: u64 = 60 * 60 * 1000; // 1 hour

#[derive(Clone, Copy)]
enum ShellOutputStage {
    Persist = 1,
    Completed = 2,
}

fn observe_shell_output(operation: Uuid, stage: ShellOutputStage) {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        let (high, low) = operation.as_u64_pair();
        codex_kdr_user_shell_order_v2(stage as u64, high, low);
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    let _ = (operation, stage);
}

// KDR reads these three integer arguments at the Windows x64 ABI entry.
// Keep the symbol, argument order, and phase values stable. No logging,
// command data or registration is needed on the production path.
#[cfg(all(windows, target_arch = "x86_64"))]
#[unsafe(no_mangle)]
#[inline(never)]
extern "C" fn codex_kdr_user_shell_order_v2(stage: u64, high: u64, low: u64) {
    std::hint::black_box((stage, high, low));
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UserShellCommandMode {
    /// Executes as an independent turn lifecycle (emits TurnStarted/TurnComplete
    /// via task lifecycle plumbing).
    StandaloneTurn,
    /// Executes while another turn is already active. This mode must not emit a
    /// second TurnStarted/TurnComplete pair for the same active turn.
    ActiveTurnAuxiliary,
}

#[derive(Clone)]
pub(crate) struct UserShellCommandTask {
    command: String,
}

impl UserShellCommandTask {
    pub(crate) fn new(command: String) -> Self {
        Self { command }
    }
}

impl SessionTask for UserShellCommandTask {
    fn kind(&self) -> TaskKind {
        TaskKind::Regular
    }

    fn consumes_initial_turn_input(&self) -> bool {
        false
    }

    fn span_name(&self) -> &'static str {
        "session_task.user_shell"
    }

    fn run(
        self: Arc<Self>,
        session: Arc<Session>,
        turn_context: Arc<TurnContext>,
        _input: Vec<TurnInput>,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'static, SessionTaskResult> {
        Box::pin(async move {
            execute_user_shell_command(
                session,
                turn_context,
                self.command.clone(),
                cancellation_token,
                UserShellCommandMode::StandaloneTurn,
            )
            .await;
            Ok(super::TurnTaskResult::default())
        })
    }
}

pub(crate) async fn execute_user_shell_command(
    session: Arc<Session>,
    turn_context: Arc<TurnContext>,
    command: String,
    cancellation_token: CancellationToken,
    mode: UserShellCommandMode,
) {
    session
        .services
        .session_telemetry
        .counter("codex.task.user_shell", /*inc*/ 1, &[]);

    if mode == UserShellCommandMode::StandaloneTurn {
        // Auxiliary mode runs within an existing active turn. That turn already
        // emitted TurnStarted, so emitting another TurnStarted here would create
        // duplicate turn lifecycle events and confuse clients.
        // `/compact` is an intentional exception to this standalone context path because
        // compaction requests should not include freshly reinjected context before the
        // summary/replacement history is applied.
        let event = EventMsg::TurnStarted(TurnStartedEvent {
            turn_id: turn_context.sub_id.clone(),
            trace_id: turn_context.trace_id.clone(),
            started_at: turn_context.turn_timing_state.started_at_unix_secs().await,
            model_context_window: turn_context.model_context_window(),
            collaboration_mode_kind: turn_context.collaboration_mode.mode,
        });
        session.send_event(turn_context.as_ref(), event).await;

        // Standalone shell turns bypass model sampling, but their rollout still
        // needs the same model-visible context baseline as a regular turn. Stage
        // it after TurnStarted without committing a new reference item.
        let publication: codex_protocol::error::Result<()> = async {
            let step_context = session
                .capture_step_context(Arc::clone(&turn_context))
                .await?;
            session
                .record_context_updates_and_set_reference_context_item(&step_context)
                .await?;
            Ok(())
        }
        .await;
        if let Err(error) = publication {
            send_user_shell_error(&session, &turn_context, &error.to_string()).await;
            return;
        }
    }

    let Some((turn_environment, environment_shell)) = turn_context
        .environments
        .primary()
        .and_then(|environment| environment.shell.as_ref().map(|shell| (environment, shell)))
    else {
        send_user_shell_error(
            &session,
            turn_context.as_ref(),
            "shell is unavailable in this session",
        )
        .await;
        return;
    };

    // Execute the user's script under the environment's shell; this
    // allows commands that use shell features (pipes, &&, redirects, etc.).
    // We do not source rc files or otherwise reformat the script.
    let use_login_shell = true;
    let display_command = match environment_shell.derive_exec_args(&command, use_login_shell) {
        Ok(display_command) => display_command,
        Err(error) => {
            send_user_shell_error(&session, turn_context.as_ref(), &error.to_string()).await;
            return;
        }
    };
    let cwd = turn_environment.cwd().clone();

    let operation_id = Uuid::new_v4();
    let call_id = operation_id.to_string();
    let raw_command = command;

    let parsed_cmd = parse_command(&display_command);
    session
        .emit_turn_item_started(
            turn_context.as_ref(),
            &TurnItem::CommandExecution(CommandExecutionItem {
                environment: Some(turn_environment.provenance()),
                output_metadata: None,
                id: call_id.clone(),
                process_id: None,
                parent_call_id: None,
                parent_cell_id: None,
                runtime_tool_call_id: None,
                execution_id: None,
                command: display_command.clone(),
                cwd: cwd.clone(),
                parsed_cmd: parsed_cmd.clone(),
                source: ExecCommandSource::UserShell,
                interaction_input: None,
                status: CommandExecutionStatus::InProgress,
                stdout: None,
                stderr: None,
                aggregated_output: None,
                exit_code: None,
                duration: None,
                formatted_output: None,
            }),
        )
        .await;

    let standalone_work_guard = turn_context.turn_timing_state.begin_standalone_work();
    let exec_started_at = Instant::now();
    let exec_result = if turn_environment.environment.is_remote() {
        execute_remote_user_shell_command(
            &session,
            turn_context.as_ref(),
            turn_environment,
            environment_shell,
            display_command.clone(),
            &call_id,
            &cancellation_token,
            exec_started_at,
        )
        .await
    } else {
        execute_local_user_shell_command(
            &session,
            turn_context.as_ref(),
            turn_environment,
            environment_shell,
            &display_command,
            &call_id,
            &cancellation_token,
            exec_started_at + Duration::from_millis(USER_SHELL_TIMEOUT_MS),
        )
        .await
    };
    drop(standalone_work_guard);

    match exec_result {
        Err(UserShellExecError::Cancelled) => {
            let duration = exec_started_at.elapsed();
            let aborted_message = "command aborted by user".to_string();
            persist_user_shell_output(
                &session,
                &turn_context,
                &raw_command,
                -1,
                duration,
                aborted_message.clone(),
                mode,
                operation_id,
            )
            .await;
            observe_shell_output(operation_id, ShellOutputStage::Completed);
            session
                .emit_turn_item_completed(
                    turn_context.as_ref(),
                    TurnItem::CommandExecution(CommandExecutionItem {
                        environment: Some(turn_environment.provenance()),
                        output_metadata: None,
                        id: call_id,
                        process_id: None,
                        parent_call_id: None,
                        parent_cell_id: None,
                        runtime_tool_call_id: None,
                        execution_id: None,
                        command: display_command.clone(),
                        cwd: cwd.clone(),
                        parsed_cmd: parsed_cmd.clone(),
                        source: ExecCommandSource::UserShell,
                        interaction_input: None,
                        status: CommandExecutionStatus::Failed,
                        stdout: Some(String::new()),
                        stderr: Some(aborted_message.clone()),
                        aggregated_output: Some(aborted_message.clone()),
                        exit_code: Some(-1),
                        duration: Some(duration),
                        formatted_output: Some(aborted_message),
                    }),
                )
                .await;
        }
        Ok(UserShellOutput {
            output,
            remote_projection,
            cancelled,
        }) => {
            let (formatted_output, output_metadata) = match remote_projection {
                Some((formatted_output, metadata)) => (formatted_output, Some(metadata)),
                None => (
                    format_exec_output_str(
                        &output,
                        turn_context.model_info.truncation_policy.into(),
                    ),
                    None,
                ),
            };
            let persist = || {
                persist_user_shell_output(
                    &session,
                    &turn_context,
                    &raw_command,
                    output.exit_code,
                    output.duration,
                    formatted_output.clone(),
                    mode,
                    operation_id,
                )
            };
            if cancelled {
                // Publish the model record before cancellation can interrupt
                // live completion delivery, as for cancellation before startup.
                persist().await;
            }
            let sandbox_denied = output_metadata.as_ref()
                .is_some_and(|metadata| metadata.sandbox_denied == Some(true));
            observe_shell_output(operation_id, ShellOutputStage::Completed);
            session
                .emit_turn_item_completed(
                    turn_context.as_ref(),
                    TurnItem::CommandExecution(CommandExecutionItem {
                        environment: Some(turn_environment.provenance()),
                        output_metadata,
                        id: call_id.clone(),
                        process_id: None,
                        parent_call_id: None,
                        parent_cell_id: None,
                        runtime_tool_call_id: None,
                        execution_id: None,
                        command: display_command.clone(),
                        cwd: cwd.clone(),
                        parsed_cmd: parsed_cmd.clone(),
                        source: ExecCommandSource::UserShell,
                        interaction_input: None,
                        status: if output.exit_code == 0 && !sandbox_denied {
                            CommandExecutionStatus::Completed
                        } else {
                            CommandExecutionStatus::Failed
                        },
                        stdout: Some(output.stdout.text.clone()),
                        stderr: Some(output.stderr.text.clone()),
                        aggregated_output: Some(output.aggregated_output.text.clone()),
                        exit_code: Some(output.exit_code),
                        duration: Some(output.duration),
                        formatted_output: Some(formatted_output.clone()),
                    }),
                )
                .await;

            if !cancelled {
                persist().await;
            }
        }
        Err(failure) => {
            let timed_out = matches!(failure, UserShellExecError::TimedOut);
            let message = match failure {
                UserShellExecError::TimedOut => "command timed out before starting".to_string(),
                UserShellExecError::Failed(err) => {
                    error!("user shell command failed: {err}");
                    format!("execution error: {err}")
                }
                UserShellExecError::Cancelled => unreachable!("cancellation is handled above"),
            };
            let exec_output = ExecToolCallOutput {
                exit_code: -1,
                stdout: StreamOutput::new(String::new()),
                stderr: StreamOutput::new(message.clone()),
                aggregated_output: StreamOutput::new(message.clone()),
                duration: if timed_out {
                    exec_started_at.elapsed()
                } else {
                    Duration::ZERO
                },
                timed_out,
            };
            let formatted_output = format_exec_output_str(
                &exec_output,
                turn_context.model_info.truncation_policy.into(),
            );
            observe_shell_output(operation_id, ShellOutputStage::Completed);
            session
                .emit_turn_item_completed(
                    turn_context.as_ref(),
                    TurnItem::CommandExecution(CommandExecutionItem {
                        environment: Some(turn_environment.provenance()),
                        output_metadata: None,
                        id: call_id,
                        process_id: None,
                        parent_call_id: None,
                        parent_cell_id: None,
                        runtime_tool_call_id: None,
                        execution_id: None,
                        command: display_command,
                        cwd,
                        parsed_cmd,
                        source: ExecCommandSource::UserShell,
                        interaction_input: None,
                        status: CommandExecutionStatus::Failed,
                        stdout: Some(exec_output.stdout.text.clone()),
                        stderr: Some(exec_output.stderr.text.clone()),
                        aggregated_output: Some(exec_output.aggregated_output.text.clone()),
                        exit_code: Some(exec_output.exit_code),
                        duration: Some(exec_output.duration),
                        formatted_output: Some(formatted_output.clone()),
                    }),
                )
                .await;
            persist_user_shell_output(
                &session,
                &turn_context,
                &raw_command,
                exec_output.exit_code,
                exec_output.duration,
                formatted_output,
                mode,
                operation_id,
            )
            .await;
        }
    }
}

#[derive(Debug)]
enum UserShellExecError {
    Cancelled,
    TimedOut,
    Failed(String),
}

struct UserShellOutput {
    output: ExecToolCallOutput,
    remote_projection: Option<(String, CommandExecutionOutputMetadata)>,
    cancelled: bool,
}

impl UserShellExecError {
    async fn await_stage<T>(
        stage: impl std::future::Future<Output = T>,
        cancellation_token: &CancellationToken,
        deadline: Instant,
    ) -> Result<T, Self> {
        tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => Err(Self::Cancelled),
            _ = tokio::time::sleep_until(deadline) => Err(Self::TimedOut),
            result = stage => Ok(result),
        }
    }
}

async fn execute_local_user_shell_command(
    session: &Session,
    turn_context: &TurnContext,
    turn_environment: &crate::session::turn_context::TurnEnvironment,
    environment_shell: &Shell,
    display_command: &[String],
    call_id: &str,
    cancellation_token: &CancellationToken,
    deadline: Instant,
) -> Result<UserShellOutput, UserShellExecError> {
    let cwd = turn_environment.cwd().to_abs_path().map_err(|_| {
        UserShellExecError::Failed(
            "shell working directory is not native to the Codex host".to_string(),
        )
    })?;
    let shell_snapshot_location = UserShellExecError::await_stage(
        turn_environment.shell_snapshot_for_config(turn_environment.cwd(), &turn_context.config),
        cancellation_token,
        deadline,
    )
    .await?;
    let mut exec_env_map = create_env(
        &turn_context.config.permissions.shell_environment_policy,
        Some(session.thread_id),
    );
    let exec_command = prepare_user_shell_exec_command(
        display_command,
        environment_shell,
        shell_snapshot_location.as_deref(),
        &turn_context
            .config
            .permissions
            .shell_environment_policy
            .r#set,
        &mut exec_env_map,
    );
    let permission_profile = PermissionProfile::Disabled;
    if cancellation_token.is_cancelled() {
        return Err(UserShellExecError::Cancelled);
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(UserShellExecError::TimedOut);
    }
    let exec_env = ExecRequest {
        command: exec_command,
        codex_home: turn_context.config.codex_home.clone(),
        cwd: cwd.clone().into(),
        env: exec_env_map,
        exec_server_env_config: None,
        // `/shell` is the explicit full-access escape hatch, so it must not
        // inherit a managed proxy from the surrounding session or turn.
        expiration: ExecExpiration::Timeout(remaining).with_cancellation(cancellation_token.clone()),
        capture_policy: ExecCapturePolicy::ShellTool,
        sandbox: SandboxType::None,
        windows_sandbox_policy_cwd: cwd.clone().into(),
        windows_sandbox_workspace_roots: turn_context.effective_workspace_roots().to_vec(),
        windows_sandbox_level: turn_context.windows_sandbox_level,
        windows_sandbox_private_desktop: turn_context
            .config
            .permissions
            .windows_sandbox_private_desktop,
        permission_profile: permission_profile.clone(),
        file_system_sandbox_policy: permission_profile.file_system_sandbox_policy(),
        network_sandbox_policy: permission_profile.network_sandbox_policy(),
        arg0: None,
    };
    let stdout_stream = Some(StdoutStream {
        sub_id: turn_context.sub_id.clone(),
        call_id: call_id.to_string(),
        tx_event: session.get_tx_event(),
        progress: None,
        delivery_recovery: None,
    });

    // Let the executor own cancellation and drain the captured streams before
    // returning. Dropping its future loses both the bytes and process outcome.
    let output = match execute_exec_request(exec_env, stdout_stream, /*after_spawn*/ None).await {
        Ok(output) => output,
        Err(codex_protocol::error::CodexErr::Sandbox(codex_protocol::error::SandboxErr::Timeout { output })) => *output,
        Err(err) => return Err(UserShellExecError::Failed(format!("{err:?}"))),
    };
    Ok(UserShellOutput {
        cancelled: output.exit_code == 130 && cancellation_token.is_cancelled(),
        output,
        remote_projection: None,
    })
}

async fn execute_remote_user_shell_command(
    session: &Session,
    turn_context: &TurnContext,
    turn_environment: &crate::session::turn_context::TurnEnvironment,
    environment_shell: &Shell,
    display_command: Vec<String>,
    call_id: &str,
    cancellation_token: &CancellationToken,
    started_at: Instant,
) -> Result<UserShellOutput, UserShellExecError> {
    let deadline = started_at + Duration::from_millis(USER_SHELL_TIMEOUT_MS);
    let policy = &turn_context.config.permissions.shell_environment_policy;
    let env_policy = exec_env_policy_from_shell_policy(policy);
    let shell_snapshot = UserShellExecError::await_stage(
        turn_environment.shell_snapshot_for_config(turn_environment.cwd(), &turn_context.config),
        cancellation_token,
        deadline,
    )
    .await?;
    let mut env = policy.r#set.clone();
    env.insert(
        CODEX_THREAD_ID_ENV_VAR.to_string(),
        session.thread_id.to_string(),
    );
    let wrapped_command = maybe_wrap_shell_lc_with_snapshot_file(
        &display_command,
        environment_shell,
        shell_snapshot.as_deref(),
        &policy.r#set,
        &mut env,
    );
    let display_command = preserve_user_shell_native_exit_code(&display_command, wrapped_command);
    let process_id = call_id.into();
    let exec_backend = turn_environment.exec_backend();
    let params = ExecParams {
        process_id,
        argv: display_command,
        cwd: turn_environment.cwd().clone(),
        env_policy: Some(env_policy),
        env,
        tty: false,
        pipe_stdin: false,
        arg0: None,
        sandbox: None,
        enforce_managed_network: false,
        managed_network: None,
    };
    let cleanup_tasks = session.terminal_tasks.clone();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    // The session owns startup even if the caller is cancelled before a handle
    // arrives. A late process is then terminated by the same cleanup guard.
    let cleanup = UserShellExecError::await_stage(
        async {
            session.terminal_tasks.spawn(async move {
                let started = exec_backend
                    .start(params)
                    .await
                    .map(|started| RemoteShellCleanup::new(cleanup_tasks, started.process));
                let _ = started_tx.send(started);
            });
            started_rx.await
        },
        cancellation_token,
        deadline,
    )
    .await?
    .map_err(|err| UserShellExecError::Failed(format!("{err:?}")))?
    .map_err(|err| UserShellExecError::Failed(format!("{err:?}")))?;
    // `RemoteShellCleanup::new` always owns the started process until disarmed.
    let Some(process) = cleanup.process.as_ref().map(Arc::clone) else {
        return Err(UserShellExecError::Failed(
            "remote shell startup returned no process".to_string(),
        ));
    };
    let mut capture = RemoteShellCapture::default();
    let result = UserShellExecError::await_stage(
        collect_remote_user_shell_output(session, turn_context, &*process, call_id, &mut capture),
        cancellation_token,
        deadline,
    )
    .await
    .and_then(std::convert::identity);
    let duration = started_at.elapsed();
    cleanup.disarm();
    if result.is_err() {
        terminate_remote_process_after_error(&session.terminal_tasks, process).await;
    }
    Ok(capture
        .into_output(session, turn_context, duration, result.err())
        .await)
}

struct RemoteShellCleanup {
    tasks: tokio_util::task::TaskTracker,
    process: Option<Arc<dyn ExecProcess>>,
}

impl RemoteShellCleanup {
    fn new(tasks: tokio_util::task::TaskTracker, process: Arc<dyn ExecProcess>) -> Self {
        Self {
            tasks,
            process: Some(process),
        }
    }

    fn disarm(mut self) {
        self.process = None;
    }
}

impl Drop for RemoteShellCleanup {
    fn drop(&mut self) {
        if let Some(process) = self.process.take() {
            self.tasks
                .spawn(retry_remote_user_shell_termination(process));
        }
    }
}

async fn terminate_remote_process_after_error(
    cleanup_tasks: &tokio_util::task::TaskTracker,
    process: Arc<dyn ExecProcess>,
) {
    let (attempt_tx, attempt_rx) = tokio::sync::oneshot::channel();
    cleanup_tasks.spawn(async move {
        let attempt = tokio::time::timeout(Duration::from_secs(1), process.terminate()).await;
        let confirmed = matches!(attempt, Ok(Ok(())));
        let _ = attempt_tx.send(());
        if !confirmed {
            retry_remote_user_shell_termination(process).await;
        }
    });
    let _ = attempt_rx.await;
}

async fn retry_remote_user_shell_termination(process: Arc<dyn ExecProcess>) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if process.termination_is_unreachable() || tokio::time::Instant::now() >= deadline {
            let reason = "remote user shell termination remains unconfirmed; pinned session is unreachable or cleanup budget expired";
            process.record_unresolved_termination(reason);
            warn!(process_id = %process.process_id(), "{reason}");
            return;
        }
        let attempt_deadline =
            deadline.min(tokio::time::Instant::now() + Duration::from_secs(1));
        match tokio::time::timeout_at(attempt_deadline, process.terminate()).await {
            Ok(Ok(())) => return,
            result => {
                warn!(
                    process_id = %process.process_id(),
                    error = ?result,
                    "remote user shell cleanup termination retry failed"
                );
                let wake_at = deadline.min(tokio::time::Instant::now() + Duration::from_secs(1));
                tokio::time::sleep_until(wake_at).await;
            }
        }
    }
}

struct RemoteShellLog {
    state: Arc<tokio::sync::Mutex<RawOutputArtifact>>,
    writer: Option<RawOutputArtifactTask>,
}

impl RemoteShellLog {
    fn new(session: &Session, turn_context: &TurnContext) -> Self {
        let state = Arc::new(tokio::sync::Mutex::new(RawOutputArtifact::pending(
            turn_context.config.codex_home.as_path(),
            &session.thread_id.to_string(),
        )));
        let writer =
            RawOutputArtifactTask::spawn(Some(Arc::clone(&state)), CancellationToken::new());
        Self { state, writer }
    }

    async fn write(&mut self, bytes: &[u8]) {
        RawOutputArtifactTask::write_chunk_off_executor(&mut self.writer, bytes).await;
    }

    async fn finish(mut self, incomplete: bool) -> Option<(String, bool)> {
        let mut writer = self.writer.take()?;
        if incomplete {
            writer.mark_output_gap();
        }
        writer.finish().await;
        match &*self.state.lock().await {
            RawOutputArtifact::Stored {
                id,
                truncated,
                finalized: true,
                ..
            } => Some((id.to_string(), *truncated)),
            _ => None,
        }
    }
}

#[derive(Default)]
struct RemoteShellCapture {
    stdout: HeadTailBuffer,
    stderr: HeadTailBuffer,
    aggregated: HeadTailBuffer,
    exit_code: Option<i32>,
    process_exited: bool,
    sandbox_denied: bool,
    output_drained: bool,
    stream_gaps: [bool; 2],
    log: Option<RemoteShellLog>,
}

impl RemoteShellCapture {
    async fn into_output(
        mut self,
        session: &Session,
        turn_context: &TurnContext,
        duration: Duration,
        failure: Option<UserShellExecError>,
    ) -> UserShellOutput {
        let failure_cause = failure.as_ref().map(|failure| match failure {
            UserShellExecError::Cancelled => "command aborted by user".to_string(),
            UserShellExecError::TimedOut => "command timed out".to_string(),
            UserShellExecError::Failed(err) => {
                error!("user shell command failed: {err}");
                format!("execution error: {err}")
            }
        });
        let incomplete_notice = failure_cause
            .as_ref()
            .map(|cause| format!("[remote shell output is incomplete: {cause}]\n"));
        let output_gap = self.stream_gaps.into_iter().any(|gap| gap);
        let mut decoding_lossy = false;
        let mut retained_stream = |buffer: &HeadTailBuffer, gap, notice: Option<&str>| {
            let loss_notice = if gap {
                b"\n[remote executor output was lost; retained output is incomplete]\n".as_slice()
            } else {
                &[]
            };
            let retained = buffer.to_bytes_with_loss_notice(loss_notice);
            let projected = buffer.display_bytes(&retained);
            let text = String::from_utf8_lossy(&projected);
            decoding_lossy |= projected.as_ref() != retained.as_slice()
                || matches!(text, std::borrow::Cow::Owned(_));
            StreamOutput {
                text: match notice {
                    Some(notice) => format!("{notice}{text}"),
                    None => text.into_owned(),
                },
                truncated_after_lines: None,
                truncated: failure.is_some() || gap || buffer.omitted_bytes() > 0,
            }
        };
        let output = ExecToolCallOutput {
            // An observed exit code cannot turn an incomplete observation into
            // a successful command. Preserve the existing failure sentinel.
            exit_code: if failure.is_some() {
                -1
            } else {
                self.exit_code.unwrap_or(-1)
            },
            stdout: retained_stream(&self.stdout, self.stream_gaps[0], None),
            stderr: retained_stream(
                &self.stderr,
                self.stream_gaps[1],
                incomplete_notice.as_deref(),
            ),
            aggregated_output: retained_stream(
                &self.aggregated,
                output_gap,
                incomplete_notice.as_deref(),
            ),
            duration,
            timed_out: matches!(failure, Some(UserShellExecError::TimedOut)),
        };
        let mut formatted =
            project_exec_output_text(&output, turn_context.model_info.truncation_policy.into());
        if self.sandbox_denied {
            formatted.text.push_str("\nThe remote executor reported a sandbox denial.");
        }
        let incomplete = output_gap || !self.output_drained;
        // Small commands need no artifact. If only the model projection was
        // reduced, the bounded aggregate still owns all received bytes.
        let retained_artifact = tokio::time::timeout(Duration::from_secs(1), async {
            if self.log.is_none()
                && formatted.reduced
                && self.aggregated.omitted_bytes() == 0
                && self.aggregated.retained_bytes() > 0
            {
                let mut log = RemoteShellLog::new(session, turn_context);
                log.write(&self.aggregated.to_bytes_with_loss_notice(&[]))
                    .await;
                self.log = Some(log);
            }
            self.log.take()?.finish(incomplete).await
        })
        .await
        .ok()
        .flatten();
        let raw_output_artifact_id = retained_artifact.map(|(id, incomplete)| {
            let completeness = if incomplete { " Capture is incomplete." } else { "" };
            formatted.text.push_str(&format!(
                "\nRetained remote output: use read_tool_output with artifact_id `{id}`.{completeness}"
            ));
            id
        });
        let metadata = CommandExecutionOutputMetadata {
            incarnation: None,
            process_exited: self.process_exited,
            output_drained: self.output_drained,
            aggregated_output_is_exact: !output.aggregated_output.truncated && !decoding_lossy,
            streams_are_exact: !output.stdout.truncated
                && !output.stderr.truncated
                && !decoding_lossy,
            decoding_lossy,
            display_reduced: formatted.reduced,
            search_no_match: false,
            sandbox_denied: self.sandbox_denied.then_some(true),
            failure_cause,
            raw_output_artifact_id,
        };
        UserShellOutput {
            output,
            remote_projection: Some((formatted.text, metadata)),
            cancelled: matches!(failure, Some(UserShellExecError::Cancelled)),
        }
    }
}

enum RemoteShellPageOutput<'a> {
    Eviction,
    CaptureGap(ExecOutputStream),
    Chunk(&'a ProcessOutputChunk),
}

fn remote_shell_stream(stream: ServerExecOutputStream) -> ExecOutputStream {
    match stream {
        ServerExecOutputStream::Stdout | ServerExecOutputStream::Pty => ExecOutputStream::Stdout,
        ServerExecOutputStream::Stderr => ExecOutputStream::Stderr,
    }
}

fn remote_shell_page(
    response: &ReadResponse,
    after_seq: u64,
) -> impl Iterator<Item = RemoteShellPageOutput<'_>> {
    let gap = response.output_gap.as_ref();
    let eviction = gap.is_some_and(|gap| {
        // A legacy throughSeq was an eviction watermark, not a capture position.
        gap.evicted_through_seq.unwrap_or_else(|| {
            if gap.capture_incomplete.is_empty() {
                gap.through_seq
            } else {
                0
            }
        }) > after_seq
    });
    let mut losses = gap
        .into_iter()
        .flat_map(|gap| &gap.capture_incomplete)
        .peekable();
    let mut chunks = response.chunks.iter().peekable();
    eviction
        .then_some(RemoteShellPageOutput::Eviction)
        .into_iter()
        .chain(std::iter::from_fn(move || {
            // A typed capture loss can be between two retained chunks.
            if let Some(loss) =
                losses.next_if(|loss| chunks.peek().is_none_or(|chunk| loss.seq < chunk.seq))
            {
                return Some(RemoteShellPageOutput::CaptureGap(remote_shell_stream(
                    loss.stream,
                )));
            }
            chunks.next().map(RemoteShellPageOutput::Chunk)
        }))
}

async fn collect_remote_user_shell_output(
    session: &Session,
    turn_context: &TurnContext,
    process: &dyn ExecProcess,
    call_id: &str,
    capture: &mut RemoteShellCapture,
) -> Result<(), UserShellExecError> {
    let mut after_seq = None;
    let mut closed = false;
    let mut pending_stdout_delta = Vec::new();
    let mut pending_stderr_delta = Vec::new();
    let mut aggregate_last_stream = None;

    loop {
        let mut response = process
            .read(
                after_seq,
                Some(64 * 1024),
                Some(if closed { 0 } else { 1_000 }),
            )
            .await
            .map_err(|err| UserShellExecError::Failed(format!("{err:?}")))?;
        let page_start = after_seq.unwrap_or(0);
        capture.exit_code = response.exit_code.or(capture.exit_code);
        capture.process_exited |= response.exited;
        capture.sandbox_denied |= response.exited && response.sandbox_denied;
        // Promote to the bounded raw-log owner only before the first capture
        // omission. The current aggregate is still the exact received prefix.
        let mut page_bytes = response.chunks.iter().map(|chunk| chunk.chunk.0.len());
        let needs_log = capture.log.is_none()
            && capture.aggregated.omitted_bytes() == 0
            && page_bytes
                .try_fold(capture.aggregated.retained_bytes(), |total, bytes| {
                    total
                        .checked_add(bytes)
                        .filter(|size| *size <= UNIFIED_EXEC_OUTPUT_MAX_BYTES)
                })
                .is_none();
        let prefix = needs_log.then(|| capture.aggregated.to_bytes_with_loss_notice(&[]));
        // Retain the whole read page before awaiting possible log or UI I/O.
        // Cancelling a blocked delivery must not discard bytes already read.
        for output in remote_shell_page(&response, page_start) {
            match output {
                RemoteShellPageOutput::Eviction => {
                    capture.stdout.record_output_seam();
                    capture.stderr.record_output_seam();
                    capture.aggregated.record_output_seam();
                    capture.stream_gaps = [true; 2];
                }
                RemoteShellPageOutput::CaptureGap(stream) => {
                    match stream {
                        ExecOutputStream::Stdout => {
                            capture.stdout.record_output_seam();
                            capture.stream_gaps[0] = true;
                        }
                        ExecOutputStream::Stderr => {
                            capture.stderr.record_output_seam();
                            capture.stream_gaps[1] = true;
                        }
                    }
                    if aggregate_last_stream.as_ref() == Some(&stream) {
                        capture.aggregated.record_output_seam();
                    }
                }
                RemoteShellPageOutput::Chunk(chunk) => {
                    let bytes = &chunk.chunk.0;
                    let stream = remote_shell_stream(chunk.stream);
                    match stream {
                        ExecOutputStream::Stdout => capture.stdout.push_chunk(bytes),
                        ExecOutputStream::Stderr => capture.stderr.push_chunk(bytes),
                    }
                    capture.aggregated.push_chunk(bytes);
                    if !bytes.is_empty() {
                        aggregate_last_stream = Some(stream);
                    }
                }
            }
        }
        if let Some(prefix) = prefix {
            capture.log = Some(RemoteShellLog::new(session, turn_context));
            if let Some(log) = &mut capture.log {
                log.write(&prefix).await;
            }
        }
        if let Some(log) = &mut capture.log {
            for chunk in &response.chunks {
                log.write(&chunk.chunk.0).await;
            }
        }
        if let Some(failure) = response.failure.take() {
            return Err(UserShellExecError::Failed(failure));
        }
        let drained = response.chunks.is_empty();
        for output in remote_shell_page(&response, page_start) {
            let (stream, bytes) = match output {
                RemoteShellPageOutput::Eviction => {
                    flush_remote_shell_gap(
                        session,
                        turn_context,
                        call_id,
                        ExecOutputStream::Stdout,
                        &mut pending_stdout_delta,
                    )
                    .await;
                    flush_remote_shell_gap(
                        session,
                        turn_context,
                        call_id,
                        ExecOutputStream::Stderr,
                        &mut pending_stderr_delta,
                    )
                    .await;
                    continue;
                }
                RemoteShellPageOutput::CaptureGap(stream) => (stream, None),
                RemoteShellPageOutput::Chunk(chunk) => {
                    after_seq = Some(chunk.seq);
                    (
                        remote_shell_stream(chunk.stream),
                        Some(chunk.chunk.0.as_slice()),
                    )
                }
            };
            let pending = match stream {
                ExecOutputStream::Stdout => &mut pending_stdout_delta,
                ExecOutputStream::Stderr => &mut pending_stderr_delta,
            };
            if let Some(bytes) = bytes {
                pending.extend_from_slice(bytes);
                emit_remote_user_shell_delta(
                    session,
                    turn_context,
                    call_id,
                    stream,
                    pending,
                    false,
                )
                .await;
            } else {
                flush_remote_shell_gap(session, turn_context, call_id, stream, pending).await;
            }
        }
        after_seq = response.next_seq.checked_sub(1).or(after_seq);
        closed = response.closed;
        // Process closure does not imply that this bounded read returned its
        // final page. Preserve the original caller's cancellation/deadline.
        if closed && drained {
            capture.output_drained = true;
            emit_remote_user_shell_delta(
                session,
                turn_context,
                call_id,
                ExecOutputStream::Stdout,
                &mut pending_stdout_delta,
                true,
            )
            .await;
            emit_remote_user_shell_delta(
                session,
                turn_context,
                call_id,
                ExecOutputStream::Stderr,
                &mut pending_stderr_delta,
                true,
            )
            .await;
            return Ok(());
        }
    }
}

async fn flush_remote_shell_gap(
    session: &Session,
    turn_context: &TurnContext,
    call_id: &str,
    stream: ExecOutputStream,
    pending: &mut Vec<u8>,
) {
    if !pending.is_empty() {
        let tail = std::mem::take(pending);
        send_remote_user_shell_delta(
            session,
            turn_context,
            call_id,
            stream,
            String::from_utf8_lossy(&tail).as_bytes(),
        )
        .await;
    }
}

async fn emit_remote_user_shell_delta(
    session: &Session,
    turn_context: &TurnContext,
    call_id: &str,
    stream: ExecOutputStream,
    pending: &mut Vec<u8>,
    flush_incomplete: bool,
) {
    let mut remaining = pending.as_slice();
    while let Some(prefix) = crate::unified_exec::head_tail_buffer::split_valid_utf8_prefix_with_max(
        &mut remaining,
        64 * 1024,
        flush_incomplete,
    ) {
        send_remote_user_shell_delta(session, turn_context, call_id, stream.clone(), prefix).await;
    }
    let consumed = pending.len() - remaining.len();
    pending.drain(..consumed);
}

async fn send_remote_user_shell_delta(
    session: &Session,
    turn_context: &TurnContext,
    call_id: &str,
    stream: ExecOutputStream,
    bytes: &[u8],
) {
    session
        .send_event(
            turn_context,
            EventMsg::ExecCommandOutputDelta(ExecCommandOutputDeltaEvent {
                call_id: call_id.to_string(),
                stream,
                chunk: bytes.to_vec(),
            }),
        )
        .await;
}

async fn send_user_shell_error(session: &Session, turn_context: &TurnContext, message: &str) {
    session
        .send_event(
            turn_context,
            EventMsg::Error(ErrorEvent {
                message: message.to_string(),
                codex_error_info: None,
            }),
        )
        .await;
}

fn prepare_user_shell_exec_command(
    display_command: &[String],
    shell: &Shell,
    shell_snapshot: Option<&crate::shell_snapshot::ShellSnapshotFile>,
    shell_environment_set: &HashMap<String, String>,
    exec_env_map: &mut HashMap<String, String>,
) -> Vec<String> {
    {
        let command = maybe_wrap_shell_lc_with_snapshot_file(
            display_command,
            shell,
            shell_snapshot,
            shell_environment_set,
            exec_env_map,
            // On Windows, arg0 has already prepended the package path to the
            // process PATH before create_env() builds exec_env_map. Shell
            // snapshot replay does not need additional runtime path entries.
        );
        preserve_user_shell_native_exit_code(display_command, command)
    }
}

/// Keeps a plain PowerShell command line's own native exit code, as the
/// model-launched shell tools do. The recorded and displayed command stay the
/// user's original script; only the spawned argv changes.
fn preserve_user_shell_native_exit_code(
    display_command: &[String],
    command: Vec<String>,
) -> Vec<String> {
    extract_powershell_command(display_command)
        .and_then(|(_, script)| preserve_powershell_native_exit_code(&command, script))
        .unwrap_or(command)
}

async fn persist_user_shell_output(
    session: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    raw_command: &str,
    exit_code: i32,
    duration: Duration,
    formatted_output: String,
    mode: UserShellCommandMode,
    operation_id: Uuid,
) {
    observe_shell_output(operation_id, ShellOutputStage::Persist);
    let output_item = user_shell_command_record_item_from_formatted_output(
        raw_command,
        exit_code,
        duration,
        formatted_output,
        turn_context.model_info.truncation_policy.into(),
    );

    if mode == UserShellCommandMode::StandaloneTurn {
        if let Err(error) = session
            .record_conversation_items(turn_context, std::slice::from_ref(&output_item))
            .await
        {
            send_user_shell_error(
                session,
                turn_context,
                &format!("Shell output was not recorded: {error}"),
            )
            .await;
            return;
        }
        // Standalone shell turns can run before any regular user turn, so
        // explicitly materialize rollout persistence after recording output.
        session.ensure_rollout_materialized().await;
        return;
    }

    // The user explicitly ran the command, but its completed output is
    // runtime context, not a new user instruction for the active turn.
    if let Err(error) = session
        .inject_internal_no_new_turn(vec![output_item], Some(turn_context))
        .await
    {
        send_user_shell_error(
            session,
            turn_context,
            &format!("Shell output was not delivered: {error}"),
        )
        .await;
    }
}

