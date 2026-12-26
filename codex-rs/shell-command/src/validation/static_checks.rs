//! Static checks launched directly or through a package's Node entry point.
//! Recognize the operation, never rewrite the command used for receipt identity.
use super::ValidationOperation;
use super::arguments::option_flags;

pub(super) const NON_CHECK_FLAGS: &[&str] = &[
    "--help",
    "-h",
    "--version",
    "-v",
    "--init",
    "--showConfig",
    "--listFilesOnly",
    "--print-config",
    "--inspect-config",
    "--env-info",
    "--find-config-path",
    "--fix",
    "--fix-dry-run",
    "--write",
    "--dry",
    "--watch",
    "--no-check",
    "--no-list-different",
];

/// Share the literal compiler boundary without treating arbitrary Node
/// scripts, runtime flags or wrappers as TypeScript source operands.
pub fn node_typescript_args(args: &[String]) -> Option<&[String]> {
    let (script, tail) = args.split_first()?;
    (!script.starts_with('-') && std::path::Path::new(script).ends_with("node_modules/typescript/bin/tsc"))
        .then_some(tail)
}

/// A diff option, not a global option value, a pickaxe operand or a pathspec.
pub(super) fn git_validation_check(args: &[String]) -> bool {
    let Some((index, command)) = crate::git::subcommand(args, |flag, _| {
        !matches!(flag, "--" | "--help" | "-h" | "--version" | "-v")
    }) else { return false; };
    if !matches!(command, "apply" | "diff" | "diff-files" | "diff-index" | "diff-tree" | "log" | "show") {
        return false;
    }
    const VALUE_OPTIONS: &[&str] = &[
        "-G", "-I", "-O", "-S", "-U", "-l", "--anchored", "--color-moved-ws",
        "--diff-algorithm", "--diff-filter", "--dst-prefix", "--ignore-matching-lines",
        "--inter-hunk-context", "--line-prefix", "--output", "--rotate-to",
        "--skip-to", "--src-prefix", "--unified", "--word-diff-regex",
    ];
    const APPLY_VALUES: &[&str] = &[
        "-p", "-C", "--directory", "--exclude", "--include", "--whitespace",
    ];
    let values = if command == "apply" { APPLY_VALUES } else { VALUE_OPTIONS };
    let mut tail = args[index + 1..].iter().map(String::as_str);
    let mut check = false;
    while let Some(arg) = tail.next() {
        match arg {
            "--" => break,
            "--help" | "-h" => return false,
            "--check" => check = true,
            "--no-check" => check = false,
            value_option if values.contains(&value_option) => { tail.next(); }
            _ => {}
        }
    }
    check
}

/// Only the literal script position; flags still belong to Node's CLI.
pub(super) fn node_package_tool(args: &[String]) -> Option<(&'static str, &[String])> {
    if let Some(tail) = node_typescript_args(args) { return Some(("tsc", tail)); }
    let (script, tail) = args.split_first()?;
    if script.starts_with('-') { return None; }
    let script = std::path::Path::new(script);
    let tool = if script.ends_with("node_modules/eslint/bin/eslint.js") {
        "eslint"
    } else if script.ends_with("node_modules/prettier/bin/prettier.cjs")
        || script.ends_with("node_modules/prettier/bin-prettier.js")
    {
        "prettier"
    } else {
        return None;
    };
    Some((tool, tail))
}

pub(super) fn operation(binary: &str, args: &[String]) -> Option<ValidationOperation> {
    let (binary, args) = if binary == "node" { node_package_tool(args)? } else { (binary, args) };

    // TypeScript consumes dash-prefixed option values, even a literal "--".
    if matches!(binary, "tsc" | "vue-tsc") {
        return super::typescript::is_check(args).then_some(ValidationOperation::Check);
    }
    if binary == "git" {
        return git_validation_check(args).then_some(ValidationOperation::Check);
    }
    let options = args.split(|arg| arg == "--").next().unwrap_or_default();
    let values: &[&str] = match binary {
        "eslint" => &[
            "--config",
            "-c",
            "--format",
            "-f",
            "--output-file",
            "-o",
            "--rule",
        ],
        "prettier" => &[
            "--config",
            "--ignore-path",
            "--parser",
            "--stdin-filepath",
            "--plugin",
        ],
        _ => return None,
    };
    let flags = option_flags(options, values);
    let has = |names: &[&str]| flags.iter().any(|flag| names.contains(flag));
    if has(NON_CHECK_FLAGS) || options.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--check=false" | "--list-different=false" | "--noEmit=false"
        )
    }) {
        return None;
    }
    match binary {
        "eslint" => Some(ValidationOperation::Lint),
        "prettier" if has(&["--check", "-c", "--list-different", "-l"]) && !has(&["-w"]) => {
            Some(ValidationOperation::Lint)
        }
        _ => None,
    }
}
