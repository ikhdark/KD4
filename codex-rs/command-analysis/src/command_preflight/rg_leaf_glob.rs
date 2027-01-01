//! Owns the repair of ripgrep paths that end in a glob, alone or in a script of several commands.

use std::path::Path;

use crate::command_search::rg_search_path_indices;
use crate::command_shape::CommandInvocation;
use crate::command_syntax::is_rg_program;
use super::CommandPreflightOutcome;
use super::issue::CommandPreflightIssueCode;
use super::lints::preflight_command_issue;
use super::lints;
use super::read_only_repair_notice;
use super::rg_glob_repair_is_safe;

const NO_MATCHING_PATH: &str = "\nNothing matches the wildcard.";
const LEFT_OUT: &str = "\nNothing matches these paths, so they were left out:";
const OPERANDS_EXPANDED: &str = "PowerShell does not expand wildcards for rg, so the paths that were there before the script started took their place:";

pub(super) fn repair_powershell_rg_leaf_glob(
    invocation: &CommandInvocation,
    command: &[String],
    cwd: &Path,
) -> Option<CommandPreflightOutcome> {
    if invocation.is_argv() {
        return None;
    }
    // The existing AST classifier excludes pipelines, redirections, variables,
    // compound statements and profile-dependent interpretation. Keep the shell
    // instead of claiming native executable resolution is proven here.
    let candidate =
        codex_shell_command::powershell::parse_noprofile_powershell_command_into_direct_argv(
            command,
        )?;
    // Script advisers cannot consume leaf observations; avoid probing the
    // directory unless this command is eligible for equivalent repair.
    if !codex_shell_command::is_safe_command::is_known_safe_direct_argv(&candidate.argv) {
        return None;
    }
    let (program, args) = candidate.argv.split_first()?;
    let LeafResolution::Repair(repaired) = resolve_rg_leaf_glob(
        &CommandInvocation::Argv {
            program: program.clone(),
            args: args.to_vec(),
        },
        cwd,
        /*rg_configured*/ true,
    )? else { return None; };
    let argv = repaired.invocation.direct_argv()?;
    let rewritten = powershell_invocation(invocation, &argv)?;
    Some(CommandPreflightOutcome {
        repair_notice: Some(read_only_repair_notice(
            CommandPreflightIssueCode::RgLiteralGlobPath,
            invocation,
            &rewritten,
        )),
        invocation: rewritten,
        advisory: None,
    })
}

pub(super) fn powershell_invocation(
    invocation: &CommandInvocation,
    argv: &[String],
) -> Option<CommandInvocation> {
    let script = format!(
        "& {}",
        argv.iter()
            .map(|arg| format!(
                "'{}'",
                codex_shell_command::escape_powershell_single_quoted(arg)
            ))
            .collect::<Vec<_>>()
            .join(" ")
    );
    Some(match invocation {
        CommandInvocation::Script(_) => CommandInvocation::Script(script),
        CommandInvocation::PowerShellScript(_) => CommandInvocation::PowerShellScript(script),
        CommandInvocation::Argv { .. } => return None,
    })
}

pub(super) enum LeafResolution {
    Repair(CommandPreflightOutcome),
    Advice(String),
}

pub(super) fn local_search_path(path: &Path) -> Option<std::path::PathBuf> {
    use std::path::{Component, Prefix};

    // A containment check after canonicalization alone can contact a share.
    if !path.is_absolute() || !matches!(path.components().next(),
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    {
        return None;
    }
    path.canonicalize().ok()
}

pub(super) fn resolve_rg_leaf_glob(
    invocation: &CommandInvocation,
    cwd: &Path,
    rg_configured: bool,
) -> Option<LeafResolution> {
    let argv = invocation.direct_argv()?;
    if !argv.first().is_some_and(|program| is_rg_program(program))
        || lints::rg_glob_option_after_separator(&argv).is_some()
    {
        return None;
    }
    let indices = rg_search_path_indices(&argv)?;
    // Expand one leaf glob in place, not a global --glob that would narrow
    // other roots. The shared argument parser keeps patterns/flag values out.
    let globs = indices
        .iter()
        .copied()
        .filter(|&index| argv[index].contains(['*', '?']))
        .collect::<Vec<_>>();
    if globs.is_empty() {
        return None;
    }
    let root = local_search_path(cwd)?;
    for &index in &indices {
        if globs.contains(&index) {
            continue;
        }
        // Preserve uncertainty rather than guessing another missing operand.
        let path = local_search_path(&cwd.join(&argv[index]))?;
        if !path.starts_with(&root) {
            return None;
        }
    }
    let mut expanded = Vec::with_capacity(globs.len());
    for &index in &globs {
        expanded.push((index, matching_leaves(&root, cwd, &argv[index])?));
    }
    let empty = expanded.iter().filter(|(_, paths)| paths.is_empty()).map(|(index, _)| argv[*index].as_str())
        .collect::<Vec<_>>();
    // Without any path rg would search the whole working directory.
    if empty.len() == indices.len() {
        return Some(LeafResolution::Advice(NO_MATCHING_PATH.into()));
    }
    // Explicit roots are useful even when configuration prevents automatic
    // repair. Never launch an injected --no-config or turn advice into an
    // approved retry.
    if !rg_glob_repair_is_safe(&argv, rg_configured) {
        let paths = expanded.iter().flat_map(|(_, paths)| paths).collect::<Vec<_>>();
        let paths = serde_json::to_string(&paths).ok()?;
        if paths.len() > 2048 { return None; }
        return Some(LeafResolution::Advice(format!("\nPaths that match the wildcard: {paths}.")));
    }
    let separated = argv.iter().any(|arg| arg == "--");
    let mut repaired_argv = Vec::with_capacity(argv.len());
    for (index, arg) in argv.iter().enumerate() {
        match expanded.iter().find(|(operand, _)| *operand == index) {
            Some((_, paths)) => {
                // A matched name can start with a dash and must not become an option.
                let last = indices.last() == Some(&index) && index == argv.len() - 1;
                if last && globs.len() == 1 && !separated && !paths.is_empty() {
                    repaired_argv.push("--".to_string());
                } else if !separated && paths.iter().any(|path| path.starts_with('-')) {
                    return None;
                }
                repaired_argv.extend(paths.iter().cloned());
            }
            None => repaired_argv.push(arg.clone()),
        }
    }
    if !rg_glob_repair_is_safe(&repaired_argv, rg_configured) {
        return None;
    }
    // Do not chain a typo fix with this expansion.
    preflight_command_issue(&repaired_argv).ok()?;
    let repaired = CommandInvocation::Argv {
        program: repaired_argv[0].clone(),
        args: repaired_argv[1..].to_vec(),
    };
    let mut notice = read_only_repair_notice(CommandPreflightIssueCode::RgLiteralGlobPath, invocation, &repaired);
    if !empty.is_empty() {
        notice.push_str(&format!("{LEFT_OUT} {}", empty.join(", ")));
    }
    Some(LeafResolution::Repair(CommandPreflightOutcome {
        repair_notice: Some(notice),
        invocation: repaired,
        advisory: None,
    }))
}

/// The files and folders below `root` that an operand with a wildcard in its last part names.
/// None when that cannot be told completely.
fn matching_leaves(root: &Path, cwd: &Path, operand: &str) -> Option<Vec<String>> {
    let path = Path::new(operand);
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let leaf = path.file_name()?.to_str()?;
    let parent_text = parent.to_str()?;
    // Path::file_name drops trailing separators and normalizes a final ".".
    // A directory-only operand must never expand to ordinary files.
    if operand.rsplit(['/', '\\']).next() != Some(leaf)
        || codex_utils_absolute_path::has_path_wildcards(parent_text)
        || parent_text.contains(['[', ']'])
        || leaf.contains(['?', '[', ']', '{', '}'])
        || leaf.contains("**")
    {
        return None;
    }
    let pattern = glob::Pattern::new(leaf).ok()?;
    let directory = local_search_path(&cwd.join(parent))?;
    if !directory.starts_with(root) {
        return None;
    }
    let mut matches = Vec::new();
    for (index, entry) in std::fs::read_dir(directory).ok()?.enumerate() {
        if index >= 4096 {
            return None;
        }
        let entry = entry.ok()?;
        let name = entry.file_name();
        let name = name.to_str()?;
        // Apply shell-style leading-dot rules to files and directories alike.
        // An excluded entry is not a match and must not veto other operands.
        if (name.starts_with('.') && !leaf.starts_with('.')) || !pattern.matches(name) {
            continue;
        }
        // Matched directories are normal rg operands. Never dereference links
        // or silently drop a matched but unsupported filesystem entry.
        let file_type = entry.file_type().ok()?;
        if !(file_type.is_file() || file_type.is_dir()) || matches.len() >= 256 {
            return None;
        }
        matches.push(parent.join(name).to_str()?.to_string());
    }
    matches.sort();
    Some(matches)
}

/// A literal that PowerShell passes on as it is, without quotes or variables around or in it.
fn is_bare_word(script: &str, start: usize, operand: &str) -> bool {
    let ends_word = |ch: char| ch.is_whitespace() || matches!(ch, ';' | '|' | ')' | '}');
    !operand.contains(['$', '`', '\'', '"', '(', ')', '{', '}', ';', '|', ',', '&', '@'])
        && script[..start].chars().next_back().is_some_and(char::is_whitespace)
        && script[start + operand.len()..].chars().next().is_none_or(ends_word)
}

/// Replaces each wildcard operand of `rg` in a script by the paths it names and leaves every other
/// byte. The parser found the operand in an `rg` command; the text must hold it only once, so that
/// no other command is touched. A script that changes its directory is left alone.
pub(super) fn expand_in_script(
    invocation: &CommandInvocation,
    command: &[String],
    cwd: &Path,
) -> Option<CommandPreflightOutcome> {
    let (CommandInvocation::Script(script) | CommandInvocation::PowerShellScript(script)) = invocation else {
        return None;
    };
    let mut issues = Vec::new();
    let commands = lints::preflight_command_issues(command, Some(&mut issues)).ok()?;
    let changes_directory = commands.iter().filter_map(|argv| argv.first()).any(|name| {
        ["cd", "chdir", "sl", "pushd", "popd", "set-location", "push-location", "pop-location"]
            .iter().any(|change| name.eq_ignore_ascii_case(change))
    });
    if changes_directory {
        return None;
    }
    let root = local_search_path(cwd)?;
    let mut rewritten = script.clone();
    let mut expanded = Vec::new();
    for issue in issues.iter().filter(|issue| issue.code == CommandPreflightIssueCode::RgLiteralGlobPath) {
        // The value of an option behind `--` was never meant as a path.
        if lints::rg_glob_option_after_separator(&issue.rejected).is_some() {
            return None;
        }
        for index in rg_search_path_indices(&issue.rejected)? {
            let operand = &issue.rejected[index];
            if !operand.contains('*') {
                continue;
            }
            let matches = matching_leaves(&root, cwd, operand)?;
            let mut places = script.match_indices(operand.as_str()).map(|(start, _)| start);
            let start = places.next()?;
            if matches.is_empty() || places.next().is_some() || !is_bare_word(script, start, operand) {
                return None;
            }
            let paths = matches.iter()
                .map(|path| format!("'{}'", codex_shell_command::escape_powershell_single_quoted(path)))
                .collect::<Vec<_>>().join(" ");
            rewritten = rewritten.replacen(operand.as_str(), &paths, 1);
            expanded.push(format!("{operand} -> {paths}"));
        }
    }
    if expanded.is_empty() {
        return None;
    }
    let invocation = match invocation {
        CommandInvocation::PowerShellScript(_) => CommandInvocation::PowerShellScript(rewritten),
        _ => CommandInvocation::Script(rewritten),
    };
    Some(CommandPreflightOutcome {
        invocation,
        repair_notice: Some(format!("{OPERANDS_EXPANDED} {}", super::truncate(&expanded.join("; ")))),
        advisory: None,
    })
}