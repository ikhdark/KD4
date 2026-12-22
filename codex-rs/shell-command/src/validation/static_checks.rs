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

pub(super) fn operation(binary: &str, args: &[String]) -> Option<ValidationOperation> {
    let (binary, args) = if binary == "node" && let Some(tail) = node_typescript_args(args) {
        ("tsc", tail)
    } else if binary == "node" {
        // Only the literal script position: flags for eval, preload, syntax
        // checks or the test runner must stay with Node's own parser.
        let (script, tail) = args.split_first()?;
        if script.starts_with('-') {
            return None;
        }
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
        (tool, tail)
    } else {
        (binary, args)
    };

    // TypeScript consumes dash-prefixed option values, even a literal "--".
    if matches!(binary, "tsc" | "vue-tsc") {
        return super::typescript::is_check(args).then_some(ValidationOperation::Check);
    }
    let options = args.split(|arg| arg == "--").next().unwrap_or_default();
    if binary == "git" {
        // A pathspec named --check or an ordinary diff is not a check.
        let (command, tail) = options.split_first()?;
        return (command == "diff"
            && tail
                .iter()
                .find(|arg| !matches!(arg.as_str(), "--cached" | "--staged"))
                .is_some_and(|arg| arg == "--check")
            && !tail
                .iter()
                .any(|arg| matches!(arg.as_str(), "--no-check" | "--help" | "-h")))
        .then_some(ValidationOperation::Check);
    }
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
