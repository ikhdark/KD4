//! Infer source dependencies for individual commands and parsed pipeline stages.

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use super::SourceDependencyV1;
use super::cargo::cargo_argv_dependencies;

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
    let is_test = (program == "cargo"
        && lower
            .get(1)
            .is_some_and(|arg| arg == "test" || arg == "nextest"))
        || matches!(program.as_str(), "pytest" | "nextest")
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
    if matches!(program.as_str(), "ag" | "fd" | "find") {
        // These programs do not share grep's operand grammar (find can even
        // execute readers). Keep attribution, but do not certify this heuristic.
        *source_scope_complete = false;
    }
    if !matches!(
        program.as_str(),
        "rg" | "ripgrep" | "grep" | "ag" | "fd" | "find"
    ) {
        return BTreeSet::new();
    }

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
    if runner.admission_runner.as_deref() == Some("rust_build_status")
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
        .map(PathBuf::from)
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                cwd.join(path)
            }
        })
        .map(|path| {
            let recursive = path.is_dir() || path.extension().is_none();
            SourceDependencyV1::new(&path, recursive)
        })
        .collect()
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
    if paths.is_empty() {
        return BTreeSet::new();
    }
    paths
        .into_iter()
        .map(PathBuf::from)
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                cwd.join(path)
            }
        })
        .map(|path| SourceDependencyV1::new(&path, false))
        .collect()
}

pub(super) enum PlainCommandDependencies {
    /// A pipeline stage or host query that reads no workspace files itself.
    Transparent,
    Scoped(BTreeSet<SourceDependencyV1>),
    /// The command may read anywhere; the whole batch stays opaque.
    Unknown,
}

pub(super) fn plain_command_source_dependencies(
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

/// Returns the literal path operands of a PowerShell cmdlet, or `None` when an
/// operand is a wildcard or another dynamic form the parser cannot scope.
fn powershell_path_operands(
    arguments: &[String],
    value_parameters: &[&str],
    positional_pattern: bool,
) -> Option<Vec<String>> {
    const COMMON_VALUE_PARAMETERS: &[&str] = &[
        "-erroraction",
        "-ea",
        "-warningaction",
        "-wa",
        "-informationaction",
        "-ia",
        "-errorvariable",
        "-ev",
        "-warningvariable",
        "-wv",
        "-informationvariable",
        "-iv",
        "-outvariable",
        "-ov",
        "-outbuffer",
        "-ob",
        "-pipelinevariable",
        "-pv",
        "-pathtype",
        "-encoding",
        "-credential",
        "-stream",
        "-context",
        "-culture",
    ];
    let mut paths = Vec::new();
    let mut expecting = None::<bool>;
    // Named parameters bind before positional arguments, even when they occur
    // after the path. Only skip a positional pattern when none was named.
    let mut positional_skipped = arguments
        .iter()
        .any(|argument| argument.eq_ignore_ascii_case("-pattern"));
    for argument in arguments {
        if let Some(is_path) = expecting.take() {
            if is_path {
                paths.push(argument.clone());
            } else if argument.starts_with('-') {
                // A flag following a value parameter means the value was omitted.
                return None;
            }
            continue;
        }
        let lower = argument.to_ascii_lowercase();
        if argument.starts_with('-') && !argument.starts_with("--") {
            if matches!(lower.as_str(), "-path" | "-literalpath" | "-lp") {
                expecting = Some(true);
            } else if value_parameters.contains(&lower.as_str())
                || COMMON_VALUE_PARAMETERS.contains(&lower.as_str())
            {
                expecting = Some(false);
            }
            continue;
        }
        if positional_pattern && !positional_skipped {
            // `Select-String pattern path...`: the first positional operand is the pattern.
            positional_skipped = true;
            continue;
        }
        paths.push(argument.clone());
    }
    if expecting.is_some() {
        return None;
    }
    Some(paths)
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
    Some(PlainCommandDependencies::Scoped(
        paths
            .into_iter()
            .map(PathBuf::from)
            .map(|path| {
                if path.is_absolute() {
                    path
                } else {
                    cwd.join(path)
                }
            })
            .map(|path| SourceDependencyV1::new(&path, false))
            .collect(),
    ))
}

fn command_basename(value: &str) -> String {
    Path::new(value)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or(value)
        .to_ascii_lowercase()
}
