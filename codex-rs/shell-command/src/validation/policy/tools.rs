//! Admission rules for individual tools, independent of the enclosing command traversal.

use super::ValidationPolicyClassification;
use super::combine_policy_classifications;
use crate::validation::MAX_WRAPPER_DEPTH;
use crate::validation::ValidationClassification;
use crate::validation::ValidationExecutionMode;
use crate::validation::ValidationOperation;
use crate::validation::arguments::CARGO_VALUE_OPTIONS;
use crate::validation::arguments::cargo_option;
use crate::validation::arguments::cargo_subcommand_index;
use crate::validation::arguments::option_flags;
use crate::validation::arguments::python_interactive;
use crate::validation::classify_argv;
use crate::validation::is_python_launcher;
use crate::validation::operations::execution_mode;
use crate::validation::operations::go_test_options;
use crate::validation::operations::jvm_task_names;
use crate::validation::operations::maven_may_run_integration_tests;
use crate::validation::operations::selector_operations;
use crate::validation::python_module;

pub(super) fn policy_test_or_check(classification: &ValidationClassification,
) -> Option<ValidationPolicyClassification> {
    let ValidationClassification::Validation { leaves, .. } = classification else { return None; };
    if leaves.iter().any(|leaf| {
        matches!(leaf.operation, ValidationOperation::Test | ValidationOperation::Fuzz)
        && matches!(leaf.mode, ValidationExecutionMode::Execution | ValidationExecutionMode::Unknown)
    })
    {
        Some(ValidationPolicyClassification::Tests)
    } else if leaves.iter().any(|leaf| {
        matches!(leaf.operation, ValidationOperation::Check | ValidationOperation::Lint)
        && matches!(leaf.mode, ValidationExecutionMode::Checking | ValidationExecutionMode::Unknown)
    })
    {
        Some(ValidationPolicyClassification::Checks)
    } else { None }
}

pub(super) fn policy_language_tool(binary: &str, args: &[String]) -> Option<ValidationPolicyClassification> {
    use ValidationPolicyClassification as Policy;
    let has = |flags: &[&str]| args.iter().any(|arg| flags.contains(&arg.as_str()));
    let named = matches!(binary, "tsc" | "vue-tsc" | "javac" | "eslint" | "jsonlint" | "ajv" | "deno" | "bun"
        | "shellcheck" | "pylint" | "mypy" | "pyright" | "prettier" | "ruff" | "ctest" | "mocha" | "ava" | "tap");
    if named && has(&["--help", "-h", "--version"]) { return Some(Policy::ReadOnly); }
    if binary == "node" {
        return Some(match super::super::static_checks::operation(binary, args) {
            Some(ValidationOperation::Check) => Policy::TargetedCompilation,
            Some(ValidationOperation::Lint) => Policy::Checks,
            // An opaque compiler invocation still needs the same admission
            // as direct tsc, even when it cannot authenticate a check.
            _ if let Some(tail) = super::super::static_checks::node_typescript_args(args) => {
                return policy_language_tool("tsc", tail);
            }
            _ => policy_node(args),
        });
    }
    if matches!(binary, "tsc" | "vue-tsc" | "javac")
        || binary == "deno" && args.first().is_some_and(|arg| arg == "check")
    { return Some(Policy::TargetedCompilation); }
    if matches!(binary, "deno" | "bun") && args.first().is_some_and(|arg| arg == "test") {
        return Some(Policy::Tests);
    }
    if matches!(binary, "deno" | "vitest") && args.first().is_some_and(|arg| arg == "bench") {
        return Some(Policy::Benchmark);
    }
    if binary == "go" && args.first().is_some_and(|arg| arg == "test") {
        use ValidationExecutionMode as Mode;
        let options = go_test_options(&args[1..]);
        return Some(match options.mode() {
            Mode::Execution if options.is_benchmark_only() => Policy::Benchmark,
            Mode::Execution | Mode::Unknown => Policy::Tests,
            Mode::Listing if options.help => Policy::ReadOnly,
            _ => Policy::Restricted,
        });
    }
    if is_python_launcher(binary) && !python_interactive(args)
        && let Some((module, tail)) = python_module(args)
    {
        return match module {
            "py_compile" | "compileall" => Some(Policy::TargetedCompilation),
            "json.tool" => Some(if tail.iter().any(|arg| matches!(arg.as_str(), "--help" | "-h")) { Policy::ReadOnly } else { Policy::Checks },
            ),
            _ => None,
        };
    }
    if matches!(binary, "ctest" | "mocha" | "ava" | "tap" | "invoke-pester" | "pester"
        | "nosetests" | "nose2" | "tox" | "rspec" | "phpunit")
        || binary == "dotnet" && args.first().is_some_and(|arg| arg == "vstest")
        || binary == "java" && args.iter().any(|arg| {
                matches!(arg.as_str(), "org.junit.runner.JUnitCore" | "org.junit.platform.console.ConsoleLauncher" | "org.testng.TestNG" | "junit.textui.TestRunner")
            })
    { return Some(Policy::Tests); }
    if binary == "rustfmt" && has(&["--check"]) {
        return Some(Policy::Checks);
    }
    if matches!(binary, "mvn" | "mvnw" | "gradle" | "gradlew")
        && jvm_task_names(binary, args).any(|task| {
            if matches!(binary, "mvn" | "mvnw") {
                task == "package" || maven_may_run_integration_tests(task)
            } else { matches!(task, "build" | "check") || (task.starts_with("test") || task.ends_with("Test")) && !task.ends_with("Classes") }
        })
        && matches!(execution_mode(binary, args, ValidationOperation::Test), ValidationExecutionMode::Execution | ValidationExecutionMode::Unknown)
    { return Some(Policy::Tests); }
    if binary == "mix" && args.first().is_some_and(|arg| arg == "test") { return Some(Policy::Tests); }
    if matches!(binary, "eslint" | "jsonlint" | "ajv" | "shellcheck" | "pylint" | "mypy" | "pyright") {
        return Some(if has(&["--fix", "--write"]) { Policy::Tooling } else { Policy::Checks });
    }
    if binary == "prettier" {
        return Some(if has(&["--check", "-c", "--list-different", "-l"]) { Policy::Checks } else { Policy::Tooling });
    }
    if binary == "ruff" {
        return Some(if has(&["--check"]) || args.first().is_some_and(|arg| arg == "check") && !has(&["--fix", "--fix-only"]) {
            Policy::Checks
        } else { Policy::Tooling },
        );
    }
    if binary == "go" && args.first().is_some_and(|arg| arg == "vet") { return Some(Policy::Checks); }
    None
}

fn policy_node(args: &[String]) -> ValidationPolicyClassification {
    use ValidationPolicyClassification as Policy;
    let mut options = args.iter();
    let mut check = false;
    let mut other_work = false;
    while let Some(arg) = options.next() {
        match arg.as_str() {
            "--test" => return Policy::Tests,
            "--check" | "-c" => check = true,
            "--" | "-" => break,
            // A script or eval/print expression owns the remaining arguments,
            // not the Node CLI. Preloads and package scripts are not syntax checks.
            "--run" => return options.next().map_or(Policy::Opaque, |script| policy_package_script(script)),
            flag if let Some(script) = flag.strip_prefix("--run=") => return policy_package_script(script),
            "-e" | "--eval" | "-p" | "--print" => {
                other_work = true;
                break;
            }
            "--require" | "-r" | "--import" | "--loader" | "--experimental-loader"
            | "--env-file" | "--env-file-if-exists" | "--input-type" | "--conditions" | "-C"
            | "--test-name-pattern" | "--test-skip-pattern" | "--test-reporter"
            | "--test-reporter-destination" | "--test-concurrency" | "--test-shard" => {
                other_work = true;
                let _ = options.next();
            }
            flag if flag.starts_with("--eval=") || flag.starts_with("--print=")
                || flag.starts_with("-e") && !flag.starts_with("--")
                || flag.starts_with("-p") && !flag.starts_with("--") => {
                other_work = true;
                break;
            }
            flag if flag.starts_with('-') => other_work = true,
            _ => break,
        }
    }
    if check {
        if other_work { Policy::Restricted } else { Policy::TargetedCompilation }
    } else {
        Policy::Unrelated
    }
}

fn policy_package_script(script: &str) -> ValidationPolicyClassification {
    use ValidationPolicyClassification as Policy;
    let operations = selector_operations(script);
    if operations.contains(&ValidationOperation::Test) || operations.contains(&ValidationOperation::Fuzz) {
        Policy::Tests
    } else if operations.contains(&ValidationOperation::Check) || operations.contains(&ValidationOperation::Lint) {
        Policy::Checks
    } else {
        Policy::Opaque
    }
}

pub(super) fn benchmark_only(classification: &ValidationClassification) -> bool {
    matches!(classification, ValidationClassification::Validation {
        leaves, has_unclassified_targets: false, exit_code_is_authoritative: true,
    } if !leaves.is_empty() && leaves.iter().all(|leaf| {
        leaf.operation == ValidationOperation::Bench && leaf.mode.can_prove_validation()
    }))
}

pub(super) fn policy_cargo(args: &[String]) -> ValidationPolicyClassification {
    use ValidationPolicyClassification as Policy;
    let index = match cargo_subcommand_index(args) {
        Ok(Some(index)) => index,
        Ok(None) => return Policy::ReadOnly,
        Err(()) => return Policy::Opaque,
    };
    let classification = classify_argv("cargo", args);
    if matches!(&classification, ValidationClassification::Validation { leaves, .. }
        if leaves.iter().any(|leaf| matches!(leaf.operation, ValidationOperation::Test | ValidationOperation::Fuzz)
            && !matches!(leaf.mode, ValidationExecutionMode::Listing | ValidationExecutionMode::DryRun | ValidationExecutionMode::CompilationOnly)))
    {
        return Policy::Tests;
    }
    // Coverage and Miri can execute Rust tests without a `cargo test` leaf.
    if (args[index] == "miri" && args.get(index + 1).is_some_and(|arg| arg == "test")
        || args[index] == "llvm-cov" && !args.get(index + 1).is_some_and(|arg| {
                matches!(arg.as_str(), "show-env" | "report" | "clean" | "export" | "demangle")
            }))
        && matches!(execution_mode("cargo", args, ValidationOperation::Test), ValidationExecutionMode::Execution | ValidationExecutionMode::Unknown)
        && !args.iter().any(|arg| matches!(arg.as_str(), "--help" | "-h" | "--version"))
    {
        return Policy::Tests;
    }
    if matches!(&classification, ValidationClassification::Validation { leaves, .. }
        if !leaves.is_empty() && leaves.iter().all(|leaf| leaf.mode == ValidationExecutionMode::Listing))
    {
        let tail = &args[index + 1..];
        let separator = tail.iter().position(|arg| arg == "--").unwrap_or(tail.len());
        let cargo_flags = option_flags(&tail[..separator], CARGO_VALUE_OPTIONS);
        if cargo_flags.iter().any(|flag| matches!(*flag, "--help" | "-h" | "--version")) {
            return Policy::ReadOnly;
        }
        // A nextest inventory or libtest harness is a process workload, not
        // Cargo's argument help. Do not run it as local verification.
        return Policy::Checks;
    }
    match args[index].as_str() {
        "check" | "c" | "bench" => {
            let benchmark = args[index] == "bench";
            if benchmark && !benchmark_only(&classification) {
                return Policy::Restricted;
            }
            let mut targeted = false;
            let mut named_benchmark = false;
            let mut other_targets = false;
            let mut cursor = index + 1;
            while let Some(arg) = args.get(cursor) {
                let (flag, inline) = cargo_option(arg);
                if benchmark && flag == "--" { break; }
                if matches!(flag, "--workspace" | "--all" | "-a" | "--exclude" | "--") {
                    return Policy::Restricted;
                }
                if flag == "--bench" {
                    let literal = inline.or_else(|| args.get(cursor + 1).map(String::as_str))
                        .is_some_and(literal_package_selector);
                    named_benchmark |= literal;
                    // A wildcard or missing selector must not piggyback on a named one.
                    other_targets |= !literal;
                }
                other_targets |= matches!(flag, "--lib" | "--bins" | "--bin" | "--examples" | "--example" | "--tests" | "--test" | "--benches" | "--all-targets");
                if matches!(flag, "-p" | "--package") {
                    let value = inline.or_else(|| args.get(cursor + 1).map(String::as_str));
                    if !value.is_some_and(literal_package_selector) { return Policy::Restricted; }
                    targeted = true;
                }
                cursor += if inline.is_none() && CARGO_VALUE_OPTIONS.contains(&flag) { 2 } else { 1 };
            }
            // A named bench also scopes `cargo check --manifest-path ... --bench ...`;
            // it compiles that target without executing or budgeting a benchmark.
            if !targeted && !(named_benchmark && !other_targets) { Policy::Restricted }
            else if benchmark { Policy::Benchmark }
            else { Policy::TargetedCompilation }
        }
        "clippy" | "shear" => policy_lint(&args[index + 1..]),
        "fmt" if args[index + 1..].iter().any(|arg| arg == "--check") => Policy::Checks,
        "kda" => policy_kda(&args[index + 1..]),
        "help" | "version" | "metadata" | "tree" | "locate-project" | "pkgid" | "search" => {
            Policy::ReadOnly
        }
        "test" | "t" | "build" | "b" | "run" | "r" | "fmt" | "doc" | "fix" | "nextest" | "fuzz" | "llvm-cov" | "miri" => Policy::Restricted,
        _ => Policy::Opaque,
    }
}

pub(super) fn literal_package_selector(value: &str) -> bool {
    !value.is_empty() && !value.starts_with('-') && !value.contains(['*', '?', '[', ']', '$', '`'])
}

pub(super) fn policy_lint(args: &[String]) -> ValidationPolicyClassification {
    if args.iter().any(|arg| arg == "--fix" || arg.starts_with("--fix=")) {
        ValidationPolicyClassification::Restricted
    } else {
        ValidationPolicyClassification::Checks
    }
}

pub(super) fn policy_kda(mut args: &[String]) -> ValidationPolicyClassification {
    use ValidationPolicyClassification as Policy;
    // Cargo's external-subcommand transport repeats the subcommand name.
    if args.first().is_some_and(|arg| arg == "kda") { args = &args[1..]; }
    // KDA dispatches the standalone help form before entering a gate. Do not
    // promote mixed invocations or values that merely contain a help flag.
    let help = |flag: &String| matches!(flag.as_str(), "-h" | "--help");
    if matches!(args, [flag] if help(flag))
        || matches!(args, [command, flag] if command == "gate" && help(flag))
    {
        return Policy::ReadOnly;
    }
    // Keep documented discovery out of the validation-attempt budget. Other
    // operations are classified by their own workload, not an unrestricted alias.
    if args.first().is_some_and(|arg| matches!(arg.as_str(), "lints" | "explain" | "config-schema")) {
        return Policy::ReadOnly;
    }
    if args.first().is_some_and(|arg| arg == "op") {
        if is_kda_static_gate(&args[1..]) {
            return Policy::Checks;
        }
        let json = args.windows(2).find(|pair| pair[0] == "--json").map(|pair| pair[1].as_str())
            .or_else(|| args.iter().find_map(|arg| arg.strip_prefix("--json=")));
        if let Some(policy) = json.and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
            .and_then(|request| policy_kda_request(&request, 0))
        {
            return policy;
        }
    }
    if args.first().is_some_and(|arg| matches!(arg.as_str(), "test" | "tests" | "suite")) { return Policy::Tests; }
    if args.first().is_some_and(|arg| matches!(arg.as_str(), "check" | "lint" | "gate" | "validate")) { return Policy::Checks; }
    Policy::Tooling
}

/// Admit only a single, inspectable KDA source analysis gate as tooling.
/// Other gates keep their check classification.
fn is_kda_static_gate(args: &[String]) -> bool {
    let (pairs, remainder) = args.as_chunks::<2>();
    if !remainder.is_empty() {
        return false;
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut inline = None;
    for pair in pairs {
        let slot = match pair[0].as_str() {
            "--json" => {
                inline = Some(pair[1].as_str());
                "--json"
            }
            "--jobs" | "-j" => "--jobs",
            option @ ("--root" | "--deadline-ms" | "--progress" | "--format") => option,
            // Files, stdin servers, and future switches are not this workflow.
            _ => return false,
        };
        if !seen.insert(slot) {
            return false;
        }
    }
    let Some(request) = inline.and_then(|json| {
        serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(json).ok()
    }) else {
        return false;
    };
    if request.get("op").and_then(serde_json::Value::as_str) != Some("gate")
        || !request.get("execute_workspace").is_none_or(|value| value.as_bool() == Some(false))
    {
        return false;
    }
    if !request.contains_key("project") {
        // KDA's Rust op gate disables workspace execution by default and
        // forces every selected profile to Safe, even for all_profiles.
        return request.keys().all(|key| matches!(key.as_str(),
            "op" | "execute_workspace" | "all_profiles" | "profile"))
            && request.get("all_profiles").is_none_or(serde_json::Value::is_boolean);
    }
    if !request.keys().all(|key| matches!(key.as_str(),
        "op" | "project" | "root" | "expected_contract" | "execute_workspace"
            | "all_profiles" | "profile" | "rules"))
        || !request.get("all_profiles").is_none_or(|value| value.as_bool() == Some(false))
    {
        return false;
    }
    request.get("project").and_then(serde_json::Value::as_str).is_some_and(|path| {
        let name = path.rsplit(['/', '\\']).next().unwrap_or_default().to_ascii_lowercase();
        matches!(name.as_str(), "tsconfig.json" | "jsconfig.json" | "pyproject.toml")
            || std::path::Path::new(&name).extension().is_some_and(|extension| extension == "py")
    })
}

/// Composite KDA requests execute their nested operations, so classify those
/// too; a plan-only batch lists its steps without running them.
fn policy_kda_request(request: &serde_json::Value, depth: usize,
) -> Option<ValidationPolicyClassification> {
    use ValidationPolicyClassification as Policy;
    let op = request.get("op")?.as_str()?;
    let own = match op {
        "status" | "catalog" => Policy::ReadOnly,
        "test" | "tests" | "suite" => Policy::Tests,
        "gate" | "check" | "lint" | "validate" => Policy::Checks,
        _ => Policy::Tooling,
    };
    let nested: Vec<&serde_json::Value> = match op {
        "batch" if request.get("plan_only") != Some(&serde_json::Value::Bool(true)) => request
            .get("steps")
            .and_then(serde_json::Value::as_array)
            .map(|steps| steps.iter().collect())
            .unwrap_or_default(),
        "run" => request.get("request").into_iter().collect(),
        _ => Vec::new(),
    };
    Some(combine_policy_classifications(std::iter::once(own).chain(nested.into_iter().map(|step| {
        if depth >= MAX_WRAPPER_DEPTH {
            return Policy::Restricted;
        }
        policy_kda_request(step, depth + 1).unwrap_or(Policy::Restricted)
    }),
    )))
}
