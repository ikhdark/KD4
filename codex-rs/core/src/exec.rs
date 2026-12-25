//! Running one captured, non-interactive command.

mod capture;
mod expiration;
mod output_delta_limit;

use capture::consume_output;

use std::collections::HashMap;
use std::io;

use std::path::PathBuf;
use std::process::ExitStatus;
use std::time::Duration;
use std::time::Instant;

use async_channel::Sender;

use crate::sandboxing::ExecRequest;
use crate::sandboxing::SandboxPermissions;
use crate::spawn::SpawnChildRequest;
use crate::spawn::StdioPolicy;
use crate::spawn::spawn_child_with_observation_async;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::error::SandboxErr;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_protocol::exec_output::StreamOutput;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::Event;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_pty::DEFAULT_OUTPUT_BYTES_CAP;
use codex_utils_pty::ManagedRootProcess;

pub(crate) use codex_code_mode::command_outcome::DEFAULT_COMMAND_STALL_TIMEOUT_MS;
pub use expiration::DEFAULT_EXEC_COMMAND_TIMEOUT_MS;
pub use expiration::ExecExpiration;
pub use expiration::ExecExpirationOutcome;
pub(crate) use output_delta_limit::EXEC_OUTPUT_DELTA_CAP_NOTICE;
pub(crate) use output_delta_limit::OutputDeltaDecision;
pub(crate) use output_delta_limit::OutputDeltaLimiter;

// Hardcode these since it does not seem worth including the libc crate just
// for these.
const TIMEOUT_CODE: i32 = 64;
const EXIT_CODE_SIGNAL_BASE: i32 = 128; // conventional shell: 128 + signal
pub(crate) const EXEC_TIMEOUT_EXIT_CODE: i32 = 124; // conventional timeout exit code

/// Hard cap on bytes retained from exec stdout/stderr/aggregated output.
///
/// This mirrors unified exec's output cap so a single runaway command cannot
/// OOM the process by dumping huge amounts of data to stdout/stderr.
const EXEC_OUTPUT_MAX_BYTES: usize = DEFAULT_OUTPUT_BYTES_CAP;

// Wait for the stdout/stderr collection tasks but guard against them
// hanging forever. In the normal case, both pipes are closed once the child
// terminates so the tasks exit quickly. However, if the child process
// spawned grandchildren that inherited its stdout/stderr file descriptors
// those pipes may stay open after we `kill` the direct child on timeout.
// That would cause the `read_capped` tasks to block on `read()`
// indefinitely, effectively hanging the whole agent.
pub const IO_DRAIN_TIMEOUT_MS: u64 = 2_000; // 2 s should be plenty for local pipes

pub(crate) const EMPTY_COMMAND: &str = "command args are empty";

fn empty_command() -> CodexErr {
    CodexErr::Io(io::Error::new(io::ErrorKind::InvalidInput, EMPTY_COMMAND))
}

#[derive(Debug)]
pub struct ExecParams {
    pub command: Vec<String>,
    pub codex_home: AbsolutePathBuf,
    pub cwd: AbsolutePathBuf,
    pub expiration: ExecExpiration,
    pub capture_policy: ExecCapturePolicy,
    pub env: HashMap<String, String>,
    pub sandbox_permissions: SandboxPermissions,
    pub justification: Option<String>,
    pub arg0: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExecCapturePolicy {
    /// Shell-like execs keep the historical output cap and timeout behavior.
    #[default]
    ShellTool,
    /// Trusted internal helpers can buffer the full child output in memory
    /// without the shell-oriented output cap. Expiration remains independent.
    FullBuffer,
}

impl ExecCapturePolicy {
    fn retained_bytes_cap(self) -> Option<usize> {
        match self {
            Self::ShellTool => Some(EXEC_OUTPUT_MAX_BYTES),
            Self::FullBuffer => None,
        }
    }

}

#[derive(Clone)]
pub(crate) struct StdoutStream {
    pub sub_id: String,
    pub call_id: String,
    pub tx_event: Sender<Event>,
}

/// Builds a direct execution request for async command consumers.
pub async fn build_exec_request_async(
    params: ExecParams,
    permission_profile: &PermissionProfile,
    sandbox_cwd: &AbsolutePathBuf,
    windows_sandbox_workspace_roots: &[AbsolutePathBuf],
) -> Result<ExecRequest> {
    build_exec_request(
        params,
        permission_profile,
        sandbox_cwd,
        windows_sandbox_workspace_roots,
    )
}

/// Builds a direct request only when the effective policy permits direct execution.
pub fn build_exec_request(
    params: ExecParams,
    permission_profile: &PermissionProfile,
    sandbox_cwd: &AbsolutePathBuf,
    windows_sandbox_workspace_roots: &[AbsolutePathBuf],
) -> Result<ExecRequest> {
    let ExecParams {
        command,
        codex_home,
        cwd,
        env,
        expiration,
        capture_policy,
        // Preserve the existing helper's argv0 behavior.
        arg0: _,
        justification: _,
        sandbox_permissions: _,
    } = params;

    if command.is_empty() {
        return Err(empty_command());
    }
    codex_sandboxing::ensure_permission_profile_supported(permission_profile)?;
    let workspace_roots = if windows_sandbox_workspace_roots.is_empty() {
        vec![sandbox_cwd.clone()]
    } else {
        windows_sandbox_workspace_roots.to_vec()
    };
    Ok(ExecRequest::new(
        command,
        codex_home,
        cwd,
        env,
        expiration,
        capture_policy,
        workspace_roots,
        permission_profile.clone(),
        None,
    ))
}

pub(crate) async fn execute_exec_request(
    exec_request: ExecRequest,
    stdout_stream: StdoutStream,
) -> Result<ExecToolCallOutput> {
    let ExecRequest {
        command,
        codex_home,
        cwd,
        env,
        expiration,
        capture_policy,
        arg0,
        ..
    } = exec_request;

    // TODO(anp): Keep PathUri through the local process launch boundary.
    let cwd = cwd
        .to_abs_path()
        .map_err(|err| CodexErr::InvalidRequest(format!("invalid exec cwd: {err}")))?;
    let params = ExecParams {
        command,
        codex_home,
        cwd,
        expiration,
        capture_policy,
        env,
        sandbox_permissions: SandboxPermissions::UseDefault,
        justification: None,
        arg0,
    };

    let start = Instant::now();
    let raw_output_result = exec(params, stdout_stream).await;
    let duration = start.elapsed();
    finalize_exec_result(raw_output_result, duration)
}

fn finalize_exec_result(
    raw_output_result: std::result::Result<RawExecToolCallOutput, CodexErr>,
    duration: Duration,
) -> Result<ExecToolCallOutput> {
    match raw_output_result {
        Ok(raw_output) => {
            let timed_out = raw_output.timed_out;

            let mut exit_code = raw_output.exit_status.code().unwrap_or(-1);
            if timed_out {
                exit_code = EXEC_TIMEOUT_EXIT_CODE;
            }

            let stdout = raw_output.stdout.from_utf8_lossy();
            let stderr = raw_output.stderr.from_utf8_lossy();
            let aggregated_output = raw_output.aggregated_output.from_utf8_lossy();
            let exec_output = ExecToolCallOutput {
                exit_code,
                stdout,
                stderr,
                aggregated_output,
                duration,
                timed_out,
            };

            if timed_out {
                return Err(CodexErr::Sandbox(SandboxErr::Timeout {
                    output: Box::new(exec_output),
                }));
            }

            Ok(exec_output)
        }
        Err(err) => {
            tracing::error!("exec error: {err}");
            Err(err)
        }
    }
}

#[derive(Debug)]
struct RawExecToolCallOutput {
    pub exit_status: ExitStatus,
    pub stdout: StreamOutput<Vec<u8>>,
    pub stderr: StreamOutput<Vec<u8>>,
    pub aggregated_output: StreamOutput<Vec<u8>>,
    pub timed_out: bool,
}

/// This is a general-purpose function for executing a command specified by
/// [ExecParams]. Events are reported via `stdout_stream`.
/// Commands always run with full network access.
async fn exec(
    params: ExecParams,
    stdout_stream: StdoutStream,
) -> Result<RawExecToolCallOutput> {
    let ExecParams {
        command,
        codex_home: _,
        cwd,
        env,
        arg0,
        expiration,
        capture_policy,

        // These fields are related to approvals, so can be ignored here.
        sandbox_permissions: _,
        justification: _,
    } = params;

    let (program, args) = command.split_first().ok_or_else(empty_command)?;
    let arg0_ref = arg0.as_deref();
    let check_before_spawn = || {
        if expiration.is_cancelled() {
            Err(io::Error::new(io::ErrorKind::Interrupted, "execution cancelled before spawn"))
        } else {
            Ok(())
        }
    };
    check_before_spawn()?;
    let managed_root = ManagedRootProcess::reserve_with_reclaim().await?;
    check_before_spawn()?;
    let (child, observation, managed_root) = spawn_child_with_observation_async(
        SpawnChildRequest {
            program: PathBuf::from(program),
            args: args.into(),
            arg0: arg0_ref,
            cwd,
            stdio_policy: StdioPolicy::RedirectForShellTool,
            env,

            creation_flags: 0,
        },
        managed_root,
    )
    .await?
    .into_parts();
    // Creation already happened, even if containment fails below.
    crate::tools::tool_dispatch_trace::mark_exec_process_spawned();
    let attach_result = child
        .id()
        .ok_or_else(|| io::Error::other("missing child process id"))
        .and_then(|pid| {
            // Creation can wait on a blocking worker. If cancelled meanwhile,
            // contain the suspended root without letting its command run.
            // The normal capture owner still terminates, reaps and reports it.
            if expiration.is_cancelled() {
                managed_root.attach(pid)
            } else {
                managed_root.attach_and_resume(pid)
            }
        });
    if let Err(err) = attach_result {
        // Cleanup may outlive this caller and its task-local timing scope.
        let timing = crate::tools::tool_dispatch_trace::active_tool_dispatch_timing();
        let root_observation = observation.clone();
        let lifecycle_id = managed_root.id();
        let cleanup = managed_root.cleanup_after_failed_attach_with_exit_observer(
            child,
            move |root_status| {
                if let Some(timing) = timing {
                    timing.mark_exec_process_exited();
                }
                root_observation.root_reaped();
                tracing::debug!(lifecycle_id, %root_status, "uncontained exec root reaped");
            },
        );
        if let Err(cleanup_error) = cleanup.await {
            tracing::warn!("Failed to clean up uncontained exec child: {cleanup_error}");
        } else {
            observation.cleanup_observed("attach_failed_cleanup_completed");
        }
        return Err(err.into());
    }
    managed_root.bind_contained_root(&observation);
    let result = consume_output(
        child,
        expiration,
        capture_policy,
        stdout_stream,
        managed_root,
    )
    .await;
    if result.is_ok() {
        observation.root_reaped();
    }
    result
}

fn synthetic_exit_status(code: i32) -> ExitStatus {
    use std::os::windows::process::ExitStatusExt;
    // On Windows the raw status is a u32. Use a direct cast to avoid
    // panicking on negative i32 values produced by prior narrowing casts.
    std::process::ExitStatus::from_raw(code as u32)
}
