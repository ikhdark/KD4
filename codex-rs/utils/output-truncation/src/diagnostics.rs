use std::borrow::Cow;

use super::OutputDiagnosticClass;

/// First line of a Python traceback, in the lower case that classifiers compare in.
pub const PYTHON_TRACEBACK_HEADER: &str = "traceback (most recent call last):";

/// Classifies raw producer output for tools that do not have a stronger native
/// diagnostic signal. Model projection consumes the resulting enum rather than
/// parsing a rendered response.
pub fn classify_diagnostic(command_text: Option<&str>, output_text: &str) -> OutputDiagnosticClass {
    if is_high_signal_diagnostic(command_text, output_text) {
        OutputDiagnosticClass::HighSignal
    } else {
        OutputDiagnosticClass::Normal
    }
}

/// Recognize validation output for diagnostic budgeting and summarization.
/// This heuristic does not grant execution permission or classify side effects.
pub fn looks_like_validation_command(command: &str) -> bool {
    let command = if command.bytes().any(|byte| byte.is_ascii_uppercase()) {
        Cow::Owned(command.to_ascii_lowercase())
    } else {
        Cow::Borrowed(command)
    };
    let words = command.split_ascii_whitespace().collect::<Vec<_>>();
    validation_invocation(&words)
}

fn validation_invocation(mut words: &[&str]) -> bool {
    loop {
        let Some((program, args)) = words.split_first() else {
            return false;
        };
        let program = program.trim_matches(['\'', '"']);
        let program = program.rsplit(['/', '\\']).next().unwrap_or(program);
        let program = program.strip_suffix(".exe").unwrap_or(program);
        // Only inspect executable positions and known launchers. Mentions in echo,
        // file reads, commit messages, or other arguments are not validation runs.
        match (program, args) {
            ("&" | "npx" | "bunx", args)
            | ("uv" | "poetry" | "pipx", ["run", args @ ..])
            | ("pnpm", ["exec", args @ ..]) => {
                words = args;
                continue;
            }
            _ => {}
        }
        if args
            .iter()
            .take_while(|arg| **arg != "--")
            .any(|arg| matches!(*arg, "--help" | "-h" | "--version"))
        {
            return false;
        }
        return match (program, args) {
            ("cargo", args) => {
                let args = if args.first().is_some_and(|arg| arg.starts_with('+')) {
                    &args[1..]
                } else {
                    args
                };
                matches!(
                    args,
                    ["build" | "check" | "test" | "nextest" | "clippy", ..]
                )
            }
            ("rustc" | "pytest" | "vitest" | "tsc" | "eslint" | "ruff" | "mypy", _) => true,
            ("python" | "python3" | "py", args) => {
                // The repository runner is invoked with Python's isolated and
                // no-bytecode flags. They do not change which script runs.
                let first = args
                    .iter()
                    .position(|arg| !matches!(*arg, "-i" | "-b"))
                    .unwrap_or(args.len());
                match &args[first..] {
                    ["-m", "unittest" | "pytest", ..] => true,
                    [script, ..] => {
                        script.rsplit(['/', '\\']).next() == Some("rust_test_runner.py")
                    }
                    _ => false,
                }
            }
            ("just", args) => just_validation_invocation(args),
            ("npm" | "pnpm" | "yarn", ["test" | "build" | "lint" | "typecheck", ..])
            | ("npm" | "pnpm" | "yarn", ["run", "test" | "build" | "lint" | "typecheck", ..])
            | ("dotnet" | "go", ["test", ..])
            | ("node", ["--test", ..]) => true,
            _ => false,
        };
    }
}

fn just_validation_invocation(mut args: &[&str]) -> bool {
    while let Some((arg, rest)) = args.split_first() {
        match *arg {
            "--" => {
                args = rest;
                break;
            }
            "-f" | "--justfile" | "-d" | "--working-directory" => {
                let Some((value, remaining)) = rest.split_first() else {
                    return false;
                };
                args = remaining;
                // The command display can quote a path containing spaces.
                if let Some(quote @ ('\'' | '"')) = value.chars().next()
                    && !value.ends_with(quote)
                {
                    let Some(end) = args.iter().position(|word| word.ends_with(quote)) else {
                        return false;
                    };
                    args = &args[end + 1..];
                }
            }
            "-q" | "--quiet" | "-v" | "--verbose" | "--no-dotenv" => args = rest,
            "--set" => {
                let [_, _, remaining @ ..] = rest else {
                    return false;
                };
                args = remaining;
            }
            value
                if value.starts_with("--justfile=")
                    || value.starts_with("--working-directory=") =>
            {
                args = rest;
            }
            _ => break,
        }
    }
    matches!(
        args,
        [
            "test"
                | "test-fast"
                | "core-test"
                | "core-test-fast"
                | "core-gate"
                | "core-test-lane"
                | "_core-test-lane-reserved"
                | "core-test-parity"
                | "test-lane"
                | "test-lane-main"
                | "test-lane-fast"
                | "test-lane-package"
                | "validate-crate"
                | "validate-crate-focused"
                | "validate-crate-full"
                | "clippy"
                | "clippy-workspace"
                | "clippy-lane"
                | "fmt-check"
                | "fmt-check-fast"
                | "sdk-ts-check"
                | "sdk-python-check"
                | "config-schema-check"
                | "config-schema-protocol-check"
                | "app-server-schema-check"
                | "check"
                | "fix",
            ..,
        ]
    )
}

fn is_high_signal_diagnostic(command_text: Option<&str>, output_text: &str) -> bool {
    if command_text.is_some_and(looks_like_validation_command) {
        return true;
    }

    let mut lines = output_text.lines().peekable();
    while let Some(line) = lines.next() {
        let line = line.trim_start();
        let failure_list = line.eq_ignore_ascii_case("failures:") && {
            while lines.peek().is_some_and(|next| next.trim().is_empty()) {
                lines.next();
            }
            lines
                .peek()
                .is_some_and(|next| next.len() > next.trim_start().len())
        };
        let compiler_error = line.match_indices(':').any(|(index, _)| {
            let (before, after) = line.split_at(index);
            // Rust paths such as serde::de::Error::custom are source text,
            // not diagnostic labels. Keep location-prefixed single colons.
            if before.ends_with(':') || after.starts_with("::") {
                return false;
            }
            let part = before.rsplit(':').next().unwrap_or_default().trim_start();
            part.eq_ignore_ascii_case("error")
                || part.eq_ignore_ascii_case("warning")
                || ["error ts", "error msb"].iter().any(|prefix| {
                    strip_prefix_ascii_case(part, prefix).is_some_and(|code| {
                        !code.is_empty() && code.bytes().all(|byte| byte.is_ascii_digit())
                    })
                })
        });
        let rust_panic = strip_prefix_ascii_case(line, "thread '").is_some_and(|rest| {
            rest.split_once('\'').is_some_and(|(name, message)| {
                !name.is_empty() && strip_prefix_ascii_case(message, " panicked at").is_some()
            })
        });
        if compiler_error
            || rust_panic
            || line.eq_ignore_ascii_case("FAILED")
            || failure_list
            || line.eq_ignore_ascii_case("caused by:")
            || [
                "stack backtrace:",
                PYTHON_TRACEBACK_HEADER,
                "error[e",
                "npm err!",
                "test result: failed",
                "assertionerror",
                "segmentation fault",
            ]
            .iter()
            .any(|prefix| strip_prefix_ascii_case(line, prefix).is_some())
        {
            return true;
        }
    }
    false
}

fn strip_prefix_ascii_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.get(..prefix.len())
        .filter(|start| start.eq_ignore_ascii_case(prefix))
        .map(|_| &text[prefix.len()..])
}
