//! Shared app-server item projections.
use crate::protocol::v2::CommandAction;
use crate::protocol::v2::FileUpdateChange;
use crate::protocol::v2::PatchChangeKind;
use codex_protocol::parse_command::ParsedCommand;
use codex_protocol::protocol::FileChange;
use codex_protocol::protocol::ReviewOutputEvent;
use codex_protocol::review_format::REVIEW_FALLBACK_MESSAGE;
use codex_protocol::review_format::render_review_output_text;
use codex_shell_command::parse_command::shlex_join;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::is_windows_absolute_path;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use std::collections::HashMap;
use std::path::PathBuf;
use tracing::warn;

#[doc(hidden)]
pub fn review_output_text(output: Option<&ReviewOutputEvent>) -> String {
    output
        .map(render_review_output_text)
        .unwrap_or_else(|| REVIEW_FALLBACK_MESSAGE.to_string())
}

/// Format argv for app-server command presentation without changing execution semantics.
///
/// Commands whose executable is an absolute Windows path use Windows argv quoting so
/// backslashes remain readable and arguments still round-trip through the CRT parsing rules.
/// Other commands keep the existing POSIX-style display, including its NUL-byte placeholder.
pub fn command_display_string(command: &[String]) -> String {
    command_display_string_with_convention(command, command.first().is_some_and(|program| is_windows_absolute_path(program)))
}

/// Format using the executor's path convention, including PATH-resolved programs.
pub fn command_display_string_for_path_uri(command: &[String], cwd: &PathUri) -> String {
    command_display_string_with_convention(command, cwd.infer_path_convention() == Some(PathConvention::Windows))
}

fn command_display_string_with_convention(command: &[String], windows: bool) -> String {
    if command.iter().any(|arg| arg.contains('\0')) {
        return shlex_join(command);
    }

    if windows {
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
                warn!(%cwd, %error, "cannot resolve native command cwd");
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
                            warn!(%cwd, %error, "cannot resolve executor read command path");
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

pub fn convert_patch_changes(changes: &HashMap<PathBuf, FileChange>) -> Vec<FileUpdateChange> {
    let mut ordered: Vec<_> = changes
        .iter()
        .map(|(path, change)| (path.to_string_lossy(), path, change))
        .collect();
    // Preserve display order, but do not let the input map order decide ties:
    // the remote preview spends its text budget in this order.
    ordered.sort_unstable_by(|(a_display, a_path, _), (b_display, b_path, _)| {
        a_display
            .cmp(b_display)
            .then_with(|| a_path.as_os_str().cmp(b_path.as_os_str()))
    });
    ordered
        .into_iter()
        .map(|(display, path, change)| FileUpdateChange {
            path: display.into_owned(),
            path_uri: if path.to_str().is_none() {
                codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path_checked(path)
                    .ok()
                    .map(|path| PathUri::from_abs_path(&path))
            } else {
                None
            },
            kind: map_patch_change_kind(change),
            diff: format_file_change_diff(change),
        })
        .collect()
}

fn map_patch_change_kind(change: &FileChange) -> PatchChangeKind {
    match change {
        FileChange::Add { .. } => PatchChangeKind::Add,
        FileChange::Delete { .. } => PatchChangeKind::Delete,
        FileChange::Update {
            move_path,
            move_path_uri,
            ..
        } => PatchChangeKind::Update {
            move_path: move_path.clone(),
            move_path_uri: move_path_uri.clone(),
        },
    }
}

fn format_file_change_diff(change: &FileChange) -> String {
    match change {
        FileChange::Add { content } => content.clone(),
        FileChange::Delete { content } => content.clone(),
        FileChange::Update {
            unified_diff,
            move_path,
            ..
        } => {
            if let Some(path) = move_path {
                format!("{unified_diff}\n\nMoved to: {}", path.display())
            } else {
                unified_diff.clone()
            }
        }
    }
}

