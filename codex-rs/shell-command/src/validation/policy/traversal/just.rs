//! Owns policy traversal of a just recipe.

use crate::validation::MAX_WRAPPER_DEPTH;
use crate::validation::RepositoryRunner;
use crate::validation::ValidationClassification;
use crate::validation::ValidationExecutionMode;
use crate::validation::ValidationOperation;
use crate::validation::arguments::just_option_value_count;
use crate::validation::classify_argv_with_runners;
use crate::validation::just_lane_child;
use crate::validation::operations::execution_mode;
use crate::validation::shell::is_shell_assignment;
use super::policy_argv;
use super::policy_script;
use super::super::ValidationPolicyClassification;
use super::super::combine_policy_classifications;
use super::super::tools::benchmark_only;
use super::super::tools::literal_package_selector;
use super::super::tools::policy_lint;
use super::super::tools::policy_test_or_check;

pub(super) fn policy_just(args: &[String], runners: &[RepositoryRunner], depth: usize, leaves: &mut Vec<Vec<String>>,
) -> ValidationPolicyClassification {
    use ValidationPolicyClassification as Policy;
    if depth > MAX_WRAPPER_DEPTH { return Policy::Opaque; }
    // An initial argument terminator does not select a different Justfile.
    let args = match args {
        [end, recipe, ..] if end == "--" && !recipe.starts_with('-') => &args[1..],
        _ => args,
    };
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
            runner.is_rust_build_status() && runner.passthrough_args == Some(2)
        });
        return policy.through_lane(owned_lane);
    }
    if !changed_owner
        && let Some((program, args)) = owner.and_then(|runner| runner.forwarded_args(tail))
            .and_then(|child| child.split_first())
    {
        let start = leaves.len();
        let policy = policy_argv(program, args, &[], depth + 1, leaves).refusal_only();
        if policy.full_dot_five_refusal().is_some() { return policy; }
        leaves.truncate(start);
    }
    if !changed_owner && recipe == "check-lane"
        && owner.is_some_and(|runner| {
            runner.is_rust_build_status() && runner.operations.contains(&ValidationOperation::Check)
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
