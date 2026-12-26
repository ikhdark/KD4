//! Recursive launch analysis. Wrappers share the depth budget and the selected leaf list.

mod cargo_watch;
mod cmd_script;
mod just;
mod python;

use python::policy_python_code;
use super::ValidationPolicyClassification;
use super::combine_policy_classifications;
use super::source_declares_test;
use super::tools::benchmark_only;
use super::tools::policy_cargo;
use crate::validation::policy::kda::policy_kda;
use super::tools::policy_language_tool;
use super::tools::policy_lint;
use super::tools::policy_test_or_check;
use crate::validation::ExecutionWrapper;
use crate::validation::MAX_WRAPPER_DEPTH;
use crate::validation::RepositoryRunner;
use crate::validation::ValidationClassification;
use crate::validation::ValidationExecutionMode;
use crate::validation::ValidationOperation;
use crate::validation::arguments::NodeExecChild;
use crate::validation::arguments::cargo_subcommand_index;
use crate::validation::arguments::node_exec_arguments;
use crate::validation::arguments::node_exec_child;
use crate::validation::arguments::node_project_option_takes_value;
use crate::validation::arguments::pytest_args;
use crate::validation::arguments::pytest_info_only;
use crate::validation::arguments::pytest_options;
use crate::validation::arguments::python_inline_code;
use crate::validation::arguments::python_interactive;
use crate::validation::arguments::runner_flags;
use crate::validation::arguments::unittest_info_only;
use crate::validation::classify_argv_with_runners;
use crate::validation::decode_execution_wrapper;
use crate::validation::is_build_or_discovery;
use crate::validation::is_execution_wrapper;
use crate::validation::is_python_launcher;
use crate::validation::normalized_program_name;
use crate::validation::python_module;
use crate::validation::python_script_index;
use crate::validation::shell::PosixShellInvocation;
use crate::validation::shell::posix_shell_invocation;
use crate::validation::shell::grouped_command_body;
use crate::validation::shell::split_deterministic_script;
pub(super) use cmd_script::cmd_script_body;
pub(super) use cmd_script::policy_cmd_script;
use just::policy_just;

pub(super) fn policy_script(
    script: &str,
    runners: &[RepositoryRunner],
    powershell: bool,
    depth: usize,
    leaves: &mut Vec<Vec<String>>,
) -> ValidationPolicyClassification {
    use ValidationPolicyClassification as Policy;
    if depth > MAX_WRAPPER_DEPTH {
        return Policy::Opaque;
    }
    let commands = if powershell {
        if let Some(argv) = crate::powershell::standalone_powershell_inspection_argv(script) {
            vec![argv]
        } else {
            let command = [
                crate::PowershellAnalysisScope::selected_executable(), "-Command".to_owned(), script.to_owned(),
            ];
            let Some(commands) = crate::powershell::parse_powershell_command_into_plain_commands(&command) else {
                let possible =
                    crate::command_safety::possible_powershell_ast_commands(&command[0], script);
                if let Some(argv) = possible.validation_argv
                    && let Some((program, args)) = argv.split_first()
                {
                    return policy_argv(program, args, &[], depth + 1, leaves);
                }
                return policy_possible_commands(possible.commands, depth, leaves);
            };
            commands
        }
    } else {
        let Some(tree) = crate::bash::try_parse_shell(script) else {
            return Policy::Opaque;
        };
        let Some(commands) = crate::bash::try_parse_word_only_commands_sequence(&tree, script) else {
            let root = tree.root_node();
            if root.named_child_count() == 1
                && root.named_child(0).is_some_and(|node| matches!(node.kind(), "compound_statement" | "subshell"))
                && let Some(body) = grouped_command_body(script.trim())
            {
                return policy_script(body, runners, false, depth + 1, leaves);
            }
            return policy_possible_commands(
                crate::bash::possible_command_argvs_from_tree(&tree, script), depth, leaves,
            );
        };
        commands
    };
    combine_policy_classifications(commands.iter().filter_map(|argv| {
        let (program, args) = argv.split_first()?;
        Some(policy_argv(program, args, runners, depth + 1, leaves))
    }))
}

// Partial shell analysis can recover bans, not grant compile-only or
// repository-runner eligibility. The unresolved script remains part of the launch.
fn policy_possible_commands(
    commands: Vec<Vec<String>>,
    depth: usize,
    leaves: &mut Vec<Vec<String>>,
) -> ValidationPolicyClassification {
    combine_policy_classifications(
        std::iter::once(ValidationPolicyClassification::Opaque).chain(
            commands.iter().filter_map(|argv| {
                let (program, args) = argv.split_first()?;
                Some(policy_argv(program, args, &[], depth + 1, leaves))
            }),
        ),
    )
}

pub(super) fn policy_argv(
    program: &str,
    args: &[String],
    runners: &[RepositoryRunner],
    depth: usize,
    leaves: &mut Vec<Vec<String>>,
) -> ValidationPolicyClassification {
    let start = leaves.len();
    let policy = policy_argv_inner(program, args, runners, depth, leaves);
    if !policy.is_validation() {
        leaves.truncate(start);
    }
    policy
}

fn policy_argv_inner(
    program: &str,
    args: &[String],
    runners: &[RepositoryRunner],
    depth: usize,
    leaves: &mut Vec<Vec<String>>,
) -> ValidationPolicyClassification {
    use ValidationPolicyClassification as Policy;
    if depth > MAX_WRAPPER_DEPTH {
        return Policy::Opaque;
    }
    let binary = normalized_program_name(program);
    if is_execution_wrapper(&binary) {
        return match decode_execution_wrapper(&binary, args) {
            ExecutionWrapper::Child(index) => {
                policy_argv(&args[index], &args[index + 1..], runners, depth + 1, leaves)
            }
            ExecutionWrapper::NonExecution => Policy::ReadOnly,
            ExecutionWrapper::Opaque => Policy::Opaque,
        };
    }
    if matches!(binary.as_str(), "bash" | "sh" | "zsh") {
        return match posix_shell_invocation(args) {
            Some(PosixShellInvocation::Command(script)) => policy_script(script, runners, false, depth + 1, leaves),
            Some(PosixShellInvocation::SyntaxCheck) => Policy::Checks,
            Some(PosixShellInvocation::Other) | None => Policy::Opaque,
        };
    }
    if matches!(binary.as_str(), "pwsh" | "powershell") {
        let command = std::iter::once(program.to_owned()).chain(args.iter().cloned()).collect::<Vec<_>>();
        return crate::powershell::extract_powershell_command(&command).map_or(Policy::Opaque, |(_, script)| {
            policy_script(script, runners, true, depth + 1, leaves)
        });
    }
    if binary == "cmd" {
        let mut index = 0;
        let mut refusal_only = false;
        while let Some(arg) = args.get(index) {
            if arg.eq_ignore_ascii_case("/c") || arg.eq_ignore_ascii_case("/k") {
                let body = args[index + 1..].join(" ");
                return if refusal_only {
                    policy_cmd_script(&body, &[], depth + 1, leaves).refusal_only()
                } else {
                    policy_cmd_script(&body, runners, depth + 1, leaves)
                };
            }
            if let Some(script) = crate::cmd_lexer::cmd_switch_inline_script(arg.trim()) {
                let body = std::iter::once(script).chain(args[index + 1..].iter().map(String::as_str))
                    .collect::<Vec<_>>().join(" ");
                return policy_cmd_script(&body, &[], depth + 1, leaves).refusal_only();
            }
            // Completion switches expose literal children for refusal,
            // not a new validation-proof or managed-lane authority.
            refusal_only |= arg.eq_ignore_ascii_case("/f:on") || arg.eq_ignore_ascii_case("/f:off");
            if !["/d", "/s", "/q", "/a", "/u", "/e:on", "/e:off", "/f:on", "/f:off", "/v:on", "/v:off",
            ].iter().any(|flag| arg.eq_ignore_ascii_case(flag)) {
                return Policy::Opaque;
            }
            index += 1;
        }
        return Policy::Opaque;
    }
    if binary == "just" {
        return policy_just(args, runners, depth, leaves);
    }
    if binary == "start-process" {
        return policy_start_process(args, depth, leaves);
    }
    if matches!(binary.as_str(), "invoke-expression" | "iex")
        && let Some(script) = match args {
            [script] => Some(script),
            [flag, script] if flag.eq_ignore_ascii_case("-command") => Some(script),
            _ => None,
        }
    {
        return policy_script(script, &[], true, depth + 1, leaves).refusal_only();
    }
    if matches!(binary.as_str(), "set-content" | "sc" | "add-content" | "ac" | "new-item" | "ni")
        && powershell_writes_test_source(args)
    {
        return Policy::TestCreation;
    }
    if matches!(binary.as_str(), "npx" | "bunx") {
        let mut index = 0;
        while let Some(arg) = args.get(index) {
            if matches!(arg.as_str(), "--package" | "-p")
                || node_project_option_takes_value(&binary, arg)
            {
                index += 2;
            } else if matches!(arg.as_str(), "--call" | "-c") {
                return args.get(index + 1).map_or(Policy::Opaque, |script| {
                    policy_script(script, &[], false, depth + 1, leaves)
                });
            } else if arg.starts_with('-') { index += 1; }
            else {
                let program = arg.split_once('@').filter(|(name, _)| !name.is_empty()).map_or(arg.as_str(), |(name, _)| name);
                return policy_argv(program, &args[index + 1..], &[], depth + 1, leaves);
            }
        }
        return Policy::Opaque;
    }
    if let Some(exec_args) = node_exec_arguments(&binary, args) {
        return match node_exec_child(&binary, exec_args) {
            Some(NodeExecChild::Command(program, args)) => {
                policy_argv(program, args, &[], depth + 1, leaves)
            }
            Some(NodeExecChild::Shell(script)) => {
                policy_script(script, &[], false, depth + 1, leaves)
            }
            None => Policy::Opaque,
        };
    }
    if binary == "uv" && let [subcommand, tail @ ..] = args && subcommand == "run" {
        if let Some((program, args)) = tail.split_first().filter(|(program, _)| !program.starts_with('-')) {
            return policy_argv(program, args, runners, depth + 1, leaves);
        }
        // Explicit uv options can select a different project/cwd. Recover
        // refusals from the visible child without inheriting runner authority.
        return uv_run_child(tail).and_then(|child| child.split_first()).map_or(Policy::Opaque, |(program, args)| {
            policy_argv(program, args, &[], depth + 1, leaves).refusal_only()
        });
    }
    if is_python_launcher(&binary) {
        let interactive_policy = |policy: Policy| {
            if python_interactive(args) && policy.full_dot_five_refusal().is_none() {
                Policy::Restricted
            } else {
                policy
            }
        };
        if let Some(code) = python_inline_code(args) {
            return interactive_policy(policy_python_code(code, runners, depth + 1, leaves));
        }
        if let Some(index) = python_script_index(args)
            && let Some(policy) = policy_repository_script(&args[index], &args[index + 1..], runners, depth, leaves)
        {
            return interactive_policy(policy);
        }
    }
    if let Some(runner) = runners.iter().find(|runner| runner.matches(program, args))
        && let Some((program, args)) = runner.forwarded_args(args).and_then(|child| child.split_first())
    {
        return policy_argv(program, args, runners, depth + 1, leaves);
    }
    let mut canonical_args = args.to_vec();
    if matches!(binary.as_str(), "cargo" | "cargo-real") && let Ok(Some(index)) = cargo_subcommand_index(args) {
        canonical_args[index] = match args[index].as_str() {
            "c" => "check", "t" => "test", "b" => "build", "r" => "run", other => other,
        }.to_owned();
    }
    leaves.push(std::iter::once(binary.clone()).chain(canonical_args).collect(),
    );
    if matches!(binary.as_str(), "cargo" | "cargo-real") {
        if let Ok(Some(index)) = cargo_subcommand_index(args) && args[index] == "watch" {
            return cargo_watch::policy_cargo_watch(&args[index + 1..], depth, leaves);
        }
        return policy_cargo(args);
    }
    if binary == "cargo-watch" {
        let args = if args.first().is_some_and(|arg| arg == "watch") { &args[1..] } else { args };
        return cargo_watch::policy_cargo_watch(args, depth, leaves);
    }
    if let Some(subcommand) = binary.strip_prefix("cargo-")
        .filter(|subcommand| matches!(*subcommand, "nextest" | "llvm-cov" | "miri"))
    {
        let tail = if args.first().is_some_and(|arg| arg == subcommand) { &args[1..] } else { args };
        return policy_cargo(&std::iter::once(subcommand.to_owned()).chain(tail.iter().cloned()).collect::<Vec<_>>(),
        );
    }
    if matches!(binary.as_str(), "cargo-kda" | "kda") {
        return policy_kda(args);
    }
    if matches!(binary.as_str(), "cargo-clippy" | "cargo-shear") {
        return policy_lint(args);
    }
    if binary.ends_with(".test") || binary.starts_with("testhost") && binary.ends_with(".dll") {
        return Policy::Tests;
    }
    if let Some(policy) = policy_language_tool(&binary, args) {
        return policy;
    }
    let module_info_only = pytest_args(&binary, args)
        .is_some_and(|tail| pytest_info_only(&pytest_options(tail)))
        || is_python_launcher(&binary)
            && python_module(args)
                .is_some_and(|(module, tail)| module == "unittest" && unittest_info_only(tail));
    if module_info_only {
        return if is_python_launcher(&binary) && python_interactive(args) {
            Policy::Restricted
        } else {
            Policy::ReadOnly
        };
    }
    if matches!(binary.as_str(), "vitest" | "jest" | "make" | "task" | "go" | "dotnet" | "mvn" | "mvnw" | "gradle" | "gradlew" | "cmake" | "ninja" | "msbuild" | "npm" | "pnpm" | "yarn")
        && runner_flags(&binary, args).iter().any(|flag| matches!(*flag, "--help" | "-h" | "--version"))
    {
        return Policy::ReadOnly;
    }
    let classification = classify_argv_with_runners(program, args, runners);
    if matches!(&classification, ValidationClassification::Validation { leaves, .. }
        if leaves.iter().any(|leaf| leaf.operation == ValidationOperation::Test && leaf.mode == ValidationExecutionMode::Listing))
        && (pytest_args(&binary, args).is_some() || binary == "dotnet")
    {
        // Test collection and discovery can load project code. Help/version
        // are handled separately above and don't load the test inventory.
        return Policy::Checks;
    }
    if let Some(policy) = policy_test_or_check(&classification) {
        return policy;
    }
    if matches!(&classification, ValidationClassification::Validation { .. }) {
        return if benchmark_only(&classification) { Policy::Benchmark } else { Policy::Restricted };
    }
    if matches!(binary.as_str(), "npm" | "pnpm" | "yarn" | "bun" | "go" | "dotnet" | "make" | "ninja" | "msbuild" | "cmake")
        && is_build_or_discovery(program, args)
    {
        return Policy::Restricted;
    }
    if matches!(binary.as_str(), "python" | "py" | "vitest" | "jest" | "go" | "dotnet" | "npm" | "pnpm" | "yarn")
        && args.first().is_some_and(|arg| matches!(arg.as_str(), "--help" | "-h" | "--version" | "-V"))
    {
        return Policy::ReadOnly;
    }
    if is_python_launcher(&binary) { Policy::Opaque } else { Policy::Unrelated }
}

fn uv_run_child(mut args: &[String]) -> Option<&[String]> {
    while let Some(arg) = args.first() {
        if arg == "--" { return Some(&args[1..]); }
        if !arg.starts_with('-') { return Some(args); }
        let (flag, inline) = arg.split_once('=').map_or((arg.as_str(), false), |(flag, _)| (flag, true));
        let width = match flag {
            "--directory" | "--project" | "--python" | "-p" | "--with" | "--with-editable"
            | "--with-requirements" | "--env-file" | "--group" | "--extra" => if inline { 1 } else { 2 },
            "--no-sync" | "--locked" | "--frozen" | "--offline" | "--isolated"
            | "--no-project" | "--no-env-file" | "--quiet" | "-q" | "--verbose" | "-v" if !inline => 1,
            _ => return None,
        };
        args = args.get(width..)?;
    }
    None
}

fn policy_start_process(
    args: &[String],
    depth: usize,
    leaves: &mut Vec<Vec<String>>,
) -> ValidationPolicyClassification {
    use ValidationPolicyClassification as Policy;
    let mut program = None;
    let mut child_args = Vec::new();
    let mut args = args.iter().peekable();
    while let Some(arg) = args.next() {
        match arg.to_ascii_lowercase().as_str() {
            "-filepath" => program = args.next(),
            "-argumentlist" | "-args" => {
                while args.peek().is_some_and(|arg| {
                    !matches!(arg.to_ascii_lowercase().as_str(),
                        "-wait" | "-passthru" | "-nonewwindow" | "-filepath" | "-workingdirectory")
                }) {
                    // The PowerShell AST flattens known literal array elements;
                    // Start-Process also accepts one space-separated string.
                    let Some(words) = args.next().and_then(|arg| split_deterministic_script(arg)
                        .filter(|(parts, _)| parts.len() == 1)
                        .and_then(|_| shlex::split(arg))) else { return Policy::Opaque; };
                    child_args.extend(words);
                }
            }
            "-wait" | "-passthru" | "-nonewwindow" => (),
            "-workingdirectory" => { let _ = args.next(); }
            word if !word.starts_with('-') && program.is_none() => program = Some(arg),
            _ => return Policy::Opaque,
        }
    }
    let policy = program.map_or(Policy::Opaque, |program| {
        policy_argv(program, &child_args, &[], depth + 1, leaves)
    });
    policy.refusal_only()
}

fn powershell_writes_test_source(args: &[String]) -> bool {
    let option = |name: &str| args.iter().position(|arg| arg.eq_ignore_ascii_case(name))
        .and_then(|index| args.get(index + 1));
    let path = option("-path").or_else(|| option("-literalpath")).or_else(|| {
        args.first().filter(|arg| !arg.starts_with('-'))
    });
    let source = option("-value").or_else(|| match args {
        [path, source] if !path.starts_with('-') => Some(source),
        _ => None,
    });
    path.zip(source).is_some_and(|(path, source)| source_declares_test(path, source))
}

fn policy_repository_script(script: &str, args: &[String], runners: &[RepositoryRunner], depth: usize, leaves: &mut Vec<Vec<String>>,
) -> Option<ValidationPolicyClassification> {
    use ValidationPolicyClassification as Policy;
    let script = script.replace('\\', "/");
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Script {
        TestRunner,
        BuildStatus,
        Maintenance,
    }
    if script.ends_with("scripts/maintenance/format.py") {
        return Some(if args.iter().any(|arg| arg == "--check") { Policy::Checks } else { Policy::Tooling });
    }
    let (kind, canonical_path) = [
        (Script::TestRunner, "scripts/build/rust_test_runner.py"),
        (Script::BuildStatus, "scripts/build/rust_build_status.py"),
        (Script::Maintenance, "scripts/maintenance/root_maintenance.py"),
    ]
    .into_iter()
    .find(|(_, path)| script.ends_with(*path))?;
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        if matches!(arg.as_str(), "--help" | "-h") { return Some(Policy::ReadOnly); }
        if !arg.starts_with('-') { break; }
        let flag = arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag);
        if !matches!(flag, "--manifest" | "--target-dir" | "--admission-timeout-seconds" | "--cargo-profile") { return Some(Policy::Opaque); }
        index += if arg.contains('=') { 1 } else { 2 };
    }
    let command = args.get(index)?.as_str();
    if kind == Script::BuildStatus && command == "run-lane" {
        let tail = &args[index + 1..];
        let child = match rust_build_status_run_lane_command(tail) {
            Ok(child) => child,
            Err(policy) => return Some(policy),
        };
        let Some((program, child_args)) = child.split_first() else { return Some(Policy::Opaque); };
        let policy = policy_argv(program, child_args, runners, depth + 1, leaves);
        if tail[..tail.len() - child.len()].last().is_none_or(|arg| arg != "--") {
            // argparse also accepts a positional child without the declared
            // `--` transport. Recover refusals without granting lane authority.
            return Some(policy.refusal_only());
        }
        let invocation = std::iter::once(script).chain(args.iter().cloned()).collect::<Vec<_>>();
        let owned_lane = runners.iter().any(|runner| runner.matches_rust_run_lane("python", &invocation));
        return Some(policy.through_lane(owned_lane));
    }
    if args.get(index + 1).is_some_and(|arg| matches!(arg.as_str(), "--help" | "-h")) {
        return Some(Policy::ReadOnly);
    }
    leaves.push(std::iter::once(canonical_path.to_owned()).chain(args.iter().cloned()).collect(),
    );
    Some(match (kind, command) {
        (Script::TestRunner, "plan" | "plan-batch" | "list-targets" | "gates-for" | "required-for")
        | (Script::BuildStatus, "lanes" | "doctor" | "disk") => Policy::ReadOnly,
        (Script::TestRunner, "run-target" | "run-gate" | "rerun-inventory" | "check-gates")
        | (Script::Maintenance, "test-python") => {
            Policy::Tests
        }
        (Script::TestRunner, "check-manifest") | (Script::Maintenance, "lint-python" | "audit-scripts") => Policy::Checks,
        _ => Policy::Opaque,
    })
}

// Match the run-lane argparse options only up to its REMAINDER boundary;
// neither help nor separators forwarded to the child belong to the wrapper.
pub(super) fn rust_build_status_run_lane_command(
    args: &[String],
) -> Result<&[String], ValidationPolicyClassification> {
    use ValidationPolicyClassification as Policy;
    let value_options = [
        "--lane", "--repo-root", "--lanes-root", "--warm-wait-seconds", "--max-active-lanes",
        "--timing-json", "--lock-timeout-seconds", "--source-mirror", "--freeze-bundle",
        "--record-link-crate",
    ];
    let switch_options = [
        "-h", "--help", "--materialize-internal-file-links", "--allow-cold-overflow",
        "--no-cold-overflow", "--observe-units", "--rebuild",
    ];
    let options = value_options.iter().map(|&name| (name, true))
        .chain(switch_options.iter().map(|&name| (name, false)));
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        if arg == "--" { return Ok(&args[index + 1..]); }
        if !arg.starts_with('-') || arg == "-" { return Ok(&args[index..]); }
        let (flag, inline) = arg.split_once('=').map_or((arg.as_str(), None), |(flag, value)| {
            (flag, Some(value))
        });
        // argparse accepts an exact long option or an unambiguous abbreviation.
        let exact = options.clone().find(|(name, _)| *name == flag);
        let mut prefixes = options.clone().filter(|(name, _)| flag.starts_with("--") && name.starts_with(flag));
        let Some((name, takes_value)) = exact.or_else(|| {
            let found = prefixes.next()?;
            prefixes.next().is_none().then_some(found)
        }) else { return Err(Policy::Opaque); };
        if !takes_value {
            if inline.is_some() { return Err(Policy::Opaque); }
            if matches!(name, "-h" | "--help") { return Err(Policy::ReadOnly); }
        } else if inline.is_none() {
            index += 1;
            if args.get(index).is_none_or(|value| {
                value.starts_with('-') && value != "-" && value.parse::<f64>().is_err()
            }) {
                return Err(Policy::Opaque);
            }
        }
        index += 1;
    }
    Ok(&[])
}
