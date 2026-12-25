//! Owns which commands deserve a long observation window.

use super::MAX_WRAPPER_DEPTH;
use super::ValidationClassification;
use super::arguments::cargo_subcommand_index;
use super::arguments::just_option_value_count;
use super::classify_argv;
use super::normalized_program_name;
use super::shell::ExecutionWrapper;
use super::shell::decode_execution_wrapper;
use super::shell::is_execution_wrapper;
use super::shell::is_shell_assignment;
use super::shell::split_script;

/// Build and inventory commands may compile, but do not establish a test pass.
pub fn is_build_or_discovery<'a>(mut program: &'a str, mut args: &'a [String]) -> bool {
    // Match the same bounded wrapper traversal used for validation intent. A
    // wrapper that does not run its child cannot inherit its observation wait.
    for _ in 0..=MAX_WRAPPER_DEPTH {
        let binary = normalized_program_name(program);
        if !is_execution_wrapper(&binary) {
            return is_direct_build_or_discovery(&binary, args);
        }
        let ExecutionWrapper::Child(index) = decode_execution_wrapper(&binary, args) else {
            return false;
        };
        program = &args[index];
        args = &args[index + 1..];
    }
    false
}

fn is_direct_build_or_discovery(program: &str, args: &[String]) -> bool {
    if !matches!(program, "cargo" | "cargo-real") {
        let subcommand = args.first().map(String::as_str);
        return match program {
            "npm" | "pnpm" | "yarn" | "bun" => {
                matches!(subcommand, Some("install" | "ci" | "add" | "build"))
                    || (subcommand == Some("run") && args.get(1).is_some_and(|arg| arg == "build"))
            }
            "go" => matches!(subcommand, Some("build" | "install" | "generate")),
            "dotnet" => matches!(subcommand, Some("build" | "restore" | "publish")),
            "git" => matches!(subcommand, Some("clone" | "fetch")),
            "just" => {
                // Recipe arguments and option values are not recipe names.
                // Publishing is long-running work, never validation evidence.
                let mut index = 0;
                while let Some(argument) = args.get(index) {
                    let value_count = just_option_value_count(argument);
                    if value_count > 0 {
                        index += value_count + 1;
                    } else if argument.starts_with('-') || argument.contains('=') {
                        index += 1;
                    } else {
                        return matches!(
                            argument.as_str(),
                            "publish-local-codex-final"
                                | "publish-local-codex-rebuild"
                                | "publish-local-codex-pgo"
                        );
                    }
                }
                false
            }
            "make" | "ninja" | "msbuild" => true,
            "cmake" => matches!(subcommand, Some("--build" | "--install")),
            _ => false,
        };
    }
    let Ok(Some(index)) = cargo_subcommand_index(args) else {
        return false;
    };
    matches!(args[index].as_str(), "build" | "b")
        || (args[index] == "nextest" && args.get(index + 1).is_some_and(|arg| arg == "list"))
}

/// Reuse the shell classifier's quote-aware command splitting for observation
/// policy. This does not authorize execution or establish validation coverage.
pub fn script_prefers_long_observation_wait(script: &str) -> bool {
    // Pipelines can hide a native command's exit status, but not its need for
    // a long observation window. Keep this separate from evidence classification.
    let Some((commands, _)) = split_script(script, true) else {
        return false;
    };
    commands.into_iter().any(|command| {
        let Some(words) = shlex::split(command) else {
            return false;
        };
        let Some(index) = words.iter().position(|word| !is_shell_assignment(word)) else {
            return false;
        };
        argv_prefers_long_observation_wait(&words[index], &words[index + 1..])
    })
}

/// Observation policy, not evidence that tests executed. Build and discovery
/// commands can compile for minutes without proving a validation contract.
pub fn argv_prefers_long_observation_wait(program: &str, args: &[String]) -> bool {
    is_build_or_discovery(program, args)
        || matches!(classify_argv(program, args), ValidationClassification::Validation { .. })
}
