//! Launch admission and duplicate selection share one traversal of the command.
//! Reuse the parent recognizers without treating admission as execution evidence.

mod tools;
mod traversal;

use super::ExecutionWrapper;
use super::MAX_WRAPPER_DEPTH;
use super::RepositoryRunner;
use super::arguments::cargo_uses_caller_cwd;
use super::arguments::just_option_value_count;
use super::arguments::node_exec_arguments;
use super::arguments::python_inline_code;
use super::decode_execution_wrapper;
use super::is_execution_wrapper;
use super::is_python_launcher;
use super::just_lane_child;
use super::normalized_program_name;
use super::python_script_index;
use super::shell::executing_posix_shell_script;
use super::shell::grouped_command_body;
use super::shell::is_shell_assignment;
use super::shell::split_deterministic_script;
use tools::literal_package_selector;
use traversal::cmd_script_body;
use traversal::policy_argv;
use traversal::policy_cmd_script;
use traversal::policy_script;

/// Launch admission, not receipt evidence. Opaque work is intentionally distinct
/// from recognized validation so callers need not reserve unrelated scripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidationPolicyClassification {
    Unrelated,
    ReadOnly,
    TargetedCompilation,
    Benchmark,
    /// Other tooling operations; this is admission classification, not receipt proof.
    Tooling,
    /// Test execution and full-suite runners, in any language.
    Tests,
    /// A recognized command writes test-framework source.
    TestCreation,
    /// Non-compilation checks, including diagnostic-only lint/format/schema checks.
    Checks,
    Restricted,
    Opaque,
}

impl ValidationPolicyClassification {
    pub const TEST_CREATION_REFUSAL: &str = "Full .5 prohibits creating test-framework code.";

    pub fn is_validation(self) -> bool {
        matches!(self, Self::TargetedCompilation | Self::Benchmark | Self::Tooling | Self::Tests | Self::TestCreation | Self::Checks | Self::Restricted)
    }

    /// Launch admission only. Neither an allowed classification nor opaque
    /// work is evidence of verification or a substitute for permissions.
    pub fn full_dot_five_refusal(self) -> Option<&'static str> {
        match self {
            Self::Tests => Some("Full .5 prohibits test execution, including test workflows and wrappers."),
            Self::TestCreation => Some(Self::TEST_CREATION_REFUSAL),
            _ => None,
        }
    }

    // An opaque transport can reveal a prohibited child, not prove what ran.
    fn refusal_only(self) -> Self {
        if self.full_dot_five_refusal().is_some() { self } else { Self::Opaque }
    }

    // A visible child cannot prove that a foreign lane delegates only to
    // that workload. Tests and checks still propagate through the wrapper.
    fn through_lane(self, owned: bool) -> Self {
        match self {
            Self::TargetedCompilation | Self::Tooling | Self::Benchmark | Self::ReadOnly
                if !owned => Self::Restricted,
            _ => self,
        }
    }
}

fn combine_policy_classifications(
    classifications: impl IntoIterator<Item = ValidationPolicyClassification>,
) -> ValidationPolicyClassification {
    use ValidationPolicyClassification as Policy;
    classifications.into_iter().reduce(|left, right| {
        // A test or check leaf decides the launch even beside opaque, benchmark
        // or tooling leaves, so it never takes the compile-only path.
        for decisive in [Policy::Tests, Policy::TestCreation, Policy::Checks] {
            if left == decisive || right == decisive { return decisive; }
        }
        // A mixed launch is not compile-only, nor does it inherit a
        // benchmark/tooling classification from just one visible child.
        let eligible = |policy| matches!(policy, Policy::TargetedCompilation | Policy::Benchmark | Policy::Tooling);
        let unclassified = |policy| matches!(policy, Policy::Opaque | Policy::Unrelated);
        if (eligible(left) && unclassified(right)) || (eligible(right) && unclassified(left))
        {
            return Policy::Restricted;
        }
        // A read-only sibling must not erase unclassified work, even when
        // this result is merged again by an enclosing script or runner.
        for candidate in [
            Policy::Restricted, Policy::Benchmark, Policy::Tooling, Policy::TargetedCompilation,
            Policy::Opaque, Policy::Unrelated, Policy::ReadOnly,
        ] {
            if left == candidate || right == candidate {
                return candidate;
            }
        }
        Policy::Unrelated
    }).unwrap_or(Policy::Unrelated)
}

/// Policy and duplicate-selection analysis deliberately share one traversal.
pub fn analyze_validation_policy_argv_with_runners(
    program: &str,
    args: &[String],
    runners: &[RepositoryRunner],
) -> (ValidationPolicyClassification, String) {
    analyze_validation_policy_argv_with_runner_lookup(program, args, || runners)
}

pub fn analyze_validation_policy_argv_with_runner_lookup<R: AsRef<[RepositoryRunner]>>(
    program: &str,
    args: &[String],
    load_runners: impl FnOnce() -> R,
) -> (ValidationPolicyClassification, String) {
    let mut leaves = Vec::new();
    let runners = validation_cwd_is_unambiguous(program, args, /*allow_lane_sequence*/ true)
        .then(load_runners);
    let runners = runners.as_ref().map(AsRef::as_ref).unwrap_or_default();
    let policy = policy_argv(program, args, runners, 0, &mut leaves);
    (policy, policy_selection(leaves, program, args))
}


/// Whether the caller's cwd also names a selected validation child's cwd.
/// Unlike policy leaves, this must not discard sibling shell commands: `cd`
/// and Set-Location are not validation, but change a later test's resources.
pub fn validation_resource_cwd_is_unambiguous(program: &str, args: &[String]) -> bool {
    validation_cwd_is_unambiguous(program, args, /*allow_lane_sequence*/ false)
}

fn validation_cwd_is_unambiguous(
    program: &str,
    args: &[String],
    allow_lane_sequence: bool,
) -> bool {
    fn script(
        body: &str,
        powershell: Option<&str>,
        depth: usize,
        allow_lane_sequence: bool,
    ) -> bool {
        if depth > MAX_WRAPPER_DEPTH {
            return false;
        }
        let commands = if powershell.is_some() {
            let wrapper = [
                crate::PowershellAnalysisScope::selected_executable(), "-Command".to_owned(), body.to_owned(),
            ];
            crate::powershell::parse_powershell_command_into_plain_commands(&wrapper)
                .map(|commands| (commands, Vec::new()))
        } else {
            crate::bash::try_parse_shell(body).and_then(|tree| {
                crate::bash::try_parse_word_only_commands_with_operators(&tree, body)
            })
        };
        let Some((commands, operators)) = commands else {
            return powershell.is_none() && grouped_command_body(body.trim())
                .is_some_and(|body| script(body, None, depth + 1, allow_lane_sequence));
        };
        if let [command] = commands.as_slice() {
            return command.split_first().is_some_and(|(program, args)| {
                argv(program, args, depth + 1, allow_lane_sequence)
            });
        }

        // This exception supplies runner context only. Do not change the
        // singleton contracts for resource locks, compilation input custody,
        // or receipt authentication.
        if !allow_lane_sequence
            || commands.is_empty()
            || !commands.iter().all(|command| is_cwd_stable_lane_command(command))
        {
            return false;
        }
        let Some(executable) = powershell else {
            return operators.iter().all(|operator| operator == "&&");
        };
        let Some((parts, success_chain)) = split_deterministic_script(body) else {
            return false;
        };
        if !success_chain || parts.len() != commands.len() {
            return false;
        }
        parts.into_iter().zip(&commands).all(|(part, command)| {
            // The full PowerShell AST can also lower known bindings. Require
            // each segment to agree with a singleton literal argv proof from
            // the requested shell (not an unrelated modern parser host).
            crate::command_safety::try_parse_powershell_ast_analysis(executable, part)
                .and_then(|analysis| analysis.inspection_argv)
                .is_some_and(|literal| literal.as_slice() == command.as_slice())
        })
    }

    fn argv(program: &str, args: &[String], depth: usize, allow_lane_sequence: bool) -> bool {
        if depth > MAX_WRAPPER_DEPTH { return false; }
        let binary = normalized_program_name(program);
        if is_execution_wrapper(&binary) {
            return match decode_execution_wrapper(&binary, args) {
                ExecutionWrapper::Child(index) => {
                    let changes_cwd = binary == "env" && args[..index].iter().any(|arg| {
                            matches!(arg.as_str(), "-C" | "--chdir")
                            || arg.starts_with("--chdir=")
                            || (arg.starts_with("-C") && arg.len() > 2)
                        });
                    !changes_cwd && argv(&args[index], &args[index + 1..], depth + 1, allow_lane_sequence)
                }
                ExecutionWrapper::NonExecution => true,
                ExecutionWrapper::Opaque => false,
            };
        }
        if matches!(binary.as_str(), "bash" | "sh" | "zsh") {
            return executing_posix_shell_script(args)
                .is_some_and(|body| script(body, None, depth + 1, allow_lane_sequence));
        }
        if matches!(binary.as_str(), "pwsh" | "powershell") {
            let wrapper = std::iter::once(program.to_owned()).chain(args.iter().cloned()).collect::<Vec<_>>();
            return crate::powershell::extract_powershell_command(&wrapper)
                .is_some_and(|(shell, body)| script(body, Some(shell), depth + 1, allow_lane_sequence));
        }
        if binary == "cmd" {
            let Some(index) = args.iter().position(|arg| arg.eq_ignore_ascii_case("/c")
                || arg.eq_ignore_ascii_case("/k")) else { return false; };
            let body = args[index + 1..].join(" ");
            let body = cmd_script_body(&body);
            let mut quoted = false;
            for character in body.chars() {
                if character == '"' { quoted = !quoted; }
                if !quoted && matches!(character, '&' | '|') { return false; }
            }
            let mut leaves = Vec::new();
            let policy = policy_cmd_script(body, &[], depth + 1, &mut leaves);
            return policy.is_validation() && leaves.len() == 1
                && leaves[0].split_first().is_some_and(|(program, args)| {
                    argv(program, args, depth + 1, allow_lane_sequence)
                });
        }
        if matches!(binary.as_str(), "npx" | "bunx") || node_exec_arguments(&binary, args).is_some() {
            return false;
        }
        if matches!(binary.as_str(), "cargo" | "cargo-real") {
            return cargo_uses_caller_cwd(args);
        }
        if binary == "just" {
            let mut index = 0;
            while let Some(arg) = args.get(index) {
                if matches!(arg.as_str(), "--command" | "-c" | "--shell-command") {
                    // Just selects the working directory of its command.
                    return false;
                }
                if !arg.starts_with('-') && !is_shell_assignment(arg) {
                    break;
                }
                index += 1 + if arg.contains('=') { 0 } else { just_option_value_count(arg) };
            }
            if let Some((program, args)) = args.get(index..)
                .and_then(just_lane_child)
                .and_then(|child| child.split_first())
            {
                return argv(program, args, depth + 1, allow_lane_sequence);
            }
        }
        if is_python_launcher(&binary)
            && let Some((program, args)) = rust_build_status_lane_child(args)
                .and_then(|child| child.split_first())
        {
            return argv(program, args, depth + 1, allow_lane_sequence);
        }
        if binary == "uv" && args.first().is_some_and(|arg| arg == "run") {
            return args.get(1).filter(|arg| !arg.starts_with('-'))
                .is_some_and(|program| argv(program, &args[2..], depth + 1, allow_lane_sequence));
        }
        // Inline code can call chdir before launching its recognized child.
        !(is_python_launcher(&binary) && python_inline_code(args).is_some())
    }

    argv(program, args, 0, allow_lane_sequence)
}

// Only the native tool and known lane shapes, not arbitrary shell siblings,
// can share repository-runner context across an inline success chain. Trust
// of the selected recipe is still checked against the loaded declaration.
fn is_cwd_stable_lane_command(command: &[String]) -> bool {
    let Some((program, args)) = command.split_first() else {
        return false;
    };
    match program.to_ascii_lowercase().as_str() {
        "cargo" | "cargo.exe" => cargo_uses_caller_cwd(args),
        "just" | "just.exe" => match args.first().map(String::as_str) {
            Some("cargo-lane") => {
                args.get(1).is_some_and(|lane| literal_package_selector(lane))
                    && just_lane_child(args).and_then(|child| child.split_first())
                        .is_some_and(|(program, args)| validation_resource_cwd_is_unambiguous(program, args))
            }
            Some("check-lane" | "clippy-lane") => {
                args.get(1).is_some_and(|lane| literal_package_selector(lane))
            }
            Some("clippy") => true,
            _ => false,
        },
        "python" | "python.exe" | "python3" | "python3.exe" | "py" | "py.exe" => {
            rust_build_status_lane_child(args).and_then(|child| child.split_first())
                .is_some_and(|(program, args)| validation_resource_cwd_is_unambiguous(program, args))
        }
        _ => false,
    }
}

fn rust_build_status_lane_child(args: &[String]) -> Option<&[String]> {
    let index = python_script_index(args)?;
    let script = args[index].replace('\\', "/");
    if !(script == "scripts/build/rust_build_status.py"
        || script.ends_with("/scripts/build/rust_build_status.py"))
        || args.get(index + 1).is_none_or(|arg| arg != "run-lane")
    {
        return None;
    }
    let tail = &args[index + 2..];
    let separator = tail.iter().position(|arg| arg == "--")?;
    Some(&tail[separator + 1..])
}

pub fn analyze_validation_policy_script_with_runners(
    script: &str,
    runners: &[RepositoryRunner],
    powershell: bool,
) -> (ValidationPolicyClassification, String) {
    analyze_validation_policy_script_with_runner_lookup(script, powershell, || runners)
}

pub fn analyze_validation_policy_script_with_runner_lookup<R: AsRef<[RepositoryRunner]>>(
    script: &str,
    powershell: bool,
    load_runners: impl FnOnce() -> R,
) -> (ValidationPolicyClassification, String) {
    let mut leaves = Vec::new();
    // A selected cwd authenticates no owner after an inline cwd change or
    // opaque sibling. Reuse the resource owner's exact cwd boundary.
    let wrapper = ["-Command".to_owned(), script.to_owned()];
    let posix_wrapper = ["-c".to_owned(), script.to_owned()];
    let executable = if powershell {
        crate::PowershellAnalysisScope::selected_executable()
    } else { "sh".to_owned()
    };
    let runners = validation_cwd_is_unambiguous(
        &executable,
        if powershell { &wrapper } else { &posix_wrapper },
        /*allow_lane_sequence*/ true,
    )
    .then(load_runners);
    let runners = runners.as_ref().map(AsRef::as_ref).unwrap_or_default();
    let policy = policy_script(script, runners, powershell, 0, &mut leaves);
    let selection = policy_selection(
        leaves,
        if powershell { "powershell-script" } else { "script" },
        &[script.to_owned()],
    );
    (policy, selection)
}

fn policy_selection(mut leaves: Vec<Vec<String>>, program: &str, args: &[String]) -> String {
    if leaves.is_empty() {
        leaves.push(std::iter::once(program.to_owned()).chain(args.iter().cloned()).collect(),
        );
    }
    serde_json::to_string(&leaves).unwrap_or_default()
}

pub fn source_declares_test(path: &str, source: &str) -> bool {
    let extension = path.rsplit_once('.').map(|(_, extension)| extension.to_ascii_lowercase());
    source.lines().map(str::trim).any(|line| {
        match extension.as_deref() {
            Some("rs") => line.starts_with("#[test]") || line.starts_with("#[tokio::test"),
            Some("py") => line.starts_with("def test_") || line.starts_with("async def test_") || line.starts_with("@pytest."),
            Some("java" | "kt") => line == "@Test" || line.starts_with("@Test("),
            Some("go") => line.starts_with("func Test"),
            Some("js" | "ts" | "jsx" | "tsx" | "mjs" | "cjs") => {
                line.starts_with("test(") || line.starts_with("it(") || line.starts_with("describe(")
            }
            _ => false,
        }
    })
}
