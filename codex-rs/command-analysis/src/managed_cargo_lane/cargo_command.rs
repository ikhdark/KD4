//! Owns the meaning of a Cargo subcommand.

use codex_shell_command::validation::cargo_global_option_takes_value;
use codex_shell_command::validation::cargo_option;
use codex_shell_command::validation::cargo_option_args;

use crate::command_syntax::program_name;

pub(super) fn is_cargo_program(program: &str) -> bool {
    let name = program_name(program);
    name.eq_ignore_ascii_case("cargo") || name.eq_ignore_ascii_case("cargo-real")
}

/// Classification for direct launches only. Never persist arbitrary alias,
/// plugin or user-supplied option strings in diagnostics.
pub fn cargo_operation(argv: &[String]) -> Option<&'static str> {
    let (program, args) = argv.split_first()?;
    if !is_cargo_program(program) { return None; }
    Some(match cargo_subcommand(args).map(|(_, name)| name) {
        Some("check" | "c") => "check",
        Some("build" | "b") => "build",
        Some("run" | "r") => "run",
        Some("rustc") => "rustc",
        Some("clippy") => "clippy",
        Some("metadata") => "metadata",
        Some("tree") => "tree",
        Some("doc" | "d") => "doc",
        _ => "other",
    })
}

/// Explicit source/manifest edits are distinct from compilation artifacts.
/// Use Cargo's argument boundaries; a plugin operand is not a subcommand.
pub(crate) fn requests_source_changes(argv: &[String]) -> bool {
    let Some((program, args)) = argv.split_first() else { return false };
    if !is_cargo_program(program) { return false; }
    let Some((index, name)) = cargo_subcommand(args) else { return false };
    let options = cargo_option_args(args, index);
    if options.iter().any(|arg| matches!(arg.as_str(), "--help" | "-h" | "--version" | "-V" | "--dry-run")) {
        return false;
    }
    match name {
        "fix" | "add" | "remove" | "rm" | "init" | "new" | "update" | "generate-lockfile" | "vendor" => true,
        "clippy" => options.iter().skip(index + 1).any(|arg| arg == "--fix"),
        "fmt" => !args.iter().any(|arg| arg == "--check"),
        _ => false,
    }
}

pub(super) fn raw_build(argv: &[String]) -> bool {
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    if !is_cargo_program(program) {
        return false;
    }
    let Some((index, subcommand)) = cargo_subcommand(args) else {
        return false;
    };
    let args = cargo_option_args(args, index);
    // Unlike the global version flag, install --version selects the crate.
    if args.iter().enumerate().any(|(position, arg)| {
        matches!(arg.as_str(), "--help" | "-h" | "-V")
            || arg == "--version" && (position < index || subcommand != "install")
    }) {
        return false;
    }
    // nextest list compiles too; `cargo test --no-run/-- --list` also compiles.
    if subcommand == "nextest"
        && args
            .iter()
            .any(|arg| arg == "--binaries-metadata" || arg.starts_with("--binaries-metadata="))
    {
        return false;
    }
    // Unknown aliases/plugins may build; do not infer read-only from their name.
    // The existing fmt exception applies only after alias resolution for
    // direct commands; opaque envelopes remain conservative.
    cargo_builtin_touches_artifacts(subcommand).unwrap_or(subcommand != "fmt")
}

pub(super) fn cargo_subcommand(args: &[String]) -> Option<(usize, &str)> {
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        if arg == "--" {
            return None;
        }
        let (key, inline) = cargo_option(arg);
        // Subcommand options may precede an alias's subcommand here: admission
        // must still find the build that follows them.
        if inline.is_none() && (cargo_global_option_takes_value(key)
            || matches!(key, "--manifest-path" | "--target-dir"))
        {
            index += 2;
        } else if arg.starts_with(['-', '+']) {
            index += 1;
        } else {
            return Some((index, arg));
        }
    }
    None
}

pub(super) fn cargo_builtin(name: &str) -> bool {
    cargo_builtin_touches_artifacts(name).is_some()
}

fn cargo_builtin_touches_artifacts(name: &str) -> Option<bool> {
    // Built-ins cannot be redefined. Package/publish can compile to verify a
    // package (and package writes artifacts); clean mutates the build tree.
    // Non-building commands may still change manifests, caches or credentials.
    Some(match name {
        "bench" | "build" | "check" | "clean" | "doc" | "fix" | "install" | "package"
        | "publish" | "run" | "rustc" | "rustdoc" | "test" => true,
        "add" | "config" | "fetch" | "generate-lockfile" | "help" | "info" | "init"
        | "locate-project" | "login" | "logout" | "metadata" | "new" | "owner" | "pkgid"
        | "read-manifest" | "remove" | "report" | "search" | "tree" | "uninstall" | "update"
        | "vendor" | "verify-project" | "version" | "yank" => false,
        // Shorthands and external commands may be redefined by Cargo aliases.
        _ => return None,
    })
}
