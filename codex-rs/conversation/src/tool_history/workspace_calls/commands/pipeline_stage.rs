//! Owns whether one stage of a parsed command batch reads workspace files.

use std::collections::BTreeSet;
use std::path::Path;

use super::command_basename;
use super::dependencies_for_command;
use super::file_dependencies;
use super::powershell_operands::powershell_path_operands;
use super::super::SourceDependencyV1;

pub(in crate::tool_history::workspace_calls) enum PlainCommandDependencies {
    /// A pipeline stage or host query that reads no workspace files itself.
    Transparent,
    Scoped(BTreeSet<SourceDependencyV1>),
    /// The command may read anywhere; the whole batch stays opaque.
    Unknown,
}

pub(in crate::tool_history::workspace_calls) fn plain_command_source_dependencies(
    commands: &[Vec<String>],
    index: usize,
    powershell: bool,
    cwd: &Path,
    source_scope_complete: &mut bool,
) -> PlainCommandDependencies {
    let command = &commands[index];
    let Some(program) = command.first().map(|value| command_basename(value)) else {
        return PlainCommandDependencies::Unknown;
    };
    let arguments = &command[1..];
    if matches!(program.as_str(), "rg" | "rga" | "ripgrep") {
        return match codex_command_analysis::command_search::rg_search_dependency_paths(
            command, cwd,
        ) {
            Some(dependencies) => {
                *source_scope_complete &= dependencies.is_complete();
                PlainCommandDependencies::Scoped(
                    dependencies
                        .paths
                        .into_iter()
                        .map(|path| {
                            let recursive = path.is_dir() || path.extension().is_none();
                            SourceDependencyV1::new(&path, recursive)
                        })
                        .collect(),
                )
            }
            // `rg --version` and other non-search invocations read nothing.
            None => PlainCommandDependencies::Transparent,
        };
    }
    if is_transparent_pipeline_stage(&program, arguments, powershell)
        || is_host_query_command(&program)
    {
        return if arguments_mention_workspace_reader(arguments) {
            PlainCommandDependencies::Unknown
        } else {
            PlainCommandDependencies::Transparent
        };
    }
    match program.as_str() {
        "head" | "tail" if read_command_only_stdin(&program, arguments) => {
            PlainCommandDependencies::Transparent
        }
        "get-childitem" | "gci" => directory_listing_dependencies(arguments, true, cwd),
        "ls" | "dir" => directory_listing_dependencies(arguments, powershell, cwd),
        "get-item" | "gi" | "test-path" if powershell => literal_path_dependencies(
            powershell_path_operands(arguments, &[], /*positional_pattern*/ false),
            cwd,
        )
        .unwrap_or(PlainCommandDependencies::Unknown),
        "select-string" | "sls" if powershell => literal_path_dependencies(
            powershell_path_operands(arguments, &["-pattern"], /*positional_pattern*/ true),
            cwd,
        )
        // Without a path the cmdlet filters its pipeline input.
        .unwrap_or(PlainCommandDependencies::Transparent),
        "git" if codex_command_analysis::command_mutation::command_is_read_only_git(command) => {
            // Read-only is not necessarily local: remote refs cannot be
            // certified by any worktree or Git-directory watch.
            if command.iter().any(|arg| arg == "ls-remote") {
                return PlainCommandDependencies::Unknown;
            }
            let Some(root) = codex_git_utils::get_git_repo_root(cwd).and_then(|root| {
                codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(root).ok()
            }) else {
                return PlainCommandDependencies::Unknown;
            };
            let Some((git_dir, common_dir, _)) = crate::workspace::resolve_git_dirs(&root)
            else {
                return PlainCommandDependencies::Unknown;
            };
            // A command launched below the root can observe siblings. Git's
            // metadata events deliberately do not stale recursive worktree
            // watches, so retain explicit watches for linked worktrees too.
            PlainCommandDependencies::Scoped(BTreeSet::from([
                SourceDependencyV1::new(root.as_path(), true),
                SourceDependencyV1::new(root.join(".git").as_path(), true),
                SourceDependencyV1::new(&git_dir, true),
                SourceDependencyV1::new(&common_dir, true),
            ]))
        }
        _ => {
            let dependencies = dependencies_for_command(command, cwd, source_scope_complete);
            if dependencies.is_empty() {
                PlainCommandDependencies::Unknown
            } else {
                PlainCommandDependencies::Scoped(dependencies)
            }
        }
    }
}

fn is_transparent_pipeline_stage(program: &str, arguments: &[String], powershell: bool) -> bool {
    if powershell
        && matches!(
            program,
            "select-object"
                | "select"
                | "where-object"
                | "where"
                | "?"
                | "sort-object"
                | "sort"
                | "measure-object"
                | "measure"
                | "format-table"
                | "ft"
                | "format-list"
                | "fl"
                | "format-wide"
                | "fw"
                | "format-custom"
                | "fc"
                | "out-string"
                | "out-null"
                | "out-default"
                | "out-host"
                | "group-object"
                | "group"
                | "get-unique"
                | "gu"
                | "foreach-object"
                | "foreach"
                | "%"
                | "write-output"
                | "write"
                | "echo"
                | "write-host"
                | "write-verbose"
                | "write-information"
                | "write-warning"
                | "write-error"
                | "convertto-json"
                | "convertfrom-json"
                | "convertto-csv"
                | "set-strictmode"
        )
    {
        return true;
    }
    // POSIX filters read a file only when given an operand; `tr`, `echo`, and
    // `printf` never do.
    matches!(program, "tr" | "echo" | "printf" | "true" | "false")
        || (matches!(program, "sort" | "uniq" | "wc" | "cut" | "nl" | "column")
            && read_command_only_stdin(program, arguments))
}

fn is_host_query_command(program: &str) -> bool {
    matches!(
        program,
        "get-ciminstance"
            | "get-wmiobject"
            | "get-process"
            | "gps"
            | "get-date"
            | "get-location"
            | "gl"
            | "pwd"
            | "hostname"
            | "whoami"
            | "get-host"
            | "get-command"
            | "gcm"
            | "get-service"
            | "get-psdrive"
            | "get-module"
            | "get-alias"
            | "gal"
            | "get-variable"
            | "gv"
            | "start-sleep"
            | "sleep"
            | "date"
            | "uname"
            | "id"
            | "printenv"
    )
}

/// Parsed argv holds literal words only, but keep script-block style
/// arguments that name a reader opaque rather than transparent.
fn arguments_mention_workspace_reader(arguments: &[String]) -> bool {
    arguments.iter().any(|argument| {
        let lower = argument.to_ascii_lowercase();
        lower.contains('{')
            || [
                "get-content",
                "get-childitem",
                "get-item",
                "select-string",
                "import-csv",
                "test-path",
                "[io.file]",
                "readall",
            ]
            .iter()
            .any(|reader| lower.contains(reader))
    })
}

// Certify transparent stdin use only when the grammar is known. Any path
// or unsupported switch falls through to the conservative classifier.
fn read_command_only_stdin(program: &str, arguments: &[String]) -> bool {
    let mut options = true;
    let mut input_or_output = 0;
    let mut args = arguments.iter();
    while let Some(argument) = args.next() {
        if options && argument == "--" {
            options = false;
        } else if argument == "-" {
            input_or_output += 1;
            if matches!(program, "uniq") && input_or_output > 1 {
                return false;
            }
        } else if !options || !argument.starts_with('-') {
            return false;
        } else {
            match program {
                "wc" if matches!(argument.as_str(), "-c" | "-l" | "-m" | "-w" | "-L" |
                    "--bytes" | "--lines" | "--chars" | "--words" | "--max-line-length") => {}
                "sort" if matches!(argument.as_str(), "-n" | "-r" | "-u" | "--numeric-sort" |
                    "--reverse" | "--unique") => {}
                "head" | "tail" => {
                    if matches!(argument.as_str(), "-n" | "--lines" | "-c" | "--bytes") {
                        if !args.next().is_some_and(|value| value.trim_start_matches(['+', '-'])
                            .bytes().next().is_some_and(|byte| byte.is_ascii_digit())) {
                            return false;
                        }
                    } else if !argument.strip_prefix('-').is_some_and(|value|
                        value.as_bytes().first().is_some_and(u8::is_ascii_digit)
                        && value.bytes().all(|byte| byte.is_ascii_digit()))
                    {
                        return false;
                    }
                }
                _ => return false,
            }
        }
    }
    true
}

fn directory_listing_dependencies(
    arguments: &[String],
    powershell: bool,
    cwd: &Path,
) -> PlainCommandDependencies {
    let paths = if powershell {
        let Some(paths) = powershell_path_operands(
            arguments,
            &["-filter", "-include", "-exclude", "-depth", "-attributes"],
            /*positional_pattern*/ false,
        ) else {
            return PlainCommandDependencies::Unknown;
        };
        paths
    } else {
        arguments
            .iter()
            .filter(|argument| !argument.starts_with('-'))
            .cloned()
            .collect()
    };
    if paths.is_empty() {
        // A listing depends on the entries of the listed directory, so it is
        // recorded recursively even without `-Recurse`.
        return PlainCommandDependencies::Scoped(BTreeSet::from([SourceDependencyV1::new(
            cwd, true,
        )]));
    }
    literal_path_dependencies(Some(paths), cwd)
        .map(|dependencies| match dependencies {
            PlainCommandDependencies::Scoped(scoped) => PlainCommandDependencies::Scoped(
                scoped
                    .into_iter()
                    .map(|dependency| SourceDependencyV1 {
                        recursive: true,
                        ..dependency
                    })
                    .collect(),
            ),
            other => other,
        })
        .unwrap_or(PlainCommandDependencies::Unknown)
}

/// Scopes literal path operands as non-recursive dependencies. Returns `None`
/// when there are no operands and `Some(Unknown)` for wildcard or dynamic forms.
fn literal_path_dependencies(
    paths: Option<Vec<String>>,
    cwd: &Path,
) -> Option<PlainCommandDependencies> {
    let paths = paths?;
    if paths.is_empty() {
        return None;
    }
    if paths
        .iter()
        .any(|path| path.starts_with(['~', '$']) || path.contains(['*', '?', '[', ']', ',']))
    {
        return Some(PlainCommandDependencies::Unknown);
    }
    Some(PlainCommandDependencies::Scoped(file_dependencies(
        paths.iter().map(String::as_str), cwd,
    )))
}
