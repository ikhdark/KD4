//! Host-side search advisories apply to both initial output and later polls.

use std::path::Path;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use crate::tools::context::ExecCommandToolOutput;
use codex_command_analysis::command_search::follow_up;
use codex_command_analysis::command_search::rg_path_errors;
use codex_command_analysis::command_shape::CommandInvocation;
use codex_command_analysis::command_preflight::RG_LITERAL_GLOB_PATH;

use super::search_follow_up;

fn hidden_directories_skipped(directories: impl std::fmt::Display) -> String {
    format!(
        "No match in the searched scope; rg skipped these hidden directories:\n{directories}"
    )
}

const LAST_SEARCH_NO_MATCH: &str =
    "Exit code 1: the last search of this script found no match. That says nothing about the commands before it.";

/// Only probe a native local cwd. Bounded failure handbacks omit the
/// workspace so they do not start the second, Git-backed advisory.
pub(super) async fn attach_search_advisories(
    response: &mut ExecCommandToolOutput,
    cwd: &Path,
    workspace: Option<&crate::git_workspace::GitWorkspaceCache>,
) {
    attach_missing_rg_path_advisory(response, cwd).await;
    let is_script = response.hook_command.as_deref()
        .is_some_and(|script| codex_shell_command::launch::standalone_argv(script).is_none());
    if is_script && response.search_no_match_is_success() {
        super::append_notice(&mut response.repair_notice, "\n\n", LAST_SEARCH_NO_MATCH);
    }
    if let Some(workspace) = workspace {
        attach_hidden_rg_directory_advisory(response, cwd, workspace).await;
        let failed = response.process_id.is_none() && response.exit_code.is_some_and(|code| code != 0);
        if failed && let Some(frames) =
            crate::tools::handlers::code_graph::stack_frames(&response.raw_output, cwd.to_path_buf()).await
        {
            super::append_notice(&mut response.repair_notice, "\n\n", &frames);
        }
    }
}

async fn attach_missing_rg_path_advisory(response: &mut ExecCommandToolOutput, cwd: &Path) {
    const RG_ERROR: &[u8] = b"rg: ";
    let advised = response.repair_notice.as_deref().is_some_and(|notice| notice.contains(RG_LITERAL_GLOB_PATH));
    if response.process_id.is_some()
        || !advised && !response
            .raw_output
            .windows(RG_ERROR.len())
            .any(|window| window == RG_ERROR)
    {
        return;
    }
    let output = String::from_utf8_lossy(&response.raw_output).into_owned();
    let directory = cwd.to_path_buf();
    let cancellation = CancellationToken::new();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    let Ok(Ok(mut errors)) = tokio::time::timeout(
        Duration::from_millis(100),
        crate::tools::run_blocking_command_analysis(move || rg_path_errors(&output, &directory, cancellation)),
    )
    .await
    else {
        return;
    };
    // Search the paths that were named wrongly instead of advising another search.
    let commands = match response.hook_command.clone() {
        Some(script) => {
            let invocation = CommandInvocation::PowerShellScript(script);
            let contents = codex_command_analysis::launch::launch_contents(&invocation, cwd);
            tokio::time::timeout(Duration::from_secs(1), contents).await.ok().and_then(Result::ok)
        }
        None => None,
    };
    let commands = commands.into_iter().flat_map(|found| found.commands).map(|found| found.argv).collect::<Vec<_>>();
    let searches = follow_up::for_path_errors(&commands, &errors, cwd);
    let results = futures::future::join_all(searches.iter().map(|search| search_follow_up::run(search, cwd))).await;
    let mut wildcards_answered = false;
    for (search, result) in searches.iter().zip(results) {
        if let Some(result) = result {
            errors.settle(&search.left_out);
            wildcards_answered |= matches!(search.left_out, follow_up::LeftOut::Wildcard(_));
            super::append_notice(&mut response.repair_notice, "\n\n", result);
        }
    }
    if wildcards_answered && advised && let Some(notice) = &mut response.repair_notice {
        *notice = notice.lines().filter(|line| !line.contains(RG_LITERAL_GLOB_PATH)).collect::<Vec<_>>().join("\n").trim_start().to_owned();
    }
    if let Some(advisory) = errors.advisory() {
        super::append_notice(&mut response.repair_notice, "\n\n", advisory);
    }
}

async fn attach_hidden_rg_directory_advisory(
    response: &mut ExecCommandToolOutput,
    cwd: &Path,
    workspace: &crate::git_workspace::GitWorkspaceCache,
) {
    if !response.search_no_match_is_success() {
        return;
    }
    let Some(script) = response.hook_command.clone() else {
        return;
    };
    let search = codex_shell_command::launch::standalone_argv(&script);
    let directory = cwd.to_path_buf();
    let cancellation = CancellationToken::new();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    let Ok(Some(candidates)) = tokio::time::timeout(Duration::from_millis(25), async {
        let candidates = crate::tools::run_blocking_command_analysis(move || {
            codex_command_analysis::command_search::skipped_hidden_rg_directories_with_cancellation(
                &script, &directory, cancellation,
            )
        })
        .await
        .ok()?;
            if candidates.is_empty() {
                return None;
            }
            workspace.resolve_workspace_root(cwd).await.ok()??;
            Some(candidates)
        })
        .await
    else {
        return;
    };
    let follow_up = search.and_then(|argv| follow_up::for_hidden_directories(&argv, &candidates, cwd));
    let result = match &follow_up {
        Some(search) => search_follow_up::run(search, cwd).await,
        None => None,
    };
    let advisory = result.unwrap_or_else(|| {
        let directories = candidates.iter().map(|path| path.display().to_string()).collect::<Vec<_>>();
        hidden_directories_skipped(directories.join("\n"))
    });
    super::append_notice(&mut response.repair_notice, "\n\n", advisory);
}
