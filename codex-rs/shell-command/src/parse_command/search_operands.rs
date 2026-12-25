//! Owns the query with the path of a search command.

use codex_protocol::parse_command::ParsedCommand;

use crate::parse_command::operand_scan::UtilityArg;
use crate::parse_command::operand_scan::utility_args;
use crate::parse_command::shlex_join;
use crate::parse_command::utilities::short_display_path;
use crate::parse_command::utilities::unknown_command;

pub(super) enum GrepTool {
    Grep,
    GitGrep,
    Ripgrep,
}

pub(super) fn parse_grep_like(main_cmd: &[String], args: &[String], tool: GrepTool) -> ParsedCommand {
    let (short_values, long_values): (&str, &[&str]) = match tool {
        GrepTool::Grep => (
            "ABCDefmd",
            &[
                "after-context",
                "before-context",
                "binary-files",
                "context",
                "devices",
                "directories",
                "exclude",
                "exclude-dir",
                "exclude-from",
                "file",
                "include",
                "label",
                "max-count",
                "regexp",
            ],
        ),
        GrepTool::GitGrep => (
            "ABCefm",
            &[
                "after-context",
                "before-context",
                "context",
                "file",
                "max-count",
                "max-depth",
                "regexp",
                "threads",
            ],
        ),
        GrepTool::Ripgrep => (
            crate::is_safe_command::RG_SHORT_VALUES,
            crate::is_safe_command::RG_LONG_VALUES,
        ),
    };
    let Some(args) = utility_args(args, short_values, long_values) else {
        return unknown_command(main_cmd);
    };
    let mut operands = Vec::new();
    let mut has_files_flag = false;
    let mut has_explicit_pattern = false;
    let mut query = None;
    for arg in args {
        let pattern = match arg {
            UtilityArg::Operand(value) => {
                operands.push(value);
                continue;
            }
            UtilityArg::Long("in" | "in0" | "generate", _) if matches!(tool, GrepTool::Ripgrep) => {
                return unknown_command(main_cmd);
            }
            UtilityArg::Long("files", None) if matches!(tool, GrepTool::Ripgrep) => {
                has_files_flag = true;
                continue;
            }
            UtilityArg::Short('e', value) | UtilityArg::Long("regexp", value) => value,
            UtilityArg::Short('f', _) | UtilityArg::Long("file", _) => None,
            _ => continue,
        };
        // One literal query fits in the protocol. A pattern file or multiple
        // patterns do not, but they still change which operands are paths.
        query = if has_explicit_pattern { None } else { pattern };
        has_explicit_pattern = true;
    }
    let mut operands = operands.into_iter();
    let cmd = shlex_join(main_cmd);
    if has_files_flag {
        return ParsedCommand::ListFiles {
            cmd,
            path: operands.next().map(short_display_path),
        };
    }
    if !has_explicit_pattern {
        query = operands.next();
    }
    ParsedCommand::Search {
        cmd,
        query: query.map(str::to_owned),
        path: operands
            .next()
            .filter(|path| *path != "-")
            .map(short_display_path),
    }
}

pub(super) fn parse_fd_query_and_path(tail: &[String]) -> Option<(Option<String>, Option<String>)> {
    let args = utility_args(
        tail,
        "cdeEjotS",
        &[
            "base-directory",
            "changed-before",
            "changed-within",
            "color",
            "exact-depth",
            "exclude",
            "extension",
            "format",
            "ignore-file",
            "max-depth",
            "max-results",
            "min-depth",
            "owner",
            "path-separator",
            "search-path",
            "size",
            "threads",
            "type",
        ],
    )?;
    let mut operands = args.iter().filter_map(|arg| match arg {
        UtilityArg::Operand(value) => Some(*value),
        _ => None,
    });
    let query = operands.next().map(str::to_owned);
    let search_path = args.iter().find_map(|arg| match arg {
        UtilityArg::Long("search-path", value) => *value,
        _ => None,
    });
    let path = search_path
        .or_else(|| operands.next())
        .map(short_display_path);
    Some((query, path))
}

pub(super) fn parse_find_query_and_path(tail: &[String]) -> (Option<String>, Option<String>) {
    // First positional argument (excluding common unary operators) is the root path
    let mut path: Option<String> = None;
    for a in tail {
        if !a.starts_with('-') && *a != "!" && *a != "(" && *a != ")" {
            path = Some(short_display_path(a));
            break;
        }
    }
    // Extract a common name/path/regex pattern if present
    let mut query: Option<String> = None;
    let mut i = 0;
    while i < tail.len() {
        let a = tail[i].as_str();
        if a == "-name" || a == "-iname" || a == "-path" || a == "-regex" {
            if i + 1 < tail.len() {
                query = Some(tail[i + 1].clone());
            }
            break;
        }
        i += 1;
    }
    (query, path)
}
