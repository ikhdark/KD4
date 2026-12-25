//! Owns whether a command line is only a check.

/// A negative filter, never a source of behavioral proof. An opaque launcher
/// cannot lend its own success to an unknown child. Where the command owner has
/// already resolved a wrapper, classify its actual leaves instead of parsing
/// shell text or guessing from an executable name embedded in an argument.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandScope {
    Compilation,
    Syntax,
    StaticAnalysis,
    Git,
    Launcher,
    /// Cargo asked about packages or itself, without building anything.
    CargoQuery,
    /// Cargo builds repository code and runs it.
    CargoRun,
    /// A language runtime given a script or inline code.
    Interpreter,
    Unclassified,
}

pub fn check_only(program: &str, args: &[String]) -> bool {
    use CommandScope::*;

    match command_scope(program, args) {
        Compilation | Syntax | StaticAnalysis | Git | Launcher | CargoQuery => true,
        CargoRun | Interpreter | Unclassified => false,
    }
}

/// The lowercase name a program path starts, without a Windows program extension.
pub(crate) fn tool_name(program: &str) -> String {
    let name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .trim_end_matches(['.', ' '])
        .to_ascii_lowercase();
    match name.rsplit_once('.') {
        Some((stem, "exe" | "cmd" | "bat" | "com")) => stem.to_owned(),
        _ => name,
    }
}

pub(crate) fn is_cargo(tool: &str) -> bool {
    matches!(tool, "cargo" | "cargo-real")
}

/// Whether a Cargo verb builds repository code and then runs it.
pub(crate) fn cargo_verb_runs(verb: &str) -> bool {
    cargo_verb_tests(verb) || matches!(verb, "run" | "r" | "fuzz")
}

fn cargo_verb_tests(verb: &str) -> bool {
    matches!(verb, "bench" | "test" | "t" | "nextest")
}

fn is_python(tool: &str) -> bool {
    tool == "py"
        || tool
            .strip_prefix("python")
            .is_some_and(|suffix| suffix.bytes().all(|c| c.is_ascii_digit() || c == b'.'))
}

pub(crate) fn is_interpreter(tool: &str) -> bool {
    is_python(tool) || matches!(tool, "node" | "deno" | "bun" | "ruby" | "php" | "lua")
}

pub fn command_scope(program: &str, args: &[String]) -> CommandScope {
    use CommandScope::*;

    let tool = tool_name(program);
    let tool = tool.as_str();
    let first = args.first().map(String::as_str);
    match tool {
        "git" | "git-diff" | "git-status" | "git-log" | "git-show" | "git-rev-parse" => Git,
        _ if is_cargo(tool) => cargo_scope(args),
        "rustc" | "rustdoc" | "tsc" | "vue-tsc" | "javac" | "kotlinc" | "cl" | "clang"
        | "clang++" | "clang-cl" | "cc" | "c++" | "gcc" | "g++" | "csc" | "msbuild" | "ninja"
        | "sccache" | "ccache" => Compilation,
        "rustfmt" | "cargo-fmt" | "cargo-clippy" | "clippy-driver" | "cargo-shear" | "eslint"
        | "prettier" | "mypy" | "pyright" | "pylint" | "ruff" | "shellcheck" | "jsonlint" => {
            StaticAnalysis
        }
        "node" => node_scope(args),
        "deno" if matches!(first, Some("check" | "compile")) => Compilation,
        "go" if matches!(first, Some("build" | "install" | "compile")) => Compilation,
        "go" if first == Some("vet") => StaticAnalysis,
        "go" if first.is_some_and(|arg| arg.starts_with("-C")) => Launcher,
        "dotnet" if matches!(first, Some("build" | "publish" | "msbuild")) => Compilation,
        "cmake" if first == Some("--build") => Compilation,
        _ if is_python(tool) => python_scope(args),
        "just" | "make" | "task" | "npm" | "pnpm" | "yarn" | "bun" => {
            let target = match first {
                Some("run" | "run-script") => args.get(1).map(String::as_str),
                _ => first,
            };
            match target {
                Some(
                    "build" | "compile" | "check-lane" | "release-lane" | "test-compile"
                    | "typecheck" | "type-check" | "tsc",
                ) => Compilation,
                Some("check" | "lint" | "fmt-check" | "clippy") => StaticAnalysis,
                Some("exec" | "x" | "dlx" | "run-lane") => Launcher,
                _ if tool == "bun" => Interpreter,
                // A package script, recipe or command selected after global
                // options is not an authenticated application identity.
                _ => Launcher,
            }
        }
        // Decode shells and execution wrappers only in the native command
        // owner. The wrapper itself is not the bound application's identity.
        "env" | "exec" | "command" | "time" | "rustup" | "uv" | "npx" | "bunx" | "powershell"
        | "pwsh" | "cmd" | "sh" | "bash" | "zsh" => Launcher,
        _ if is_interpreter(tool) => Interpreter,
        _ => Unclassified,
    }
}

fn cargo_scope(args: &[String]) -> CommandScope {
    use CommandScope::*;

    // Stop at the verb. A package named "check" or "cargo run -- build" is
    // not a compilation. Never use this exclusion to mint a Cargo receipt.
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--config" | "--color" => {
                let _ = args.next();
            }
            flag if flag
                .strip_prefix('-')
                .is_some_and(|flags| matches!(flags.trim_start_matches(['q', 'v']), "C" | "Z")) =>
            {
                let _ = args.next();
            }
            "--version" | "-V" => return CargoQuery,
            arg if arg.starts_with(['+', '-']) => {}
            "build" | "b" | "check" | "c" | "rustc" | "rustdoc" | "doc" => return Compilation,
            "clippy" | "fmt" | "shear" | "fix" => return StaticAnalysis,
            "metadata" | "tree" | "fetch" | "update" | "search" | "info" | "clean" | "add"
            | "remove" | "vendor" | "pkgid" => return CargoQuery,
            verb if cargo_verb_tests(verb)
                && args.by_ref()
                    .take_while(|arg| *arg != "--")
                    .any(|arg| arg == "--no-run") => return Compilation,
            verb if cargo_verb_runs(verb) => return CargoRun,
            _ => return Launcher,
        }
    }
    Launcher
}

fn node_scope(args: &[String]) -> CommandScope {
    use CommandScope::*;

    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--check" | "-c" => return Syntax,
            "--" => return args.next().map_or(Interpreter, node_script),
            "-" | "-e" | "--eval" | "-p" | "--print" => break,
            "--run" => return Launcher,
            flag if flag.starts_with("--run=") => return Launcher,
            "--require"
            | "-r"
            | "--import"
            | "--loader"
            | "--experimental-loader"
            | "--env-file"
            | "--env-file-if-exists"
            | "--input-type"
            | "--conditions"
            | "-C" => {
                let _ = args.next();
            }
            flag if flag.starts_with('-') => {}
            script => return node_script(script),
        }
    }
    Interpreter
}

fn node_script(script: &str) -> CommandScope {
    // Script options after this position belong to the application.
    let script = script.to_ascii_lowercase();
    let path = std::path::Path::new(&script);
    if path.ends_with("node_modules/typescript/bin/tsc")
        || path.ends_with("node_modules/typescript/lib/tsc.js")
        || path.ends_with("node_modules/.bin/tsc")
    {
        CommandScope::Compilation
    } else if path.ends_with("node_modules/eslint/bin/eslint.js")
        || path.ends_with("node_modules/prettier/bin/prettier.cjs")
        || path.ends_with("node_modules/prettier/bin-prettier.js")
    {
        CommandScope::StaticAnalysis
    } else {
        CommandScope::Interpreter
    }
}

fn python_scope(args: &[String]) -> CommandScope {
    use CommandScope::*;

    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--" | "-" => break,
            "-W" | "-X" | "--check-hash-based-pycs" => {
                let _ = args.next();
            }
            flags if let Some(flags) = flags.strip_prefix('-') => {
                let operand = flags.trim_start_matches(|c| "bBdEiIOPqsSuvx".contains(c));
                if operand.starts_with('c') {
                    break;
                }
                if let Some(module) = operand.strip_prefix('m') {
                    let module = if module.is_empty() {
                        args.next()
                    } else {
                        Some(module)
                    };
                    return match module {
                        Some("py_compile" | "compileall") => Compilation,
                        Some("json.tool") => Syntax,
                        Some("mypy" | "pylint" | "ruff") => StaticAnalysis,
                        _ => Interpreter,
                    };
                }
            }
            script => {
                if std::path::Path::new(script).ends_with("scripts/build/rust_build_status.py") {
                    return Launcher;
                }
                break;
            }
        }
    }
    Interpreter
}
