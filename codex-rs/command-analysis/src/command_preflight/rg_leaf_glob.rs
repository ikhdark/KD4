//! Owns the repair of ripgrep paths that end in a glob.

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
        expanded.push((index, leaf_matches(&argv[index], cwd, &root)?));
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

/// The entries of one directory that a wildcard in the last component of `operand` names.
/// `None` if they cannot be listed with certainty.
fn leaf_matches(operand: &str, cwd: &Path, root: &Path) -> Option<Vec<String>> {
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
        || leaf.contains(['[', ']', '{', '}'])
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
