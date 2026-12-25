//! Owns how a command is shown using its executor's path convention.

use codex_protocol::parse_command::ParsedCommand;
use codex_shell_command::parse_command::shlex_join;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use tracing::warn;

use crate::protocol::v2::CommandAction;

/// Format using the executor's path convention, including PATH-resolved programs.
pub fn command_display_string_for_path_uri(command: &[String], cwd: &PathUri) -> String {
    if command.iter().any(|arg| arg.contains('\0')) {
        return shlex_join(command);
    }

    if cwd.infer_path_convention() == Some(PathConvention::Windows) {
        command
            .iter()
            .map(|arg| codex_shell_command::quote_windows_arg(arg))
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        shlex_join(command)
    }
}

/// Projects display actions using the executor's cwd and path convention.
pub fn command_actions_for_path_uri(
    parsed_cmd: &[ParsedCommand],
    cwd: &PathUri,
) -> Vec<CommandAction> {
    // Preserve native non-UTF-8 paths; foreign paths must be resolved using the
    // executor's convention rather than the app-server host's filesystem.
    let is_native = cwd.infer_path_convention() == Some(PathConvention::native());
    let native_cwd = if is_native {
        match cwd.to_abs_path() {
            Ok(path) => Some(path),
            Err(error) => {
                warn!(target: super::LOG_TARGET, %cwd, %error, "cannot resolve native command cwd");
                None
            }
        }
    } else {
        None
    };

    parsed_cmd
        .iter()
        .cloned()
        .filter_map(|parsed| match parsed {
            ParsedCommand::Read { cmd, name, path } => {
                let resolved = if is_native {
                    // The parsed operand is literal. In particular, a quoted or
                    // direct-argv `~` is a name beneath the executor cwd, not home.
                    AbsolutePathBuf::resolve_literal_path_against_base(
                        &path,
                        native_cwd.as_ref()?,
                    )
                    .into()
                } else {
                    match cwd.join(path.to_string_lossy().as_ref()) {
                        Ok(path) => path.into(),
                        Err(error) => {
                            warn!(target: super::LOG_TARGET, %cwd, %error, "cannot resolve executor read command path");
                            return None;
                        }
                    }
                };
                Some(CommandAction::Read {
                    command: cmd,
                    name,
                    path: resolved,
                })
            }
            ParsedCommand::ListFiles { cmd, path } => {
                Some(CommandAction::ListFiles { command: cmd, path })
            }
            ParsedCommand::Search { cmd, query, path } => Some(CommandAction::Search {
                command: cmd,
                query,
                path,
            }),
            ParsedCommand::Unknown { cmd } => Some(CommandAction::Unknown { command: cmd }),
        })
        .collect()
}
