mod capture;

use std::future::Future;
use std::io;
use std::io::ErrorKind;
use std::path::Path;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use tokio::io::AsyncWriteExt;
use tokio::process::ChildStderr;
use tokio::process::ChildStdin;
use tokio::process::ChildStdout;
use tokio::process::Command;
use tokio::task::JoinHandle;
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

const HOOK_TERMINATION_TIMEOUT: Duration = Duration::from_secs(2);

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

impl CommandOutputFailure {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::OutputLimit => {
                "hook output exceeded the 1 MiB per-stream limit; its decision is unavailable"
            }
            Self::InvalidStdoutUtf8 => "hook stdout is not valid UTF-8",
            Self::UnavailableBlockingInstruction => {
                "hook exited with a blocking status, but its stderr instruction was incomplete or not valid UTF-8; do not automatically replay the hook"
            }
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
    run_command_with_reservation(
        shell,
        handler,
        input_json,
        cwd,
        execution,
        codex_utils_pty::ManagedRootProcess::reserve_with_reclaim(),
    )
    .await
}

async fn run_command_with_reservation(
    shell: &CommandShell,
    handler: &ConfiguredHandler,
    input_json: &str,
    cwd: &Path,
    execution: &HookExecution,
    reservation: impl Future<Output = io::Result<codex_utils_pty::ManagedRootProcess>>,
) -> CommandRunResult {
    let mut command = match build_command(shell, handler) {
        Ok(command) => command,
        Err(error) => {
            return finish_command_error(
                chrono::Utc::now().timestamp(),
                Instant::now(),
                error.to_string(),
                "spawn_error",
            );
        }
    };
    command.current_dir(cwd);
    run_owned_command(
        command,
        input_json,
        handler,
        reservation,
        execution,
    )
    .await
}

async fn run_owned_command(
    mut command: Command,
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
                "trusted plugin command refers to its mutable install path; use PLUGIN_ROOT or CLAUDE_PLUGIN_ROOT".to_string(),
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
                        io::Error::new(io::ErrorKind::PermissionDenied, "workspace policy disabled this plugin hook"),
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

const HOOK_LAUNCH_PENDING: u8 = 0;
const HOOK_LAUNCH_ENTERED: u8 = 1;
const HOOK_LAUNCH_CANCELLED: u8 = 2;

struct HookLaunchFence<'a> {
    state: Arc<AtomicU8>,
    execution: &'a HookExecution,
}

impl<'a> HookLaunchFence<'a> {
    fn new(execution: &'a HookExecution) -> Self {
        Self {
            state: Arc::new(AtomicU8::new(HOOK_LAUNCH_PENDING)),
            execution,
        }
    }
}

impl Drop for HookLaunchFence<'_> {
    fn drop(&mut self) {
        if self.state.compare_exchange(
            HOOK_LAUNCH_PENDING,
            HOOK_LAUNCH_CANCELLED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) == Err(HOOK_LAUNCH_ENTERED)
        {
            self.execution.mark_effects_possible();
        }
    }
}

enum HookLaunchError {
    Deadline,
    Spawn(io::Error),
    #[cfg(windows)]
    Containment(io::Error, Box<HookProcess>),
}

fn begin_hook_launch(state: &AtomicU8, deadline: TokioInstant) -> Result<(), HookLaunchError> {
    if TokioInstant::now() >= deadline
        || state
            .compare_exchange(
                HOOK_LAUNCH_PENDING,
                HOOK_LAUNCH_ENTERED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
    {
        return Err(HookLaunchError::Deadline);
    }
    Ok(())
}

// This wrapper is transferred from the blocking spawn worker to the waiter.
// Dropping either side without accepting the handoff starts retained cleanup;
// admission does not get released merely because the caller stopped waiting.
type HookChild = tokio::process::Child;

struct HookProcess {
    running: Option<RunningHook>,
    runtime: tokio::runtime::Handle,
}

impl HookProcess {
    fn new(
        child: HookChild,
        managed: codex_utils_pty::ManagedRootProcess,
        runtime: tokio::runtime::Handle,
        #[cfg(windows)] plugin_snapshot: Option<Arc<super::plugin_trust::snapshot::PluginSnapshot>>,
    ) -> Self {
        Self {
            running: Some(RunningHook {
                child,
                #[cfg(windows)]
                managed: HookJobTermination::new(managed),
                #[cfg(windows)]
                _plugin_snapshot: plugin_snapshot,
            }),
            runtime,
        }
    }

    #[cfg(windows)]
    fn running(&self) -> &RunningHook {
        self.running.as_ref().unwrap_or_else(|| unreachable!("owned hook process"))
    }

    fn running_mut(&mut self) -> &mut RunningHook {
        self.running.as_mut().unwrap_or_else(|| unreachable!("owned hook process"))
    }

    fn reaped(&mut self) {
        self.running = None;
    }

    fn spawn_cleanup(&mut self) -> Option<JoinHandle<Option<ExitStatus>>> {
        let running = self.running.take()?;
        Some(self.runtime.spawn(running.terminate_and_reap()))
    }

    async fn cleanup(mut self) -> Option<ExitStatus> {
        let elapsed = Instant::now();
        let deadline = TokioInstant::now() + HOOK_TERMINATION_TIMEOUT;
        let mut cleanup = self.spawn_cleanup()?;
        let status = match timeout_at(deadline, &mut cleanup).await {
            Ok(Ok(status)) => status,
            Ok(Err(err)) => {
                tracing::warn!("hook process cleanup task failed: {err}");
                None
            }
            Err(_) => {
                tracing::warn!("timed out waiting for retained hook process cleanup");
                None
            }
        };
        let duration_ms = elapsed.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
        Span::current().record("hook.cleanup_duration_ms", duration_ms);
        status
    }
}

impl Drop for HookProcess {
    fn drop(&mut self) {
        // Dropping the join handle does not cancel the cleanup owner.
        drop(self.spawn_cleanup());
    }
}

struct RunningHook {
    child: HookChild,
    #[cfg(windows)]
    managed: HookJobTermination,
    // The exact version survives a cancelled caller and retained Job cleanup.
    #[cfg(windows)]
    _plugin_snapshot: Option<Arc<super::plugin_trust::snapshot::PluginSnapshot>>,
}

struct HookPipes {
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    stderr: ChildStderr,
}

impl RunningHook {
    fn take_pipes(&mut self) -> io::Result<HookPipes> {
        let stdin = self.child.stdin.take();
        let stdout = self
            .child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("stdout was unavailable"))?;
        let stderr = self
            .child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("stderr was unavailable"))?;
        Ok(HookPipes {
            stdin,
            stdout,
            stderr,
        })
    }

    async fn wait_for_tree(&mut self, root_status: &mut Option<ExitStatus>) -> io::Result<()> {
        *root_status = Some(self.child.wait().await?);
        #[cfg(windows)]
        self.managed.terminate().await?;
        Ok(())
    }

    async fn terminate_and_reap(mut self) -> Option<ExitStatus> {
        // Send the root kill immediately, rather than waiting out the Job
        // termination budget before trying the fallback. Waiting for both
        // operations happens under one caller budget; this task retains custody.
        // On Windows forced termination can report an ordinary-looking
        // numeric exit code. Only a status observed before our kill is
        // authoritative for interpreting hook decisions.
        let before_kill = self.child.try_wait().ok().flatten();
        Self::log_root_kill(self.child.start_kill());
        #[cfg(windows)]
        if let Err(err) = self.managed.terminate().await {
            tracing::warn!("failed to terminate hook process Job Object: {err:?}");
        }
        if let Err(err) = self.child.wait().await {
            tracing::warn!("failed to reap hook process: {err:?}");
        }
        before_kill
    }

    fn log_root_kill(result: io::Result<()>) {
        if let Err(err) = result
            && err.kind() != io::ErrorKind::InvalidInput
            && err.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!("failed to kill hook process: {err:?}");
        }
    }
}

// The normal wait and its timeout recovery must observe the same native
// termination attempt. Dropping their wait future leaves the blocking owner
// in custody of the job and its admission.
#[cfg(windows)]
struct HookJobTermination {
    root: Arc<codex_utils_pty::ManagedRootProcess>,
    worker: Option<JoinHandle<io::Result<()>>>,
}

#[cfg(windows)]
impl HookJobTermination {
    fn new(root: codex_utils_pty::ManagedRootProcess) -> Self {
        Self {
            root: Arc::new(root),
            worker: None,
        }
    }

    async fn terminate(&mut self) -> io::Result<()> {
        let worker = self.worker.get_or_insert_with(|| {
            let root = Arc::clone(&self.root);
            tokio::task::spawn_blocking(move || root.terminate())
        });
        let result = worker.await;
        self.worker = None;
        result.map_err(io::Error::other)?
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

fn build_command(shell: &CommandShell, handler: &ConfiguredHandler) -> io::Result<Command> {
    let pwsh_path = shell.pwsh_path.as_deref().ok_or_else(|| {
        io::Error::new(ErrorKind::NotFound, "PowerShell 7 is unavailable for hook execution")
    })?;
    let mut command = Command::new(pwsh_path);
    command
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(plugin_command(handler))
        .envs(&handler.env);
    Ok(command)
}

// Keep plugin paths in the environment. Substituting their values into shell
// source causes legal path characters to be interpreted as executable syntax.
fn plugin_command(handler: &ConfiguredHandler) -> String {
    let mut script = handler.command.clone();
    for key in [
        "PLUGIN_ROOT",
        "CLAUDE_PLUGIN_ROOT",
        "PLUGIN_DATA",
        "CLAUDE_PLUGIN_DATA",
    ] {
        if handler.env.contains_key(key) {
            script = script.replace(&format!("${{{key}}}"), &format!("${{env:{key}}}"));
        }
    }
    script
}
