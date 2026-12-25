//! Building the sandbox command shared by the runtimes.

/*
Module: runtimes

Concrete ToolRuntime implementations for specific tools. Each runtime stays
small and focused and reuses the orchestrator for approvals and sandbox selection.
*/
use crate::tools::sandboxing::ToolError;

use codex_sandboxing::SandboxCommand;
use codex_utils_path_uri::PathUri;
use std::collections::HashMap;
pub(crate) use powershell_launch::ShellCommandPreparation;
pub(crate) use powershell_launch::prepare_shell_command;
pub(crate) use powershell_launch::prove_noprofile_powershell_direct_argv_async;
pub(crate) use readonly_recheck::recheck_readonly_command_before_launch;

pub(crate) mod apply_patch;
mod patch_approval;
mod patch_failure;
mod powershell_launch;
mod readonly_recheck;
pub(crate) mod unified_exec;

/// Shared helper to construct sandbox transform inputs from a tokenized command line and selected
/// working directory. Validates that at least a program is present.
pub(crate) fn build_sandbox_command(
    command: &[String],
    cwd: PathUri,
    env: &HashMap<String, String>,
) -> Result<SandboxCommand, ToolError> {
    let (program, args) = command
        .split_first()
        .ok_or_else(|| ToolError::Rejected(crate::exec::EMPTY_COMMAND.to_string()))?;
    Ok(SandboxCommand {
        program: program.clone().into(),
        args: args.to_vec(),
        cwd,
        env: env.clone(),
    })
}
