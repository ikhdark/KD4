//! Owns whether a tool stays up, and whether it then picks up source changes by itself.

use super::app_server;
use super::class_by_name;
use super::named;
use super::node;
use super::starts_built_program;
use super::tool_class;
use crate::launch::CommandClass;
use crate::launch::arguments::option_words;
use crate::launch::program_name;

const OPTIONS: &[&str] = &["--serve", "--watch", "--watch-all", "--watch-path", "--watchAll"];
/// With `-w` these watch. For others it writes corrections or names a package.
const WATCH_WITH_W: &[&str] = &["ava", "mocha", "rollup", "rspack", "tsc", "tsup", "vitest", "vue-tsc", "webpack"];
/// They do nothing else.
const WATCHERS: &[&str] = &["cargo-watch", "nodemon", "ts-node-dev", "watchexec", "webpack-dev-server"];

/// Whether a tool watches or serves until it is stopped.
pub(super) fn stays_up(binary: &str, args: &[String]) -> bool {
    args.first().is_some_and(|arg| named::FOLLOWERS.contains(&arg.as_str()))
        || has_option(args, OPTIONS)
        || WATCH_WITH_W.contains(&binary) && has_option(args, &["-w"])
}

fn has_option(args: &[String], options: &[&str]) -> bool {
    option_words(args, |_| false).any(|(flag, value)| options.contains(&flag) && value != Some("false"))
}

/// Servers that run or deliver what they found at their start.
fn keeps_its_start(binary: &str, command: &str) -> bool {
    matches!(binary, "daphne" | "electron" | "flask" | "gunicorn" | "hypercorn" | "nest" | "remix-serve" | "uvicorn")
        || matches!((binary, command), ("next" | "nuxt", "start") | (_, "preview") | ("fastapi", "run"))
}

/// Whether the command stays up and picks up source changes by itself, so that an edit made after
/// its start still runs in it.
pub fn follows_changes(program: &str, args: &[String]) -> bool {
    // A built program holds the code that it was built from.
    if starts_built_program(program, args) || tool_class(program, args) == Some(CommandClass::Utility) {
        return false;
    }
    let binary = program_name(program);
    // The entry file that Node starts is the tool itself.
    if binary == "node" && let Some((tool, tail)) = node::known_package_tool(args) {
        return follows_changes(&tool, tail);
    }
    let first = args.iter().find(|arg| !arg.starts_with(['-', '+']));
    match binary.as_str() {
        _ if WATCHERS.contains(&binary.as_str()) || has_option(args, &["--hot", "--reload"]) => true,
        // Without another command it serves.
        "vite" if first.is_none_or(|command| !matches!(command.as_str(), "build" | "optimize" | "preview")) => true,
        "npm" | "pnpm" | "yarn" | "bun" if node::script_name(&binary, args).is_some_and(named::follows_changes) => true,
        _ if app_server(program, args).is_some() && !keeps_its_start(&binary, first.map_or("", String::as_str)) => {
            !has_option(args, &["--noreload"])
        }
        // Any other word can be an argument of an unknown program.
        _ if class_by_name(&binary, args).is_none() && binary != "tsx" => has_option(args, OPTIONS),
        _ => first.is_some_and(|command| named::FOLLOWERS.contains(&command.as_str())) || stays_up(&binary, args),
    }
}
