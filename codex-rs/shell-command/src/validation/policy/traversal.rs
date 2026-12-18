//! Recursive launch analysis. Wrappers share the depth budget and the selected leaf list.

use super::ValidationPolicyClassification;
use super::combine_policy_classifications;
use super::source_declares_test;
use super::tools::benchmark_only;
use super::tools::literal_package_selector;
use super::tools::policy_cargo;
use super::tools::policy_kda;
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
use crate::validation::arguments::just_option_value_count;
use crate::validation::arguments::node_command_index;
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
use crate::validation::is_python_launcher;
use crate::validation::just_lane_child;
use crate::validation::normalized_program_name;
use crate::validation::operations::execution_mode;
use crate::validation::python_module;
use crate::validation::python_script_index;
use crate::validation::shell::executing_posix_shell_script;
use crate::validation::shell::grouped_command_body;
use crate::validation::shell::is_shell_assignment;
use crate::validation::shell::split_deterministic_script;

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
    if matches!(binary.as_str(), "env" | "command" | "time" | "exec" | "rustup") {
        return match decode_execution_wrapper(&binary, args) {
            ExecutionWrapper::Child(index) => {
                policy_argv(&args[index], &args[index + 1..], runners, depth + 1, leaves)
            }
            ExecutionWrapper::NonExecution => Policy::ReadOnly,
            ExecutionWrapper::Opaque => Policy::Opaque,
        };
    }
    if matches!(binary.as_str(), "bash" | "sh" | "zsh") {
        return executing_posix_shell_script(args).map_or(Policy::Opaque, |script| {
            policy_script(script, runners, false, depth + 1, leaves)
        });
    }
    if matches!(binary.as_str(), "pwsh" | "powershell") {
        let command = std::iter::once(program.to_owned()).chain(args.iter().cloned()).collect::<Vec<_>>();
        return crate::powershell::extract_powershell_command(&command).map_or(Policy::Opaque, |(_, script)| {
            policy_script(script, runners, true, depth + 1, leaves)
        });
    }
    if binary == "cmd" {
        let mut index = 0;
        while let Some(arg) = args.get(index) {
            if arg.eq_ignore_ascii_case("/c") || arg.eq_ignore_ascii_case("/k") {
                return policy_cmd_script(&args[index + 1..].join(" "), runners, depth + 1, leaves);
            }
            if !["/d", "/s", "/q", "/a", "/u", "/e:on", "/e:off", "/v:on", "/v:off",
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
        let policy = policy_script(script, &[], true, depth + 1, leaves);
        return if policy.full_dot_five_refusal().is_some() { policy } else { Policy::Opaque };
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
    if matches!(binary.as_str(), "npm" | "pnpm" | "yarn")
        && let Some(index) = node_command_index(&binary, args)
        && args[index] == "exec"
    {
        return match node_exec_child(&binary, &args[index + 1..]) {
            Some(NodeExecChild::Command(program, args)) => {
                policy_argv(program, args, &[], depth + 1, leaves)
            }
            Some(NodeExecChild::Shell(script)) => {
                policy_script(script, &[], false, depth + 1, leaves)
            }
            None => Policy::Opaque,
        };
    }
    if binary == "uv" && args.first().is_some_and(|arg| arg == "run") {
        return args.get(1).filter(|arg| !arg.starts_with('-')).map_or(Policy::Opaque, |program| {
            policy_argv(program, &args[2..], runners, depth + 1, leaves)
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
    if let Some(runner) = runners.iter().find(|runner| runner.matches(program, args)) {
        if let Some(separator) = &runner.passthrough_after
            && let Some((program, args)) = args.iter().position(|arg| arg == separator).and_then(|index| args[index + 1..].split_first())
        {
            return policy_argv(program, args, runners, depth + 1, leaves);
        }
        if let Some(skip) = runner.passthrough_args
            && let Some((program, args)) = args.get(skip..).and_then(|args| args.split_first())
        {
            return policy_argv(program, args, runners, depth + 1, leaves);
        }
    }
    let mut canonical_args = args.to_vec();
    if binary == "cargo" && let Ok(Some(index)) = cargo_subcommand_index(args) {
        canonical_args[index] = match args[index].as_str() {
            "c" => "check", "t" => "test", "b" => "build", "r" => "run", other => other,
        }.to_owned();
    }
    leaves.push(std::iter::once(binary.clone()).chain(canonical_args).collect(),
    );
    if binary == "cargo" {
        return policy_cargo(args);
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
                        .filter(|(parts, compound)| !compound && parts.len() == 1)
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
    // This transport can alter execution settings. Only propagate refusals.
    if policy.full_dot_five_refusal().is_some() { policy } else { Policy::Opaque }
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

fn policy_just(args: &[String], runners: &[RepositoryRunner], depth: usize, leaves: &mut Vec<Vec<String>>,
) -> ValidationPolicyClassification {
    use ValidationPolicyClassification as Policy;
    if depth > MAX_WRAPPER_DEPTH { return Policy::Opaque; }
    // Reuse the manifest's constrained numeric --set grammar; arbitrary
    // overrides must not gain compile eligibility through a known recipe.
    let owner = runners.iter().find(|runner| runner.matches("just", args));
    let args = owner.and_then(|runner| runner.normalized_args("just", args)).unwrap_or(args);
    let mut index = 0;
    let mut changed_owner = false;
    while let Some(arg) = args.get(index) {
        if arg == "--command" || arg == "-c" {
            // Just can select a different recipe cwd even without a flag.
            // Keep visible child restrictions, but not the launcher's owner.
            return args[index + 1..].split_first().map_or(Policy::Opaque, |(program, args)| {
                policy_argv(program, args, &[], depth + 1, leaves)
            });
        }
        if arg == "--shell-command" {
            return policy_script(&args[index + 1..].join(" "), &[], false, depth + 1, leaves);
        }
        if matches!(arg.as_str(), "--help" | "-h" | "--version" | "-V" | "--list" | "-l" | "--summary" | "--show" | "-s" | "--dump" | "--usage" | "--groups" | "--variables" | "--dry-run" | "-n") {
            return Policy::ReadOnly;
        }
        if !arg.starts_with('-') && !is_shell_assignment(arg) { break; }
        let flag = arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag);
        changed_owner |= is_shell_assignment(arg) || matches!(flag, "--set" | "--justfile" | "--file" | "-f" | "--working-directory" | "--directory" | "-d" | "--shell" | "--shell-arg" | "--dotenv-path" | "--dotenv-command");
        let count = if arg.contains('=') { 0 } else { just_option_value_count(arg) };
        index += 1 + count;
    }
    let tail = args.get(index..).unwrap_or_default();
    let Some(recipe) = tail.first() else { return Policy::Opaque; };
    // An owner-changing option forfeits lane privileges, not inspection of the
    // visible child: its tests and checks still propagate.
    if let Some(child) = just_lane_child(tail) && let Some((program, args)) = child.split_first() {
        let policy = policy_argv(program, args, runners, depth + 1, leaves);
        let owned_lane = !changed_owner && owner.is_some_and(|runner| {
                runner.admission_runner.as_deref() == Some("rust_build_status")
                && runner.passthrough_args == Some(2)
            });
        // The visible child may restrict a foreign recipe, but cannot prove
        // that this recipe delegates only to that compiler/tooling workload.
        return if !owned_lane && matches!(policy, Policy::TargetedCompilation | Policy::Tooling | Policy::Benchmark | Policy::ReadOnly) {
            Policy::Restricted
        } else { policy };
    }
    if !changed_owner && recipe == "check-lane"
        && owner.is_some_and(|runner| {
            runner.admission_runner.as_deref() == Some("rust_build_status")
            && runner.operations.contains(&ValidationOperation::Check)
        })
        && tail.get(1).is_some_and(|package| literal_package_selector(package)) {
        let child = [vec!["check".to_owned(), "-p".to_owned(), tail[1].clone()], tail[2..].to_vec(),
        ].concat();
        return policy_argv("cargo", &child, runners, depth + 1, leaves);
    }
    if !changed_owner && matches!(recipe.as_str(), "clippy" | "clippy-lane" | "cargo-shear" | "lint-rust") {
        leaves.push(std::iter::once("just".to_owned()).chain(tail.iter().cloned()).collect(),
        );
        return policy_lint(&tail[1..]);
    }
    if (matches!(recipe.as_str(), "fmt" | "fmt-full") && tail[1..].iter().any(|arg| arg == "--check"))
        || matches!(recipe.as_str(), "fmt-check" | "fmt-check-fast" | "generate-config-proto-check"
        | "generate-exec-server-relay-proto-check" | "protos-check" | "sdk-python-check"
        | "codex-cli-wrapper-check" | "check-config-schema" | "argument-comment-lint")
    {
        leaves.push(std::iter::once("just".to_owned()).chain(tail.iter().cloned()).collect());
        return Policy::Checks;
    }
    if !changed_owner && matches!(recipe.as_str(), "core-test-plan" | "core-test-list") {
        let arity = if recipe == "core-test-plan" { 2 } else { 1 };
        if tail.len() > arity {
            return combine_policy_classifications([
                policy_just(&tail[..arity], runners, depth + 1, leaves),
                policy_just(&tail[arity..], runners, depth + 1, leaves),
            ]);
        }
    }
    if !changed_owner && matches!(recipe.as_str(), "core-test-plan" | "core-test-list" | "core-test-gates-for") {
        return Policy::ReadOnly;
    }
    let classification = classify_argv_with_runners("just", args, runners);
    if let Some(policy) = policy_test_or_check(&classification) {
        leaves.push(std::iter::once("just".to_owned()).chain(tail.iter().cloned()).collect(),
        );
        return policy;
    }
    if matches!(recipe.as_str(),
        "test" | "test-fast" | "test-fast-nosccache" | "test-timings"
        | "test-lane" | "test-lane-main" | "test-lane-fast" | "test-lane-package"
        | "_test-lane-local-reserved" | "_test-lane-fast-reserved" | "_test-lane-package-reserved"
        | "core-test" | "core-test-fast" | "core-gate" | "hooks-schema-check")
        && matches!(execution_mode("just", &tail[1..], ValidationOperation::Test), ValidationExecutionMode::Execution | ValidationExecutionMode::Unknown)
    {
        leaves.push(std::iter::once("just".to_owned()).chain(tail.iter().cloned()).collect(),
        );
        return Policy::Tests;
    }
    if matches!(recipe.as_str(), "core-gate" | "check-lane" | "release-lane" | "build" | "test-compile")
        || matches!(&classification, ValidationClassification::Validation { .. })
    {
        leaves.push(std::iter::once("just".to_owned()).chain(tail.iter().cloned()).collect(),
        );
        return if !changed_owner && benchmark_only(&classification) { Policy::Benchmark } else { Policy::Restricted };
    }
    Policy::Opaque
}

fn policy_repository_script(script: &str, args: &[String], runners: &[RepositoryRunner], depth: usize, leaves: &mut Vec<Vec<String>>,
) -> Option<ValidationPolicyClassification> {
    use ValidationPolicyClassification as Policy;
    let script = script.replace('\\', "/");
    let kind = if script.ends_with("scripts/build/rust_test_runner.py") { 0 }
        else if script.ends_with("scripts/build/rust_build_status.py") { 1 }
        else if script.ends_with("scripts/maintenance/root_maintenance.py") { 2 }
        else if script.ends_with("scripts/maintenance/format.py") {
            return Some(if args.iter().any(|arg| arg == "--check") { Policy::Checks } else { Policy::Tooling });
        } else { return None; };
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        if matches!(arg.as_str(), "--help" | "-h") { return Some(Policy::ReadOnly); }
        if !arg.starts_with('-') { break; }
        let flag = arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag);
        if !matches!(flag, "--manifest" | "--target-dir" | "--admission-timeout-seconds" | "--cargo-profile") { return Some(Policy::Opaque); }
        index += if arg.contains('=') { 1 } else { 2 };
    }
    let command = args.get(index)?.as_str();
    if kind == 1 && command == "run-lane" {
        let policy = args.iter().position(|arg| arg == "--")
            .and_then(|index| args[index + 1..].split_first())
            .map_or(Policy::Opaque, |(program, args)| {
                policy_argv(program, args, runners, depth + 1, leaves)
            });
        let invocation = std::iter::once(script).chain(args.iter().cloned()).collect::<Vec<_>>();
        let owned_lane = runners.iter().any(|runner| {
                runner.admission_runner.as_deref() == Some("rust_build_status")
                    && runner.passthrough_after.as_deref() == Some("--")
                    && runner.matches("python", &invocation)
            });
        // A script wrapper must never erase a test or full-test-suite child.
        return Some(if !owned_lane && matches!(policy, Policy::TargetedCompilation | Policy::Tooling | Policy::Benchmark | Policy::ReadOnly) {
            Policy::Restricted
        } else { policy },
        );
    }
    let script = match kind {
        0 => "scripts/build/rust_test_runner.py",
        1 => "scripts/build/rust_build_status.py",
        _ => "scripts/maintenance/root_maintenance.py",
    };
    if args.get(index + 1).is_some_and(|arg| matches!(arg.as_str(), "--help" | "-h")) {
        return Some(Policy::ReadOnly);
    }
    leaves.push(std::iter::once(script.to_owned()).chain(args.iter().cloned()).collect(),
    );
    Some(match (kind, command) {
        (0, "plan" | "plan-batch" | "list-targets" | "gates-for" | "required-for") | (1, "lanes" | "doctor" | "disk") => Policy::ReadOnly,
        (0, "run-target" | "run-gate" | "rerun-inventory" | "check-gates") | (2, "test-python") => {
            Policy::Tests
        }
        (0, "check-manifest") | (2, "lint-python" | "audit-scripts") => Policy::Checks,
        _ => Policy::Opaque,
    })
}

/// Decode a literal CMD sequence. Partially resolved commands can establish
/// refusals only: redirection, groups and expansion are not launch authority.
pub(super) fn policy_cmd_script(
    script: &str,
    runners: &[RepositoryRunner],
    depth: usize,
    leaves: &mut Vec<Vec<String>>,
) -> ValidationPolicyClassification {
    use ValidationPolicyClassification as Policy;
    let script = script.trim();
    let script = if script.starts_with('"') && script.ends_with('"') && script.matches('"').count() == 2 {
        &script[1..script.len() - 1]
    } else {
        script
    };
    let mut partial = false;
    let mut quoted = false;
    let mut skip_arguments = false;
    let mut word = String::new();
    let mut argv = Vec::new();
    let mut commands = Vec::new();
    let mut chars = script.chars();
    while let Some(character) = chars.next() {
        if character == '"' {
            quoted = !quoted;
            continue;
        }
        if !quoted && character == '^' {
            partial = true;
            if let Some(escaped) = chars.next() && !skip_arguments { word.push(escaped); }
            continue;
        }
        if matches!(character, '%' | '!') {
            partial = true;
            word.clear();
            skip_arguments = true;
        } else if !quoted && matches!(character, '&' | '|' | '(' | ')' | '\r' | '\n') {
            partial |= matches!(character, '(' | ')');
            if !word.is_empty() { argv.push(std::mem::take(&mut word)); }
            if !argv.is_empty() { commands.push(std::mem::take(&mut argv)); }
            skip_arguments = false;
        } else if !skip_arguments {
            if !quoted && character.is_whitespace() {
                if !word.is_empty() { argv.push(std::mem::take(&mut word)); }
            } else if !quoted && matches!(character, '<' | '>') {
                partial = true;
                // A trailing fd selector belongs to redirection, not argv.
                if !word.is_empty() && !word.bytes().all(|byte| byte.is_ascii_digit()) {
                    argv.push(std::mem::take(&mut word));
                }
                word.clear();
                skip_arguments = true;
            } else {
                word.push(character);
            }
        }
    }
    partial |= quoted;
    if !word.is_empty() && !quoted { argv.push(word); }
    if !argv.is_empty() { commands.push(argv); }
    let policy = combine_policy_classifications(commands.iter().filter_map(|argv| {
        let (program, args) = argv.split_first()?;
        let program = program.trim_start_matches('@');
        if program.eq_ignore_ascii_case("if") {
            let mut condition = args;
            for optional in ["/i", "not"] {
                if condition.first().is_some_and(|arg| arg.eq_ignore_ascii_case(optional)) {
                    condition = &condition[1..];
                }
            }
            let [operator, ..] = condition else { return Some(Policy::Opaque); };
            let skip = if operator.contains("==") { 1 }
                else if ["exist", "defined", "errorlevel", "cmdextversion"]
                    .iter().any(|value| operator.eq_ignore_ascii_case(value)) { 2 }
                else { return Some(Policy::Opaque); };
            return Some(condition.get(skip..).and_then(|tail| tail.split_first()).map_or(
                Policy::Opaque, |(program, args)| {
                    let policy = policy_argv(program, args, &[], depth + 1, leaves);
                    if policy.full_dot_five_refusal().is_some() { policy } else { Policy::Opaque }
                }));
        }
        if program.eq_ignore_ascii_case("for") { return Some(Policy::Opaque); }
        if program.eq_ignore_ascii_case("call") {
            return Some(args.split_first().map_or(Policy::Opaque, |(program, args)| {
                policy_argv(program, args, &[], depth + 1, leaves)
            }));
        }
        Some(policy_argv(program, args, if partial { &[] } else { runners }, depth + 1, leaves))
    }));
    if partial && policy.full_dot_five_refusal().is_none() { Policy::Opaque } else { policy }
}

/// This is not a Python evaluator. Only literal subprocess calls and their
/// literal import aliases are decoded; computed arguments remain opaque.
fn policy_python_code(
    code: &str,
    runners: &[RepositoryRunner],
    depth: usize,
    leaves: &mut Vec<Vec<String>>,
) -> ValidationPolicyClassification {
    use ValidationPolicyClassification as Policy;
    let Some((statements, _)) = split_deterministic_script(code) else {
        return Policy::Opaque;
    };
    let identifier = |name: &str| {
        !name.is_empty()
            && name.chars().enumerate().all(|(index, character)| {
                character == '_'
                    || character.is_ascii_alphanumeric()
                        && (index > 0 || !character.is_ascii_digit())
            })
    };
    let functions = ["run", "call", "check_call", "check_output", "Popen"];
    let mut module_aliases = vec!["subprocess"];
    let mut function_aliases = Vec::new();
    let mut test_modules = Vec::new();
    let mut test_functions = Vec::new();
    let mut has_pathlib_path = false;
    let mut policies = Vec::new();
    for statement in statements {
        let statement = statement.trim();
        if statement.is_empty()
            || matches!(statement, "import subprocess" | "import sys" | "import subprocess, sys" | "import sys, subprocess")
        {
            continue;
        }
        if let Some(import) = statement.strip_prefix("import ") {
            let (module, alias) = import.split_once(" as ").unwrap_or((import, import));
            if matches!(module, "pytest" | "unittest") && identifier(alias) {
                test_modules.push(alias);
                continue;
            }
        }
        if let Some(import) = statement.strip_prefix("from pytest import main")
            .or_else(|| statement.strip_prefix("from unittest import main"))
        {
            let alias = if import.is_empty() { "main" } else { import.strip_prefix(" as ").unwrap_or_default() };
            if identifier(alias) {
                test_functions.push(alias);
                continue;
            }
        }
        if statement == "from pathlib import Path" {
            has_pathlib_path = true;
            continue;
        }
        if let Some(alias) = statement.strip_prefix("import subprocess as ").filter(|alias| identifier(alias)) {
            module_aliases.push(alias);
            continue;
        }
        if let Some(imports) = statement.strip_prefix("from subprocess import ") {
            for import in imports.split(',').map(str::trim) {
                let (function, alias) = import.split_once(" as ").unwrap_or((import, import));
                if functions.contains(&function) && identifier(alias) {
                    function_aliases.push(alias);
                } else {
                    policies.push(Policy::Opaque);
                }
            }
            continue;
        }
        let statement = statement
            .strip_prefix("sys.exit(")
            .or_else(|| statement.strip_prefix("raise SystemExit("))
            .and_then(|body| body.strip_suffix(')'))
            .unwrap_or(statement);
        let statement = statement
            .split_once('=')
            .filter(|(name, _)| identifier(name.trim()))
            .map_or(statement, |(_, body)| body.trim());
        let Some((callee, body)) = statement.split_once('(') else {
            policies.push(Policy::Opaque);
            continue;
        };
        if body.ends_with(')') && (test_functions.contains(&callee)
            || callee.strip_suffix(".main").is_some_and(|module| test_modules.contains(&module)))
        {
            policies.push(Policy::Tests);
            continue;
        }
        if has_pathlib_path && callee == "Path"
            && let Some((path, tail)) = python_literal_string(body)
            && let Some((source, end)) = tail.trim_start().strip_prefix(").write_text(").and_then(python_literal_string)
            && (end.trim() == ")" || end.trim_start().starts_with(", encoding="))
            && source_declares_test(&path, &source)
        {
            policies.push(Policy::TestCreation);
            continue;
        }
        let supported = function_aliases.contains(&callee)
            || callee.split_once('.').is_some_and(|(module, function)| {
                module_aliases.contains(&module) && functions.contains(&function)
            });
        let Some(body) = body.strip_suffix(')').filter(|_| supported) else {
            policies.push(Policy::Opaque);
            continue;
        };
        let parsed_argv = python_literal_argv(body);
        let parsed_script = if parsed_argv.is_none() {
            python_literal_string(body)
        } else {
            None
        };
        let rest = match (&parsed_argv, &parsed_script) {
            (Some((_, rest)), _) | (_, Some((_, rest))) => *rest,
            _ => {
                policies.push(Policy::Opaque);
                continue;
            }
        };
        // Unknown keyword expressions may execute arbitrary additional work.
        let safe_options = rest.split(',').all(|option| {
            let option = option.trim();
            option.is_empty()
                || matches!(
                    option.replace(' ', "").as_str(),
                    "check=True" | "check=False" | "shell=True" | "shell=False"
                        | "capture_output=True" | "capture_output=False"
                        | "text=True" | "text=False" | "stdout=subprocess.PIPE"
                        | "stderr=subprocess.PIPE" | "stderr=subprocess.STDOUT"
                )
                || option.split_once('=').is_some_and(|(name, value)| {
                    name.trim() == "cwd"
                        && python_literal_string(value)
                            .is_some_and(|(_, rest)| rest.trim().is_empty())
                })
        });
        let shell_list = parsed_argv.is_some() && rest.split(',')
            .any(|option| option.trim().replace(' ', "") == "shell=True");
        let policy = if let Some((argv, _)) = parsed_argv {
            argv.split_first().map_or(Policy::Opaque, |(program, args)| {
                policy_argv(program, args, runners, depth + 1, leaves)
            })
        } else if let Some((script, _)) = parsed_script {
            // Inspect both literal grammars, recording the child only once.
            let mut posix_leaves = Vec::new();
            let mut cmd_leaves = Vec::new();
            let posix = policy_script(&script, runners, false, depth + 1, &mut posix_leaves);
            let cmd = policy_cmd_script(&script, runners, depth + 1, &mut cmd_leaves);
            let policy = combine_policy_classifications([posix, cmd]);
            if policy == posix {
                leaves.extend(posix_leaves);
            } else {
                leaves.extend(cmd_leaves);
            }
            policy
        } else {
            Policy::Opaque
        };
        policies.push(if shell_list && policy.full_dot_five_refusal().is_none() {
            // Windows serializes lists using CRT quoting before COMSPEC /c;
            // shell metacharacters are not inert argv. Do not grant compile-
            // only or readonly authority from that list. Keep visible tests and checks.
            Policy::Restricted
        } else if safe_options || policy == Policy::Restricted || policy.full_dot_five_refusal().is_some() {
            policy
        } else if matches!(policy, Policy::TargetedCompilation | Policy::Benchmark | Policy::Tooling) {
            // Effectful/unknown keyword expressions are not compile/benchmark/tooling-only.
            Policy::Restricted
        } else {
            Policy::Opaque
        },
        );
    }
    combine_policy_classifications(policies)
}

fn python_literal_argv(input: &str) -> Option<(Vec<String>, &str)> {
    let mut input = input.trim_start().strip_prefix('[')?.trim_start();
    let mut argv = Vec::new();
    loop {
        if let Some(rest) = input.strip_prefix(']') { return Some((argv, rest)); }
        let (value, rest) = python_literal_string(input)?;
        argv.push(value);
        input = rest.trim_start();
        if let Some(rest) = input.strip_prefix(',') { input = rest.trim_start(); }
        else { return input.strip_prefix(']').map(|rest| (argv, rest)); }
    }
}

fn python_literal_string(input: &str) -> Option<(String, &str)> {
    let input = input.trim_start();
    let quote = input.chars().next().filter(|quote| matches!(*quote, '\'' | '"'))?;
    let mut value = String::new();
    let mut chars = input.char_indices().skip(1);
    while let Some((index, character)) = chars.next() {
        if character == quote { return Some((value, &input[index + character.len_utf8()..])); }
        if character == '\\' {
            let (_, escaped) = chars.next()?;
            value.push(match escaped { '\\' | '\'' | '"' => escaped, 'n' => '\n', 'r' => '\r', 't' => '\t', _ => return None,
            });
        } else { value.push(character); }
    }
    None
}
