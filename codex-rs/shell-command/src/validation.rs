//! Command recognition and launch policy. Neither proves that a command ran.

mod arguments;
mod observation_wait;
mod operations;
mod policy;
mod powershell;
mod runner;
mod shell;
mod source;
mod static_checks;
mod typescript;

use arguments::NodeExecChild;
pub use arguments::cargo_global_option_takes_value;
pub use arguments::cargo_option;
pub use arguments::cargo_option_args;
use arguments::cargo_subcommand_index;
pub use arguments::is_python_launcher;
use arguments::node_exec_arguments;
use arguments::node_exec_child;
pub use arguments::python_module;
pub use arguments::python_script_index;
use operations::classification_from_operations;
use operations::execution_mode;
use operations::recognize_operations;

pub use policy::ValidationPolicyClassification;
pub use policy::analyze_validation_policy_argv_with_runner_lookup;
pub use policy::analyze_validation_policy_argv_with_runners;
pub use policy::analyze_validation_policy_script_with_runner_lookup;
pub use policy::source_authors_test;
pub use policy::source_declares_test;
pub use policy::validation_resource_cwd_is_unambiguous;
pub use runner::RepositoryRunner;
pub use runner::just_lane_child;
pub use shell::ExecutionWrapper;
pub use shell::decode_execution_wrapper;
use shell::executing_posix_shell_script;
use shell::grouped_command_body;
pub use shell::is_execution_wrapper;
use shell::is_shell_assignment;
use shell::powershell_if_statement_parts;
use shell::split_deterministic_script;
pub use shell::standalone_argv;
pub use shell::standalone_powershell_argv;
pub use static_checks::node_typescript_args;
pub use typescript::TypeScriptArgument;
pub use typescript::typescript_arguments;
pub use typescript::typescript_config;
pub use typescript::typescript_imports;
pub use typescript::typescript_references;

use serde::Deserialize;
use serde::Serialize;
use observation_wait::is_build_or_discovery;
pub use observation_wait::argv_prefers_long_observation_wait;
pub use observation_wait::script_prefers_long_observation_wait;
pub use powershell::classify_powershell_script_with_runners;
use powershell::classify_powershell_redirection_candidates;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationOperation {
    Test,
    Check,
    Lint,
    Bench,
    Fuzz,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationCommandDescriptor {
    pub operation: ValidationOperation,
    pub mode: ValidationExecutionMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationExecutionMode {
    Execution,
    Listing,
    CompilationOnly,
    Mutation,
    Checking,
    DryRun,
    Unknown,
}

impl ValidationExecutionMode {
    pub fn can_prove_validation(self) -> bool {
        // Compilation proves a static check, never test-body execution.
        matches!(
            self,
            Self::Execution | Self::Checking | Self::CompilationOnly
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationClassification {
    NonValidation,
    Validation {
        leaves: Vec<ValidationCommandDescriptor>,
        has_unclassified_targets: bool,
        // A compound command's exit code does not establish which validation
        // stages executed or whether an earlier failure was masked.
        exit_code_is_authoritative: bool,
    },
    Opaque,
}

impl ValidationClassification {
    fn without_exit_authority(mut self) -> Self {
        if let Self::Validation { exit_code_is_authoritative, .. } = &mut self {
            *exit_code_is_authoritative = false;
        }
        self
    }
}

pub fn combine_validation_classifications(
    classifications: impl IntoIterator<Item = ValidationClassification>,
) -> ValidationClassification {
    let mut leaves = Vec::new();
    let mut has_unclassified_targets = false;
    let mut saw_opaque = false;
    let mut command_count = 0;
    let mut exit_code_is_authoritative = true;
    for classification in classifications {
        command_count += 1;
        match classification {
            ValidationClassification::Validation {
                leaves: mut found,
                has_unclassified_targets: found_unclassified,
                exit_code_is_authoritative: found_authoritative,
            } => {
                leaves.append(&mut found);
                has_unclassified_targets |= found_unclassified;
                exit_code_is_authoritative &= found_authoritative;
            }
            ValidationClassification::Opaque => saw_opaque = true,
            ValidationClassification::NonValidation => {}
        }
    }
    if leaves.is_empty() {
        if saw_opaque {
            ValidationClassification::Opaque
        } else {
            ValidationClassification::NonValidation
        }
    } else {
        ValidationClassification::Validation {
            leaves,
            has_unclassified_targets: has_unclassified_targets || saw_opaque,
            exit_code_is_authoritative: command_count == 1
                && exit_code_is_authoritative
                && !saw_opaque,
        }
    }
}

fn literal_cargo_argv(argv: &[String]) -> Option<(&str, &[String])> {
    let (program, args) = argv.split_first()?;
    (program.eq_ignore_ascii_case("cargo")
        || program
            .rsplit(['/', '\\'])
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case("cargo.exe")))
    .then_some((program.as_str(), args))
}

const MAX_WRAPPER_DEPTH: usize = 4;

fn classify_simple_script(
    script: &str,
    depth: usize,
    runners: &[RepositoryRunner],
    powershell: bool,
) -> ValidationClassification {
    if depth > MAX_WRAPPER_DEPTH {
        return ValidationClassification::Opaque;
    }
    if !powershell {
        let Some(tree) = crate::bash::try_parse_shell(script) else {
            return ValidationClassification::Opaque;
        };
        let Some((commands, operators)) =
            crate::bash::try_parse_word_only_commands_with_operators(&tree, script)
        else {
            let root = tree.root_node();
            if root.has_error() {
                // Not POSIX at all: session scripts keep that shell's syntax
                // (PowerShell guards on Windows). Recover intent literally,
                // never exit authority.
                return classify_literal_script(script, depth, runners, false)
                    .without_exit_authority();
            }
            // A whole-script brace group or subshell runs its body and returns
            // its status. Other valid POSIX outside the word-only subset
            // (comments, expansions, redirections, heredocs) stays opaque.
            if root.named_child_count() == 1
                && root
                    .named_child(0)
                    .is_some_and(|node| matches!(node.kind(), "compound_statement" | "subshell"))
                && let Some(body) = grouped_command_body(script.trim())
            {
                return classify_simple_script(body, depth + 1, runners, false);
            }
            return ValidationClassification::Opaque;
        };
        let classifications = commands
            .iter()
            .filter_map(|argv| {
                let (program, args) = argv.split_first()?;
                Some(classify_argv_at_depth(program, args, depth + 1, runners))
            })
            .collect::<Vec<_>>();
        let authoritative = operators.iter().all(|operator| operator == "&&")
            && all_validations_authoritative(&classifications);
        let mut combined = combine_validation_classifications(classifications);
        if let ValidationClassification::Validation {
            exit_code_is_authoritative,
            ..
        } = &mut combined
        {
            *exit_code_is_authoritative = authoritative;
        }
        return combined;
    }
    // The fast path is deliberately literal. A flattened AST may recover
    // intent for expansion/comments but does not supply an exit proof.
    if script.contains(['$', '#', '`', '\\', '<', '>']) {
        return ValidationClassification::Opaque;
    }
    classify_literal_script(script, depth, runners, powershell)
}

/// Literal top-level splitting; callers decide whether its exit authority applies.
fn classify_literal_script(
    script: &str,
    depth: usize,
    runners: &[RepositoryRunner],
    powershell: bool,
) -> ValidationClassification {
    if depth > MAX_WRAPPER_DEPTH {
        return ValidationClassification::Opaque;
    }
    let Some((commands, success_chain)) = split_deterministic_script(script) else {
        return ValidationClassification::Opaque;
    };
    let classifications = commands
        .into_iter()
        .filter_map(|command| {
            let command = command.trim();
            // Unlike a POSIX command group, a bare PowerShell script block is
            // a value. Its body has not run and cannot establish validation.
            if powershell && command.starts_with('{') && grouped_command_body(command).is_some() {
                return Some(ValidationClassification::NonValidation);
            }
            // A guard such as `if ($LASTEXITCODE -eq 0) { cargo test }` runs
            // the same commands a flat sequence would, so its condition and
            // bodies are classified instead of the `if` keyword.
            if let Some(parts) = powershell_if_statement_parts(command)
                .or_else(|| grouped_command_body(command).map(|body| vec![body]))
            {
                // Non-POSIX session syntax (the only non-PowerShell caller)
                // stays literal; its parts are not bash either.
                let classification = combine_validation_classifications(parts.into_iter().map(
                    |part| {
                        if powershell {
                            classify_simple_script(part, depth + 1, runners, powershell)
                        } else {
                            classify_literal_script(part, depth + 1, runners, powershell)
                        }
                    }));
                return Some(if powershell {
                    classification.without_exit_authority()
                } else {
                    classification
                });
            }
            let Some(words) = shlex::split(command) else {
                return Some(ValidationClassification::Opaque);
            };
            let first_command = words
                .iter()
                .position(|word| !is_shell_assignment(word))
                .unwrap_or(words.len());
            let program = words.get(first_command)?;
            Some(classify_argv_at_depth(
                program,
                &words[first_command + 1..],
                depth + 1,
                runners,
            ))
        })
        .collect::<Vec<_>>();
    // Only an all-validation && chain proves every suite ran successfully.
    // Semicolons, ||, opaque setup, and trailing commands can mask failures or
    // change the workspace after validation. Keep those conservative.
    let authoritative_chain = success_chain && all_validations_authoritative(&classifications);
    let mut combined = combine_validation_classifications(classifications);
    if let ValidationClassification::Validation {
        exit_code_is_authoritative,
        ..
    } = &mut combined
    {
        *exit_code_is_authoritative |= authoritative_chain;
    }
    combined
}

fn all_validations_authoritative(classifications: &[ValidationClassification]) -> bool {
    classifications.iter().all(|classification| {
        matches!(
            classification,
            ValidationClassification::Validation {
                exit_code_is_authoritative: true,
                has_unclassified_targets: false,
                ..
            }
        )
    })
}

pub fn classify_argv(program: &str, args: &[String]) -> ValidationClassification {
    classify_argv_with_runners(program, args, &[])
}

pub fn classify_argv_with_runners(
    program: &str,
    args: &[String],
    runners: &[RepositoryRunner],
) -> ValidationClassification {
    classify_argv_at_depth(program, args, 0, runners)
}

fn classify_argv_at_depth(
    program: &str,
    args: &[String],
    depth: usize,
    runners: &[RepositoryRunner],
) -> ValidationClassification {
    if depth > MAX_WRAPPER_DEPTH {
        return ValidationClassification::Opaque;
    }
    let binary = normalized_program_name(program);
    if binary == "just" {
        // A nonvariadic recipe owns only its declared prefix. Later recipes
        // cannot change the earlier recipe's execution mode or receipt owner.
        for runner in runners.iter().filter(|runner| !runner.allow_extra_args) {
            let Some(normalized) = runner.normalized_args(program, args) else { continue; };
            let offset = args.len() - normalized.len();
            if let Some(prefix) = runner.prefixes.iter().find(|prefix| {
                normalized.len() > prefix.len() && runner.matches(program, &args[..offset + prefix.len()])
            }) {
                let end = offset + prefix.len();
                return combine_validation_classifications([
                    classify_argv_at_depth(program, &args[..end], depth + 1, runners),
                    classify_argv_at_depth(program, &args[end..], depth + 1, runners),
                ]);
            }
        }
    }
    if let Some(runner) = runners.iter().find(|runner| runner.matches(program, args)) {
        let Some(args) = runner.normalized_args(program, args) else { return ValidationClassification::Opaque; };
        if let Some(child) = runner.forwarded_args(args) {
            let Some((program, arguments)) = child.split_first() else {
                return ValidationClassification::Opaque;
            };
            return classify_argv_at_depth(program, arguments, depth + 1, runners);
        }
        let mut classification = classification_from_operations(runner.operations.clone(), false, &binary, args);
        if let Some(mode) = runner.execution_mode
            && let ValidationClassification::Validation { leaves, .. } = &mut classification
        {
            for leaf in leaves {
                leaf.mode = mode;
            }
        }
        return classification;
    }

    if let Some(exec_args) = node_exec_arguments(&binary, args) {
        // Package selection can change the child's working directory.
        return match node_exec_child(&binary, exec_args) {
            Some(NodeExecChild::Command(program, args)) => {
                classify_argv_at_depth(program, args, depth + 1, &[])
            }
            Some(NodeExecChild::Shell(script)) => {
                classify_simple_script(script, depth + 1, &[], false)
            }
            None => ValidationClassification::Opaque,
        };
    }

    if binary == "uv" && args.first().is_some_and(|arg| arg == "run") {
        let Some(program) = args.get(1).filter(|arg| !arg.starts_with('-')) else {
            return ValidationClassification::Opaque;
        };
        return classify_argv_at_depth(program, &args[2..], depth + 1, runners);
    }

    if is_execution_wrapper(&binary) {
        let index = match decode_execution_wrapper(&binary, args) {
            ExecutionWrapper::Child(index) => index,
            ExecutionWrapper::NonExecution => return ValidationClassification::NonValidation,
            ExecutionWrapper::Opaque => return ValidationClassification::Opaque,
        };
        return classify_argv_at_depth(&args[index], &args[index + 1..], depth + 1, runners);
    }
    if matches!(binary.as_str(), "bash" | "sh" | "zsh") {
        let Some(script) = executing_posix_shell_script(args) else {
            return ValidationClassification::Opaque;
        };
        return classify_simple_script(script, depth + 1, runners, false);
    }
    if matches!(binary.as_str(), "pwsh" | "powershell") {
        let command = std::iter::once(program.to_owned())
            .chain(args.iter().cloned())
            .collect::<Vec<_>>();
        let Some((_, script)) = crate::powershell::extract_powershell_command(&command) else {
            return ValidationClassification::Opaque;
        };
        let simple = classify_simple_script(script, depth + 1, runners, true);
        // Use the requested shell's strict proof for an explicit -NoProfile
        // wrapper. A profile or an older/default host is not this proof.
        if matches!(simple, ValidationClassification::Opaque)
            && let Some((shell, _)) = crate::powershell::extract_noprofile_powershell_command(&command)
        {
            if let Some(candidate) =
                crate::command_safety::try_parse_powershell_ast_analysis(shell, script)
                    .and_then(|analysis| analysis.direct_argv)
            {
                if let Some((program, args)) = literal_cargo_argv(&candidate.argv) {
                    return classify_argv_at_depth(program, args, depth + 1, runners);
                }
            } else if script.contains(['<', '>']) {
                return classify_powershell_redirection_candidates(shell, script, depth + 1, runners);
            }
        }
        return simple;
    }
    if binary == "cmd" {
        // CMD has different expansion and exit semantics from POSIX shells.
        return ValidationClassification::Opaque;
    }

    let (operations, has_unclassified_targets) = recognize_operations(&binary, args);
    classification_from_operations(operations, has_unclassified_targets, &binary, args)
}

fn normalized_program_name(program: &str) -> String {
    let mut binary = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    for suffix in [".exe", ".cmd", ".bat"] {
        if binary.ends_with(suffix) {
            binary.truncate(binary.len() - suffix.len());
            break;
        }
    }
    binary
}

pub fn classify_script(script: &str) -> ValidationClassification {
    classify_script_with_runners(script, &[])
}

pub fn classify_script_with_runners(
    script: &str,
    runners: &[RepositoryRunner],
) -> ValidationClassification {
    classify_simple_script(script, 0, runners, false)
}

/// A check-only `cargo fmt`, bare or as the single command of a shell wrapper.
/// It reads sources and never takes Cargo's build lock.
pub fn is_standalone_cargo_fmt_check(program: &str, args: &[String]) -> bool {
    let binary = normalized_program_name(program);
    let script = match binary.as_str() {
        "cargo" => {
            return matches!(cargo_subcommand_index(args), Ok(Some(index)) if args[index].eq_ignore_ascii_case("fmt"))
                && execution_mode(&binary, args, ValidationOperation::Lint)
                    == ValidationExecutionMode::Checking;
        }
        "bash" | "sh" => executing_posix_shell_script(args).map(str::to_string),
        "pwsh" | "powershell" => {
            let command = std::iter::once(program.to_owned())
                .chain(args.iter().cloned())
                .collect::<Vec<_>>();
            crate::powershell::extract_powershell_command(&command)
                .map(|(_, script)| script.to_owned())
        }
        _ => None,
    };
    script
        .as_deref()
        .and_then(standalone_argv)
        .is_some_and(|argv| {
            argv.split_first().is_some_and(|(program, args)| {
                normalized_program_name(program) == "cargo"
                    && is_standalone_cargo_fmt_check(program, args)
            })
        })
}
