//! What a command launch needs in every owner: expiration, exit codes, drain limit and live deltas.

mod captured;
mod expiration;
mod output_delta_limit;
mod output_deltas;

use std::collections::HashMap;
use std::io;

use crate::sandboxing::ExecRequest;
use crate::sandboxing::SandboxPermissions;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::models::PermissionProfile;
use codex_utils_absolute_path::AbsolutePathBuf;

pub(crate) use codex_code_mode::command_outcome::DEFAULT_COMMAND_STALL_TIMEOUT_MS;
pub use expiration::DEFAULT_EXEC_COMMAND_TIMEOUT_MS;
pub use expiration::ExecExpiration;
pub use expiration::ExecExpirationOutcome;
pub(crate) use captured::CapturedCommand;
pub(crate) use output_deltas::OutputDeltas;

/// Conventional timeout exit code.
pub const EXEC_TIMEOUT_EXIT_CODE: i32 = 124;
/// Conventional exit code of an interrupted command.
pub(crate) const EXEC_CANCELLED_EXIT_CODE: i32 = 130;

// Normally both pipes close once the child terminates. A grandchild that inherited them can hold
// them open for ever, so reading after the end of the child has this limit.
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
