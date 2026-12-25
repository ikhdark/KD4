//! Owns recognition of format commands that do not write.

use super::command_basename;
use super::contains_shell_syntax;

pub(super) fn is_format_only_tokens(tokens: &[String]) -> bool {
    matches!(
        tokens,
        [first, second, ..] if matches!(command_basename(first), "just" | "cargo") && second == "fmt"
    ) || matches!(
        tokens.first().map(|token| command_basename(token)),
        Some("rustfmt" | "prettier")
    )
}

// Use the original argv: neither a path ending in rustfmt.exe nor an option
// recovered by splitting/lowercasing a script proves a stdout-only invocation.
fn is_direct_rustfmt_stdout(command: &[String]) -> bool {
    let [program, args @ ..] = command else {
        return false;
    };
    if !program.eq_ignore_ascii_case("rustfmt") && !program.eq_ignore_ascii_case("rustfmt.exe") {
        return false;
    }
    let mut args = args.iter().map(String::as_str);
    let mut stdout = false;
    let mut skip_children = false;
    while let Some(arg) = args.next() {
        match arg {
            "--emit" if !stdout && args.next() == Some("stdout") => stdout = true,
            "--emit=stdout" if !stdout => stdout = true,
            "--edition" if matches!(args.next(), Some("2015" | "2018" | "2021" | "2024")) => {}
            "--edition=2015" | "--edition=2018" | "--edition=2021" | "--edition=2024" => {}
            // This one override only limits module traversal. A comma-separated
            // list could also change the emit mode; require the complete value.
            "--config" if !skip_children && args.next() == Some("skip_children=true") => {
                skip_children = true;
            }
            "--config=skip_children=true" if !skip_children => skip_children = true,
            // Reject other overrides, --print-config destinations,
            // option terminators, toolchain selectors and unknown options.
            _ if arg.starts_with(['-', '+', '@']) => return false,
            _ => {}
        }
    }
    stdout
}

pub(super) fn is_read_only_format_command(command: &[String], tokens: &[String], direct: bool) -> bool {
    if contains_shell_syntax(command) {
        return false;
    }
    let Some(program) = tokens.first().map(|token| command_basename(token)) else {
        return false;
    };
    // Help and version queries print and exit without formatting any operand.
    // Tokens are lowercased, so `-V` is indistinguishable from verbose `-v`.
    let is_help_or_version = |arg: &String| matches!(arg.as_str(), "--help" | "-h" | "--version");
    match program {
        "prettier" => {
            !tokens
                .iter()
                .any(|arg| matches!(arg.as_str(), "--write" | "-w"))
                && tokens.iter().any(|arg| {
                    matches!(arg.as_str(), "--check" | "-c" | "--list-different" | "-l")
                        || is_help_or_version(arg)
                })
        }
        // Do not let a conflicting --check or help token rescue a rejected emit mode.
        "rustfmt" if tokens.iter().any(|arg| arg == "--emit" || arg.starts_with("--emit=")) => {
            direct && is_direct_rustfmt_stdout(command)
        }
        // A just recipe is user-defined; its --check argument is not proof of
        // read-only behavior. Let the ordinary workspace observation decide.
        "cargo" | "rustfmt" => {
            is_format_only_tokens(tokens)
                && tokens
                    .iter()
                    .any(|arg| arg == "--check" || is_help_or_version(arg))
        }
        _ => false,
    }
}
