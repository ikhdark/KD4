use std::collections::HashMap;
use std::env;
use std::path::Path;
use std::path::PathBuf;

use codex_config::types::McpServerConfig;
use codex_core::config::Config;

use super::CheckStatus;
use super::DoctorCheck;

// Labels of this check's details; the human report finds them by these.
pub(super) const CONFIGURED_SERVERS_LABEL: &str = "configured servers";
pub(super) const DISABLED_SERVERS_LABEL: &str = "disabled servers";

pub(super) async fn mcp_check(config: &Config) -> DoctorCheck {
    mcp_check_from_servers(config.mcp_servers.get()).await
}

async fn mcp_check_from_servers(servers: &HashMap<String, McpServerConfig>) -> DoctorCheck {
    if servers.is_empty() {
        return DoctorCheck::new(
            "mcp.config",
            "mcp",
            CheckStatus::Ok,
            "no MCP servers configured",
        );
    }

    let mut details = Vec::new();
    let mut disabled = 0usize;
    let mut input_issues = Vec::new();
    let mut has_configuration_issues = false;
    let mut has_missing_environment = false;

    for (name, server) in servers {
        let disabled_server = !server.enabled || server.disabled_reason.is_some();
        if disabled_server {
            disabled += 1;
        }
        if disabled_server {
            continue;
        }
        let McpServerConfig {
            command,
            env,
            env_vars,
            cwd,
            ..
        } = server;
        let command_is_empty = command.trim().is_empty();
        if command_is_empty {
            has_configuration_issues = true;
            input_issues.push(format!("{name}: stdio command is empty"));
        }
        let cwd = cwd.as_ref().map(|cwd| PathBuf::from(cwd.as_str()));
        let command = command.clone();
        let path_env = env.clone();
        let issues = tokio::task::spawn_blocking(move || {
            local_stdio_path_issues(
                &command,
                command_is_empty,
                cwd.as_deref(),
                path_env.as_ref(),
            )
        })
        .await
        .unwrap_or_else(|err| {
            vec![format!("local stdio path inspection failed ({err})")]
        });
        has_configuration_issues |= !issues.is_empty();
        input_issues.extend(issues.into_iter().map(|issue| format!("{name}: {issue}")));
        if let Some(env) = env {
            for key in env.keys().filter(|key| key.trim().is_empty()) {
                has_configuration_issues = true;
                input_issues.push(format!("{name}: empty env key {key}"));
            }
        }
        for env_var in env_vars {
            if let Err(error) = env_var.validate_source() {
                has_configuration_issues = true;
                input_issues.push(format!("{name}: {error}"));
            } else if !env_var_present(env_var.name()) {
                has_missing_environment = true;
                input_issues.push(format!("{name}: env var {} is not set", env_var.name()));
            }
        }
    }

    details.push(format!("{CONFIGURED_SERVERS_LABEL}: {}", servers.len()));
    details.push(format!("{DISABLED_SERVERS_LABEL}: {disabled}"));
    details.push(format!("stdio servers: {}", servers.len()));
    details.extend(input_issues.iter().cloned());

    let required_input_issue = servers.iter().any(|(name, server)| {
        server.required
            && input_issues
                .iter()
                .any(|missing| missing.starts_with(&format!("{name}:")))
    });
    let status = if required_input_issue {
        CheckStatus::Fail
    } else if !input_issues.is_empty() {
        CheckStatus::Warning
    } else {
        CheckStatus::Ok
    };
    let summary = match status {
        CheckStatus::Ok => "MCP configuration is locally consistent",
        CheckStatus::Warning => "MCP configuration has optional issues",
        CheckStatus::Fail => "MCP configuration has failing required inputs",
    };

    let mut check = DoctorCheck::new("mcp.config", "mcp", status, summary).details(details);
    if status != CheckStatus::Ok {
        let mut remediation = Vec::new();
        if has_configuration_issues {
            remediation.push(
                "Fix the affected MCP server command, working directory, or environment source configuration.",
            );
        }
        if has_missing_environment {
            remediation.push("Set the missing MCP environment variables.");
        }
        remediation.push("Disable the affected server if it is no longer needed.");
        check = check.remediation(remediation.join(" "));
    }
    check
}

fn local_stdio_path_issues(
    command: &str,
    command_is_empty: bool,
    cwd: Option<&Path>,
    server_env: Option<&HashMap<String, String>>,
) -> Vec<String> {
    let mut issues = Vec::new();
    if let Some(cwd) = cwd
        && !cwd.exists()
    {
        issues.push(format!("cwd does not exist ({})", cwd.display()));
    }
    if !command_is_empty && let Err(err) = stdio_command_resolves(command, cwd, server_env) {
        issues.push(format!("stdio command {command:?} is not resolvable ({err})"));
    }
    issues
}

fn stdio_command_resolves(
    command: &str,
    cwd: Option<&Path>,
    server_env: Option<&HashMap<String, String>>,
) -> Result<(), String> {
    let command_path = Path::new(command);
    if command_path.is_absolute() {
        return executable_path_exists(command_path);
    }

    if command_path.components().count() > 1 {
        let base = cwd
            .map(Path::to_path_buf)
            .or_else(|| env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        return executable_path_exists(&base.join(command_path));
    }

    let Some(path_env) = server_env
        .and_then(|env| {
            env.iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
                .map(|(_, value)| value.as_str())
        })
        .map(std::ffi::OsString::from)
        .or_else(|| env::var_os("PATH"))
    else {
        return Err("PATH is not set".to_string());
    };

    for dir in env::split_paths(&path_env) {
        let candidate = dir.join(command);
        if executable_path_exists(&candidate).is_ok() {
            return Ok(());
        }

        {
            let pathext = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
            for extension in pathext.split(';').filter(|extension| !extension.is_empty()) {
                let candidate = dir.join(format!("{command}{extension}"));
                if executable_path_exists(&candidate).is_ok() {
                    return Ok(());
                }
            }
        }
    }
    Err("not found on PATH".to_string())
}

fn executable_path_exists(path: &Path) -> Result<(), String> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err("path is not a file".to_string()),
        Err(err) => Err(err.to_string()),
    }
}

fn env_var_present(name: &str) -> bool {
    env::var_os(name).is_some_and(|value| !value.is_empty())
}
