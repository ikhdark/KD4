//! Host-side search advisories apply to both initial output and later polls.

use std::path::Path;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use crate::session::turn_context::TurnContext;
use crate::tools::context::ExecCommandToolOutput;
use codex_command_analysis::command_search::missing_rg_path_advisory_with_cancellation;

/// Lists only host directories, so the caller passes a native local cwd.
pub(super) async fn attach_missing_rg_path_advisory(
    response: &mut ExecCommandToolOutput,
    cwd: &Path,
    turn: &TurnContext,
) {
    // Raw command output is untrusted: an apparent rg error can name any host
    // path. Match read_file's policy before probing for diagnostic suggestions.
    if !turn
        .file_system_sandbox_policy()
        .has_full_disk_read_access()
    {
        return;
    }
    const RG_ERROR: &[u8] = b"rg: ";
    if response.process_id.is_some()
        || response
            .repair_notice
            .as_deref()
            .is_some_and(|notice| {
                notice.contains("rg_missing_path") || notice.contains("rg_literal_glob_path")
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
    response.repair_notice = Some(match response.repair_notice.take() {
        Some(repair_notice) => format!("{repair_notice}\n\n{advisory}"),
        None => advisory,
    });
}

pub(super) async fn attach_hidden_rg_directory_advisory(
    response: &mut ExecCommandToolOutput,
    cwd: &Path,
    turn: &TurnContext,
    workspace: &crate::git_workspace::GitWorkspaceCache,
) {
    // Both exec_command and write_stdin use host-side directory/Git queries.
    if !turn
        .file_system_sandbox_policy()
        .has_full_disk_read_access()
        || !response.search_no_match_is_success()
    {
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
    let advisory = format!(
        "rg_hidden_directories: no matches in the searched scope; without --hidden, rg skips hidden directories. Non-ignored candidates (bounded directory scan, not exhaustive):\n{}\nUse --hidden when these paths belong to the requested search scope.",
        visible.join("\n")
    );
    response.repair_notice = Some(match response.repair_notice.take() {
        Some(previous) => format!("{previous}\n\n{advisory}"),
        None => advisory,
    });
}
