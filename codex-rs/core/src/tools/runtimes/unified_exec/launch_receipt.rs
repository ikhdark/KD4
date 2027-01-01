//! Owns the environment receipt of a command launch.

use std::collections::HashMap;

use codex_command_analysis::launch::CARGO_BUILD_JOBS;
use codex_utils_pty::environment_receipt::LaunchEnvironment;
use codex_utils_pty::environment_receipt::LauncherKind;

use super::UnifiedExecRequest;

pub(super) fn describe_launch(
    req: &UnifiedExecRequest,
    env: &HashMap<String, String>,
    command: &[String],
) -> LaunchEnvironment {
    // The one variable that the host may add to a launch.
    let host_selected = (env.get(CARGO_BUILD_JOBS) != req.env.get(CARGO_BUILD_JOBS))
        .then(|| CARGO_BUILD_JOBS.to_owned());
    let mut environment_receipt = LaunchEnvironment::new(
        req.cwd.to_string(),
        if req.shell_wrapper_is_owned && req.command.first().zip(command.first()).is_some_and(|(requested, program)| {
            std::path::Path::new(requested) == std::path::Path::new(program)
        }) { LauncherKind::ShellLauncher } else { LauncherKind::DirectExecutable },
        req.explicit_env_overrides.keys().chain(&host_selected).map(|name| {
            let value = codex_utils_pty::environment_receipt::prepared_environment_value(env, name)
                .map(str::to_owned);
            (name.clone(), value)
        }),
    )
    .with_shell_command(command, req.shell_wrapper_is_owned);
    // Reuse the argv-role and environment path owners. No filesystem probes,
    // second traversal, symlink canonicalization or shell-text inference.
    environment_receipt.search_roots =
        codex_command_analysis::command_search::rg_search_path_operands(std::slice::from_ref(
            &req.command_for_approval,
        ))
        .map(|mut paths| {
            if paths.is_empty() {
                paths.push(".".into());
            }
            paths
                .into_iter()
                .map(|requested| {
                    let resolved = if requested == "-" {
                        Err("stdin is not a filesystem root".to_string())
                    } else {
                        req.cwd
                            .join(&requested)
                            .map(|path| path.inferred_native_path_string())
                            .map_err(|error| error.to_string())
                    };
                    let (resolved, error) = match resolved {
                        Ok(path) => (Some(path), None),
                        Err(error) => (None, Some(error)),
                    };
                    codex_utils_pty::environment_receipt::SearchRoot {
                        requested,
                        resolved,
                        error,
                    }
                })
                .collect()
        });
    environment_receipt
}
