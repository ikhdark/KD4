use codex_utils_absolute_path::AbsolutePathBuf;

/// Host-owned local executor context visible to world-state contributors.
#[derive(Debug, Clone)]
pub struct TurnInputEnvironment {
    /// Stable executor id used to scope capabilities and their filesystem access.
    pub environment_id: String,
    /// Effective native working directory for this turn.
    pub cwd: AbsolutePathBuf,
    /// Current permissions for local executor reads; never grants additional access.
    pub file_system_sandbox: codex_exec_server::FileSystemSandboxContext,
}
