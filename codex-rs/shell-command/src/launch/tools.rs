//! What a tool does with its arguments, whatever shell or wrapper starts it.

mod cargo;
mod compilers;
mod git;
mod java;
mod languages;
mod make;
mod named;
mod node;
mod python;
mod runners;
mod servers;
mod system;
mod watching;

use super::CommandClass;
use super::is_execution_wrapper;
use super::is_python_launcher;
use super::package::lists_scripts;
use super::program_name;
use super::test_source::names_test_project;
use super::typescript;
use compilers::COMPILERS;
pub(super) use node::is_own_command;
pub(super) use make::selected_recipes;
pub(super) use node::kept_tool;
pub(super) use node::known_package_tool;
pub use node::node_package_tool;
pub(super) use python::is_known_module;
pub(super) use runners::passed_command;
pub use servers::AppServer;
pub use servers::app_server;
pub use servers::served_script;
pub use system::is_browser;
pub use system::Starter;
pub use system::is_network_client;
pub use system::is_shell;
pub use system::is_shell_script;
pub use system::starter;
pub use watching::follows_changes;

const TYPESCRIPT: &[&str] = &["tsc", "vue-tsc"];
const TYPE_CHECKERS: &[&str] = &["mypy", "pyright", "basedpyright", "svelte-check", "flow"];
const LINTERS: &[&str] = &[
    "actionlint", "ajv", "bandit", "biome", "clang-tidy", "codespell", "cppcheck", "cpplint", "depcheck",
    "eslint", "flake8", "golangci-lint", "hadolint", "invoke-scriptanalyzer", "jsonlint", "knip", "ktlint",
    "luacheck", "markdownlint", "markdownlint-cli2", "oxlint", "phpstan", "pre-commit", "psalm", "pycodestyle", "pydocstyle",
    "pyflakes", "pylint", "rubocop", "shellcheck", "sqlfluff", "staticcheck", "stylelint", "test-modulemanifest",
    "typos", "yamllint",
];
const FORMATTERS: &[&str] = &[
    "autopep8", "black", "clang-format", "dprint", "gofmt", "goimports", "isort", "prettier", "ruff",
    "shfmt", "stylua", "taplo", "yapf",
];
/// With these a linter or formatter writes its corrections instead of reporting them.
const WRITE_OPTIONS: &[&str] = &["--fix", "--fix-only", "--write", "-w", "--in-place", "--apply", "--autocorrect"];
const TEST_RUNNERS: &[&str] = &[
    "ava", "bats", "behave", "busted", "ctest", "cypress", "gotestsum", "invoke-pester", "jasmine", "jest", "karma",
    "mocha", "nose2", "nosetests", "nox", "paratest", "pest", "phpunit", "playwright", "rspec", "tap", "tape", "tox",
    "vitest", "vstest.console", "xunit.console",
];
/// As its only argument, one of these asks a program about itself.
const INFORMS: &[&str] = &["--version", "-V", "version", "--help", "-h", "help", "/?"];

/// Whether a path lies where builds leave the programs of a project. The name of such a program says
/// nothing about its work. In an absolute path a folder further up can lie above the project.
pub fn is_built(program: &str) -> bool {
    let path = program.to_ascii_lowercase();
    let is_absolute = path.starts_with(['/', '\\']) || path.get(1..2) == Some(":");
    let folders = path.rsplit(['/', '\\']).skip(1).collect::<Vec<_>>();
    !folders.contains(&"node_modules")
        && folders.iter().enumerate().any(|(at, folder)| match *folder {
            "target" | "debug" | "release" => !is_absolute || at < 4,
            "build" | "dist" | "out" => !is_absolute || at < 2,
            _ => false,
        })
}

/// Whether a command asks a program, or the script that a runtime starts, only for its version or help.
fn asks_about_itself(args: &[String]) -> bool {
    let informs = |arg: &str| INFORMS.contains(&arg);
    match args {
        [only] => informs(only),
        [.., file, last] => {
            let is_started = system::is_script(file) || file.ends_with(".dll") || file.ends_with(".jar");
            last == "--help" || informs(last) && (is_started || args.iter().all(|arg| arg.starts_with('-')))
        }
        [] => false,
    }
}

/// `None` when nothing is known about the program.
pub fn tool_class(program: &str, args: &[String]) -> Option<CommandClass> {
    match class_of_work(program, args) {
        None | Some(CommandClass::Run) if asks_about_itself(args) => Some(CommandClass::Utility),
        Some(_) if args.len() == 1 && asks_about_itself(args) => Some(CommandClass::Utility),
        class => class,
    }
}

fn class_of_work(program: &str, args: &[String]) -> Option<CommandClass> {
    let binary = program_name(program);
    if cargo::is_test_program(program) || is_built(program) && names_test_project(&binary) {
        return Some(cargo::harness_class(args));
    }
    if is_built(program) {
        return Some(CommandClass::Run);
    }
    // The entry file that Node starts is the tool itself.
    if binary == "node" && let Some((tool, tail)) = known_package_tool(args) {
        return tool_class(&tool, tail).or(Some(CommandClass::Run));
    }
    let Some(class) = class_by_name(&binary, args) else {
        return system::class(program, &binary, args);
    };
    // It ends only when it is stopped, so there is no result to wait for.
    if class.is_check() && watching::stays_up(&binary, args) {
        return Some(CommandClass::Run);
    }
    // What follows a program that the tool starts belongs to that program.
    let informs = class != CommandClass::Run && args
        .iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| matches!(arg.as_str(), "--help" | "-h" | "--version"));
    Some(if informs { CommandClass::Utility } else { class })
}

fn class_by_name(binary: &str, args: &[String]) -> Option<CommandClass> {
    use CommandClass::*;

    let has = |flags: &[&str]| args.iter().any(|arg| flags.contains(&arg.as_str()));
    Some(match binary {
        "cargo" | "cargo-real" => cargo::class(args),
        "git" => git::class(args),
        "go" => languages::go_class(args),
        "dotnet" => languages::dotnet_class(args),
        "java" => java::program_class(args),
        "mvn" | "mvnw" | "gradle" | "gradlew" => java::build_class(binary, args),
        "make" | "gmake" | "mingw32-make" | "ninja" => make::class(args),
        "cmake" => make::cmake_class(args),
        "just" => make::just_class(args),
        "node" => node::class(args),
        "npm" | "pnpm" | "yarn" | "bun" => node::project_class(binary, args),
        "deno" => node::deno_class(args),
        "php" => languages::php_class(args)?,
        "pytest" | "py.test" => python::pytest_class(args),
        "playwright" | "cypress" if !has(&["test", "run"]) => Tooling,
        // Its `-l` also rewrites.
        "rustfmt" => match () {
            _ if has(&["--check"]) => Checks,
            _ if has(&["stdout", "--emit=stdout"]) => Utility,
            _ => Tooling,
        },
        _ if let Some(subcommand) = binary.strip_prefix("cargo-") => cargo::plugin_class(subcommand, args)?,
        _ if is_python_launcher(binary) => python::class(args),
        _ if languages::NAMES_ITS_WORK.contains(&binary) => {
            named::class_of_words(args, languages::NAMES_SEVERAL.contains(&binary))
        }
        _ if COMPILERS.contains(&binary) => compilers::class(binary, args),
        _ if TYPE_CHECKERS.contains(&binary) => Compilation,
        _ if TYPESCRIPT.contains(&binary) => typescript::class(args),
        _ if LINTERS.contains(&binary) => {
            let corrects = has(WRITE_OPTIONS) || binary == "rubocop" && has(&["-a", "-A", "-x"]);
            if corrects { Tooling } else { Checks }
        }
        _ if FORMATTERS.contains(&binary) => {
            const ASK: &[&str] = &[
                "check", "lint", "--check", "-c", "--check-only", "--diff", "-d", "--list-different", "-l", "--dry-run", "-n",
            ];
            if has(ASK) && !has(WRITE_OPTIONS) { Checks } else { Tooling }
        }
        _ if TEST_RUNNERS.contains(&binary) => {
            let lists = args.first().is_some_and(|arg| arg == "list")
                || has(&["--list", "--listTests", "--list-tests", "-N", "--show-only", "--dry-run"]);
            if lists { Checks } else { Tests }
        }
        _ => return None,
    })
}

/// What a tool does that a script uses as a package.
pub(super) fn package_class(package: &str) -> Option<CommandClass> {
    const TESTS: &[&str] = &[
        "@jest/globals", "@playwright/test", "bun:test", "doctest", "node:test", "pytest", "unittest", "uvu",
    ];
    const BUILDS: &[&str] = &["@babel/core", "@rspack/core", "@swc/core", "parcel", "@parcel/core", "rolldown", "terser", "vite"];
    match package {
        "typescript" => Some(CommandClass::Compilation),
        "@biomejs/biome" => Some(CommandClass::Checks),
        // Programs use these to do their own work.
        "ajv" | "flow" => None,
        _ if TYPE_CHECKERS.contains(&package) => Some(CommandClass::Compilation),
        _ if BUILDS.contains(&package) || COMPILERS.contains(&package) => Some(CommandClass::Build),
        _ if LINTERS.contains(&package) || FORMATTERS.contains(&package) => Some(CommandClass::Checks),
        _ if TESTS.contains(&package) || TEST_RUNNERS.contains(&package) => Some(CommandClass::Tests),
        _ => None,
    }
}

/// Whether a command starts a program file that its path names, and no known tool. Such a program
/// holds the code that it was built from.
pub fn starts_built_program(program: &str, args: &[String]) -> bool {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let is_native = name.rsplit_once('.').is_none_or(|(_, extension)| extension.eq_ignore_ascii_case("exe"));
    name != program && is_native && (is_built(program) || tool_class(name, args).is_none())
}

/// The known tool behind an interpreter entry point, with its own arguments.
pub fn started_tool<'a>(program: &str, args: &'a [String]) -> Option<(String, &'a [String])> {
    match program_name(program).as_str() {
        "node" => known_package_tool(args),
        python if is_python_launcher(python) => python::started_tool(args),
        _ => None,
    }
}

/// Whether a formatter or linter corrects what it would otherwise report, so that this run
/// settles what an earlier check with it found.
pub fn repairs_its_findings(program: &str, args: &[String]) -> bool {
    let reporting = args
        .iter()
        .filter(|arg| !WRITE_OPTIONS.contains(&arg.as_str()))
        .cloned()
        .chain(["--check", "--verify-no-changes"].map(str::to_owned))
        .collect::<Vec<_>>();
    tool_class(program, args) == Some(CommandClass::Tooling)
        && tool_class(program, &reporting) == Some(CommandClass::Checks)
}

/// Whether it only rewrites the layout of sources, which changes nothing that they do.
pub fn only_formats(program: &str, args: &[String]) -> bool {
    if let Some((tool, tail)) = started_tool(program, args) {
        return only_formats(&tool, tail);
    }
    // These also sort imports or correct what they find.
    const DO_MORE: &[&str] = &["goimports", "isort", "ruff"];
    let binary = program_name(program);
    let command = args.iter().find(|arg| !arg.starts_with(['-', '+'])).map_or("", String::as_str);
    let formats = match binary.as_str() {
        "cargo" | "cargo-real" | "deno" | "zig" => command == "fmt",
        "biome" | "dart" | "ruff" => command == "format",
        _ => binary == "rustfmt" || FORMATTERS.contains(&binary.as_str()) && !DO_MORE.contains(&binary.as_str()),
    };
    formats && tool_class(program, args) == Some(CommandClass::Tooling)
}

/// Shells, wrappers, task runners and package managers. Their name does not tell what runs, so
/// neither their class nor their exit code says anything about one program.
pub fn is_launcher(program: &str) -> bool {
    is_process_wrapper(program) || !is_built(program) && languages::NAMES_ITS_WORK.contains(&program_name(program).as_str())
}

/// A process that only starts other programs. Unlike an opaque command line, a server or builder
/// observed as its own process can do the work itself.
pub fn is_process_wrapper(program: &str) -> bool {
    const WRAPPERS: &[&str] = &[
        "bundle", "bunx", "conda", "corepack", "cross-env", "cross-env-shell", "dotenv", "env-cmd", "gmake",
        "hatch", "just", "lerna", "make", "mingw32-make", "ninja", "npm", "npx", "nx", "pdm", "pipenv",
        "pnpm", "pnpx", "poetry", "rye", "task", "turbo", "uv", "uvx", "yarn",
    ];
    let binary = program_name(program);
    !is_built(program) && (is_execution_wrapper(&binary)
        || lists_scripts(&binary)
        || starter(program) == Some(Starter::Shell)
        || WRAPPERS.contains(&binary.as_str()))
}

/// A build, check, lint or test run that keeps what it writes apart from the sources.
pub fn checks_without_touching_sources(program: &str, args: &[String]) -> bool {
    let binary = program_name(program);
    !is_launcher(program)
        && !COMPILERS.contains(&binary.as_str())
        && (!TYPESCRIPT.contains(&binary.as_str()) || typescript::emits_nothing(args))
        && tool_class(program, args).is_some_and(CommandClass::is_check)
}
