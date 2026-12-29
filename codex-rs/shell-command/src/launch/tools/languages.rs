//! Owns the tools of single languages whose first word names the work.

use super::CommandClass as Class;
use super::class_by_name;
use super::named::class_of_words;
use crate::launch::arguments::option_words;
use crate::launch::program_name;
use crate::launch::test_source::names_test_project;

/// Tools that take the work as a word, such as `swift test` or `turbo run build`.
pub(super) const NAMES_ITS_WORK: &[&str] = &[
    "astro", "bazel", "buck2", "cabal", "composer", "craco", "dart", "docker", "dune", "ember", "expo",
    "flutter", "forge", "grunt", "gulp", "hardhat", "hatch", "lein", "lerna", "meson", "mix", "nest",
    "next", "ng", "nuxt", "nx", "parcel", "pdm", "podman", "rails", "rake", "react-scripts", "rye", "sbt",
    "scons", "stack", "swift", "task", "terraform", "tofu", "turbo", "vite", "vue-cli-service", "wasm-pack",
    "xcodebuild", "zig",
];
/// All words of these name work, as in `gulp lint test`.
pub(super) const NAMES_SEVERAL: &[&str] = &["grunt", "gulp", "rake", "task", "turbo"];

/// `php artisan test`, or a tool that a package keeps, as in `php vendor/bin/phpunit`.
pub(super) fn php_class(args: &[String]) -> Option<Class> {
    let at = args.iter().position(|arg| !arg.starts_with('-'))?;
    let (script, tail) = args[at..].split_first()?;
    match program_name(script).as_str() {
        "artisan" => Some(class_of_words(tail, false)),
        tool => class_by_name(tool, tail),
    }
}

pub(super) fn go_class(args: &[String]) -> Class {
    // `go -C folder build`
    let args = if args.first().is_some_and(|arg| arg == "-C") { args.get(2..).unwrap_or_default() } else { args };
    let Some((subcommand, args)) = args.split_first() else { return Class::Utility };
    match subcommand.as_str() {
        "test" => {
            let own = args.split(|arg| arg == "-args").next().unwrap_or_default();
            let has = |names: &[&str]| own.iter().any(|arg| {
                let flag = arg.trim_start_matches('-').split('=').next().unwrap_or_default();
                arg.starts_with('-') && names.contains(&flag.strip_prefix("test.").unwrap_or(flag))
            });
            // No test has an empty name, so this only builds them.
            let runs_none = || option_words(own, |flag| flag == "-run")
                .any(|(flag, value)| flag == "-run" && value == Some("^$"));
            if has(&["h", "help", "n"]) {
                Class::Utility
            } else if has(&["list"]) {
                Class::Checks
            } else if has(&["c"]) || runs_none() && !has(&["bench", "fuzz"]) {
                Class::Compilation
            } else {
                Class::Tests
            }
        }
        "build" | "install" => Class::Build,
        "vet" => Class::Checks,
        "run" | "tool" => Class::Run,
        "clean" | "fix" | "fmt" | "generate" | "get" | "mod" | "work" => Class::Tooling,
        _ => Class::Utility,
    }
}

pub(super) fn dotnet_class(args: &[String]) -> Class {
    let Some((subcommand, args)) = args.split_first() else { return Class::Utility };
    let has = |flags: &[&str]| args.iter().any(|arg| flags.contains(&arg.as_str()));
    match subcommand.as_str() {
        "test" | "vstest" => if has(&["--list-tests", "-t"]) { Class::Checks } else { Class::Tests },
        "build" | "msbuild" | "pack" | "publish" => Class::Build,
        "format" => if has(&["--verify-no-changes"]) { Class::Checks } else { Class::Tooling },
        // `dotnet run --project Parser.Tests`
        "run" if args.iter().any(|arg| arg.split(['/', '\\']).any(names_test_project)) => Class::Tests,
        "run" | "watch" | "exec" => Class::Run,
        "help" => Class::Utility,
        path if path.ends_with(".dll") => {
            let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
            let tests = name.to_ascii_lowercase().starts_with("testhost") || names_test_project(name);
            if tests { Class::Tests } else { Class::Run }
        }
        option if option.starts_with('-') => Class::Utility,
        _ => Class::Tooling,
    }
}
