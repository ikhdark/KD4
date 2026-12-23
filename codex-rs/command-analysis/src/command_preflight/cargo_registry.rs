//! Redirect a missing default Cargo source registry only for a literal
//! PowerShell listing. Keep the wildcard expansion and projection in pwsh.
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::LazyLock;

use codex_shell_command::powershell::extract_noprofile_powershell_command;
use codex_utils_pty::environment_receipt::prepared_environment_value;
use regex_lite::Regex;

use super::CommandInvocation;
use super::CommandPreflightIssueCode;
use super::CommandPreflightOutcome;
use super::local_search_path;
use super::read_only_repair_notice;

pub(super) struct Registry {
    profile: PathBuf,
    configured: PathBuf,
    script: String,
}

pub(super) fn candidate(
    invocation: &CommandInvocation,
    command: &[String],
    env: &HashMap<String, String>,
) -> Option<Registry> {
    let (CommandInvocation::Script(script) | CommandInvocation::PowerShellScript(script)) =
        invocation
    else {
        return None;
    };
    if !script.contains(".cargo") || extract_noprofile_powershell_command(command)?.1 != script {
        return None;
    }
    // No interpolation besides HOME, no path traversal or arbitrary stages.
    static LIST: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(concat!(
            r#"(?i)^\s*Get-ChildItem\s+(?:-Path\s+)?"(\$HOME[/\\]\.cargo)"#,
            r#"[/\\]registry[/\\]src((?:[/\\][a-z0-9_.*?+-]+)*)""#,
            r"(?:\s*\|\s*Select-Object\s+-ExpandProperty\s+FullName)?\s*$"
        ))
        .ok()
    });
    let captures = LIST.as_ref()?.captures(script)?;
    if captures[2].split(['/', '\\']).any(|part| part == "..") {
        return None;
    }
    let home = prepared_environment_value(env, "CARGO_HOME")?;
    if home.is_empty() || home.contains(['*', '?', '[', ']', '`']) {
        return None;
    }
    let mut script = script.clone();
    script.replace_range(captures.get(1)?.range(), "$env:CARGO_HOME");
    Some(Registry {
        profile: prepared_environment_value(env, "USERPROFILE")?.into(),
        configured: home.into(),
        script,
    })
}

impl Registry {
    pub(super) fn repair(
        self,
        invocation: &CommandInvocation,
        cwd: &Path,
    ) -> Option<CommandPreflightOutcome> {
        let registry = cwd.join(self.configured).join("registry/src");
        if !local_search_path(&registry)?.is_dir()
            || self.profile != std::env::home_dir()?
            || self.profile.join(".cargo/registry/src").try_exists().ok()?
        {
            return None;
        }
        let rewritten = match invocation {
            CommandInvocation::Script(_) => CommandInvocation::Script(self.script),
            CommandInvocation::PowerShellScript(_) => CommandInvocation::PowerShellScript(self.script),
            CommandInvocation::Argv { .. } => return None,
        };
        Some(CommandPreflightOutcome {
            validation_invocations: vec![rewritten.clone()],
            repair_notice: Some(read_only_repair_notice(
                CommandPreflightIssueCode::CargoRegistryHome,
                invocation,
                &rewritten,
            )),
            invocation: rewritten,
            advisory: None,
        })
    }
}
