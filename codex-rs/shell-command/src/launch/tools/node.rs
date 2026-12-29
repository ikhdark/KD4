//! Owns what Node, Deno, Bun and the package managers do.

use super::CommandClass as Class;
use super::app_server;
use super::class_by_name;
use super::is_process_wrapper;
use super::named::class_of_name;
use super::named::known_class;
use crate::launch::ScriptCode;
use crate::launch::arguments::NODE_PRELOADS;
use crate::launch::arguments::node_command_index;
use crate::launch::arguments::node_option_takes_value;
use crate::launch::arguments::node_options;
use crate::launch::arguments::node_script;
use crate::launch::arguments::option_words;
use crate::launch::program_name;
use crate::launch::named_script;

/// A tool that a package keeps under `node_modules`, started through its Node entry file, and
/// the tool's own arguments.
pub fn node_package_tool(args: &[String]) -> Option<(String, &[String])> {
    let Some(ScriptCode::File(script)) = node_script(args) else { return None };
    let tail = &args[args.iter().position(|arg| std::ptr::eq(arg.as_str(), script))? + 1..];
    Some((package_tool_name(script)?, tail))
}

/// `node_modules/next/dist/bin/next` is `next`. An entry file can have a name that says nothing, as
/// in `node_modules/tsx/dist/cli.mjs`; then the package says it.
fn package_tool_name(script: &str) -> Option<String> {
    let path = script.to_ascii_lowercase();
    let parts = path.split(['/', '\\']).collect::<Vec<_>>();
    let name = program_name(parts.last()?);
    // The npm bundled with Node and the shims in a Corepack distribution.
    match parts.as_slice() {
        [.., "npm", "bin", "npm-cli.js"] => return Some("npm".to_owned()),
        [.., "npm", "bin", "npx-cli.js"] => return Some("npx".to_owned()),
        [.., "corepack", "dist", shim] if matches!(*shim, "pnpm.js" | "pnpx.js" | "yarn.js" | "yarnpkg.js") => {
            return Some(shim.trim_end_matches(".js").trim_end_matches("pkg").to_owned());
        }
        _ => {}
    }
    let start = parts.iter().rposition(|folder| *folder == "node_modules")? + 1;
    let inside = &parts[start..];
    let name = [".js", ".cjs", ".mjs"].iter().find_map(|end| name.strip_suffix(end)).unwrap_or(&name);
    let name = name.strip_prefix("bin-").unwrap_or(name);
    if inside.len() == 1 || !matches!(name, "bin" | "cli" | "cmd" | "index" | "main" | "run" | "start") {
        return Some(if name == "nuxi" { "nuxt" } else { name }.to_owned());
    }
    let package = match inside {
        ["@playwright", ..] => "playwright",
        [scope, package, ..] if scope.starts_with('@') => package,
        [package, ..] => package,
        [] => return None,
    };
    Some(package.strip_suffix("-cli").unwrap_or(package).to_owned())
}

/// The same, where the tool is one that KD4 knows. Any other entry file stays a script.
pub(in crate::launch) fn known_package_tool(args: &[String]) -> Option<(String, &[String])> {
    let (tool, tail) = node_package_tool(args)?;
    let is_known = class_by_name(&tool, tail).is_some()
        || is_process_wrapper(&tool)
        || STARTS_A_SCRIPT.contains(&tool.as_str())
        || app_server(&tool, tail).is_some();
    is_known.then_some((tool, tail))
}

/// Tools that run the script that their arguments name.
const STARTS_A_SCRIPT: &[&str] = &["nodemon", "ts-node", "ts-node-dev", "tsx"];

pub(super) fn class(args: &[String]) -> Class {
    let mut preloads = false;
    for (option, value) in option_words(node_options(args), node_option_takes_value) {
        match option {
            "--test" => return Class::Tests,
            "--check" | "-c" => return Class::Compilation,
            "--help" | "-h" | "--version" | "-v" => return Class::Utility,
            "--run" => return value.map_or(Class::Run, class_of_name),
            _ => preloads |= NODE_PRELOADS.contains(&option),
        }
    }
    match named_script("node", args) {
        Some(script) if !(preloads && matches!(script.code, ScriptCode::Inline(_))) => script.class(),
        _ => Class::Run,
    }
}

pub(super) fn deno_class(args: &[String]) -> Class {
    if let Some(script) = named_script("deno", args) {
        return script.class();
    }
    let Some((subcommand, args)) = args.split_first() else { return Class::Run };
    let has = |flag: &str| args.iter().any(|arg| arg == flag);
    match subcommand.as_str() {
        "check" => Class::Compilation,
        "compile" | "bundle" => Class::Build,
        "test" | "bench" => Class::Tests,
        "lint" => if has("--fix") { Class::Tooling } else { Class::Checks },
        "fmt" => if has("--check") { Class::Checks } else { Class::Tooling },
        "task" => args.iter().find(|arg| !arg.starts_with('-')).map_or(Class::Utility, |name| class_of_name(name)),
        "add" | "cache" | "install" | "remove" | "uninstall" | "upgrade" => Class::Tooling,
        "doc" | "info" | "types" => Class::Utility,
        _ => Class::Run,
    }
}

/// The script of the project that a package manager runs, or the command of its own.
pub(super) fn script_name<'a>(binary: &str, args: &'a [String]) -> Option<&'a str> {
    let index = node_command_index(binary, args)?;
    let tail = &args[index + 1..];
    match args[index].as_str() {
        "run" | "run-script" => node_command_index(binary, tail).map(|index| tail[index].as_str()),
        // `yarn workspace name command`
        "workspace" if binary == "yarn" => script_name(binary, tail.get(1..)?),
        name => Some(name),
    }
}

const CHANGES: &[&str] = &[
    "add", "cache", "ci", "create", "dedupe", "i", "import", "init", "install", "link", "pack", "patch", "prune",
    "publish", "rebuild", "remove", "rm", "set", "un", "uninstall", "unlink", "up", "update", "upgrade", "version",
];
const INFORMS: &[&str] = &[
    "audit", "bin", "config", "doctor", "explain", "fund", "get", "help", "info", "licenses", "list", "ll", "ls",
    "outdated", "ping", "prefix", "root", "search", "show", "store", "view", "whoami", "why",
];

/// Whether a word is a command of the package manager itself. npm runs scripts by their bare name
/// only for a few, and Bun has its own test runner and bundler.
pub(in crate::launch) fn is_own_command(binary: &str, name: &str) -> bool {
    CHANGES.contains(&name)
        || INFORMS.contains(&name)
        || matches!(name, "exec" | "x" | "dlx" | "workspace" | "workspaces" | "it" | "install-test")
        || binary == "npm" && !matches!(name, "test" | "t" | "tst" | "start" | "stop" | "restart")
        || binary == "bun" && matches!(name, "test" | "build" | "pm" | "repl")
}

/// What the name says about a script whose text nobody could read. An unknown name can still be
/// that of a tool, as in `npm run eslint`.
fn class_of_script(name: &str, args: &[String]) -> Class {
    known_class(name).or_else(|| class_by_name(name, args)).unwrap_or(Class::Run)
}

/// A tool that the project keeps and that its package manager starts by name: `pnpm eslint src`.
pub(in crate::launch) fn kept_tool<'a>(binary: &str, args: &'a [String]) -> Option<&'a [String]> {
    let name = script_name(binary, args).filter(|_| matches!(binary, "pnpm" | "yarn" | "bun"))?;
    let at = args.iter().position(|arg| std::ptr::eq(arg.as_str(), name))?;
    let is_tool = known_class(name).is_none() && class_by_name(name, &args[at + 1..]).is_some();
    (is_tool && !is_own_command(binary, name)).then(|| &args[at..])
}

/// npm, pnpm, yarn and Bun. A name that is no command of theirs is a script of the project.
pub(super) fn project_class(binary: &str, args: &[String]) -> Class {
    if binary == "bun" && let Some(script) = named_script(binary, args) {
        return script.class();
    }
    let Some(index) = node_command_index(binary, args) else {
        // `yarn` alone installs, and the others print their help.
        return if binary == "yarn" && args.is_empty() { Class::Tooling } else { Class::Utility };
    };
    let tail = &args[index + 1..];
    match args[index].as_str() {
        "run" | "run-script" => script_name(binary, args).map_or(Class::Utility, |name| {
            class_of_script(name, tail.get(1..).unwrap_or_default())
        }),
        "test" | "t" | "tst" | "it" | "install-test" => Class::Tests,
        "workspace" if binary == "yarn" => project_class(binary, tail.get(1..).unwrap_or_default()),
        name if CHANGES.contains(&name) => Class::Tooling,
        name if INFORMS.contains(&name) => Class::Utility,
        // npm runs a script by its bare name only for these.
        "start" | "stop" | "restart" => Class::Run,
        name if binary != "npm" => class_of_script(name, tail),
        _ => Class::Utility,
    }
}
