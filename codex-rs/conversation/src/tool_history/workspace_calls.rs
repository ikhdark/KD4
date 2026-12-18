//! Classify workspace observations and infer their source scope at admission.

mod cargo;
mod commands;

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use codex_tools::ToolPayload;

use super::SourceDependencyV1;
use cargo::cargo_test_dependencies;
use commands::PlainCommandDependencies;
use commands::dependencies_for_command;
use commands::plain_command_source_dependencies;

pub fn tool_observes_workspace(tool_identity: &str) -> bool {
    matches!(
        tool_identity,
        "exec_command"
            | "unified_exec"
            | "write_stdin"
            | "cargo_test"
            | "read_file"
            | "list_files"
    )
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceCallClassification {
    pub observes_workspace: bool,
    pub workspace_cwd: PathBuf,
    pub source_dependencies: BTreeSet<SourceDependencyV1>,
    pub source_scope_complete: bool,
}

/// Use the frozen selected executor's cwd. Native expansion requires the caller
/// to prove host-native filesystem custody and full read authority; otherwise
/// dependency scope stays unknown without changing pure mutation classification.
pub fn classify_workspace_tool_call(
    tool_identity: &str,
    payload: &ToolPayload,
    default_cwd: &Path,
    allow_native_filesystem_reads: bool,
) -> WorkspaceCallClassification {
    if !tool_observes_workspace(tool_identity) {
        return WorkspaceCallClassification {
            observes_workspace: false,
            workspace_cwd: default_cwd.to_path_buf(),
            source_dependencies: BTreeSet::new(),
            source_scope_complete: false,
        };
    }
    let arguments = workspace_call_arguments(payload);
    classify_workspace_tool_call_from_arguments(
        tool_identity,
        arguments.as_ref(),
        default_cwd,
        allow_native_filesystem_reads,
    )
}

fn classify_workspace_tool_call_from_arguments(
    tool_identity: &str,
    arguments: Option<&serde_json::Value>,
    default_cwd: &Path,
    allow_native_filesystem_reads: bool,
) -> WorkspaceCallClassification {
    let observes_workspace = workspace_call_observes_from_arguments(tool_identity, arguments);
    let workspace_cwd = arguments.map_or_else(
        || default_cwd.to_path_buf(),
        |arguments| workspace_cwd_from_arguments(arguments, default_cwd),
    );
    let mut source_scope_complete = true;
    let source_dependencies = arguments.map_or_else(BTreeSet::new, |arguments| {
        source_dependencies_from_arguments(
            tool_identity,
            arguments,
            &workspace_cwd,
            &mut source_scope_complete,
            allow_native_filesystem_reads,
        )
    });
    source_scope_complete &= !source_dependencies.is_empty();
    WorkspaceCallClassification {
        observes_workspace,
        workspace_cwd,
        source_dependencies,
        source_scope_complete,
    }
}

/// Blocking-lane admission wrapper with the same authority contract as
/// [classify_workspace_tool_call].
pub async fn classify_workspace_tool_call_at_admission(
    tool_identity: String,
    payload: ToolPayload,
    default_cwd: PathBuf,
    allow_native_filesystem_reads: bool,
) -> Result<(WorkspaceCallClassification, bool), tokio::task::JoinError> {
    if !tool_observes_workspace(&tool_identity) {
        return Ok((
            classify_workspace_tool_call(
                &tool_identity,
                &payload,
                &default_cwd,
                allow_native_filesystem_reads,
            ),
            false,
        ));
    }
    // Only bounded, potentially inline calls are parsed on the async thread.
    // Keep the parsed value (including parse failure) for the normal lane.
    let arguments = (matches!(tool_identity.as_str(), "read_file" | "write_stdin")
        && matches!(&payload, ToolPayload::Function { arguments } if arguments.len() <= 64 * 1024))
    .then(|| workspace_call_arguments(&payload));
    if let Some(Some(arguments)) = arguments.as_ref() {
        let inline = match tool_identity.as_str() {
            "read_file" => {
                arguments
                    .get("environment_id")
                    .is_none_or(serde_json::Value::is_null)
                    && !workspace_call_observes_from_arguments("read_file", Some(arguments))
            }
            "write_stdin" => {
                // Process control and polls need no shell analysis. A poll
                // still follows the existing conservative workspace observation.
                // Leave malformed session IDs and extra command fields on the
                // normal lane (except the existing termination fast path).
                (write_stdin_is_termination(arguments)
                    || write_stdin_is_poll(arguments))
                    && ["program", "command", "cmd", "script_body"]
                        .iter()
                        .all(|&key| arguments.get(key).is_none())
            }
            _ => false,
        };
        if inline {
            return Ok((
                classify_workspace_tool_call_from_arguments(
                    &tool_identity,
                    Some(arguments),
                    &default_cwd,
                    allow_native_filesystem_reads,
                ),
                false,
            ));
        }
    }
    codex_command_analysis::run_blocking_command_analysis(move || {
        let arguments = arguments.unwrap_or_else(|| workspace_call_arguments(&payload));
        let classification = classify_workspace_tool_call_from_arguments(
            &tool_identity,
            arguments.as_ref(),
            &default_cwd,
            allow_native_filesystem_reads,
        );
        let read_only = tool_identity == "exec_command"
            && arguments
                .as_ref()
                .and_then(|arguments| {
                    if command_has_environment_overrides(arguments) {
                        return None;
                    }
                    // String commands execute in PowerShell 7. Do not flatten
                    // away expansion or redirection when checking for mutation.
                    if arguments.get("program").is_some()
                        || ["command", "cmd", "script_body"]
                            .iter()
                            .any(|key| arguments.get(key).is_some_and(serde_json::Value::is_array))
                    {
                        dependency_command(arguments).map(|(command, _)| command)
                    } else {
                        dependency_shell_command(arguments)
                    }
                })
                .is_some_and(|command| {
                    matches!(
                        codex_command_analysis::command_mutation::command_mutation(
                            &command,
                            Some(&classification.workspace_cwd),
                        ),
                        codex_command_analysis::command_mutation::CommandMutation::ReadOnly
                    )
                });
        (classification, read_only)
    })
    .await
}

fn workspace_call_arguments(payload: &ToolPayload) -> Option<serde_json::Value> {
    let ToolPayload::Function { arguments } = payload else {
        return None;
    };
    serde_json::from_str(arguments).ok()
}

fn write_stdin_is_termination(arguments: &serde_json::Value) -> bool {
    arguments
        .get("terminate")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

fn write_stdin_is_poll(arguments: &serde_json::Value) -> bool {
    arguments
        .get("session_id")
        .and_then(serde_json::Value::as_u64)
        .is_some_and(|id| u32::try_from(id).is_ok())
        && arguments
            .get("chars")
            .is_none_or(|chars| chars.as_str() == Some(""))
        && arguments
            .get("close_stdin")
            .is_none_or(|close| close.as_bool() == Some(false))
}

fn workspace_call_observes_from_arguments(
    tool_identity: &str,
    arguments: Option<&serde_json::Value>,
) -> bool {
    let Some(arguments) = arguments else {
        return true;
    };
    // Termination is process control, not a new workspace read. Its existing
    // process owns output provenance; observing here would reacquire the read
    // gate that cancellation deliberately bypasses.
    if tool_identity == "write_stdin" && write_stdin_is_termination(arguments) {
        return false;
    }
    if tool_identity == "read_file" {
        return !arguments
            .get("path")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|path| {
                path.starts_with(codex_core_skills::SKILL_CATALOG_LOCATOR_PREFIX)
                    || path.starts_with("context:unsettled-tools/")
                    || path == crate::RESUME_STATE_LOCATOR
                    || path == crate::context::desktop_instructions::LOCATOR
                    || path == crate::context::IMAGE_WORKFLOW_LOCATOR
                    || path == crate::MULTI_AGENT_USAGE_HINT_LOCATOR
                    || path == crate::TURN_DIFF_LOCATOR
            });
    }
    let Some((command, _)) = dependency_command(arguments) else {
        return true;
    };
    // An uncertain command can read repository files. Only a known writer
    // can skip observation; mutation tracking still handles uncertain writes.
    !matches!(
        codex_command_analysis::command_mutation::command_mutation(&command, None),
        codex_command_analysis::command_mutation::CommandMutation::KnownMutation { .. }
    ) && !codex_command_analysis::command_mutation::command_reads_repository_history(&command)
}

/// Reuses parsed arguments under [classify_workspace_tool_call]'s native-read
/// authority contract. An empty result is unscoped, not proof of no file reads.
pub fn source_dependencies_for_tool_call_with_parsed_arguments(
    tool_identity: &str,
    payload: &ToolPayload,
    parsed_arguments: Option<&serde_json::Value>,
    default_cwd: &Path,
    allow_native_filesystem_reads: bool,
) -> BTreeSet<SourceDependencyV1> {
    if !tool_observes_workspace(tool_identity) {
        return BTreeSet::new();
    }
    let owned_arguments = parsed_arguments
        .is_none()
        .then(|| workspace_call_arguments(payload))
        .flatten();
    let arguments = parsed_arguments.or(owned_arguments.as_ref());
    let Some(arguments) = arguments else {
        return BTreeSet::new();
    };
    let cwd = workspace_cwd_from_arguments(arguments, default_cwd);
    source_dependencies_from_arguments(
        tool_identity,
        arguments,
        &cwd,
        &mut false,
        allow_native_filesystem_reads,
    )
}

fn source_dependencies_from_arguments(
    tool_identity: &str,
    arguments: &serde_json::Value,
    cwd: &Path,
    source_scope_complete: &mut bool,
    allow_native_filesystem_reads: bool,
) -> BTreeSet<SourceDependencyV1> {
    if !allow_native_filesystem_reads {
        // This set is unscoped/unknown, not proof of an empty read. Existing
        // invalidation treats it conservatively, including inputs outside cwd.
        // Do not parse native manifests/configuration before backend authority.
        *source_scope_complete = false;
        return BTreeSet::new();
    }
    if tool_identity == "exec_command" && command_has_environment_overrides(arguments)
    {
        *source_scope_complete = false;
        return BTreeSet::from([SourceDependencyV1::new(cwd, true)]);
    }
    if matches!(tool_identity, "read_file" | "list_files") {
        let Some(path) = arguments
            .get("path")
            .and_then(serde_json::Value::as_str)
        else {
            return BTreeSet::new();
        };
        if path.starts_with(codex_core_skills::SKILL_CATALOG_LOCATOR_PREFIX)
            || path.starts_with("context:unsettled-tools/")
            || path == crate::RESUME_STATE_LOCATOR
            || path == crate::context::desktop_instructions::LOCATOR
            || path == crate::context::IMAGE_WORKFLOW_LOCATOR
            || path == crate::MULTI_AGENT_USAGE_HINT_LOCATOR
            || path == crate::TURN_DIFF_LOCATOR
        {
            return BTreeSet::new();
        }
        // A selected environment can have a different cwd or path convention.
        // Keep its evidence conservative until classification has that context.
        if arguments
            .get("environment_id")
            .is_some_and(|id| !id.is_null())
        {
            return BTreeSet::new();
        }
        return codex_utils_path_uri::PathUri::from_host_native_path(cwd)
            .ok()
            .and_then(|cwd| cwd.join(path).ok())
            .and_then(|path| path.to_abs_path().ok())
            .map(|path| {
                // A missing exploratory Rust path may consult declarations
                // and a sibling crate. Reserve their scope before dispatch;
                // ordinary reads keep their single-file dependency.
                if tool_identity == "read_file"
                    && path.as_path().extension().is_some_and(|ext| ext == "rs")
                    && path.as_path().starts_with(cwd)
                    && arguments.get("intent").and_then(|v| v.as_str()) != Some("exact")
                    && arguments.get("force_fresh").and_then(serde_json::Value::as_bool) != Some(true)
                    && ["if_source_hash", "if_file_revision", "revision", "encoding"].iter()
                        .all(|key| arguments.get(*key).is_none_or(serde_json::Value::is_null))
                    && match arguments.get("selectors").and_then(|v| v.as_array()) {
                        None => arguments.get("intent").and_then(|v| v.as_str()) == Some("browse"),
                        Some(items) => !items.is_empty() && items.iter().all(|item| {
                            match item.get("kind").and_then(|kind| kind.as_str()) {
                                Some("symbol" | "outline") => true,
                                Some("section") => item["id"] == "outline",
                                Some("search") => item.get("start_byte").is_none_or(|v| v == 0),
                                _ => false,
                            }
                        }),
                    }
                    && std::fs::symlink_metadata(path.as_path())
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    return BTreeSet::from([SourceDependencyV1::new(cwd, true)]);
                }
                BTreeSet::from([SourceDependencyV1::new(
                    path.as_path(),
                    tool_identity == "list_files",
                )])
            })
            .unwrap_or_default();
    }
    if tool_identity == "cargo_test" {
        *source_scope_complete = false;
        return cargo_test_dependencies(arguments, cwd);
    }
    if let Some((command, shell_string)) = dependency_search_command(arguments) {
        use codex_command_analysis::command_preflight::CommandSyntax;
        use codex_command_analysis::command_preflight::direct_shell_syntax;
        use codex_command_analysis::command_preflight::rg_argv_commands;
        let syntax = direct_shell_syntax(&command);
        let may_expand = shell_string || syntax.is_some();
        match rg_argv_commands(&command) {
            Ok(commands) if !commands.is_empty() => {
                // Reuse the already parsed argv for quoted paths and batches of
                // reads. Every command must have a known scope: retaining only
                // part of an opaque batch could preserve stale evidence. Pure
                // pipeline stages and host queries read no workspace files, so
                // they neither add a scope nor make the batch opaque; a search
                // and a file read in one batch both keep their scopes.
                let mut dependencies = BTreeSet::new();
                for index in 0..commands.len() {
                    // These parsers retain cmd expansions and bare POSIX word
                    // escapes rather than resolving them to literal paths.
                    // Only a shell can expand these words. Direct argv has
                    // already supplied literal arguments even if they contain
                    // dollars or percent signs.
                    if may_expand && commands[index].iter().any(|arg| {
                        arg.contains('$')
                            || match syntax {
                                None => arg.contains('%'),
                                Some(CommandSyntax::Cmd) => arg.contains(['%', '!']),
                                Some(CommandSyntax::Posix) => arg.contains('\\'),
                                Some(CommandSyntax::PowerShell) => false,
                            }
                    }) {
                        return BTreeSet::new();
                    }
                    match plain_command_source_dependencies(
                        &commands,
                        index,
                        syntax == Some(CommandSyntax::PowerShell),
                        cwd,
                        source_scope_complete,
                    ) {
                        PlainCommandDependencies::Transparent => {}
                        PlainCommandDependencies::Scoped(scoped) => dependencies.extend(scoped),
                        PlainCommandDependencies::Unknown => return BTreeSet::new(),
                    }
                }
                return dependencies;
            }
            Err(_) => {
                *source_scope_complete = false;
                return BTreeSet::from([SourceDependencyV1::new(cwd, true)]);
            }
            Ok(_) => {}
        }
    }
    let Some((command, _)) = dependency_command(arguments) else {
        return BTreeSet::new();
    };
    dependencies_for_command(&command, cwd, source_scope_complete)
}

fn workspace_cwd_from_arguments(arguments: &serde_json::Value, default_cwd: &Path) -> PathBuf {
    arguments
        .get("workdir")
        .or_else(|| arguments.get("cwd"))
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                default_cwd.join(path)
            }
        })
        .unwrap_or_else(|| default_cwd.to_path_buf())
}

fn command_has_environment_overrides(arguments: &serde_json::Value) -> bool {
    arguments
        .get("env")
        .is_some_and(|env| env.as_object().is_none_or(|entries| !entries.is_empty()))
}

// The second field marks a shell string flattened by the plain-command fast path.
fn dependency_command(arguments: &serde_json::Value) -> Option<(Vec<String>, bool)> {
    if let Some(program) = arguments.get("program").and_then(serde_json::Value::as_str) {
        let mut command = vec![program.to_string()];
        command.extend(
            arguments
                .get("args")
                .and_then(serde_json::Value::as_array)?
                .iter()
                .map(|value| value.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()?,
        );
        return Some((command, false));
    }
    for key in ["command", "cmd", "script_body"] {
        match arguments.get(key) {
            Some(serde_json::Value::Array(values)) => {
                return values
                    .iter()
                    .map(|value| value.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()
                    .map(|command| (command, false));
            }
            Some(serde_json::Value::String(command))
                if !arguments.get("shell").is_some_and(|shell| !shell.is_null())
                    && !command.chars().any(|ch| {
                        matches!(
                            ch,
                            '|' | ';' | '&' | '>' | '<' | '"' | '\'' | '`' | '\n' | '\r'
                        )
                    }) =>
            {
                return Some((
                    command.split_whitespace().map(str::to_string).collect(),
                    true,
                ));
            }
            _ => {}
        }
    }
    None
}

fn dependency_search_command(arguments: &serde_json::Value) -> Option<(Vec<String>, bool)> {
    dependency_command(arguments)
        .or_else(|| dependency_shell_command(arguments).map(|command| (command, true)))
}

fn dependency_shell_command(arguments: &serde_json::Value) -> Option<Vec<String>> {
    // Recorded calls may predate the removal of the shell selector. Do not
    // certify their source or mutation scope under a different grammar.
    if arguments.get("shell").is_some_and(|shell| !shell.is_null()) {
        return None;
    }
    let script = arguments
        .get("command")
        .or_else(|| arguments.get("cmd"))
        .or_else(|| arguments.get("script_body"))?
        .as_str()?;
    // Analysis-only wrapper: let the AST parser use the trusted PowerShell 7
    // installation without running a separate shell version probe here.
    Some(vec![
        codex_shell_command::shell_detect::PWSH_NAME.to_string(),
        "-Command".to_string(),
        script.to_string(),
    ])
}
