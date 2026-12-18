//! Recognize literal Python launch forms and return nested commands to the same traversal.

use super::ValidationPolicyClassification;
use super::combine_policy_classifications;
use super::policy_argv;
use super::policy_cmd_script;
use super::policy_script;
use super::source_declares_test;
use crate::validation::RepositoryRunner;
use crate::validation::shell::split_deterministic_script;

/// This is not a Python evaluator. Only literal subprocess calls and their
/// literal import aliases are decoded; computed arguments remain opaque.
pub(super) fn policy_python_code(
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
