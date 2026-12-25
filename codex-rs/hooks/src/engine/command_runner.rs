//! Running one hook command from admission to its recorded result.

mod capture;
mod command_line;
mod launch_fence;
mod process_custody;

use std::future::Future;
use std::io;
use std::path::Path;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::time::Instant as TokioInstant;
use tokio::time::timeout_at;
use tracing::Span;

use super::CommandShell;
use super::ConfiguredHandler;
use super::HookExecution;
use super::dispatcher::hook_execution_mode_label;
use super::dispatcher::hook_handler_type_label;
use super::dispatcher::hook_scope_label;
use super::dispatcher::scope_for_event;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookExecutionMode;
use codex_protocol::protocol::HookHandlerType;
#[cfg(windows)]
use codex_utils_pty::WINDOWS_CREATE_SUSPENDED;
#[cfg(windows)]
use codex_utils_pty::process_observation::ProcessObservationContext;

use capture::CapturedOutput;
use capture::capture_output;
use capture::finish_captured_command;
use command_line::build_command;
use launch_fence::HOOK_LAUNCH_PENDING;
use launch_fence::HookLaunchError;
use launch_fence::HookLaunchFence;
use launch_fence::begin_hook_launch;
use process_custody::HookPipes;
use process_custody::HookProcess;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

#[derive(Debug)]
pub(crate) struct CommandRunResult {
    pub started_at: i64,
    pub completed_at: i64,
    pub duration_ms: i64,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub error: Option<String>,
    pub output_failure: Option<CommandOutputFailure>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandOutputFailure {
    OutputLimit,
    InvalidStdoutUtf8,
    UnavailableBlockingInstruction,
}

const OUTPUT_LIMIT_EXCEEDED: &str = "hook output exceeded the 1 MiB per-stream limit; its decision is unavailable";
const BLOCKING_INSTRUCTION_UNUSABLE: &str = "hook exited with a blocking status, but its stderr instruction was incomplete or not valid UTF-8; do not automatically replay the hook";
const MUTABLE_INSTALL_PATH: &str = "trusted plugin command refers to its mutable install path; use PLUGIN_ROOT or CLAUDE_PLUGIN_ROOT";

impl CommandOutputFailure {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::OutputLimit => OUTPUT_LIMIT_EXCEEDED,
            Self::InvalidStdoutUtf8 => "hook stdout is not valid UTF-8",
            Self::UnavailableBlockingInstruction => BLOCKING_INSTRUCTION_UNUSABLE,
        }
    }
}

#[tracing::instrument(
    name = "codex.hooks.command",
    level = "trace",
    skip_all,
    fields(
        hook.event_name = handler.event_name.as_pascal_case_label(),
        hook.handler_type = hook_handler_type_label(HookHandlerType::Command),
        hook.execution_mode = hook_execution_mode_label(HookExecutionMode::Sync),
        hook.scope = hook_scope_label(scope_for_event(handler.event_name)),
        hook.source = handler.source.as_snake_case_label(),
        hook.display_order = handler.display_order,
        hook.configured_order = configured_order,
        hook.timeout_sec = handler.timeout_sec,
        hook.command_outcome = tracing::field::Empty,
        hook.cleanup_duration_ms = tracing::field::Empty,
    )
)]
pub(crate) async fn run_command(
    shell: &CommandShell,
    handler: &ConfiguredHandler,
    configured_order: usize,
    input_json: &str,
    cwd: &Path,
    execution: &HookExecution,
) -> CommandRunResult {
    run_owned_command(
        build_command(shell, handler, cwd),
        input_json,
        handler,
        codex_utils_pty::ManagedRootProcess::reserve_with_reclaim(),
        execution,
    )
    .await
}

async fn run_owned_command(
    command: impl Future<Output = anyhow::Result<Command>>,
    input_json: &str,
    handler: &ConfiguredHandler,
    reservation: impl Future<Output = io::Result<codex_utils_pty::ManagedRootProcess>>,
    execution: &HookExecution,
) -> CommandRunResult {
    let timeout_sec = handler.timeout_sec;
    let event_name = handler.event_name;
    let plugin_trust = handler.plugin_trust.as_ref();
    let started_at = chrono::Utc::now().timestamp();
    let started = Instant::now();
    let Some(timeout_deadline) = TokioInstant::now().checked_add(Duration::from_secs(timeout_sec))
    else {
        return finish_command_error(
            started_at,
            started,
            "hook timeout exceeds supported deadline range".to_string(),
            "spawn_error",
        );
    };
    // Early hooks can wait here for the session's PowerShell lookup.
    let mut command = match timeout_at(timeout_deadline, command).await {
        Ok(Ok(command)) => command,
        Ok(Err(error)) => {
            return finish_command_error(started_at, started, error.to_string(), "spawn_error");
        }
        Err(_) => return finish_timeout(started_at, started, timeout_sec),
    };
    #[cfg(windows)]
    let plugin_snapshot = if let Some(trust) = plugin_trust {
        // Literal install paths would reopen the mutable bundle. The supported
        // plugin-root variables instead resolve to the exact approved copy.
        let normalized = |value: &std::ffi::OsStr| {
            value.to_string_lossy().replace('/', "\\").to_lowercase()
        };
        let installed = normalized(trust.root.as_path().as_os_str());
        if command.as_std().get_args().any(|arg| normalized(arg).contains(&installed)) {
            return finish_command_error(
                started_at, started,
                MUTABLE_INSTALL_PATH.to_string(),
                "trust_error",
            );
        }
        let version = match timeout_at(timeout_deadline, trust.verified_version()).await {
            Ok(Ok(version)) => version,
            Ok(Err(error)) => {
                return finish_command_error(started_at, started, error.to_string(), "trust_error");
            }
            Err(_) => return finish_timeout(started_at, started, timeout_sec),
        };
        let new_cwd = command.as_std().get_current_dir().and_then(|cwd| {
            cwd.strip_prefix(trust.root.as_path()).ok()
                .map(|relative| version.root().as_path().join(relative))
        });
        if let Some(cwd) = new_cwd {
            command.current_dir(cwd);
        }
        // The data variables and all other approved environment settings are
        // untouched. Only source loading follows the retained version.
        command.env("PLUGIN_ROOT", version.root().as_path());
        command.env("CLAUDE_PLUGIN_ROOT", version.root().as_path());
        Some(version)
    } else {
        None
    };
    #[cfg(not(windows))]
    if let Some(trust) = plugin_trust {
        match timeout_at(timeout_deadline, trust.verify()).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                return finish_command_error(started_at, started, err.to_string(), "trust_error");
            }
            Err(_) => return finish_timeout(started_at, started, timeout_sec),
        }
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(WINDOWS_CREATE_SUSPENDED);

    let managed = match timeout_at(timeout_deadline, reservation).await {
        Ok(Ok(managed)) => managed,
        Ok(Err(err)) => {
            return finish_command_error(
                started_at,
                started,
                format!("failed to reserve hook process containment: {err}"),
                "spawn_error",
            );
        }
        Err(_) => return finish_timeout(started_at, started, timeout_sec),
    };

    if TokioInstant::now() >= timeout_deadline {
        return finish_timeout(started_at, started, timeout_sec);
    }

    let fence = HookLaunchFence::new(execution);
    let launch_state = Arc::clone(&fence.state);
    let runtime = tokio::runtime::Handle::current();
    #[cfg(windows)]
    let observation = ProcessObservationContext::current();
    let access = handler.workspace_access.clone();
    let mut launch = tokio::task::spawn_blocking(move || {
        let spawn = || {
            // The process stays suspended until the launch fence permits execution.
            #[cfg(windows)]
            if TokioInstant::now() >= timeout_deadline
                || launch_state.load(Ordering::Acquire) != HOOK_LAUNCH_PENDING
            {
                return Err(HookLaunchError::Deadline);
            }
            let child = command.spawn().map_err(HookLaunchError::Spawn)?;
            let process = HookProcess::new(
                child,
                managed,
                runtime,
                #[cfg(windows)]
                plugin_snapshot,
            );
            #[cfg(windows)]
            {
                let owned = process.running();
                let Some(pid) = owned.child.id() else {
                    return Err(HookLaunchError::Containment(
                        io::Error::other("spawned hook process has no process id"),
                        Box::new(process),
                    ));
                };
                // Dropping a process starts retained cleanup, including
                // for a suspended child received after caller timeout.
                let policy = access.as_ref().map(|access| access.borrow());
                if policy.as_ref().is_some_and(|state| !state.enabled) {
                    return Err(HookLaunchError::Containment(
                        io::Error::new(io::ErrorKind::PermissionDenied, super::PLUGIN_HOOK_DISABLED),
                        Box::new(process),
                    ));
                }
                begin_hook_launch(&launch_state, timeout_deadline)?;
                if let Err(err) = owned.managed.root.attach_and_resume(pid) {
                    return Err(HookLaunchError::Containment(err, Box::new(process)));
                }
            }
            Ok(process)
        };
        ProcessObservationContext::scope_sync(observation, spawn)
    });
    let launched = timeout_at(timeout_deadline, &mut launch).await;
    // Finish the launch fence *before* returning or doing pipe I/O. On
    // cancellation during the await its Drop performs the same settlement.
    drop(fence);
    let mut process = match launched {
        Ok(Ok(Ok(process))) => process,
        Ok(Ok(Err(HookLaunchError::Deadline))) | Err(_) => {
            // Abort a still queued task; a started worker keeps containment and
            // will clean up any process that cannot be handed back.
            launch.abort();
            return finish_timeout(started_at, started, timeout_sec);
        }
        #[cfg(windows)]
        Ok(Ok(Err(HookLaunchError::Containment(err, process)))) => {
            let _ = process.cleanup().await;
            return finish_command_error(
                started_at,
                started,
                format!("failed to contain hook process: {err}"),
                "spawn_error",
            );
        }
        Ok(Ok(Err(HookLaunchError::Spawn(err)))) => {
            return finish_command_error(started_at, started, err.to_string(), "spawn_error");
        }
        Ok(Err(err)) => {
            return finish_command_error(
                started_at,
                started,
                format!("hook spawn task failed: {err}"),
                "spawn_error",
            );
        }
    };
    if TokioInstant::now() >= timeout_deadline {
        let _ = process.cleanup().await;
        return finish_timeout(started_at, started, timeout_sec);
    }

    let owned = process.running_mut();
    let HookPipes {
        stdin,
        stdout,
        stderr,
    } = match owned.take_pipes() {
        Ok(pipes) => pipes,
        Err(err) => {
            let _ = process.cleanup().await;
            return finish_command_error(
                started_at,
                started,
                format!("failed to configure hook pipes: {err}"),
                "wait_error",
            );
        }
    };

    let write_stdin = async move {
        let Some(mut stdin) = stdin else {
            return Ok(());
        };
        match stdin.write_all(input_json.as_bytes()).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            Err(err) => Err(err),
        }
    };
    // Other events can retain a fully captured exit-2 instruction despite
    // interrupted capture. A terminal hook's instruction must not authorize a
    // new completion attempt when execution itself did not settle normally.
    let terminal = matches!(event_name, HookEventName::Stop | HookEventName::SubagentStop);
    let mut stdout_capture = CapturedOutput::default();
    let mut stderr_capture = CapturedOutput::default();
    let mut root_status = None;
    let wait_for_output = async {
        tokio::try_join!(
            async {
                owned
                    .wait_for_tree(&mut root_status)
                    .await
                    .map_err(CommandRunError::Wait)
            },
            async { write_stdin.await.map_err(CommandRunError::Stdin) },
            capture_output(stdout, &mut stdout_capture),
            capture_output(stderr, &mut stderr_capture),
        )?;
        Ok::<_, CommandRunError>(())
    };
    let completion = timeout_at(timeout_deadline, wait_for_output)
        .await
        .unwrap_or(Err(CommandRunError::Timeout));
    match completion {
        Ok(()) => {
            process.reaped();
            finish_captured_command(
                started_at,
                started,
                root_status,
                stdout_capture,
                stderr_capture,
                /*overflow*/ false,
            )
        }
        Err(CommandRunError::OutputLimit) => {
            let cleaned_status = process.cleanup().await;
            let status = root_status.or(cleaned_status);
            if terminal {
                return finish_command_run(
                    started_at,
                    started,
                    CommandRunCompletion {
                        exit_code: status.and_then(|status| status.code()),
                        stdout: stdout_capture.into_diagnostic(),
                        stderr: stderr_capture.into_diagnostic(),
                        output_failure: Some(CommandOutputFailure::OutputLimit),
                        outcome: "output_limit",
                        ..Default::default()
                    },
                );
            }
            finish_captured_command(
                started_at,
                started,
                status,
                stdout_capture,
                stderr_capture,
                /*overflow*/ true,
            )
        }
        Err(err) => {
            let cleaned_status = process.cleanup().await;
            let status = root_status.or(cleaned_status);
            if !terminal && status.as_ref().and_then(ExitStatus::code) == Some(2) {
                return finish_captured_command(
                    started_at,
                    started,
                    status,
                    stdout_capture,
                    stderr_capture,
                    /*overflow*/ false,
                );
            }
            let (error, outcome) = match err {
                CommandRunError::Stdin(err) => {
                    (format!("failed to write hook stdin: {err}"), "stdin_error")
                }
                CommandRunError::Wait(err) => (err.to_string(), "wait_error"),
                CommandRunError::Timeout => {
                    let mut result = finish_timeout(started_at, started, timeout_sec);
                    result.exit_code = status.and_then(|status| status.code());
                    result.stdout = stdout_capture.into_diagnostic();
                    result.stderr = stderr_capture.into_diagnostic();
                    return result;
                }
                CommandRunError::OutputLimit => unreachable!("handled above"),
            };
            finish_command_run(
                started_at,
                started,
                CommandRunCompletion {
                    exit_code: status.and_then(|status| status.code()),
                    stdout: stdout_capture.into_diagnostic(),
                    stderr: stderr_capture.into_diagnostic(),
                    error: Some(error),
                    outcome,
                    ..Default::default()
                },
            )
        }
    }
}

enum CommandRunError {
    Stdin(io::Error),
    Wait(io::Error),
    OutputLimit,
    Timeout,
}

#[derive(Default)]
struct CommandRunCompletion {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    error: Option<String>,
    output_failure: Option<CommandOutputFailure>,
    outcome: &'static str,
}

fn finish_command_run(
    started_at: i64,
    started: Instant,
    completion: CommandRunCompletion,
) -> CommandRunResult {
    Span::current().record("hook.command_outcome", completion.outcome);
    CommandRunResult {
        started_at,
        completed_at: chrono::Utc::now().timestamp(),
        duration_ms: started.elapsed().as_millis().try_into().unwrap_or(i64::MAX),
        exit_code: completion.exit_code,
        stdout: completion.stdout,
        stderr: completion.stderr,
        error: completion.error,
        output_failure: completion.output_failure,
    }
}

fn finish_command_error(
    started_at: i64,
    started: Instant,
    error: String,
    outcome: &'static str,
) -> CommandRunResult {
    finish_command_run(
        started_at,
        started,
        CommandRunCompletion {
            error: Some(error),
            outcome,
            ..Default::default()
        },
    )
}

fn finish_timeout(started_at: i64, started: Instant, timeout_sec: u64) -> CommandRunResult {
    finish_command_error(
        started_at,
        started,
        format!("hook timed out after {timeout_sec}s"),
        "timeout",
    )
}
