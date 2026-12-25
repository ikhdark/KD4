//! Owns the command shape that pre-tool or post-tool hooks see for exec_command.

use codex_command_analysis::command_shape::CommandInvocation;
use serde::Deserialize;

use crate::FunctionCallError;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::parse_arguments;

#[derive(Debug, Deserialize)]
pub(super) struct ExecCommandHookArgs {
    #[serde(default)]
    env: std::collections::HashMap<String, String>,
    #[serde(default)]
    cmd: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    program: Option<String>,
    #[serde(default)]
    args: Option<Vec<String>>,
    #[serde(default)]
    script_body: Option<String>,
}

impl ExecCommandHookArgs {
    pub(super) fn command_invocation(&self) -> Result<CommandInvocation, FunctionCallError> {
        CommandInvocation::from_parts(
            "exec_command",
            "cmd",
            self.cmd.as_deref(),
            self.kind.as_deref(),
            self.program.as_deref(),
            self.args.as_deref(),
            self.script_body.as_deref(),
        )
    }
}

pub(super) fn exec_command_hook_input(payload: &ToolPayload) -> Option<serde_json::Value> {
    let ToolPayload::Function { arguments } = payload else {
        return None;
    };
    let args = parse_arguments::<ExecCommandHookArgs>(arguments).ok()?;
    let mut input = args.command_invocation().ok()?.hook_input();
    if !args.env.is_empty() {
        input["env"] = serde_json::to_value(args.env).ok()?;
    }
    Some(input)
}
