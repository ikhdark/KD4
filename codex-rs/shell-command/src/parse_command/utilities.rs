//! Utility-specific display metadata and recognition of stream-only pipeline formatters.

use super::shlex_join;
use codex_protocol::parse_command::ParsedCommand;
use std::path::PathBuf;
use crate::parse_command::operand_scan::UtilityArg;
use crate::parse_command::operand_scan::has_effectful_option;
use crate::parse_command::operand_scan::positional_operands;
use crate::parse_command::operand_scan::single_non_flag_operand;
use crate::parse_command::operand_scan::utility_args;
use crate::parse_command::read_operands::awk_data_file_operand;
use crate::parse_command::read_operands::head_tail_operands;
use crate::parse_command::read_operands::sed_read_path;
use crate::parse_command::search_operands::GrepTool;
use crate::parse_command::search_operands::parse_fd_query_and_path;
use crate::parse_command::search_operands::parse_find_query_and_path;
use crate::parse_command::search_operands::parse_grep_like;

/// Shorten a path to the last component, excluding `build`/`dist`/`node_modules`/`src`.
/// It also pulls out a useful path from a directory such as:
/// - webview/src -> webview
/// - foo/src/ -> foo
/// - packages/app/node_modules/ -> app
pub(super) fn short_display_path(path: &str) -> String {
    // Normalize separators and drop any trailing slash for display.
    let normalized = path.replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    let mut parts = trimmed.split('/').rev().filter(|p| {
        !p.is_empty() && *p != "build" && *p != "dist" && *p != "node_modules" && *p != "src"
    });
    parts
        .next()
        .map(str::to_string)
        .unwrap_or_else(|| trimmed.to_string())
}

pub(super) fn unknown_command(main_cmd: &[String]) -> ParsedCommand {
    ParsedCommand::Unknown {
        cmd: shlex_join(main_cmd),
    }
}

fn list_files_command(main_cmd: &[String], args: &[String], flags_with_vals: &[&str]) -> ParsedCommand {
    let path = positional_operands(args, flags_with_vals)
        .first()
        .map(|path| short_display_path(path));
    ParsedCommand::ListFiles { cmd: shlex_join(main_cmd), path }
}

fn search_or_list(main_cmd: &[String], query: Option<String>, path: Option<String>) -> ParsedCommand {
    let cmd = shlex_join(main_cmd);
    if query.is_some() {
        ParsedCommand::Search { cmd, query, path }
    } else {
        ParsedCommand::ListFiles { cmd, path }
    }
}

fn read_command(main_cmd: &[String], path: Option<&str>) -> ParsedCommand {
    let Some(path) = path else {
        return unknown_command(main_cmd);
    };
    ParsedCommand::Read {
        cmd: shlex_join(main_cmd),
        name: short_display_path(path),
        path: PathBuf::from(path),
    }
}

fn is_ripgrep(head: &str) -> bool {
    crate::command_safety::is_safe_command::RIPGREP_PROGRAMS.contains(&head) || matches!(head, "ripgrep" | "ripgrep-all")
}

pub(super) fn summarize_main_tokens(main_cmd: &[String]) -> ParsedCommand {
    if let Some(head) = main_cmd.first()
        && ((head == "find"
            && !crate::command_safety::is_safe_command::is_known_safe_direct_argv(main_cmd))
            || (is_ripgrep(head)
                && !crate::command_safety::is_safe_command::is_safe_ripgrep(main_cmd)))
    {
        return unknown_command(main_cmd);
    }
    match main_cmd.split_first() {
        Some((head, tail)) if head == "ls" => {
            let Some(args) = utility_args(
                tail,
                "ITw",
                &[
                    "block-size",
                    "format",
                    "hide",
                    "ignore",
                    "indicator-style",
                    "quoting-style",
                    "sort",
                    "tabsize",
                    "time",
                    "time-style",
                    "width",
                ],
            ) else {
                return unknown_command(main_cmd);
            };
            let path = args.into_iter().find_map(|arg| match arg {
                UtilityArg::Operand(path) => Some(short_display_path(path)),
                _ => None,
            });
            ParsedCommand::ListFiles {
                cmd: shlex_join(main_cmd),
                path,
            }
        }
        Some((head, tail)) if matches!(head.as_str(), "eza" | "exa") => {
            list_files_command(
                main_cmd,
                tail,
                &["-I", "--ignore-glob", "--color", "--sort", "--time-style", "--time"],
            )
        }
        Some((head, tail)) if head == "tree" => {
            let values = &["-L", "-P", "-I", "--charset", "--filelimit", "--sort"];
            if has_effectful_option(tail, 'o', &[], values) {
                return unknown_command(main_cmd);
            }
            list_files_command(main_cmd, tail, values)
        }
        Some((head, tail)) if head == "du" => {
            list_files_command(
                main_cmd,
                tail,
                &[
                    "-d",
                    "--max-depth",
                    "-B",
                    "--block-size",
                    "--exclude",
                    "--time-style",
                ],
            )
        }
        Some((head, tail)) if is_ripgrep(head) => {
            parse_grep_like(main_cmd, tail, GrepTool::Ripgrep)
        }
        Some((head, tail)) if head == "git" => match tail.split_first() {
            Some((subcmd, sub_tail)) if subcmd == "grep" => {
                if has_effectful_option(sub_tail, 'O', &["--open-files-in-pager"], &["-e", "--regexp", "-f", "--file", "-A", "-B", "-C", "-m", "--max-count", "--after-context", "--before-context", "--context", "--threads", "--max-depth"]) {
                    unknown_command(main_cmd)
                } else {
                    parse_grep_like(main_cmd, sub_tail, GrepTool::GitGrep)
                }
            },
            Some((subcmd, sub_tail)) if subcmd == "ls-files" => {
                list_files_command(
                    main_cmd,
                    sub_tail,
                    &["--exclude", "--exclude-from", "--pathspec-from-file"],
                )
            }
            _ => unknown_command(main_cmd),
        },
        Some((head, tail)) if head == "fd" => {
            if tail
                .iter()
                .take_while(|arg| arg.as_str() != "--")
                .any(|arg| {
                    matches!(arg.as_str(), "-x" | "--exec" | "-X" | "--exec-batch")
                        || arg.starts_with("--exec=")
                        || arg.starts_with("--exec-batch=")
                        || (arg.starts_with('-')
                            && !arg.starts_with("--")
                            && (arg.contains('x') || arg.contains('X')))
                })
            {
                return unknown_command(main_cmd);
            }
            let Some((query, path)) = parse_fd_query_and_path(tail) else {
                return unknown_command(main_cmd);
            };
            search_or_list(main_cmd, query, path)
        }
        Some((head, tail)) if head == "find" => {
            // Basic find support: capture path and common name filter
            let (query, path) = parse_find_query_and_path(tail);
            search_or_list(main_cmd, query, path)
        }
        Some((head, tail)) if matches!(head.as_str(), "grep" | "egrep" | "fgrep") => {
            parse_grep_like(main_cmd, tail, GrepTool::Grep)
        }
        Some((head, tail)) if matches!(head.as_str(), "ag" | "ack" | "pt") => {
            let operands = positional_operands(
                tail,
                &[
                    "-G",
                    "-g",
                    "--file-search-regex",
                    "--ignore-dir",
                    "--ignore-file",
                    "--path-to-ignore",
                ],
            );
            let query = operands.first().map(|arg| (*arg).clone());
            let path = operands.get(1).map(|arg| short_display_path(arg));
            ParsedCommand::Search {
                cmd: shlex_join(main_cmd),
                query,
                path,
            }
        }
        Some((head, tail)) if matches!(head.as_str(), "cat" | "more") => {
            read_command(main_cmd, single_non_flag_operand(tail, &[]))
        }
        Some((head, tail)) if matches!(head.as_str(), "bat" | "batcat") => {
            let path = single_non_flag_operand(
                tail,
                &[
                    "--theme",
                    "--language",
                    "--style",
                    "--terminal-width",
                    "--tabs",
                    "--line-range",
                    "--map-syntax",
                ],
            );
            read_command(main_cmd, path)
        }
        Some((head, tail)) if head == "less" => {
            let path = single_non_flag_operand(
                tail,
                &[
                    "-p",
                    "-P",
                    "-x",
                    "-y",
                    "-z",
                    "-j",
                    "--pattern",
                    "--prompt",
                    "--tabs",
                    "--shift",
                    "--jump-target",
                ],
            );
            read_command(main_cmd, path)
        }
        Some((head, tail)) if matches!(head.as_str(), "head" | "tail") => {
            if let Some((operands, _)) = head_tail_operands(head, tail)
                && let [path] = operands.as_slice()
                && *path != "-"
            {
                read_command(main_cmd, Some(*path))
            } else {
                unknown_command(main_cmd)
            }
        }
        Some((head, _)) if head == "awk" => read_command(main_cmd, awk_data_file_operand(main_cmd)),
        Some((head, tail)) if head == "nl" => {
            let Some(args) = utility_args(
                tail,
                "bdfhilnsvw",
                &[
                    "body-numbering",
                    "footer-numbering",
                    "header-numbering",
                    "join-blank-lines",
                    "number-format",
                    "number-increment",
                    "number-separator",
                    "number-width",
                    "section-delimiter",
                    "starting-line-number",
                ],
            ) else {
                return unknown_command(main_cmd);
            };
            let mut operands = args.into_iter().filter_map(|arg| match arg {
                UtilityArg::Operand(path) => Some(path),
                _ => None,
            });
            match (operands.next(), operands.next()) {
                (Some(path), None) if path != "-" => read_command(main_cmd, Some(path)),
                _ => unknown_command(main_cmd),
            }
        }
        Some((head, _)) if head == "sed" => read_command(main_cmd, sed_read_path(main_cmd)),
        _ => unknown_command(main_cmd),
    }
}
