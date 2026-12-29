//! Owns what a Cargo command does.

use super::CommandClass as Class;
use super::asks_about_itself;
use crate::launch::arguments::cargo_option_args;
use crate::launch::arguments::cargo_subcommand_index;
use crate::launch::arguments::cargo_words;
use crate::launch::arguments::option_words;
use crate::launch::program_name;

/// The options of the test programs that Cargo builds which take a value.
const HARNESS_VALUE_OPTIONS: &[&str] =
    &["--skip", "--logfile", "--format", "--color", "--test-threads", "--shuffle-seed"];

pub(super) fn class(args: &[String]) -> Class {
    let index = match cargo_subcommand_index(args) {
        Ok(Some(index)) => index,
        Ok(None) => return Class::Utility,
        // `cargo -Vv` has no subcommand that an unknown option could hide.
        Err(()) if args.iter().all(|arg| arg.starts_with('-')) => return Class::Utility,
        Err(()) => return Class::Run,
    };
    let tail = &args[index + 1..];
    // Up to `--` or to the arguments of the program that `run` starts.
    let own = cargo_option_args(args, index).get(index + 1..).unwrap_or_default();
    if own.iter().any(|arg| arg == "--help" || arg == "-h") {
        return Class::Utility;
    }
    let changes = || own.iter().any(|arg| arg == "--apply" || arg == "--fix" || arg.starts_with("--fix="));
    let verb = own.first().map(String::as_str);
    match args[index].as_str() {
        "check" | "c" | "doc" | "rustdoc" => Class::Compilation,
        "build" | "b" | "rustc" => Class::Build,
        // It builds the program and only asks it for its help.
        "run" | "r" if asks_about_itself(&tail[own.len()..]) => Class::Build,
        "clippy" | "shear" | "deny" | "audit" | "kda" | "machete" | "udeps" => {
            if changes() { Class::Tooling } else { Class::Checks }
        }
        "fmt" => if tail.iter().any(|arg| arg == "--check") { Class::Checks } else { Class::Tooling },
        "test" | "t" | "bench" => test_class(own, tail),
        "nextest" => match verb {
            Some("run" | "r") => test_class(own, tail),
            Some("list") => Class::Checks,
            Some("archive") => Class::Compilation,
            _ => Class::Utility,
        },
        "fuzz" => match verb {
            Some("run" | "coverage") => Class::Tests,
            Some("build" | "check") => Class::Compilation,
            Some("list") => Class::Utility,
            _ => Class::Tooling,
        },
        "miri" => match verb {
            Some("test" | "nextest") => test_class(own, tail),
            Some("run") => Class::Run,
            _ => Class::Tooling,
        },
        "llvm-cov" => match verb {
            Some("report" | "show-env") => Class::Utility,
            Some("clean") => Class::Tooling,
            Some("run") => Class::Run,
            _ => test_class(own, tail),
        },
        "help" | "version" | "metadata" | "tree" | "locate-project" | "pkgid" | "search" | "info"
        | "report" | "read-manifest" => Class::Utility,
        "fix" | "update" | "add" | "remove" | "install" | "uninstall" | "fetch" | "vendor" | "clean"
        | "new" | "init" | "publish" | "package" | "login" | "logout" | "yank" | "owner"
        | "generate-lockfile" => Class::Tooling,
        // `run`, an alias or a plugin that starts whatever it is made for.
        _ => Class::Run,
    }
}

/// `cargo-clippy` and its kind, started without Cargo.
pub(super) fn plugin_class(subcommand: &str, args: &[String]) -> Option<Class> {
    if !matches!(subcommand, "nextest" | "llvm-cov" | "miri" | "clippy" | "shear" | "fmt" | "fuzz" | "deny" | "audit" | "kda") {
        return None;
    }
    // Cargo repeats the subcommand when it starts a plugin.
    let tail = if args.first().is_some_and(|arg| arg == subcommand) { &args[1..] } else { args };
    Some(class(&[&[subcommand.to_owned()], tail].concat()))
}

/// What a test program that Cargo builds does.
pub(super) fn harness_class(args: &[String]) -> Class {
    let mut words = option_words(args, |flag| HARNESS_VALUE_OPTIONS.contains(&flag));
    let lists = words.any(|(word, _)| matches!(word, "--list" | "--help" | "-h"));
    if lists { Class::Checks } else { Class::Tests }
}

/// `deps\parser-0123456789abcdef.exe`, where Cargo puts test programs.
pub(super) fn is_test_program(program: &str) -> bool {
    let mut parts = program.rsplit(['/', '\\']);
    let name = parts.next().map(program_name).unwrap_or_default();
    let hash = name.rsplit_once('-').map_or("", |(_, hash)| hash);
    parts.next().is_some_and(|folder| folder.eq_ignore_ascii_case("deps"))
        && hash.len() == 16
        && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn test_class(own: &[String], tail: &[String]) -> Class {
    let harness = tail.iter().position(|arg| arg == "--").map_or(&[][..], |at| &tail[at + 1..]);
    if harness_class(harness) == Class::Checks {
        Class::Checks
    } else if cargo_words(own).any(|(word, _)| word == "--no-run") {
        Class::Compilation
    } else {
        Class::Tests
    }
}
