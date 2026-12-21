//! Recognize validation operations and determine their execution and exit semantics.

use super::ValidationClassification;
use super::ValidationCommandDescriptor;
use super::ValidationExecutionMode;
use super::ValidationOperation;
use super::arguments::CARGO_VALUE_OPTIONS;
use super::arguments::LIBTEST_VALUE_OPTIONS;
use super::arguments::cargo_subcommand_index;
use super::arguments::is_python_launcher;
use super::arguments::node_command_index;
use super::arguments::option_flags;
use super::arguments::pytest_args;
use super::arguments::pytest_info_only;
use super::arguments::pytest_options;
use super::arguments::python_interactive;
use super::arguments::python_module;
use super::arguments::runner_option_value_count;
use super::arguments::unittest_info_only;

pub(super) fn classification_from_operations(
    operations: Vec<ValidationOperation>,
    has_unclassified_targets: bool,
    binary: &str,
    args: &[String],
) -> ValidationClassification {
    if operations.is_empty() {
        if has_unclassified_targets {
            ValidationClassification::Opaque
        } else {
            ValidationClassification::NonValidation
        }
    } else {
        let leaves: Vec<_> = operations
            .into_iter()
            .map(|operation| ValidationCommandDescriptor {
                operation,
                mode: execution_mode(binary, args, operation),
            })
            .collect();
        let exit_code_is_authoritative = !has_unclassified_targets
            && !(is_python_launcher(binary) && python_interactive(args))
            && (!matches!(binary, "mvn" | "mvnw")
                || !maven_test_options(args).ignores_failures
                    && leaves.iter().all(|leaf| leaf.mode != ValidationExecutionMode::Unknown))
            && (binary != "go"
                || !args.first().is_some_and(|arg| arg == "test")
                || go_test_options(&args[1..]).has_known_execution_envelope());
        ValidationClassification::Validation {
            leaves,
            has_unclassified_targets,
            exit_code_is_authoritative,
        }
    }
}

pub(super) fn execution_mode(
    binary: &str,
    args: &[String],
    operation: ValidationOperation,
) -> ValidationExecutionMode {
    use ValidationExecutionMode as Mode;
    if matches!(binary, "mvn" | "mvnw") {
        let options = maven_test_options(args);
        if options.listing {
            return Mode::Listing;
        }
        if operation == ValidationOperation::Test {
            if options.skip_test_compilation {
                return Mode::DryRun;
            }
            if options.skip_unit_tests {
                // A Surefire skip is not proof that Failsafe is disabled.
                if jvm_task_names(binary, args).any(maven_may_run_integration_tests) {
                    return Mode::Unknown;
                }
                return Mode::DryRun;
            }
            return Mode::Execution;
        }
    }
    if binary == "dotnet" {
        let flags = option_flags(args, &["--settings", "-s", "--filter", "--logger", "-l", "--results-directory", "--test-adapter-path", "--framework", "-f", "--configuration", "--runtime", "-r", "--collect", "--diag",
            ],
        );
        if flags.iter().any(|flag| matches!(*flag, "-t" | "--list-tests" | "--help" | "-h" | "--version")) {
            return Mode::Listing;
        }
    }
    if matches!(binary, "cargo" | "cargo-real")
        && let Ok(Some(index)) = cargo_subcommand_index(args)
        && matches!(args[index].as_str(), "test" | "t" | "bench" | "nextest")
    {
        let tail = &args[index + 1..];
        if args[index] == "nextest" && tail.first().is_some_and(|arg| arg == "list") {
            return Mode::Listing;
        }
        let separator = tail.iter().position(|arg| arg == "--").unwrap_or(tail.len());
        let flags = option_flags(&tail[..separator], CARGO_VALUE_OPTIONS);
        let harness = tail.get(separator + 1..).unwrap_or_default();
        let harness_flags = option_flags(harness, LIBTEST_VALUE_OPTIONS);
        if flags.iter().any(|flag| matches!(*flag, "--help" | "-h" | "--version"))
            || harness_flags.iter().any(|flag| matches!(*flag, "--list" | "--help" | "-h"))
        {
            return Mode::Listing;
        }
        if flags.contains(&"--no-run") {
            return Mode::CompilationOnly;
        }
        return Mode::Execution;
    }
    if is_python_launcher(binary) && python_interactive(args) {
        return Mode::Unknown;
    }
    if let Some(args) = pytest_args(binary, args) {
        let flags = pytest_options(args);
        if flags.contains(&"--setup-only") {
            // Fixture setup is side-effectful runtime work, not compilation.
            return Mode::Unknown;
        }
        if flags.iter().any(|flag| {
            matches!(*flag,
            "--collect-only" | "--collectonly" | "--co" | "--setup-plan"
            | "--fixtures" | "--funcargs" | "--fixtures-per-test" | "--help" | "-h" | "--version")
        })
        {
            return Mode::Listing;
        }
        return Mode::Execution;
    }
    if binary == "npm" {
        let options = args.iter().take_while(|arg| arg.as_str() != "--").map(String::as_str).collect::<Vec<_>>();
        if options.iter().any(|arg| matches!(*arg, "--help" | "-h" | "--version" | "-v")) {
            return Mode::Listing;
        }
        if options.iter().any(|arg| *arg == "--if-present" || *arg == "--if-present=true") {
            return Mode::Unknown;
        }
        // npm's --dry-run does not prevent a test script from executing.
        return if matches!(operation, ValidationOperation::Check | ValidationOperation::Lint) {
            Mode::Checking
        } else {
            Mode::Execution
        };
    }
    let has = |flags: &[&str]| args.iter().any(|arg| flags.contains(&arg.as_str()));
    if binary == "just"
        && has(&[
            "--show",
            "-s",
            "--dump",
            "--evaluate",
            "--variables",
            "--groups",
            "--usage",
        ])
    {
        return Mode::Listing;
    }
    if binary == "make" && has(&["--question", "-q"]) || binary == "task" && has(&["--status"]) {
        return Mode::DryRun;
    }
    // Forwarding wrappers retain the lint operation, so mutation flags must
    // not depend on the outer executable being Cargo.
    if operation == ValidationOperation::Lint && has(&["--fix", "--write"]) {
        return Mode::Mutation;
    }
    if binary == "go" && args.first().is_some_and(|arg| arg == "test") {
        return go_test_options(&args[1..]).mode();
    }
    if matches!(binary, "gradle" | "gradlew") {
        if has(&["--version", "-v", "--help", "-h"]) {
            return Mode::Listing;
        }
        if args.iter().any(|arg| {
            matches!(arg.as_str(), "-x" | "--exclude-task")
                || arg.starts_with("--exclude-task=")
                || (arg.starts_with("-x") && arg.len() > 2)
        }) {
            return Mode::Unknown;
        }
    }
    if has(&["--dry-run", "--dry", "--dryrun"])
        || matches!(binary, "just" | "make" | "task") && has(&["-n"])
        || matches!(binary, "gradle" | "gradlew") && has(&["-m"])

    {
        return Mode::DryRun;
    }
    if has(&[
        "--list",
        "--list-tests",
        "--listTests",
        "--collect-only",
        "--co",
        "--summary",
    ]) {
        return Mode::Listing;
    }
    if has(&["--no-run"]) {
        return Mode::CompilationOnly;
    }
    if matches!(binary, "cargo" | "cargo-real")
        && let Ok(Some(index)) = cargo_subcommand_index(args)
    {
        match args[index].as_str() {
            "fmt" => {
                return if has(&["--check"]) {
                    Mode::Checking
                } else {
                    Mode::Mutation
                };
            }
            "clippy" if has(&["--fix"]) => return Mode::Mutation,
            "fuzz" => {
                return match args.get(index + 1).map(String::as_str) {
                    Some("run") => Mode::Execution,
                    Some("list") => Mode::Listing,
                    Some("build") => Mode::CompilationOnly,
                    Some("init" | "add" | "cmin" | "tmin" | "fmt") => Mode::Mutation,
                    _ => Mode::Unknown,
                };
            }
            _ => {}
        }
    }
    if matches!(
        operation,
        ValidationOperation::Check | ValidationOperation::Lint
    ) {
        Mode::Checking
    } else {
        Mode::Execution
    }
}

pub(super) fn recognize_operations(binary: &str, args: &[String]) -> (Vec<ValidationOperation>, bool) {
    match binary {
        "cargo" | "cargo-real" => cargo_operations(args),
        "pytest" => (
            (!pytest_info_only(&pytest_options(args)))
                .then_some(ValidationOperation::Test)
                .into_iter()
                .collect(),
            false,
        ),
        "vitest" | "jest" => (
            if args
                .iter()
                .any(|arg| matches!(arg.as_str(), "--help" | "-h" | "--version"))
            {
                Vec::new()
            } else {
                vec![ValidationOperation::Test]
            },
            false,
        ),
        binary if is_python_launcher(binary) => {
            (python_operation(args).into_iter().collect(), false)
        }
        "dotnet" | "go" => (
            args.first()
                .is_some_and(|argument| argument.eq_ignore_ascii_case("test"))
                .then_some(ValidationOperation::Test)
                .into_iter()
                .collect(),
            false,
        ),
        "mvn" | "mvnw" | "gradle" | "gradlew" => (
            jvm_test_operation(binary, args).into_iter().collect(),
            false,
        ),
        "git" | "node" | "tsc" | "vue-tsc" | "eslint" | "prettier" => (
            super::static_checks::operation(binary, args).into_iter().collect(),
            false,
        ),
        "npm" | "pnpm" | "yarn" | "bun" => {
            let operations = node_operations(binary, args);
            // Script names describe intent, not their repository-owned bodies.
            let opaque = !operations.is_empty();
            (operations, opaque)
        }
        "just" | "make" | "task" => {
            let (operations, unclassified) = wrapper_operations(binary, args);
            let opaque = unclassified || !operations.is_empty();
            (operations, opaque)
        }
        _ => (Vec::new(), false),
    }
}

fn cargo_operations(args: &[String]) -> (Vec<ValidationOperation>, bool) {
    let subcommand_index = match cargo_subcommand_index(args) {
        Ok(Some(index)) => index,
        Ok(None) => return (Vec::new(), false),
        Err(()) => return (Vec::new(), true),
    };
    let subcommand = args[subcommand_index].to_ascii_lowercase();
    let operation = if subcommand == "nextest" {
        args.get(subcommand_index + 1)
            .filter(|argument| {
                argument.eq_ignore_ascii_case("run") || argument.eq_ignore_ascii_case("list")
            })
            .map(|_| ValidationOperation::Test)
    } else {
        cargo_operation(&subcommand)
    };
    let mut operations = operation.into_iter().collect::<Vec<_>>();
    if subcommand == "bench"
        && let Some(separator) = args.iter().position(|arg| arg == "--")
        && option_flags(&args[separator + 1..], LIBTEST_VALUE_OPTIONS).contains(&"--test")
    {
        operations.push(ValidationOperation::Test);
    }
    (operations, false)
}

#[derive(Default)]
pub(super) struct GoTestOptions<'a> {
    run: Option<&'a str>,
    bench: Option<&'a str>,
    fuzz: Option<&'a str>,
    list: Option<&'a str>,
    custom_executor: bool,
    uncertain: bool,
    pub(super) help: bool,
    dry_run: bool,
    compile_only: bool,
}

impl GoTestOptions<'_> {
    fn has_known_execution_envelope(&self) -> bool {
        !self.uncertain && !self.custom_executor
    }

    fn has_fuzz_request(&self) -> bool {
        self.fuzz.is_some_and(|value| !value.is_empty())
    }

    pub(super) fn is_benchmark_only(&self) -> bool {
        self.run == Some("^$")
            && self.bench.is_some_and(|value| !value.is_empty())
            && !self.has_fuzz_request()
    }

    pub(super) fn mode(&self) -> ValidationExecutionMode {
        use ValidationExecutionMode as Mode;
        if !self.has_known_execution_envelope() {
            Mode::Unknown
        } else if self.help || self.list.is_some_and(|value| !value.is_empty()) {
            Mode::Listing
        } else if self.dry_run {
            Mode::DryRun
        } else if self.compile_only {
            Mode::CompilationOnly
        } else {
            Mode::Execution
        }
    }
}

pub(super) fn go_test_options(args: &[String]) -> GoTestOptions<'_> {
    let mut options = GoTestOptions::default();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if !arg.starts_with('-') {
            // Packages can precede or follow known Go test flags.
            continue;
        }
        let raw = arg.strip_prefix("--").unwrap_or(&arg[1..]);
        let (raw, inline) = raw
            .split_once('=')
            .map_or((raw, None), |(flag, value)| (flag, Some(value)));
        let (flag, test_alias) = raw
            .strip_prefix("test.")
            .map_or((raw, false), |name| (name, true));
        match flag {
            // Go's test.* aliases update the same effective flag values.
            "run" | "bench" | "fuzz" | "list" | "benchtime" | "blockprofile"
            | "blockprofilerate" | "count" | "coverprofile" | "cpu" | "cpuprofile"
            | "fuzzminimizetime" | "fuzztime" | "memprofile" | "memprofilerate"
            | "mutexprofile" | "mutexprofilefraction" | "outputdir" | "parallel"
            | "shuffle" | "skip" | "timeout" | "trace" => {
                let Some(value) = inline.or_else(|| args.next()) else {
                    options.uncertain = true;
                    break;
                };
                match flag {
                    "run" => options.run = Some(value),
                    "bench" => options.bench = Some(value),
                    "fuzz" => options.fuzz = Some(value),
                    "list" => options.list = Some(value),
                    _ => {}
                }
            }
            "exec" | "o" | "asmflags" | "buildmode" | "compiler" | "covermode" | "coverpkg"
            | "gcflags" | "gccgoflags" | "installsuffix" | "ldflags" | "mod" | "modfile"
            | "overlay" | "p" | "pgo" | "tags" | "toolexec" if !test_alias => {
                options.custom_executor |= matches!(flag, "exec" | "toolexec");
                if inline.or_else(|| args.next()).is_none() {
                    options.uncertain = true;
                    break;
                }
            }
            "h" | "help" if !test_alias && inline.is_none() => {
                options.help = true;
                break;
            }
            "benchmem" | "failfast" | "fullpath" | "short" | "v" => {}
            "a" | "asan" | "c" | "cover" | "json" | "msan" | "n" | "race" | "trimpath"
            | "work" | "x" if !test_alias => {
                let enabled = match inline {
                    None | Some("1" | "t" | "T" | "TRUE" | "true" | "True") => true,
                    Some("0" | "f" | "F" | "FALSE" | "false" | "False") => false,
                    _ => {
                        options.uncertain = true;
                        break;
                    }
                };
                match flag {
                    "n" => options.dry_run = enabled,
                    "c" => options.compile_only = enabled,
                    _ => {}
                }
            }
            _ => {
                // --, -args and unmodeled flags can forward arguments directly
                // to the test binary. They cannot prove benchmark-only work.
                options.uncertain = true;
                break;
            }
        }
    }
    options
}

fn cargo_operation(argument: &str) -> Option<ValidationOperation> {
    match argument.to_ascii_lowercase().as_str() {
        "test" | "t" => Some(ValidationOperation::Test),
        "check" | "c" => Some(ValidationOperation::Check),
        "clippy" | "fmt" => Some(ValidationOperation::Lint),
        "bench" => Some(ValidationOperation::Bench),
        "fuzz" => Some(ValidationOperation::Fuzz),
        _ => None,
    }
}

fn python_operation(args: &[String]) -> Option<ValidationOperation> {
    let (module, tail) = python_module(args)?;
    match module {
        "pytest" if !pytest_info_only(&pytest_options(tail)) => Some(ValidationOperation::Test),
        "unittest" if !unittest_info_only(tail) => Some(ValidationOperation::Test),
        _ => None,
    }
}

#[derive(Default)]
struct MavenTestOptions {
    listing: bool,
    ignores_failures: bool,
    skip_test_compilation: bool,
    skip_unit_tests: bool,
}

fn maven_test_options(args: &[String]) -> MavenTestOptions {
    let mut options = MavenTestOptions::default();
    let mut fail_never = false;
    let mut ignore_test_failures = false;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(flag, value)| (flag, Some(value)));
        let property = match flag {
            "-D" | "--define" => inline.or_else(|| args.next()),
            _ if arg.starts_with("-D") => Some(&arg[2..]),
            _ => {
                options.listing |= matches!(flag, "--help" | "-h" | "--version" | "-v");
                fail_never |= matches!(flag, "--fail-never" | "-fn");
                if inline.is_none() {
                    for _ in 0..runner_option_value_count("mvn", flag) {
                        let _ = args.next();
                    }
                }
                continue;
            }
        };
        let Some(property) = property else { break; };
        // Bare definitions are true, and later user definitions replace earlier ones.
        let (name, value) = property.split_once('=').unwrap_or((property, "true"));
        let enabled = value.eq_ignore_ascii_case("true");
        match name {
            "maven.test.skip" => options.skip_test_compilation = enabled,
            "skipTests" => options.skip_unit_tests = enabled,
            "maven.test.failure.ignore" => ignore_test_failures = enabled,
            _ => {}
        }
    }
    options.ignores_failures = fail_never || ignore_test_failures;
    options
}

pub(super) fn maven_may_run_integration_tests(task: &str) -> bool {
    matches!(task, "pre-integration-test" | "integration-test" | "post-integration-test"
        | "verify" | "install" | "deploy")
}

pub(super) fn jvm_task_names<'a>(binary: &'a str, args: &'a [String]) -> impl Iterator<Item = &'a str> {
    let mut args = args.iter();
    let mut options = true;
    std::iter::from_fn(move || {
        loop {
            let argument = args.next()?.as_str();
            if options && argument == "--" {
                options = false;
                continue;
            }
            if argument.starts_with('-') {
                if options {
                    for _ in 0..runner_option_value_count(binary, argument) {
                        args.next()?;
                    }
                }
                continue;
            }
            return argument.rsplit(':').next();
        }
    })
}

fn jvm_test_operation(binary: &str, args: &[String]) -> Option<ValidationOperation> {
    jvm_task_names(binary, args)
        .any(|task| task.eq_ignore_ascii_case("test"))
        .then_some(ValidationOperation::Test)
}

fn node_operations(binary: &str, args: &[String]) -> Vec<ValidationOperation> {
    let Some(command_index) = node_command_index(binary, args) else {
        return Vec::new();
    };
    let command = args[command_index].to_ascii_lowercase();
    if command == "test" {
        return vec![ValidationOperation::Test];
    }
    if matches!(command.as_str(), "run" | "run-script") {
        return args[command_index + 1..]
            .iter()
            .find(|selector| selector.as_str() != "--" && !selector.starts_with('-'))
            .map_or_else(Vec::new, |selector| selector_operations(selector));
    }
    if binary == "yarn" && command == "workspace" {
        return args
            .get(command_index + 2..)
            .unwrap_or_default()
            .iter()
            .position(|argument| argument.eq_ignore_ascii_case("run"))
            .and_then(|run_offset| args.get(command_index + 3 + run_offset))
            .map_or_else(Vec::new, |selector| selector_operations(selector));
    }
    if matches!(binary, "pnpm" | "yarn" | "bun") {
        return selector_operations(&command);
    }
    Vec::new()
}

fn wrapper_operations(binary: &str, args: &[String]) -> (Vec<ValidationOperation>, bool) {
    let mut operations = Vec::new();
    let mut has_unclassified_targets = false;
    let mut index = 0;
    while let Some(selector) = args.get(index) {
        let value_count = runner_option_value_count(binary, selector);
        if value_count > 0 {
            index += value_count + 1;
            continue;
        }
        if selector == "--" || selector.starts_with('-') || selector.contains('=') {
            index += 1;
            continue;
        }
        let found = exact_selector_operations(selector);
        if found.is_empty() {
            has_unclassified_targets = true;
        } else {
            extend_unique(&mut operations, found);
        }
        index += 1;
    }
    (operations, has_unclassified_targets)
}

fn exact_selector_operations(selector: &str) -> Vec<ValidationOperation> {
    match selector.to_ascii_lowercase().as_str() {
        "test" | "tests" | "testing" => vec![ValidationOperation::Test],
        "check" | "checks" => vec![ValidationOperation::Check],
        "lint" | "lints" | "clippy" => vec![ValidationOperation::Lint],
        "bench" | "benchmark" | "benchmarks" => vec![ValidationOperation::Bench],
        "fuzz" | "fuzzing" => vec![ValidationOperation::Fuzz],
        _ => Vec::new(),
    }
}

pub(super) fn selector_operations(selector: &str) -> Vec<ValidationOperation> {
    let mut operations = Vec::new();
    for component in selector
        .to_ascii_lowercase()
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|component| !component.is_empty())
    {
        let operation = match component {
            "test" | "tests" | "testing" => Some(ValidationOperation::Test),
            "check" | "checks" => Some(ValidationOperation::Check),
            "lint" | "lints" | "clippy" | "fmt" | "format" => Some(ValidationOperation::Lint),
            "bench" | "benchmark" | "benchmarks" => Some(ValidationOperation::Bench),
            "fuzz" | "fuzzing" => Some(ValidationOperation::Fuzz),
            _ => None,
        };
        if let Some(operation) = operation
            && !operations.contains(&operation)
        {
            operations.push(operation);
        }
    }
    operations
}

fn extend_unique(operations: &mut Vec<ValidationOperation>, additional: Vec<ValidationOperation>) {
    for operation in additional {
        if !operations.contains(&operation) {
            operations.push(operation);
        }
    }
}
