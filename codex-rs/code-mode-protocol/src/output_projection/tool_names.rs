//! Owns which native tool names are reads or commands.

use codex_protocol::ToolName;

/// Bare native names only. Callers must verify namespace and ownership first.
pub fn is_read_name(name: &str) -> bool {
    matches!(name, "read_file" | "read_tool_output")
}

/// Reads that take a share of the workspace. Bare native names only.
pub fn is_workspace_read_name(name: &str) -> bool {
    matches!(name, "read_file" | "list_files")
}

/// Bare native names only. Callers must verify namespace and ownership first.
pub fn is_command_launch_name(name: &str) -> bool {
    matches!(name, "exec_command" | "cargo_workspace")
}

/// Include subsequent polls, not just the initial launch.
pub fn is_command_name(name: &str) -> bool {
    is_command_launch_name(name) || name == "write_stdin"
}

pub(super) fn is_read_tool(tool: &ToolName) -> bool {
    tool.namespace.is_none() && is_read_name(&tool.name)
}

pub(super) fn is_command_tool(tool: &ToolName) -> bool {
    tool.namespace.is_none() && is_command_name(&tool.name)
}
