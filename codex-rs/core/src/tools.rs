//! The tools module tree with the flattened tool-name boundary.

pub(crate) mod check_history;
pub(crate) mod code_mode;
pub(crate) mod command_edits;
pub(crate) mod command_execution;
pub(crate) mod workspace_preflight;
pub(crate) use codex_tool_artifacts as command_output_artifact;
pub(crate) mod context;
pub(crate) mod events;
pub(crate) use codex_tool_artifacts::exact_reuse;
pub(crate) mod exposure;
pub(crate) mod handlers;
pub(crate) mod hook_names;
pub(crate) mod operation_history;
pub(crate) mod orchestrator;
pub(crate) mod parallel;
pub(crate) mod registry;
pub(crate) mod router;
pub(crate) mod runtimes;
pub(crate) mod sandboxing;
pub(crate) use codex_command_analysis::shell_output_summary;
pub(crate) mod reruns;
pub(crate) mod runs;
pub(crate) mod read_revisions;
pub(crate) mod source_changes;
pub(crate) mod source_graph;
pub(crate) mod source_path_repair;
pub(crate) mod spec_plan;
mod exec_output_text;
pub(crate) use codex_turn_timing::tool_dispatch_trace;

use std::borrow::Cow;

pub(crate) use codex_command_analysis::run_blocking_command_analysis;
use codex_tools::ToolName;
pub use router::ToolRouter;
pub use exec_output_text::format_exec_output_str;
pub(crate) use exec_output_text::project_exec_output_for_model;

pub(crate) const EXEC_COMMAND_TOOL_NAME: &str = "exec_command";

/// Hook payloads, telemetry tags and Responses tool names take a single flattened
/// string. Keep comparisons and sorting on `ToolName` itself; use this only when
/// crossing those boundaries.
pub(crate) fn flat_tool_name(tool_name: &ToolName) -> Cow<'_, str> {
    match tool_name.namespace.as_deref() {
        Some(namespace) => {
            let mut name = String::with_capacity(namespace.len() + tool_name.name.len());
            name.push_str(namespace);
            name.push_str(&tool_name.name);
            Cow::Owned(name)
        }
        None => Cow::Borrowed(tool_name.name.as_str()),
    }
}
