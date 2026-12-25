//! Concrete ToolRuntime implementations for specific tools. Each runtime stays
//! small and focused and reuses the orchestrator for approvals.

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
