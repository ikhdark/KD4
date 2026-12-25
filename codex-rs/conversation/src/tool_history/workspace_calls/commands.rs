//! Infer source dependencies for individual commands and parsed pipeline stages.

mod pipeline_stage;
mod powershell_operands;

use std::collections::BTreeSet;
use std::path::Path;

use super::SourceDependencyV1;
use super::workspace_path;
pub(super) use pipeline_stage::PlainCommandDependencies;
pub(super) use pipeline_stage::plain_command_source_dependencies;

pub(super) fn dependencies_for_command(
    command: &[String],
    cwd: &Path,
    source_scope_complete: &mut bool,
) -> BTreeSet<SourceDependencyV1> {
    let Some(program) = command.first().map(|value| command_basename(value)) else {
        return BTreeSet::new();
    };
    if program == "cargo" {
        // Manifest edges omit include_str!/include!, build-script and runtime
        // inputs. Keep their useful paths without certifying complete coverage.
        *source_scope_complete = false;
        return cargo_argv_dependencies(&command[1..], cwd);
    }
    if matches!(program.as_str(), "python" | "python3" | "py" | "just") {
        let runners = crate::validation::repository_runners(cwd);
        if let Some(scope) = runner_source_dependencies(command, cwd, &runners) {
            *source_scope_complete = false;
            return scope;
        }
    }
    let lower = command
        .iter()
        .map(|value| value.to_ascii_lowercase())
        .collect::<Vec<_>>();
    let is_test = matches!(program.as_str(), "pytest" | "nextest")
        || (matches!(program.as_str(), "python" | "python3" | "py")
            && lower
                .windows(2)
                .any(|args| args == ["-m", "pytest"] || args == ["-m", "unittest"]))
        || (matches!(program.as_str(), "npm" | "pnpm" | "yarn")
            && lower.iter().skip(1).any(|arg| arg == "test"));
    if is_test {
        *source_scope_complete = false;
        // A runner launched in a subdirectory still loads sibling packages and
        // root configuration; scope its result to the enclosing repository.
        let root = codex_git_utils::get_git_repo_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
        return BTreeSet::from([SourceDependencyV1::new(&root, true)]);
    }
    if matches!(
        program.as_str(),
        "cat" | "type" | "get-content" | "gc" | "bat" | "head" | "tail"
    ) {
        return dependencies_for_read_command(&program, command, cwd);
    }
    if program == "grep" {
        return dependencies_for_grep(command, cwd, source_scope_complete);
    }
    // A ripgrep argv never gets here: plain_command_source_dependencies reads
    // it with ripgrep's own grammar.
    if !matches!(program.as_str(), "ag" | "fd" | "find") {
        return BTreeSet::new();
    }
    // These programs do not share grep's operand grammar (find can even
    // execute readers). Keep attribution, but do not certify this heuristic.
    *source_scope_complete = false;

    let files_mode = lower.iter().any(|arg| arg == "--files");
    let mut skipped_pattern = files_mode || matches!(program.as_str(), "fd" | "find");
    let mut option_value = false;
    let mut scopes = Vec::new();
    for arg in command.iter().skip(1) {
        if option_value {
            option_value = false;
            continue;
        }
        if matches!(
            arg.as_str(),
            "-g" | "--glob" | "--iglob" | "-t" | "--type" | "-e" | "--regexp" | "-f" | "--file"
        ) {
            option_value = true;
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        if !skipped_pattern {
            skipped_pattern = true;
            continue;
        }
        scopes.push(arg.clone());
    }
    dependencies_for_search_scopes(scopes, cwd)
}

/// Empty when the scope is unknown.
fn cargo_argv_dependencies(args: &[String], cwd: &Path) -> BTreeSet<SourceDependencyV1> {
    let Some(scope) = codex_command_analysis::command_preflight::cargo_package_scope(args, cwd) else {
        return BTreeSet::new();
    };
    let files = scope.files.iter().map(|path| SourceDependencyV1::new(path, false));
    let directories = scope.directories.iter().map(|path| SourceDependencyV1::new(path, true));
    files.chain(directories).collect()
}

fn runner_source_dependencies(
    command: &[String],
    cwd: &Path,
    runners: &[codex_shell_command::validation::RepositoryRunner],
) -> Option<BTreeSet<SourceDependencyV1>> {
    let (program, args) = command.split_first()?;
    let runner = runners
        .iter()
        .find(|runner| runner.matches(program, args))?;
    if let Some(separator) = &runner.passthrough_after {
        let child = &args[args.iter().position(|arg| arg == separator)? + 1..];
        return Some(
            if child
                .first()
                .is_some_and(|program| command_basename(program) == "cargo")
            {
                cargo_argv_dependencies(&child[1..], cwd)
            } else {
                BTreeSet::new()
            },
        );
    }
    if runner.is_rust_build_status()
        && command_basename(program) == "just"
        && args.first().is_some_and(|arg| arg == "check-lane")
    {
        let (root, _) = runner.path_context.as_ref()?;
        let package = args.get(1)?;
        if package.starts_with('-') {
            return None;
        }
        let mut cargo_args = vec!["check".to_string(), "-p".to_string(), package.clone()];
        cargo_args.extend_from_slice(&args[2..]);
        let mut paths = cargo_argv_dependencies(&cargo_args, &root.join("codex-rs"));
        if !paths.is_empty() {
            paths.insert(SourceDependencyV1::new(&root.join("justfile"), false));
            paths.insert(SourceDependencyV1::new(
                &root.join(".codex/test-runners.json"),
                false,
            ));
            paths.insert(SourceDependencyV1::new(&root.join("scripts/build"), true));
        }
        return Some(paths);
    }
    None
}

fn dependencies_for_grep(
    command: &[String],
    cwd: &Path,
    complete: &mut bool,
) -> BTreeSet<SourceDependencyV1> {
    let mut operands = Vec::new();
    let mut inputs = Vec::new();
    let mut explicit_pattern = false;
    let mut recursive = false;
    let mut options = true;
    let mut args = command.iter().skip(1);
    while let Some(arg) = args.next() {
        if options && arg == "--" {
            options = false;
            continue;
        }
        if options && let Some(long) = arg.strip_prefix("--") {
            let (name, attached) = long
                .split_once('=')
                .map_or((long, None), |(name, value)| (name, Some(value)));
            match name {
                "regexp" | "file" | "exclude-from" | "include" | "exclude" | "exclude-dir"
                | "max-count" | "after-context" | "before-context" | "context" | "binary-files"
                | "directories" | "devices" | "label" | "group-separator" => {
                    let value = attached.or_else(|| args.next().map(String::as_str));
                    match (name, value) {
                        ("regexp", Some(_)) => explicit_pattern = true,
                        ("file", Some(value)) => {
                            explicit_pattern = true;
                            inputs.push(value.to_string());
                        }
                        ("exclude-from", Some(value)) => inputs.push(value.to_string()),
                        ("directories", Some("recurse")) => recursive = true,
                        (_, None) => *complete = false,
                        _ => {}
                    }
                }
                "recursive" => recursive = true,
                "dereference-recursive" => {
                    recursive = true;
                    *complete = false;
                }
                "extended-regexp"
                | "fixed-strings"
                | "basic-regexp"
                | "perl-regexp"
                | "ignore-case"
                | "no-ignore-case"
                | "invert-match"
                | "word-regexp"
                | "line-regexp"
                | "null-data"
                | "no-messages"
                | "quiet"
                | "silent"
                | "byte-offset"
                | "line-number"
                | "with-filename"
                | "no-filename"
                | "only-matching"
                | "text"
                | "count"
                | "files-without-match"
                | "files-with-matches"
                | "null"
                | "initial-tab"
                | "line-buffered"
                | "no-group-separator"
                | "binary"
                | "unix-byte-offsets" => {
                    if attached.is_some() {
                        *complete = false;
                    }
                }
                // Unknown options may consume a pathname or read another input.
                _ => *complete = false,
            }
            continue;
        }
        if options && arg.starts_with('-') && arg != "-" {
            for (offset, flag) in arg[1..].char_indices() {
                match flag {
                    'e' | 'f' | 'm' | 'A' | 'B' | 'C' | 'd' | 'D' => {
                        let rest = &arg[1 + offset + flag.len_utf8()..];
                        let value = if rest.is_empty() {
                            args.next().map(String::as_str)
                        } else {
                            Some(rest)
                        };
                        match (flag, value) {
                            ('e', Some(_)) => explicit_pattern = true,
                            ('f', Some(value)) => {
                                explicit_pattern = true;
                                inputs.push(value.to_string());
                            }
                            ('d', Some("recurse")) => recursive = true,
                            (_, None) => *complete = false,
                            _ => {}
                        }
                        break;
                    }
                    'r' => recursive = true,
                    'R' => {
                        recursive = true;
                        *complete = false;
                    }
                    'E' | 'F' | 'G' | 'P' | 'i' | 'v' | 'w' | 'x' | 'z' | 's' | 'q' | 'b' | 'n'
                    | 'H' | 'h' | 'o' | 'a' | 'I' | 'c' | 'L' | 'l' | 'Z' | 'T' | 'U' | 'u' => {}
                    _ => *complete = false,
                }
            }
            continue;
        }
        operands.push(arg.clone());
    }
    if !explicit_pattern {
        if operands.is_empty() {
            *complete = false;
        } else {
            operands.remove(0);
        }
    }
    if operands.is_empty() {
        if recursive {
            operands.push(".".to_string());
        } else {
            *complete = false;
        }
    }
    let mut dependencies = BTreeSet::new();
    for (input, recursive) in inputs
        .into_iter()
        .map(|path| (path, false))
        .chain(operands.into_iter().map(|path| (path, recursive)))
    {
        if input == "-" {
            *complete = false;
        } else {
            let path = cwd.join(input);
            dependencies.insert(SourceDependencyV1::new(&path, recursive || path.is_dir()));
        }
    }
    dependencies
}
fn dependencies_for_search_scopes(scopes: Vec<String>, cwd: &Path) -> BTreeSet<SourceDependencyV1> {
    if scopes.is_empty() {
        return BTreeSet::from([SourceDependencyV1::new(cwd, true)]);
    }
    scopes
        .into_iter()
        .map(|path| search_root_dependency(&workspace_path(cwd, path)))
        .collect()
}

/// A search root that may be a directory, even a missing one, covers its tree.
fn search_root_dependency(path: &Path) -> SourceDependencyV1 {
    SourceDependencyV1::new(path, path.is_dir() || path.extension().is_none())
}

fn dependencies_for_read_command(
    program: &str,
    command: &[String],
    cwd: &Path,
) -> BTreeSet<SourceDependencyV1> {
    let mut paths = Vec::new();
    let mut option_value = false;
    for arg in command.iter().skip(1) {
        let lower = arg.to_ascii_lowercase();
        if option_value {
            option_value = false;
            continue;
        }
        if matches!(program, "get-content" | "gc") {
            if matches!(lower.as_str(), "-path" | "-literalpath") {
                option_value = false;
                continue;
            }
            if matches!(
                lower.as_str(),
                "-totalcount"
                    | "-tail"
                    | "-readcount"
                    | "-encoding"
                    | "-filter"
                    | "-include"
                    | "-exclude"
                    | "-stream"
            ) {
                option_value = true;
                continue;
            }
            if matches!(lower.as_str(), "-raw" | "-force" | "-wait") {
                continue;
            }
        } else if matches!(program, "head" | "tail")
            && matches!(lower.as_str(), "-n" | "--lines" | "-c" | "--bytes")
        {
            option_value = true;
            continue;
        }
        if arg.starts_with(['-', '~']) || arg.contains(['*', '?', '[', ']']) {
            return BTreeSet::new();
        }
        paths.push(arg.as_str());
    }
    file_dependencies(paths, cwd)
}

fn file_dependencies<'a>(
    paths: impl IntoIterator<Item = &'a str>,
    cwd: &Path,
) -> BTreeSet<SourceDependencyV1> {
    paths.into_iter()
        .map(|path| SourceDependencyV1::new(&workspace_path(cwd, path), false))
        .collect()
}

fn command_basename(value: &str) -> String {
    Path::new(value)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or(value)
        .to_ascii_lowercase()
}
