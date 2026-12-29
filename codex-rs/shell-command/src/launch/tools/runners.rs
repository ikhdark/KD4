//! Owns which known tool a runner passes its arguments to, where its own name for the work says
//! nothing. Otherwise a compile could hide behind any recipe.

use super::CommandClass as Class;
use super::make;
use super::named::known_class;
use super::node;
use super::system;
use super::tool_class;
use crate::launch::ScriptCode;
use crate::launch::is_test_path;
use crate::launch::program_name;
use crate::launch::named_script;

/// Tools whose name is no ordinary word that a recipe could take as well.
const TOOLS: &[&str] = &[
    "bun", "cargo", "cmake", "deno", "dotnet", "eslint", "git", "go", "gradle", "gradlew", "jest", "msbuild", "mvn",
    "node", "npm", "npx", "pnpm", "py", "pytest", "python", "python3", "rustc", "rustup", "tsc", "uv", "vitest",
    "vue-tsc", "yarn",
];

/// The tool and its own arguments, for a runner of the given class.
pub(in crate::launch) fn passed_command<'a>(
    program: &str,
    args: &'a [String],
    class: Option<Class>,
) -> Option<&'a [String]> {
    let binary = program_name(program);
    // These take every word as a target, also `cargo` and `check`.
    let takes_targets = matches!(binary.as_str(), "gmake" | "make" | "mingw32-make" | "task");
    if class == Some(Class::Utility) || !takes_targets && !matches!(class, None | Some(Class::Run)) {
        return None;
    }
    let recipe = match binary.as_str() {
        "just" => make::just_recipe(args).first().map(String::as_str),
        "gmake" | "make" | "mingw32-make" => make::first_target(args),
        "task" => args.iter().map(String::as_str).find(|arg| !arg.starts_with('-')),
        "bun" | "npm" | "pnpm" | "yarn" => node::script_name(&binary, args),
        _ => None,
    };
    let start = match recipe {
        Some(name) if known_class(name).is_some() => return None,
        Some(name) => args.iter().position(|arg| std::ptr::eq(arg.as_str(), name))? + 1,
        None => script_end(program, &binary, args)?,
    };
    (start..args.len().saturating_sub(1))
        .filter(|at| TOOLS.contains(&program_name(&args[*at]).as_str()))
        .find(|at| {
            // To a script the same words can be data: `node notes.mjs git status`.
            recipe.is_some()
                || at.checked_sub(1).is_some_and(|before| args[before] == "--")
                || tool_class(&args[*at], &args[at + 1..])
                    .is_some_and(|class| class.is_check() || class == Class::Tooling)
        })
        .map(|at| &args[at..])
}

/// Where the arguments of a started script begin.
fn script_end(program: &str, binary: &str, args: &[String]) -> Option<usize> {
    if system::is_script(program) {
        return (!is_test_path(program)).then_some(0);
    }
    let script = named_script(program, args);
    let is_inline = script.is_some_and(|script| matches!(script.code, ScriptCode::Inline(_)));
    if is_inline || script.is_none() && !system::interprets(binary) {
        return None;
    }
    // `python (Join-Path $root "lane.py")` stands in its source form.
    let at = args.iter().position(|arg| system::is_script(arg.trim_end_matches([')', '"', '\''])))?;
    (!is_test_path(&args[at])).then_some(at + 1)
}
