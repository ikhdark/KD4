//! Owns what the name of a script, recipe or subcommand says about its work.

use super::CommandClass as Class;

/// The first group that shares a word with the name decides.
const NAMES: &[(&[&str], Class)] = &[
    (&["watch"], Class::Run),
    (&["fix", "write"], Class::Tooling),
    // `test:types` and `lint:tests` start no test.
    (&["typecheck", "typegen", "types", "type", "tsc"], Class::Compilation),
    (&["lint", "lints", "linting", "clippy", "vet", "credo", "dialyzer"], Class::Checks),
    (
        &["test", "tests", "testing", "spec", "specs", "e2e", "integration", "unit", "bench", "benchmark",
            "benchmarks", "fuzz", "fuzzing", "coverage"],
        Class::Tests,
    ),
    (&["check", "checks", "verify", "validate", "analyze", "analyse"], Class::Checks),
    (BUILDS, Class::Build),
    (&["run", "start", "dev", "serve", "server", "preview", "debug", "exec", "up"], Class::Run),
    (
        &["fmt", "format", "generate", "gen", "codegen", "install", "publish", "release", "deploy", "clean",
            "update", "upgrade", "migrate", "prune", "setup", "prepare", "pull", "push", "fetch"],
        Class::Tooling,
    ),
];

/// A name that starts with one of these belongs to something that stays up, whatever it is for:
/// `dev:test` is a server for tests.
const SERVERS: &[&str] = &["debug", "preview", "server", "start", "up"];

/// The same, and it picks up the changes of the sources while it does.
pub(super) const FOLLOWERS: &[&str] = &["dev", "serve", "watch"];

/// A name that starts with one of these builds what follows: `build:e2e` runs none of it.
const BUILDS: &[&str] = &["build", "rebuild", "compile", "bundle"];

pub(super) fn class_of_name(name: &str) -> Class {
    known_class(name).unwrap_or(Class::Run)
}

/// Nothing for a name that says nothing about its work.
pub(super) fn known_class(name: &str) -> Option<Class> {
    let name = name.to_ascii_lowercase();
    // `build-and-test` does both.
    words(&name).split(|word| *word == "and").filter_map(class_of_parts).max()
}

/// Whether what has this name picks up source changes while it stays up.
pub(super) fn follows_changes(name: &str) -> bool {
    parts_follow(&words(&name.to_ascii_lowercase()))
}

fn parts_follow(words: &[&str]) -> bool {
    words.first().is_some_and(|first| FOLLOWERS.contains(first)) || words.contains(&"watch")
}

fn words(name: &str) -> Vec<&str> {
    name.split(|character: char| !character.is_ascii_alphanumeric()).collect()
}

fn class_of_parts(words: &[&str]) -> Option<Class> {
    let first = words.first()?;
    if SERVERS.contains(first) || parts_follow(words) {
        return Some(Class::Run);
    }
    if BUILDS.contains(first) {
        return Some(Class::Build);
    }
    let group = NAMES.iter().find(|(group, _)| words.iter().any(|word| group.contains(word)));
    group.map(|(_, class)| *class)
}

/// For a tool that takes its work as a word, or as several. `turbo run lint test` names it
/// after `run`.
pub(super) fn class_of_words(args: &[String], takes_several: bool) -> Class {
    if args.iter().any(|arg| matches!(arg.as_str(), "--help" | "-h" | "--version")) {
        return Class::Utility;
    }
    let mut words = args.iter().map(String::as_str).filter(|arg| !arg.starts_with('-'));
    let Some(first) = words.next() else { return Class::Run };
    let class = match first {
        "run" | "run-many" | "affected" => words.filter_map(known_class).max(),
        _ if takes_several => known_class(first).max(words.filter_map(known_class).max()),
        _ => known_class(first),
    };
    match class {
        // `terraform fmt -check` reports what it would change.
        Some(Class::Tooling) if args.iter().any(|arg| matches!(arg.as_str(), "--check" | "-check")) => Class::Checks,
        class => class.unwrap_or(Class::Run),
    }
}
