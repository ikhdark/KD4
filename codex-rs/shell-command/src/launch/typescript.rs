//! The compiler arguments of a TypeScript command. TypeScript accepts one or two dashes and
//! option names in any case.

use super::CommandClass;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TypeScriptArgument<'a> {
    /// A file to compile, or a response file that starts with `@`.
    Source(&'a str),
    Project(&'a str),
    NoEmit(bool),
    Watch,
    /// Prints something or writes a configuration instead of compiling.
    Informs,
    Other,
}

const VALUE_OPTIONS: &[&str] = &[
    "baseurl", "charset", "customconditions", "declarationdir", "excludedirectories", "excludefiles",
    "fallbackpolling", "generatecpuprofile", "generatetrace", "ignoredeprecations",
    "importsnotusedasvalues", "jsx", "jsxfactory", "jsxfragmentfactory", "jsximportsource", "lib", "locale",
    "m", "maproot", "maxnodemodulejsdepth", "module", "moduledetection", "moduleresolution",
    "modulesuffixes", "newline", "out", "outdir", "outfile", "reactnamespace", "rootdir", "rootdirs",
    "sourceroot", "t", "target", "tsbuildinfofile", "typeroots", "types", "watchdirectory", "watchfile",
];

pub fn typescript_arguments(args: &[String]) -> impl Iterator<Item = TypeScriptArgument<'_>> {
    use TypeScriptArgument::*;

    let option_name = |arg: &str| {
        let name = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'))?;
        Some(name.to_ascii_lowercase())
    };
    // `-d` writes declarations, but is a dry run in the build mode.
    let builds = args.first().and_then(|arg| option_name(arg)).is_some_and(|name| name == "build" || name == "b");
    let mut args = args.iter().map(String::as_str).peekable();
    std::iter::from_fn(move || {
        let arg = args.next()?;
        let Some(name) = option_name(arg) else { return Some(Source(arg)) };
        if matches!(name.as_str(), "project" | "p") {
            return Some(args.next().map_or(Other, Project));
        }
        if VALUE_OPTIONS.contains(&name.as_str()) {
            args.next();
            return Some(Other);
        }
        let value = args.next_if(|value| matches!(*value, "true" | "false" | "null"));
        let enabled = value.is_none_or(|value| value == "true");
        Some(match name.as_str() {
            "noemit" => NoEmit(enabled),
            "watch" | "w" if enabled => Watch,
            "all" | "help" | "h" | "?" | "init" | "listfilesonly" | "showconfig" | "version" | "v" if enabled => Informs,
            "clean" | "dry" | "d" if builds && enabled => Informs,
            _ => Other,
        })
    })
}

pub(super) fn class(args: &[String]) -> CommandClass {
    typescript_arguments(args)
        .find_map(|arg| match arg {
            TypeScriptArgument::Watch => Some(CommandClass::Run),
            TypeScriptArgument::Informs => Some(CommandClass::Utility),
            _ => None,
        })
        .unwrap_or(if emits_nothing(args) { CommandClass::Compilation } else { CommandClass::Build })
}

/// A response file can hold any option, also one that turns the output on again.
pub(super) fn emits_nothing(args: &[String]) -> bool {
    let mut emits = true;
    for arg in typescript_arguments(args) {
        match arg {
            TypeScriptArgument::NoEmit(enabled) => emits = !enabled,
            TypeScriptArgument::Source(path) if path.starts_with('@') => return false,
            _ => {}
        }
    }
    !emits
}
