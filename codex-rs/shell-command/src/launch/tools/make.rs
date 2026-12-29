//! Owns what a make-like tool does with its targets.

use super::CommandClass as Class;
use super::named::class_of_name;
use crate::launch::arguments::just_option_value_count;
use crate::launch::arguments::runner_option_value_count;

pub(super) fn class(args: &[String]) -> Class {
    const INFORM: &[&str] = &["-n", "--just-print", "--dry-run", "-q", "--question", "-p", "--print-data-base", "-t"];
    if args.iter().any(|arg| INFORM.contains(&arg.as_str())) {
        return Class::Utility;
    }
    targets(args, |option| runner_option_value_count("make", option))
        .map(|target| match target {
            // The GNU name for running the tests.
            "check" => Class::Tests,
            "all" | "default" => Class::Build,
            _ if target.contains(['/', '\\', '.']) => Class::Build,
            _ => class_of_name(target),
        })
        .max()
        .unwrap_or(Class::Build)
}

pub(super) fn cmake_class(args: &[String]) -> Class {
    match args.first().map(String::as_str) {
        Some("--build") => {
            let tests = args.windows(2).any(|pair| matches!(pair[0].as_str(), "--target" | "-t")
                && matches!(pair[1].to_ascii_lowercase().as_str(), "test" | "check" | "run_tests"));
            if tests { Class::Tests } else { Class::Build }
        }
        Some("-P") => Class::Run,
        Some("-E") | None => Class::Utility,
        Some(_) => Class::Tooling,
    }
}

/// The folder and the words that select recipes of `just` or `make`. Nothing where options choose another
/// file, a variable, or another way to run them.
pub(in crate::launch) fn selected_recipes<'a>(binary: &str, args: &'a [String]) -> Option<(&'a str, &'a [String])> {
    if binary == "just" {
        let recipes = just_recipe(args);
        let own = &args[..args.len() - recipes.len()];
        return own.iter().all(|arg| matches!(arg.as_str(), "-q" | "--quiet" | "-v" | "--verbose" | "--yes" | "--unstable"))
            .then_some(("", recipes));
    }
    if !matches!(binary, "gmake" | "make" | "mingw32-make") {
        return None;
    }
    let (folder, args) = match args {
        [option, folder, rest @ ..] if option == "-C" || option == "--directory" => (folder.as_str(), rest),
        args => ("", args),
    };
    let at = args.iter().position(|arg| !arg.starts_with("-j") && !matches!(arg.as_str(), "-s" | "-k" | "-B")).unwrap_or(args.len());
    let recipes = &args[at..];
    (!recipes.iter().any(|arg| arg.starts_with('-'))).then_some((folder, recipes))
}

/// The first target of a command line.
pub(super) fn first_target(args: &[String]) -> Option<&str> {
    targets(args, |option| runner_option_value_count("make", option)).next()
}

/// The recipe and its arguments, behind the options of the tool itself.
pub(super) fn just_recipe(args: &[String]) -> &[String] {
    let mut index = 0;
    while let Some(arg) = args.get(index).filter(|arg| arg.starts_with('-') || arg.contains('=')) {
        index += 1 + if arg.contains('=') { 0 } else { just_option_value_count(arg) };
    }
    args.get(index..).unwrap_or_default()
}

pub(super) fn just_class(args: &[String]) -> Class {
    const INFORM: &[&str] = &[
        "--list", "-l", "--summary", "--show", "-s", "--dump", "--usage", "--groups", "--variables",
        "--evaluate", "--dry-run", "-n",
    ];
    let words = just_recipe(args);
    if args[..args.len() - words.len()].iter().any(|arg| INFORM.contains(&arg.as_str())) {
        return Class::Utility;
    }
    let Some((recipe, args)) = words.split_first() else { return Class::Run };
    match class_of_name(recipe) {
        // A recipe can take the tool's own `--check`.
        Class::Tooling if args.iter().any(|arg| arg == "--check") => Class::Checks,
        class => class,
    }
}

/// The words that are neither options, their values nor variables.
fn targets<'a>(
    args: &'a [String],
    value_count: impl Fn(&str) -> usize + 'a,
) -> impl Iterator<Item = &'a str> {
    let mut args = args.iter();
    std::iter::from_fn(move || {
        loop {
            let arg = args.next()?.as_str();
            if !arg.starts_with('-') && !arg.contains('=') {
                return Some(arg);
            }
            for _ in 0..value_count(arg) {
                args.next()?;
            }
        }
    })
}
