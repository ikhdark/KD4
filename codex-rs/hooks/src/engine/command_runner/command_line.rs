//! Owns building the shell command line and environment for a configured hook.

use std::path::Path;

use anyhow::Context;
use tokio::process::Command;

use super::super::CommandShell;
use super::super::ConfiguredHandler;

pub(super) async fn build_command(
    shell: &CommandShell,
    handler: &ConfiguredHandler,
    cwd: &Path,
) -> anyhow::Result<Command> {
    let host = shell
        .host
        .as_ref()
        .context("PowerShell 7 is unavailable for hook execution")?;
    let script = plugin_command(handler);
    let mut command_line = host.command_line(&script).await?.into_iter();
    let mut command = Command::new(command_line.next().context("hook command line is empty")?);
    command
        .args(command_line)
        .envs(&handler.env)
        .current_dir(cwd);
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
