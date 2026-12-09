use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::error;
use uuid::Uuid;

use crate::exec::ExecCapturePolicy;
use crate::exec::ExecExpiration;
use crate::exec::StdoutStream;
use crate::exec::execute_exec_request;
use crate::exec_env::create_env;
use crate::sandboxing::ExecRequest;
use crate::session::TurnInput;
use crate::session::turn_context::TurnContext;
use crate::state::TaskKind;
use crate::tools::format_exec_output_str;

use crate::user_shell_command::user_shell_command_record_item_from_formatted_output;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_protocol::exec_output::StreamOutput;
use codex_protocol::items::CommandExecutionItem;
use codex_protocol::items::CommandExecutionStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecCommandSource;
use codex_protocol::protocol::TurnStartedEvent;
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

    let ready;
    let turn_environment = if let Some(environment) = turn_context.environments.primary() {
        environment
    } else if let Some(starting) = turn_context.environments.starting() {
        // This command came directly from the user, not a model action sampled
        // before the workspace instructions were observed. Wait on the captured
        // startup lease without restarting it or switching to a different cwd.
        let startup = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => Err("command aborted by user before starting".into()),
            _ = tokio::time::sleep(Duration::from_millis(USER_SHELL_TIMEOUT_MS)) => {
                Err("command timed out before starting".into())
            }
            result = starting.wait_until_ready() => result.map_err(|error| {
                format!("The local execution environment failed to start: {error}")
            }),
        };
        ready = match startup {
            Ok(environment) => environment,
            Err(message) => {
                send_user_shell_error(&session, &turn_context, &message).await;
                return;
            }
        };
        &ready
    } else {
        send_user_shell_error(&session, &turn_context, "shell is unavailable in this session").await;
        return;
    };

    // Execute the user's script under the environment's shell; this
    // allows commands that use shell features (pipes, &&, redirects, etc.).
    // We do not source rc files or otherwise reformat the script.
    let use_login_shell = true;
    let display_command = match turn_environment.shell.derive_exec_args(&command, use_login_shell) {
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
    let exec_result = execute_local_user_shell_command(
        &session,
        turn_context.as_ref(),
        turn_environment,
        &display_command,
        &call_id,
        &cancellation_token,
        exec_started_at + Duration::from_millis(USER_SHELL_TIMEOUT_MS),
    )
    .await;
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
        Ok(UserShellOutput { output, cancelled }) => {
            let formatted_output = format_exec_output_str(
                &output,
                turn_context.model_info.truncation_policy.into(),
            );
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
            observe_shell_output(operation_id, ShellOutputStage::Completed);
            session
                .emit_turn_item_completed(
                    turn_context.as_ref(),
                    TurnItem::CommandExecution(CommandExecutionItem {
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
                        status: if output.exit_code == 0 {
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
    cancelled: bool,
}

async fn execute_local_user_shell_command(
    session: &Session,
    turn_context: &TurnContext,
    turn_environment: &crate::session::turn_context::TurnEnvironment,
    display_command: &[String],
    call_id: &str,
    cancellation_token: &CancellationToken,
    deadline: Instant,
) -> Result<UserShellOutput, UserShellExecError> {
    let cwd = turn_environment.native_cwd();
    let exec_env_map = create_env(
        &turn_context.config.permissions.shell_environment_policy,
        Some(session.thread_id),
    );
    let exec_command = preserve_user_shell_native_exit_code(display_command);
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
        // `/shell` is the explicit full-access escape hatch, so it must not
        // inherit a managed proxy from the surrounding session or turn.
        expiration: ExecExpiration::Timeout(remaining).with_cancellation(cancellation_token.clone()),
        capture_policy: ExecCapturePolicy::ShellTool,
        windows_sandbox_workspace_roots: turn_context.effective_workspace_roots().to_vec(),
        permission_profile: permission_profile.clone(),
        file_system_sandbox_policy: permission_profile.file_system_sandbox_policy(),
        network_sandbox_policy: permission_profile.network_sandbox_policy(),
        arg0: None,
    };
    let stdout_stream = Some(StdoutStream {
        sub_id: turn_context.sub_id.clone(),
        call_id: call_id.to_string(),
        tx_event: session.get_tx_event(),
        delivery_recovery: None,
    });

    // Let the executor own cancellation and drain the captured streams before
    // returning. Dropping its future loses both the bytes and process outcome.
    let output = match execute_exec_request(exec_env, stdout_stream).await {
        Ok(output) => output,
        Err(codex_protocol::error::CodexErr::Sandbox(codex_protocol::error::SandboxErr::Timeout { output })) => *output,
        Err(err) => return Err(UserShellExecError::Failed(format!("{err:?}"))),
    };
    Ok(UserShellOutput {
        cancelled: output.exit_code == 130 && cancellation_token.is_cancelled(),
        output,
    })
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

/// Keeps a plain PowerShell command line's own native exit code, as the
/// model-launched shell tools do. The recorded and displayed command stay the
/// user's original script; only the spawned argv changes.
fn preserve_user_shell_native_exit_code(display_command: &[String]) -> Vec<String> {
    extract_powershell_command(display_command)
        .and_then(|(_, script)| preserve_powershell_native_exit_code(display_command, script))
        .unwrap_or_else(|| display_command.to_vec())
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

