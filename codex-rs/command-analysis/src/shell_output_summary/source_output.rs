//! Source-reading command detection and source-ordered search summaries.

use std::fmt::Write as _;

use super::ShellOutputSummary;

// Bound the borrowed path inventory and the work of ranking it, independently
// of how many records fit in the displayed directory.
const MAX_RG_SUMMARY_PATHS: usize = 4_096;

/// Count path-prefixed rg records before selecting a source-ordered excerpt.
pub(super) fn rg_file_summary(
    output: &str,
    command: &str,
    token_limit: Option<usize>,
) -> Option<ShellOutputSummary> {
    // Arguments, quoted examples and comments are not executable identity.
    // Mixed readers have no per-command output boundaries, so retain their
    // source-order truncation path rather than labeling source as search hits.
    let commands =
        codex_shell_command::bash::parse_shell_script_into_commands(command).or_else(|| {
            codex_shell_command::powershell::parse_powershell_command_into_plain_commands(&[
                "pwsh".into(),
                "-Command".into(),
                command.into(),
            ])
        })?;
    if commands.is_empty()
        || !commands.iter().all(|argv| {
            argv.first().is_some_and(|program| {
                matches!(program.rsplit(['/', '\\']).next(), Some("rg" | "rg.exe"))
            }) && rg_has_path_line_output(argv)
        })
    {
        return None;
    }
    #[expect(
        clippy::expect_used,
        reason = "the regex is a fixed source literal, not runtime input"
    )]
    static HIT_DELIMITER: std::sync::LazyLock<regex_lite::Regex> = std::sync::LazyLock::new(|| {
        regex_lite::Regex::new(r":[0-9]+:").expect("rg path and line delimiter")
    });
    let mut files = std::collections::BTreeMap::<&str, usize>::new();
    let mut hits = 0usize;
    let mut other_lines = 0usize;
    // Count every visible hit, never just the excerpt selected below.
    for line in output.lines() {
        let path_start = line.chars().next().map_or(0, char::len_utf8);
        if let Some(delimiter) = HIT_DELIMITER.find(&line[path_start..]) {
            let end = path_start + delimiter.end();
            // Either candidate can be the real boundary: both filenames and
            // matched content can contain this delimiter. The final colon can
            // also start an overlapping second candidate, as in `:12:3:`.
            if HIT_DELIMITER.is_match(&line[end - 1..]) {
                return None;
            }
            let path = &line[..path_start + delimiter.start()];
            if let Some(count) = files.get_mut(path) {
                *count += 1;
            } else {
                if files.len() >= MAX_RG_SUMMARY_PATHS {
                    // Let the caller truncate the original output rather than
                    // rank an incomplete inventory or publish partial totals.
                    return None;
                }
                files.insert(path, 1);
            }
            hits += 1;
        } else {
            other_lines += 1;
        }
    }
    if files.is_empty() {
        return None;
    }
    let limit = token_limit.unwrap_or(8_000).min(8_000);
    let mut ranked = files.iter().collect::<Vec<_>>();
    ranked.sort_by(|(left_path, left_count), (right_path, right_count)| {
        right_count
            .cmp(left_count)
            .then_with(|| left_path.cmp(right_path))
    });
    let mut summary = format!(
        "rg output summary (path:line records in this output, not unique matches): {hits} hits across {} files; {other_lines} other lines. Raw output is unchanged and recoverable.\nPer-file hit counts:\n",
        files.len(),
    );
    let mut listed = 0;
    for (path, count) in ranked.into_iter().take(64) {
        let line = format!("- {}: {count}\n", serde_json::to_string(path).ok()?);
        if codex_utils_string::approx_token_count(&summary)
            + codex_utils_string::approx_token_count(&line)
            > limit / 2
        {
            break;
        }
        summary.push_str(&line);
        listed += 1;
    }
    if listed < files.len() {
        let _ = writeln!(
            summary,
            "- {} additional files omitted from this directory",
            files.len() - listed
        );
    }
    summary.push_str("\nSource-ordered excerpt (not complete):\n");
    let remaining = limit.saturating_sub(codex_utils_string::approx_token_count(&summary) + 64);
    if listed == 0 || remaining == 0 {
        return None;
    }
    let limits = codex_utils_output_truncation::OutputLimitResolution {
        requested_limit: Some(remaining),
        default_limit: limit,
        hard_limit: limit,
        applied_limit: remaining,
    };
    let (excerpt, omitted_lines) =
        codex_utils_output_truncation::formatted_truncate_text_with_recovery(output, limits);
    summary.push_str(&excerpt.text);
    (summary.len() < output.len()).then_some(ShellOutputSummary {
        text: summary,
        first_omitted_line_range: omitted_lines.first().copied(),
        first_omitted_diagnostic_group: None,
        is_ranked_excerpt: false,
        is_structured: false,
    })
}

/// Text records are not self-describing: `1:worker:123:...` may be content
/// from --no-filename, not a path. Admit only an explicit untransformed format;
/// ambiguous/default/configured modes retain ordinary truncation instead.
fn rg_has_path_line_output(argv: &[String]) -> bool {
    let mut filename = false;
    let mut line_number = false;
    let mut no_heading = false;
    let mut no_config = false;
    let mut no_color = false;
    let mut args = argv.iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        match arg.as_str() {
            "--with-filename" | "-H" => filename = true,
            "--line-number" | "-n" => line_number = true,
            "--no-heading" => no_heading = true,
            "--no-config" => no_config = true,
            "--color=never" => no_color = true,
            "--color" => {
                no_color = args.next().is_some_and(|value| value == "never");
            }
            "-e" | "--regexp" | "-g" | "--glob" | "--iglob" | "-t" | "--type" | "-T"
            | "--type-not" => {
                if args.next().is_none() {
                    return false;
                }
            }
            "--hidden" | "--no-hidden" | "--no-ignore" | "--no-ignore-parent"
            | "--no-ignore-global" | "--fixed-strings" | "-F" | "--ignore-case" | "-i"
            | "--smart-case" | "-S" | "--case-sensitive" | "-s" | "--word-regexp" | "-w"
            | "--line-regexp" | "-x" => {}
            option if option.starts_with('-') => return false,
            _ => {}
        }
    }
    filename && line_number && no_heading && no_config && no_color
}

/// Reads, searches, and listings are source material, not diagnostics: ranking
/// their lines hoists incidental "error" text above the code around it, and
/// the model then re-reads the file to recover the order. Bash scripts are
/// classified by the shared parser; PowerShell scripts, which that parser does
/// not understand, are accepted only when every command position is a known
/// read-only cmdlet, alias, or control-flow keyword.
pub fn source_read_output_budget(command: &str) -> Option<usize> {
    let has_source_reader = command
        .split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
        .any(|word| {
            matches!(
                word.to_ascii_lowercase().as_str(),
                "rg" | "grep"
                    | "cat"
                    | "head"
                    | "tail"
                    | "sed"
                    | "ls"
                    | "find"
                    | "get-content"
                    | "gc"
                    | "select-string"
                    | "sls"
                    | "get-childitem"
                    | "gci"
                    | "dir"
            )
        });
    (has_source_reader && is_read_only_command(command)).then_some(10_000)
}

pub fn is_read_only_command(command: &str) -> bool {
    crate::command_mutation::script_is_read_only(command)
}

/// Splits a PowerShell script at every position that can start a command:
/// statement separators, pipes, conditional chains, script blocks, and
/// sub-expressions. Quoted text and comments are data, so the `|` in
/// `rg -n 'fn |impl '` does not start a command. Returns `None` for syntax this
/// scanner does not model: here-strings, block comments, typographic quotes,
/// and `$(...)` inside double quotes, which runs a command.
pub(super) fn powershell_command_segments(script: &str) -> Option<Vec<&str>> {
    if script.contains("@'")
        || script.contains("@\"")
        || script.contains("<#")
        || script.contains(['\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'])
        || script.contains(['\u{201C}', '\u{201D}', '\u{201E}'])
    {
        return None;
    }
    let mut segments = Vec::new();
    let mut start = 0;
    let mut token_start = true;
    let mut characters = script.char_indices().peekable();
    while let Some((index, character)) = characters.next() {
        let at_token_start = token_start;
        token_start = character.is_whitespace();
        match character {
            '\'' => {
                // A doubled quote is a literal quote inside a verbatim string.
                while let Some((_, next)) = characters.next() {
                    if next == '\'' && characters.next_if(|&(_, c)| c == '\'').is_none() {
                        break;
                    }
                }
            }
            '"' => {
                while let Some((_, next)) = characters.next() {
                    match next {
                        '`' => {
                            characters.next();
                        }
                        '$' if characters.peek().is_some_and(|&(_, c)| c == '(') => return None,
                        '"' if characters.next_if(|&(_, c)| c == '"').is_none() => break,
                        _ => {}
                    }
                }
            }
            '`' => {
                characters.next();
            }
            '#' if at_token_start => {
                segments.push(&script[start..index]);
                while characters
                    .next_if(|&(_, c)| c != '\n' && c != '\r')
                    .is_some()
                {}
                start = characters.peek().map_or(script.len(), |&(next, _)| next);
            }
            ';' | '|' | '\n' | '\r' | '{' | '(' => {
                segments.push(&script[start..index]);
                start = index + character.len_utf8();
                token_start = true;
            }
            '&' if characters.next_if(|&(_, c)| c == '&').is_some() => {
                segments.push(&script[start..index]);
                start = index + 2;
                token_start = true;
            }
            _ => {}
        }
    }
    segments.push(&script[start..]);
    Some(segments)
}

/// Only a proved standalone search owns the whole process status.
/// Never override the launch owner's argv and environment checks for rg.
/// A trailing search may never execute (exit, exec, throw, cancellation, etc.).
pub fn ends_with_native_search(command: &str) -> bool {
    let Some(argv) = codex_shell_command::validation::standalone_argv(command) else {
        return false;
    };
    let Some(program) = argv.first() else {
        return false;
    };
    let program = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    matches!(
        program.strip_suffix(".exe").unwrap_or(&program),
        "grep" | "findstr"
    )
}
