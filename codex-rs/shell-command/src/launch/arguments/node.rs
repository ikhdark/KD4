//! Owns decoding of an invocation of Node, its relatives and their package managers.

use crate::launch::ScriptCode;

/// These bring modules that Node loads before the script.
pub(in crate::launch) const NODE_PRELOADS: &[&str] = &["--experimental-loader", "--import", "--loader", "--require", "-r"];
const CODE_OPTIONS: &[&str] = &["--eval", "--print", "-e", "-p", "-pe"];

pub(in crate::launch) fn node_option_takes_value(option: &str) -> bool {
    NODE_PRELOADS.contains(&option)
        || matches!(option, "--conditions" | "--env-file" | "--env-file-if-exists" | "--input-type" | "--run" | "-C")
}

/// Node's own options. Behind them stands the script, or the option that brings code.
pub(in crate::launch) fn node_options(args: &[String]) -> &[String] {
    let mut index = 0;
    while let Some(arg) = args.get(index).filter(|arg| arg.starts_with('-') && !matches!(arg.as_str(), "-" | "--")) {
        if CODE_OPTIONS.contains(&arg.split('=').next().unwrap_or(arg)) {
            break;
        }
        index += if node_option_takes_value(arg) { 2 } else { 1 };
    }
    args.get(..index).unwrap_or(args)
}

/// What Node starts. Nothing for standard input, and where it only checks the file.
pub(in crate::launch) fn node_script(args: &[String]) -> Option<ScriptCode<'_>> {
    let options = node_options(args);
    if options.iter().any(|arg| matches!(arg.as_str(), "--check" | "-c" | "--run")) {
        return None;
    }
    let (first, tail) = args[options.len()..].split_first()?;
    match first.as_str() {
        "-" => None,
        "--" => tail.first().map(|file| ScriptCode::File(file)),
        _ => inline_code(first, tail).or_else(|| (!first.starts_with('-')).then_some(ScriptCode::File(first))),
    }
}

/// Whether Node takes its program from standard input.
pub(in crate::launch) fn node_reads_input(args: &[String]) -> bool {
    let options = node_options(args);
    let elsewhere = ["--check", "-c", "--run", "--test", "--help", "-h", "--version", "-v"];
    args.get(options.len()).is_none_or(|next| next == "-")
        && !options.iter().any(|option| elsewhere.contains(&option.as_str()))
}

/// What Bun, Deno and the TypeScript runners start. A word that is no file names a command of
/// theirs or a script of the package.
pub(in crate::launch) fn runtime_script(args: &[String]) -> Option<ScriptCode<'_>> {
    let mut args = args;
    while let Some((first, tail)) = args.split_first() {
        if let Some(code) = inline_code(first, tail) {
            return Some(code);
        }
        match first.as_str() {
            "eval" => return tail.iter().find(|arg| !arg.starts_with('-')).map(|code| ScriptCode::Inline(code)),
            "run" | "watch" => args = tail,
            "--config" | "--cwd" | "--env-file" | "--import" | "--import-map" | "--preload" | "--project" | "--require"
            | "--tsconfig" | "-P" | "-c" | "-r" => args = tail.get(1..)?,
            _ if first.starts_with('-') => args = tail,
            _ => return first.contains(['.', '/', '\\']).then_some(ScriptCode::File(first)),
        }
    }
    None
}

fn inline_code<'a>(option: &'a str, tail: &'a [String]) -> Option<ScriptCode<'a>> {
    let (name, value) = option.split_once('=').map_or((option, None), |(name, value)| (name, Some(value)));
    CODE_OPTIONS.contains(&name).then(|| value.or_else(|| tail.first().map(String::as_str)))?.map(ScriptCode::Inline)
}
/// Where the package manager's own command stands.
pub(in crate::launch) fn node_command_index(binary: &str, args: &[String]) -> Option<usize> {
    let mut index = 0;
    while let Some(argument) = args.get(index) {
        if argument == "--" {
            return args.get(index + 1).map(|_| index + 1);
        }
        if !argument.starts_with('-') {
            return Some(index);
        }
        index += if node_project_option_takes_value(binary, argument) { 2 } else { 1 };
    }
    None
}

pub fn node_project_option_takes_value(binary: &str, option: &str) -> bool {
    matches!(
        (binary, option),
        ("npm" | "npx", "--prefix" | "-C" | "--workspace" | "-w" | "--package" | "-p")
            | ("pnpm" | "pnpx", "--dir" | "-C" | "--filter" | "-F" | "--filter-prod" | "--package")
            | ("yarn", "--cwd" | "--package" | "-p")
            | ("bun" | "bunx", "--cwd" | "--filter" | "-F" | "--package" | "-p")
    )
}
