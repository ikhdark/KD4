//! Host-side search advisories apply to both initial output and later polls.

use std::path::Path;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use crate::session::turn_context::TurnContext;
use crate::tools::context::ExecCommandToolOutput;
use codex_command_analysis::command_search::missing_rg_path_advisory_with_cancellation;
use codex_command_analysis::command_preflight::RG_LITERAL_GLOB_PATH;

fn hidden_directories_skipped(directories: impl std::fmt::Display) -> String {
    format!(
        "rg_hidden_directories: no matches in the searched scope; without --hidden, rg skips hidden directories. Non-ignored candidates (bounded directory scan, not exhaustive):\n{directories}\nUse --hidden when these paths belong to the requested search scope."
    )
}

/// Only probe a native local cwd. Bounded failure handbacks omit the
/// workspace so they do not start the second, Git-backed advisory.
pub(super) async fn attach_search_advisories(
    response: &mut ExecCommandToolOutput,
    cwd: &Path,
    turn: &TurnContext,
    workspace: Option<&crate::git_workspace::GitWorkspaceCache>,
) {
    // Raw command output is untrusted: an apparent rg error can name any host
    // path. Match read_file's policy before probing for diagnostic suggestions.
    if !turn
        .file_system_sandbox_policy()
        .has_full_disk_read_access()
    {
        return;
    }
    attach_missing_rg_path_advisory(response, cwd).await;
    if let Some(workspace) = workspace {
        attach_hidden_rg_directory_advisory(response, cwd, workspace).await;
    }
}

async fn attach_missing_rg_path_advisory(response: &mut ExecCommandToolOutput, cwd: &Path) {
    const RG_ERROR: &[u8] = b"rg: ";
    if response.process_id.is_some()
        || response
            .repair_notice
            .as_deref()
            .is_some_and(|notice| {
                notice.contains("rg_missing_path") || notice.contains(RG_LITERAL_GLOB_PATH)
            })
        || !response
            .raw_output
            .windows(RG_ERROR.len())
            .any(|window| window == RG_ERROR)
    {
        return;
    }
    let output = String::from_utf8_lossy(&response.raw_output).into_owned();
    let cwd = cwd.to_path_buf();
    let cancellation = CancellationToken::new();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    let Ok(Ok(Some(advisory))) = tokio::time::timeout(
        Duration::from_millis(25),
        crate::tools::run_blocking_command_analysis(move || {
            missing_rg_path_advisory_with_cancellation(&output, &cwd, cancellation)
        }),
    )
    .await
    else {
        return;
    };
    super::append_notice(&mut response.repair_notice, "\n\n", advisory);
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
    let directory = cwd.to_path_buf();
    let cancellation = CancellationToken::new();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    let Ok(Some(visible)) = tokio::time::timeout(Duration::from_millis(25), async {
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
            Some(
                candidates
                    .into_iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>(),
            )
        })
        .await
    else {
        return;
    };
    if visible.is_empty() {
        return;
    }
    let advisory = hidden_directories_skipped(visible.join("\n"));
    super::append_notice(&mut response.repair_notice, "\n\n", advisory);
}
